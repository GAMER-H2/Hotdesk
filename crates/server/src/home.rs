//! Files, as the apps of the server itself see them: everything here, with the rights of the login that opened the app.

use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};

use lift::Login;

use crate::logins::As;

/// Largest text that is saved.
const MAX: usize = 60 << 20;

pub struct Home {
    pub login: Login,
}

/// A line of a list.
pub struct Item {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: i64,
}

/// Why something didn't work, in words.
type Res<T> = Result<T, String>;

fn say(e: std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => "not found".into(),
        std::io::ErrorKind::AlreadyExists => "exists already".into(),
        std::io::ErrorKind::DirectoryNotEmpty => "not empty".into(),
        std::io::ErrorKind::PermissionDenied => "this login may not do that".into(),
        std::io::ErrorKind::CrossesDevices => "it is on another drive than the trash. Delete it in a terminal".into(),
        _ => e.to_string(),
    }
}

/// Changes whenever the contents do. Never 0, which means a new file.
fn version(m: &fs::Metadata) -> u64 {
    let all: Vec<u8> = [m.mtime(), m.mtime_nsec(), m.len() as i64, m.ino() as i64].iter().flat_map(|n| n.to_le_bytes()).collect();
    u64::from_le_bytes(lift::Hash::of(&all).0[..8].try_into().unwrap()) | 1
}

/// The first name like this that is free.
fn free(mut name: impl FnMut(usize) -> PathBuf) -> PathBuf {
    (1..).map(&mut name).find(|p| fs::symlink_metadata(p).is_err()).unwrap()
}

impl Home {
    pub fn root(&self) -> &Path {
        Path::new(&self.login.home)
    }

    fn trash(&self) -> PathBuf {
        self.root().join(".local/share/Trash")
    }

    pub fn list(&self, p: &Path) -> Res<Vec<Item>> {
        let _them = As::new(&self.login);
        let item = |e: fs::DirEntry| {
            // Links that lead nowhere are files too.
            let m = fs::metadata(e.path()).or_else(|_| e.metadata()).ok()?;
            Some(Item { name: e.file_name().into_string().ok()?, dir: m.is_dir(), size: m.len(), modified: m.mtime() })
        };
        let mut v: Vec<_> = fs::read_dir(p).map_err(say)?.flatten().filter_map(item).collect();
        v.sort_by_cached_key(|s| (!s.dir, s.name.to_lowercase()));
        Ok(v)
    }

    pub fn is_dir(&self, p: &Path) -> bool {
        let _them = As::new(&self.login);
        p.is_dir()
    }

    pub fn exists(&self, p: &Path) -> bool {
        let _them = As::new(&self.login);
        fs::symlink_metadata(p).is_ok()
    }

    /// Contents, and their version.
    pub fn read(&self, p: &Path) -> Res<(u64, Vec<u8>)> {
        let _them = As::new(&self.login);
        // Read again if it changed on the way.
        for _ in 0..5 {
            let m = fs::metadata(p).map_err(say)?;
            if !m.is_file() || m.len() > MAX as u64 {
                return Err(if m.is_file() { "it is too large" } else { "it is no file" }.into());
            }
            let data = fs::read(p).map_err(say)?;
            if version(&fs::metadata(p).map_err(say)?) == version(&m) {
                return Ok((version(&m), data));
            }
        }
        Err("it keeps changing".into())
    }

    /// Replaces a file. If it isn't the version the change was made from, both are kept, and the path of the new one is
    /// returned.
    pub fn write(&self, p: &Path, base: u64, data: &[u8]) -> Res<Result<u64, PathBuf>> {
        let _them = As::new(&self.login);
        // Goes to where a link leads.
        let at = fs::canonicalize(p).unwrap_or(p.into());
        let now = fs::metadata(&at).ok();
        match &now {
            Some(m) if version(m) != base => {
                let (stem, ext) = (p.file_stem().unwrap_or_default().to_string_lossy(), p.extension().map_or(String::new(), |e| format!(".{}", e.to_string_lossy())));
                let time = chrono::Local::now().format("%Y-%m-%d %H.%M.%S");
                let to = free(|n| p.with_file_name(if n == 1 { format!("{stem} ({time}){ext}") } else { format!("{stem} ({time}, {n}){ext}") }));
                self.put(&to, None, data).map_err(say)?;
                Ok(Err(to))
            }
            m => self.put(&at, m.as_ref(), data).map(Ok).map_err(say),
        }
    }

