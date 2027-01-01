//! The home folder on the server, for one run of an app. Every call of the app is done there, on the real files, so
//! both sides always see the same. Two things make that fast enough: what was read stays in the memory of this PC for
//! as long as the file is the same, and small writes are collected for a moment and sent together.
//!
//! If programs may be on the drive of this PC, so may games. What is read of those stays there, for the next time.

use std::{
    collections::HashMap,
    ffi::OsStr,
    os::unix::ffi::OsStrExt,
    path::Path,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result};
use fuser::{Request as Request_, *};
use lift::{Class, Failure, Hash, HomeRequest as Ask, Login, Moment, Name, Part, Place, Request, Response, RunId, Stat, Time, link::Link, net};
use rustix::fs::OFlags;
use tokio::{
    runtime::Handle,
    sync::{Mutex as Slow, watch},
};

use crate::{
    cache::{BLOCK, Cache, Copy},
    figures,
    run::call,
};

/// How long the kernel believes what it was told about names, sizes and rights.
const TTL: Duration = Duration::from_secs(1);
/// Writes go out after this time, or when there are this many.
const WAIT: Duration = Duration::from_millis(20);
const PARTS: usize = 256;
const BYTES: usize = 1 << 20;
/// Whoever owns files that aren't the login's, as this PC knows no others.
const NOBODY: u32 = 65534;
const ROOT: u64 = 1;
/// Where games are. Nothing else of a home folder is ever on the drive, because it may be private.
const GAMES: [&str; 10] = [
    "Games/",
    ".local/share/Steam/steamapps/",
    ".local/share/PrismLauncher/",
    ".local/share/bottles/",
    // Steam brings its own programs, too.
    ".local/share/Steam/steamui/",
    ".local/share/Steam/ubuntu12_32/",
    ".local/share/Steam/ubuntu12_64/",
    ".local/share/Steam/steamrt32/",
    ".local/share/Steam/steamrt64/",
    ".local/share/Steam/compatibilitytools.d/",
];
/// Smaller files aren't worth it, and may hold a password.
const LARGE: u64 = 128 << 10;
/// Files that changed later than this may do so again without a new time, as the server's kernel takes up to 35 seconds
/// to notice what is written through a mapping.
const QUIET: Duration = Duration::from_secs(40);
/// A file that is open for longer than this is likely needed again, so all of it is fetched.
const LONG: Duration = Duration::from_secs(5);
/// Most of that which is fetched at once.
const FILL: u64 = 1 << 20;

type Res<T> = Result<T, Errno>;
/// The contents of a file at some time.
type Version = (Moment, u64, u64);

fn version(s: &Stat) -> Version {
    (s.mtime, s.size, s.ino)
}

struct Node {
    parent: u64,
    name: Vec<u8>,
    /// Number of the file on the server. Another one means that it was replaced.
    there: u64,
    /// How often the kernel was told about it, which it counts too.
    lookups: u64,
    /// It has no name any more, so it can only be reached while it is open.
    gone: bool,
    /// What the kernel has in its cache, unless that is a mix.
    known: Option<Version>,
    /// How many names it has there.
    links: u32,
    open: Vec<u64>,
}

struct Tree {
    nodes: HashMap<u64, Node>,
    names: HashMap<(u64, Vec<u8>), u64>,
    next: u64,
}

impl Tree {
    fn new() -> Self {
        let root = Node { parent: ROOT, name: vec![], there: 0, lookups: 1, gone: false, known: None, links: 1, open: vec![] };
        Self { nodes: HashMap::from([(ROOT, root)]), names: HashMap::new(), next: ROOT + 1 }
    }

    fn path(&self, ino: u64) -> Res<Name> {
        let (mut at, mut parts) = (ino, vec![]);
        while at != ROOT {
            let n = self.nodes.get(&at).filter(|n| !n.gone).ok_or(Errno::ESTALE)?;
            parts.push(&n.name[..]);
            at = n.parent;
        }
        parts.reverse();
        Ok(Name(parts.join(&b'/')))
    }

    fn child(&self, dir: u64, name: &OsStr) -> Res<Name> {
        let mut p = self.path(dir)?.0;
        if !p.is_empty() {
            p.push(b'/');
        }
        p.extend(name.as_bytes());
        Ok(Name(p))
    }

    /// Notes that the kernel is told about a file. Says also whether its contents have changed since the last time.
    fn enter(&mut self, dir: u64, name: &[u8], s: &Stat) -> (u64, bool) {
        let key = (dir, name.to_vec());
        if let Some(i) = self.names.get(&key).copied() {
            if self.nodes[&i].there == s.ino {
                self.nodes.get_mut(&i).unwrap().lookups += 1;
                return (i, self.seen(i, s));
            }
            self.detach(dir, name);
        }
        let i = self.next;
        self.next += 1;
        self.nodes.insert(i, Node { parent: dir, name: name.into(), there: s.ino, lookups: 1, gone: false, known: Some(version(s)), links: s.links, open: vec![] });
        self.names.insert(key, i);
        (i, false)
    }

    /// Whether the kernel has something else in its cache than what is there now.
    fn seen(&mut self, ino: u64, s: &Stat) -> bool {
        let v = Some(version(s));
        self.nodes.get_mut(&ino).is_some_and(|n| {
            n.links = s.links;
            std::mem::replace(&mut n.known, v) != v
        })
    }

    /// Other names of a file, each of which is a file of its own to the kernel.
    fn others(&self, dir: u64, name: &[u8]) -> Vec<u64> {
        let Some(n) = self.names.get(&(dir, name.to_vec())).and_then(|i| self.nodes.get(i)).filter(|n| n.links > 1) else { return vec![] };
        self.nodes.iter().filter(|(_, o)| o.there == n.there && !std::ptr::eq(*o, n)).map(|(i, _)| *i).collect()
    }

