//! Joins the three sides: the server's desk, Porthole's screen, and the apps that run on this PC.
//!
//! What the user does shows at once, because the desk that Porthole gets is the server's plus every action the server
//! has not answered yet.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Instant,
};

use lift::{link::Event, *};
use porthole_ipc as p;
use serde::Serialize;
use tokio::sync::{mpsc::UnboundedReceiver, mpsc::UnboundedSender, oneshot, watch};

use crate::{
    config::Config,
    figures,
    host::{self, Host},
    porthole::News,
    run::{self, Ctx, Order, Run, Tell},
    sound::{self, Speaker},
};

#[derive(Clone, Debug, Default, Serialize)]
pub struct Status {
    pub name: String,
    pub server: String,
    pub live: bool,
    /// Why it isn't.
    pub trouble: Option<String>,
    /// Milliseconds to the server and back.
    pub rtt: f64,
    pub apps: Vec<String>,
    /// Chunks from the server, chunks found on this PC, and reads that waited.
    pub chunks: [usize; 3],
}

/// From the control socket.
pub enum Ask {
    Status(oneshot::Sender<Status>),
    /// End the session. `now` doesn't wait for dialogues or for a server that is gone.
    Leave { now: bool },
}

pub struct Session {
    ctx: Arc<Ctx>,
    name: String,
    desk: DeskState,
    me: ClientId,
    /// What the server has not answered yet, oldest first.
    mine: VecDeque<(OpId, Action)>,
    op: OpId,
    trouble: Option<String>,
    port: Option<UnboundedSender<p::FromSession>>,
    seen: u64,
    sent: Option<p::View>,
    hosts: HashMap<String, Host>,
    live: watch::Sender<u64>,
    runs: HashMap<RunId, Run>,
    listening: HashMap<RunId, String>,
    /// Windows of this PC, by Porthole's number.
    locals: HashMap<u64, RunId>,
    /// What the server knows about this PC, if it wants to know.
    pc: Pc,
    tells: bool,
    airs: bool,
    display: Option<p::Display>,
    vrr: bool,
    speaker: Option<Speaker>,
    leaving: bool,
    cfg: Config,
    /// Whether the server wants to know the rest, and what it was told last.
    more: bool,
    told: Option<Local>,
    /// Shells of this PC, by run.
    shells: HashMap<RunId, Option<Shown>>,
    /// Measures this PC while the overlay is shown.
    meter: Option<UnboundedReceiver<Machine>>,
    /// What Porthole said about the last second, and when.
    pace: Option<(Instant, Screen)>,
}

/// The program that shows a shell. It ends when this is dropped.
struct Shown(tokio::task::JoinHandle<()>);