    /// Writes a file so that after a power cut either the old or the new one is there, whole.
    fn put(&self, at: &Path, old: Option<&fs::Metadata>, data: &[u8]) -> std::io::Result<u64> {
        let tmp = at.with_file_name(format!(".hotdesk-{}-{:?}", std::process::id(), std::thread::current().id()));
        let mode = old.map_or(0o644, |m| m.mode() & 0o777);
        let whole = || {
            let mut f = fs::File::options().write(true).create_new(true).mode(0o600).open(&tmp)?;
            f.write_all(data)?;
            f.set_permissions(PermissionsExt::from_mode(mode))?;
            f.sync_all()?;
            fs::rename(&tmp, at)
        };
        // A file of someone else stays theirs.
        if old.is_some_and(|m| m.uid() != self.login.uid) || whole().is_err() {
            let _ = fs::remove_file(&tmp);
            let mut f = fs::File::options().write(true).create(true).truncate(true).open(at)?;
            f.write_all(data)?;
            f.sync_all()?;
        }
        Ok(version(&fs::metadata(at)?))
    }

    /// Moves something to the trash, or deletes it if it is there already.
    pub fn remove(&self, p: &Path) -> Res<()> {
        let _them = As::new(&self.login);
        let trash = self.trash();
        if p.starts_with(&trash) {
            return if fs::symlink_metadata(p).map_err(say)?.is_dir() { fs::remove_dir_all(p) } else { fs::remove_file(p) }.map_err(say);
        }
        if p == Path::new("/") || self.root().starts_with(p) {
            return Err("this folder is needed".into());
        }
        // As every other program does it, see the trash specification of freedesktop.org.
        let (files, info) = (trash.join("files"), trash.join("info"));
        for d in [&files, &info] {
            fs::create_dir_all(d).map_err(say)?;
        }
        let name = p.file_name().ok_or("this folder is needed")?.to_string_lossy().into_owned();
        let to = free(|n| files.join(if n == 1 { name.clone() } else { format!("{name}.{n}") }));
        let safe = |b: u8| b.is_ascii_alphanumeric() || b"/._-~".contains(&b);
        let path: String = p.as_os_str().as_encoded_bytes().iter().map(|b| if safe(*b) { (*b as char).to_string() } else { format!("%{b:02X}") }).collect();
        let about = info.join(format!("{}.trashinfo", to.file_name().unwrap().to_string_lossy()));
        fs::write(&about, format!("[Trash Info]\nPath={path}\nDeletionDate={}\n", chrono::Local::now().format("%Y-%m-%dT%H:%M:%S"))).map_err(say)?;
        fs::rename(p, to).map_err(|e| {
            let _ = fs::remove_file(&about);
            say(e)
        })
    }

    pub fn rename(&self, from: &Path, to: &Path) -> Res<()> {
        if self.exists(to) {
            return Err("exists already".into());
        }
        let _them = As::new(&self.login);
        fs::rename(from, to).map_err(say)
    }

    pub fn make_dir(&self, p: &Path) -> Res<()> {
        let _them = As::new(&self.login);
        fs::create_dir(p).map_err(say)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(at: &Path) -> Home {
        Home { login: Login { name: "kim".into(), uid: rustix::process::getuid().as_raw(), gid: rustix::process::getgid().as_raw(), home: at.to_str().unwrap().into(), shell: String::new() } }
    }

    #[test]
    fn two_writers_both_keep_their_work() {
        let t = tempfile::tempdir().unwrap();
        let (h, at) = (home(t.path()), t.path().join("x.txt"));
        let v1 = h.write(&at, 0, b"one").unwrap().unwrap();
        let v2 = h.write(&at, v1, b"two").unwrap().unwrap();
        // Another program still has the first version.
        let other = h.write(&at, v1, b"three").unwrap().unwrap_err();
        let name = other.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("x (") && name.ends_with(").txt"));
        assert_eq!((h.read(&at).unwrap(), h.read(&other).unwrap().1), ((v2, b"two".to_vec()), b"three".to_vec()));
    }

    #[test]
    fn the_trash_keeps_everything_once() {
        let t = tempfile::tempdir().unwrap();
        let h = home(t.path());
        for n in ["one", "two"] {
            h.write(&t.path().join("a b.txt"), 0, n.as_bytes()).unwrap().unwrap();
            h.remove(&t.path().join("a b.txt")).unwrap();
        }
        let files = t.path().join(".local/share/Trash/files");
        assert_eq!(h.list(&files).unwrap().len(), 2);
        assert_eq!(fs::read(files.join("a b.txt.2")).unwrap(), b"two");
        let about = fs::read_to_string(t.path().join(".local/share/Trash/info/a b.txt.trashinfo")).unwrap();
        assert!(about.contains("/a%20b.txt\n"), "{about}");
        h.remove(&files.join("a b.txt")).unwrap();
        assert_eq!(h.list(&files).unwrap().len(), 1);
        assert!(h.remove(t.path()).is_err() && h.remove(Path::new("/")).is_err());
    }
}
