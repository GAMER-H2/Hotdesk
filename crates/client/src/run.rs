//! One run of an app: gets its files and its state ready, starts it, keeps its state safe on the server while it runs,
//! and gives everything back at the end.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use futures_util::{TryStreamExt, stream};
use hotdesk_store::{Cut, Index, Manifest, Piece, Release, Store, open_chunk, restore, scan};
use lift::{Class, DeviceId, Failure, Hash, LeaseId, Request, Response, RunId, StartApp, link::Link, net};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{
    cache::Cache,
    mount::{Mount, mount},
    sandbox::{self, OUTSIDE, Places, Procs, Why},
};

/// What runs need, and share.
pub struct Ctx {
    pub link: Link,
    pub cache: Arc<Cache>,
    /// Kept across restarts.
    pub data: PathBuf,
    /// The same for programs, which may be on a drive.
    pub programs: PathBuf,
    /// Gone at the next start.
    pub run: PathBuf,
    /// Chunks of state folders.
    pub store: Store,
    pub files: Option<PathBuf>,
    pub user: Option<u32>,
    pub pulse: Option<PathBuf>,
    /// Releases larger than this are not completed in the background.
    pub fill: u64,
    pub sync: Duration,
    pub mounts: Mutex<HashMap<Hash, Weak<Mount>>>,
    pub tell: UnboundedSender<Tell>,
    /// Apps that have started here, so that what is in their folders is no leftover any more. Held while a folder
    /// changes hands.
    pub begun: tokio::sync::Mutex<HashSet<String>>,
}

/// From a run to the session.
#[derive(Debug)]
pub enum Tell {
    Listen { run: RunId, path: PathBuf },
    /// Asks its windows to close, as if someone had clicked on the cross.
    CloseWindows { run: RunId },
    /// Its lease was lost, and everything is safe now, so it may start again.
    Again { app: String },
    Ended { run: RunId, error: Option<String> },
    /// One that was asked for is here.
    Picture,
}

pub enum Order {
    Stop,
    /// The same, without time for questions.
    Quit,
    /// The lease is gone, so nothing it does from now on counts.
    Lost,
}

pub struct Run {
    pub app: String,
    pub procs: Arc<Procs>,
    pub lease: Arc<Mutex<Option<LeaseId>>>,
    pub order: UnboundedSender<Order>,
}

/// What is known about a state folder on this PC.
#[derive(Default, Serialize, Deserialize)]
struct Local {
    app: String,
    version: u64,
    /// Of that version.
    manifest: Option<String>,
    index: Index,
    /// The app may have written since. Still set after a crash.
    open: bool,
}