impl Drop for Shown {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Their windows are none of Porthole's, so they get numbers it never uses.
fn shell_window(run: RunId) -> u64 {
    1 << 63 | run
}

async fn heard(s: &mut Option<Speaker>) -> Option<Option<Sound>> {
    match s {
        Some(s) => s.news.recv().await,
        None => std::future::pending().await,
    }
}

async fn measured(m: &mut Option<UnboundedReceiver<Machine>>) -> Option<Machine> {
    match m {
        Some(m) => m.recv().await,
        None => std::future::pending().await,
    }
}

fn rect(r: Rect) -> p::Rect {
    p::Rect::new(r.x, r.y, r.w, r.h)
}

fn state(s: WindowState) -> p::State {
    match s {
        WindowState::Normal => p::State::Normal,
        WindowState::Maximized => p::State::Maximized,
        WindowState::Fullscreen => p::State::Fullscreen,
        WindowState::Minimized => p::State::Minimized,
    }
}

/// What an action will do to the desk, as far as this PC can tell. The server has the last word.
fn predict(d: &mut DeskState, me: ClientId, a: &Action) {
    let top = d.windows.iter().map(|w| w.z).max().unwrap_or(0) + 1;
    let mut window = |id: WindowId, f: &dyn Fn(&mut Window)| {
        if let Some(w) = d.windows.iter_mut().find(|w| w.id == id) {
            f(w);
        }
    };
    let shown = |w: &mut Window| {
        if w.state == WindowState::Minimized {
            w.state = WindowState::Normal;
        }
    };
    match a {
        Action::Place { window: id, rect } => window(*id, &|w| {
            w.rect = *rect;
            shown(w);
        }),
        Action::Raise { window: id } => window(*id, &|w| {
            w.z = top;
            shown(w);
        }),
        Action::SetState { window: id, state } => window(*id, &|w| w.state = *state),
        Action::Close { window: id } => d.windows.retain(|w| w.id != *id || !matches!(w.content, Content::Native(_))),
        Action::Closed { window: id } => d.windows.retain(|w| w.id != *id),
        Action::EnterSpace { space } if d.space(*space).is_some() => {
            if let Some(c) = d.clients.iter_mut().find(|c| c.id == me) {
                (c.space, c.focus) = (*space, None);
            }
        }
        _ => {}
    }
}

/// Shows a shell of this PC in a window. The same program has the recovery tools, which can do that too.
fn shell(window: WindowId, run: RunId, user: Option<u32>, tell: UnboundedSender<Tell>) -> Shown {
    let mut c = tokio::process::Command::new(std::env::var_os("HOTDESK_RECOVERY").unwrap_or("hotdesk-recovery".into()));
    c.args(["shell", &window.to_string()]).stdin(std::process::Stdio::null()).kill_on_drop(true);
    if let Some(u) = user {
        c.uid(u).gid(u);
    }
    Shown(tokio::spawn(async move {
        let error = match c.status().await {
            Ok(s) if s.success() => None,
            Ok(s) => Some(format!("Its window ended with {s}.")),
            Err(e) => Some(format!("It could not start: {e}.")),
        };
        let _ = tell.send(Tell::Ended { run, error });
    }))
}

impl Session {
    pub fn new(ctx: Arc<Ctx>, cfg: Config, speaker: Option<Speaker>) -> Self {
        Self {
            ctx,
            name: cfg.name.clone(),
            desk: DeskState::default(),
            me: 0,
            mine: VecDeque::new(),
            op: 0,
            trouble: Some("Connecting to the server.".into()),
            port: None,
            seen: 0,
            sent: None,
            hosts: HashMap::new(),
            live: watch::channel(0).0,
            runs: HashMap::new(),
            listening: HashMap::new(),
            locals: HashMap::new(),
            pc: Pc { leaves: cfg.session, ..Pc::default() },
            tells: false,
            airs: false,
            display: None,
            vrr: true,
            speaker,
            leaving: false,
            cfg,
            more: false,
            told: None,
            shells: HashMap::new(),
            meter: None,
            pace: None,
        }
    }

    pub async fn run(mut self, mut link: UnboundedReceiver<Event>, mut port: UnboundedReceiver<News>, mut tell: UnboundedReceiver<Tell>, mut asks: UnboundedReceiver<Ask>) {
        let mut look = tokio::time::interval(std::time::Duration::from_secs(5));
        while !(self.leaving && self.runs.is_empty()) {
            tokio::select! {
                // What the user does goes first.
                biased;
                Some(n) = port.recv() => self.porthole(n),
                e = link.recv() => match e {
                    Some(e) => self.link(e),
                    None => return,
                },
                Some(t) = tell.recv() => self.tell(t),
                Some(s) = heard(&mut self.speaker) => {
                    self.pc.sound = s;
                    self.report();
                }
                _ = look.tick() => self.look(),
                Some(m) = measured(&mut self.meter) => self.figures(m),
                Some(a) = asks.recv() => match a {
                    Ask::Status(to) => drop(to.send(self.status())),
                    Ask::Leave { now } => self.leave(now),
                },
            }
        }
    }

    /// Ends once no app runs here any more, because then all they wrote is on the server.
    fn leave(&mut self, now: bool) {
        tracing::info!("logging out, with {} apps open", self.runs.len());
        self.leaving = true;
        for run in self.shells.keys().copied().collect::<Vec<_>>() {
            self.shell_ended(run, None);
        }
        for r in self.runs.values() {
            let _ = r.order.send(if now { Order::Quit } else { Order::Stop });
        }
        if now && self.trouble.is_some() {
            // What they wrote can't reach the server. Whoever asked for this was told.
            for r in self.runs.values() {
                let _ = r.order.send(Order::Kill);
            }
        }
    }

    /// Tells the server what this PC has.
    fn report(&self) {
        if self.tells {
            self.ctx.link.send(ToServer::Pc(Box::new(self.pc.clone())));
        }
    }

