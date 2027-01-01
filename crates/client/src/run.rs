//! One run of an app: shows it the files of the server and the home folder there, starts it, and looks after it until
//! its end.

use std::{
    collections::{HashMap, HashSet},
    fs,
    os::{
        fd::AsRawFd,
        unix::{fs::PermissionsExt, net::UnixListener},
    },
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use hotdesk_store::{Kind, Manifest, Piece};
use lift::{Class, Hash, Request, Response, RunId, StartApp, link::Link, net};
use rustix::io::{FdFlags, fcntl_setfd};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, Command},
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};

use crate::{
    cache::Cache,
    homefs::Home,
    mount::{Mount, Trace, mount},
    sandbox::{self, Places, Procs},
};

/// When an app has started, so that what it read until then is what a start needs.
const STARTED: Duration = Duration::from_secs(45);

/// What runs need, and share.
pub struct Ctx {
    pub link: Link,
    pub cache: Arc<Cache>,
    /// Whether that is on a drive, where games in the home folder may be too.
    pub drive: bool,
    /// Caches of apps, and pictures.
    pub data: PathBuf,
    /// Files of the server, which may be on a drive.
    pub programs: PathBuf,
    /// Gone at the next start.
    pub run: PathBuf,
    pub user: Option<u32>,
    /// Whether the server can reserve room for files.
    pub reserves: AtomicBool,
    /// Whether it can send more than one file at once, and compressed.
    pub packs: AtomicBool,
    /// Folder with the sockets of the sound services.
    pub sound: Option<PathBuf>,
    /// Where the ID of the server is.
    pub pin: PathBuf,
    pub mounts: Mutex<HashMap<Hash, Weak<Mount>>>,
    pub tell: UnboundedSender<Tell>,
}

/// From a run to the session.
#[derive(Debug)]
pub enum Tell {
    Listen { run: RunId, path: PathBuf },
    /// Asks its windows to close, as if someone had clicked on the cross.
    CloseWindows { run: RunId },
    Ended { run: RunId, error: Option<String> },
    /// One that was asked for is here.
    Picture,
}

pub enum Order {
    /// Start this too, where the app is.
    Again(Vec<String>),
    Stop,
    /// The same, without time for questions.
    Quit,
    /// At once. The server doesn't want to hear of it any more, or can't.
    Kill,
}

pub struct Run {
    pub app: String,
    pub procs: Arc<Procs>,
    pub order: UnboundedSender<Order>,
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
        if blob(&ctx, &ctx.data.join("blobs"), h).await.is_ok() {
            let _ = ctx.tell.send(Tell::Picture);
        }
    });
    None
}

/// Something small from the server, kept in a folder.
async fn blob(ctx: &Ctx, dir: &Path, h: Hash) -> Result<Vec<u8>> {
    let at = dir.join(h.hex());
    if let Ok(b) = fs::read(&at)
        && Hash::of(&b) == h
    {
        return Ok(b);
    }
    let Response::Blob(b) = call(&ctx.link, Class::Data, &Request::Blob(h)).await? else { bail!("unexpected answer") };
    anyhow::ensure!(Hash::of(&b) == h, "the server sent something else");
    fs::create_dir_all(dir)?;
    let tmp = at.with_extension("tmp");
    fs::write(&tmp, &b)?;
    fs::rename(tmp, &at)?;
    Ok(b)
}

pub fn start(ctx: Arc<Ctx>, s: StartApp) -> Run {
    let (order, orders) = unbounded_channel();
    let procs = Arc::new(Procs::new(s.run));
    let r = Run { app: s.app.clone(), procs: procs.clone(), order };
    tokio::spawn(async move {
        let error = whole(&ctx, &s, &procs, orders).await.err().map(|e| {
            tracing::warn!("{}: {e:#}", s.app);
            format!("{e:#}")
        });
        let _ = fs::remove_dir_all(ctx.run.join(format!("run-{}", s.run)));
        // Only if it is empty. Were the home folder still there, this must not remove what is in it.
        let _ = fs::remove_dir(ctx.run.join(format!("home-{}", s.run)));
        let _ = ctx.tell.send(Tell::Ended { run: s.run, error });
    });
    r
}

/// The system of the server, as it was when it told us to start something. Apps that run at the same time share it.
async fn system(ctx: &Arc<Ctx>, h: Hash) -> Result<(PathBuf, Arc<Mount>)> {
    let at = ctx.run.join("mnt").join(&h.hex()[..16]);
    if let Some(m) = ctx.mounts.lock().unwrap().get(&h).and_then(Weak::upgrade) {
        return Ok((at, m));
    }
    let lists = ctx.programs.join("systems");
    let list = Arc::new(Manifest::decode(&blob(ctx, &lists, h).await.context("getting the list of files")?)?);
    let mut all = ctx.mounts.lock().unwrap();
    if let Some(m) = all.get(&h).and_then(Weak::upgrade) {
        return Ok((at, m));
    }
    let m = Arc::new(mount(list, &at, ctx.cache.clone(), tokio::runtime::Handle::current())?);
    all.retain(|_, m| m.strong_count() > 0);
    all.insert(h, Arc::downgrade(&m));
    // Of the others, only those in use still matter.
    for f in fs::read_dir(&lists).into_iter().flatten().flatten() {
        if !all.keys().any(|k| f.file_name().to_str() == Some(&k.hex())) {
            let _ = fs::remove_file(f.path());
        }
    }
    Ok((at, m))
}

