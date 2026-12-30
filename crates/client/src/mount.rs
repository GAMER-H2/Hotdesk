//! Shows a manifest as a read-only folder. Names and sizes are all there from the start, and contents come when they
//! are read.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use fuser::*;
use hotdesk_store::{Entry, Kind, Manifest, Piece};
use lift::{Hash, Moment};
use tokio::runtime::Handle;

use crate::cache::{Blob, Cache};

/// Nothing here ever changes.
const TTL: Duration = Duration::from_secs(86400);

/// The files of the server, by their place in its list plus two. The root is not in the list.
pub struct Tree {
    list: Arc<Manifest>,
    /// The folder that each is in, and for folders, what is in them, sorted by name.
    parents: Vec<u32>,
    children: HashMap<u32, Vec<u32>>,
}

const ROOT: u32 = 1;

fn name(e: &Entry) -> &str {
    e.path.rsplit_once('/').map_or(&e.path, |p| p.1)
}

impl Tree {
    pub fn new(list: Arc<Manifest>) -> Self {
        let mut t = Self { parents: Vec::with_capacity(list.entries.len()), children: HashMap::from([(ROOT, vec![])]), list: list.clone() };
        // The list goes down into each folder before it goes on, so these are the ones above the current place.
        let mut above: Vec<(&str, u32)> = vec![("", ROOT)];
        for (i, e) in list.entries.iter().enumerate() {
            let dir = e.path.rsplit_once('/').map_or("", |p| p.0);
            while above.last().is_some_and(|a| a.0 != dir) {
                above.pop();
            }
            let (parent, me) = (above.last().map_or(ROOT, |a| a.1), i as u32 + 2);
            t.parents.push(parent);
            t.children.entry(parent).or_default().push(me);
            if let Kind::Dir { .. } = e.kind {
                above.push((&e.path, me));
                t.children.insert(me, vec![]);
            }
        }
        t
    }

    fn entry(&self, ino: u32) -> Option<&Entry> {
        self.list.entries.get(ino.checked_sub(2)? as usize)
    }

    fn pieces(&self, ino: INodeNo) -> Option<&[Piece]> {
        if let Kind::File { pieces, .. } = &self.entry(ino.0 as u32)?.kind { Some(pieces) } else { None }
    }

    fn child(&self, dir: u64, n: &str) -> Option<u32> {
        let all = self.children.get(&(dir as u32))?;
        let i = all.binary_search_by(|c| self.entry(*c).map_or("", name).cmp(n)).ok()?;
        Some(all[i])
    }

    fn attr(&self, ino: u32) -> Option<FileAttr> {
        let (kind, perm, size, time) = match self.entry(ino) {
            None if ino == ROOT => (FileType::Directory, 0o755, 0, Moment::default()),
            None => return None,
            Some(e) => {
                let (kind, perm, size) = match &e.kind {
                    Kind::Dir { mode } => (FileType::Directory, *mode, 0),
                    Kind::File { mode, size, .. } => (FileType::RegularFile, *mode, *size),
                    Kind::Link { to } => (FileType::Symlink, 0o777, to.len() as u64),
                };
                (kind, perm, size, e.time)
            }
        };
        let time = SystemTime::UNIX_EPOCH + Duration::new(time.0.max(0) as u64, time.1);
        Some(FileAttr {
            ino: INodeNo(ino as u64),
            size,
            blocks: size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind,
            // Everyone may read programs, and nobody may write them.
            perm: (perm as u16 | 0o444 | if perm & 0o100 != 0 { 0o111 } else { 0 }) & 0o555,
            nlink: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
            blksize: 4096,
            flags: 0,
        })
    }
}

/// The chunks that a run has read, in the order it needed them.
#[derive(Default)]
pub struct Trace(Mutex<(HashSet<Hash>, Vec<Hash>)>);

/// More than any app needs to start.
const TRACE: usize = 40_000;

impl Trace {
    fn add(&self, pieces: &[Piece]) {
        let mut s = self.0.lock().unwrap();
        for p in pieces {
            if s.1.len() < TRACE && s.0.insert(p.hash) {
                s.1.push(p.hash);
            }
        }
    }

    pub fn read(&self) -> Vec<Hash> {
        self.0.lock().unwrap().1.clone()
    }
}

/// Everyone who wants to know what is read. Runs that go on at the same time can't be told apart, but then the next
/// start only gets a little more than it needs.
#[derive(Default)]
struct Traces(Mutex<Vec<Weak<Trace>>>);

impl Traces {
    fn add(&self, pieces: &[Piece]) {
        let mut all = self.0.lock().unwrap();
        all.retain(|t| t.upgrade().is_some_and(|t| {
            t.add(pieces);
            true
        }));
    }
}

