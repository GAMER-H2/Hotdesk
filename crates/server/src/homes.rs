//! The home folders, for apps that run on PCs. Each request is a call of a file system, and is done with the rights of
//! the login that the PC is linked to.

use std::{
    collections::{HashMap, VecDeque},
    ffi::OsStr,
    fs::File,
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{ffi::OsStrExt, fs::FileExt},
    },
    sync::{Arc, Mutex, OnceLock},
};

use hotdesk_store::{pack, squeeze};
use lift::{ClientId, Failure, HomeRequest, Login, Moment, Name, Part, Place, Response, Room, RunId, Stat, Time, Whole};
use rustix::{
    fs::{self, AtFlags, FallocateFlags, FileType, Mode, OFlags, RenameFlags, ResolveFlags, Timespec, Timestamps},
    io::Errno,
};

use crate::logins::As;

/// Answers kept, in case a request comes twice.
const KEPT: usize = 512;
/// Most that is read at once.
const READ: usize = 4 << 20;

type Res<T> = Result<T, Failure>;

/// What a run of an app has open.
struct Session {
    client: ClientId,
    login: Login,
    files: Mutex<HashMap<u64, Arc<File>>>,
    done: Mutex<VecDeque<(u64, Arc<OnceLock<Response>>)>>,
}

#[derive(Default)]
pub struct Homes(Mutex<HashMap<RunId, Arc<Session>>>);

fn os(e: Errno) -> Failure {
    Failure::Os(e.raw_os_error())
}

fn io(e: std::io::Error) -> Failure {
    e.raw_os_error().map_or_else(|| Failure::Other(e.to_string()), Failure::Os)
}

fn stat(s: &fs::Stat) -> Stat {
    let t = |s: i64, n: u64| Moment(s, n as u32);
    Stat {
        ino: s.st_ino,
        mode: s.st_mode,
        links: s.st_nlink as u32,
        uid: s.st_uid,
        gid: s.st_gid,
        size: s.st_size as u64,
        blocks: s.st_blocks as u64,
        atime: t(s.st_atime, s.st_atime_nsec),
        mtime: t(s.st_mtime, s.st_mtime_nsec),
        ctime: t(s.st_ctime, s.st_ctime_nsec),
    }
}

const FOLDER: OFlags = OFlags::PATH.union(OFlags::DIRECTORY).union(OFlags::CLOEXEC);

/// A folder in the home folder and a name in it, which never lead anywhere else.
fn place<'a>(home: &OwnedFd, p: &'a Name) -> Res<(OwnedFd, &'a OsStr)> {
    let (dir, name) = match p.0.iter().rposition(|b| *b == b'/') {
        Some(i) => (&p.0[..i], &p.0[i + 1..]),
        None => (&b""[..], &p.0[..]),
    };
    if name == b".." || name.is_empty() && !p.0.is_empty() {
        return Err(Failure::Denied);
    }
    let name = OsStr::from_bytes(if name.is_empty() { b"." } else { name });
    let dir = OsStr::from_bytes(if dir.is_empty() { b"." } else { dir });
    let dir = fs::openat2(home, dir, FOLDER, Mode::empty(), ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS).map_err(os)?;
    Ok((dir, name))
}

fn mode(m: u32) -> Mode {
    Mode::from_raw_mode(m & 0o7777)
}

/// The PC has applied the mask of the program there already, so ours must not take away more.
fn exactly(dir: &OwnedFd, name: &OsStr, m: u32) -> Res<()> {
    if m & 0o022 != 0 { fs::chmodat(dir, name, mode(m), AtFlags::empty()).map_err(os) } else { Ok(()) }
}

fn part(f: &File, at: u64, len: usize) -> Res<Vec<u8>> {
    let mut b = vec![0; len.min(READ)];
    let mut got = 0;
    while got < b.len() {
        match f.read_at(&mut b[got..], at + got as u64) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(io(e)),
        }
    }
    b.truncate(got);
    Ok(b)
}