async fn whole(ctx: &Arc<Ctx>, s: &StartApp, procs: &Arc<Procs>, mut orders: UnboundedReceiver<Order>) -> Result<()> {
    let begun = Instant::now();
    let dir = ctx.run.join(format!("run-{}", s.run));
    let ready = async {
        fs::create_dir_all(&dir)?;
        // Its programs share what they keep, as they would on the server.
        let cache = ctx.data.join("cache").join(&s.login.name);
        fs::create_dir_all(&cache)?;
        for d in [&dir, &cache] {
            sandbox::give(d, ctx.user)?;
            fs::set_permissions(d, PermissionsExt::from_mode(0o700))?;
        }
        let wayland = dir.join("wayland-0");
        let _ = ctx.tell.send(Tell::Listen { run: s.run, path: wayland.clone() });
        let (at, files) = system(ctx, s.system).await?;
        let known = match call(&ctx.link, Class::Data, &Request::Trace { app: s.app.clone() }).await {
            Ok(Response::Hashes(t)) => t,
            _ => vec![],
        };
        tokio::spawn(fill(ctx.clone(), files.list.clone(), known.clone()));
        wait_for(&wayland, 200).await.context("Porthole gave it no window server")?;
        anyhow::Ok((cache, wayland, at, files, known))
    };
    let stopped = async {
        // Whatever is to be started beside it can't be yet.
        while let Some(Order::Again(_)) = orders.recv().await {}
    };
    let (cache, wayland, at, files, known) = tokio::select! {
        r = ready => r?,
        // The server may take long, and until there is a program, nothing has to be asked.
        _ = stopped => return Ok(()),
    };
    let here = (ctx.user.unwrap_or(rustix::process::getuid().as_raw()), ctx.user.unwrap_or(rustix::process::getgid().as_raw()));
    let home_at = ctx.run.join(format!("home-{}", s.run));
    let server = fs::read(&ctx.pin).map_or(Hash([0; 32]), |b| Hash::of(&b));
    let drive = ctx.drive.then(|| (ctx.cache.clone(), server));
    let reserves = ctx.reserves.load(Ordering::Relaxed);
    let home = Home::mount(ctx.link.clone(), s.run, &s.login, &home_at, here, drive, reserves, ctx.packs.load(Ordering::Relaxed), tokio::runtime::Handle::current())?;
    let trace = files.trace();
    let r = async {
        let x11 = X11::listen(ctx, &wayland).inspect_err(|e| tracing::warn!("no X11 for {}: {e:#}", s.app)).ok();
        let p = Places {
            start: s,
            system: &at,
            home: &home_at,
            cache: &cache,
            wayland: &wayland,
            x11: x11.as_ref().map(|x| x.number),
            run: &dir,
            sound: ctx.sound.as_deref(),
            machine: server,
            user: ctx.user,
            drive: ctx.drive.then(|| ctx.programs.join("cache").join(&s.login.name)),
        };
        let child = sandbox::start(p, procs).await?;
        tracing::info!("{} started after {:?}", s.app, begun.elapsed());
        let sent = async {
            tokio::time::sleep(STARTED).await;
            learn(ctx, &s.app, &trace, &known).await;
        };
        watch(ctx, s, child, procs, &home, &mut orders, sent).await
    }
    .await;
    procs.ended();
    let killed = matches!(r, Ok(End::Killed));
    if killed {
        home.give_up();
    }
    home.finish().await;
    match r? {
        End::Done(Some(e)) => bail!("{e}"),
        End::Done(None) if begun.elapsed() < STARTED => {
            let (ctx, app) = (ctx.clone(), s.app.clone());
            tokio::spawn(async move { learn(&ctx, &app, &trace, &known).await });
        }
        _ => {}
    }
    Ok(())
}

/// Tells the server what a start needed, for the next one on any PC.
async fn learn(ctx: &Ctx, app: &str, trace: &Trace, known: &[Hash]) {
    let known: HashSet<&Hash> = known.iter().collect();
    let chunks = trace.read();
    if chunks.iter().any(|h| !known.contains(h)) {
        let _ = call(&ctx.link, Class::Data, &Request::PutTrace { app: app.into(), chunks }).await;
    }
}

enum End {
    Done(Option<String>),
    Killed,
}

