//! The shared home folder. Files are ordinary files on the server. A change is checked against the version it was made
//! from, and what it replaces is kept for a while.

use std::{
    collections::HashMap,
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::Mutex,
};

use lift::{ClientId, DocRequest, DocStat, Failure, Response};

/// Older versions kept of each file.
const KEEP: usize = 20;
/// Largest document that clients can write.
const MAX: usize = 60 << 20;

pub struct Home {
    pub root: PathBuf,
    versions: PathBuf,
    locks: Mutex<HashMap<PathBuf, ClientId>>,
    /// Writes happen one at a time, so checking a version and replacing it can't be torn apart.
    writing: Mutex<()>,
}

type Res<T> = Result<T, Failure>;

fn fail(e: std::io::Error) -> Failure {
    match e.kind() {
        std::io::ErrorKind::NotFound => Failure::NotFound,
        std::io::ErrorKind::AlreadyExists => Failure::Exists,
        std::io::ErrorKind::DirectoryNotEmpty => Failure::NotEmpty,
        std::io::ErrorKind::PermissionDenied => Failure::Denied,
        _ => Failure::Other(e.to_string()),
    }
}

/// Changes whenever the contents do. Never 0, which means a new file.
fn version(m: &fs::Metadata) -> u64 {
    let mut h = blake3::Hasher::new();
    for n in [m.mtime(), m.mtime_nsec(), m.len() as i64, m.ino() as i64] {
        h.update(&n.to_le_bytes());
    }
    u64::from_le_bytes(h.finalize().as_bytes()[..8].try_into().unwrap()) | 1
}

fn stat(name: String, m: &fs::Metadata) -> DocStat {
    DocStat { name, dir: m.is_dir(), size: m.len(), modified: m.mtime(), mode: m.mode() & 0o777, version: version(m) }
}

impl Home {
    pub fn open(root: PathBuf, versions: PathBuf) -> std::io::Result<Self> {
        for d in ["", "Documents", "Downloads", "Pictures"] {
            fs::create_dir_all(root.join(d))?;
        }
        fs::create_dir_all(&versions)?;
        Ok(Self { root: root.canonicalize()?, versions, locks: Mutex::default(), writing: Mutex::default() })
    }

    /// A path inside of the home folder, whatever links there are on the way.
    fn path(&self, p: &str) -> Res<PathBuf> {
        let rel = Path::new(p);
        if p.contains('\0') || !rel.components().all(|c| matches!(c, Component::Normal(_))) {
            return Err(Failure::Denied);
        }
        let Some(name) = rel.file_name() else { return Ok(self.root.clone()) };
        let dir = self.root.join(rel.parent().unwrap_or(Path::new(""))).canonicalize().map_err(fail)?;
        if !dir.starts_with(&self.root) {
            return Err(Failure::Denied);
        }
        let at = dir.join(name);
        // A link may lead to another place inside, but not outside.
        match at.canonicalize() {
            Ok(real) if !real.starts_with(&self.root) => Err(Failure::Denied),
            Ok(real) => Ok(real),
            Err(_) => Ok(at),
        }
    }

    pub fn list(&self, p: &str) -> Res<Vec<DocStat>> {
        let mut v: Vec<_> = fs::read_dir(self.path(p)?)
            .map_err(fail)?
            .flatten()
            .filter_map(|e| Some(stat(e.file_name().into_string().ok()?, &fs::metadata(e.path()).ok()?)))
            .filter(|s| !s.name.starts_with(".hotdesk-"))
            .collect();
        v.sort_by_cached_key(|s| (!s.dir, s.name.to_lowercase()));
        Ok(v)
    }

    pub fn read(&self, p: &str) -> Res<(u64, Vec<u8>)> {
        let at = self.path(p)?;
        // Read again if it changed on the way.
        for _ in 0..5 {
            let before = version(&fs::metadata(&at).map_err(fail)?);
            let data = fs::read(&at).map_err(fail)?;
            if version(&fs::metadata(&at).map_err(fail)?) == before {
                return Ok((before, data));
            }
        }
        Err(Failure::Other("it keeps changing".into()))
    }

    fn free(&self, at: &Path, by: ClientId) -> Res<()> {
        match self.locks.lock().unwrap().get(at) {
            Some(c) if *c != by => Err(Failure::Busy("another PC".into())),
            _ => Ok(()),
        }
    }

