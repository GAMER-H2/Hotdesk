//! The home folder on the server, for one run of an app. Every call of the app is done there, on the real files, so
//! both sides always see the same. Two things make that fast enough: what was read stays in the memory of this PC for
//! as long as the file is the same, and small writes are collected for a moment and sent together.
//!
//! If programs may be on the drive of this PC, so may games. What is read of those stays there, for the next time.
//!
//! Games have many files that hardly ever change, and each question about one costs a way to the server and back. So for
//! those the answers count for longer, and where an app goes through a folder, all of it comes at once.

use std::{
    collections::{HashMap, VecDeque},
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
use futures_util::{StreamExt, stream, stream::FuturesUnordered};
use hotdesk_store::unsqueeze;
use lift::{Class, Failure, Hash, HomeRequest as Ask, Login, Moment, Name, Part, Place, Request, Response, RunId, Stat, Time, Whole, link::Link, net};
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
/// The same for files of games that nobody has changed lately.
const HOLD: Duration = Duration::from_secs(10);
/// So many questions about files of one folder, or so many opened, mean that all of it is wanted.
const MANY: u32 = 3;
/// Folders with more in them than this are only asked about file by file.
const CROWD: usize = 5000;
/// Small files that are fetched together, and how much of them is held until an app wants it.
const BUNDLE: u64 = 1 << 20;
const HELD: usize = 64 << 20;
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
const LONG: Duration = Duration::from_secs(2);
/// Parts in which that is fetched, and how many are on the way at once, without and with an app that waits for others.
const FILL: u64 = 1 << 20;
const FLIGHTS: (usize, usize) = (8, 1);
/// How far the kernel reads ahead.
const AHEAD: u32 = 512 << 10;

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
    /// It is where games are.
    game: bool,
    /// What the server said last, and when.
    said: Option<(Stat, Instant)>,
}

struct Tree {
    nodes: HashMap<u64, Node>,
    names: HashMap<(u64, Vec<u8>), u64>,
    next: u64,
}

impl Tree {
    fn new() -> Self {
        let root = Node { parent: ROOT, name: vec![], there: 0, lookups: 1, gone: false, known: None, links: 1, open: vec![], game: false, said: None };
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
        let mut n = Node { parent: dir, name: name.into(), there: s.ino, lookups: 1, gone: false, known: Some(version(s)), links: s.links, open: vec![], game: false, said: Some((*s, Instant::now())) };
        self.names.insert(key, i);
        n.game = self.nodes.get(&dir).is_some_and(|d| d.game) || self.child(dir, OsStr::from_bytes(name)).is_ok_and(|p| at_home_of_games(&[&p.0[..], b"/"].concat()));
        self.nodes.insert(i, n);
        (i, false)
    }

    /// Whether the kernel has something else in its cache than what is there now.
    fn seen(&mut self, ino: u64, s: &Stat) -> bool {
        let v = Some(version(s));
        self.nodes.get_mut(&ino).is_some_and(|n| {
            n.links = s.links;
            n.said = Some((*s, Instant::now()));
            std::mem::replace(&mut n.known, v) != v
        })
    }