async fn watch(ctx: &Arc<Ctx>, s: &StartApp, (mut child, mut more): (Child, ChildStdin), procs: &Arc<Procs>, home: &Home, orders: &mut UnboundedReceiver<Order>, sent: impl Future<Output = ()>) -> Result<End> {
    let mut last = Tail::of(child.stderr.take(), s.app.clone());
    let mut stopping: Option<(Instant, u8)> = None;
    let mut sent = std::pin::pin!(futures_util::FutureExt::fuse(sent));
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
                Some(Order::Again(command)) => {
                    if let Some(l) = sandbox::line(&command)
                        && let Err(e) = more.write_all(l.as_bytes()).await
                    {
                        tracing::warn!("{}: {e}", s.app);
                    }
                }
                Some(Order::Quit) => {
                    procs.ask();
                    stopping = Some((Instant::now(), 2));
                }
                Some(Order::Kill) | None => {
                    // Whatever waits for the server would never end.
                    home.give_up();
                    procs.kill();
                    child.wait().await?;
                    return Ok(End::Killed);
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
            _ = &mut sent => {}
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

/// X11 for one app, whose windows are ordinary Wayland windows to Porthole. Most apps never ask for it, so nothing runs
/// until the first of them does.
struct X11 {
    number: u32,
    task: tokio::task::JoinHandle<()>,
}

impl X11 {
    fn listen(ctx: &Ctx, wayland: &Path) -> Result<Self> {
        let dir = Path::new("/tmp/.X11-unix");
        if !dir.exists() {
            fs::create_dir_all(dir)?;
            fs::set_permissions(dir, PermissionsExt::from_mode(0o1777))?;
        }
        let at = |n: u32| dir.join(format!("X{n}"));
        let free = |n: &u32| !Path::new(&format!("/tmp/.X{n}-lock")).exists();
        let (number, l) = (20..200).filter(free).find_map(|n| Some((n, UnixListener::bind(at(n)).ok()?))).context("no display is free")?;
        sandbox::give(&at(number), ctx.user)?;
        l.set_nonblocking(true)?;
        let (user, wayland, at) = (ctx.user, wayland.to_path_buf(), Gone(at(number)));
        let task = tokio::spawn(async move {
            let _at = at;
            // Safe, because the listener keeps its file open for as long as it lives.
            let Ok(l) = (unsafe { tokio::io::unix::AsyncFd::register(l) }) else { return };
            loop {
                match l.readable().await {
                    // The first one stays in the queue, for the program that is started now.
                    Ok(mut r) => r.clear_ready(),
                    Err(_) => return,
                }
                if let Err(e) = Self::serve(number, l.get_ref(), &wayland, user).await {
                    tracing::warn!("X11: {e:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        });
        Ok(Self { number, task })
    }

    async fn serve(number: u32, l: &UnixListener, wayland: &Path, user: Option<u32>) -> Result<()> {
        let fd = l.as_raw_fd();
        let mut c = Command::new("xwayland-satellite");
        c.args([&format!(":{number}"), "-listenfd", &fd.to_string()]);
        c.env("WAYLAND_DISPLAY", wayland).env("XDG_RUNTIME_DIR", wayland.parent().context("no folder")?);
        c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).kill_on_drop(true);
        if let Some(u) = user {
            c.uid(u).gid(u);
        }
        unsafe {
            c.pre_exec(move || Ok(fcntl_setfd(std::os::fd::BorrowedFd::borrow_raw(fd), FdFlags::empty())?));
        }
        let status = c.spawn().context("starting xwayland-satellite")?.wait().await?;
        anyhow::ensure!(status.success(), "xwayland-satellite ended with {status}");
        Ok(())
    }
}

impl Drop for X11 {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A file that goes with its owner.
struct Gone(PathBuf);

impl Drop for Gone {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

/// Gets what earlier starts needed, in their order, before the app asks for it.
async fn fill(ctx: Arc<Ctx>, list: Arc<Manifest>, trace: Vec<Hash>) {
    let mut wanted: HashMap<Hash, Option<(&[Piece], usize)>> = trace.iter().map(|h| (*h, None)).collect();
    for e in &list.entries {
        let Kind::File { pieces, .. } = &e.kind else { continue };
        for (i, p) in pieces.iter().enumerate() {
            if let Some(w @ None) = wanted.get_mut(&p.hash) {
                *w = Some((pieces, i));
            }
        }
    }
    let first: Vec<(Vec<Piece>, usize)> = trace.iter().filter_map(|h| wanted.remove(h).flatten()).map(|(p, i)| (p.to_vec(), i)).collect();
    drop(list);
    let c = ctx.clone();
    let r = async {
        ctx.cache.clone().fill(first.clone()).await?;
        tokio::task::spawn_blocking(move || {
            let keep: HashSet<Hash> = first.iter().map(|f| c.cache.touch(&f.0)).collect();
            c.cache.trim(&keep)
        })
        .await?
    };
    if let Err(e) = r.await {
        tracing::warn!("getting an app: {e:#}");
    }
}
