//! The files of this system, as PCs see them. Apps run there with exactly what is installed here.
//!
//! Contents are sent straight from the files, cut into chunks whose hashes are known. For that, each file gets a second
//! name in a folder that only root can enter. If a package is updated or removed while an app of it runs somewhere, the
//! old contents are still there under that name, until no PC needs them any more.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    os::unix::fs::{FileExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use hotdesk_store::{Cut, Entry, Kind, Manifest, Piece, order};
use lift::{Hash, Moment};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

/// Where programs are, and what they read. The last one saves apps from looking through all fonts.
const ROOTS: [&str; 4] = ["/usr", "/etc", "/opt", "/var/cache/fontconfig"];
/// Only for people, and nobody reads it on a PC.
const SKIP: [&str; 4] = ["usr/share/doc", "usr/share/man", "usr/share/info", "usr/share/gtk-doc"];
/// The folder with the second names, in each root.
const KEPT: &str = ".hotdesk";
/// There while `pacman` changes something.
const BUSY: &str = "/var/lib/pacman/db.lck";
/// Most chunks that are remembered of what an app reads.
const TRACE: usize = 40_000;

/// A file changed if any of this did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Stamp {
    mtime: Moment,
    ctime: Moment,
    size: u64,
    ino: u64,
}

impl Stamp {
    fn of(m: &fs::Metadata) -> Self {
        Self { mtime: Moment(m.mtime(), m.mtime_nsec() as u32), ctime: Moment(m.ctime(), m.ctime_nsec() as u32), size: m.len(), ino: m.ino() }
    }
}

/// The system at one time.
#[derive(Default, Serialize, Deserialize)]
struct Version {
    manifest: Manifest,
    /// For each file of it, by its place in the list.
    stamps: HashMap<u32, Stamp>,
}

/// Where a chunk can be read.
struct Spot {
    path: Arc<str>,
    ino: u64,
    at: u64,
    len: u32,
    /// Which part of the file this is.
    piece: u32,
}

#[derive(Default)]
struct State {
    current: Option<Hash>,
    /// Those that are in use somewhere, and the current one.
    versions: HashMap<Hash, Arc<Version>>,
    chunks: HashMap<Hash, Spot>,
}

pub struct System {
    /// Where to remember all this.
    dir: PathBuf,
    /// The folder that holds the roots.
    top: PathBuf,
    state: RwLock<State>,
    /// Held by whoever looks for changes.
    looking: Mutex<()>,
}

/// Whether something is being installed or removed right now.
pub fn busy() -> bool {
    Path::new(BUSY).exists()
}

fn kept(top: &Path, path: &str, ino: u64) -> Option<PathBuf> {
    let root = ROOTS.iter().find(|r| Path::new(path).starts_with(&r[1..]))?;
    Some(top.join(&root[1..]).join(KEPT).join(format!("{ino:x}")))
}

impl System {
    pub fn open(dir: PathBuf, top: &Path) -> Result<Self> {
        fs::create_dir_all(dir.join("read"))?;
        let mut s = State::default();
        for f in fs::read_dir(&dir)?.flatten() {
            let name = f.file_name().to_string_lossy().into_owned();
            let Some(h) = name.strip_suffix(".files").and_then(Hash::parse) else { continue };
            match fs::read(f.path()).map_err(anyhow::Error::from).and_then(|b| Ok(postcard::from_bytes(&b)?)) {
                Ok(v) => drop(s.versions.insert(h, Arc::new(v))),
                // It is only a memory of what is there anyway.
                Err(e) => tracing::warn!("{name}: {e:#}"),
            }
        }
        s.current = fs::read_to_string(dir.join("current")).ok().and_then(|t| Hash::parse(t.trim())).filter(|h| s.versions.contains_key(h));
        s.index();
        Ok(Self { dir, top: top.into(), state: RwLock::new(s), looking: Mutex::default() })
    }

