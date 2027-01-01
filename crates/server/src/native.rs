//! Runs native apps: their logic lives here, and every client that shows one gets the same patches.

mod files;
mod notes;
mod overlay;
mod settings;
mod shell;

use std::{
    any::Any,
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU32, Ordering},
    },
};

use anyhow::{Context, Result, anyhow};
use dmfl_sdk::{
    App, Cx, Instance, Logic, Outcome, compile,
    scene::{Up, Value, encode},
};
use hotdesk_terminal::Terminal;
pub use hotdesk_terminal::{Post, Resized};
use lift::{Action, ClientId, InstanceId, Login, Shell};
use tokio::sync::mpsc::UnboundedSender;

pub use shell::ShellState;

use crate::{desk, home::Home, pcs::PcAsk};

/// What an app can ask of the server.
pub enum Ask {
    Act(ClientId, Action),
    Pc(ClientId, PcAsk),
    /// Close the overlay there.
    NoOverlay(ClientId),
    /// A shell on that PC, seen only there.
    ShellOf(ClientId),
    /// Answers an offer to move an app here.
    Elsewhere { by: ClientId, prompt: u64, move_it: bool },
    /// What to open again after a restart.
    Remember(Option<String>),
}

/// What logic gets to work with.
pub struct Sys {
    /// With the rights of whoever opened it.
    pub home: Home,
    pub post: Post,
    pub file: Option<String>,
    /// Which app this is, among those that run.
    pub id: InstanceId,
}

type Make = fn(Sys) -> Box<dyn Logic>;

struct Kind {
    id: &'static str,
    summary: &'static str,
    source: &'static str,
    make: Make,
}

const KINDS: &[Kind] = &[
    Kind { id: "files", summary: "The files of this desktop", source: include_str!("../../../apps/files.dmfl"), make: files::make },
    Kind { id: "notes", summary: "Write together", source: include_str!("../../../apps/notes.dmfl"), make: notes::make },
    Kind { id: "settings", summary: "Screen, sound and storage", source: include_str!("../../../apps/settings.dmfl"), make: settings::make },
    Kind { id: "terminal", summary: "A shell on the server", source: hotdesk_terminal::WINDOW, make: terminal },
];

/// What everyone else sees of a window with someone's files.
const LOCKED: (&str, &str) = ("locked", include_str!("../../../apps/locked.dmfl"));

struct OnServer {
    terminal: Terminal,
    login: String,
}

fn terminal(sys: Sys) -> Box<dyn Logic> {
    let l = sys.home.login;
    // `hotdesk run` tells by this which PC to open a program on.
    let open = hotdesk_terminal::login(&l.name, l.uid, l.gid, &l.home, &l.shell, vec![("HOTDESK_WINDOW".into(), sys.id.to_string())]);
    Box::new(OnServer { terminal: Terminal::new(open, (24, 86), sys.post), login: l.name })
}

impl Logic for OnServer {
    fn start(&mut self, cx: &mut Cx) {
        cx.set("place", format!("{} on the server", self.login));
        cx.set("title", "Terminal");
        cx.set("more", true);
        self.terminal.start(cx);
    }

    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], viewer: u32) {
        match func {
            "here" => cx.ask(Ask::ShellOf(viewer)),
            _ => self.terminal.call(cx, func, args, viewer),
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        self.terminal.event(cx, e);
    }
}

const SHELL: [(&str, &str); 4] =
    [("panel", include_str!("../../../apps/panel.dmfl")), ("launcher", include_str!("../../../apps/launcher.dmfl")), ("notices", include_str!("../../../apps/notices.dmfl")), ("overlay", include_str!("../../../apps/overlay.dmfl"))];

struct Inner {
    app: Instance,
    viewers: HashMap<ClientId, UnboundedSender<Vec<u8>>>,
}

pub struct Running {
    /// The PC that used it last.
    pub last: AtomicU32,
    inner: Mutex<Inner>,
}

/// What came of something that happened to an app, for the server to act on.
pub struct After {
    pub asks: Vec<Ask>,
    pub title: String,
}

impl Running {
    fn after(&self, i: &mut Inner, o: Outcome) -> After {
        if let Some(p) = &o.patch {
            // One encoding for everyone, sent in order because the instance is still locked.
            let b = encode(p);
            i.viewers.retain(|_, v| v.send(b.clone()).is_ok());
        }
        After { asks: o.asks.into_iter().filter_map(|a| a.downcast::<Ask>().ok().map(|a| *a)).collect(), title: i.app.title() }
    }

    pub fn event(&self, e: Box<dyn Any + Send>) -> After {
        let mut i = self.inner.lock().unwrap();
        let o = i.app.event(e);
        self.after(&mut i, o)
    }

    pub fn up(&self, by: ClientId, m: Up) -> Result<After> {
        let mut i = self.inner.lock().unwrap();
        self.last.store(by, Ordering::Relaxed);
        let o = i.app.up(by, m)?;
        Ok(self.after(&mut i, o))
    }

    /// Someone looks at this app from now on, and may have seen it before.
    pub fn join(&self, by: ClientId, have: Option<u64>, to: UnboundedSender<Vec<u8>>) {
        let mut i = self.inner.lock().unwrap();
        for m in i.app.sync(by, have) {
            let _ = to.send(encode(&m));
        }
        i.viewers.insert(by, to);
    }