struct Open {
    ino: u64,
    blob: Arc<Blob>,
    direct: bool,
}

/// How an inode is open right now. The kernel doesn't mix the two ways.
#[derive(Default)]
struct Ways {
    through: usize,
    direct: usize,
    backing: Option<Arc<BackingId>>,
}

struct Fs {
    tree: Arc<Tree>,
    cache: Arc<Cache>,
    rt: Handle,
    open: Mutex<HashMap<u64, Open>>,
    ways: Mutex<HashMap<u64, Ways>>,
    next: AtomicU64,
    /// Whether the kernel may read complete files by itself.
    direct: AtomicBool,
    traces: Arc<Traces>,
}

impl Filesystem for Fs {
    fn init(&mut self, _: &Request, c: &mut KernelConfig) -> std::io::Result<()> {
        let _ = c.set_max_readahead(1 << 20);
        let _ = c.set_max_background(64);
        let _ = c.add_capabilities(InitFlags::FUSE_PARALLEL_DIROPS);
        let _ = c.add_capabilities(InitFlags::FUSE_CACHE_SYMLINKS);
        let ok = c.add_capabilities(InitFlags::FUSE_PASSTHROUGH).is_ok() && c.set_max_stack_depth(1).is_ok();
        self.direct.store(ok, Ordering::Relaxed);
        Ok(())
    }