    /// The system as it is now. The first time takes a while, because every file is read.
    pub fn now(&self) -> Result<Hash> {
        let _turn = self.looking.lock().unwrap();
        let old = {
            let s = self.state.read().unwrap();
            s.current.map(|h| (h, s.versions[&h].clone()))
        };
        // Half an update is no state to start an app from, and the one before is still complete.
        if let Some((h, _)) = &old
            && self.top.join(&BUSY[1..]).exists()
        {
            return Ok(*h);
        }
        let begun = Instant::now();
        let (v, bytes) = self.look(old.as_ref().map(|o| &*o.1))?;
        if let Some((h, o)) = &old
            && o.manifest == v.manifest
            && o.stamps == v.stamps
        {
            return Ok(*h);
        }
        let blob = v.manifest.encode()?;
        let hash = Hash::of(&blob);
        let write = |name: &str, b: &[u8]| {
            let tmp = self.dir.join("tmp");
            fs::write(&tmp, b)?;
            fs::rename(tmp, self.dir.join(name))
        };
        write(&format!("{}.blob", hash.hex()), &blob)?;
        write(&format!("{}.files", hash.hex()), &postcard::to_stdvec(&v)?)?;
        write("current", hash.hex().as_bytes())?;
        tracing::info!("the system has {} files, and {} MB of them were read in {:?}", v.stamps.len(), bytes / 1_000_000, begun.elapsed());
        let mut s = self.state.write().unwrap();
        s.versions.insert(hash, Arc::new(v));
        s.current = Some(hash);
        s.index();
        Ok(hash)
    }

    /// Lists every file, and reads those that changed since. Returns also how many bytes were read.
    fn look(&self, old: Option<&Version>) -> Result<(Version, u64)> {
        let known: HashMap<&str, (&Stamp, &[Piece])> = old
            .iter()
            .flat_map(|o| o.stamps.iter().map(|(i, s)| (&o.manifest.entries[*i as usize], s)))
            .filter_map(|(e, s)| if let Kind::File { pieces, .. } = &e.kind { Some((e.path.as_str(), (s, &pieces[..]))) } else { None })
            .collect();
        let mut found = vec![];
        for r in ROOTS {
            let at = self.top.join(&r[1..]);
            if !at.is_dir() {
                continue;
            }
            // The folders above it, which nothing else brings along.
            let parts: Vec<&str> = r[1..].split('/').collect();
            for n in 1..parts.len() {
                let p = parts[..n].join("/");
                let m = fs::symlink_metadata(self.top.join(&p))?;
                found.push((p, m));
            }
            // In a container without volumes a second name would copy the whole file.
            let layered = rustix::fs::statfs(&at)?.f_type == 0x794c_7630;
            let keep = at.join(KEPT);
            if !layered && !keep.exists() {
                let made = fs::create_dir(&keep).and_then(|_| fs::set_permissions(&keep, PermissionsExt::from_mode(0o700)));
                if let Err(e) = made {
                    tracing::warn!("{}: {e}. If something there changes, apps that run on PCs may need a restart", keep.display());
                }
            }
            // After that folder was made, which changes this one.
            found.push((r[1..].to_string(), fs::symlink_metadata(&at)?));
            found.extend(self.walk(&r[1..]));
        }
        found.sort_by(|a, b| order(&a.0, &b.0));
        found.dedup_by(|a, b| a.0 == b.0);
        let read = std::sync::atomic::AtomicU64::new(0);
        let all: Vec<Option<(Entry, Option<Stamp>)>> = found
            .into_par_iter()
            .map(|(path, m)| {
                let at = self.top.join(&path);
                let mode = m.mode() & 0o777;
                let (kind, stamp) = if m.is_dir() {
                    (Kind::Dir { mode }, None)
                } else if m.is_symlink() {
                    (Kind::Link { to: fs::read_link(&at).ok()?.into_os_string().into_string().ok()? }, None)
                } else if let Some((s, p)) = known.get(path.as_str()).filter(|k| *k.0 == Stamp::of(&m)) {
                    (Kind::File { mode, size: s.size, pieces: p.to_vec() }, Some(**s))
                } else {
                    if let Some(k) = kept(&self.top, &path, m.ino()).filter(|k| k.parent().is_some_and(Path::exists)) {
                        let _ = fs::hard_link(&at, k);
                    }
                    // Opened after that, which counts as a change too.
                    let f = File::open(&at).ok()?;
                    let stamp = Stamp::of(&f.metadata().ok()?);
                    let pieces = Cut::default().pieces(&f).ok()?;
                    let size = pieces.iter().map(|p| p.len as u64).sum();
                    read.fetch_add(size, std::sync::atomic::Ordering::Relaxed);
                    (Kind::File { mode, size, pieces }, Some(stamp))
                };
                let time = Moment(m.mtime(), m.mtime_nsec() as u32);
                Some((Entry { path, time, kind }, stamp))
            })
            .collect();
        let mut v = Version::default();
        for (e, s) in all.into_iter().flatten() {
            if let Some(s) = s {
                v.stamps.insert(v.manifest.entries.len() as u32, s);
            }
            v.manifest.entries.push(e);
        }
        ensure!(!v.stamps.is_empty(), "there are no programs in {}", self.top.display());
        Ok((v, read.into_inner()))
    }