/// If the file is the same after reading as the PC knows it, it was the same while reading.
fn packed(f: &File, at: u64, len: usize) -> Res<Response> {
    let b = part(f, at, len)?;
    let stat = stat(&fs::fstat(f).map_err(os)?);
    let (zstd, data) = squeeze(b);
    Ok(Response::Packed { stat, zstd, data })
}

impl Session {
    fn file(&self, n: u64) -> Res<Arc<File>> {
        self.files.lock().unwrap().get(&n).cloned().ok_or(Failure::NotOpen)
    }

    fn stat(&self, home: &OwnedFd, p: &Place) -> Res<Stat> {
        let s = match p {
            Place::Open(n) => fs::fstat(self.file(*n)?),
            Place::Path(p) => {
                let (dir, name) = place(home, p)?;
                fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)
            }
        };
        Ok(stat(&s.map_err(os)?))
    }

    fn set(&self, home: &OwnedFd, p: &Place, size: Option<u64>, m: Option<u32>, atime: Option<Time>, mtime: Option<Time>) -> Res<()> {
        // Any file can be opened this way, whatever its mode, and then changed by the name it has in /proc.
        let at = match p {
            Place::Open(n) => format!("/proc/self/fd/{}", self.file(*n)?.as_raw_fd()),
            Place::Path(_) => String::new(),
        };
        if let Some(n) = size {
            match p {
                Place::Open(f) => fs::ftruncate(self.file(*f)?, n).map_err(os)?,
                Place::Path(p) => {
                    let (dir, name) = place(home, p)?;
                    let f = fs::openat(dir, name, OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).map_err(os)?;
                    fs::ftruncate(f, n).map_err(os)?;
                }
            }
        }
        if let Some(m) = m {
            match p {
                Place::Open(_) => fs::chmod(&at, mode(m)).map_err(os)?,
                Place::Path(p) => {
                    let (dir, name) = place(home, p)?;
                    let f = fs::openat(dir, name, OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(os)?;
                    fs::chmod(format!("/proc/self/fd/{}", f.as_raw_fd()), mode(m)).map_err(os)?;
                }
            }
        }
        if atime.is_some() || mtime.is_some() {
            let t = |t: Option<Time>| match t {
                None => Timespec { tv_sec: 0, tv_nsec: fs::UTIME_OMIT },
                Some(Time::Now) => Timespec { tv_sec: 0, tv_nsec: fs::UTIME_NOW },
                Some(Time::At(m)) => Timespec { tv_sec: m.0, tv_nsec: m.1.min(999_999_999) as _ },
            };
            let t = Timestamps { last_access: t(atime), last_modification: t(mtime) };
            match p {
                Place::Open(_) => fs::utimensat(fs::CWD, &at, &t, AtFlags::empty()).map_err(os)?,
                Place::Path(p) => {
                    let (dir, name) = place(home, p)?;
                    fs::utimensat(dir, name, &t, AtFlags::SYMLINK_NOFOLLOW).map_err(os)?;
                }
            }
        }
        Ok(())
    }

    fn run(&self, r: HomeRequest) -> Res<Response> {
        // These need no rights, because the file is open already.
        match r {
            HomeRequest::Read { file, at, len } => return part(&*self.file(file)?, at, len as usize).map(Response::Blob),
            HomeRequest::Fetch { file, at, len } => return packed(&*self.file(file)?, at, len as usize),
            HomeRequest::Write { file, parts } => {
                let f = self.file(file)?;
                let now = || Ok::<_, Failure>(stat(&fs::fstat(&*f).map_err(os)?));
                let before = now()?;
                for Part { at, data } in parts {
                    f.write_all_at(&data, at).map_err(io)?;
                }
                return Ok(Response::Wrote { before, after: now()? });
            }
            HomeRequest::Sync { file } => return self.file(file)?.sync_all().map(|_| Response::Ok).map_err(io),
            HomeRequest::Reserve { file, flags, at, len } => {
                let allowed = FallocateFlags::KEEP_SIZE | FallocateFlags::PUNCH_HOLE | FallocateFlags::ZERO_RANGE;
                let flags = FallocateFlags::from_bits(flags).filter(|f| allowed.contains(*f)).ok_or(os(Errno::OPNOTSUPP))?;
                return fs::fallocate(&*self.file(file)?, flags, at, len).map(|_| Response::Ok).map_err(os);
            }
            HomeRequest::Close { file } => {
                self.files.lock().unwrap().remove(&file);
                return Ok(Response::Ok);
            }
            _ => {}
        }
        let _them = As::new(&self.login);
        let home = fs::open(&self.login.home, FOLDER, Mode::empty()).map_err(os)?;
        match r {
            HomeRequest::Stat(p) => return self.stat(&home, &p).map(Response::Stat),
            HomeRequest::List(p) => {
                let (dir, name) = place(&home, &p)?;
                let dir = fs::openat(dir, name, OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC, Mode::empty()).map_err(os)?;
                let mut all = vec![];
                for e in fs::Dir::read_from(&dir).map_err(os)? {
                    let e = e.map_err(os)?;
                    let n = e.file_name();
                    if !matches!(n.to_bytes(), b"." | b"..")
                        && let Ok(s) = fs::statat(&dir, n, AtFlags::SYMLINK_NOFOLLOW)
                    {
                        all.push((Name(n.to_bytes().into()), stat(&s)));
                    }
                }
                return Ok(Response::List(all));
            }
            HomeRequest::ReadLink(p) => {
                let (dir, name) = place(&home, &p)?;
                return Ok(Response::Link(Name(fs::readlinkat(dir, name, vec![]).map_err(os)?.into_bytes())));
            }
            HomeRequest::Room => {
                let s = fs::fstatvfs(&home).map_err(os)?;
                return Ok(Response::Room(Room { block: s.f_frsize as u32, blocks: s.f_blocks, free: s.f_bfree, usable: s.f_bavail, files: s.f_files, free_files: s.f_ffree }));
            }
            HomeRequest::Open { file, path, flags, mode: m } => {
                let have = self.files.lock().unwrap().contains_key(&file);
                if !have {
                    let allowed = OFlags::ACCMODE | OFlags::CREATE | OFlags::EXCL | OFlags::TRUNC | OFlags::APPEND;
                    let flags = OFlags::from_bits_retain(flags) & allowed;
                    let (dir, name) = place(&home, &path)?;
                    let there = || fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok();
                    let new = flags.contains(OFlags::CREATE) && (flags.contains(OFlags::EXCL) || !there());
                    // Doesn't wait for the other end of a pipe.
                    let f = fs::openat(&dir, name, flags | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, mode(m)).map_err(os)?;
                    if new {
                        exactly(&dir, name, m)?;
                    }
                    self.files.lock().unwrap().insert(file, Arc::new(f.into()));
                }
                return self.stat(&home, &Place::Open(file)).map(Response::Stat);
            }
            HomeRequest::Begin { file, path, most } => {
                let (dir, name) = place(&home, &path)?;
                let f: File = fs::openat(&dir, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).map_err(os)?.into();
                let s = fs::fstat(&f).map_err(os)?;
                let all = FileType::from_raw_mode(s.st_mode) == FileType::RegularFile && s.st_size as u64 <= most as u64;
                let r = packed(&f, 0, if all { s.st_size as usize } else { 0 })?;
                self.files.lock().unwrap().insert(file, Arc::new(f));
                return Ok(r);
            }
            HomeRequest::Small { path, names } => {
                let (dir, name) = place(&home, &path)?;
                let dir = fs::openat(dir, name, FOLDER | OFlags::NOFOLLOW, Mode::empty()).map_err(os)?;
                let (mut all, mut left) = (vec![], READ);
                for n in names {
                    let one = || {
                        // Only a name, and no way to somewhere else.
                        let name = Some(OsStr::from_bytes(&n.0)).filter(|n| !n.as_bytes().contains(&b'/') && !matches!(n.as_bytes(), b"" | b"." | b".."))?;
                        let f: File = fs::openat(&dir, name, OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC, Mode::empty()).ok()?.into();
                        let s = fs::fstat(&f).ok().filter(|s| FileType::from_raw_mode(s.st_mode) == FileType::RegularFile && s.st_size as usize <= left)?;
                        let data = part(&f, 0, s.st_size as usize).ok()?;
                        let stat = stat(&fs::fstat(&f).ok()?);
                        (data.len() as u64 == stat.size).then_some((stat, data))
                    };
                    if let Some((stat, data)) = one() {
                        left -= data.len();
                        all.push(Whole { name: n, stat, data });
                    }
                }
                let all = postcard::to_stdvec(&all).map_err(|e| Failure::Other(e.to_string()))?;
                return pack(&all).map(Response::Files).map_err(|e| Failure::Other(e.to_string()));
            }
            HomeRequest::Set { place, size, mode, atime, mtime } => {
                self.set(&home, &place, size, mode, atime, mtime)?;
                return self.stat(&home, &place).map(Response::Stat);
            }
            HomeRequest::MakeDir { path, mode: m } => {
                let (dir, name) = place(&home, &path)?;
                fs::mkdirat(&dir, name, mode(m)).map_err(os)?;
                exactly(&dir, name, m)?;
                return self.stat(&home, &Place::Path(path)).map(Response::Stat);
            }
            HomeRequest::MakeNode { path, mode: m } => {
                let kind = FileType::from_raw_mode(m);
                if !matches!(kind, FileType::Socket | FileType::Fifo | FileType::RegularFile) {
                    return Err(os(Errno::PERM));
                }
                let (dir, name) = place(&home, &path)?;
                fs::mknodat(&dir, name, kind, mode(m), 0).map_err(os)?;
                exactly(&dir, name, m)?;
                return self.stat(&home, &Place::Path(path)).map(Response::Stat);
            }
            HomeRequest::MakeLink { path, to } => {
                let (dir, name) = place(&home, &path)?;
                fs::symlinkat(OsStr::from_bytes(&to.0), dir, name).map_err(os)?;
                return self.stat(&home, &Place::Path(path)).map(Response::Stat);
            }
            HomeRequest::HardLink { from, to } => {
                let ((a, x), (b, y)) = (place(&home, &from)?, place(&home, &to)?);
                fs::linkat(a, x, b, y, AtFlags::empty()).map_err(os)?;
                return self.stat(&home, &Place::Path(to)).map(Response::Stat);
            }
            HomeRequest::Remove { path, dir: is_dir } => {
                let (dir, name) = place(&home, &path)?;
                fs::unlinkat(dir, name, if is_dir { AtFlags::REMOVEDIR } else { AtFlags::empty() }).map_err(os)?;
            }
            HomeRequest::Rename { from, to, flags } => {
                let ((a, x), (b, y)) = (place(&home, &from)?, place(&home, &to)?);
                let flags = RenameFlags::from_bits(flags).ok_or(os(Errno::INVAL))?;
                fs::renameat_with(a, x, b, y, flags).map_err(os)?;
            }
            HomeRequest::Read { .. } | HomeRequest::Fetch { .. } | HomeRequest::Write { .. } | HomeRequest::Sync { .. } | HomeRequest::Reserve { .. } | HomeRequest::Close { .. } => unreachable!("answered above"),
        }
        Ok(Response::Ok)
    }
}