    /// Tells the server about the shell and the storage of this PC, if there is news.
    fn look(&mut self) {
        let n = |x: &std::sync::atomic::AtomicU64| x.load(std::sync::atomic::Ordering::Relaxed);
        // Rounded, so that it isn't news all the time.
        let round = |b: u64| b.next_multiple_of(100_000_000);
        let stored = |now| Stored { now, next: self.cfg.next_storage(), used: round(n(&self.ctx.cache.used)), free: round(n(&self.ctx.cache.free)) };
        let local = Local { shell: true, storage: self.cfg.storage.map(stored) };
        if self.told != Some(local.clone()) && self.more && self.trouble.is_none() {
            self.ctx.link.send(ToServer::Local(local.clone()));
            self.told = Some(local);
        }
    }

    /// Shows the overlay or not, as the server says.
    fn overlay(&mut self, on: bool) {
        if on == self.meter.is_some() {
            return;
        }
        self.pace = None;
        self.meter = on.then(|| {
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            hotdesk_meter::watch(std::path::Path::new("/"), move |m| tx.send(m).is_ok());
            rx
        });
        // What happened until now doesn't count.
        figures::take(Default::default());
        self.port(p::FromSession::Watch(on));
        self.show();
    }

    fn figures(&self, machine: Machine) {
        if self.trouble.is_none() {
            let screen = self.pace.as_ref().filter(|p| p.0.elapsed().as_secs_f32() < 2.5).map(|p| p.1.clone());
            if self.airs {
                self.ctx.link.send(ToServer::Air(hotdesk_meter::air()));
            }
            self.ctx.link.send(ToServer::Figures(Box::new(Figures { machine, screen, reads: figures::take(self.ctx.link.rtt()) })));
        }
    }

    fn status(&self) -> Status {
        let s = &self.ctx.cache.stats;
        let n = |x: &std::sync::atomic::AtomicUsize| x.load(std::sync::atomic::Ordering::Relaxed);
        Status {
            name: self.name.clone(),
            server: self.ctx.link.server(),
            live: self.trouble.is_none(),
            trouble: self.trouble.clone(),
            rtt: self.ctx.link.rtt().as_secs_f64() * 1000.0,
            apps: self.runs.values().map(|r| r.app.clone()).collect(),
            chunks: [n(&s.fetched), n(&s.reused), n(&s.waited)],
        }
    }

    fn port(&self, m: p::FromSession) {
        if let Some(p) = &self.port {
            let _ = p.send(m);
        }
    }

    fn act(&mut self, a: Action) {
        if self.trouble.is_some() {
            return;
        }
        self.op += 1;
        self.ctx.link.send(ToServer::Do { op: self.op, action: a.clone() });
        // Places of a window that is being dragged follow each other quickly, and only the last one matters.
        self.mine.push_back((self.op, a));
    }

    // ---- The server ---------------------------------------------------------------------------------------------------

    fn link(&mut self, e: Event) {
        match e {
            Event::Live(w) => {
                tracing::info!("connected to {}", w.server);
                self.more = w.features.iter().any(|f| f == "local");
                self.ctx.reserves.store(w.features.iter().any(|f| f == "reserve"), std::sync::atomic::Ordering::Relaxed);
                self.ctx.packs.store(w.features.iter().any(|f| f == "packed"), std::sync::atomic::Ordering::Relaxed);
                self.airs = w.features.iter().any(|f| f == "wifi");
                self.tells = w.features.iter().any(|f| f == "pc");
                if !w.features.iter().any(|f| f == "figures") {
                    self.overlay(false);
                }
                (self.me, self.desk) = (w.you, w.desk);
                self.mine.clear();
                self.trouble = None;
                self.live.send_modify(|n| *n += 1);
                // Windows that went while nobody listened.
                let gone: Vec<WindowId> = self.desk.windows.iter().filter(|w| matches!(w.content, Content::Hosted { client, local, .. } if client == self.me && !self.locals.contains_key(&local) && !self.shells.keys().any(|r| shell_window(*r) == local))).map(|w| w.id).collect();
                for window in gone {
                    self.act(Action::Closed { window });
                }
                self.show();
                self.report();
                self.told = None;
                self.look();
                self.port(p::FromSession::Stalled(false));
                self.port(p::FromSession::Freeze(None));
                // The next message says which apps may go on, and until then all of them stay paused.
            }
            Event::Stalled(on) => self.port(p::FromSession::Stalled(on)),
            Event::Lost(t) => {
                let text = t.to_string();
                tracing::warn!("{text}");
                if self.trouble.as_ref() != Some(&text) {
                    self.port(p::FromSession::Freeze(Some(text.clone())));
                    self.trouble = Some(text);
                }
                for r in self.runs.values() {
                    r.procs.hold(true);
                }
                self.presence();
            }
            Event::Message(m) => self.message(m),
        }
    }