    /// Replaces a file. If it isn't the version the change was made from, both are kept, and the name of the new one
    /// is returned.
    pub fn write(&self, by: ClientId, who: &str, p: &str, base: u64, mode: u32, data: &[u8]) -> Res<Result<u64, String>> {
        if data.len() > MAX {
            return Err(Failure::Other("too large".into()));
        }
        let at = self.path(p)?;
        self.free(&at, by)?;
        let _one = self.writing.lock().unwrap();
        let now = fs::metadata(&at).ok();
        if now.as_ref().is_some_and(|m| m.is_dir()) {
            return Err(Failure::Exists);
        }
        let clash = now.as_ref().is_some_and(|m| version(m) != base) || now.is_none() && base != 0;
        if !clash || now.is_none() {
            if now.is_some() {
                self.keep(&at)?;
            }
            return put(&at, mode, data).map(Ok).map_err(fail);
        }
        let (stem, ext) = match p.rsplit_once('.') {
            Some((s, e)) if !e.contains('/') && !s.is_empty() && !s.ends_with('/') => (s, format!(".{e}")),
            _ => (p, String::new()),
        };
        let who = who.replace('/', "-");
        let time = chrono::Local::now().format("%Y-%m-%d %H.%M.%S");
        let name = (1..)
            .map(|n| if n == 1 { format!("{stem} ({who}, {time}){ext}") } else { format!("{stem} ({who}, {time}, {n}){ext}") })
            .find(|n| self.path(n).is_ok_and(|p| !p.exists()))
            .unwrap();
        put(&self.path(&name)?, mode, data).map_err(fail)?;
        Ok(Err(name))
    }

    /// Puts what is there now with its older versions.
    fn keep(&self, at: &Path) -> Res<()> {
        let rel = at.strip_prefix(&self.root).map_err(|_| Failure::Denied)?;
        if rel.as_os_str().is_empty() {
            return Err(Failure::Denied);
        }
        let dir = self.versions.join(rel);
        // A file that has the name of an older folder, or the other way round, still finds its place.
        fs::create_dir_all(&dir).map_err(fail)?;
        let time = chrono::Local::now().format("%Y-%m-%d %H.%M.%S%.6f").to_string();
        let to = dir.join(format!("@{time}"));
        if at.is_dir() { fs::rename(at, to) } else { fs::hard_link(at, &to).or_else(|_| fs::copy(at, &to).map(drop)) }.map_err(fail)?;
        let mut old: Vec<_> = fs::read_dir(&dir).map_err(fail)?.flatten().filter(|e| e.file_name().as_encoded_bytes().starts_with(b"@")).map(|e| e.path()).collect();
        old.sort();
        for p in &old[..old.len().saturating_sub(KEEP)] {
            let _ = if p.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) };
        }
        Ok(())
    }

    pub fn remove(&self, by: ClientId, p: &str) -> Res<()> {
        let at = self.path(p)?;
        self.free(&at, by)?;
        let _one = self.writing.lock().unwrap();
        let m = fs::metadata(&at).map_err(fail)?;
        self.keep(&at)?;
        if !m.is_dir() {
            fs::remove_file(&at).map_err(fail)?;
        }
        Ok(())
    }

    pub fn rename(&self, by: ClientId, from: &str, to: &str) -> Res<()> {
        let (a, b) = (self.path(from)?, self.path(to)?);
        if a == self.root || b == self.root {
            return Err(Failure::Denied);
        }
        self.free(&a, by)?;
        self.free(&b, by)?;
        let _one = self.writing.lock().unwrap();
        if b.is_file() && a.is_file() {
            // Programs save by writing a new file and renaming it over the old one.
            self.keep(&b)?;
        } else if b.exists() {
            return Err(Failure::Exists);
        }
        fs::rename(a, b).map_err(fail)
    }

    pub fn make_dir(&self, p: &str) -> Res<()> {
        fs::create_dir(self.path(p)?).map_err(fail)
    }

    /// A client is gone, and so are its locks.
    pub fn left(&self, by: ClientId) {
        self.locks.lock().unwrap().retain(|_, c| *c != by);
    }

    pub fn answer(&self, by: ClientId, who: &str, r: DocRequest) -> Response {
        let done = |r: Res<()>| r.map(|_| Response::Ok);
        let r = match r {
            DocRequest::Stat(p) => self.path(&p).and_then(|at| {
                let name = p.rsplit('/').next().unwrap_or_default().to_string();
                Ok(Response::Stat(stat(name, &fs::metadata(at).map_err(fail)?)))
            }),
            DocRequest::List(p) => self.list(&p).map(Response::List),
            DocRequest::Read { path, have } => self.path(&path).and_then(|at| {
                if have.is_some() && fs::metadata(&at).ok().map(|m| version(&m)) == have {
                    return Ok(Response::Unchanged);
                }
                self.read(&path).map(|(version, data)| Response::File { version, data })
            }),
            DocRequest::Lock { path } => self.path(&path).and_then(|at| {
                self.free(&at, by)?;
                self.locks.lock().unwrap().insert(at, by);
                Ok(Response::Ok)
            }),
            DocRequest::Unlock { path } => self.path(&path).map(|at| {
                let mut l = self.locks.lock().unwrap();
                if l.get(&at) == Some(&by) {
                    l.remove(&at);
                }
                Response::Ok
            }),
            DocRequest::Write { path, base, mode, data } => self.write(by, who, &path, base, mode, &data).map(|r| match r {
                Ok(v) => Response::Version(v),
                Err(path) => Response::Conflict { path },
            }),
            DocRequest::MakeDir(p) => done(self.make_dir(&p)),
            DocRequest::Remove(p) => done(self.remove(by, &p)),
            DocRequest::Rename { from, to } => done(self.rename(by, &from, &to)),
        };
        r.unwrap_or_else(Response::Error)
    }
}