impl Homes {
    /// A run starts on this PC, or did before the server was restarted.
    pub fn begin(&self, run: RunId, client: ClientId, login: Login) {
        self.0.lock().unwrap().insert(run, Arc::new(Session { client, login, files: Mutex::default(), done: Mutex::default() }));
    }

    /// The others have ended. Nothing that they still want to write counts.
    pub fn keep(&self, goes_on: impl Fn(&RunId) -> bool) {
        self.0.lock().unwrap().retain(|r, _| goes_on(r));
    }

    /// Where a file is that a run has open, as seen from the home folder.
    pub fn path(&self, by: ClientId, run: RunId, file: u64) -> Option<String> {
        let s = self.0.lock().unwrap().get(&run).filter(|s| s.client == by).cloned()?;
        let f = s.file(file).ok()?;
        let p = std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).ok()?;
        Some(p.strip_prefix(&s.login.home).unwrap_or(&p).to_string_lossy().into())
    }

    pub fn answer(&self, by: ClientId, run: RunId, op: u64, what: HomeRequest) -> Response {
        let Some(s) = self.0.lock().unwrap().get(&run).filter(|s| s.client == by).cloned() else { return Response::Error(Failure::Over) };
        let run = || s.run(what).unwrap_or_else(Response::Error);
        if op == 0 {
            return run();
        }
        let slot = {
            let mut done = s.done.lock().unwrap();
            match done.iter().rev().find(|d| d.0 == op) {
                Some(d) => d.1.clone(),
                None => {
                    if done.len() >= KEPT {
                        done.pop_front();
                    }
                    done.push_back((op, Arc::default()));
                    done.back().unwrap().1.clone()
                }
            }
        };
        // If it is being done right now, this waits for the end of it.
        slot.get_or_init(run).clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(s: &str) -> Name {
        Name(s.into())
    }

    fn homes(at: &std::path::Path) -> Homes {
        let h = Homes::default();
        let l = Login { name: "x".into(), uid: rustix::process::getuid().as_raw(), gid: rustix::process::getgid().as_raw(), home: at.to_str().unwrap().into(), shell: String::new() };
        h.begin(5, 1, l);
        h
    }

    #[test]
    fn a_file_is_written_read_and_outlives_its_name() {
        let t = tempfile::tempdir().unwrap();
        let h = homes(t.path());
        let ask = |op, what| h.answer(1, 5, op, what);
        let flags = (OFlags::RDWR | OFlags::CREATE | OFlags::EXCL).bits();
        let open = |file| HomeRequest::Open { file, path: name("a"), flags, mode: 0o664 };
        let Response::Stat(s) = ask(1, open(7)) else { panic!() };
        assert_eq!(s.mode & 0o7777, 0o664);
        // The answer was lost, so it asks again. Someone else can't make the same file.
        assert!(matches!(ask(1, open(7)), Response::Stat(_)));
        assert!(matches!(ask(2, open(8)), Response::Error(Failure::Os(libc::EEXIST))));
        let part = |at, d: &str| Part { at, data: d.into() };
        let Response::Wrote { before, after } = ask(3, HomeRequest::Write { file: 7, parts: vec![part(0, "hello"), part(4, "p me")] }) else { panic!() };
        assert_eq!((before.size, after.size), (0, 8));
        let reserve = |flags: FallocateFlags| HomeRequest::Reserve { file: 7, flags: flags.bits(), at: 0, len: 1 << 20 };
        assert!(matches!(ask(6, reserve(FallocateFlags::KEEP_SIZE)), Response::Ok));
        assert!(matches!(ask(0, HomeRequest::Stat(Place::Open(7))), Response::Stat(s) if s.size == 8 && s.blocks >= 2048));
        assert!(matches!(ask(7, reserve(FallocateFlags::COLLAPSE_RANGE)), Response::Error(_)));
        assert!(matches!(ask(4, HomeRequest::Remove { path: name("a"), dir: false }), Response::Ok));
        assert!(matches!(ask(4, HomeRequest::Remove { path: name("a"), dir: false }), Response::Ok));
        assert!(matches!(ask(5, HomeRequest::Remove { path: name("a"), dir: false }), Response::Error(Failure::Os(libc::ENOENT))));
        let read = || h.answer(1, 5, 0, HomeRequest::Read { file: 7, at: 2, len: 100 });
        assert!(matches!(read(), Response::Blob(b) if b == b"llp me"));
        assert!(matches!(ask(0, HomeRequest::Stat(Place::Open(7))), Response::Stat(s) if s.links == 0));
        assert!(matches!(h.answer(2, 5, 0, HomeRequest::Room), Response::Error(Failure::Over)), "it is no app of that PC");
        // The app has gone on elsewhere.
        h.keep(|r| *r != 5);
        assert!(matches!(read(), Response::Error(Failure::Over)));
    }

    #[test]
    fn many_files_come_at_once_and_compressed() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir(t.path().join("in")).unwrap();
        let text = "the same again ".repeat(5000);
        std::fs::write(t.path().join("in/a"), &text).unwrap();
        std::fs::write(t.path().join("in/b"), "b").unwrap();
        std::fs::write(t.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink("../secret", t.path().join("in/link")).unwrap();
        let h = homes(t.path());
        let names = ["b", "no", "link", "../secret", "..", "", "a"].map(name).to_vec();
        let Response::Files(z) = h.answer(1, 5, 0, HomeRequest::Small { path: name("in"), names }) else { panic!() };
        let all: Vec<Whole> = postcard::from_bytes(&hotdesk_store::unsqueeze(true, z, 1 << 20).unwrap()).unwrap();
        assert_eq!(all.iter().map(|w| (&w.name.0[..], w.data.len() as u64, w.stat.size)).collect::<Vec<_>>(), [(&b"b"[..], 1, 1), (b"a", 75_000, 75_000)]);

        let begin = |file, most| h.answer(1, 5, 0, HomeRequest::Begin { file, path: name("in/a"), most });
        let Response::Packed { stat, zstd: true, data } = begin(3, 1 << 17) else { panic!() };
        assert!(stat.size == 75_000 && data.len() < 1000);
        assert!(matches!(begin(4, 100), Response::Packed { stat, data, .. } if data.is_empty() && stat.size == 75_000), "only if it is small");
        for file in [3, 4] {
            let Response::Packed { zstd, data, .. } = h.answer(1, 5, 0, HomeRequest::Fetch { file, at: 74_990, len: 100 }) else { panic!() };
            assert!(!zstd && data == text.as_bytes()[74_990..]);
        }
        assert!(matches!(h.answer(1, 5, 0, HomeRequest::Begin { file: 9, path: name("in/link"), most: 9 }), Response::Error(_)));
    }

    #[test]
    fn nothing_outside_can_be_reached() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("home/in")).unwrap();
        std::fs::write(t.path().join("secret"), "x").unwrap();
        std::os::unix::fs::symlink("..", t.path().join("home/out")).unwrap();
        std::os::unix::fs::symlink("../secret", t.path().join("home/link")).unwrap();
        let h = homes(&t.path().join("home"));
        let open = |p: &str| h.answer(1, 5, 0, HomeRequest::Open { file: 1, path: name(p), flags: 0, mode: 0 });
        for p in ["../secret", "/etc/passwd", "out/secret", "link", "in/../../secret", "in/..", "..", "in/"] {
            assert!(matches!(open(p), Response::Error(_)), "{p}");
        }
        assert!(matches!(h.answer(1, 5, 0, HomeRequest::Stat(Place::Path(name("link")))), Response::Stat(s) if s.mode & 0o170000 == 0o120000));
        let up = |p: &str| h.answer(1, 5, 1, HomeRequest::Rename { from: name("in"), to: name(p), flags: 0 });
        assert!(matches!(up("../in"), Response::Error(_)) && t.path().join("home/in").exists());
        assert!(matches!(h.answer(1, 5, 0, HomeRequest::MakeNode { path: name("dev"), mode: 0o020666 }), Response::Error(_)));
    }
}