    fn message(&mut self, m: ToClient) {
        match m {
            ToClient::Desk(u) => {
                let me = self.desk.clients.iter().find(|c| c.id == self.me).cloned();
                let new = u.changes.iter().any(|c| matches!(c, Change::Window(w) if self.desk.window(w.id).is_none()));
                self.desk.apply(&u);
                if u.by == self.me {
                    self.mine.retain(|m| m.0 > u.op);
                }
                // Something else than a click on the window itself gave it the focus.
                let focus = self.desk.clients.iter().find(|c| c.id == self.me).and_then(|c| c.focus);
                self.show();
                if u.by == self.me && (u.op == 0 || new)
                    && let Some(f) = focus.filter(|f| me.is_none_or(|m| m.focus != Some(*f)) || new)
                {
                    self.port(p::FromSession::Focus(f));
                }
                if u.changes.iter().any(|c| matches!(c, Change::Client(c) if c.id == self.me)) {
                    self.presence();
                }
            }
            ToClient::StartApp(s) => {
                tracing::info!("starting {}", s.app);
                let id = s.run;
                if self.leaving {
                    return self.act(Action::Ended { run: id, error: None });
                }
                self.runs.insert(id, run::start(self.ctx.clone(), s));
                self.presence();
            }
            ToClient::Again { run, command } => {
                if let Some(r) = self.runs.get(&run) {
                    let _ = r.order.send(Order::Again(command));
                }
            }
            ToClient::StopApp { run } => {
                if let Some(r) = self.runs.get(&run) {
                    let _ = r.order.send(Order::Stop);
                }
            }
            ToClient::LostRuns { runs } => {
                for run in self.shells.keys().filter(|r| runs.contains(r)).copied().collect::<Vec<_>>() {
                    self.shell_ended(run, None);
                }
                for (id, r) in &self.runs {
                    if runs.contains(id) {
                        // It may run on another PC by now.
                        let _ = r.order.send(Order::Kill);
                    } else {
                        r.procs.hold(false);
                    }
                }
            }
            ToClient::CloseWindow { window } => {
                if let Some(Content::Hosted { local, run, .. }) = self.desk.window(window).map(|w| w.content) {
                    if self.shells.contains_key(&run) {
                        return self.shell_ended(run, None);
                    }
                    self.port(p::FromSession::CloseLocal { local });
                }
            }
            ToClient::Display(d) => {
                let d = p::Display { monitor: d.monitor, mode: d.mode.map(|m| p::Mode { w: m.w, h: m.h, rate: m.rate }), scale: d.scale };
                self.display = Some(d.clone());
                self.port(p::FromSession::Display(d));
            }
            ToClient::Vrr(on) => {
                self.vrr = on;
                self.port(p::FromSession::Vrr(on));
            }
            ToClient::Sound(c) => self.sound(sound::Do::Set(c)),
            ToClient::Leave => self.leave(false),
            ToClient::Overlay(on) => self.overlay(on),
            ToClient::OpenShell { run } => {
                if self.leaving {
                    return self.act(Action::Ended { run, error: None });
                }
                self.shells.insert(run, None);
                self.presence();
                self.act(Action::Opened { run, local: shell_window(run), title: format!("Terminal on {}", self.name), size: (700.0, 454.0 + 34.0) });
            }
            ToClient::Storage(s) => {
                if self.cfg.storage.is_some() {
                    if let Err(e) = self.cfg.save_storage(s) {
                        tracing::warn!("the choice of storage can't be saved: {e:#}");
                    }
                    self.look();
                }
            }
            // It is among the notices.
            ToClient::AskMove { .. } => {}
            ToClient::Welcome(_) | ToClient::Pending { .. } | ToClient::Refused { .. } | ToClient::Pong { .. } => {}
        }
    }

    /// What the next greeting tells the server, should the connection break now.
    fn presence(&self) {
        let running = |(id, r): (&RunId, &Run)| Running {
            run: *id,
            app: r.app.clone(),
            lease: None,
            windows: self.desk.windows.iter().filter(|w| matches!(w.content, Content::Hosted { run, .. } if run == *id)).map(|w| w.id).collect(),
        };
        let mut running: Vec<Running> = self.runs.iter().map(running).collect();
        running.extend(self.shells.keys().map(|r| Running { run: *r, app: "terminal".into(), lease: None, windows: vec![] }));
        let space = self.desk.clients.iter().find(|c| c.id == self.me).map(|c| c.space);
        self.ctx.link.update(|p| (p.running, p.space) = (running, space));
    }