    fn detach(&mut self, dir: u64, name: &[u8]) {
        if let Some(i) = self.names.remove(&(dir, name.to_vec()))
            && let Some(n) = self.nodes.get_mut(&i)
        {
            n.gone = true;
            self.sweep(i);
        }
    }

    fn rename(&mut self, from: (u64, &[u8]), to: (u64, &[u8]), exchange: bool) {
        let old = self.names.remove(&(from.0, from.1.to_vec()));
        if exchange {
            let other = self.names.remove(&(to.0, to.1.to_vec()));
            other.into_iter().for_each(|i| self.settle(i, from));
        } else {
            self.detach(to.0, to.1);
        }
        old.into_iter().for_each(|i| self.settle(i, to));
    }

    fn settle(&mut self, ino: u64, at: (u64, &[u8])) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            (n.parent, n.name) = (at.0, at.1.into());
            self.names.insert((at.0, at.1.into()), ino);
        }
    }

    fn forget(&mut self, ino: u64, times: u64) {
        if let Some(n) = self.nodes.get_mut(&ino) {
            n.lookups = n.lookups.saturating_sub(times);
            self.sweep(ino);
        }
    }

    fn sweep(&mut self, ino: u64) {
        if let Some(n) = self.nodes.get(&ino)
            && n.lookups == 0
            && n.open.is_empty()
            && ino != ROOT
        {
            let n = self.nodes.remove(&ino).unwrap();
            if !n.gone {
                self.names.remove(&(n.parent, n.name));
            }
        }
    }
}

/// Writes that the server hasn't got yet.
#[derive(Default)]
struct Pending {
    file: u64,
    parts: Vec<Part>,
    bytes: usize,
    /// Someone will send them soon.
    soon: bool,
    /// What went wrong with earlier ones. The app hears of it when it closes or syncs the file.
    error: Option<Errno>,
}

#[derive(Clone, Copy)]
struct File {
    ino: u64,
    flags: OFlags,
}

/// What an open file has on the drive.
struct Kept {
    copy: Arc<Copy>,
    /// The file as it was then. The copy only counts while it is the same.
    then: Stat,
    /// When that was last so, or nothing if it isn't any more.
    checked: Mutex<Option<Instant>>,
}

/// Says at the end that nobody fills a copy any more.
struct Filling<'a>(&'a AtomicBool);

impl Drop for Filling<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Relaxed);
    }
}

fn same(a: &Stat, b: &Stat) -> bool {
    (version(a), a.ctime) == (version(b), b.ctime)
}

/// Whether a file may be on the drive.
fn game(path: &[u8], s: &Stat) -> bool {
    kind(s.mode) == FileType::RegularFile
        && s.size >= LARGE
        && GAMES.iter().any(|g| path.starts_with(g.as_bytes()))
        && [s.mtime, s.ctime].iter().all(|t| SystemTime::now().duration_since(time(*t)).is_ok_and(|d| d > QUIET))
}

/// Where games go, and which server they are from.
pub type Drive = (Arc<Cache>, Hash);

struct Shared {
    link: Link,
    run: RunId,
    op: AtomicU64,
    next: AtomicU64,
    tree: Mutex<Tree>,
    files: Mutex<HashMap<u64, File>>,
    drive: Option<Drive>,
    /// Held by whoever gets the rest of a file, one after another.
    filling: Slow<()>,
    /// Reads that the app waits for.
    waiting: AtomicUsize,
    /// Whether the server can reserve room for files.
    reserves: bool,
    kept: Mutex<HashMap<u64, Arc<Kept>>>,
    dirs: Mutex<HashMap<u64, Arc<Vec<(Name, Stat)>>>>,
    /// By file, as several that are open can be the same one.
    pending: Mutex<HashMap<u64, Arc<Slow<Pending>>>>,
    /// The login's numbers, and who that is on this PC.
    login: (u32, u32),
    here: (u32, u32),
    over: watch::Sender<bool>,
    kernel: OnceLock<Notifier>,
}

fn time(m: Moment) -> SystemTime {
    let s = Duration::from_secs(m.0.unsigned_abs());
    let t = if m.0 < 0 { SystemTime::UNIX_EPOCH.checked_sub(s) } else { SystemTime::UNIX_EPOCH.checked_add(s) };
    t.and_then(|t| t.checked_add(Duration::from_nanos(m.1 as u64))).unwrap_or(SystemTime::UNIX_EPOCH)
}

fn moment(t: TimeOrNow) -> Time {
    match t {
        TimeOrNow::Now => Time::Now,
        TimeOrNow::SpecificTime(t) => Time::At(match t.duration_since(SystemTime::UNIX_EPOCH) {
            Ok(d) => Moment(d.as_secs() as i64, d.subsec_nanos()),
            Err(e) => match (e.duration().as_secs() as i64, e.duration().subsec_nanos()) {
                (s, 0) => Moment(-s, 0),
                (s, n) => Moment(-s - 1, 1_000_000_000 - n),
            },
        }),
    }
}

fn kind(mode: u32) -> FileType {
    use rustix::fs::FileType as T;
    match T::from_raw_mode(mode) {
        T::Directory => FileType::Directory,
        T::Symlink => FileType::Symlink,
        T::Socket => FileType::Socket,
        T::Fifo => FileType::NamedPipe,
        T::CharacterDevice => FileType::CharDevice,
        T::BlockDevice => FileType::BlockDevice,
        _ => FileType::RegularFile,
    }
}

/// Requests that must not be done twice, should the connection break before the answer.
fn once(a: &Ask) -> bool {
    matches!(a, Ask::Write { .. } | Ask::MakeDir { .. } | Ask::MakeNode { .. } | Ask::MakeLink { .. } | Ask::HardLink { .. } | Ask::Remove { .. } | Ask::Rename { .. } | Ask::Reserve { .. })
}