    /// Everything below a folder that every user may read, because every PC may.
    fn walk(&self, dir: &str) -> Vec<(String, fs::Metadata)> {
        let Ok(names) = fs::read_dir(self.top.join(dir)) else { return vec![] };
        let one = |e: fs::DirEntry| {
            let Ok(name) = e.file_name().into_string() else { return vec![] };
            let path = format!("{dir}/{name}");
            let Ok(m) = e.metadata() else { return vec![] };
            if name == KEPT || SKIP.contains(&path.as_str()) {
                return vec![];
            }
            if m.is_dir() && m.mode() & 0o005 == 0o005 {
                let mut v = self.walk(&path);
                v.push((path, m));
                v
            } else if m.is_symlink() || m.is_file() && m.mode() & 0o004 != 0 {
                vec![(path, m)]
            } else {
                vec![]
            }
        };
        names.flatten().collect::<Vec<_>>().into_par_iter().flat_map_iter(one).collect()
    }

    /// A list of files, as it was given out.
    pub fn list(&self, h: &Hash) -> Option<Vec<u8>> {
        self.state.read().unwrap().versions.contains_key(h).then(|| fs::read(self.dir.join(format!("{}.blob", h.hex()))).ok())?
    }

    /// The file that a chunk is a part of.
    pub fn name(&self, h: &Hash) -> Option<String> {
        self.state.read().unwrap().chunks.get(h).map(|c| format!("/{}", c.path))
    }

    pub fn chunk(&self, h: &Hash) -> Option<Vec<u8>> {
        let (path, ino, at, len) = {
            let s = self.state.read().unwrap();
            let c = s.chunks.get(h)?;
            (c.path.clone(), c.ino, c.at, c.len)
        };
        let read = |p: &Path| {
            let mut b = vec![0; len as usize];
            File::open(p).ok()?.read_exact_at(&mut b, at).ok()?;
            // Someone may have written into the file since.
            (Hash::of(&b) == *h).then_some(b)
        };
        kept(&self.top, &path, ino).and_then(|p| read(&p)).or_else(|| read(&self.top.join(&*path)))
    }

    /// Forgets what the system was like before, except for what is in use.
    pub fn prune(&self, used: &HashSet<Hash>) -> Result<()> {
        if self.state.read().unwrap().versions.len() < 2 {
            return Ok(());
        }
        // Whoever looks makes new names, which belong to no version yet.
        let _turn = self.looking.lock().unwrap();
        let mut s = self.state.write().unwrap();
        let gone: Vec<Hash> = s.versions.keys().filter(|h| !used.contains(h) && s.current != Some(**h)).copied().collect();
        if gone.is_empty() {
            return Ok(());
        }
        for h in gone {
            s.versions.remove(&h);
            for e in ["files", "blob"] {
                let _ = fs::remove_file(self.dir.join(format!("{}.{e}", h.hex())));
            }
        }
        s.index();
        let live: HashSet<u64> = s.versions.values().flat_map(|v| v.stamps.values().map(|s| s.ino)).collect();
        for r in ROOTS {
            for f in fs::read_dir(self.top.join(&r[1..]).join(KEPT)).into_iter().flatten().flatten() {
                if f.file_name().to_str().and_then(|n| u64::from_str_radix(n, 16).ok()).is_some_and(|n| !live.contains(&n)) {
                    fs::remove_file(f.path()).context("an old file")?;
                }
            }
        }
        Ok(())
    }

    // ---- What apps read -----------------------------------------------------------------------------------------------

    fn trace_path(&self, app: &str) -> PathBuf {
        self.dir.join("read").join(Hash::of(app.as_bytes()).hex())
    }

    /// Parts of files by name, because their contents change with updates.
    fn parts(&self, app: &str) -> Vec<(String, u32)> {
        fs::read(self.trace_path(app)).ok().and_then(|b| postcard::from_bytes(&b).ok()).unwrap_or_default()
    }

    pub fn trace(&self, app: &str) -> Vec<Hash> {
        let parts = self.parts(app);
        let s = self.state.read().unwrap();
        let Some(m) = s.current.map(|h| &s.versions[&h].manifest) else { return vec![] };
        let piece = |(path, n): &(String, u32)| {
            let i = m.entries.binary_search_by(|e| order(&e.path, path)).ok()?;
            if let Kind::File { pieces, .. } = &m.entries[i].kind { Some(pieces.get(*n as usize)?.hash) } else { None }
        };
        parts.iter().filter_map(piece).collect()
    }