    // ---- The screen ---------------------------------------------------------------------------------------------------

    /// Tells Porthole what this screen shows, and keeps a `ui-host` for each native part of it.
    fn show(&mut self) {
        let mut d = self.desk.clone();
        for (_, a) in &self.mine {
            predict(&mut d, self.me, a);
        }
        let Some(space) = d.clients.iter().find(|c| c.id == self.me).and_then(|c| d.space(c.space)) else { return };
        let mut wanted: Vec<(String, InstanceId)> = [("panel", Shell::Panel), ("launcher", Shell::Launcher), ("notices", Shell::Notices)].map(|(n, s)| (n.into(), s.instance(self.me))).into();
        if self.meter.is_some() {
            wanted.push(("overlay".into(), Shell::Overlay.instance(self.me)));
        }
        let mut windows = vec![];
        for w in d.windows.iter().filter(|w| w.space == space.id) {
            let kind = match w.content {
                Content::Native(i) => {
                    wanted.push((format!("window:{}", w.id), i));
                    p::WinKind::Native
                }
                Content::Hosted { client, run, .. } if client == self.me && self.shells.contains_key(&run) => {
                    if let Some(s @ None) = self.shells.get_mut(&run)
                        && self.port.is_some()
                    {
                        *s = Some(shell(w.id, run, self.ctx.user, self.ctx.tell.clone()));
                    }
                    p::WinKind::Native
                }
                Content::Hosted { client, local, .. } if client == self.me => p::WinKind::Local(local),
                Content::Hosted { client, .. } => {
                    let host = d.clients.iter().find(|c| c.id == client).map_or("another PC".into(), |c| c.name.clone());
                    let icon = d.apps.iter().find(|a| a.id == w.app).and_then(|a| a.icon).and_then(|h| run::picture(&self.ctx, h));
                    p::WinKind::Elsewhere { host, icon: icon.map(|i| i.to_string_lossy().into()) }
                }
            };
            windows.push(p::Win { id: w.id, title: w.title.clone(), kind, rect: rect(w.rect), z: w.z, state: state(w.state) });
        }
        let v = p::View { space: space.id, size: space.size, windows, seen: self.seen };
        if self.sent.as_ref() != Some(&v) {
            self.port(p::FromSession::View(v.clone()));
            self.sent = Some(v);
        }
        if self.port.is_none() {
            return;
        }
        self.hosts.retain(|t, _| wanted.iter().any(|w| w.0 == *t));
        for (t, i) in wanted {
            self.hosts.entry(t.clone()).or_insert_with(|| host::start(self.ctx.link.clone(), t, i, self.live.subscribe(), self.ctx.user));
        }
    }

    fn porthole(&mut self, n: News) {
        match n {
            News::Up(tx) => {
                self.port = Some(tx);
                if let Some(d) = self.display.clone() {
                    self.port(p::FromSession::Display(d));
                }
                self.port(p::FromSession::Vrr(self.vrr));
                (self.sent, self.seen) = (None, 0);
                if self.meter.is_some() {
                    self.port(p::FromSession::Watch(true));
                }
                match &self.trouble {
                    Some(t) => self.port(p::FromSession::Freeze(Some(t.clone()))),
                    None => self.port(p::FromSession::Freeze(None)),
                }
                for (run, path) in &self.listening {
                    self.port(p::FromSession::Listen { run: *run, path: path.clone() });
                }
                self.show();
            }
            News::Down => {
                self.port = None;
                self.hosts.clear();
                // Its Wayland windows went with it.
                for run in self.shells.keys().copied().collect::<Vec<_>>() {
                    self.shell_ended(run, None);
                }
                let all: Vec<u64> = self.locals.keys().copied().collect();
                all.into_iter().for_each(|l| self.gone(l));
            }
            News::Said(m) => {
                self.seen = m.serial;
                self.said(m.event);
                self.show();
            }
        }
    }

    fn window_of(&self, local: u64) -> Option<WindowId> {
        self.desk.windows.iter().find(|w| matches!(w.content, Content::Hosted { client, local: l, .. } if client == self.me && l == local)).map(|w| w.id)
    }

    fn gone(&mut self, local: u64) {
        self.locals.remove(&local);
        if let Some(window) = self.window_of(local) {
            self.act(Action::Closed { window });
        }
    }