impl Shared {
    /// `Err(None)` says that the server has no such open file.
    async fn send(&self, r: &Request, class: Class) -> Result<Response, Option<Errno>> {
        let mut over = self.over.subscribe();
        let r = tokio::select! {
            r = call(&self.link, class, r) => r,
            _ = over.wait_for(|o| *o) => return Err(Some(Errno::EIO)),
        };
        r.map_err(|e| match net::failure(&e) {
            Some(Failure::NotOpen) => None,
            Some(Failure::Os(n)) => Some(Errno::from_i32(*n)),
            Some(Failure::NotFound) => Some(Errno::ENOENT),
            Some(Failure::Denied) => Some(Errno::EACCES),
            Some(Failure::Over) => Some(Errno::EIO),
            _ => {
                tracing::warn!("home folder: {e:#}");
                Some(Errno::EIO)
            }
        })
    }

    fn request(&self, what: Ask) -> Request {
        let op = if once(&what) { self.op.fetch_add(1, Ordering::Relaxed) } else { 0 };
        Request::Home { run: self.run, op, what }
    }

    async fn ask(&self, what: Ask) -> Res<Response> {
        let begun = Instant::now();
        let r = self.send(&self.request(what), Class::Blocking).await;
        figures::waited(begun);
        r.map_err(|e| e.unwrap_or(Errno::EBADF))
    }

    async fn stat(&self, what: Ask) -> Res<Stat> {
        if let Response::Stat(s) = self.ask(what).await? { Ok(s) } else { Err(Errno::EIO) }
    }

    /// Asks about an open file. A server that was restarted has it open no more, but the file is still there.
    async fn ask_file(&self, file: u64, what: Ask) -> Res<Response> {
        let class = if matches!(what, Ask::Write { .. }) { Class::Data } else { Class::Blocking };
        self.ask_as(file, what, class).await
    }

    async fn ask_as(&self, file: u64, what: Ask, class: Class) -> Res<Response> {
        let r = self.request(what);
        let begun = Instant::now();
        let sent = self.send(&r, class).await;
        if class == Class::Blocking {
            figures::waited(begun);
        }
        match sent {
            Err(None) => {}
            r => return r.map_err(|e| e.unwrap_or(Errno::EIO)),
        }
        let f = self.files.lock().unwrap().get(&file).copied().ok_or(Errno::EBADF)?;
        let (path, there) = {
            let t = self.tree.lock().unwrap();
            (t.path(f.ino)?, t.nodes.get(&f.ino).ok_or(Errno::ESTALE)?.there)
        };
        let flags = (f.flags - OFlags::CREATE - OFlags::EXCL - OFlags::TRUNC).bits();
        if self.stat(Ask::Open { file, path, flags, mode: 0 }).await?.ino != there {
            let _ = self.ask(Ask::Close { file }).await;
            return Err(Errno::ESTALE);
        }
        let Request::Home { what, .. } = r else { unreachable!("made above") };
        self.send(&self.request(what), class).await.map_err(|e| e.unwrap_or(Errno::EIO))
    }

    fn attr(&self, ino: u64, s: &Stat) -> FileAttr {
        let who = |there: u32, login: u32, here: u32| if there == login { here } else { NOBODY };
        FileAttr {
            ino: INodeNo(ino),
            size: s.size,
            blocks: s.blocks,
            atime: time(s.atime),
            mtime: time(s.mtime),
            ctime: time(s.ctime),
            crtime: time(s.ctime),
            kind: kind(s.mode),
            perm: s.mode as u16 & 0o7777,
            nlink: s.links,
            uid: who(s.uid, self.login.0, self.here.0),
            gid: who(s.gid, self.login.1, self.here.1),
            rdev: 0,
            blksize: 65536,
            flags: 0,
        }
    }

    /// Makes the kernel forget contents that someone has changed on the server.
    async fn refresh(self: &Arc<Self>, inos: Vec<u64>) {
        if inos.is_empty() {
            return;
        }
        let s = self.clone();
        // It may wait for reads and writes that others here answer.
        let _ = tokio::task::spawn_blocking(move || {
            for i in inos {
                if let Some(Err(e)) = s.kernel.get().map(|k| k.inval_inode(INodeNo(i), 0, 0))
                    && e.kind() != std::io::ErrorKind::NotFound
                {
                    tracing::debug!("the kernel keeps old contents: {e}");
                }
            }
        })
        .await;
    }

    async fn enter(self: &Arc<Self>, dir: u64, name: &OsStr, s: &Stat) -> FileAttr {
        let (ino, changed) = self.tree.lock().unwrap().enter(dir, name.as_bytes(), s);
        if changed {
            self.refresh(vec![ino]).await;
        }
        self.attr(ino, s)
    }

    // ---- Writes -------------------------------------------------------------------------------------------------------

