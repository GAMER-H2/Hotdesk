//! The tools that a frozen PC still has. They are built into it, and need no server, no cache and no other process but
//! Porthole.

mod pc;

use std::{
    any::Any,
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc,
        mpsc::{Receiver, Sender, channel},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail};
use dmfl_sdk::{Cx, Instance, Logic, Outcome, compile, scene::Value};
use dmfl_ui_host::Host;
use hotdesk_terminal::{Resized, Terminal};
use pc::{Do, Found, Pc};
use porthole_ipc::Target;

struct Tools {
    /// Starts when someone first looks at it.
    shell: Option<Terminal>,
    post: Post,
}

impl Logic for Tools {
    fn call(&mut self, cx: &mut Cx, func: &str, a: &[Value], viewer: u32) {
        match (func, &mut self.shell) {
            ("shell", None) => {
                let post = self.post.clone();
                let mut t = Terminal::new(hotdesk_terminal::local(None, user()), SHELL, Arc::new(move |e| post.any(e)));
                t.start(cx);
                self.shell = Some(t);
                return;
            }
            ("key" | "restart", Some(t)) => return t.call(cx, func, a, viewer),
            _ => {}
        }
        let text = |n: usize| a.get(n).map(Value::text).unwrap_or_default();
        let on = |n: usize| a.get(n).is_some_and(Value::truthy);
        cx.ask(match func {
            "retry" => Do::Retry,
            "wake" => Do::Wake,
            "setServer" => Do::Server(text(0).trim().into(), on(1)),
            "scan" => Do::Scan,
            "join" => Do::Join(text(0), text(1)),
            "vpn" => Do::Vpn(text(0), on(1), text(2)),
            "readLog" => Do::Log,
            "leave" => Do::Leave,
            "power" => Do::Power(text(0)),
            _ => return,
        });
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        let found = match (e.downcast::<Found>(), &mut self.shell) {
            (Ok(f), _) => *f,
            (Err(e), Some(t)) => return t.event(cx, e),
            (Err(_), None) => return,
        };
        for (k, v) in found {
            if cx.get(k) != v {
                cx.set(k, v);
            }
        }
    }
}

/// Wakes the interface from another thread.
#[derive(Clone)]
struct Post(Sender<Box<dyn Any + Send>>, Arc<OwnedFd>);

impl Post {
    fn send(&self, f: Found) {
        self.any(Box::new(f));
    }

    fn any(&self, e: Box<dyn Any + Send>) {
        let _ = self.0.send(e);
        let _ = rustix::io::write(&*self.1, &[0]);
    }
}

fn watch(pc: &Pc, post: &Post) {
    let mut lost: Option<Instant> = None;
    loop {
        let (mut f, live) = pc.status();
        f.push(("leaves", pc.leaves.into()));
        let since = if live { None } else { Some(*lost.get_or_insert_with(Instant::now)) };
        lost = since;
        let minutes = since.map_or(0, |s| s.elapsed().as_secs() / 60);
        f.push(("since", if minutes > 0 { format!(". It has been away for {minutes} min").into() } else { "".into() }));
        if live {
            f.push(("note", "".into()));
        }
        post.send(f);
        std::thread::sleep(Duration::from_secs(if live { 3 } else { 1 }));
    }
}

fn show(inst: &Instance, host: &mut Host) -> Result<()> {
    inst.sync(0, None).into_iter().try_for_each(|d| host.down(d))
}

/// Passes on what an app did, to its interface and to this PC.
fn carry(o: Outcome, inst: &Instance, host: &mut Host, pc: &Pc, post: &Post) -> Result<()> {
    // Until Porthole has given it a size, the interface can only be replaced as a whole.
    if o.patch.is_some_and(|p| host.down(p).is_err()) {
        show(inst, host)?;
    }
    for d in o.asks.into_iter().filter_map(|a| a.downcast::<Do>().ok()) {
        let (pc, post) = (pc.clone(), post.clone());
        std::thread::spawn(move || post.send(pc.act(*d).unwrap_or_else(|e| vec![("note", format!("That didn't work: {e:#}.").into()), ("bad", true.into())])));
    }
    Ok(())
}