    fn said(&mut self, e: p::Event) {
        match e {
            p::Event::Screen { w, h } => {
                self.ctx.link.update(|p| p.screen = (w, h));
                self.act(Action::Screen { w, h });
            }
            p::Event::Place { window, rect: r } => {
                // The one before it, if it is still on its way, doesn't need to be predicted any more.
                self.mine.retain(|m| !matches!(&m.1, Action::Place { window: w, .. } if *w == window));
                self.act(Action::Place { window, rect: Rect::new(r.x, r.y, r.w, r.h) });
            }
            p::Event::Raise { window } => self.act(Action::Raise { window }),
            p::Event::SetState { window, state } => {
                let state = match state {
                    p::State::Normal => WindowState::Normal,
                    p::State::Maximized => WindowState::Maximized,
                    p::State::Fullscreen => WindowState::Fullscreen,
                    p::State::Minimized => WindowState::Minimized,
                };
                self.act(Action::SetState { window, state });
            }
            p::Event::Close { window } => self.act(Action::Close { window }),
            p::Event::MoveHere { window } => self.act(Action::MoveHere { window }),
            p::Event::Opened { run, local, title, size } => {
                self.locals.insert(local, run);
                self.act(Action::Opened { run, local, title, size });
            }
            p::Event::Retitled { local, title } => {
                if let Some(window) = self.window_of(local) {
                    self.act(Action::Retitle { window, title });
                }
            }
            p::Event::Closed { local } => self.gone(local),
            p::Event::NextSpace { back } => {
                let mut d = self.desk.clone();
                self.mine.iter().for_each(|m| predict(&mut d, self.me, &m.1));
                let Some(now) = d.clients.iter().find(|c| c.id == self.me).map(|c| c.space) else { return };
                let n = d.spaces.len();
                if let Some(i) = d.spaces.iter().position(|s| s.id == now)
                    && n > 1
                {
                    self.act(Action::EnterSpace { space: d.spaces[(i + if back { n - 1 } else { 1 }) % n].id });
                }
            }
            p::Event::Frozen => {}
            p::Event::Pace(p) => {
                let s = Screen { shown: p.shown, drawn: p.drawn, gap: p.gap, wait: p.wait, compose: p.draw, rate: p.rate, vrr: p.vrr, direct: p.direct };
                self.pace = Some((Instant::now(), s));
            }
            p::Event::Monitors { all, look } => {
                let mode = |m: &p::Mode| Mode { w: m.w, h: m.h, rate: m.rate };
                self.pc.monitors = all.iter().map(|m| Monitor { id: m.id.clone(), name: m.name.clone(), modes: m.modes.iter().map(mode).collect() }).collect();
                self.pc.look = Some(Look { monitor: look.monitor, mode: mode(&look.mode), scale: look.scale });
                self.report();
            }
            p::Event::Volume(v) => self.sound(match v {
                p::Volume::Up => sound::Do::Step(5),
                p::Volume::Down => sound::Do::Step(-5),
                p::Volume::Mute => sound::Do::Toggle,
            }),
        }
    }

    fn sound(&self, d: sound::Do) {
        if let Some(s) = &self.speaker {
            let _ = s.orders.send(d);
        }
    }

    fn shell_ended(&mut self, run: RunId, error: Option<String>) {
        self.shells.remove(&run);
        self.act(Action::Ended { run, error });
        self.presence();
    }

    // ---- Apps here ----------------------------------------------------------------------------------------------------

    fn tell(&mut self, t: Tell) {
        match t {
            Tell::Listen { run, path } => {
                let path = path.to_string_lossy().into_owned();
                self.listening.insert(run, path.clone());
                self.port(p::FromSession::Listen { run, path });
            }
            Tell::CloseWindows { run } => {
                for (local, _) in self.locals.iter().filter(|l| *l.1 == run) {
                    self.port(p::FromSession::CloseLocal { local: *local });
                }
            }
            Tell::Picture => self.show(),
            Tell::Ended { run, error } if self.shells.contains_key(&run) => self.shell_ended(run, error),
            Tell::Ended { run, error } => {
                self.runs.remove(&run);
                self.listening.remove(&run);
                self.port(p::FromSession::Unlisten { run });
                self.locals.retain(|_, r| *r != run);
                self.act(Action::Ended { run, error });
                self.presence();
                self.show();
            }
        }
    }
}