    async fn flush(&self, ino: u64, p: &mut Pending) {
        if p.parts.is_empty() {
            return;
        }
        p.bytes = 0;
        let what = Ask::Write { file: p.file, parts: std::mem::take(&mut p.parts) };
        match self.ask_file(p.file, what).await {
            Ok(Response::Wrote { before, after }) => {
                if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
                    // If nobody else wrote in between, the kernel has all of it.
                    n.known = n.known.filter(|k| *k == version(&before)).map(|_| version(&after));
                }
            }
            Ok(_) => p.error = Some(Errno::EIO),
            Err(e) => p.error = Some(e),
        }
    }

    /// Sends what is still here of a file, so that whatever comes next sees it.
    async fn drain(&self, ino: u64) {
        let p = self.pending.lock().unwrap().get(&ino).cloned();
        if let Some(p) = p {
            self.flush(ino, &mut *p.lock().await).await;
        }
    }

    async fn drain_all(&self) {
        let all: Vec<u64> = self.pending.lock().unwrap().keys().copied().collect();
        for i in all {
            self.drain(i).await;
        }
    }

    async fn write(self: &Arc<Self>, ino: u64, file: u64, at: u64, data: Vec<u8>) -> Res<()> {
        let pending = self.pending.lock().unwrap().entry(ino).or_default().clone();
        let mut p = pending.lock().await;
        if p.file != file {
            self.flush(ino, &mut p).await;
            p.file = file;
        }
        if let Some(e) = p.error.take() {
            return Err(e);
        }
        p.bytes += data.len();
        match p.parts.last_mut() {
            Some(l) if l.at + l.data.len() as u64 == at => l.data.extend(data),
            _ => p.parts.push(Part { at, data }),
        }
        if p.bytes >= BYTES || p.parts.len() >= PARTS {
            self.flush(ino, &mut p).await;
            return p.error.take().map_or(Ok(()), Err);
        }
        if !std::mem::replace(&mut p.soon, true) {
            let (s, pending) = (self.clone(), pending.clone());
            tokio::spawn(async move {
                tokio::time::sleep(WAIT).await;
                let mut p = pending.lock().await;
                p.soon = false;
                s.flush(ino, &mut p).await;
            });
        }
        Ok(())
    }

    /// Sends everything, and says what went wrong since the last time.
    async fn settle(&self, ino: u64) -> Res<()> {
        let p = self.pending.lock().unwrap().get(&ino).cloned();
        let Some(p) = p else { return Ok(()) };
        let mut p = p.lock().await;
        self.flush(ino, &mut p).await;
        p.error.take().map_or(Ok(()), Err)
    }

    // ---- Calls --------------------------------------------------------------------------------------------------------

    fn path(&self, ino: u64) -> Res<Name> {
        self.tree.lock().unwrap().path(ino)
    }

    fn child(&self, dir: INodeNo, name: &OsStr) -> Res<Name> {
        self.tree.lock().unwrap().child(dir.0, name)
    }

    /// `None` if there is nothing with this name.
    async fn lookup(self: &Arc<Self>, dir: INodeNo, name: &OsStr) -> Res<Option<FileAttr>> {
        let (path, old) = {
            let t = self.tree.lock().unwrap();
            (t.child(dir.0, name)?, t.names.get(&(dir.0, name.as_bytes().to_vec())).copied())
        };
        if let Some(i) = old {
            self.drain(i).await;
        }
        match self.stat(Ask::Stat(Place::Path(path))).await {
            Ok(s) => Ok(Some(self.enter(dir.0, name, &s).await)),
            Err(Errno::ENOENT) => {
                self.tree.lock().unwrap().detach(dir.0, name.as_bytes());
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Something that was just made.
    async fn made(self: &Arc<Self>, dir: INodeNo, name: &OsStr, what: Ask) -> Res<FileAttr> {
        let s = self.stat(what).await?;
        Ok(self.enter(dir.0, name, &s).await)
    }

    async fn getattr(self: &Arc<Self>, ino: u64) -> Res<FileAttr> {
        self.drain(ino).await;
        let (open, there) = {
            let t = self.tree.lock().unwrap();
            let n = t.nodes.get(&ino).ok_or(Errno::ESTALE)?;
            (n.open.last().copied(), n.there)
        };
        let open = match open {
            Some(f) => match self.ask_file(f, Ask::Stat(Place::Open(f))).await {
                Ok(Response::Stat(s)) => Some(s),
                Ok(_) => return Err(Errno::EIO),
                // It was closed just now.
                Err(Errno::EBADF) => None,
                Err(e) => return Err(e),
            },
            None => None,
        };
        let s = match open {
            Some(s) => s,
            None => self.stat(Ask::Stat(Place::Path(self.path(ino)?))).await?,
        };
        if ino != ROOT && s.ino != there {
            return Err(Errno::ESTALE);
        }
        if self.tree.lock().unwrap().seen(ino, &s) && kind(s.mode) == FileType::RegularFile {
            self.refresh(vec![ino]).await;
        }
        Ok(self.attr(ino, &s))
    }

    async fn setattr(self: &Arc<Self>, ino: u64, c: SetAttr, file: Option<u64>) -> Res<FileAttr> {
        // Files belong to the login, and nobody else can be told apart here.
        if c.uid.is_some_and(|u| u != self.here.0) || c.gid.is_some_and(|g| g != self.here.1) {
            return Err(Errno::EPERM);
        }
        self.drain(ino).await;
        if c.size.is_none() && c.mode.is_none() && c.atime.is_none() && c.mtime.is_none() {
            return self.getattr(ino).await;
        }
        let (size, mode, atime, mtime) = (c.size, c.mode.map(|m| m.bits() as u32), c.atime.map(moment), c.mtime.map(moment));
        let open = file.or_else(|| self.tree.lock().unwrap().nodes.get(&ino).filter(|n| n.gone).and_then(|n| n.open.last().copied()));
        let s = match open {
            Some(f) => match self.ask_file(f, Ask::Set { place: Place::Open(f), size, mode, atime, mtime }).await? {
                Response::Stat(s) => s,
                _ => return Err(Errno::EIO),
            },
            None => self.stat(Ask::Set { place: Place::Path(self.path(ino)?), size, mode, atime, mtime }).await?,
        };
        if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
            if n.known != Some(version(&s)) {
                // Someone else may have written as well, and there is no telling.
                n.known = None;
            }
        }
        Ok(self.attr(ino, &s))
    }

    fn opened(&self, ino: u64, file: u64, flags: OFlags) {
        self.files.lock().unwrap().insert(file, File { ino, flags });
        if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
            n.open.push(file);
        }
    }

    /// Returns also whether what the kernel has of this file is still right.
    async fn open(self: &Arc<Self>, ino: u64, flags: OFlags) -> Res<(u64, bool)> {
        self.drain(ino).await;
        let (path, there) = {
            let t = self.tree.lock().unwrap();
            (t.path(ino)?, t.nodes.get(&ino).ok_or(Errno::ESTALE)?.there)
        };
        let file = self.next.fetch_add(1, Ordering::Relaxed);
        let name = path.clone();
        let s = self.stat(Ask::Open { file, path, flags: flags.bits(), mode: 0 }).await?;
        if s.ino != there {
            let _ = self.ask(Ask::Close { file }).await;
            return Err(Errno::ESTALE);
        }
        let changed = self.tree.lock().unwrap().seen(ino, &s);
        self.opened(ino, file, flags);
        if let Some((cache, server)) = &self.drive
            && flags & OFlags::ACCMODE == OFlags::RDONLY
            && !flags.contains(OFlags::TRUNC)
            && game(&name.0, &s)
        {
            let id = Hash::of(&postcard::to_stdvec(&("home", server, s.ino, s.size, s.mtime, s.ctime)).expect("always encodes"));
            match cache.copy(id, s.size) {
                Ok(copy) => {
                    let k = Arc::new(Kept { copy, then: s, checked: Mutex::new(Some(Instant::now())) });
                    self.kept.lock().unwrap().insert(file, k.clone());
                    tokio::spawn(self.clone().fill(file, k));
                }
                Err(e) => tracing::warn!("cache: {e:#}"),
            }
        }
        Ok((file, !changed && !flags.contains(OFlags::TRUNC)))
    }

    async fn create(self: &Arc<Self>, dir: INodeNo, name: &OsStr, mode: u32, flags: OFlags) -> Res<(FileAttr, u64)> {
        let path = self.child(dir, name)?;
        let file = self.next.fetch_add(1, Ordering::Relaxed);
        let a = self.made(dir, name, Ask::Open { file, path, flags: (flags | OFlags::CREATE).bits(), mode }).await?;
        self.opened(a.ino.0, file, flags);
        Ok((a, file))
    }

    async fn release(&self, file: u64) {
        let Some(ino) = self.files.lock().unwrap().get(&file).map(|f| f.ino) else { return };
        self.drain(ino).await;
        // First here, so that nobody asks for it any more.
        self.files.lock().unwrap().remove(&file);
        self.kept.lock().unwrap().remove(&file);
        {
            let mut t = self.tree.lock().unwrap();
            if let Some(n) = t.nodes.get_mut(&ino) {
                n.open.retain(|f| *f != file);
                if n.open.is_empty() {
                    self.pending.lock().unwrap().remove(&ino);
                }
                t.sweep(ino);
            }
        }
        let _ = self.ask(Ask::Close { file }).await;
    }

    // ---- Reads --------------------------------------------------------------------------------------------------------

    async fn read(self: &Arc<Self>, ino: u64, file: u64, at: u64, len: u32) -> Res<Vec<u8>> {
        self.drain(ino).await;
        let kept = self.kept.lock().unwrap().get(&file).cloned();
        if let Some(k) = kept
            && self.current(ino, file, &k).await?
        {
            return self.read_kept(file, k, at, len).await;
        }
        self.fetch(file, at, len).await
    }

    async fn fetch(&self, file: u64, at: u64, len: u32) -> Res<Vec<u8>> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let r = self.ask_file(file, Ask::Read { file, at, len }).await;
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        let Response::Blob(b) = r? else { return Err(Errno::EIO) };
        figures::fetched(b.len());
        Ok(b)
    }

    /// Gets the rest of a file while the app has it open, so that it waits for the network less and less.
    async fn fill(self: Arc<Self>, file: u64, k: Arc<Kept>) {
        tokio::time::sleep(LONG).await;
        let open = || self.kept.lock().unwrap().contains_key(&file) && !*self.over.borrow();
        if !open() || k.copy.gap(0, BLOCK).is_none() || k.copy.filling.swap(true, Ordering::Relaxed) {
            return;
        }
        let _done = Filling(&k.copy.filling);
        let _turn = self.filling.lock().await;
        let Some((cache, _)) = self.drive.clone() else { return };
        let mut from = 0;
        while let Some((at, len)) = k.copy.gap(from, FILL) {
            while open() && self.waiting.load(Ordering::Relaxed) > 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            if !open() {
                return;
            }
            let Ok(Response::Blob(data)) = self.ask_as(file, Ask::Read { file, at, len: len as u32 }, Class::Background).await else { return };
            if data.len() as u64 != len || !matches!(self.check(file, &k).await, Ok(true)) {
                return;
            }
            let (cache, k) = (cache.clone(), k.clone());
            if !tokio::task::spawn_blocking(move || cache.keep(&k.copy, at, &data)).await.unwrap_or(false) {
                return;
            }
            from = at + len;
        }
    }

    /// Whether the file is still the one that was copied. Asks as often as the kernel does for its own copy.
    async fn current(&self, ino: u64, file: u64, k: &Kept) -> Res<bool> {
        let Some(checked) = *k.checked.lock().unwrap() else { return Ok(false) };
        let known = self.tree.lock().unwrap().nodes.get(&ino).and_then(|n| n.known);
        if checked.elapsed() < TTL && known == Some(version(&k.then)) {
            return Ok(true);
        }
        self.check(file, k).await
    }

    async fn check(&self, file: u64, k: &Kept) -> Res<bool> {
        let Response::Stat(s) = self.ask_file(file, Ask::Stat(Place::Open(file))).await? else { return Err(Errno::EIO) };
        let mut c = k.checked.lock().unwrap();
        *c = c.filter(|_| same(&s, &k.then)).map(|_| Instant::now());
        Ok(c.is_some())
    }

    async fn read_kept(self: &Arc<Self>, file: u64, k: Arc<Kept>, at: u64, len: u32) -> Res<Vec<u8>> {
        if let Some(b) = k.copy.read(at, len as usize) {
            figures::here(b.len());
            return Ok(b);
        }
        let end = (at + len as u64).min(k.copy.size);
        let first = at / BLOCK * BLOCK;
        let whole = end.next_multiple_of(BLOCK).min(k.copy.size) - first;
        let data = self.fetch(file, first, whole as u32).await?;
        let part = data.get((at - first) as usize..data.len().min((end - first) as usize)).unwrap_or_default().to_vec();
        if data.len() as u64 == whole {
            let s = self.clone();
            // The app doesn't wait for this.
            tokio::spawn(async move {
                // If it is the same after reading, it was the same while reading.
                if let (Ok(true), Some((cache, _))) = (s.check(file, &k).await, s.drive.clone()) {
                    let _ = tokio::task::spawn_blocking(move || cache.keep(&k.copy, first, &data)).await;
                }
            });
        }
        Ok(part)
    }

    /// Takes room for a part of a file, or frees it.
    async fn reserve(&self, ino: u64, file: u64, flags: u32, at: u64, len: u64) -> Res<()> {
        if !self.reserves {
            return Err(Errno::EOPNOTSUPP);
        }
        self.drain(ino).await;
        self.ask_file(file, Ask::Reserve { file, flags, at, len }).await?;
        // Its size and times may be others now, and there is no telling who did that.
        if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
            n.known = None;
        }
        Ok(())
    }

    async fn list(&self, ino: u64, dir: u64) -> Res<Arc<Vec<(Name, Stat)>>> {
        // Or the sizes in the list would be too small.
        self.drain_all().await;
        let Response::List(l) = self.ask(Ask::List(self.path(ino)?)).await? else { return Err(Errno::EIO) };
        let l = Arc::new(l);
        self.dirs.lock().unwrap().insert(dir, l.clone());
        Ok(l)
    }
}

