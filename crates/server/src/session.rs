//! Connections, and everything that joins them to the desk.

use std::{
    any::Any,
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use dmfl_sdk::scene::{Down, Up, decode, encode};
use hotdesk_store::{length, pack};
use lift::{
    auth::{self, Side},
    quinn::{Connection, RecvStream, SendStream},
    *,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::{
    apps::Apps,
    desk::{Desk, Effect},
    disk::{load, store},
    homes::Homes,
    logins,
    native::{After, Ask, Natives, Resized, Running, ShellState, poster},
    overlay::{Overlays, Traffic},
    pcs::Known,
    system::System,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Device {
    pub client: ClientId,
    pub name: String,
    pub approved: bool,
    pub seen: i64,
    /// Who it is on the server: whose home folder it sees, and whose rights it has.
    #[serde(default)]
    pub login: Option<String>,
    /// How its monitors are to be used.
    #[serde(default)]
    pub display: Display,
    /// Its screen never waits for a game.
    #[serde(default)]
    pub steady: bool,
}

/// Whether a PC may come in.
enum Entry {
    Pending,
    /// It may, but not yet, and this is why.
    Refused(&'static str),
    In(ClientId, Login),
}

pub struct Server {
    pub data: PathBuf,
    pub name: String,
    pub me: Identity,
    pub token: Option<String>,
    pub desk: Mutex<Desk>,
    pub links: Mutex<HashMap<ClientId, (Connection, UnboundedSender<ToClient>)>>,
    pub devices: Mutex<BTreeMap<String, Device>>,
    /// Those that are here and have told what they have.
    pub pcs: Mutex<BTreeMap<ClientId, Known>>,
    /// What the PCs that are here can do.
    features: Mutex<HashMap<ClientId, Vec<String>>>,
    /// Logins that can use `sudo`, as of the last look.
    admins: Mutex<HashSet<String>>,
    pub overlays: Mutex<Overlays>,
    pub traffic: Mutex<HashMap<ClientId, Arc<Traffic>>>,
    pub natives: Natives,
    pub homes: Homes,
    pub system: System,
    pub apps: Apps,
    /// Held while an app is about to use a version of the system that nobody else may be using.
    starting: Mutex<()>,
    /// The desk differs from what is on disk.
    unsaved: tokio::sync::Notify,
    pub weak: std::sync::Weak<Server>,
}

impl Server {
    pub fn open(data: PathBuf, name: String, token: Option<String>) -> Result<Arc<Self>> {
        crate::init::private(&data)?;
        let me = Identity::load_or_create(&data)?;
        let natives = Natives::new()?;
        let system = System::open(data.join("system"), Path::new("/"))?;
        let devices: BTreeMap<String, Device> = load(&data.join("devices.json"))?;
        let mut desk: Desk = load(&data.join("desk.json"))?;
        let again = desk.wake();
        desk.logins = devices.values().filter_map(|d| Some((d.client, d.login.clone()?))).collect();
        let homes = Homes::default();
        for (run, r) in &desk.runs {
            if let Some(l) = logins::find(&r.order.login) {
                homes.begin(*run, r.client, l);
            }
        }
        let s = Arc::new_cyclic(|weak| Self {
            name,
            me,
            token: token.filter(|t| !t.is_empty()),
            desk: Mutex::new(desk),
            links: Mutex::default(),
            devices: Mutex::new(devices),
            pcs: Mutex::default(),
            features: Mutex::default(),
            admins: Mutex::default(),
            overlays: Mutex::default(),
            traffic: Mutex::default(),
            natives,
            homes,
            system,
            apps: Apps::default(),
            starting: Mutex::default(),
            unsaved: tokio::sync::Notify::new(),
            weak: weak.clone(),
            data,
        });
        s.refresh_apps();
        for (i, app, file) in again {
            s.start_native(i, &app, file);
        }
        Ok(s)
    }

    /// Housekeeping that goes on as long as the server does.
    pub async fn tend(self: Arc<Self>) {
        let s = self.clone();
        tokio::spawn(async move {
            loop {
                s.unsaved.notified().await;
                tokio::time::sleep(Duration::from_millis(500)).await;
                s.save();
            }
        });
        let s = self.clone();
        std::thread::spawn(move || s.watch());
        loop {
            // The clock.
            let left = 60 - chrono::Utc::now().timestamp() % 60;
            tokio::time::sleep(Duration::from_secs(left as u64)).await;
            self.refresh_shells();
        }
    }

    /// Notices apps and logins that come and go, and reads new files before someone waits for them.
    fn watch(&self) {
        let look = || {
            let all = logins::all();
            let files = ["/etc/passwd", "/etc/group", "/usr/bin", "/usr/lib"].map(PathBuf::from);
            let when: Vec<_> = crate::apps::places(&all).into_iter().chain(files).map(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()).collect();
            (all, when)
        };
        let mut before = None;
        loop {
            let now = look();
            // Whatever pacman does is only of interest once it is done.
            if before.as_ref() != Some(&now) && !crate::system::busy() {
                self.refresh_apps();
                if let Err(e) = self.system.now() {
                    tracing::error!("reading the system: {e:#}");
                }
                before = Some(now);
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    }

    pub fn save(&self) {
        let desk = self.desk.lock().unwrap().clone();
        if let Err(e) = store(&self.data.join("desk.json"), &desk) {
            tracing::error!("the desk can't be saved: {e:#}");
        }
    }

    /// Takes the list of apps over into the desk.
    pub fn refresh_apps(&self) {
        let all = logins::all();
        *self.admins.lock().unwrap() = all.iter().map(|l| l.name.clone()).filter(|n| logins::is_admin(n)).collect();
        self.apps.refresh(&all);
        let native = self.natives.catalog();
        let sizes = native.iter().map(|(a, s)| (a.id.clone(), *s)).collect();
        let mut apps: Vec<App> = native.into_iter().map(|a| a.0).chain(self.apps.list()).collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        let links = self.apps.links();
        self.change(0, 0, |d| {
            (d.sizes, d.links) = (sizes, links);
            let mut c: Vec<Change> = d.state.apps.iter().filter(|a| !apps.iter().any(|b| b.id == a.id)).map(|a| Change::AppGone(a.id.clone())).collect();
            c.extend(apps.iter().filter(|a| !d.state.apps.contains(a)).cloned().map(Change::App));
            d.state.apps = apps;
            (c, vec![])
        });
    }

    // ---- The desk -----------------------------------------------------------------------------------------------------

    /// Changes the desk, tells everyone in the order it happened, and does what follows from it.
    pub fn change(&self, by: ClientId, op: OpId, f: impl FnOnce(&mut Desk) -> (Vec<Change>, Vec<Effect>)) {
        let effects = {
            let mut d = self.desk.lock().unwrap();
            let runs = d.runs.len();
            let (changes, effects) = f(&mut d);
            self.homes.keep(|r| d.runs.contains_key(r));
            if d.runs.len() < runs {
                self.prune();
            }
            let quiet = changes.is_empty();
            if !quiet {
                d.state.seq += 1;
            }
            let resized: Vec<_> = changes
                .iter()
                .flat_map(|c| match c {
                    Change::Window(w) => vec![w],
                    Change::Space(s) => d.state.windows.iter().filter(|w| w.space == s.id).collect(),
                    _ => vec![],
                })
                .filter_map(|w| if let Content::Native(i) = w.content { Some((i, content_size(&d, w))) } else { None })
                .collect();
            let m = ToClient::Desk(DeskUpdate { seq: d.state.seq, by, op, changes });
            for (c, (_, tx)) in self.links.lock().unwrap().iter() {
                // Its own action gets an answer in any case, so it can drop its prediction.
                if !quiet || *c == by && op != 0 {
                    let _ = tx.send(m.clone());
                }
            }
            drop(d);
            for (i, (w, h)) in resized {
                self.native_event(i, Box::new(Resized(w, h)));
            }
            effects
        };
        self.unsaved.notify_one();
        for e in effects {
            self.effect(e);
        }
        self.refresh_shells();
    }

    pub fn act(&self, by: ClientId, op: OpId, a: Action) {
        self.change(by, op, |d| d.act(by, a));
    }

    pub fn notice(&self, title: &str, text: &str) {
        self.act(0, 0, Action::Notify { title: title.into(), text: text.into() });
    }

    /// For good news, which goes away by itself.
    pub fn mention(&self, title: &str, text: &str) {
        self.notice(title, text);
        let id = self.desk.lock().unwrap().state.notices.last().map(|n| n.id);
        let s = self.weak.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(12));
            if let (Some(s), Some(notice)) = (s.upgrade(), id) {
                s.act(0, 0, Action::Dismiss { notice });
            }
        });
    }

    pub fn send(&self, to: ClientId, m: ToClient) {
        if let Some((_, tx)) = self.links.lock().unwrap().get(&to) {
            let _ = tx.send(m);
        }
    }

    pub fn has(&self, c: ClientId, feature: &str) -> bool {
        self.features.lock().unwrap().get(&c).is_some_and(|f| f.iter().any(|x| x == feature))
    }

    fn effect(&self, e: Effect) {
        match e {
            Effect::Overlay { on } => self.toggle_overlay(on),
            Effect::StartNative { instance, app, file } => self.start_native(instance, &app, file),
            Effect::StopNative { instance } => self.natives.stop(instance),
            Effect::Send { to, message } => self.send(to, message),
            Effect::Again { to, run, file } => self.again(to, run, file),
            Effect::StartHosted { to, run } => {
                let s = self.weak.clone();
                // Something may have been installed just now, which takes a moment to read.
                std::thread::spawn(move || {
                    if let Some(s) = s.upgrade()
                        && let Err(e) = s.start_hosted(to, run)
                    {
                        s.act(to, 0, Action::Ended { run, error: Some(format!("{e:#}")) });
                    }
                });
            }
        }
    }

    /// The command of an app and its folder. Documents are written as seen from the home folder.
    fn command(&self, login: &Login, app: &str, file: Option<&str>) -> Option<(Vec<String>, Option<String>)> {
        let p = self.apps.get(app)?;
        let file = file.map(|f| if f.contains("://") { f.into() } else { Path::new(&login.home).join(f).to_string_lossy().into_owned() });
        Some((p.command(file.as_deref()), p.folder))
    }

    fn again(&self, to: ClientId, run: RunId, file: Option<String>) {
        let Some(o) = self.desk.lock().unwrap().runs.get(&run).map(|r| r.order.clone()) else { return };
        if self.has(to, "again")
            && let Some((command, _)) = logins::find(&o.login).and_then(|l| self.command(&l, &o.app, file.as_deref()))
        {
            self.send(to, ToClient::Again { run, command });
        }
    }

    fn start_hosted(&self, to: ClientId, run: RunId) -> Result<()> {
        let get = || self.desk.lock().unwrap().runs.get(&run).cloned();
        let Some(r) = get() else { return Ok(()) };
        let login = logins::find(&r.order.login).context("Its login is gone.")?;
        let (command, folder) = match &r.order.typed {
            Some((c, f)) => (c.clone(), Some(f.clone())),
            None => self.command(&login, &r.order.app, r.order.file.as_deref()).context("It is not installed any more.")?,
        };
        let _turn = self.starting.lock().unwrap();
        let system = self.system.now()?;
        {
            let mut d = self.desk.lock().unwrap();
            // It may be over before it began.
            let Some(r) = d.runs.get_mut(&run) else { return Ok(()) };
            r.system = Some(system);
            self.homes.begin(run, to, login.clone());
        }
        self.send(to, ToClient::StartApp(StartApp { run, app: r.order.app, system, command, folder, login, space: r.space }));
        Ok(())
    }

    /// Forgets old files of the system that no app uses any more.
    fn prune(&self) {
        let s = self.weak.clone();
        std::thread::spawn(move || {
            let Some(s) = s.upgrade() else { return };
            let _turn = s.starting.lock().unwrap();
            let used: HashSet<Hash> = s.desk.lock().unwrap().runs.values().filter_map(|r| r.system).collect();
            if let Err(e) = s.system.prune(&used) {
                tracing::warn!("forgetting old files: {e:#}");
            }
        });
    }

    /// Starts something that was typed in a terminal, on the PC of whoever typed it.
    pub fn typed(&self, uid: u32, window: Option<InstanceId>, command: Vec<String>, folder: String) -> Result<String> {
        let login = logins::all().into_iter().find(|l| l.uid == uid).context("run this as the login of your PC, without sudo")?;
        let last = window.and_then(|w| self.natives.get(w)).map(|r| r.last.load(std::sync::atomic::Ordering::Relaxed));
        let to = {
            let d = self.desk.lock().unwrap();
            let here = |c: &ClientId| d.client(*c).is_some_and(|c| c.online) && d.logins.get(c) == Some(&login.name);
            let any = || d.state.clients.iter().map(|c| c.id).find(here);
            last.filter(here).or_else(any).with_context(|| format!("no PC of {} is here", login.name))?
        };
        anyhow::ensure!(!command.is_empty(), "there is no command");
        self.change(to, 0, |d| d.typed(to, command, folder));
        Ok(self.desk.lock().unwrap().client(to).map(|c| c.name.clone()).unwrap_or_default())
    }

    // ---- Native apps --------------------------------------------------------------------------------------------------

    fn start_native(&self, i: InstanceId, app: &str, file: Option<String>) {
        let login = {
            let mut d = self.desk.lock().unwrap();
            // From before there were logins.
            let first = || logins::first().map(|l| l.name).unwrap_or_default();
            logins::find(d.whose.entry(i).or_insert_with(first))
        };
        let started = login.context("its login is gone").and_then(|l| self.natives.start(i, app, file, l, poster(self.weak.clone(), i)));
        match started {
            Ok(a) => self.after(i, a),
            Err(e) => self.notice("An app could not start", &format!("{app}: {e:#}")),
        }
        let size = {
            let d = self.desk.lock().unwrap();
            d.state.windows.iter().find(|w| w.content == Content::Native(i)).map(|w| content_size(&d, w))
        };
        if let Some((w, h)) = size {
            self.native_event(i, Box::new(Resized(w, h)));
        }
    }

    /// PCs hear of a window before its app has started, and a fast one asks for it too early.
    async fn starting(&self, i: InstanceId) -> Option<Arc<Running>> {
        for _ in 0..500 {
            if let Some(r) = self.natives.get(i) {
                return Some(r);
            }
            if !self.desk.lock().unwrap().state.windows.iter().any(|w| w.content == Content::Native(i)) {
                return None;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        None
    }

    pub fn native_event(&self, i: InstanceId, e: Box<dyn Any + Send>) {
        if let Some(r) = self.natives.get(i) {
            let a = r.event(e);
            self.after(i, a);
        }
    }

    fn after(&self, i: InstanceId, a: After) {
        for ask in a.asks {
            match ask {
                Ask::Act(by, a) => self.act(by, 0, a),
                Ask::Pc(c, a) => self.ask_pc(c, a),
                Ask::NoOverlay(c) => self.close_overlay(c),
                Ask::ShellOf(c) => {
                    if self.pcs.lock().unwrap().get(&c).is_some_and(|k| k.local.shell) {
                        self.change(0, 0, |d| d.shell_of(c));
                    } else {
                        self.mention("No shell", "This PC can't open a shell of its own. Update Hotdesk on it first.");
                    }
                }
                Ask::Elsewhere { by, prompt, move_it } => self.change(by, 0, |d| d.answer_elsewhere(by, prompt, move_it)),
                Ask::Remember(file) => {
                    let mut d = self.desk.lock().unwrap();
                    if d.state.windows.iter().any(|w| w.content == Content::Native(i)) {
                        d.files.insert(i, file);
                    }
                    self.unsaved.notify_one();
                }
            }
        }
        if Shell::of(i).is_some() || a.title.is_empty() {
            return;
        }
        let differs = self.desk.lock().unwrap().state.windows.iter().any(|w| w.content == Content::Native(i) && w.title != a.title);
        if differs {
            self.change(0, 0, |d| {
                let w = d.state.windows.iter_mut().find(|w| w.content == Content::Native(i));
                let c = w.map(|w| {
                    w.title = a.title;
                    Change::Window(w.clone())
                });
                (c.into_iter().collect(), vec![])
            });
        }
    }

    pub fn refresh_shells(&self) {
        let pcs = self.pcs.lock().unwrap().values().cloned().collect();
        let admins = self.admins.lock().unwrap().clone();
        let s = {
            let d = self.desk.lock().unwrap();
            let runs = d.runs.values().map(|r| (r.order.app.clone(), r.client, r.order.login.clone())).collect();
            Arc::new(ShellState { desk: d.state.clone(), prompts: d.prompts.clone(), runs, logins: d.logins.clone(), admins, pcs, server: self.name.clone(), time: chrono::Local::now() })
        };
        for c in s.desk.clients.iter().filter(|c| c.online) {
            for w in Shell::ALL.into_iter().filter(|w| *w != Shell::Overlay) {
                if let Some(r) = self.natives.get(w.instance(c.id)) {
                    // The shell never asks for anything when it is told what is going on, so this can't go in circles.
                    r.event(Box::new(s.clone()));
                }
            }
        }
        for w in s.desk.windows.iter().filter(|w| w.app == "settings") {
            if let Content::Native(i) = w.content
                && let Some(r) = self.natives.get(i)
            {
                r.event(Box::new(s.clone()));
            }
        }
    }

    // ---- Devices ------------------------------------------------------------------------------------------------------

    pub fn save_devices(&self, d: &BTreeMap<String, Device>) {
        if let Err(e) = store(&self.data.join("devices.json"), d) {
            tracing::error!("the list of devices can't be saved: {e:#}");
        }
    }

    /// Lets a PC in, by its code or the start of its ID.
    pub fn approve(&self, which: &str, login: &str) -> Result<String> {
        logins::find(login).with_context(|| format!("there is no login {login}"))?;
        let key = which.to_lowercase().replace('-', "");
        let mut all = self.devices.lock().unwrap();
        let mut found = all.iter_mut().filter(|d| key.len() >= 8 && d.0.starts_with(&key));
        let (Some((_, d)), None) = (found.next(), found.next()) else { bail!("no PC has the code {which}") };
        (d.approved, d.login) = (true, Some(login.into()));
        let (client, name) = (d.client, d.name.clone());
        self.save_devices(&all);
        drop(all);
        self.desk.lock().unwrap().logins.insert(client, login.into());
        Ok(name)
    }

    /// Whether a PC sees what is in a window of this login. Someone who may use `sudo` can see everything anyway.
    fn may_see(&self, c: ClientId, owner: &str) -> bool {
        let mine = self.desk.lock().unwrap().logins.get(&c).cloned();
        mine.is_some_and(|m| m == owner || logins::is_admin(&m))
    }

    /// Makes a PC belong to another login. Its apps close, because they have the files of the one before.
    pub fn link(&self, id: &str, login: &str) -> Result<String> {
        logins::find(login).with_context(|| format!("there is no login {login}"))?;
        let (c, name) = {
            let mut all = self.devices.lock().unwrap();
            let d = all.get_mut(id).filter(|d| d.approved).context("no such PC")?;
            d.login = Some(login.into());
            let r = (d.client, d.name.clone());
            self.save_devices(&all);
            r
        };
        self.change(0, 0, |d| d.relogin(c, login));
        self.reconnect(|x| x == c);
        Ok(name)
    }

    /// What a PC may see was decided when each window was opened. It is back within a second, and then all of that is
    /// decided anew.
    pub fn reconnect(&self, which: impl Fn(ClientId) -> bool) {
        for (c, (conn, _)) in self.links.lock().unwrap().iter() {
            if which(*c) {
                conn.close(3u32.into(), b"changed");
            }
        }
    }

    /// Locks a PC out, at once.
    pub fn revoke(&self, id: &str) -> Result<()> {
        let d = {
            let mut all = self.devices.lock().unwrap();
            let d = all.remove(id).context("no such PC")?;
            self.save_devices(&all);
            d
        };
        if let Some((conn, _)) = self.links.lock().unwrap().remove(&d.client) {
            conn.close(2u32.into(), b"revoked");
        }
        self.change(0, 0, |x| x.forget(d.client));
        Ok(())
    }

    /// Whether this PC may come in, and its number.
    fn admit(&self, who: DeviceId, h: &Hello) -> Entry {
        let proven = self.token.as_ref().is_some_and(|t| h.proof.is_some_and(|p| auth::proof_matches(&p, &auth::enrol_proof(t, Side::Client, who, self.me.id()))));
        let mut all = self.devices.lock().unwrap();
        let next = all.values().map(|d| d.client).max().unwrap_or(0) + 1;
        // Strangers can't fill the list.
        if !all.contains_key(&who.hex()) && !proven && all.values().filter(|d| !d.approved).count() >= 20 {
            let oldest = all.iter().filter(|d| !d.1.approved).min_by_key(|d| d.1.seen).map(|d| d.0.clone());
            oldest.map(|o| all.remove(&o));
        }
        let name: String = h.name.chars().filter(|c| !c.is_control()).take(40).collect();
        let d = all.entry(who.hex()).or_insert(Device { client: next, ..Default::default() });
        d.approved |= proven;
        if proven && d.login.is_none() {
            d.login = logins::first().map(|l| l.name);
        }
        d.seen = crate::disk::now();
        d.name = if name.trim().is_empty() { "PC".into() } else { name };
        let r = match d.login.as_deref().and_then(logins::find) {
            _ if !d.approved => Entry::Pending,
            None => Entry::Refused("it belongs to no login. Choose one for it on the server's page"),
            Some(l) => Entry::In(d.client, l),
        };
        self.save_devices(&all);
        r
    }

    // ---- Connections --------------------------------------------------------------------------------------------------

    pub async fn serve(self: Arc<Self>, ep: quinn::Endpoint) {
        while let Some(c) = ep.accept().await {
            let s = self.clone();
            tokio::spawn(async move {
                if let Err(e) = s.connection(c).await {
                    tracing::debug!("connection: {e:#}");
                }
            });
        }
    }

    async fn connection(self: Arc<Self>, c: quinn::Incoming) -> Result<()> {
        let conn = c.await?;
        let who = net::peer(&conn)?;
        // Greeting first. Nothing else is answered before it.
        let (mut tx, mut rx) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await??;
        let StreamHead::Control = wire::recv(&mut rx).await? else { bail!("no greeting") };
        let ToServer::Hello(h) = wire::recv(&mut rx).await? else { bail!("no greeting") };
        tx.set_priority(Class::Control.priority())?;
        let refuse = async |mut tx: SendStream, m: ToClient| {
            wire::send(&mut tx, &m).await?;
            tx.finish()?;
            let _ = tokio::time::timeout(Duration::from_secs(5), tx.stopped()).await;
            anyhow::Ok(())
        };
        let Some(version) = negotiate(VERSIONS, h.versions) else {
            let old = h.versions.1 < VERSIONS.0;
            let reason = if old { "its Hotdesk is older than that of the server. Update it with the line on the server's page" } else { "its Hotdesk is newer than that of the server. Update the server" };
            tracing::info!("{} has another version of Hotdesk", h.name);
            return refuse(tx, ToClient::Refused { reason: reason.into() }).await;
        };
        let (me, login) = match self.admit(who, &h) {
            Entry::In(c, l) => (c, l),
            Entry::Refused(why) => return refuse(tx, ToClient::Refused { reason: why.into() }).await,
            Entry::Pending => {
                tracing::info!("{} asks to join, with code {}", h.name, who.code());
                return refuse(tx, ToClient::Pending { code: who.code() }).await;
            }
        };
        tracing::info!("{} is here as {}, from {}", h.name, login.name, conn.remote_address());
        self.natives.start_shell(me, &login, Arc::new(|_| {}))?;
        let (out, mut from) = unbounded_channel();
        let runs: Vec<RunId> = h.running.iter().map(|r| r.run).collect();
        self.change(me, 0, |d| {
            d.logins.insert(me, login.name.clone());
            let (o, lost) = d.join(me, &h.name, h.screen, h.space, &runs);
            // The state it starts from, and its place in the queue for everything after that. Others hear of it as usual.
            let mut desk = d.state.clone();
            desk.seq += 1;
            let proof = self.token.as_ref().map(|t| auth::enrol_proof(t, Side::Server, who, self.me.id()));
            let w = Welcome { version, features: FEATURES.iter().filter(|f| h.features.iter().any(|x| x == *f)).map(|f| f.to_string()).collect(), you: me, server: self.name.clone(), proof, desk };
            let _ = out.send(ToClient::Welcome(Box::new(w)));
            // Also if there are none: the client keeps its apps paused until it knows.
            let _ = out.send(ToClient::LostRuns { runs: lost });
            let old = self.links.lock().unwrap().insert(me, (conn.clone(), out.clone()));
            // It tells again what it has.
            self.pcs.lock().unwrap().remove(&me);
            self.features.lock().unwrap().insert(me, h.features.clone());
            if let Some((c, _)) = old {
                c.close(3u32.into(), b"replaced");
            }
            o
        });
        if self.has(me, "figures") {
            self.send(me, ToClient::Overlay(self.has_overlay(me)));
        }
        let writer = tokio::spawn(async move {
            while let Some(m) = from.recv().await {
                wire::send(&mut tx, &m).await?;
            }
            anyhow::Ok(())
        });
        let streams = tokio::spawn({
            let (s, conn, name) = (self.clone(), conn.clone(), h.name.clone());
            async move {
                while let Ok((tx, rx)) = conn.accept_bi().await {
                    let (s, name) = (s.clone(), name.clone());
                    tokio::spawn(async move {
                        if let Err(e) = s.stream(me, &name, tx, rx).await {
                            tracing::debug!("stream of {name}: {e:#}");
                        }
                    });
                }
            }
        });
        let why = loop {
            match tokio::time::timeout(Duration::from_secs(8), wire::recv(&mut rx)).await {
                Ok(Ok(ToServer::Ping { seq })) => drop(out.send(ToClient::Pong { seq })),
                Ok(Ok(ToServer::Do { op, action })) => self.act(me, op, action),
                Ok(Ok(ToServer::Pc(p))) => self.told(me, &h.name, *p),
                Ok(Ok(ToServer::Local(l))) => self.told_more(me, l),
                Ok(Ok(ToServer::Air(a))) => self.air(me, a),
                Ok(Ok(ToServer::Figures(f))) => self.figures(me, *f),
                Ok(Ok(ToServer::Hello(_))) => break "greeted twice".into(),
                Ok(Err(e)) => break format!("{e:#}"),
                Err(_) => break "went silent".into(),
            }
        };
        tracing::info!("{} is gone: {why}", h.name);
        conn.close(0u32.into(), b"");
        writer.abort();
        streams.abort();
        let current = {
            let mut l = self.links.lock().unwrap();
            let mine = l.get(&me).is_some_and(|x| x.0.stable_id() == conn.stable_id());
            if mine {
                l.remove(&me);
                self.pcs.lock().unwrap().remove(&me);
            }
            mine
        };
        // Unless it is back already, on a newer connection.
        if current {
            self.change(0, 0, |d| d.leave(me));
            Shell::ALL.iter().for_each(|x| self.natives.stop(x.instance(me)));
        }
        Ok(())
    }

    async fn stream(self: Arc<Self>, me: ClientId, name: &str, mut tx: SendStream, mut rx: RecvStream) -> Result<()> {
        let traffic = self.traffic(me);
        match wire::recv(&mut rx).await? {
            StreamHead::Control => bail!("a second control stream"),
            StreamHead::App { instance, have_revision } => {
                tx.set_priority(Class::App.priority())?;
                if Shell::of(instance).is_some_and(|(_, c)| c != me) {
                    bail!("the shell of another PC");
                }
                let mut app = self.starting(instance).await.context("no such app")?;
                let owner = {
                    let d = self.desk.lock().unwrap();
                    // Settings are about PCs, and nobody's own.
                    let private = d.state.windows.iter().any(|w| w.content == Content::Native(instance) && w.app != "settings");
                    d.whose.get(&instance).filter(|_| private).cloned()
                };
                let locked = owner.is_some_and(|o| !self.may_see(me, &o));
                if locked {
                    app = self.natives.locked.clone();
                }
                let (out, mut from) = unbounded_channel::<Vec<u8>>();
                app.join(me, have_revision, out.clone());
                let writer = async {
                    while let Some(b) = from.recv().await {
                        traffic.count(&traffic.windows, b.len(), || None);
                        wire::send(&mut tx, &Frame(b)).await?;
                    }
                    anyhow::Ok(())
                };
                let reader = async {
                    while let Some(Frame(b)) = wire::recv_opt(&mut rx).await? {
                        match decode(&b)? {
                            // Pictures don't come from the app.
                            Up::Blob { hash } => {
                                if let Some(data) = self.apps.icon(&Hash(hash)) {
                                    let _ = out.send(encode(&Down::Blob { hash, data }));
                                }
                            }
                            m => match app.up(me, m) {
                                Ok(_) if locked => {}
                                Ok(a) => self.after(instance, a),
                                Err(e) => tracing::warn!("{name}: {e:#}"),
                            },
                        }
                    }
                    anyhow::Ok(())
                };
                let r = tokio::select! { r = writer => r, r = reader => r };
                app.left(me, &out);
                r
            }
            StreamHead::Call { class } => {
                // A client can't put itself above the control stream.
                tx.set_priority(class.priority().min(Class::App.priority()))?;
                match wire::recv(&mut rx).await? {
                    Request::Chunks(list) => {
                        anyhow::ensure!(list.len() <= 4096, "too many chunks at once");
                        for hash in list {
                            let (s, begun) = (self.clone(), Instant::now());
                            let r = tokio::task::spawn_blocking(move || s.system.chunk(&hash).map(|d| pack(&d))).await?;
                            traffic.answered(begun);
                            match r {
                                Some(zstd) => {
                                    let zstd = zstd?;
                                    traffic.count(&traffic.programs, zstd.len(), || self.system.name(&hash));
                                    wire::send(&mut tx, &Response::Chunk { hash, zstd }).await?
                                }
                                None => return wire::send(&mut tx, &Response::Error(Failure::NotFound)).await,
                            }
                        }
                    }
                    r => {
                        let s = self.clone();
                        let a = tokio::task::spawn_blocking(move || {
                            let begun = Instant::now();
                            let a = match r {
                                Request::Home { run, op, what } => {
                                    let saved: usize = if let HomeRequest::Write { parts, .. } = &what { parts.iter().map(|p| p.data.len()).sum() } else { 0 };
                                    let (file, folder) = match &what {
                                        HomeRequest::Read { file, .. } | HomeRequest::Write { file, .. } | HomeRequest::Fetch { file, .. } | HomeRequest::Begin { file, .. } => (*file, None),
                                        HomeRequest::Small { path, .. } => (0, Some(format!("{}/…", String::from_utf8_lossy(&path.0)))),
                                        _ => (0, None),
                                    };
                                    let a = s.homes.answer(me, run, op, what);
                                    let name = || folder.or_else(|| s.homes.path(me, run, file));
                                    let (size, sent) = match &a {
                                        Response::Blob(b) => (b.len(), b.len()),
                                        Response::Packed { zstd, data, .. } => (if *zstd { length(data) } else { data.len() }, data.len()),
                                        Response::Files(z) => (length(z), z.len()),
                                        _ => (0, 0),
                                    };
                                    if saved > 0 {
                                        traffic.count(&traffic.saved, saved, name);
                                    } else if size > 0 {
                                        traffic.count(&traffic.files, size, name);
                                        traffic.shrunk.fetch_add((size - sent.min(size)) as u64, std::sync::atomic::Ordering::Relaxed);
                                    }
                                    a
                                }
                                r => {
                                    let a = s.answer(r);
                                    if let Response::Blob(b) = &a {
                                        traffic.count(&traffic.programs, b.len(), || None);
                                    }
                                    a
                                }
                            };
                            traffic.answered(begun);
                            a
                        })
                        .await?;
                        wire::send(&mut tx, &a).await?;
                    }
                }
                tx.finish()?;
                Ok(())
            }
        }
    }

    fn answer(&self, r: Request) -> Response {
        match r {
            Request::Blob(h) => self.apps.icon(&h).or_else(|| self.system.list(&h)).map_or(Response::Error(Failure::NotFound), Response::Blob),
            Request::Chunks(_) | Request::Home { .. } => Response::Error(Failure::Denied),
            Request::Trace { app } => Response::Hashes(self.system.trace(&app)),
            Request::PutTrace { app, chunks } => match self.system.put_trace(&app, &chunks) {
                Ok(()) => Response::Ok,
                Err(e) => Response::Error(Failure::Other(format!("{e:#}"))),
            },
        }
    }

    pub fn is_online(&self, c: ClientId) -> bool {
        self.links.lock().unwrap().contains_key(&c)
    }
}

/// Room inside of a native window.
fn content_size(d: &Desk, w: &Window) -> (f32, f32) {
    let size = match w.state {
        WindowState::Maximized | WindowState::Fullscreen => d.state.space(w.space).map_or((w.rect.w, w.rect.h), |s| s.size),
        _ => (w.rect.w, w.rect.h),
    };
    (size.0, size.1 - 34.0)
}
