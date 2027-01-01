//! The one desktop that all clients share, as a plain state machine: an action goes in, changes and effects come out.
//! The server runs actions one after another, so everyone agrees on their order and the latest one wins.

use std::collections::{BTreeMap, HashMap};

use lift::*;
use serde::{Deserialize, Serialize};

/// Something the rest of the server has to do.
#[derive(Clone, Debug)]
pub enum Effect {
    StartNative { instance: InstanceId, app: String, file: Option<String> },
    StopNative { instance: InstanceId },
    Send { to: ClientId, message: ToClient },
    /// Start this run on a client.
    StartHosted { to: ClientId, run: RunId },
    /// Start its command once more, next to it.
    Again { to: ClientId, run: RunId, file: Option<String> },
    /// Show how busy everything is on this client, or stop that.
    Overlay { on: ClientId },
}

/// A question that only one client sees.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Prompt {
    pub id: u64,
    pub client: ClientId,
    pub text: String,
    pub kind: Ask,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Ask {
    /// Another client wants this app.
    GiveAway { window: WindowId, to: ClientId },
    /// The app is open elsewhere.
    Elsewhere { run: RunId },
}

/// What to start.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Order {
    /// Its entry in the launcher, or the name of a program that has none.
    pub app: String,
    /// Whoever it runs as.
    #[serde(default)]
    pub login: String,
    pub file: Option<String>,
    /// A command that someone typed, and the folder they were in.
    #[serde(default)]
    pub typed: Option<(Vec<String>, String)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub client: ClientId,
    #[serde(flatten)]
    pub order: Order,
    pub space: SpaceId,
    /// Where its first window goes, if it was somewhere before.
    pub rect: Option<Rect>,
    /// Who gets it once it has closed here.
    pub moving: Option<ClientId>,
    /// The files it runs with.
    #[serde(default)]
    pub system: Option<Hash>,
    /// Whether it ever had a window.
    #[serde(default)]
    pub shown: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Desk {
    pub state: DeskState,
    next: u64,
    /// Whose screen a space was made for.
    owners: BTreeMap<SpaceId, ClientId>,
    pub screens: BTreeMap<ClientId, (u32, u32)>,
    pub runs: BTreeMap<RunId, Run>,
    /// What each native app shows, so it opens again after a restart.
    pub files: BTreeMap<InstanceId, Option<String>>,
    /// Whose rights each native app has.
    #[serde(default)]
    pub whose: BTreeMap<InstanceId, String>,
    /// The login of each PC. The server fills this in.
    #[serde(skip)]
    pub logins: HashMap<ClientId, String>,
    /// Entries in the launcher that stand for something in another app: that app, and what to open in it.
    #[serde(skip)]
    pub links: HashMap<String, (String, String)>,
    pub prompts: Vec<Prompt>,
    /// Window sizes of native apps.
    #[serde(skip)]
    pub sizes: HashMap<String, (f32, f32)>,
    /// Where windows were before their space changed its size.
    #[serde(default)]
    fitted: BTreeMap<WindowId, Fitted>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
struct Fitted {
    size: (f32, f32),
    rect: Rect,
    /// Where that put it. If it is elsewhere, someone has moved it since.
    now: Rect,
}

type Out = (Vec<Change>, Vec<Effect>);

const BAR: f32 = 34.0;
/// The run of a shell on a PC. It has the icon and the name of the terminal.
const OWN_SHELL: &str = "terminal#pc";

/// The entry in the launcher that is no window.
pub const OVERLAY: &str = "performance";

/// The app that lends a run its name and its icon.
pub fn base(app: &str) -> &str {
    app.split_once('#').map_or(app, |p| p.0)
}

impl Desk {
    fn id(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    pub fn client(&self, id: ClientId) -> Option<&Client> {
        self.state.clients.iter().find(|c| c.id == id)
    }

    fn client_mut(&mut self, id: ClientId) -> Option<&mut Client> {
        self.state.clients.iter_mut().find(|c| c.id == id)
    }

    fn window_mut(&mut self, id: WindowId) -> Option<&mut Window> {
        self.state.windows.iter_mut().find(|w| w.id == id)
    }

    fn top(&self) -> u64 {
        self.state.windows.iter().map(|w| w.z).max().unwrap_or(0) + 1
    }

    fn online(&self, id: ClientId) -> bool {
        self.client(id).is_some_and(|c| c.online)
    }

    fn login(&self, id: ClientId) -> String {
        self.logins.get(&id).cloned().unwrap_or_default()
    }

    fn name(&self, id: ClientId) -> String {
        self.client(id).map_or_else(|| "another PC".into(), |c| c.name.clone())
    }

    // ---- Coming and going ---------------------------------------------------------------------------------------------

    /// A client is here. `running` are the apps it kept, paused, while it was away. Returns also those that can't go on.
    pub fn join(&mut self, id: ClientId, name: &str, screen: (u32, u32), space: Option<SpaceId>, running: &[RunId]) -> (Out, Vec<RunId>) {
        let mut out: Out = Default::default();
        self.screens.insert(id, screen);
        let before = space.or(self.client(id).map(|c| c.space)).filter(|s| self.state.space(*s).is_some());
        let mine = before.or_else(|| self.owners.iter().find(|o| *o.1 == id).map(|o| *o.0));
        let space = match mine {
            Some(s) => s,
            None => self.new_space(id, name.into(), &mut out),
        };
        // The window that its screen gives the keyboard to.
        let focus = self.state.windows.iter().filter(|w| w.space == space && w.state != WindowState::Minimized).max_by_key(|w| w.z).map(|w| w.id);
        let c = Client { id, name: name.into(), space, online: true, focus };
        self.put_client(c, &mut out);
        self.fit(&mut out);
        // What this client no longer runs is gone. What it runs and nobody here knows of can't go on.
        let gone: Vec<RunId> = self.runs.iter().filter(|(r, x)| x.client == id && !running.contains(r)).map(|r| *r.0).collect();
        for r in gone {
            self.end(r, &mut out);
        }
        let lost = running.iter().filter(|r| self.runs.get(r).is_none_or(|x| x.client != id)).copied().collect();
        (out, lost)
    }

    pub fn leave(&mut self, id: ClientId) -> Out {
        let mut out: Out = Default::default();
        self.prompts.retain(|p| p.client != id && !matches!(p.kind, Ask::GiveAway { to, .. } if to == id));
        if let Some(mut c) = self.client(id).cloned() {
            (c.online, c.focus) = (false, None);
            self.put_client(c, &mut out);
        }
        self.fit(&mut out);
        out
    }

    /// The device was removed for good.
    pub fn forget(&mut self, id: ClientId) -> Out {
        let mut out = self.leave(id);
        self.end_all(id, &mut out);
        self.state.clients.retain(|c| c.id != id);
        self.owners.retain(|_, c| *c != id);
        out.0.push(Change::ClientGone(id));
        out
    }

    /// Its apps run as someone else from now on, so those that run can't go on.
    pub fn relogin(&mut self, id: ClientId, login: &str) -> Out {
        let mut out: Out = Default::default();
        self.logins.insert(id, login.into());
        self.end_all(id, &mut out);
        out
    }

    fn end_all(&mut self, id: ClientId, out: &mut Out) {
        for r in self.runs.iter().filter(|r| r.1.client == id).map(|r| *r.0).collect::<Vec<_>>() {
            self.end(r, out);
        }
    }

    fn put_client(&mut self, c: Client, out: &mut Out) {
        match self.client_mut(c.id) {
            Some(x) if *x == c => return,
            Some(x) => *x = c.clone(),
            None => self.state.clients.push(c.clone()),
        }
        out.0.push(Change::Client(c));
    }

    fn new_space(&mut self, owner: ClientId, name: String, out: &mut Out) -> SpaceId {
        let id = self.id() as SpaceId;
        let (w, h) = self.screens.get(&owner).copied().unwrap_or((1280, 720));
        let s = Space { id, name, size: (w.max(320) as f32, h.max(240) as f32) };
        self.owners.insert(id, owner);
        self.state.spaces.push(s.clone());
        out.0.push(Change::Space(s));
        id
    }

    /// A space is as large as the screen that shows it, or the largest of several. Its windows come along.
    fn fit(&mut self, out: &mut Out) {
        for s in &mut self.state.spaces {
            let here = self.state.clients.iter().filter(|c| c.online && c.space == s.id).filter_map(|c| self.screens.get(&c.id));
            let Some((w, h)) = here.max_by_key(|s| s.0 as u64 * s.1 as u64) else { continue };
            let (old, new) = (s.size, ((*w).max(320) as f32, (*h).max(240) as f32));
            if old == new {
                continue;
            }
            s.size = new;
            out.0.push(Change::Space(s.clone()));
            for w in self.state.windows.iter_mut().filter(|w| w.space == s.id) {
                // From where the user has put it, so that going back and forth doesn't shift it.
                let f = self.fitted.get(&w.id).filter(|f| f.now == w.rect).copied().unwrap_or(Fitted { size: old, rect: w.rect, now: w.rect });
                let now = refit(f.rect, f.size, new);
                self.fitted.insert(w.id, Fitted { now, ..f });
                if w.rect != now {
                    w.rect = now;
                    out.0.push(Change::Window(w.clone()));
                }
            }
        }
    }

    // ---- Actions ------------------------------------------------------------------------------------------------------

    pub fn act(&mut self, by: ClientId, a: Action) -> Out {
        let mut out: Out = Default::default();
        self.run(by, a, &mut out);
        self.fit(&mut out);
        out
    }

    fn run(&mut self, by: ClientId, a: Action, out: &mut Out) {
        match a {
            Action::CreateSpace { name } => {
                let n = (1..).find(|n| !self.state.spaces.iter().any(|s| s.name == format!("Space {n}"))).unwrap();
                let id = self.new_space(by, clean(&name.unwrap_or(format!("Space {n}"))), out);
                self.run(by, Action::EnterSpace { space: id }, out);
            }
            Action::RenameSpace { space, name } => {
                if let Some(s) = self.state.spaces.iter_mut().find(|s| s.id == space) {
                    s.name = clean(&name);
                    out.0.push(Change::Space(s.clone()));
                }
            }
            Action::CloseSpace { space } => self.close_space(by, space, out),
            Action::EnterSpace { space } => {
                if self.state.space(space).is_some()
                    && let Some(mut c) = self.client(by).cloned()
                {
                    (c.space, c.focus) = (space, None);
                    self.put_client(c, out);
                }
            }
            Action::Screen { w, h } => {
                self.screens.insert(by, (w, h));
            }
            Action::Launch { app, file } => self.launch(by, app, file, out),
            Action::Place { window, rect } => {
                if [rect.x, rect.y, rect.w, rect.h].iter().all(|n| n.is_finite() && n.abs() < 100_000.0) && rect.w >= 1.0 && rect.h >= 1.0 {
                    self.change(window, out, |w| {
                        w.rect = rect;
                        if w.state == WindowState::Minimized {
                            w.state = WindowState::Normal;
                        }
                    });
                }
            }
            Action::Raise { window } => {
                let top = self.top();
                self.change(window, out, |w| {
                    w.z = top;
                    if w.state == WindowState::Minimized {
                        w.state = WindowState::Normal;
                    }
                });
                self.focus(by, window, out);
            }
            Action::SetState { window, state } => self.change(window, out, |w| w.state = state),
            Action::MoveToSpace { window, space } => {
                if self.state.space(space).is_some() {
                    let top = self.top();
                    self.change(window, out, |w| (w.space, w.z) = (space, top));
                    self.fitted.remove(&window);
                    if let Some(Content::Hosted { run, .. }) = self.state.window(window).map(|w| w.content)
                        && let Some(r) = self.runs.get_mut(&run)
                    {
                        r.space = space;
                    }
                }
            }
            Action::Close { window } => match self.state.window(window).map(|w| w.content) {
                Some(Content::Native(instance)) => {
                    self.remove_window(window, out);
                    out.1.push(Effect::StopNative { instance });
                }
                // Its app decides, because it may have something to ask first.
                Some(Content::Hosted { client, .. }) if self.online(client) => out.1.push(Effect::Send { to: client, message: ToClient::CloseWindow { window } }),
                Some(Content::Hosted { client, .. }) => {
                    let text = format!("It runs on {}, which is not connected.", self.name(client));
                    self.notice("This window can't be closed", &text, out);
                }
                None => {}
            },
            Action::Opened { run, local, title, size } => self.opened(by, run, local, title, size, out),
            Action::Retitle { window, title } => {
                let title = clean(&title);
                if self.hosted_by(window, by) {
                    self.change(window, out, |w| w.title = title);
                }
            }
            Action::Closed { window } => {
                if self.hosted_by(window, by) {
                    // Remembered in case the app opens on another client next.
                    if let Some((run, rect)) = self.state.window(window).and_then(|w| if let Content::Hosted { run, .. } = w.content { Some((run, w.rect)) } else { None })
                        && let Some(r) = self.runs.get_mut(&run)
                        && r.moving.is_some()
                    {
                        r.rect.get_or_insert(rect);
                    }
                    self.remove_window(window, out);
                }
            }
            Action::Ended { run, error } => {
                if self.runs.get(&run).is_some_and(|r| r.client == by) {
                    let r = self.end(run, out);
                    if let Some(e) = error {
                        let app = self.app_name(&r.order.app);
                        self.notice(&format!("{app} has stopped"), &e, out);
                    } else if let Some(to) = r.moving.filter(|to| self.online(*to)) {
                        self.start(to, r.order, r.space, r.rect, out);
                    }
                }
            }
            Action::MoveHere { window } => self.move_here(by, window, out),
            Action::AnswerMove { window, allow } => {
                let i = self.prompts.iter().position(|p| p.client == by && matches!(p.kind, Ask::GiveAway { window: w, .. } if w == window));
                let Some(i) = i else { return };
                let Ask::GiveAway { to, .. } = self.prompts.remove(i).kind else { return };
                if allow {
                    self.give(window, to, out);
                } else {
                    let text = format!("{} is still using it.", self.name(by));
                    self.tell(to, "Not moved", &text, out);
                }
            }
            Action::Dismiss { notice } => {
                self.prompts.retain(|p| p.id != notice || p.client != by);
                if self.state.notices.iter().any(|n| n.id == notice) {
                    self.state.notices.retain(|n| n.id != notice);
                    out.0.push(Change::NoticeGone(notice));
                }
            }
            Action::Notify { title, text } => self.notice(&title, &text, out),
        }
    }

    fn change(&mut self, id: WindowId, out: &mut Out, f: impl FnOnce(&mut Window)) {
        if let Some(w) = self.window_mut(id) {
            let before = w.clone();
            f(w);
            if *w != before {
                out.0.push(Change::Window(w.clone()));
            }
        }
    }

    fn focus(&mut self, by: ClientId, window: WindowId, out: &mut Out) {
        if let Some(mut c) = self.client(by).cloned() {
            c.focus = Some(window);
            self.put_client(c, out);
        }
    }

    fn hosted_by(&self, window: WindowId, by: ClientId) -> bool {
        self.state.window(window).is_some_and(|w| matches!(w.content, Content::Hosted { client, .. } if client == by))
    }

    fn remove_window(&mut self, id: WindowId, out: &mut Out) {
        if let Some(i) = self.state.windows.iter().position(|w| w.id == id) {
            if let Content::Native(i) = self.state.windows.remove(i).content {
                self.files.remove(&i);
                self.whose.remove(&i);
            }
            self.fitted.remove(&id);
            self.prompts.retain(|p| !matches!(p.kind, Ask::GiveAway { window, .. } if window == id));
            out.0.push(Change::WindowGone(id));
        }
    }

    fn end(&mut self, run: RunId, out: &mut Out) -> Run {
        let all: Vec<_> = self.state.windows.iter().filter(|w| matches!(w.content, Content::Hosted { run: r, .. } if r == run)).map(|w| w.id).collect();
        for w in all {
            self.remove_window(w, out);
        }
        self.prompts.retain(|p| !matches!(p.kind, Ask::Elsewhere { run: r, .. } if r == run));
        self.runs.remove(&run).expect("looked up by the caller")
    }

    /// For everyone.
    pub fn notice(&mut self, title: &str, text: &str, out: &mut Out) {
        let n = Notice { id: self.id(), title: clean(title), text: clean(text) };
        self.state.notices.push(n.clone());
        out.0.push(Change::Notice(n));
        if self.state.notices.len() > 50 {
            out.0.push(Change::NoticeGone(self.state.notices.remove(0).id));
        }
    }

    /// For one client. Notices are shared, so this says whom it is for if there are others.
    fn tell(&mut self, to: ClientId, title: &str, text: &str, out: &mut Out) {
        let others = self.state.clients.iter().any(|c| c.online && c.id != to);
        let title = if others { format!("{}: {title}", self.name(to)) } else { title.into() };
        self.notice(&title, text, out);
    }

    fn app_name(&self, app: &str) -> String {
        self.state.apps.iter().find(|a| a.id == base(app)).map_or_else(|| base(app).into(), |a| a.name.clone())
    }

    fn close_space(&mut self, by: ClientId, space: SpaceId, out: &mut Out) {
        let Some(other) = self.state.spaces.iter().find(|s| s.id != space).map(|s| s.id) else { return };
        if self.state.space(space).is_none() {
            return;
        }
        if self.state.windows.iter().any(|w| w.space == space && matches!(w.content, Content::Hosted { .. })) {
            return self.tell(by, "The space is still in use", "Close the apps in it first.", out);
        }
        for w in self.state.windows.iter().filter(|w| w.space == space).map(|w| w.id).collect::<Vec<_>>() {
            self.run(by, Action::Close { window: w }, out);
        }
        for c in self.state.clients.iter().filter(|c| c.space == space).cloned().collect::<Vec<_>>() {
            // Back to one's own space, if there is one.
            let own = self.owners.iter().find(|o| *o.1 == c.id && *o.0 != space).map_or(other, |o| *o.0);
            self.put_client(Client { space: own, focus: None, ..c }, out);
        }
        self.state.spaces.retain(|s| s.id != space);
        self.owners.remove(&space);
        out.0.push(Change::SpaceGone(space));
    }

    // ---- Apps ---------------------------------------------------------------------------------------------------------

    fn launch(&mut self, by: ClientId, app: String, file: Option<String>, out: &mut Out) {
        let login = self.login(by);
        let mine = |id: &str| crate::apps::owner(id).is_none_or(|o| o == login);
        let find = |app: &str| self.state.apps.iter().find(|a| a.id == app && mine(&a.id)).cloned();
        let Some(a) = find(&app) else {
            return self.tell(by, "Not installed", &format!("There is no app called {}.", clean(&app)), out);
        };
        let (a, app, file) = match self.links.get(&app).and_then(|(to, what)| Some((find(to)?, what))) {
            Some((to, what)) => (to.clone(), to.id, Some(what.clone())),
            None => (a, app, file),
        };
        let Some(space) = self.client(by).map(|c| c.space) else { return };
        if a.id == OVERLAY {
            return out.1.push(Effect::Overlay { on: by });
        }
        if a.native {
            let instance = self.id();
            let id = self.id();
            let size = self.sizes.get(&a.id).copied().unwrap_or((640.0, 440.0));
            let rect = self.spot(space, (size.0, size.1 + BAR));
            let w = Window { id, space, app: a.id.clone(), title: a.name, content: Content::Native(instance), rect, z: self.top(), state: WindowState::Normal };
            self.state.windows.push(w.clone());
            self.files.insert(instance, file.clone());
            self.whose.insert(instance, login);
            out.0.push(Change::Window(w));
            out.1.push(Effect::StartNative { instance, app: a.id, file });
            return self.focus(by, id, out);
        }
        // Few programs can share their files with a second copy of themselves.
        match self.runs.iter().find(|r| r.1.order.app == app && r.1.order.login == login).map(|r| (*r.0, r.1.client, r.1.shown)) {
            Some((run, host, shown)) if host == by => {
                let window = self.state.windows.iter().any(|w| matches!(w.content, Content::Hosted { run: r, .. } if r == run));
                // Some go on without a window, and show one if they are started again. If it never had any, it is still starting.
                if file.is_some() || shown && !window {
                    out.1.push(Effect::Again { to: by, run, file });
                }
                if let Some(w) = self.state.windows.iter().find(|w| matches!(w.content, Content::Hosted { run: r, .. } if r == run)).map(|w| w.id) {
                    self.run(by, Action::MoveToSpace { window: w, space }, out);
                    self.run(by, Action::Raise { window: w }, out);
                }
            }
            Some((run, host, _)) => {
                let away = if self.online(host) { "" } else { ", which is not connected" };
                let text = format!("{} is open on {}{away}.", a.name, self.name(host));
                self.prompts.retain(|p| p.client != by || !matches!(p.kind, Ask::Elsewhere { .. }));
                let id = self.id();
                self.prompts.push(Prompt { id, client: by, text, kind: Ask::Elsewhere { run } });
            }
            None => self.start(by, Order { app, login, file, typed: None }, space, None, out),
        }
    }

    fn start(&mut self, to: ClientId, order: Order, space: SpaceId, rect: Option<Rect>, out: &mut Out) {
        let run = self.id();
        self.runs.insert(run, Run { client: to, order, space, rect, moving: None, system: None, shown: false });
        out.1.push(Effect::StartHosted { to, run });
    }

    /// Starts a command that someone typed in a terminal, on the PC in front of them.
    pub fn typed(&mut self, by: ClientId, command: Vec<String>, folder: String) -> Out {
        let mut out: Out = Default::default();
        let Some(space) = self.client(by).filter(|c| c.online).map(|c| c.space) else { return out };
        let app = command.first().map_or("", |c| c.rsplit('/').next().unwrap_or(c)).replace('#', "");
        let order = Order { app: clean(&app), login: self.login(by), file: None, typed: Some((command, folder)) };
        self.start(by, order, space, None, &mut out);
        out
    }

    /// A shell on that PC. The server only knows that there is a window.
    pub fn shell_of(&mut self, c: ClientId) -> Out {
        let mut out: Out = Default::default();
        let Some(space) = self.client(c).filter(|c| c.online).map(|c| c.space) else { return out };
        let run = self.id();
        self.runs.insert(run, Run { client: c, order: Order { app: OWN_SHELL.into(), login: self.login(c), ..Order::default() }, space, rect: None, moving: None, system: None, shown: false });
        out.1.push(Effect::Send { to: c, message: ToClient::OpenShell { run } });
        out
    }

    /// Answers to [`Ask::Elsewhere`].
    pub fn answer_elsewhere(&mut self, by: ClientId, prompt: u64, move_it: bool) -> Out {
        let mut out: Out = Default::default();
        let Some(i) = self.prompts.iter().position(|p| p.id == prompt && p.client == by) else { return out };
        let Ask::Elsewhere { run } = self.prompts[i].kind else { return out };
        self.prompts.remove(i);
        if !move_it {
            return out;
        }
        if self.runs.get(&run).is_some_and(|r| !self.online(r.client)) {
            self.take(by, run, &mut out);
        } else if let Some(w) = self.state.windows.iter().find(|w| matches!(w.content, Content::Hosted { run: r, .. } if r == run)).map(|w| w.id) {
            self.move_here(by, w, &mut out);
        }
        out
    }

    fn move_here(&mut self, by: ClientId, window: WindowId, out: &mut Out) {
        let Some(w) = self.state.window(window).cloned() else { return };
        let Content::Hosted { client: host, run, .. } = w.content else { return };
        let Some(r) = self.runs.get(&run).filter(|_| host != by) else { return };
        if r.order.app == OWN_SHELL {
            return self.tell(by, "Not moved", &format!("It is a shell of {}, and stays there.", self.name(host)), out);
        }
        if r.order.login != self.login(by) {
            let text = format!("It runs as {}, and this PC is linked to {}.", r.order.login, self.login(by));
            return self.tell(by, "Not moved", &text, out);
        }
        if !self.online(host) {
            return self.take(by, run, out);
        }
        if self.prompts.iter().any(|p| matches!(p.kind, Ask::GiveAway { window: x, .. } if x == window)) {
            return;
        }
        let text = format!("{} wants to move {} to their PC. It closes here and opens there.", self.name(by), self.app_name(&w.app));
        let id = self.id();
        self.prompts.push(Prompt { id, client: host, text, kind: Ask::GiveAway { window, to: by } });
        out.1.push(Effect::Send { to: host, message: ToClient::AskMove { window, who: self.name(by) } });
    }

    /// Starts an app here whose PC is gone. If that comes back, the app closes there.
    fn take(&mut self, by: ClientId, run: RunId, out: &mut Out) {
        let rect = self.state.windows.iter().find(|w| matches!(w.content, Content::Hosted { run: r, .. } if r == run)).map(|w| w.rect);
        let r = self.end(run, out);
        self.start(by, r.order, r.space, rect, out);
    }

    fn give(&mut self, window: WindowId, to: ClientId, out: &mut Out) {
        let Some(w) = self.state.window(window).cloned() else { return };
        let Content::Hosted { client, run, .. } = w.content else { return };
        if let Some(r) = self.runs.get_mut(&run) {
            (r.moving, r.rect) = (Some(to), Some(w.rect));
            out.1.push(Effect::Send { to: client, message: ToClient::StopApp { run } });
        }
    }

    fn opened(&mut self, by: ClientId, run: RunId, local: u64, title: String, size: (f32, f32), out: &mut Out) {
        let content = Content::Hosted { client: by, run, local };
        let Some(r) = self.runs.get_mut(&run).filter(|r| r.client == by) else { return };
        if !(size.0.is_finite() && size.1.is_finite()) || self.state.windows.iter().any(|w| w.content == content) {
            return;
        }
        r.shown = true;
        let (space, app, before) = (r.space, r.order.app.clone(), r.rect.take());
        let size = (size.0.clamp(1.0, 20_000.0), size.1.clamp(1.0, 20_000.0));
        let rect = before.unwrap_or_else(|| self.spot(space, size));
        let title = if title.is_empty() { self.app_name(&app) } else { clean(&title) };
        let w = Window { id: self.id(), space, app: base(&app).into(), title, content, rect, z: self.top(), state: WindowState::Normal };
        self.state.windows.push(w.clone());
        let id = w.id;
        out.0.push(Change::Window(w));
        self.focus(by, id, out);
    }

    /// A place for a new window: in the middle, then further down and to the right of others there.
    fn spot(&self, space: SpaceId, size: (f32, f32)) -> Rect {
        let (sw, sh) = self.state.space(space).map_or((1280.0, 720.0), |s| s.size);
        let (w, h) = (size.0.min(sw), size.1.min(sh));
        let (x0, y0) = (((sw - w) / 2.0).floor(), ((sh - h) / 2.4).floor());
        let (rx, ry) = ((sw - w).max(1.0), (sh - h).max(1.0));
        let at = |i: usize| Rect::new((x0 + i as f32 * 34.0) % rx, (y0 + i as f32 * 34.0) % ry, w, h);
        let taken = |r: &Rect| self.state.windows.iter().any(|o| o.space == space && (o.rect.x - r.x).abs() < 20.0 && (o.rect.y - r.y).abs() < 20.0);
        (0..12).map(at).find(|r| !taken(r)).unwrap_or_else(|| at(0))
    }

    /// Everyone is gone after a restart. Returns the native apps to start again.
    pub fn wake(&mut self) -> Vec<(InstanceId, String, Option<String>)> {
        self.prompts.clear();
        for c in &mut self.state.clients {
            (c.online, c.focus) = (false, None);
        }
        let native = self.state.windows.iter().filter_map(|w| if let Content::Native(i) = w.content { Some((i, w.app.clone())) } else { None });
        native.map(|(i, app)| (i, app, self.files.get(&i).cloned().flatten())).collect()
    }
}

/// Where a window goes when its space gets another size. At the edges it stays there, and elsewhere it keeps its size
/// and its place among the others, as far as there is room.
fn refit(r: Rect, from: (f32, f32), to: (f32, f32)) -> Rect {
    if from == to {
        return r;
    }
    let one = |at: f32, len: f32, from: f32, to: f32, tall: bool| {
        let (start, end) = (at <= 1.0, at + len >= from - 1.0);
        if start && end {
            return (0.0, to);
        }
        // Half of the screen stays half of it.
        let len = if tall && (start || end) { (len * to / from).round() } else { len.min(to) };
        let room = from - len.max(1.0);
        let part = if end { 1.0 } else if start || room <= 0.0 { 0.0 } else { (at / room).clamp(0.0, 1.0) };
        ((part * (to - len)).round().max(0.0), len)
    };
    let (y, h) = one(r.y, r.h, from.1, to.1, false);
    let (x, w) = one(r.x, r.w, from.0, to.0, r.y <= 1.0 && r.y + r.h >= from.1 - 1.0);
    Rect::new(x, y, w, h)
}

/// Text from outside, cut to a sensible length.
fn clean(s: &str) -> String {
    s.chars().filter(|c| !c.is_control()).take(300).collect::<String>().trim().into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desk() -> Desk {
        let mut d = Desk { logins: [(1, "kim".into()), (2, "kim".into()), (3, "alex".into())].into(), ..Desk::default() };
        for (id, native) in [("files", true), ("firefox", false)] {
            d.state.apps.push(App { id: id.into(), name: id.to_uppercase(), summary: String::new(), icon: None, native });
        }
        d.join(1, "Desk PC", (1920, 1036), None, &[]);
        d.join(2, "Laptop", (1366, 724), None, &[]);
        d
    }

    fn launch(d: &mut Desk, by: ClientId) -> RunId {
        let (_, e) = d.act(by, Action::Launch { app: "firefox".into(), file: None });
        let Effect::StartHosted { to, run } = e[0] else { panic!("{e:?}") };
        assert_eq!(to, by);
        run
    }

    fn open(d: &mut Desk, by: ClientId, run: RunId) -> WindowId {
        d.act(by, Action::Opened { run, local: 1, title: "Start page".into(), size: (900.0, 600.0) });
        d.state.windows.last().unwrap().id
    }

    /// Clients follow changes alone, so those must add up to the same state.
    #[test]
    fn changes_are_complete() {
        let mut d = desk();
        let mut mirror = d.state.clone();
        let mut run = 0;
        let acts: Vec<Box<dyn Fn(RunId, &Desk) -> (ClientId, Action)>> = vec![
            Box::new(|_, _| (1, Action::Launch { app: "files".into(), file: None })),
            Box::new(|_, d| (2, Action::EnterSpace { space: d.state.spaces[0].id })),
            Box::new(|_, d| (2, Action::Place { window: d.state.windows[0].id, rect: Rect::new(5.0, 5.0, 300.0, 300.0) })),
            Box::new(|_, _| (2, Action::CreateSpace { name: None })),
            Box::new(|_, _| (1, Action::Launch { app: "firefox".into(), file: None })),
            Box::new(|r, _| (1, Action::Opened { run: r, local: 3, title: "x".into(), size: (500.0, 400.0) })),
            Box::new(|_, d| (2, Action::MoveHere { window: d.state.windows[1].id })),
            Box::new(|_, d| (1, Action::AnswerMove { window: d.state.windows[1].id, allow: false })),
            Box::new(|_, d| (1, Action::SetState { window: d.state.windows[0].id, state: WindowState::Minimized })),
            Box::new(|_, d| (1, Action::Raise { window: d.state.windows[0].id })),
            Box::new(|r, _| (1, Action::Ended { run: r, error: Some("crash".into()) })),
            Box::new(|_, d| (2, Action::Dismiss { notice: d.state.notices[0].id })),
            Box::new(|_, d| (2, Action::CloseSpace { space: d.state.spaces[2].id })),
            Box::new(|_, d| (2, Action::Close { window: d.state.windows[0].id })),
        ];
        for (i, a) in acts.iter().enumerate() {
            let (by, a) = a(run, &d);
            let (changes, effects) = d.act(by, a);
            if let Some(Effect::StartHosted { run: r, .. }) = effects.first() {
                run = *r;
            }
            mirror.apply(&DeskUpdate { seq: 0, by, op: 0, changes });
            assert_eq!(mirror, d.state, "after step {i}");
        }
        assert!(d.state.windows.is_empty() && d.state.spaces.len() == 2);
    }

    #[test]
    fn a_space_follows_the_screen_that_shows_it() {
        let mut d = desk();
        let laptop = d.client(2).unwrap().space;
        let place = |d: &mut Desk, r: Rect| {
            d.act(2, Action::Launch { app: "files".into(), file: None });
            let window = d.state.windows.last().unwrap().id;
            d.act(2, Action::Place { window, rect: r });
        };
        let before = [
            Rect::new(0.0, 0.0, 683.0, 724.0),
            Rect::new(683.0, 0.0, 683.0, 724.0),
            Rect::new(100.0, 50.0, 600.0, 400.0),
            Rect::new(0.0, 0.0, 1366.0, 724.0),
            Rect::new(1066.0, 624.0, 300.0, 100.0),
        ];
        before.iter().for_each(|r| place(&mut d, *r));
        let rects = |d: &Desk| d.state.windows.iter().map(|w| w.rect).collect::<Vec<_>>();
        let mut mirror = d.state.clone();
        d.leave(2);
        assert_eq!(d.state.space(laptop).unwrap().size, (1366.0, 724.0), "nobody looks");
        mirror.apply(&DeskUpdate { seq: 0, by: 2, op: 0, changes: vec![Change::Client(d.client(2).unwrap().clone())] });
        let (changes, _) = d.act(1, Action::EnterSpace { space: laptop });
        mirror.apply(&DeskUpdate { seq: 0, by: 1, op: 0, changes });
        assert_eq!(mirror, d.state);
        assert_eq!(d.state.space(laptop).unwrap().size, (1920.0, 1036.0));
        let now = rects(&d);
        assert_eq!(now[0], Rect::new(0.0, 0.0, 960.0, 1036.0));
        assert_eq!(now[1], Rect::new(960.0, 0.0, 960.0, 1036.0));
        assert_eq!((now[2].w, now[2].h), (600.0, 400.0));
        assert!(now[2].x > 100.0 && now[2].y > 50.0);
        assert_eq!(now[3], Rect::new(0.0, 0.0, 1920.0, 1036.0));
        assert_eq!(now[4], Rect::new(1620.0, 936.0, 300.0, 100.0));
        // With both there, the larger screen counts.
        d.join(2, "Laptop", (1366, 724), None, &[]);
        assert_eq!(rects(&d), now);
        // One is moved there, and the others are where they were once only the small one is left.
        let window = d.state.windows[2].id;
        d.act(1, Action::Place { window, rect: Rect::new(900.0, 600.0, 1500.0, 300.0) });
        d.act(1, Action::CreateSpace { name: None });
        assert_eq!(d.state.space(laptop).unwrap().size, (1366.0, 724.0));
        let after = rects(&d);
        assert_eq!([after[0], after[1], after[3], after[4]], [before[0], before[1], before[3], before[4]]);
        assert!(after[2].x >= 0.0 && after[2].x + after[2].w <= 1366.0, "{:?}", after[2]);
    }

    #[test]
    fn an_app_moves_only_with_permission_and_after_it_has_closed() {
        let mut d = desk();
        let run = launch(&mut d, 1);
        let w = open(&mut d, 1, run);
        d.act(1, Action::Place { window: w, rect: Rect::new(7.0, 8.0, 900.0, 600.0) });
        // Nobody else can pretend to run it.
        d.act(2, Action::Retitle { window: w, title: "mine".into() });
        d.act(2, Action::Ended { run, error: None });
        assert_eq!(d.state.window(w).unwrap().title, "Start page");

        let (_, e) = d.act(2, Action::MoveHere { window: w });
        assert!(matches!(&e[0], Effect::Send { to: 1, message: ToClient::AskMove { .. } }));
        let (_, e) = d.act(2, Action::AnswerMove { window: w, allow: true });
        assert!(e.is_empty(), "only the host can agree");
        let (_, e) = d.act(1, Action::AnswerMove { window: w, allow: true });
        assert!(matches!(&e[..], [Effect::Send { to: 1, message: ToClient::StopApp { run: r } }] if *r == run));
        d.act(1, Action::Closed { window: w });
        let (_, e) = d.act(1, Action::Ended { run, error: None });
        let Effect::StartHosted { to: 2, run: new } = e[0] else { panic!("{e:?}") };
        let w = open(&mut d, 2, new);
        assert_eq!(d.state.window(w).unwrap().rect.x, 7.0);
    }

    #[test]
    fn an_app_open_elsewhere_is_offered() {
        let mut d = desk();
        let run = launch(&mut d, 1);
        open(&mut d, 1, run);
        let (c, e) = d.act(2, Action::Launch { app: "firefox".into(), file: None });
        assert!(c.is_empty() && e.is_empty());
        let p = d.prompts[0].id;
        let (_, e) = d.answer_elsewhere(2, p, false);
        assert!(e.is_empty() && d.prompts.is_empty());
        // Someone else has their own.
        d.join(3, "Tablet", (800, 600), None, &[]);
        let other = launch(&mut d, 3);
        assert_eq!(d.runs[&other].order.login, "alex");
        let w = d.state.windows[0].id;
        assert!(d.act(3, Action::MoveHere { window: w }).1.is_empty(), "it would open with other files");
        // Its PC is gone, and nobody can be asked there.
        d.leave(1);
        d.act(2, Action::Launch { app: "firefox".into(), file: None });
        let p = d.prompts[0].id;
        let (_, e) = d.answer_elsewhere(2, p, true);
        assert!(matches!(e[..], [Effect::StartHosted { to: 2, .. }]), "{e:?}");
        assert_eq!(d.join(1, "Desk PC", (1920, 1036), None, &[run]).1, [run]);
    }

    #[test]
    fn an_app_without_a_window_is_asked_for_one() {
        let mut d = desk();
        d.state.apps.push(App { id: "kim/game".into(), name: "Game".into(), summary: String::new(), icon: None, native: false });
        d.links = [("kim/game".into(), ("firefox".into(), "fox://1".into()))].into();
        let go = |d: &mut Desk, app: &str| d.act(1, Action::Launch { app: app.into(), file: None }).1;
        let run = launch(&mut d, 1);
        assert!(go(&mut d, "firefox").is_empty(), "it is still starting");
        let w = open(&mut d, 1, run);
        assert!(go(&mut d, "firefox").is_empty(), "its window is raised");
        assert!(matches!(&go(&mut d, "kim/game")[..], [Effect::Again { to: 1, run: r, file: Some(f) }] if *r == run && f == "fox://1"));
        d.act(1, Action::Closed { window: w });
        assert!(matches!(&go(&mut d, "firefox")[..], [Effect::Again { file: None, .. }]));
        d.act(1, Action::Ended { run, error: None });
        let e = go(&mut d, "kim/game");
        let Effect::StartHosted { run, .. } = e[0] else { panic!("{e:?}") };
        assert_eq!((d.runs[&run].order.app.as_str(), d.runs[&run].order.file.as_deref()), ("firefox", Some("fox://1")));
    }

    #[test]
    fn apps_in_a_home_folder_are_for_its_login() {
        let mut d = desk();
        d.join(3, "Tablet", (800, 600), None, &[]);
        d.state.apps.push(App { id: "alex/game".into(), name: "Game".into(), summary: String::new(), icon: None, native: false });
        let go = |by| Action::Launch { app: if by == 3 || by == 1 { "alex/game".into() } else { String::new() }, file: None };
        assert!(d.act(1, go(1)).1.is_empty());
        assert_eq!(d.act(3, go(3)).1.len(), 1);
        let (_, e) = d.typed(1, vec!["./Tool.AppImage".into(), "-x".into()], "/home/kim".into());
        let Effect::StartHosted { run, .. } = e[0] else { panic!() };
        assert_eq!((d.runs[&run].order.app.as_str(), d.runs[&run].order.login.as_str()), ("Tool.AppImage", "kim"));
    }

    #[test]
    fn a_client_that_returns_keeps_what_it_still_runs() {
        let mut d = desk();
        let a = launch(&mut d, 1);
        open(&mut d, 1, a);
        d.leave(1);
        assert!(!d.client(1).unwrap().online && d.state.windows.len() == 1, "its windows stay, as placeholders");
        let d2: Desk = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
        assert_eq!(d2.state, d.state);
        let (_, lost) = d.join(1, "Desk PC", (1920, 1036), None, &[a, 999]);
        assert_eq!((lost, d.state.windows.len()), (vec![999], 1));
        d.leave(1);
        d.join(1, "Desk PC", (1920, 1036), None, &[]);
        assert!(d.state.windows.is_empty());
    }
}