    fn lookup(&self, _: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        match name.to_str().and_then(|n| self.tree.child(parent.0, n)).and_then(|i| self.tree.attr(i)) {
            Some(a) => reply.entry(&TTL, &a, Generation(0)),
            // Programs look for the same missing files again and again.
            None => reply.entry(&TTL, &FileAttr { ino: INodeNo(0), ..self.tree.attr(ROOT).expect("always there") }, Generation(0)),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.tree.attr(ino.0 as u32) {
            Some(a) => reply.attr(&TTL, &a),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.tree.entry(ino.0 as u32).map(|n| &n.kind) {
            Some(Kind::Link { to }) => reply.data(to.as_bytes()),
            _ => reply.error(Errno::EINVAL),
        }
    }

    fn opendir(&self, _: &Request, _: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn readdir(&self, _: &Request, ino: INodeNo, _: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let me = ino.0 as u32;
        let Some(all) = self.tree.children.get(&me) else { return reply.error(Errno::ENOTDIR) };
        let up = self.tree.parents.get((me as usize).wrapping_sub(2)).copied().unwrap_or(ROOT);
        let dots = [(".", me), ("..", up)].into_iter();
        let all = dots.chain(all.iter().map(|c| (self.tree.entry(*c).map_or("", name), *c)));
        for (i, (name, ino)) in all.enumerate().skip(offset as usize) {
            let kind = match self.tree.entry(ino).map(|e| &e.kind) {
                None | Some(Kind::Dir { .. }) => FileType::Directory,
                Some(Kind::File { .. }) => FileType::RegularFile,
                Some(Kind::Link { .. }) => FileType::Symlink,
            };
            if reply.add(INodeNo(ino as u64), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let Some(pieces) = self.tree.pieces(ino) else { return reply.error(Errno::EISDIR) };
        if flags.acc_mode() != OpenAccMode::O_RDONLY {
            return reply.error(Errno::EROFS);
        }
        let blob = match self.cache.blob(pieces) {
            Ok(b) => b,
            Err(e) => {
                tracing::warn!("opening a file: {e:#}");
                return reply.error(Errno::EIO);
            }
        };
        let fh = self.next.fetch_add(1, Ordering::Relaxed);
        let mut ways = self.ways.lock().unwrap();
        let w = ways.entry(ino.0).or_default();
        if w.through == 0 && w.backing.is_none() && blob.complete() && self.direct.load(Ordering::Relaxed)
            && let Some(f) = blob.file()
        {
            match reply.open_backing(f) {
                Ok(b) => w.backing = Some(Arc::new(b)),
                Err(e) => {
                    tracing::info!("files are read through this program: {e}");
                    self.direct.store(false, Ordering::Relaxed);
                }
            }
        }
        let backing = w.backing.clone();
        *(if backing.is_some() { &mut w.direct } else { &mut w.through }) += 1;
        self.open.lock().unwrap().insert(fh, Open { ino: ino.0, blob, direct: backing.is_some() });
        match backing {
            Some(b) => {
                // These reads won't be seen, so all of the file counts.
                self.traces.add(pieces);
                reply.opened_passthrough(FileHandle(fh), FopenFlags::empty(), &b);
            }
            None => reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
        }
    }

    fn read(&self, _: &Request, ino: INodeNo, fh: FileHandle, offset: u64, size: u32, _: OpenFlags, _: Option<LockOwner>, reply: ReplyData) {
        let Some(blob) = self.open.lock().unwrap().get(&fh.0).map(|o| o.blob.clone()) else { return reply.error(Errno::EBADF) };
        let span = blob.span(offset, size as usize);
        if let Some(pieces) = self.tree.pieces(ino) {
            self.traces.add(&pieces[span.clone()]);
        }
        let answer = |r: std::io::Result<Vec<u8>>, reply: ReplyData| match r {
            Ok(b) => reply.data(&b),
            Err(e) => {
                tracing::warn!("reading a cached file: {e}");
                reply.error(Errno::EIO);
            }
        };
        if blob.complete() {
            return answer(blob.read(offset, size as usize), reply);
        }
        let cache = self.cache.clone();
        self.rt.spawn(async move { answer(cache.read(&blob, offset, size as usize).await.map_err(std::io::Error::other), reply) });
    }

    fn release(&self, _: &Request, _: INodeNo, fh: FileHandle, _: OpenFlags, _: Option<LockOwner>, _: bool, reply: ReplyEmpty) {
        // On a line of its own, so its lock is free again: `open` takes these two the other way round.
        let o = self.open.lock().unwrap().remove(&fh.0);
        if let Some(o) = o {
            let mut ways = self.ways.lock().unwrap();
            if let Some(w) = ways.get_mut(&o.ino) {
                *(if o.direct { &mut w.direct } else { &mut w.through }) -= 1;
                if w.direct + w.through == 0 {
                    ways.remove(&o.ino);
                }
            }
        }
        reply.ok();
    }

    fn statfs(&self, _: &Request, _: INodeNo, reply: ReplyStatfs) {
        reply.statfs(1 << 20, 0, 0, self.tree.list.entries.len() as u64, 0, 4096, 255, 4096);
    }
}

pub struct Mount {
    pub list: Arc<Manifest>,
    traces: Arc<Traces>,
    _session: BackgroundSession,
}

impl Mount {
    /// From now on, for as long as someone has it.
    pub fn trace(&self) -> Arc<Trace> {
        let t = Arc::new(Trace::default());
        self.traces.0.lock().unwrap().push(Arc::downgrade(&t));
        t
    }
}

/// Unmounts when it is dropped.
pub fn mount(list: Arc<Manifest>, at: &Path, cache: Arc<Cache>, rt: Handle) -> Result<Mount> {
    let traces = Arc::new(Traces::default());
    let fs = Fs { tree: Arc::new(Tree::new(list.clone())), cache, rt, open: Mutex::default(), ways: Mutex::default(), next: 1.into(), direct: false.into(), traces: traces.clone() };
    let mut c = Config::default();
    c.mount_options = vec![MountOption::RO, MountOption::NoSuid, MountOption::NoDev, MountOption::FSName("hotdesk".into()), MountOption::DefaultPermissions];
    // The apps run as another user than this program, if it runs as root.
    c.acl = if rustix::process::getuid().is_root() { SessionACL::All } else { SessionACL::Owner };
    c.n_threads = Some(4);
    c.clone_fd = true;
    std::fs::create_dir_all(at)?;
    let session = spawn_mount(fs, at, &c).with_context(|| format!("mounting {}", at.display()))?;
    Ok(Mount { list, traces, _session: session })
}

/// Clears what a crash may have left in a folder. A dead mount may still seem to work, so only the kernel's list counts.
pub fn unmount_all(below: &Path) {
    let all = std::fs::read_to_string("/proc/self/mounts").unwrap_or_default();
    // The last one first, as it may be on top of another.
    for m in all.lines().rev().filter_map(|l| l.split(' ').nth(1)) {
        let at = m.replace("\\040", " ");
        if Path::new(&at).starts_with(below) {
            let _ = std::process::Command::new("fusermount3").arg("-uz").arg(&at).status();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tree_from_a_list() {
        let dir = |p: &str| Entry { path: p.into(), time: Moment(7, 0), kind: Kind::Dir { mode: 0o755 } };
        let t = Tree::new(Arc::new(Manifest { entries: vec![dir("a"), dir("a/b"), dir("a/b/x"), dir("a/c"), dir("a-b"), dir("b")] }));
        let find = |p: &str| p.split('/').try_fold(ROOT, |at, n| t.child(at as u64, n));
        for p in ["a", "a/b", "a/b/x", "a/c", "a-b", "b"] {
            assert_eq!(t.entry(find(p).unwrap()).unwrap().path, p);
        }
        assert!(find("a/x").is_none() && find("c").is_none());
        assert_eq!(t.parents[find("a/c").unwrap() as usize - 2], find("a").unwrap());
        assert_eq!(t.attr(find("b").unwrap()).unwrap().mtime, SystemTime::UNIX_EPOCH + Duration::from_secs(7));
    }
}