#[derive(Clone)]
struct Fs(Arc<Shared>, Handle);

/// Appending happens at the end that the kernel knows, because it may use the same open file for other writes.
fn flags(f: OpenFlags) -> OFlags {
    OFlags::from_bits_retain(f.0 as u32) & (OFlags::ACCMODE | OFlags::EXCL | OFlags::TRUNC)
}

fn masked(mode: Mode, umask: Mode) -> u32 {
    (mode.bits() & !umask.bits()) as u32
}

/// Answers from another task, so that a slow server holds up one request and not all.
macro_rules! go {
    ($self:ident, $reply:ident, |$s:ident| $work:expr, |$v:pat_param| $ok:expr) => {{
        let $s = $self.0.clone();
        $self.1.spawn(async move {
            let r: Res<_> = async { $work }.await;
            match r {
                Ok($v) => $ok,
                Err(e) => $reply.error(e),
            }
        });
    }};
}

impl Filesystem for Fs {
    fn init(&mut self, _: &Request_, c: &mut KernelConfig) -> std::io::Result<()> {
        let _ = c.set_max_readahead(1 << 20);
        let _ = c.set_max_background(64);
        for f in [InitFlags::FUSE_PARALLEL_DIROPS, InitFlags::FUSE_ATOMIC_O_TRUNC, InitFlags::FUSE_DO_READDIRPLUS] {
            let _ = c.add_capabilities(f);
        }
        Ok(())
    }

