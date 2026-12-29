//! Shows a manifest as a read-only folder. Names and sizes are all there from the start, and contents come when they
//! are read.

use std::{
    collections::HashMap,
    ffi::OsStr,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use fuser::*;
use hotdesk_store::{Kind, Manifest, Piece};
use lift::Hash;
use tokio::runtime::Handle;

use crate::cache::{Blob, Cache};

/// Nothing here ever changes.
const TTL: Duration = Duration::from_secs(86400);

struct Node {
    parent: u64,
    kind: Kind,
    /// Names and numbers, in the order of the manifest.
    children: Vec<(String, u64)>,
}

/// The files of a release, or of its runtime.
pub struct Tree {
    nodes: Vec<Node>,
    names: HashMap<(u64, String), u64>,
}

impl Tree {
    pub fn new(m: &Manifest) -> Self {
        let root = Node { parent: 1, kind: Kind::Dir { mode: 0o755 }, children: vec![] };
        let mut t = Self { nodes: vec![root], names: HashMap::new() };
        let mut dirs = HashMap::from([("", 1)]);
        for e in &m.entries {
            let (dir, name) = e.path.rsplit_once('/').unwrap_or(("", &e.path));
            let (parent, ino) = (dirs[dir], t.nodes.len() as u64 + 1);
            t.nodes.push(Node { parent, kind: e.kind.clone(), children: vec![] });
            t.nodes[parent as usize - 1].children.push((name.into(), ino));
            t.names.insert((parent, name.into()), ino);
            if let Kind::Dir { .. } = e.kind {
                dirs.insert(&e.path, ino);
            }
        }
        t
    }

    fn node(&self, ino: INodeNo) -> Option<&Node> {
        self.nodes.get(ino.0.checked_sub(1)? as usize)
    }

    fn attr(&self, ino: u64) -> FileAttr {
        let n = &self.nodes[ino as usize - 1];
        let (kind, perm, size) = match &n.kind {
            Kind::Dir { mode } => (FileType::Directory, *mode, 0),
            Kind::File { mode, size, .. } => (FileType::RegularFile, *mode, *size),
            Kind::Link { to } => (FileType::Symlink, 0o777, to.len() as u64),
        };
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        FileAttr {
            ino: INodeNo(ino),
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
        }
    }
}

/// The order in which a launch first touched its chunks.
#[derive(Default)]
pub struct Trace {
    pub on: AtomicBool,
    seen: Mutex<(std::collections::HashSet<Hash>, Vec<Hash>)>,
}

impl Trace {
    fn add(&self, pieces: &[Piece]) {
        if self.on.load(Ordering::Relaxed) {
            let mut s = self.seen.lock().unwrap();
            for p in pieces {
                if s.0.insert(p.hash) {
                    s.1.push(p.hash);
                }
            }
        }
    }

    pub fn start(&self) {
        *self.seen.lock().unwrap() = Default::default();
        self.on.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) -> Vec<Hash> {
        self.on.store(false, Ordering::Relaxed);
        std::mem::take(&mut *self.seen.lock().unwrap()).1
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
    trace: Arc<Trace>,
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
        let ino = name.to_str().and_then(|n| self.tree.names.get(&(parent.0, n.into())));
        match ino {
            Some(i) => reply.entry(&TTL, &self.tree.attr(*i), Generation(0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn getattr(&self, _: &Request, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        match self.tree.node(ino) {
            Some(_) => reply.attr(&TTL, &self.tree.attr(ino.0)),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readlink(&self, _: &Request, ino: INodeNo, reply: ReplyData) {
        match self.tree.node(ino).map(|n| &n.kind) {
            Some(Kind::Link { to }) => reply.data(to.as_bytes()),
            _ => reply.error(Errno::EINVAL),
        }
    }

    fn opendir(&self, _: &Request, _: INodeNo, _: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::FOPEN_CACHE_DIR | FopenFlags::FOPEN_KEEP_CACHE);
    }

    fn readdir(&self, _: &Request, ino: INodeNo, _: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        let Some(n) = self.tree.node(ino) else { return reply.error(Errno::ENOENT) };
        let dots = [(".", ino.0), ("..", n.parent)].into_iter();
        let all = dots.chain(n.children.iter().map(|c| (c.0.as_str(), c.1)));
        for (i, (name, ino)) in all.enumerate().skip(offset as usize) {
            let kind = match self.tree.nodes[ino as usize - 1].kind {
                Kind::Dir { .. } => FileType::Directory,
                Kind::File { .. } => FileType::RegularFile,
                Kind::Link { .. } => FileType::Symlink,
            };
            if reply.add(INodeNo(ino), i as u64 + 1, kind, name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _: &Request, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let Some(Kind::File { pieces, .. }) = self.tree.node(ino).map(|n| &n.kind) else { return reply.error(Errno::EISDIR) };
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
                self.trace.add(pieces);
                reply.opened_passthrough(FileHandle(fh), FopenFlags::empty(), &b);
            }
            None => reply.opened(FileHandle(fh), FopenFlags::FOPEN_KEEP_CACHE),
        }
    }

    fn read(&self, _: &Request, ino: INodeNo, fh: FileHandle, offset: u64, size: u32, _: OpenFlags, _: Option<LockOwner>, reply: ReplyData) {
        let Some(blob) = self.open.lock().unwrap().get(&fh.0).map(|o| o.blob.clone()) else { return reply.error(Errno::EBADF) };
        let span = blob.span(offset, size as usize);
        if let Some(Kind::File { pieces, .. }) = self.tree.node(ino).map(|n| &n.kind) {
            self.trace.add(&pieces[span.clone()]);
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
        reply.statfs(1 << 20, 0, 0, self.tree.nodes.len() as u64, 0, 4096, 255, 4096);
    }
}

pub struct Mount {
    pub trace: Arc<Trace>,
    _session: BackgroundSession,
}

/// Unmounts when it is dropped.
pub fn mount(m: &Manifest, at: &Path, cache: Arc<Cache>, rt: Handle) -> Result<Mount> {
    let trace = Arc::new(Trace::default());
    let fs = Fs { tree: Arc::new(Tree::new(m)), cache, rt, open: Mutex::default(), ways: Mutex::default(), next: 1.into(), direct: false.into(), trace: trace.clone() };
    let mut c = Config::default();
    c.mount_options = vec![MountOption::RO, MountOption::NoSuid, MountOption::NoDev, MountOption::FSName("hotdesk".into()), MountOption::DefaultPermissions];
    // The apps run as another user than this program, if it runs as root.
    c.acl = if rustix::process::getuid().is_root() { SessionACL::All } else { SessionACL::Owner };
    c.n_threads = Some(4);
    c.clone_fd = true;
    unmount(at);
    std::fs::create_dir_all(at)?;
    let session = spawn_mount(fs, at, &c).with_context(|| format!("mounting {}", at.display()))?;
    Ok(Mount { trace, _session: session })
}

/// Clears what a crash may have left there.
pub fn unmount(at: &Path) {
    // A dead mount answers nothing, so there is no asking first.
    if std::fs::metadata(at).is_err_and(|e| e.kind() != std::io::ErrorKind::NotFound) {
        let _ = std::process::Command::new("fusermount3").arg("-uz").arg(at).status();
    }
}