type Heard = Receiver<Box<dyn Any + Send>>;

/// What other threads post, and a pipe that wakes the interface for it.
fn channels() -> Result<(Post, OwnedFd, Heard)> {
    let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)?;
    let (tx, rx) = channel();
    Ok((Post(tx, w.into()), r, rx))
}

/// Rows and columns of the shell among the tools, whose window has a fixed size.
const SHELL: (u16, u16) = (17, 74);

/// Who shells belong to, if this runs as root.
fn user() -> Option<u32> {
    rustix::process::getuid().is_root().then(|| std::env::var("HOTDESK_USER").ok().and_then(|u| u.parse().ok()).unwrap_or(1000))
}

struct Here(Terminal);

impl Logic for Here {
    fn start(&mut self, cx: &mut Cx) {
        cx.set("place", "On this PC, and seen only here");
        self.0.start(cx);
    }

    fn call(&mut self, cx: &mut Cx, func: &str, a: &[Value], viewer: u32) {
        self.0.call(cx, func, a, viewer);
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        self.0.event(cx, e);
    }
}

/// A shell of this PC, in a window of the desk. Everything about it stays in this process.
fn shell(window: u64) -> Result<()> {
    let (post, r, rx) = channels()?;
    let app = compile("terminal.dmfl", hotdesk_terminal::WINDOW, &|_| None).map_err(|e| anyhow!("{e}"))?;
    let t = Terminal::new(hotdesk_terminal::local(None, user()), (24, 86), Arc::new(move |e| post.any(e)));
    let (mut inst, _) = Instance::new(Arc::new(app), Box::new(Here(t)))?;
    let mut host = Host::new(porthole_ipc::default_path(), Target::Window(window));
    show(&inst, &mut host)?;
    let mut size = None;
    let mut all = vec![];
    loop {
        if host.wait(Some(r.as_fd()), None)? {
            let _ = rustix::io::read(&r, &mut [0u8; 64]);
        }
        while let Ok(e) = rx.try_recv() {
            all.push(inst.event(e));
        }
        for u in host.step()? {
            all.push(inst.up(0, u)?);
        }
        if host.size() != size {
            size = host.size();
            all.extend(size.map(|(w, h)| inst.event(Box::new(Resized(w, h)))));
        }
        for p in all.drain(..).filter_map(|o| o.patch) {
            if host.down(p).is_err() {
                show(&inst, &mut host)?;
            }
        }
    }
}

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).with_writer(std::io::stderr).init();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        [] => {}
        ["shell", w] => return shell(w.parse().context("a window has a number")?),
        _ => bail!("Usage: hotdesk-recovery [shell WINDOW]"),
    }
    let path = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let pc = Pc {
        run: path("HOTDESK_RUN").unwrap_or("/run/hotdesk".into()),
        keys: path("HOTDESK_KEYS").or(path("HOTDESK_DATA")).unwrap_or("/var/lib/hotdesk-client".into()),
        log: path("HOTDESK_LOG_FILE"),
        leaves: path("HOTDESK_SESSION").is_some(),
    };
    let app = compile("recovery.dmfl", include_str!("recovery.dmfl"), &|_| None).map_err(|e| anyhow!("{e}"))?;
    let (post, r, rx) = channels()?;
    let (mut inst, _) = Instance::new(Arc::new(app), Box::new(Tools { shell: None, post: post.clone() }))?;
    let path = porthole_ipc::default_path();
    // The screen may need a little longer to start.
    while !path.exists() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut host = Host::new(path, Target::Recovery);
    show(&inst, &mut host)?;
    {
        let (pc, post) = (pc.clone(), post.clone());
        std::thread::spawn(move || watch(&pc, &post));
    }
    loop {
        if host.wait(Some(r.as_fd()), None)? {
            let _ = rustix::io::read(&r, &mut [0u8; 64]);
        }
        while let Ok(f) = rx.try_recv() {
            let o = inst.event(f);
            carry(o, &inst, &mut host, &pc, &post)?;
        }
        for u in host.step()? {
            let o = inst.up(0, u)?;
            carry(o, &inst, &mut host, &pc, &post)?;
        }
    }
}