    fn lookup(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_os_string();
        go!(self, reply, |s| s.lookup(parent, &name).await, |a| match a {
            Some(a) => reply.entry(&TTL, &a, Generation(0)),
            None => reply.entry(&TTL, &nothing(), Generation(0)),
        });
    }

    fn forget(&self, _: &Request_, ino: INodeNo, times: u64) {
        self.0.tree.lock().unwrap().forget(ino.0, times);
    }

    fn getattr(&self, _: &Request_, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        go!(self, reply, |s| s.getattr(ino.0).await, |a| reply.attr(&TTL, &a));
    }

    fn setattr(&self, _: &Request_, ino: INodeNo, c: SetAttr, file: Option<FileHandle>, _: bool, reply: ReplyAttr) {
        go!(self, reply, |s| s.setattr(ino.0, c, file.map(|f| f.0)).await, |a| reply.attr(&TTL, &a));
    }

    fn readlink(&self, _: &Request_, ino: INodeNo, reply: ReplyData) {
        go!(self, reply, |s| s.ask(Ask::ReadLink(s.path(ino.0)?)).await, |r| match r {
            Response::Link(to) => reply.data(&to.0),
            _ => reply.error(Errno::EIO),
        });
    }

    fn mknod(&self, _: &Request_, parent: INodeNo, name: &OsStr, kind: FileType, mode: Mode, umask: Mode, _: u32, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let name = name.to_os_string();
        let kind = match kind {
            FileType::Socket => rustix::fs::FileType::Socket,
            FileType::NamedPipe => rustix::fs::FileType::Fifo,
            FileType::RegularFile => rustix::fs::FileType::RegularFile,
            _ => return reply.error(Errno::EPERM),
        };
        let mode = kind.as_raw_mode() | masked(mode, umask);
        go!(self, reply, |s| s.made(parent, &name, Ask::MakeNode { path: s.child(parent, &name)?, mode }).await, |a| reply.entry(&TTL, &a, Generation(0)));
    }

    fn mkdir(&self, _: &Request_, parent: INodeNo, name: &OsStr, mode: Mode, umask: Mode, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let (name, mode) = (name.to_os_string(), masked(mode, umask));
        go!(self, reply, |s| s.made(parent, &name, Ask::MakeDir { path: s.child(parent, &name)?, mode }).await, |a| reply.entry(&TTL, &a, Generation(0)));
    }

    fn symlink(&self, _: &Request_, parent: INodeNo, name: &OsStr, to: &Path, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let (name, to) = (name.to_os_string(), Name(to.as_os_str().as_bytes().into()));
        go!(self, reply, |s| s.made(parent, &name, Ask::MakeLink { path: s.child(parent, &name)?, to }).await, |a| reply.entry(&TTL, &a, Generation(0)));
    }

    fn link(&self, _: &Request_, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_os_string();
        go!(
            self,
            reply,
            |s| {
                s.drain(ino.0).await;
                let ask = Ask::HardLink { from: s.path(ino.0)?, to: s.child(parent, &name)? };
                s.made(parent, &name, ask).await
            },
            |a| reply.entry(&TTL, &a, Generation(0))
        );
    }

