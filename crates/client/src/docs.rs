//! The shared home folder, for apps that run on this PC. Names come from the server each time, contents are kept while
//! a file is open, and a changed file goes back in one piece when it is closed or synced.

use std::{
    collections::HashMap,
    ffi::OsStr,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result};
use fuser::{Request as Request_, *};
use lift::{Class, DocRequest, DocStat, Failure, Response, link::Link, net};
use tokio::{runtime::Handle, sync::Mutex as Slow};

use crate::run::call;

const TTL: Duration = Duration::from_secs(1);
/// The server takes no larger documents.
const MAX: usize = 60 << 20;

/// An open file. Everyone here who has it open shares this.
#[derive(Default)]
struct Buf {
    data: Vec<u8>,
    version: u64,
    mode: u32,
    changed: bool,
    locked: bool,
    loaded: bool,
    users: usize,
    time: Option<SystemTime>,
}

#[derive(Default)]
struct Names {
    paths: HashMap<u64, String>,
    inos: HashMap<String, u64>,
    next: u64,
}

impl Names {
    fn ino(&mut self, path: &str) -> u64 {
        if let Some(i) = self.inos.get(path) {
            return *i;
        }
        self.next += 1;
        let i = self.next;
        self.inos.insert(path.into(), i);
        self.paths.insert(i, path.into());
        i
    }

    /// Follows a rename, for a file and for everything below a folder.
    fn moved(&mut self, from: &str, to: &str) {
        let below = format!("{from}/");
        self.gone(to);
        let all: Vec<(String, u64)> = self.inos.iter().filter(|(p, _)| *p == from || p.starts_with(&below)).map(|(p, i)| (p.clone(), *i)).collect();
        for (p, i) in all {
            let new = format!("{to}{}", &p[from.len()..]);
            self.inos.remove(&p);
            self.inos.insert(new.clone(), i);
            self.paths.insert(i, new);
        }
    }

    fn gone(&mut self, path: &str) {
        self.inos.remove(path);
    }
}

struct Shared {
    link: Link,
    names: Mutex<Names>,
    open: Mutex<HashMap<u64, Arc<Slow<Buf>>>>,
    owner: u32,
}

#[derive(Clone)]
struct Fs(Arc<Shared>, Handle);

type Res<T> = Result<T, Errno>;

fn errno(e: anyhow::Error) -> Errno {
    match net::failure(&e) {
        Some(Failure::NotFound) => Errno::ENOENT,
        Some(Failure::Busy(_)) => Errno::EBUSY,
        Some(Failure::Exists) => Errno::EEXIST,
        Some(Failure::NotEmpty) => Errno::ENOTEMPTY,
        Some(Failure::Denied) => Errno::EACCES,
        _ => {
            tracing::warn!("documents: {e:#}");
            Errno::EIO
        }
    }
}

impl Shared {
    async fn ask(&self, r: DocRequest) -> Res<Response> {
        call(&self.link, Class::Data, &lift::Request::Doc(r)).await.map_err(errno)
    }

    fn path(&self, ino: INodeNo) -> Res<String> {
        self.names.lock().unwrap().paths.get(&ino.0).cloned().ok_or(Errno::ESTALE)
    }

    fn child(&self, dir: INodeNo, name: &OsStr) -> Res<String> {
        let (d, n) = (self.path(dir)?, name.to_str().ok_or(Errno::EINVAL)?);
        Ok(if d.is_empty() { n.into() } else { format!("{d}/{n}") })
    }

    fn attr(&self, ino: u64, s: &DocStat) -> FileAttr {
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(s.modified.max(0) as u64);
        FileAttr {
            ino: INodeNo(ino),
            size: s.size,
            blocks: s.size.div_ceil(512),
            atime: time,
            mtime: time,
            ctime: time,
            crtime: time,
            kind: if s.dir { FileType::Directory } else { FileType::RegularFile },
            perm: s.mode as u16 & 0o777 | if s.dir { 0o700 } else { 0o600 },
            nlink: 1,
            uid: self.owner,
            gid: self.owner,
            rdev: 0,
            blksize: 65536,
            flags: 0,
        }
    }