/// Calls the server, and tries again when the connection breaks. Every request may be repeated.
pub async fn call(link: &Link, class: Class, r: &Request) -> Result<Response> {
    loop {
        if let Some(c) = link.conn() {
            match net::call(&c, class, r).await {
                Ok(r) => return Ok(r),
                Err(e) if net::failure(&e).is_some() => return Err(e),
                Err(e) => tracing::debug!("trying again: {e:#}"),
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Where a picture is on this PC, or will be once it was fetched.
pub fn picture(ctx: &Arc<Ctx>, h: Hash) -> Option<PathBuf> {
    let at = ctx.data.join("blobs").join(h.hex());
    if at.exists() {
        return Some(at);
    }
    let ctx = ctx.clone();
    tokio::spawn(async move {
        if blob(&ctx, &ctx.data, h).await.is_ok() {
            let _ = ctx.tell.send(Tell::Picture);
        }
    });
    None
}

/// Something small from the server, kept in a folder. Lists of what is in the user's data stay out of `programs`.
async fn blob(ctx: &Ctx, place: &Path, h: Hash) -> Result<Vec<u8>> {
    let dir = place.join("blobs");
    let at = dir.join(h.hex());
    if let Ok(b) = fs::read(&at)
        && Hash::of(&b) == h
    {
        return Ok(b);
    }
    let Response::Blob(b) = call(&ctx.link, Class::Data, &Request::Blob(h)).await? else { bail!("unexpected answer") };
    anyhow::ensure!(Hash::of(&b) == h, "the server sent something else");
    fs::create_dir_all(&dir)?;
    let tmp = dir.join(format!("{}.tmp", h.hex()));
    fs::write(&tmp, &b)?;
    fs::rename(tmp, at)?;
    Ok(b)
}

pub fn start(ctx: Arc<Ctx>, server: DeviceId, s: StartApp) -> Run {
    let (order, orders) = unbounded_channel();
    let r = Run { app: s.app.clone(), procs: Arc::new(Procs::new(s.run)), lease: Arc::default(), order };
    let (procs, lease) = (r.procs.clone(), r.lease.clone());
    tokio::spawn(async move {
        let error = match whole(&ctx, server, &s, &procs, &lease, orders).await {
            Ok(()) => None,
            Err(e) => {
                tracing::warn!("{}: {e:#}", s.app);
                Some(format!("{e:#}"))
            }
        };
        let _ = fs::remove_dir_all(ctx.run.join(format!("run-{}", s.run)));
        let _ = ctx.tell.send(Tell::Ended { run: s.run, error });
    });
    r
}

async fn mounted(ctx: &Arc<Ctx>, h: Hash) -> Result<(PathBuf, Arc<Mount>, Arc<Manifest>)> {
    let m = Arc::new(Manifest::decode(&blob(ctx, &ctx.programs, h).await?)?);
    let at = ctx.run.join("mnt").join(&h.hex()[..16]);
    let mut all = ctx.mounts.lock().unwrap();
    if let Some(x) = all.get(&h).and_then(Weak::upgrade) {
        return Ok((at, x, m));
    }
    let x = Arc::new(mount(&m, &at, ctx.cache.clone(), tokio::runtime::Handle::current())?);
    all.insert(h, Arc::downgrade(&x));
    Ok((at, x, m))
}

async fn whole(ctx: &Arc<Ctx>, server: DeviceId, s: &StartApp, procs: &Arc<Procs>, lease: &Mutex<Option<LeaseId>>, mut orders: UnboundedReceiver<Order>) -> Result<()> {
    let begun = Instant::now();
    let signed: lift::Signed = postcard::from_bytes(&blob(ctx, &ctx.programs, s.release).await.context("getting the release")?)?;
    let release = Release::decode(signed.open(server)?)?;
    let (app, app_mount, app_files) = mounted(ctx, release.manifest).await?;
    let runtime = match release.runtime {
        Some(r) => Some(mounted(ctx, r).await?),
        None => None,
    };
    let trace = call(&ctx.link, Class::Data, &Request::Trace { app: s.app.clone(), release: s.release }).await;
    let trace = if let Ok(Response::Hashes(t)) = trace { t } else { vec![] };
    let known = trace.len();
    let trees: Vec<Arc<Manifest>> = [Some(app_files), runtime.as_ref().map(|r| r.2.clone())].into_iter().flatten().collect();
    let filling = tokio::spawn(fill(ctx.clone(), trees, trace, release.size <= ctx.fill, [Some(release.manifest), release.runtime].into_iter().flatten().collect()));

    // From here on the state folder is this PC's, until it is given back.
    let mut state = State::lease(ctx, &s.app, s.run).await?;
    *lease.lock().unwrap() = Some(state.lease);
    let dir = ctx.run.join(format!("run-{}", s.run));
    fs::create_dir_all(&dir)?;
    let cache = ctx.data.join("cache").join(name(&s.app));
    fs::create_dir_all(&cache)?;
    for d in [&dir, &cache] {
        sandbox::give(d, ctx.user)?;
    }
    let wayland = dir.join("wayland-0");
    let _ = ctx.tell.send(Tell::Listen { run: s.run, path: wayland.clone() });
    let r = async {
        wait_for(&wayland, 100).await.context("Porthole gave it no window server")?;
        let mut satellite = None;
        let mut x11 = None;
        if release.permissions.x11 {
            match xwayland(ctx, &wayland).await {
                Ok((c, n)) => (satellite, x11) = (Some(c), Some(n)),
                Err(e) => tracing::warn!("no X11 for {}: {e:#}", s.app),
            }
        }
        for m in [Some(&app_mount), runtime.as_ref().map(|r| &r.1)].into_iter().flatten() {
            m.trace.start();
        }
        let p = Places {
            release: &release,
            app: &app,
            runtime: runtime.as_ref().map(|r| r.0.as_path()),
            state: &state.dir,
            cache: &cache,
            files: ctx.files.as_deref().filter(|_| release.permissions.documents || s.file.is_some()),
            wayland: &wayland,
            x11,
            run: &dir,
            file: s.file.as_deref(),
            pulse: ctx.pulse.as_deref().filter(|_| release.permissions.audio),
            user: ctx.user,
        };
        let child = sandbox::start(p, procs).await?;
        tracing::info!("{} started after {:?}", s.app, begun.elapsed());
        let r = watch(ctx, s, child, &mut state, procs, &mut orders, async {
            tokio::time::sleep(Duration::from_secs(45)).await;
            // What this launch read, for the next PC. Without waiting for the network it proves little.
            let mut t: Vec<Hash> = [Some(&app_mount), runtime.as_ref().map(|r| &r.1)].into_iter().flatten().flat_map(|m| m.trace.stop()).collect();
            let mut seen = HashSet::new();
            t.retain(|h| seen.insert(*h));
            if t.len() > known {
                let _ = call(&ctx.link, Class::Data, &Request::PutTrace { app: s.app.clone(), release: s.release, chunks: t }).await;
            }
        })
        .await;
        drop(satellite);
        r
    }
    .await;
    procs.ended();
    match r {
        Ok(End::Done(error)) => {
            state.save(ctx, None, true).await.context("saving its data")?;
            *lease.lock().unwrap() = None;
            if let Some(e) = error {
                filling.abort();
                bail!("{e}");
            }
            Ok(())
        }
        Ok(End::Lost) => {
            *lease.lock().unwrap() = None;
            let _turn = ctx.begun.lock().await;
            leftover(ctx, &s.app).await?;
            let _ = ctx.tell.send(Tell::Again { app: s.app.clone() });
            Ok(())
        }
        Err(e) => {
            let _ = state.save(ctx, None, true).await;
            Err(e)
        }
    }
}

enum End {
    Done(Option<String>),
    Lost,
}

async fn watch(ctx: &Arc<Ctx>, s: &StartApp, mut child: tokio::process::Child, state: &mut State, procs: &Arc<Procs>, orders: &mut UnboundedReceiver<Order>, traced: impl Future<Output = ()>) -> Result<End> {
    let mut last = Tail::of(child.stderr.take(), s.app.clone());
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + ctx.sync, ctx.sync);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut stopping: Option<(Instant, u8)> = None;
    let mut traced = std::pin::pin!(futures_util::FutureExt::fuse(traced));
    let begun = Instant::now();
    loop {
        tokio::select! {
            r = child.wait() => {
                let status = r?;
                let error = if stopping.is_some() || status.success() { None } else {
                    let why = last.line().await;
                    // An app that was open for a while and then says goodbye in its own way is no failure.
                    (begun.elapsed() < Duration::from_secs(5) || !why.is_empty() && status.code().is_none_or(|c| c > 100)).then(|| if why.is_empty() { format!("It ended with {status}.") } else { why })
                };
                return Ok(End::Done(error));
            }
            o = orders.recv() => match o {
                Some(Order::Stop) if stopping.is_none() => {
                    let _ = ctx.tell.send(Tell::CloseWindows { run: s.run });
                    stopping = Some((Instant::now(), 0));
                }
                Some(Order::Stop) => {}
                Some(Order::Quit) => {
                    procs.ask();
                    stopping = Some((Instant::now(), 2));
                }
                Some(Order::Lost) | None => {
                    procs.kill();
                    child.wait().await?;
                    return Ok(End::Lost);
                }
            },
            _ = tokio::time::sleep(Duration::from_millis(500)), if stopping.is_some() => {
                // Asks nicely, then firmly. A dialogue about unsaved work has some time to be answered.
                let (at, step) = stopping.as_mut().unwrap();
                match (at.elapsed().as_secs(), *step) {
                    (20.., 0) => { procs.ask(); *step = 1; }
                    (28.., 1) | (4.., 2) => { procs.kill(); *step = 3; }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                if ctx.link.conn().is_some() {
                    // The server may have gone away, so orders are heard meanwhile.
                    let (mut asked, mut quit) = (false, false);
                    let r = {
                        let mut save = std::pin::pin!(state.save(ctx, Some(procs), false));
                        loop {
                            tokio::select! {
                                r = &mut save => break Some(r),
                                o = orders.recv() => match o {
                                    Some(Order::Stop) => asked = true,
                                    Some(Order::Quit) => quit = true,
                                    Some(Order::Lost) | None => break None,
                                }
                            }
                        }
                    };
                    if quit {
                        procs.ask();
                        stopping = Some((Instant::now(), 2));
                    }
                    if asked && stopping.is_none() {
                        let _ = ctx.tell.send(Tell::CloseWindows { run: s.run });
                        stopping = Some((Instant::now(), 0));
                    }
                    let lost = |e: &anyhow::Error| matches!(net::failure(e), Some(Failure::LeaseEnded));
                    if r.as_ref().is_none_or(|r| r.as_ref().is_err_and(lost)) {
                        procs.kill();
                        child.wait().await?;
                        return Ok(End::Lost);
                    }
                    match r.unwrap() {
                        Ok(()) => {}
                        Err(e) => tracing::warn!("{}: its data can't be saved now: {e:#}", s.app),
                    }
                }
            }
            _ = &mut traced => {}
        }
    }
}

/// The last thing an app said before it ended.
struct Tail(Arc<Mutex<String>>, tokio::task::JoinHandle<()>);

impl Tail {
    fn of(from: Option<tokio::process::ChildStderr>, app: String) -> Self {
        let last = Arc::new(Mutex::new(String::new()));
        let l = last.clone();
        let t = tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let Some(f) = from else { return };
            let mut lines = tokio::io::BufReader::new(f).split(b'\n');
            while let Ok(Some(x)) = lines.next_segment().await {
                let x: String = String::from_utf8_lossy(&x).chars().filter(|c| !c.is_control()).take(300).collect();
                if !x.trim().is_empty() {
                    tracing::debug!("{app}: {x}");
                    *l.lock().unwrap() = x;
                }
            }
        });
        Self(last, t)
    }

    async fn line(&mut self) -> String {
        let _ = tokio::time::timeout(Duration::from_millis(300), &mut self.1).await;
        self.0.lock().unwrap().clone()
    }
}

async fn wait_for(p: &Path, tries: u32) -> Result<()> {
    for _ in 0..tries {
        if p.exists() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    bail!("{} didn't appear", p.display())
}

/// An X server for one app, whose windows are ordinary Wayland windows to Porthole.
async fn xwayland(ctx: &Ctx, wayland: &Path) -> Result<(tokio::process::Child, u32)> {
    fs::create_dir_all("/tmp/.X11-unix")?;
    let n = (20..200).find(|n| !Path::new(&format!("/tmp/.X11-unix/X{n}")).exists() && !Path::new(&format!("/tmp/.X{n}-lock")).exists()).context("no display is free")?;
    let mut c = tokio::process::Command::new("xwayland-satellite");
    c.arg(format!(":{n}")).env("WAYLAND_DISPLAY", wayland).env("XDG_RUNTIME_DIR", wayland.parent().unwrap()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
    if let Some(u) = ctx.user {
        c.uid(u).gid(u);
    }
    let c = c.spawn().context("starting xwayland-satellite")?;
    wait_for(Path::new(&format!("/tmp/.X11-unix/X{n}")), 100).await?;
    Ok((c, n))
}

/// Gets what the last launches needed, in their order, and then the rest if it isn't too much.
async fn fill(ctx: Arc<Ctx>, trees: Vec<Arc<Manifest>>, trace: Vec<Hash>, all: bool, ids: Vec<Hash>) {
    let marks = ctx.programs.join("complete");
    let mark = ids.iter().map(|i| i.hex()[..16].to_string()).collect::<Vec<_>>().join("-");
    if marks.join(&mark).exists() {
        return;
    }
    let files = || trees.iter().flat_map(|m| &m.entries).filter_map(|e| if let hotdesk_store::Kind::File { pieces, .. } = &e.kind { Some(pieces) } else { None });
    let mut wanted: HashMap<Hash, Option<(Vec<Piece>, usize)>> = trace.iter().map(|h| (*h, None)).collect();
    if !trace.is_empty() {
        for f in files() {
            for (i, p) in f.iter().enumerate() {
                if let Some(w @ None) = wanted.get_mut(&p.hash) {
                    *w = Some((f.clone(), i));
                }
            }
        }
    }
    let first: Vec<_> = trace.iter().filter_map(|h| wanted.remove(h).flatten()).collect();
    let r = async {
        ctx.cache.clone().fill(first).await?;
        if all {
            // The app has the network to itself while it starts.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let mut seen = HashSet::new();
            let rest: Vec<_> = files().flat_map(|f| f.iter().enumerate().map(move |(i, p)| (f, i, p.hash))).filter(|x| seen.insert(x.2)).map(|(f, i, _)| (f.clone(), i)).collect();
            ctx.cache.clone().fill(rest).await?;
            // Not every file with the same content was filled, but reads find it on this PC.
            fs::create_dir_all(&marks)?;
            fs::write(marks.join(&mark), "")?;
        }
        anyhow::Ok(())
    };
    if let Err(e) = r.await {
        tracing::warn!("getting the rest of an app: {e:#}");
    }
    let c = ctx.clone();
    let keep = tokio::task::spawn_blocking(move || {
        let keep: HashSet<Hash> = trees.iter().flat_map(|m| &m.entries).filter_map(|e| if let hotdesk_store::Kind::File { pieces, .. } = &e.kind { Some(c.cache.touch(pieces)) } else { None }).collect();
        c.cache.trim(&c.programs.join("complete"), &keep)
    });
    if let Ok(Err(e)) = keep.await {
        tracing::warn!("cache: {e:#}");
    }
}

// ---- State ----------------------------------------------------------------------------------------------------------

fn name(app: &str) -> String {
    app.chars().map(|c| if c.is_ascii_alphanumeric() || ".-_#".contains(c) { c } else { '_' }).collect()
}

fn meta(ctx: &Ctx, app: &str) -> PathBuf {
    ctx.data.join("state").join(format!("{}.json", name(app)))
}

fn load(ctx: &Ctx, app: &str) -> Local {
    fs::read(meta(ctx, app)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// What this says about the folder has to hold after a power cut too, so the files in it go to the disk first.
fn save(ctx: &Ctx, l: &Local) -> Result<()> {
    let at = meta(ctx, &l.app);
    let folder = fs::File::open(at.parent().unwrap())?;
    rustix::fs::syncfs(&folder)?;
    let tmp = at.with_extension("tmp");
    let mut f = fs::File::create(&tmp)?;
    std::io::Write::write_all(&mut f, &serde_json::to_vec(l)?)?;
    f.sync_all()?;
    fs::rename(tmp, at)?;
    Ok(folder.sync_all()?)
}

struct State {
    dir: PathBuf,
    lease: LeaseId,
    local: Local,
    /// Chunks the server has for sure.
    there: HashSet<Hash>,
}

impl State {
    /// Takes the lease, and makes the folder look like the newest version.
    async fn lease(ctx: &Arc<Ctx>, app: &str, run: RunId) -> Result<Self> {
        let dir = ctx.data.join("state").join(name(app));
        fs::create_dir_all(&dir)?;
        let mut begun = ctx.begun.lock().await;
        begun.insert(app.into());
        if load(ctx, app).open {
            leftover(ctx, app).await?;
        }
        let Response::Lease { lease, version, manifest } = call(&ctx.link, Class::Data, &Request::Lease { app: app.into(), run }).await? else { bail!("unexpected answer") };
        let mut local = Local { app: app.into(), ..load(ctx, app) };
        let m = match manifest {
            Some(h) => Manifest::decode(&blob(ctx, &ctx.data, h).await?)?,
            None => Manifest::default(),
        };
        // Looks at every file, but reads only those that aren't as they were left.
        // A chunk that is damaged on this PC is fetched again.
        let mut tries = 0;
        let index = loop {
            let missing: Vec<Hash> = m.chunks().map(|p| p.hash).filter(|h| !ctx.store.has(h)).collect::<HashSet<_>>().into_iter().collect();
            for part in missing.chunks(64) {
                download(ctx, part).await?;
            }
            let (c, d, i, list) = (ctx.clone(), dir.clone(), local.index.clone(), m.clone());
            let r = tokio::task::spawn_blocking(move || {
                for o in OUTSIDE {
                    let p = d.join(o);
                    // Only empty mount points.
                    let _ = fs::remove_dir(p);
                }
                let index = restore(&d, &list, &i, &|h| c.store.read(h).inspect_err(|_| c.store.discard(h)))?;
                own(&d, c.user)?;
                anyhow::Ok(index)
            })
            .await?;
            match r {
                Err(e) if tries < 20 => tracing::warn!("{app}: {e:#}"),
                r => break r?,
            }
            tries += 1;
        };
        local = Local { app: app.into(), version, manifest: manifest.map(|h| h.hex()), index, open: true };
        save(ctx, &local)?;
        prepare(&dir, ctx.user)?;
        Ok(Self { dir, lease, local, there: m.chunks().map(|p| p.hash).collect() })
    }

    /// Sends what changed. With `procs`, the app runs and is paused while its files are read.
    async fn save(&mut self, ctx: &Arc<Ctx>, procs: Option<&Arc<Procs>>, release: bool) -> Result<()> {
        let (m, index) = look(ctx, &self.dir, &self.local.index, procs).await?;
        let bytes = m.encode();
        let hash = Hash::of(&bytes);
        let quiet = !release && self.local.index == index;
        self.local.index = index;
        let same = self.local.manifest.as_deref() == Some(&hash.hex()) || self.local.manifest.is_none() && m.entries.is_empty();
        if !same || release {
            let new: HashSet<Hash> = m.chunks().map(|p| p.hash).filter(|h| !self.there.contains(h)).collect();
            upload(ctx, new.iter().copied().collect()).await?;
            let Response::Version(v) = call(&ctx.link, Class::Data, &Request::Commit { lease: self.lease, base: self.local.version, manifest: bytes, release }).await? else { bail!("unexpected answer") };
            self.there = m.chunks().map(|p| p.hash).collect();
            (self.local.version, self.local.manifest) = (v, Some(hash.hex()));
        } else if quiet {
            return Ok(());
        }
        self.local.open = !release;
        save(ctx, &self.local)
    }
}

async fn look(ctx: &Arc<Ctx>, dir: &Path, index: &Index, procs: Option<&Arc<Procs>>) -> Result<(Manifest, Index)> {
    let (c, d, i, p) = (ctx.clone(), dir.to_path_buf(), index.clone(), procs.cloned());
    tokio::task::spawn_blocking(move || {
        if let Some(p) = &p {
            p.hold(Why::Saving, true);
        }
        let skip = |f: &str| OUTSIDE.contains(&f) || f.rsplit('/').next().is_some_and(|n| n.starts_with(".hotdesk-"));
        let r = scan(&d, Cut::around(64 << 10), &i, &skip, &|_, data| c.store.put(data, false).map(drop));
        if let Some(p) = &p {
            p.hold(Why::Saving, false);
        }
        r
    })
    .await?
}

async fn upload(ctx: &Arc<Ctx>, hashes: Vec<Hash>) -> Result<()> {
    for part in hashes.chunks(4096) {
        let Response::Hashes(missing) = call(&ctx.link, Class::Data, &Request::Missing(part.to_vec())).await? else { bail!("unexpected answer") };
        stream::iter(missing.into_iter().map(anyhow::Ok))
            .try_for_each_concurrent(8, async |hash| {
                let zstd = ctx.store.read_zstd(&hash)?;
                call(&ctx.link, Class::Data, &Request::PutChunk { hash, zstd }).await.map(drop)
            })
            .await?;
    }
    Ok(())
}

async fn download(ctx: &Arc<Ctx>, hashes: &[Hash]) -> Result<()> {
    loop {
        let left: Vec<Hash> = hashes.iter().filter(|h| !ctx.store.has(h)).copied().collect();
        if left.is_empty() {
            return Ok(());
        }
        if let Some(c) = ctx.link.conn() {
            let r = net::chunks(&c, Class::Blocking, left, |h, z| {
                open_chunk(&h, &z)?;
                ctx.store.put_zstd(&h, &z, false)
            });
            match r.await {
                Ok(()) => continue,
                Err(e) if net::failure(&e).is_some() => return Err(e),
                Err(_) => {}
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Hands over changes from a run that ended without giving its folder back.
async fn leftover(ctx: &Arc<Ctx>, app: &str) -> Result<()> {
    let mut l = load(ctx, app);
    if !l.open {
        return Ok(());
    }
    let dir = ctx.data.join("state").join(name(app));
    let (m, index) = look(ctx, &dir, &l.index, None).await?;
    let bytes = m.encode();
    let hash = Hash::of(&bytes).hex();
    upload(ctx, m.chunks().map(|p| p.hash).collect::<HashSet<_>>().into_iter().collect()).await?;
    match call(&ctx.link, Class::Data, &Request::Leftover { app: app.into(), base: l.version, manifest: bytes }).await? {
        Response::Version(v) => (l.version, l.manifest) = (v, Some(hash)),
        // The server has told everyone. The next start takes the newer version from there.
        Response::Conflict { .. } => (l.version, l.manifest) = (0, None),
        _ => bail!("unexpected answer"),
    }
    (l.index, l.open) = (index, false);
    save(ctx, &l)
}

/// The same for every app, after this program or this PC ended without warning.
pub async fn leftovers(ctx: &Arc<Ctx>) {
    for f in fs::read_dir(ctx.data.join("state")).into_iter().flatten().flatten() {
        if f.path().extension().is_some_and(|e| e == "json")
            && let Some(l) = fs::read(f.path()).ok().and_then(|b| serde_json::from_slice::<Local>(&b).ok())
            && l.open
        {
            let begun = ctx.begun.lock().await;
            if begun.contains(&l.app) {
                continue;
            }
            match leftover(ctx, &l.app).await {
                Ok(()) => tracing::info!("sent what {} had not saved", l.app),
                Err(e) => tracing::warn!("{}: {e:#}", l.app),
            }
        }
    }
}

/// Removes chunks that no state folder on this PC needs. They are copies, and only save time.
pub fn tidy(ctx: &Ctx) -> Result<()> {
    let mut live = HashSet::new();
    for f in fs::read_dir(ctx.data.join("state"))?.flatten() {
        if let Some(l) = fs::read(f.path()).ok().and_then(|b| serde_json::from_slice::<Local>(&b).ok())
            && let Some(m) = l.manifest.and_then(|h| fs::read(ctx.data.join("blobs").join(h)).ok()).and_then(|b| Manifest::decode(&b).ok())
        {
            live.extend(m.chunks().map(|p| p.hash));
        }
    }
    ctx.store.collect(&live, Duration::from_secs(86400)).map(drop)
}

/// Folders where apps expect the user's files.
fn prepare(home: &Path, user: Option<u32>) -> Result<()> {
    let at = home.join(".config/user-dirs.dirs");
    if at.exists() {
        return Ok(());
    }
    fs::create_dir_all(home.join(".config"))?;
    let dirs = BTreeMap::from([("DESKTOP", "Desktop"), ("DOCUMENTS", "Documents"), ("DOWNLOAD", "Downloads"), ("MUSIC", "Music"), ("PICTURES", "Pictures"), ("VIDEOS", "Videos")]);
    let text: String = dirs.iter().map(|(k, v)| format!("XDG_{k}_DIR=\"$HOME/Files/{v}\"\n")).collect();
    fs::write(&at, text)?;
    sandbox::give(&home.join(".config"), user)?;
    sandbox::give(&at, user)
}

fn own(dir: &Path, user: Option<u32>) -> Result<()> {
    let Some(u) = user else { return Ok(()) };
    // Even a change to the same owner would make every file look new.
    let m = fs::symlink_metadata(dir)?;
    if std::os::unix::fs::MetadataExt::uid(&m) != u {
        std::os::unix::fs::lchown(dir, Some(u), Some(u))?;
    }
    if m.is_dir() {
        for f in fs::read_dir(dir)?.flatten() {
            own(&f.path(), user)?;
        }
    }
    Ok(())
}