    pub fn left(&self, by: ClientId, from: &UnboundedSender<Vec<u8>>) {
        let mut i = self.inner.lock().unwrap();
        // It may have come back on another stream already.
        if i.viewers.get(&by).is_some_and(|v| v.same_channel(from)) {
            i.viewers.remove(&by);
            let o = i.app.left(by);
            self.after(&mut i, o);
        }
    }
}

pub struct Natives {
    apps: HashMap<&'static str, Arc<App>>,
    running: Mutex<HashMap<InstanceId, Arc<Running>>>,
    pub locked: Arc<Running>,
}

struct Still;

impl Logic for Still {
    fn call(&mut self, _: &mut Cx, _: &str, _: &[Value], _: u32) {}
}

impl Natives {
    pub fn new() -> Result<Self> {
        let sources = KINDS.iter().map(|k| (k.id, k.source)).chain(SHELL).chain([LOCKED]);
        let apps = sources
            .map(|(id, src)| {
                let app = compile(&format!("{id}.dmfl"), src, &|_| None).map_err(|e| anyhow!("{e}"))?;
                Ok((id, Arc::new(app)))
            })
            .collect::<Result<HashMap<_, Arc<App>>>>()?;
        let (app, _) = Instance::new(apps[LOCKED.0].clone(), Box::new(Still))?;
        let locked = Arc::new(Running { last: 0.into(), inner: Mutex::new(Inner { app, viewers: HashMap::new() }) });
        Ok(Self { apps, running: Mutex::default(), locked })
    }

    /// Entries for the launcher, with the size of their windows.
    pub fn catalog(&self) -> Vec<(lift::App, (f32, f32))> {
        KINDS
            .iter()
            .map(|k| {
                let mut name = k.id.to_string();
                name[..1].make_ascii_uppercase();
                let w = &self.apps[k.id].program.window;
                (lift::App { id: k.id.into(), name, summary: k.summary.into(), icon: None, native: true }, (w.width, w.height))
            })
            .chain([(lift::App { id: desk::OVERLAY.into(), name: "Performance".into(), summary: "Shows how busy the server and this PC are".into(), icon: None, native: true }, (0.0, 0.0))])
            .collect()
    }

    pub fn get(&self, id: InstanceId) -> Option<Arc<Running>> {
        self.running.lock().unwrap().get(&id).cloned()
    }

    fn put(&self, id: InstanceId, app: &str, make: impl FnOnce(Sys) -> Box<dyn Logic>, sys: Sys) -> Result<After> {
        let (app, o) = Instance::new(self.apps.get(app).context("no such app")?.clone(), make(sys))?;
        let r = Arc::new(Running { last: 0.into(), inner: Mutex::new(Inner { app, viewers: HashMap::new() }) });
        let after = r.after(&mut r.inner.lock().unwrap(), o);
        self.running.lock().unwrap().insert(id, r);
        Ok(after)
    }

    /// Starts an app. `post` delivers what it hears from its own threads.
    pub fn start(&self, id: InstanceId, app: &str, file: Option<String>, login: Login, post: Post) -> Result<After> {
        let k = KINDS.iter().find(|k| k.id == app).context("no such app")?;
        self.put(id, app, k.make, Sys { home: Home { login }, post, file, id })
    }

    /// Starts the taskbar and its like for a client.
    pub fn start_shell(&self, client: ClientId, login: &Login, post: Post) -> Result<()> {
        for (s, (name, _)) in Shell::ALL.into_iter().zip(SHELL) {
            if self.get(s.instance(client)).is_none() {
                self.put(s.instance(client), name, |_| if s == Shell::Overlay { overlay::make(client) } else { shell::make(s, client) }, Sys { home: Home { login: login.clone() }, post: post.clone(), file: None, id: s.instance(client) })?;
            }
        }
        Ok(())
    }

    pub fn stop(&self, id: InstanceId) {
        self.running.lock().unwrap().remove(&id);
    }
}

/// Watches a folder and calls back, a little later, when something in it changed.
struct Watch {
    _watcher: Option<notify::RecommendedWatcher>,
}

impl Watch {
    fn new(at: &Path, f: impl Fn() + Send + 'static) -> Self {
        use notify::{RecursiveMode, Watcher};
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let watcher = notify::recommended_watcher(move |e: notify::Result<notify::Event>| {
            if e.is_ok_and(|e| !e.kind.is_access()) {
                let _ = tx.send(());
            }
        });
        let watcher = watcher.and_then(|mut w| w.watch(at, RecursiveMode::NonRecursive).map(|_| w)).inspect_err(|e| tracing::warn!("can't watch {}: {e}", at.display())).ok();
        std::thread::spawn(move || {
            while rx.recv().is_ok() {
                // Many changes at once are one change to a list.
                std::thread::sleep(std::time::Duration::from_millis(60));
                while rx.try_recv().is_ok() {}
                f();
            }
        });
        Self { _watcher: watcher }
    }
}

/// Clients that are gone don't keep an app alive.
pub fn poster(server: Weak<crate::session::Server>, id: InstanceId) -> Post {
    Arc::new(move |e| {
        if let Some(s) = server.upgrade() {
            s.native_event(id, e);
        }
    })
}