    /// Adds what a run has read to what is known.
    pub fn put_trace(&self, app: &str, chunks: &[Hash]) -> Result<()> {
        let mut all = self.parts(app);
        let mut seen: HashSet<(String, u32)> = all.iter().cloned().collect();
        let before = all.len();
        {
            let s = self.state.read().unwrap();
            for c in chunks.iter().filter_map(|h| s.chunks.get(h)) {
                let part = (c.path.to_string(), c.piece);
                if seen.insert(part.clone()) {
                    all.push(part);
                }
            }
        }
        if all.len() > before {
            // What was there first is what a start needs.
            all.truncate(TRACE);
            fs::write(self.trace_path(app), postcard::to_stdvec(&all)?)?;
        }
        Ok(())
    }
}

impl State {
    fn index(&mut self) {
        self.chunks.clear();
        // The current one last, so its files win.
        let mut all: Vec<_> = self.versions.iter().collect();
        all.sort_by_key(|v| Some(*v.0) == self.current);
        for (_, v) in all {
            for (i, s) in &v.stamps {
                let e = &v.manifest.entries[*i as usize];
                let Kind::File { pieces, .. } = &e.kind else { continue };
                let path: Arc<str> = e.path.as_str().into();
                let mut at = 0;
                for (n, p) in pieces.iter().enumerate() {
                    self.chunks.insert(p.hash, Spot { path: path.clone(), ino: s.ino, at, len: p.len, piece: n as u32 });
                    at += p.len as u64;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_update_leaves_running_apps_alone() {
        let t = tempfile::tempdir().unwrap();
        let top = t.path().join("top");
        let write = |p: &str, d: &[u8], mode| {
            let at = top.join(p);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            fs::write(top.join("new"), d).unwrap();
            fs::set_permissions(top.join("new"), PermissionsExt::from_mode(mode)).unwrap();
            fs::rename(top.join("new"), at).unwrap();
        };
        let big: Vec<u8> = (0..3_000_000u32).flat_map(|n| (n.wrapping_mul(2654435761) >> 7).to_le_bytes()).collect();
        write("usr/bin/app", &big, 0o755);
        write("usr/share/doc/app", b"nobody reads this", 0o644);
        write("etc/shadow", b"secret", 0o600);
        write("etc/app.conf", b"one", 0o644);
        let open = || System::open(t.path().join("data"), &top).unwrap();
        let s = open();
        let one = s.now().unwrap();
        assert_eq!(s.now().unwrap(), one, "nothing has changed");
        let m = Manifest::decode(&s.list(&one).unwrap()).unwrap();
        assert_eq!(m.entries.iter().map(|e| e.path.as_str()).collect::<Vec<_>>(), ["etc", "etc/app.conf", "usr", "usr/bin", "usr/bin/app", "usr/share"]);
        let pieces = |m: &Manifest, p: &str| m.entries.iter().find(|e| e.path == p).and_then(|e| if let Kind::File { pieces, .. } = &e.kind { Some(pieces.clone()) } else { None }).unwrap();
        let old = pieces(&m, "usr/bin/app");
        assert!(old.len() > 5);
        s.put_trace("app", &[old[3].hash, old[1].hash]).unwrap();

        // An update is under way, then done.
        fs::create_dir_all(top.join("var/lib/pacman")).unwrap();
        fs::write(top.join(&BUSY[1..]), "").unwrap();
        write("usr/bin/app", &[&big[..], b"newer"].concat(), 0o755);
        fs::remove_file(top.join("etc/app.conf")).unwrap();
        assert_eq!(s.now().unwrap(), one);
        fs::remove_file(top.join(&BUSY[1..])).unwrap();
        let two = s.now().unwrap();
        assert_ne!(one, two);
        let all = |s: &System, p: &[Piece]| p.iter().map(|p| s.chunk(&p.hash).map(|d| d.len())).sum::<Option<usize>>();
        let conf = pieces(&m, "etc/app.conf");
        // What was read is known by name, so it helps the new version as well.
        assert_eq!(s.trace("app").len(), 2);
        let s = open();
        assert_eq!(all(&s, &old), Some(big.len()), "also after a restart");
        assert_eq!(s.chunk(&conf[0].hash).unwrap(), b"one");
        s.prune(&HashSet::from([one])).unwrap();
        assert!(s.chunk(&conf[0].hash).is_some() && s.list(&one).is_some());
        s.prune(&HashSet::new()).unwrap();
        assert!(s.chunk(&conf[0].hash).is_none() && all(&s, &old).is_none() && s.list(&one).is_none());
        let m = Manifest::decode(&s.list(&two).unwrap()).unwrap();
        assert_eq!(all(&s, &pieces(&m, "usr/bin/app")), Some(big.len() + 5));
        assert_eq!(fs::read_dir(top.join("usr").join(KEPT)).unwrap().count(), 1);
        assert_eq!(s.now().unwrap(), two, "taking away old names is no change");
    }
}
