//! Connections, and everything that joins them to the desk.

use std::{
    any::Any,
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use dmfl_sdk::scene::{Down, Up, decode, encode};
use hotdesk_store::{Release, Store};
use lift::{
    auth::{self, Side},
    quinn::{Connection, RecvStream, SendStream},
    *,
};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use crate::{
    catalog::Catalog,
    desk::{Desk, Effect},
    home::Home,
    native::{After, Ask, Natives, Resized, Running, ShellState, poster},
    pcs::Known,
    state::{Leftover, States, load, store},
    web::Cmd,
};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Device {
    pub client: ClientId,
    pub name: String,
    pub approved: bool,
    pub seen: i64,
    /// May use `sudo` in the terminal, and change the apps on the server.
    #[serde(default)]
    pub admin: bool,
    /// How its monitors are to be used.
    #[serde(default)]
    pub display: Display,
}

pub struct Server {
    pub data: PathBuf,
    pub name: String,
    pub me: Identity,
    pub token: Option<String>,
    pub desk: Mutex<Desk>,
    links: Mutex<HashMap<ClientId, (Connection, UnboundedSender<ToClient>)>>,
    pub devices: Mutex<BTreeMap<String, Device>>,
    /// Those that are here and have told what they have.
    pub pcs: Mutex<BTreeMap<ClientId, Known>>,
    pub natives: Natives,
    pub home: Arc<Home>,
    pub store: Store,
    pub states: States,
    pub catalog: Catalog,
    /// Imports that run now, and what they are doing.
    pub jobs: Mutex<BTreeMap<String, String>>,
    /// The desk differs from what is on disk.
    unsaved: tokio::sync::Notify,
    pub weak: std::sync::Weak<Server>,
}

impl Server {
    pub fn open(data: PathBuf, name: String, token: Option<String>) -> Result<Arc<Self>> {
        std::fs::create_dir_all(&data)?;
        let me = Identity::load_or_create(&data)?;
        let home = Arc::new(Home::open(data.join("home"), data.join("versions"))?);
        let natives = Natives::new(home.clone())?;
        let store_ = Store::open(&data.join("chunks"))?;
        let states = States::open(data.join("state.json"))?;
        let catalog = Catalog::open(data.clone())?;
        let devices = load(&data.join("devices.json"))?;
        let mut desk: Desk = load(&data.join("desk.json"))?;
        let again = desk.wake();
        let s = Arc::new_cyclic(|weak| Self {
            name,
            me,
            token: token.filter(|t| !t.is_empty()),
            desk: Mutex::new(desk),
            links: Mutex::default(),
            devices: Mutex::new(devices),
            pcs: Mutex::default(),
            natives,
            home,
            store: store_,
            states,
            catalog,
            jobs: Mutex::default(),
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
        loop {
            // The clock.
            let left = 60 - chrono::Utc::now().timestamp() % 60;
            tokio::time::sleep(Duration::from_secs(left as u64)).await;
            self.refresh_shells();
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
        let native = self.natives.catalog();
        let hosted = self.catalog.list(&self.store);
        let sizes = native.iter().map(|(a, s)| (a.id.clone(), *s)).collect();
        let mut apps: Vec<App> = native.into_iter().map(|a| a.0).chain(hosted.into_iter().map(|a| a.0)).collect();
        apps.sort_by_key(|a| a.name.to_lowercase());
        self.change(0, 0, |d| {
            d.sizes = sizes;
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
            let (changes, effects) = f(&mut d);
            let quiet = changes.is_empty();
            if !quiet {
                d.state.seq += 1;
            }
            let resized: Vec<_> = changes
                .iter()
                .filter_map(|c| match c {
                    Change::Window(w) => match w.content {
                        Content::Native(i) => Some((i, content_size(&d, w))),
                        _ => None,
                    },
                    _ => None,
                })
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

    fn effect(&self, e: Effect) {
        match e {
            Effect::StartNative { instance, app, file, by } => {
                if app == "terminal" && self.is_admin(by) {
                    self.desk.lock().unwrap().admin.insert(instance);
                }
                self.start_native(instance, &app, file)
            }
            Effect::StopNative { instance } => self.natives.stop(instance),
            Effect::Send { to, message } => self.send(to, message),
            Effect::StartHosted { to, run, app, space, file } => match self.catalog.current(crate::desk::base(&app)) {
                Some(release) => self.send(to, ToClient::StartApp(StartApp { run, app, release, space, file })),
                None => self.act(to, 0, Action::Ended { run, error: Some("It is not installed any more.".into()) }),
            },
        }
    }

    // ---- Native apps --------------------------------------------------------------------------------------------------

    fn start_native(&self, i: InstanceId, app: &str, file: Option<String>) {
        let admin = self.desk.lock().unwrap().admin.contains(&i);
        match self.natives.start(i, app, file, admin, poster(self.weak.clone(), i)) {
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
                Ask::ShellOf(c) => {
                    if self.pcs.lock().unwrap().get(&c).is_some_and(|k| k.local.shell) {
                        self.change(0, 0, |d| d.shell_of(c));
                    } else {
                        self.mention("No shell", "This PC can't open a shell of its own. Update Hotdesk on it first.");
                    }
                }
                Ask::Apps(by, cmd) => self.apps_by(by, cmd),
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
        let jobs = self.jobs.lock().unwrap().iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let s = {
            let d = self.desk.lock().unwrap();
            let runs = d.runs.values().map(|r| (r.app.clone(), r.client)).collect();
            Arc::new(ShellState { desk: d.state.clone(), prompts: d.prompts.clone(), runs, pcs, jobs, server: self.name.clone(), time: chrono::Local::now() })
        };
        for c in s.desk.clients.iter().filter(|c| c.online) {
            for w in Shell::ALL {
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
    pub fn approve(&self, which: &str) -> Result<String> {
        let key = which.to_lowercase().replace('-', "");
        let mut all = self.devices.lock().unwrap();
        let mut found = all.iter_mut().filter(|d| key.len() >= 8 && d.0.starts_with(&key));
        let (Some((_, d)), None) = (found.next(), found.next()) else { bail!("no PC has the code {which}") };
        d.approved = true;
        let name = d.name.clone();
        self.save_devices(&all);
        Ok(name)
    }

    pub fn is_admin(&self, c: ClientId) -> bool {
        self.devices.lock().unwrap().values().any(|d| d.client == c && d.approved && d.admin)
    }

    /// Makes a PC an admin, or an ordinary one again. It counts at once, also for windows that are open.
    pub fn set_admin(&self, id: &str, on: bool) -> Result<String> {
        let (c, name) = {
            let mut all = self.devices.lock().unwrap();
            let d = all.get_mut(id).filter(|d| d.approved).context("no such PC")?;
            d.admin = on;
            let r = (d.client, d.name.clone());
            self.save_devices(&all);
            r
        };
        // What it may see was decided when each window was opened. It is back within a second, and then all of that is
        // decided anew.
        if let Some((conn, _)) = self.links.lock().unwrap().get(&c) {
            conn.close(3u32.into(), b"changed");
        }
        Ok(name)
    }

    /// Installs, updates or removes an app for someone at a PC.
    fn apps_by(&self, by: ClientId, cmd: Cmd) {
        if !self.is_admin(by) {
            return self.mention("Not allowed", "Only admins can change apps. Make this PC one on the server's page.");
        }
        let s = self.weak.clone();
        // Installing takes minutes.
        std::thread::spawn(move || {
            let Some(s) = s.upgrade() else { return };
            if let Err(e) = crate::web::run(&s, cmd) {
                s.notice("That didn't work", &format!("{e:#}"));
            }
            s.refresh_shells();
        });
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
        Ok(self.states.forget(d.client)?)
    }

    /// Whether this PC may come in, and its number.
    fn admit(&self, who: DeviceId, h: &Hello) -> Option<ClientId> {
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
        d.seen = crate::state::now();
        d.name = if name.trim().is_empty() { "PC".into() } else { name };
        let r = d.approved.then_some(d.client);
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
            let reason = format!("it speaks LIFT {} to {}, and the server {} to {}", h.versions.0, h.versions.1, VERSIONS.0, VERSIONS.1);
            return refuse(tx, ToClient::Refused { reason }).await;
        };
        let Some(me) = self.admit(who, &h) else {
            tracing::info!("{} asks to join, with code {}", h.name, who.code());
            return refuse(tx, ToClient::Pending { code: who.code() }).await;
        };
        tracing::info!("{} is here, from {}", h.name, conn.remote_address());
        self.natives.start_shell(me, Arc::new(|_| {}))?;
        let (out, mut from) = unbounded_channel();
        // Runs whose lease went to someone else can't go on.
        let (held, dead): (Vec<_>, Vec<_>) = h.running.iter().partition(|r| r.lease.is_none_or(|l| self.states.holds(me, l, r.run)));
        let runs: Vec<RunId> = held.iter().map(|r| r.run).collect();
        self.states.settle(me, &runs);
        let mut lost: Vec<RunId> = dead.iter().map(|r| r.run).collect();
        self.change(me, 0, |d| {
            let (o, l) = d.join(me, &h.name, h.screen, h.space, &runs);
            lost.extend(l);
            // The state it starts from, and its place in the queue for everything after that. Others hear of it as usual.
            let mut desk = d.state.clone();
            desk.seq += 1;
            let proof = self.token.as_ref().map(|t| auth::enrol_proof(t, Side::Server, who, self.me.id()));
            let w = Welcome { version, features: FEATURES.iter().filter(|f| h.features.iter().any(|x| x == *f)).map(|f| f.to_string()).collect(), you: me, server: self.name.clone(), proof, desk };
            let _ = out.send(ToClient::Welcome(Box::new(w)));
            // Also if there are none: the client keeps its apps paused until it knows.
            let _ = out.send(ToClient::LostRuns { runs: lost.clone() });
            let old = self.links.lock().unwrap().insert(me, (conn.clone(), out.clone()));
            // It tells again what it has.
            self.pcs.lock().unwrap().remove(&me);
            if let Some((c, _)) = old {
                c.close(3u32.into(), b"replaced");
            }
            o
        });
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
            self.home.left(me);
            self.states.presence(me, false);
            self.change(0, 0, |d| d.leave(me));
            Shell::ALL.iter().for_each(|x| self.natives.stop(x.instance(me)));
        }
        Ok(())
    }

    async fn stream(self: Arc<Self>, me: ClientId, name: &str, mut tx: SendStream, mut rx: RecvStream) -> Result<()> {
        match wire::recv(&mut rx).await? {
            StreamHead::Control => bail!("a second control stream"),
            StreamHead::App { instance, have_revision } => {
                tx.set_priority(Class::App.priority())?;
                if Shell::of(instance).is_some_and(|(_, c)| c != me) {
                    bail!("the shell of another PC");
                }
                let mut app = self.starting(instance).await.context("no such app")?;
                let locked = self.desk.lock().unwrap().admin.contains(&instance) && !self.is_admin(me);
                if locked {
                    app = self.natives.locked.clone();
                }
                let (out, mut from) = unbounded_channel::<Vec<u8>>();
                app.join(me, have_revision, out.clone());
                let writer = async {
                    while let Some(b) = from.recv().await {
                        wire::send(&mut tx, &Frame(b)).await?;
                    }
                    anyhow::Ok(())
                };
                let reader = async {
                    while let Some(Frame(b)) = wire::recv_opt(&mut rx).await? {
                        match decode(&b)? {
                            // Pictures come from the chunk store, not from the app.
                            Up::Blob { hash } => {
                                if let Ok(data) = self.store.read(&Hash(hash)) {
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
                            let s = self.clone();
                            let r = tokio::task::spawn_blocking(move || s.store.read_zstd(&hash)).await?;
                            match r {
                                Ok(zstd) => wire::send(&mut tx, &Response::Chunk { hash, zstd }).await?,
                                Err(_) => return wire::send(&mut tx, &Response::Error(Failure::NotFound)).await,
                            }
                        }
                    }
                    r => {
                        let (s, name) = (self.clone(), name.to_string());
                        let a = tokio::task::spawn_blocking(move || s.answer(me, &name, r)).await?;
                        wire::send(&mut tx, &a).await?;
                    }
                }
                tx.finish()?;
                Ok(())
            }
        }
    }

    fn answer(&self, me: ClientId, name: &str, r: Request) -> Response {
        let other = |e: anyhow::Error| Response::Error(Failure::Other(format!("{e:#}")));
        match r {
            Request::Blob(h) => self.store.read(&h).map_or(Response::Error(Failure::NotFound), Response::Blob),
            Request::Chunks(_) => Response::Error(Failure::Denied),
            Request::Trace { release, .. } => Response::Hashes(self.catalog.trace(&release)),
            Request::PutTrace { release, chunks, .. } => self.catalog.put_trace(&self.store, &release, chunks).map_or_else(other, |_| Response::Ok),
            Request::Missing(l) => Response::Hashes(l.into_iter().filter(|h| !self.store.has(h)).collect()),
            Request::PutChunk { hash, zstd } => self.store.put_zstd(&hash, &zstd, true).map_or_else(other, |_| Response::Ok),
            Request::Lease { app, run } => {
                // Only for a run the server has started there.
                if !self.desk.lock().unwrap().runs.get(&run).is_some_and(|r| r.client == me && r.app == app) {
                    return Response::Error(Failure::Denied);
                }
                let who = |c| self.desk.lock().unwrap().client(c).map_or("another PC".into(), |c| c.name.clone());
                match self.states.lease(me, who, &app, run) {
                    Ok((lease, version, manifest)) => Response::Lease { lease, version, manifest },
                    Err(e) => Response::Error(e),
                }
            }
            Request::Commit { lease, base, manifest, release } => self.states.commit(&self.store, me, lease, base, &manifest, release).map_or_else(Response::Error, Response::Version),
            Request::Leftover { app, base, manifest } => match self.states.leftover(&self.store, me, &app, base, &manifest) {
                Ok(Leftover::Merged(v)) => Response::Version(v),
                Ok(Leftover::Kept) => {
                    self.notice(
                        &format!("Two versions of the data of {}", crate::desk::base(&app)),
                        &format!("{name} had changes that never reached the server, and there are newer ones. Both are kept. Choose one on the server's page."),
                    );
                    Response::Conflict { path: app }
                }
                Err(e) => Response::Error(e),
            },
            Request::Doc(d) => {
                let writes = matches!(d, DocRequest::Write { .. });
                let r = self.home.answer(me, name, d);
                if let (true, Response::Conflict { path }) = (writes, &r) {
                    self.notice("A file was changed in two places", &format!("Both are kept. The one from {name} is {path}."));
                }
                r
            }
        }
    }

    pub fn publish(&self, r: &Release) -> Result<()> {
        self.catalog.publish(&self.store, &self.me, r)?;
        self.refresh_apps();
        Ok(())
    }

    pub fn collect(&self) -> Result<(u64, u64)> {
        let (blobs, mut manifests) = self.catalog.live(&self.store)?;
        manifests.extend(self.states.live());
        crate::catalog::collect(&self.store, blobs, &manifests)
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