    async fn stat(&self, path: &str) -> Res<FileAttr> {
        let ino = self.names.lock().unwrap().ino(path);
        let b = self.open.lock().unwrap().get(&ino).cloned();
        if let Some(b) = b {
            let b = b.lock().await;
            // What is written here counts at once, though the server hasn't seen it.
            if b.loaded && b.changed {
                let modified = b.time.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs() as i64);
                return Ok(self.attr(ino, &DocStat { name: String::new(), dir: false, size: b.data.len() as u64, modified, mode: b.mode, version: 0 }));
            }
        }
        let Response::Stat(s) = self.ask(DocRequest::Stat(path.into())).await? else { return Err(Errno::EIO) };
        Ok(self.attr(ino, &s))
    }

    /// Opens a file, and gets its contents unless they are here or not wanted.
    async fn open(&self, ino: u64, write: bool, fresh: Option<u32>) -> Res<()> {
        let b = self.open.lock().unwrap().entry(ino).or_default().clone();
        let mut b = b.lock().await;
        b.users += 1;
        let r = async {
            let path = self.path(INodeNo(ino))?;
            if write && !b.locked {
                self.ask(DocRequest::Lock { path: path.clone() }).await?;
                b.locked = true;
            }
            if let Some(mode) = fresh {
                // It exists from now on, for everyone.
                let Response::Version(v) = self.ask(DocRequest::Write { path, base: 0, mode, data: vec![] }).await? else { return Err(Errno::EEXIST) };
                (b.version, b.mode, b.loaded, b.data, b.changed) = (v, mode, true, vec![], false);
            } else if !b.changed {
                let have = b.loaded.then_some(b.version);
                match self.ask(DocRequest::Read { path: path.clone(), have }).await? {
                    Response::File { version, data } => {
                        let Response::Stat(s) = self.ask(DocRequest::Stat(path)).await? else { return Err(Errno::EIO) };
                        (b.version, b.data, b.mode, b.loaded) = (version, data, s.mode, true);
                    }
                    Response::Unchanged => {}
                    _ => return Err(Errno::EIO),
                }
            }
            Ok(())
        }
        .await;
        if r.is_err() {
            self.close(ino, &mut b).await;
        }
        r
    }

    async fn close(&self, ino: u64, b: &mut Buf) {
        b.users -= 1;
        if b.users == 0 {
            if b.locked
                && let Ok(path) = self.path(INodeNo(ino))
            {
                let _ = self.ask(DocRequest::Unlock { path }).await;
                b.locked = false;
            }
            self.open.lock().unwrap().remove(&ino);
        }
    }

    fn buf(&self, ino: INodeNo) -> Res<Arc<Slow<Buf>>> {
        self.open.lock().unwrap().get(&ino.0).cloned().ok_or(Errno::EBADF)
    }

    async fn flush(&self, ino: INodeNo) -> Res<()> {
        let b = self.buf(ino)?;
        let mut b = b.lock().await;
        if !b.changed {
            return Ok(());
        }
        let path = self.path(ino)?;
        match self.ask(DocRequest::Write { path: path.clone(), base: b.version, mode: b.mode, data: b.data.clone() }).await? {
            Response::Version(v) => b.version = v,
            // Both are kept, and the server has said so. This name goes on with what is there now.
            Response::Conflict { .. } => b.loaded = false,
            _ => return Err(Errno::EIO),
        }
        b.changed = false;
        Ok(())
    }

    async fn set(&self, ino: INodeNo, size: Option<u64>, mode: Option<u32>) -> Res<FileAttr> {
        let path = self.path(ino)?;
        if size.is_some() || mode.is_some() {
            let open = self.open.lock().unwrap().contains_key(&ino.0);
            let dir = !open && self.stat(&path).await?.kind == FileType::Directory;
            if !dir {
                self.open(ino.0, size.is_some(), None).await?;
                {
                    let b = self.buf(ino)?;
                    let mut b = b.lock().await;
                    if let Some(n) = size {
                        if n as usize > MAX {
                            return Err(Errno::EFBIG);
                        }
                        b.data.resize(n as usize, 0);
                        b.time = Some(SystemTime::now());
                    }
                    b.mode = mode.unwrap_or(b.mode) & 0o777;
                    b.changed = true;
                }
                let r = if open { Ok(()) } else { self.flush(ino).await };
                let b = self.buf(ino)?;
                self.close(ino.0, &mut *b.lock().await).await;
                r?;
            }
        }
        self.stat(&path).await
    }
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
    fn lookup(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let path = self.0.child(parent, name);
        go!(self, reply, |s| s.stat(&path?).await, |a| reply.entry(&TTL, &a, Generation(0)));
    }

    fn getattr(&self, _: &Request_, ino: INodeNo, _: Option<FileHandle>, reply: ReplyAttr) {
        go!(self, reply, |s| s.stat(&s.path(ino)?).await, |a| reply.attr(&TTL, &a));
    }

    fn setattr(&self, _: &Request_, ino: INodeNo, c: SetAttr, _: Option<FileHandle>, _: bool, reply: ReplyAttr) {
        go!(self, reply, |s| s.set(ino, c.size, c.mode.map(|m| m.bits() as u32)).await, |a| reply.attr(&TTL, &a));
    }

    fn mkdir(&self, _: &Request_, parent: INodeNo, name: &OsStr, _: Mode, _: Mode, _: Owner, _: &[SecurityContext<'_>], reply: ReplyEntry) {
        let path = self.0.child(parent, name);
        go!(
            self,
            reply,
            |s| {
                let p = path?;
                s.ask(DocRequest::MakeDir(p.clone())).await?;
                s.stat(&p).await
            },
            |a| reply.entry(&TTL, &a, Generation(0))
        );
    }

    fn unlink(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let path = self.0.child(parent, name);
        go!(
            self,
            reply,
            |s| {
                let p = path?;
                s.ask(DocRequest::Remove(p.clone())).await?;
                s.names.lock().unwrap().gone(&p);
                Ok(())
            },
            |_| reply.ok()
        );
    }

    fn rmdir(&self, _: &Request_, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let path = self.0.child(parent, name);
        go!(
            self,
            reply,
            |s| {
                let p = path?;
                // The server would keep a full folder and move it away. A program that asks for this expects a refusal.
                if matches!(s.ask(DocRequest::List(p.clone())).await?, Response::List(l) if !l.is_empty()) {
                    return Err(Errno::ENOTEMPTY);
                }
                s.ask(DocRequest::Remove(p.clone())).await?;
                s.names.lock().unwrap().gone(&p);
                Ok(())
            },
            |_| reply.ok()
        );
    }

    fn rename(&self, _: &Request_, parent: INodeNo, name: &OsStr, newparent: INodeNo, newname: &OsStr, flags: RenameFlags, _: Option<Owner>, reply: ReplyEmpty) {
        let (from, to) = (self.0.child(parent, name), self.0.child(newparent, newname));
        go!(
            self,
            reply,
            |s| {
                let (from, to) = (from?, to?);
                if flags.contains(RenameFlags::RENAME_EXCHANGE) {
                    return Err(Errno::EINVAL);
                }
                if flags.contains(RenameFlags::RENAME_NOREPLACE) && s.ask(DocRequest::Stat(to.clone())).await.is_ok() {
                    return Err(Errno::EEXIST);
                }
                // Programs that save by renaming have closed the new file, but its last bytes may still be here.
                let ino = s.names.lock().unwrap().inos.get(&from).copied();
                if let Some(i) = ino.filter(|i| s.open.lock().unwrap().contains_key(i)) {
                    s.flush(INodeNo(i)).await?;
                }
                s.ask(DocRequest::Rename { from: from.clone(), to: to.clone() }).await?;
                s.names.lock().unwrap().moved(&from, &to);
                Ok(())
            },
            |_| reply.ok()
        );
    }

    fn open(&self, _: &Request_, ino: INodeNo, flags: OpenFlags, _: bool, reply: ReplyOpen) {
        let write = flags.acc_mode() != OpenAccMode::O_RDONLY;
        go!(self, reply, |s| s.open(ino.0, write, None).await, |_| reply.opened(FileHandle(0), FopenFlags::empty()));
    }

    fn create(&self, _: &Request_, parent: INodeNo, name: &OsStr, mode: Mode, umask: Mode, _: OpenFlags, _: bool, _: Owner, _: &[SecurityContext<'_>], reply: ReplyCreate) {
        let path = self.0.child(parent, name);
        go!(
            self,
            reply,
            |s| {
                let p = path?;
                let ino = s.names.lock().unwrap().ino(&p);
                s.open(ino, true, Some((mode.bits() & !umask.bits()) as u32 & 0o777)).await?;
                s.stat(&p).await
            },
            |a| reply.created(&TTL, &a, Generation(0), FileHandle(0), FopenFlags::empty())
        );
    }

    fn read(&self, _: &Request_, ino: INodeNo, _: FileHandle, offset: u64, size: u32, _: OpenFlags, _: Option<LockOwner>, reply: ReplyData) {
        go!(
            self,
            reply,
            |s| {
                let b = s.buf(ino)?;
                let b = b.lock().await;
                let at = (offset as usize).min(b.data.len());
                Ok(b.data[at..(at + size as usize).min(b.data.len())].to_vec())
            },
            |d| reply.data(&d)
        );
    }

    fn write(&self, _: &Request_, ino: INodeNo, _: FileHandle, offset: u64, data: &[u8], _: WriteFlags, _: OpenFlags, _: Option<LockOwner>, reply: ReplyWrite) {
        let data = data.to_vec();
        go!(
            self,
            reply,
            |s| {
                let (at, end) = (offset as usize, offset as usize + data.len());
                if end > MAX {
                    return Err(Errno::EFBIG);
                }
                let b = s.buf(ino)?;
                let mut b = b.lock().await;
                if b.data.len() < end {
                    b.data.resize(end, 0);
                }
                b.data[at..end].copy_from_slice(&data);
                (b.changed, b.time) = (true, Some(SystemTime::now()));
                Ok(data.len() as u32)
            },
            |n| reply.written(n)
        );
    }

    fn flush(&self, _: &Request_, ino: INodeNo, _: FileHandle, _: LockOwner, reply: ReplyEmpty) {
        go!(self, reply, |s| s.flush(ino).await, |_| reply.ok());
    }

    fn fsync(&self, _: &Request_, ino: INodeNo, _: FileHandle, _: bool, reply: ReplyEmpty) {
        go!(self, reply, |s| s.flush(ino).await, |_| reply.ok());
    }

    fn release(&self, _: &Request_, ino: INodeNo, _: FileHandle, _: OpenFlags, _: Option<LockOwner>, _: bool, reply: ReplyEmpty) {
        go!(
            self,
            reply,
            |s| {
                let r = s.flush(ino).await;
                let b = s.buf(ino)?;
                s.close(ino.0, &mut *b.lock().await).await;
                r
            },
            |_| reply.ok()
        );
    }

    fn readdir(&self, _: &Request_, ino: INodeNo, _: FileHandle, offset: u64, mut reply: ReplyDirectory) {
        go!(
            self,
            reply,
            |s| {
                let dir = s.path(ino)?;
                let Response::List(l) = s.ask(DocRequest::List(dir.clone())).await? else { return Err(Errno::EIO) };
                let mut names = s.names.lock().unwrap();
                let child = |n: &str| if dir.is_empty() { n.to_string() } else { format!("{dir}/{n}") };
                Ok(l.into_iter().map(|d| (names.ino(&child(&d.name)), d.dir, d.name)).collect::<Vec<_>>())
            },
            |l| {
                let dots = [(ino.0, true, ".".to_string()), (ino.0, true, "..".to_string())];
                for (i, (n, dir, name)) in dots.into_iter().chain(l).enumerate().skip(offset as usize) {
                    if reply.add(INodeNo(n), i as u64 + 1, if dir { FileType::Directory } else { FileType::RegularFile }, name) {
                        break;
                    }
                }
                reply.ok()
            }
        );
    }

    fn statfs(&self, _: &Request_, _: INodeNo, reply: ReplyStatfs) {
        // Only so that programs that check for room go ahead.
        reply.statfs(1 << 28, 1 << 27, 1 << 27, 1 << 20, 1 << 19, 4096, 255, 4096);
    }
}

pub fn mount(link: Link, at: &Path, owner: u32) -> Result<BackgroundSession> {
    let mut names = Names { next: 0, ..Default::default() };
    names.ino("");
    let fs = Fs(Arc::new(Shared { link, names: Mutex::new(names), open: Mutex::default(), owner }), Handle::current());
    let mut c = Config::default();
    c.mount_options = vec![MountOption::RW, MountOption::NoSuid, MountOption::NoDev, MountOption::NoExec, MountOption::FSName("hotdesk-files".into()), MountOption::DefaultPermissions];
    c.acl = if rustix::process::getuid().is_root() { SessionACL::All } else { SessionACL::Owner };
    crate::mount::unmount(at);
    std::fs::create_dir_all(at)?;
    spawn_mount(fs, at, &c).with_context(|| format!("mounting {}", at.display()))
}