    /// What was said about a file that is still to be believed.
    fn said(&self, ino: u64) -> Option<Stat> {
        let n = self.nodes.get(&ino).filter(|n| n.game && !n.gone)?;
        n.said.filter(|(s, t)| t.elapsed() < HOLD && steady(s)).map(|s| s.0)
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

/// What a folder has, by name.
type Names = Arc<HashMap<Vec<u8>, Stat>>;

/// What is known about a folder of a game.
#[derive(Default)]
struct Folder {
    /// Lookups and opened files since the list was last made.
    asked: u32,
    opened: u32,
    list: Option<(Instant, Names)>,
    /// Goes up with each change from here, so that a list from before it doesn't count.
    changes: u64,
    /// Held by whoever gets the list.
    turn: Arc<Slow<()>>,
    /// It is too large, or the small files of it are on the way already.
    crowd: bool,
    bundled: Option<Instant>,
}

/// A small file, or nothing yet while it is on the way.
type Coming = watch::Receiver<Option<Arc<(Stat, Vec<u8>)>>>;

/// Small files that came before anyone asked, by their number on the server.
#[derive(Default)]
struct Small {
    files: HashMap<u64, Coming>,
    order: VecDeque<(u64, usize)>,
    bytes: usize,
}

fn at_home_of_games(path: &[u8]) -> bool {
    GAMES.iter().any(|g| path.starts_with(g.as_bytes()))
}

/// Whether it was the same for a while, and so likely stays that way.
fn quiet(s: &Stat) -> bool {
    [s.mtime, s.ctime].iter().all(|t| SystemTime::now().duration_since(time(*t)).is_ok_and(|d| d > QUIET))
}

/// Whether what is known of it may count for longer. Something with two names can change by the other one.
fn steady(s: &Stat) -> bool {
    quiet(s) && (s.links < 2 || kind(s.mode) == FileType::Directory)
}

fn same(a: &Stat, b: &Stat) -> bool {
    (version(a), a.ctime) == (version(b), b.ctime)
}

/// Whether a file may be on the drive.
fn game(path: &[u8], s: &Stat) -> bool {
    kind(s.mode) == FileType::RegularFile
        && s.size >= LARGE
        && at_home_of_games(path)
        && quiet(s)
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
    /// Whether it can send more at once, and compressed.
    packs: bool,
    folders: Mutex<HashMap<u64, Folder>>,
    small: Mutex<Small>,
    /// Open files that the server knows nothing of, because what they hold is here. If it is asked about one after all,
    /// that opens it there, as after a restart.
    light: Mutex<HashMap<u64, Option<Arc<(Stat, Vec<u8>)>>>>,
    /// What came when a small file was opened.
    whole: Mutex<HashMap<u64, Arc<(Stat, Vec<u8>)>>>,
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
        self.light.lock().unwrap().remove(&file);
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

    async fn enter(self: &Arc<Self>, dir: u64, name: &OsStr, s: &Stat) -> Told {
        let (ino, changed) = self.tree.lock().unwrap().enter(dir, name.as_bytes(), s);
        if changed {
            self.refresh(vec![ino]).await;
        }
        (self.attr(ino, s), self.ttl(ino, s))
    }

    fn ttl(&self, ino: u64, s: &Stat) -> Duration {
        let game = self.packs && self.tree.lock().unwrap().nodes.get(&ino).is_some_and(|n| n.game);
        if game && steady(s) { HOLD } else { TTL }
    }

    // ---- Folders of games ---------------------------------------------------------------------------------------------

    /// Something in this folder changes from here.
    fn dirty(&self, dir: u64) {
        if let Some(f) = self.folders.lock().unwrap().get_mut(&dir) {
            f.changes += 1;
            (f.list, f.bundled) = (None, None);
        }
    }

    /// This file does.
    fn touched(&self, ino: u64) {
        let dir = self.tree.lock().unwrap().nodes.get_mut(&ino).map(|n| {
            n.said = None;
            n.parent
        });
        if let Some(d) = dir {
            self.dirty(d);
        }
    }

    /// What a folder has, if it is one of a game and enough was asked about it to get all of it.
    async fn folder(self: &Arc<Self>, dir: u64) -> Option<Names> {
        if !self.packs || !self.tree.lock().unwrap().nodes.get(&dir).is_some_and(|n| n.game && !n.gone) {
            return None;
        }
        let fresh = |f: &Folder| f.list.as_ref().filter(|l| l.0.elapsed() < HOLD).map(|l| l.1.clone());
        let turn = {
            let mut all = self.folders.lock().unwrap();
            let f = all.entry(dir).or_default();
            if let Some(l) = fresh(f) {
                return Some(l);
            }
            f.asked += 1;
            if f.crowd || f.asked < MANY {
                return None;
            }
            f.turn.clone()
        };
        let _turn = turn.lock().await;
        if let Some(l) = self.folders.lock().unwrap().get(&dir).and_then(fresh) {
            return Some(l);
        }
        self.list(dir).await.ok()?;
        self.folders.lock().unwrap().get(&dir).and_then(fresh)
    }

    /// Notes what a folder has, unless something in it has changed since `changes`.
    fn learn(&self, dir: u64, changes: u64, l: &[(Name, Stat)]) {
        if let Some(f) = self.folders.lock().unwrap().get_mut(&dir).filter(|f| f.changes == changes) {
            (f.asked, f.crowd) = (0, l.len() > CROWD);
            f.list = (!f.crowd).then(|| (Instant::now(), Arc::new(l.iter().map(|(n, s)| (n.0.clone(), *s)).collect())));
        }
    }

    /// A small file that is here or on its way, as it was when this was said of it. Once an app has opened some of a
    /// folder, the others come too.
    async fn small(self: &Arc<Self>, ino: u64, s: &Stat) -> Option<Arc<(Stat, Vec<u8>)>> {
        let find = || self.small.lock().unwrap().files.get(&s.ino).cloned();
        let mut c = match find() {
            Some(c) => c,
            None => {
                let dir = self.tree.lock().unwrap().nodes.get(&ino)?.parent;
                let list = {
                    let mut all = self.folders.lock().unwrap();
                    let f = all.entry(dir).or_default();
                    f.opened += 1;
                    if f.opened < MANY || f.bundled.is_some_and(|t| t.elapsed() < HOLD * 6) {
                        return None;
                    }
                    f.list.as_ref().filter(|l| l.0.elapsed() < HOLD).map(|l| l.1.clone())
                };
                let list = match list {
                    Some(l) => l,
                    None => {
                        self.folders.lock().unwrap().get_mut(&dir)?.asked = MANY;
                        self.folder(dir).await?
                    }
                };
                let name = self.tree.lock().unwrap().nodes.get(&ino)?.name.clone();
                self.clone().bundle(dir, &list, &name);
                find()?
            }
        };
        let got = c.wait_for(Option::is_some).await.ok()?.clone()?;
        same(&got.0, s).then_some(got)
    }

    /// Gets all small files of a folder that aren't here yet, beginning with this one.
    fn bundle(self: Arc<Self>, dir: u64, list: &HashMap<Vec<u8>, Stat>, first: &[u8]) {
        let Ok(path) = self.path(dir) else { return };
        {
            let mut all = self.folders.lock().unwrap();
            let Some(f) = all.get_mut(&dir) else { return };
            // Someone else was faster.
            if f.bundled.is_some_and(|t| t.elapsed() < HOLD) {
                return;
            }
            (f.bundled, f.opened) = (Some(Instant::now()), 0);
        }
        let mut want: Vec<_> = list.iter().filter(|(_, s)| kind(s.mode) == FileType::RegularFile && (1..LARGE).contains(&s.size) && quiet(s)).collect();
        // Apps mostly go by name, if they go by anything.
        want.sort_by_key(|(n, _)| (n.as_slice() < first, n.as_slice()));
        let (mut parts, mut bytes, mut total) = (vec![], BUNDLE, 0);
        {
            let mut small = self.small.lock().unwrap();
            for (n, s) in want {
                total += s.size as usize;
                if total > HELD / 2 {
                    break;
                }
                if small.files.contains_key(&s.ino) {
                    continue;
                }
                if bytes + s.size > BUNDLE {
                    parts.push((vec![], HashMap::new()));
                    bytes = 0;
                }
                bytes += s.size;
                let (tx, rx) = watch::channel(None);
                let (names, to) = parts.last_mut().expect("just made");
                names.push(Name(n.clone()));
                to.insert(s.ino, tx);
                small.files.insert(s.ino, rx);
                small.order.push_back((s.ino, s.size as usize));
                small.bytes += s.size as usize;
            }
            while small.bytes > HELD
                && let Some((i, n)) = small.order.pop_front()
            {
                small.files.remove(&i);
                small.bytes -= n;
            }
        }
        tokio::spawn(async move {
            let get = async |(names, to): (Vec<Name>, HashMap<u64, watch::Sender<_>>)| {
                // Whoever waits for one that doesn't come asks for it alone, as `to` is gone then.
                let r = self.send(&self.request(Ask::Small { path: path.clone(), names }), Class::Data).await;
                let Ok(Response::Files(z)) = r else { return };
                let all: Option<Vec<Whole>> = unsqueeze(true, z, 64 << 20).ok().and_then(|b| postcard::from_bytes(&b).ok());
                for w in all.into_iter().flatten() {
                    if let Some(t) = to.get(&w.stat.ino) {
                        t.send_replace(Some(Arc::new((w.stat, w.data))));
                    }
                }
            };
            stream::iter(parts).map(get).buffer_unordered(4).for_each(async |_| {}).await;
            // What didn't come may be asked for again.
            self.small.lock().unwrap().files.retain(|_, c| c.has_changed().is_ok() || c.borrow().is_some());
        });
    }

    /// Opens files on the server that are only open here, because it can't find them by this name any more.
    async fn weigh(&self, dir: u64, name: &[u8]) {
        let open = {
            let t = self.tree.lock().unwrap();
            t.names.get(&(dir, name.to_vec())).and_then(|i| t.nodes.get(i)).map(|n| n.open.clone()).unwrap_or_default()
        };
        for f in open {
            if self.light.lock().unwrap().contains_key(&f) {
                let _ = self.ask_file(f, Ask::Stat(Place::Open(f))).await;
            }
        }
    }

    // ---- Writes -------------------------------------------------------------------------------------------------------

    async fn flush(&self, ino: u64, p: &mut Pending) {
        if p.parts.is_empty() {
            return;
        }
        p.bytes = 0;
        self.touched(ino);
        let what = Ask::Write { file: p.file, parts: std::mem::take(&mut p.parts) };
        match self.ask_file(p.file, what).await {
            Ok(Response::Wrote { before, after }) => {
                if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
                    // If nobody else wrote in between, the kernel has all of it.
                    n.known = n.known.filter(|k| *k == version(&before)).map(|_| version(&after));
                }
                self.touched(ino);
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
        self.touched(ino);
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

    /// If there is nothing with this name, it only says for how long to believe that.
    async fn lookup(self: &Arc<Self>, dir: INodeNo, name: &OsStr) -> Res<(Option<FileAttr>, Duration)> {
        let (path, old) = {
            let t = self.tree.lock().unwrap();
            (t.child(dir.0, name)?, t.names.get(&(dir.0, name.as_bytes().to_vec())).copied())
        };
        if let Some(i) = old {
            self.drain(i).await;
        }
        let some = |t: Told| (Some(t.0), t.1);
        if let Some(l) = self.folder(dir.0).await {
            match l.get(name.as_bytes()) {
                // Another name of it may have changed it.
                Some(s) if s.links > 1 && kind(s.mode) != FileType::Directory => {}
                Some(s) => return Ok(some(self.enter(dir.0, name, s).await)),
                None => {
                    self.tree.lock().unwrap().detach(dir.0, name.as_bytes());
                    return Ok((None, if self.tree.lock().unwrap().said(dir.0).is_some() { HOLD } else { TTL }));
                }
            }
        }
        match self.stat(Ask::Stat(Place::Path(path))).await {
            Ok(s) => Ok(some(self.enter(dir.0, name, &s).await)),
            Err(Errno::ENOENT) => {
                self.tree.lock().unwrap().detach(dir.0, name.as_bytes());
                Ok((None, TTL))
            }
            Err(e) => Err(e),
        }
    }

    /// Something that was just made.
    async fn made(self: &Arc<Self>, dir: INodeNo, name: &OsStr, what: Ask) -> Res<Told> {
        self.dirty(dir.0);
        let s = self.stat(what).await;
        self.dirty(dir.0);
        let s = s?;
        Ok(self.enter(dir.0, name, &s).await)
    }

    async fn getattr(self: &Arc<Self>, ino: u64) -> Res<Told> {
        self.drain(ino).await;
        let (open, there) = {
            let t = self.tree.lock().unwrap();
            let n = t.nodes.get(&ino).ok_or(Errno::ESTALE)?;
            let light = self.light.lock().unwrap();
            (n.open.iter().rev().find(|f| !light.contains_key(f)).copied(), n.there)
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
        Ok((self.attr(ino, &s), self.ttl(ino, &s)))
    }

    async fn setattr(self: &Arc<Self>, ino: u64, c: SetAttr, file: Option<u64>) -> Res<Told> {
        // Files belong to the login, and nobody else can be told apart here.
        if c.uid.is_some_and(|u| u != self.here.0) || c.gid.is_some_and(|g| g != self.here.1) {
            return Err(Errno::EPERM);
        }
        self.drain(ino).await;
        if c.size.is_none() && c.mode.is_none() && c.atime.is_none() && c.mtime.is_none() {
            return self.getattr(ino).await;
        }
        self.touched(ino);
        let (size, mode, atime, mtime) = (c.size, c.mode.map(|m| m.bits() as u32), c.atime.map(moment), c.mtime.map(moment));
        let open = file.or_else(|| self.tree.lock().unwrap().nodes.get(&ino).filter(|n| n.gone).and_then(|n| n.open.last().copied()));
        let s = match open {
            Some(f) => match self.ask_file(f, Ask::Set { place: Place::Open(f), size, mode, atime, mtime }).await? {
                Response::Stat(s) => s,
                _ => return Err(Errno::EIO),
            },
            None => self.stat(Ask::Set { place: Place::Path(self.path(ino)?), size, mode, atime, mtime }).await?,
        };
        self.touched(ino);
        if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
            if n.known != Some(version(&s)) {
                // Someone else may have written as well, and there is no telling.
                n.known = None;
            }
        }
        Ok((self.attr(ino, &s), TTL))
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
        let (path, there, said) = {
            let t = self.tree.lock().unwrap();
            (t.path(ino)?, t.nodes.get(&ino).ok_or(Errno::ESTALE)?.there, t.said(ino))
        };
        let file = self.next.fetch_add(1, Ordering::Relaxed);
        let reads = flags & OFlags::ACCMODE == OFlags::RDONLY && !flags.contains(OFlags::TRUNC);
        if let Some(s) = said.filter(|s| reads && self.packs && kind(s.mode) == FileType::RegularFile) {
            let (light, keep) = if s.size < LARGE { (self.small(ino, &s).await, None) } else { (None, self.keep(&path.0, &s)) };
            let keep = keep.filter(|k| k.copy.gap(0, BLOCK).is_none());
            if light.is_some() || keep.is_some() {
                // What the kernel has was compared with the same answer of the server already.
                let right = self.tree.lock().unwrap().nodes.get(&ino).is_some_and(|n| n.known == Some(version(&s)));
                self.light.lock().unwrap().insert(file, light);
                if let Some(k) = keep {
                    self.kept.lock().unwrap().insert(file, k);
                }
                self.opened(ino, file, flags);
                return Ok((file, right));
            }
        }
        let name = path.clone();
        let mut all = None;
        let s = if reads && self.packs {
            // Most files are small enough to come along.
            match self.ask(Ask::Begin { file, path, most: LARGE as u32 }).await? {
                Response::Packed { stat, zstd, data } => {
                    let data = unsqueeze(zstd, data, LARGE as usize).map_err(|_| Errno::EIO)?;
                    figures::fetched(data.len());
                    all = (stat.size > 0 && data.len() as u64 == stat.size).then(|| Arc::new((stat, data)));
                    stat
                }
                _ => return Err(Errno::EIO),
            }
        } else {
            self.stat(Ask::Open { file, path, flags: flags.bits(), mode: 0 }).await?
        };
        if s.ino != there {
            let _ = self.ask(Ask::Close { file }).await;
            return Err(Errno::ESTALE);
        }
        let changed = self.tree.lock().unwrap().seen(ino, &s);
        self.opened(ino, file, flags);
        if let Some(a) = all {
            self.whole.lock().unwrap().insert(file, a);
        } else if reads && let Some(k) = self.keep(&name.0, &s) {
            self.kept.lock().unwrap().insert(file, k.clone());
            tokio::spawn(self.clone().fill(file, k));
        }
        Ok((file, !changed && !flags.contains(OFlags::TRUNC)))
    }

    /// Where this file is on the drive, if it may be.
    fn keep(&self, path: &[u8], s: &Stat) -> Option<Arc<Kept>> {
        let (cache, server) = self.drive.as_ref().filter(|_| game(path, s))?;
        let id = Hash::of(&postcard::to_stdvec(&("home", server, s.ino, s.size, s.mtime, s.ctime)).expect("always encodes"));
        match cache.copy(id, s.size) {
            Ok(copy) => Some(Arc::new(Kept { copy, then: *s, checked: Mutex::new(Some(Instant::now())) })),
            Err(e) => {
                tracing::warn!("cache: {e:#}");
                None
            }
        }
    }

    async fn create(self: &Arc<Self>, dir: INodeNo, name: &OsStr, mode: u32, flags: OFlags) -> Res<(Told, u64)> {
        let path = self.child(dir, name)?;
        let file = self.next.fetch_add(1, Ordering::Relaxed);
        let a = self.made(dir, name, Ask::Open { file, path, flags: (flags | OFlags::CREATE).bits(), mode }).await?;
        self.opened(a.0.ino.0, file, flags);
        Ok((a, file))
    }

    async fn release(&self, file: u64) {
        let Some(ino) = self.files.lock().unwrap().get(&file).map(|f| f.ino) else { return };
        self.drain(ino).await;
        // First here, so that nobody asks for it any more.
        self.files.lock().unwrap().remove(&file);
        self.kept.lock().unwrap().remove(&file);
        self.whole.lock().unwrap().remove(&file);
        let light = self.light.lock().unwrap().remove(&file).is_some();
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
        if !light {
            let _ = self.send(&self.request(Ask::Close { file }), Class::Blocking).await;
        }
    }

    // ---- Reads --------------------------------------------------------------------------------------------------------

    async fn read(self: &Arc<Self>, ino: u64, file: u64, at: u64, len: u32) -> Res<Vec<u8>> {
        self.drain(ino).await;
        let known = self.tree.lock().unwrap().nodes.get(&ino).and_then(|n| n.known);
        let part = |a: &(Stat, Vec<u8>)| {
            let end = (at + len as u64).min(a.1.len() as u64) as usize;
            (known == Some(version(&a.0))).then(|| a.1.get(at as usize..end).unwrap_or_default().to_vec())
        };
        {
            let mut whole = self.whole.lock().unwrap();
            if let Some(b) = whole.get(&file).and_then(|a| part(a)) {
                // From now on the kernel has it.
                if b.len() < len as usize || at + len as u64 >= whole[&file].0.size {
                    whole.remove(&file);
                }
                return Ok(b);
            }
        }
        if let Some(b) = self.light.lock().unwrap().get(&file).and_then(|a| part(a.as_ref()?)) {
            figures::here(b.len());
            return Ok(b);
        }
        let kept = self.kept.lock().unwrap().get(&file).cloned();
        if let Some(k) = kept
            && self.current(ino, file, &k).await?
        {
            return self.read_kept(file, k, at, len).await;
        }
        Ok(self.fetch(file, at, len).await?.1)
    }

    /// Says also what the file was after it was read, if the server tells.
    async fn get(&self, file: u64, at: u64, len: u32, class: Class) -> Res<(Option<Stat>, Vec<u8>)> {
        if !self.packs {
            return match self.ask_as(file, Ask::Read { file, at, len }, class).await? {
                Response::Blob(b) => Ok((None, b)),
                _ => Err(Errno::EIO),
            };
        }
        match self.ask_as(file, Ask::Fetch { file, at, len }, class).await? {
            Response::Packed { stat, zstd, data } => unsqueeze(zstd, data, len as usize).map(|d| (Some(stat), d)).map_err(|_| Errno::EIO),
            _ => Err(Errno::EIO),
        }
    }

    async fn fetch(&self, file: u64, at: u64, len: u32) -> Res<(Option<Stat>, Vec<u8>)> {
        self.waiting.fetch_add(1, Ordering::Relaxed);
        let r = self.get(file, at, len, Class::Blocking).await;
        self.waiting.fetch_sub(1, Ordering::Relaxed);
        if let Ok((_, b)) = &r {
            figures::fetched(b.len());
        }
        r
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
        let Some((cache, _)) = &self.drive else { return };
        let (mut from, mut flying) = (0, FuturesUnordered::new());
        loop {
            // What the app waits for goes first anyway, but the network has a queue of its own.
            let most = if self.waiting.load(Ordering::Relaxed) > 0 { FLIGHTS.1 } else { FLIGHTS.0 };
            if flying.len() < most
                && open()
                && let Some((at, len)) = k.copy.gap(from, FILL)
            {
                from = at + len;
                let (me, k) = (&self, &k);
                flying.push(async move {
                    let (stat, data) = me.get(file, at, len as u32, Class::Background).await.ok()?;
                    (data.len() as u64 == len && me.still(file, k, stat).await.ok()?).then_some(())?;
                    let (cache, k) = (cache.clone(), k.clone());
                    tokio::task::spawn_blocking(move || cache.keep(&k.copy, at, &data)).await.ok().filter(|ok| *ok)
                });
                continue;
            }
            match flying.next().await {
                Some(Some(_)) => {}
                // That was the last one, or something is wrong.
                _ => return,
            }
        }
    }

    /// Whether the file is still the one that was copied. Asks as often as the kernel does for its own copy.
    async fn current(&self, ino: u64, file: u64, k: &Kept) -> Res<bool> {
        let Some(checked) = *k.checked.lock().unwrap() else { return Ok(false) };
        let known = self.tree.lock().unwrap().nodes.get(&ino).and_then(|n| n.known);
        if checked.elapsed() < if self.packs { HOLD } else { TTL } && known == Some(version(&k.then)) {
            return Ok(true);
        }
        self.check(file, k).await
    }

    async fn check(&self, file: u64, k: &Kept) -> Res<bool> {
        let Response::Stat(s) = self.ask_file(file, Ask::Stat(Place::Open(file))).await? else { return Err(Errno::EIO) };
        self.still(file, k, Some(s)).await
    }

    /// The same, if the server has said already what the file is now.
    async fn still(&self, file: u64, k: &Kept, now: Option<Stat>) -> Res<bool> {
        let Some(s) = now else { return Box::pin(self.check(file, k)).await };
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
        let (now, data) = self.fetch(file, first, whole as u32).await?;
        let part = data.get((at - first) as usize..data.len().min((end - first) as usize)).unwrap_or_default().to_vec();
        if data.len() as u64 == whole {
            let s = self.clone();
            // The app doesn't wait for this.
            tokio::spawn(async move {
                // If it is the same after reading, it was the same while reading.
                if let (Ok(true), Some((cache, _))) = (s.still(file, &k, now).await, s.drive.clone()) {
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
        self.touched(ino);
        self.ask_file(file, Ask::Reserve { file, flags, at, len }).await?;
        self.touched(ino);
        // Its size and times may be others now, and there is no telling who did that.
        if let Some(n) = self.tree.lock().unwrap().nodes.get_mut(&ino) {
            n.known = None;
        }
        Ok(())
    }

    async fn list(&self, ino: u64) -> Res<Vec<(Name, Stat)>> {
        // Or the sizes in the list would be too small.
        self.drain_all().await;
        let changes = {
            let game = self.packs && self.tree.lock().unwrap().nodes.get(&ino).is_some_and(|n| n.game);
            game.then(|| self.folders.lock().unwrap().entry(ino).or_default().changes)
        };
        let Response::List(l) = self.ask(Ask::List(self.path(ino)?)).await? else { return Err(Errno::EIO) };
        if let Some(c) = changes {
            self.learn(ino, c, &l);
        }
        Ok(l)
    }
}

/// What the kernel is told of a file, and for how long it may believe that.
type Told = (FileAttr, Duration);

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
        let _ = c.set_max_readahead(AHEAD);
        let _ = c.set_max_background(64);
        for f in [InitFlags::FUSE_PARALLEL_DIROPS, InitFlags::FUSE_ATOMIC_O_TRUNC, InitFlags::FUSE_DO_READDIRPLUS] {
            let _ = c.add_capabilities(f);
        }
        Ok(())
    }

    fn lookup(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_os_string();
        go!(self, reply, |s| s.lookup(parent, &name).await, |a| match a {
            (a, ttl) => reply.entry(&ttl, &a.unwrap_or_else(nothing), Generation(0)),
        });
    }

    fn forget(&self, _: &Request_, ino: INodeNo, times: u64) {
        self.0.tree.lock().unwrap().forget(ino.0, times);
    }

    fn getattr(&self, _: &Request_, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        go!(self, reply, |s| s.getattr(ino.0).await, |(a, ttl)| reply.attr(&ttl, &a));
    }

    fn setattr(&self, _: &Request_, ino: INodeNo, c: SetAttr, file: Option<FileHandle>, _: bool, reply: ReplyAttr) {
        go!(self, reply, |s| s.setattr(ino.0, c, file.map(|f| f.0)).await, |(a, ttl)| reply.attr(&ttl, &a));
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
        go!(self, reply, |s| s.made(parent, &name, Ask::MakeNode { path: s.child(parent, &name)?, mode }).await, |(a, ttl)| reply.entry(&ttl, &a, Generation(0)));
    }

    fn mkdir(&self, _: &Request_, parent: INodeNo, name: &OsStr, mode: Mode, umask: Mode, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let (name, mode) = (name.to_os_string(), masked(mode, umask));
        go!(self, reply, |s| s.made(parent, &name, Ask::MakeDir { path: s.child(parent, &name)?, mode }).await, |(a, ttl)| reply.entry(&ttl, &a, Generation(0)));
    }

    fn symlink(&self, _: &Request_, parent: INodeNo, name: &OsStr, to: &Path, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let (name, to) = (name.to_os_string(), Name(to.as_os_str().as_bytes().into()));
        go!(self, reply, |s| s.made(parent, &name, Ask::MakeLink { path: s.child(parent, &name)?, to }).await, |(a, ttl)| reply.entry(&ttl, &a, Generation(0)));
    }

    fn link(&self, _: &Request_, ino: INodeNo, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let name = name.to_os_string();
        go!(
            self,
            reply,
            |s| {
                s.drain(ino.0).await;
                let ask = Ask::HardLink { from: s.path(ino.0)?, to: s.child(parent, &name)? };
                let made = s.made(parent, &name, ask).await?;
                // It has one name more, and what the kernel knows may have been meant to last.
                s.touched(ino.0);
                s.refresh(vec![ino.0]).await;
                Ok(made)
            },
            |(a, ttl)| reply.entry(&ttl, &a, Generation(0))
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
                s.weigh(newparent.0, newname.as_bytes()).await;
                let done = s.ask(Ask::Rename { from: s.child(parent, &name)?, to: s.child(newparent, &newname)?, flags: flags.bits() }).await;
                s.dirty(parent.0);
                s.dirty(newparent.0);
                done?;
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
        go!(self, reply, |s| s.create(parent, &name, mode, flags(f)).await, |((a, ttl), file)| reply.created(&ttl, &a, Generation(0), FileHandle(file), FopenFlags::empty()));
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
                    None => {
                        let l = Arc::new(s.list(ino.0).await?);
                        s.dirs.lock().unwrap().insert(dir.0, l.clone());
                        l
                    }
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
                        full = reply.add(i as u64 + 3, OsStr::from_bytes(&name.0), &if t.said(n).is_some() && s.packs { HOLD } else { TTL }, &s.attr(n, st), Generation(0));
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
                s.weigh(parent.0, name.as_bytes()).await;
                let done = s.ask(Ask::Remove { path: s.child(parent, &name)?, dir }).await;
                s.dirty(parent.0);
                done?;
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

/// The kernel stops at 128 KB for file systems like this one, unless root says otherwise. Over a network that is most of the
/// time spent waiting.
fn read_ahead(at: &Path) {
    let mounts = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
    let here = at.as_os_str().to_string_lossy().replace(' ', "\\040");
    let Some(dev) = mounts.lines().rev().map(|l| l.split(' ').collect::<Vec<_>>()).find(|f| f.get(4) == Some(&here.as_str())).and_then(|f| f.get(2).map(|d| d.to_string())) else { return };
    if let Err(e) = std::fs::write(format!("/sys/class/bdi/{dev}/read_ahead_kb"), (AHEAD >> 10).to_string()) {
        tracing::debug!("the kernel reads ahead less: {e}");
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
    pub fn mount(link: Link, run: RunId, login: &Login, at: &Path, here: (u32, u32), drive: Option<Drive>, reserves: bool, packs: bool, rt: Handle) -> Result<Self> {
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
            packs,
            folders: Mutex::default(),
            small: Mutex::default(),
            light: Mutex::default(),
            whole: Mutex::default(),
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
        let at = at.to_path_buf();
        std::thread::spawn(move || read_ahead(&at));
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