    fn unlink(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove(parent, name, false, reply);
    }

    fn rmdir(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.remove(parent, name, true, reply);
    }

    fn rename(&self, _: &Request_, parent: INodeNo, name: &OsStr, newparent: INodeNo, newname: &OsStr, flags: RenameFlags, _: Option<Owner>, reply: ReplyEmpty) {
        let (name, newname) = (name.to_os_string(), newname.to_os_string());
        go!(
            self,
            reply,
            |s| {
                // Whoever saves by renaming wants the contents to be there first.
                s.drain_all().await;
                s.ask(Ask::Rename { from: s.child(parent, &name)?, to: s.child(newparent, &newname)?, flags: flags.bits() }).await?;
                s.tree.lock().unwrap().rename((parent.0, name.as_bytes()), (newparent.0, newname.as_bytes()), flags.contains(RenameFlags::RENAME_EXCHANGE));
                Ok(())
            },
            |_| reply.ok()
        );
    }

    fn open(&self, _: &Request_, ino: INodeNo, f: OpenFlags, _: bool, reply: ReplyOpen) {
        go!(self, reply, |s| s.open(ino.0, flags(f)).await, |(file, same)| reply.opened(FileHandle(file), if same { FopenFlags::FOPEN_KEEP_CACHE } else { FopenFlags::empty() }));
    }

    fn create(&self, _: &Request_, parent: INodeNo, name: &OsStr, mode: Mode, umask: Mode, f: OpenFlags, _: bool, _: Owner, _: &[SecurityContext<'_>], reply: ReplyCreate) {
        let (name, mode) = (name.to_os_string(), masked(mode, umask));
        go!(self, reply, |s| s.create(parent, &name, mode, flags(f)).await, |(a, file)| reply.created(&TTL, &a, Generation(0), FileHandle(file), FopenFlags::empty()));
    }

    fn read(&self, _: &Request_, ino: INodeNo, file: FileHandle, at: u64, len: u32, _: OpenFlags, _: Option<LockOwner>, reply: ReplyData) {
        go!(self, reply, |s| s.read(ino.0, file.0, at, len).await, |b| reply.data(&b));
    }

    fn write(&self, _: &Request_, ino: INodeNo, file: FileHandle, at: u64, data: &[u8], _: WriteFlags, _: OpenFlags, _: Option<LockOwner>, reply: ReplyWrite) {
        let (data, len) = (data.to_vec(), data.len() as u32);
        go!(self, reply, |s| s.write(ino.0, file.0, at, data).await, |_| reply.written(len));
    }

    fn flush(&self, _: &Request_, ino: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        go!(self, reply, |s| s.settle(ino.0).await, |_| reply.ok());
    }

    fn fsync(&self, _: &Request_, ino: INodeNo, file: FileHandle, _: bool, reply: ReplyEmpty) {
        go!(
            self,
            reply,
            |s| {
                s.settle(ino.0).await?;
                s.ask_file(file.0, Ask::Sync { file: file.0 }).await
            },
            |_| reply.ok()
        );
    }

    fn fallocate(&self, _: &Request_, ino: INodeNo, file: FileHandle, at: u64, len: u64, mode: FallocateFlags, reply: ReplyEmpty) {
        go!(self, reply, |s| s.reserve(ino.0, file.0, mode.bits() as u32, at, len).await, |_| reply.ok());
    }

    fn release(&self, _: &Request_, _: INodeNo, file: FileHandle, _: OpenFlags, _: Option<LockOwner>, _: bool, reply: ReplyEmpty) {
        go!(self, reply, |s| Ok(s.release(file.0).await), |_| reply.ok());
    }

    fn opendir(&self, _: &Request_, _: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(self.0.next.fetch_add(1, Ordering::Relaxed)), FopenFlags::empty());
    }

    fn readdirplus(&self, _: &Request_, ino: INodeNo, dir: FileHandle, offset: u64, mut reply: ReplyDirectoryPlus) {
        go!(
            self,
            reply,
            |s| {
                let have = if offset > 0 { s.dirs.lock().unwrap().get(&dir.0).cloned() } else { None };
                let all = match have {
                    Some(l) => l,
                    None => s.list(ino.0, dir.0).await?,
                };
                let mut stale = vec![];
                {
                    let mut t = s.tree.lock().unwrap();
                    let parent = t.nodes.get(&ino.0).map_or(ROOT, |n| n.parent);
                    let mut full = false;
                    for (i, (name, to)) in [(".", ino.0), ("..", parent)].into_iter().enumerate().skip(offset as usize) {
                        full = full || reply.add_without_attr(INodeNo(to), i as u64 + 1, FileType::Directory, name);
                    }
                    for (i, (name, st)) in all.iter().enumerate().skip((offset as usize).saturating_sub(2)) {
                        if full {
                            break;
                        }
                        let (n, changed) = t.enter(ino.0, &name.0, st);
                        if changed {
                            stale.push(n);
                        }
                        full = reply.add(i as u64 + 3, OsStr::from_bytes(&name.0), &TTL, &s.attr(n, st), Generation(0));
                        if full {
                            t.forget(n, 1);
                        }
                    }
                }
                s.refresh(stale).await;
                Ok(())
            },
            |_| reply.ok()
        );
    }

    fn releasedir(&self, _: &Request_, _: INodeNo, dir: FileHandle, _: OpenFlags, reply: ReplyEmpty) {
        self.0.dirs.lock().unwrap().remove(&dir.0);
        reply.ok();
    }

    fn fsyncdir(&self, _: &Request_, _: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        reply.ok();
    }