/// Writes a file so that after a power cut either the old or the new one is there, whole.
fn put(at: &Path, mode: u32, data: &[u8]) -> std::io::Result<u64> {
    let dir = at.parent().expect("never the root");
    let tmp = dir.join(format!(".hotdesk-{}-{:?}", std::process::id(), std::thread::current().id()));
    let mut f = fs::File::create(&tmp)?;
    f.write_all(data)?;
    f.set_permissions(PermissionsExt::from_mode(mode & 0o777 | 0o600))?;
    f.sync_all()?;
    fs::rename(&tmp, at)?;
    fs::File::open(dir)?.sync_all()?;
    Ok(version(&fs::metadata(at)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_writers_both_keep_their_work() {
        let t = tempfile::tempdir().unwrap();
        let h = Home::open(t.path().join("home"), t.path().join("versions")).unwrap();
        let v1 = h.write(1, "A", "Documents/x.txt", 0, 0o644, b"one").unwrap().unwrap();
        let v2 = h.write(1, "A", "Documents/x.txt", v1, 0o644, b"two").unwrap().unwrap();
        // Another client still has the first version.
        let other = h.write(2, "Laptop", "Documents/x.txt", v1, 0o644, b"three").unwrap().unwrap_err();
        assert!(other.starts_with("Documents/x (Laptop") && other.ends_with(".txt"));
        assert_eq!(h.read("Documents/x.txt").unwrap(), (v2, b"two".to_vec()));
        assert_eq!(h.read(&other).unwrap().1, b"three");
        assert_eq!(fs::read_dir(t.path().join("versions/Documents/x.txt")).unwrap().count(), 1);
        // One writer at a time.
        assert!(matches!(h.answer(1, "A", DocRequest::Lock { path: "Documents/x.txt".into() }), Response::Ok));
        assert!(matches!(h.write(2, "B", "Documents/x.txt", v2, 0o644, b"four"), Err(Failure::Busy(_))));
        h.left(1);
        assert!(h.write(2, "B", "Documents/x.txt", v2, 0o644, b"four").unwrap().is_ok());
        h.remove(2, "Documents").unwrap();
        assert!(h.list("Documents").is_err());
    }

    #[test]
    fn nothing_outside_can_be_reached() {
        let t = tempfile::tempdir().unwrap();
        fs::write(t.path().join("secret"), "x").unwrap();
        let h = Home::open(t.path().join("home"), t.path().join("versions")).unwrap();
        std::os::unix::fs::symlink(t.path(), h.root.join("out")).unwrap();
        std::os::unix::fs::symlink(t.path().join("secret"), h.root.join("s")).unwrap();
        for p in ["../secret", "/etc/passwd", "out/secret", "s", "Documents/../../secret", "./x"] {
            assert_eq!(h.read(p).unwrap_err(), Failure::Denied, "{p}");
        }
        assert!(h.write(1, "A", "out/new", 0, 0o644, b"x").is_err());
        assert_eq!(h.remove(1, ""), Err(Failure::Denied));
    }
}
