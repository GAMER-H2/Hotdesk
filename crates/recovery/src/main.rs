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

use anyhow::{Result, anyhow};
use dmfl_sdk::{Cx, Instance, Logic, Outcome, compile, scene::Value};
use dmfl_ui_host::Host;
use pc::{Do, Found, Pc};
use porthole_ipc::Target;

struct Tools;

impl Logic for Tools {
    fn call(&mut self, cx: &mut Cx, func: &str, a: &[Value], _: u32) {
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
        for (k, v) in *e.downcast::<Found>().expect("only findings are posted") {
            if cx.get(k) != v {
                cx.set(k, v);
            }
        }
    }
}

/// Wakes the interface from another thread.
#[derive(Clone)]
struct Post(Sender<Found>, Arc<OwnedFd>);

impl Post {
    fn send(&self, f: Found) {
        let _ = self.0.send(f);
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

fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into())).with_writer(std::io::stderr).init();
    let path = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    let pc = Pc {
        run: path("HOTDESK_RUN").unwrap_or("/run/hotdesk".into()),
        keys: path("HOTDESK_KEYS").or(path("HOTDESK_DATA")).unwrap_or("/var/lib/hotdesk-client".into()),
        log: path("HOTDESK_LOG_FILE"),
        leaves: path("HOTDESK_SESSION").is_some(),
    };
    let app = compile("recovery.dmfl", include_str!("recovery.dmfl"), &|_| None).map_err(|e| anyhow!("{e}"))?;
    let (mut inst, _) = Instance::new(Arc::new(app), Box::new(Tools))?;
    let path = porthole_ipc::default_path();
    // The screen may need a little longer to start.
    while !path.exists() {
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut host = Host::new(path, Target::Recovery);
    show(&inst, &mut host)?;
    let (r, w) = rustix::pipe::pipe_with(rustix::pipe::PipeFlags::CLOEXEC | rustix::pipe::PipeFlags::NONBLOCK)?;
    let (tx, rx): (_, Receiver<Found>) = channel();
    let post = Post(tx, w.into());
    {
        let (pc, post) = (pc.clone(), post.clone());
        std::thread::spawn(move || watch(&pc, &post));
    }
    loop {
        if host.wait(Some(r.as_fd()), None)? {
            let _ = rustix::io::read(&r, &mut [0u8; 64]);
        }
        while let Ok(f) = rx.try_recv() {
            let o = inst.event(Box::new(f));
            carry(o, &inst, &mut host, &pc, &post)?;
        }
        for u in host.step()? {
            let o = inst.up(0, u)?;
            carry(o, &inst, &mut host, &pc, &post)?;
        }
    }
}