    fn statfs(&self, _: &Request_, _: INodeNo, reply: ReplyStatfs) {
        go!(self, reply, |s| s.ask(Ask::Room).await, |r| match r {
            Response::Room(r) => reply.statfs(r.blocks, r.free, r.usable, r.files, r.free_files, r.block, 255, r.block),
            _ => reply.error(Errno::EIO),
        });
    }
}

impl Fs {
    fn remove(&self, parent: INodeNo, name: &OsStr, dir: bool, reply: ReplyEmpty) {
        let name = name.to_os_string();
        go!(
            self,
            reply,
            |s| {
                s.ask(Ask::Remove { path: s.child(parent, &name)?, dir }).await?;
                let others = {
                    let mut t = s.tree.lock().unwrap();
                    let o = if dir { vec![] } else { t.others(parent.0, name.as_bytes()) };
                    t.detach(parent.0, name.as_bytes());
                    o
                };
                // They have one name less now.
                s.refresh(others).await;
                Ok(())
            },
            |_| reply.ok()
        );
    }
}

/// Tells the kernel to remember that there is nothing.
fn nothing() -> FileAttr {
    let t = SystemTime::UNIX_EPOCH;
    FileAttr { ino: INodeNo(0), size: 0, blocks: 0, atime: t, mtime: t, ctime: t, crtime: t, kind: FileType::RegularFile, perm: 0, nlink: 0, uid: 0, gid: 0, rdev: 0, blksize: 0, flags: 0 }
}

pub struct Home {
    shared: Arc<Shared>,
    session: Option<BackgroundSession>,
}

impl Home {
    /// Shows the home folder of this run. Everything in it belongs to `here`, if it belongs to the login there.
    pub fn mount(link: Link, run: RunId, login: &Login, at: &Path, here: (u32, u32), drive: Option<Drive>, reserves: bool, rt: Handle) -> Result<Self> {
        let shared = Arc::new(Shared {
            link,
            run,
            op: 1.into(),
            next: 1.into(),
            tree: Mutex::new(Tree::new()),
            files: Mutex::default(),
            drive,
            filling: Slow::default(),
            waiting: 0.into(),
            reserves,
            kept: Mutex::default(),
            dirs: Mutex::default(),
            pending: Mutex::default(),
            login: (login.uid, login.gid),
            here,
            over: watch::channel(false).0,
            kernel: OnceLock::new(),
        });
        let mut c = Config::default();
        c.mount_options = vec![MountOption::NoSuid, MountOption::NoDev, MountOption::FSName("hotdesk-home".into()), MountOption::DefaultPermissions];
        // The apps run as another user than this program, if it runs as root.
        c.acl = if rustix::process::getuid().is_root() { SessionACL::All } else { SessionACL::Owner };
        c.n_threads = Some(2);
        c.clone_fd = true;
        std::fs::create_dir_all(at)?;
        let session = spawn_mount(Fs(shared.clone(), rt), at, &c).with_context(|| format!("mounting {}", at.display()))?;
        let _ = shared.kernel.set(session.notifier());
        Ok(Self { shared, session: Some(session) })
    }

    /// From now on, every call fails. A program that waits for one can't even be killed.
    pub fn give_up(&self) {
        self.shared.over.send_replace(true);
    }

    /// Sends what is still here, once the app has ended.
    pub async fn finish(mut self) {
        self.shared.drain_all().await;
        self.give_up();
        let s = self.session.take();
        let _ = tokio::task::spawn_blocking(move || drop(s)).await;
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        self.give_up();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(ino: u64, mtime: i64) -> Stat {
        Stat { ino, mtime: Moment(mtime, 0), ..Stat::default() }
    }

    #[test]
    fn files_keep_their_place() {
        let mut t = Tree::new();
        let path = |t: &Tree, i| t.path(i).map(|n| String::from_utf8(n.0).unwrap());
        let (dir, _) = t.enter(ROOT, b"dir", &stat(10, 0));
        let (a, _) = t.enter(dir, b"a", &stat(11, 0));
        assert_eq!(t.enter(dir, b"a", &stat(11, 0)), (a, false));
        assert_eq!(t.enter(dir, b"a", &stat(11, 1)), (a, true), "its contents have changed");
        assert_eq!(path(&t, a).unwrap(), "dir/a");
        t.rename((ROOT, b"dir"), (ROOT, b"other"), false);
        assert_eq!(path(&t, a).unwrap(), "other/a");

        // Something else took its name.
        let (b, _) = t.enter(dir, b"a", &stat(12, 0));
        assert!(b != a && path(&t, a).is_err() && path(&t, b).unwrap() == "other/a");
        t.forget(a, 3);
        assert!(!t.nodes.contains_key(&a));
        let (c, _) = t.enter(ROOT, b"c", &stat(13, 0));
        t.rename((dir, b"a"), (ROOT, b"c"), true);
        assert_eq!((path(&t, b).unwrap(), path(&t, c).unwrap()), ("c".into(), "other/a".into()));
        t.forget(c, 1);
        assert_eq!(t.names.len(), 2);
    }

    #[test]
    fn only_games_may_be_on_the_drive() {
        let s = |size, mtime| Stat { size, mode: 0o100644, mtime: Moment(mtime, 0), ..Stat::default() };
        assert!(game(b"Games/a/b.pak", &s(LARGE, 5)));
        assert!(game(b".local/share/Steam/steamapps/common/x", &s(LARGE, 5)));
        assert!(!game(b".local/share/Steam/config/config.vdf", &s(LARGE, 5)));
        assert!(!game(b"Documents/Games/a", &s(LARGE, 5)));
        assert!(!game(b"Games/small", &s(LARGE - 1, 5)));
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_secs() as i64;
        assert!(!game(b"Games/new", &s(LARGE, now)));
    }

    #[test]
    fn times_before_1970() {
        for m in [Moment(5, 7), Moment(-5, 7), Moment(-1, 0), Moment(0, 0)] {
            assert_eq!(moment(TimeOrNow::SpecificTime(time(m))), Time::At(m));
        }
    }
}
