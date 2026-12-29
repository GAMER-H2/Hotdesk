use std::{
    collections::{BTreeMap, HashSet},
    fs,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
    sync::Mutex,
};

use anyhow::{Context, Result, ensure};
use lift::Hash;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::Cut;

/// A version of an app. Updating means switching to another one, and rolling back means switching to the last.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub app: String,
    pub name: String,
    pub summary: String,
    pub version: String,
    pub arch: String,
    pub icon: Option<Hash>,
    /// Files of the app, mounted at `/app`.
    pub manifest: Hash,
    /// Files it runs on, mounted at `/usr`.
    pub runtime: Option<Hash>,
    pub command: Vec<String>,
    pub env: Vec<(String, String)>,
    pub permissions: Permissions,
    /// Bytes of both, unpacked.
    pub size: u64,
}

/// What an app may reach beyond its own state folder and its windows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Permissions {
    pub network: bool,
    pub gpu: bool,
    pub documents: bool,
    pub devices: bool,
    pub x11: bool,
    pub audio: bool,
}

/// How releases were written before there was sound. A new one starts with a zero, which no old one does, because the
/// first byte was the length of its ID.
#[derive(Deserialize)]
struct Before {
    app: String,
    name: String,
    summary: String,
    version: String,
    arch: String,
    icon: Option<Hash>,
    manifest: Hash,
    runtime: Option<Hash>,
    command: Vec<String>,
    env: Vec<(String, String)>,
    permissions: [bool; 5],
    size: u64,
}

impl Release {
    pub fn encode(&self) -> Vec<u8> {
        [vec![0], postcard::to_stdvec(self).expect("releases always encode")].concat()
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if let Some(b) = b.strip_prefix(&[0]) {
            return postcard::from_bytes(b).context("a release is damaged");
        }
        let b: Before = postcard::from_bytes(b).context("a release is damaged")?;
        let [network, gpu, documents, devices, x11] = b.permissions;
        // It can't say whether the app may make sounds. Nearly all may.
        let permissions = Permissions { network, gpu, documents, devices, x11, audio: true };
        Ok(Self { app: b.app, name: b.name, summary: b.summary, version: b.version, arch: b.arch, icon: b.icon, manifest: b.manifest, runtime: b.runtime, command: b.command, env: b.env, permissions, size: b.size })
    }
}

/// Part of a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Piece {
    pub len: u32,
    pub hash: Hash,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Dir { mode: u32 },
    File { mode: u32, size: u64, pieces: Vec<Piece> },
    Link { to: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Relative, with `/` between the parts.
    pub path: String,
    pub kind: Kind,
}

/// A tree of files, sorted by path, so a folder comes before what is in it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: Vec<Entry>,
}

impl Manifest {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).expect("manifests always encode")
    }

    /// Refuses trees that would reach outside of the folder they are unpacked to.
    pub fn decode(b: &[u8]) -> Result<Self> {
        let m: Self = postcard::from_bytes(b).context("a manifest is damaged")?;
        let mut dirs = HashSet::from([""]);
        let mut last: Option<&str> = None;
        for e in &m.entries {
            ensure!(last.is_none_or(|l| order(l) < order(&e.path)), "a manifest is out of order");
            last = Some(&e.path);
            let plain = Path::new(&e.path).components().all(|c| matches!(c, Component::Normal(_)));
            ensure!(plain && !e.path.is_empty() && !e.path.contains("//") && !e.path.ends_with('/') && !e.path.contains('\0'), "a manifest has the path {:?}", e.path);
            // Its folder is a real one, not a link that leads elsewhere.
            ensure!(dirs.contains(e.path.rsplit_once('/').map_or("", |p| p.0)), "{} has no folder", e.path);
            match &e.kind {
                Kind::Dir { .. } => drop(dirs.insert(&e.path)),
                Kind::File { size, pieces, .. } => ensure!(pieces.iter().map(|p| p.len as u64).sum::<u64>() == *size, "{} has another size than its chunks", e.path),
                Kind::Link { .. } => {}
            }
        }
        Ok(m)
    }

    pub fn chunks(&self) -> impl Iterator<Item = &Piece> {
        self.entries.iter().flat_map(|e| if let Kind::File { pieces, .. } = &e.kind { &pieces[..] } else { &[] })
    }

    pub fn size(&self) -> u64 {
        self.chunks().map(|p| p.len as u64).sum()
    }
}

/// Orders paths part by part, so a folder and what is in it stay together.
fn order(p: &str) -> impl Ord + '_ {
    p.split('/').collect::<Vec<_>>()
}

/// What a folder looked like when it was last read, so only changed files are read again.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Index {
    files: BTreeMap<String, (Stamp, Vec<Piece>)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Stamp {
    mtime: (i64, i64),
    ctime: (i64, i64),
    size: u64,
    ino: u64,
}

impl Stamp {
    fn of(m: &fs::Metadata) -> Self {
        Self { mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()), size: m.len(), ino: m.ino() }
    }
}

/// Reads a folder. Chunks of files that changed since `old` are handed to `keep`, from several threads.
pub fn scan(root: &Path, cut: Cut, old: &Index, skip: &(dyn Fn(&str) -> bool + Sync), keep: &(dyn Fn(Hash, &[u8]) -> Result<()> + Sync)) -> Result<(Manifest, Index)> {
    let mut found = vec![];
    walk(root, "", skip, &mut found)?;
    let index = Mutex::new(Index::default());
    let entries: Vec<Entry> = found
        .into_par_iter()
        .map(|(path, m)| {
            let at = root.join(&path);
            let mode = m.mode() & 0o777;
            let kind = if m.is_dir() {
                Kind::Dir { mode }
            } else if m.is_symlink() {
                Kind::Link { to: fs::read_link(&at)?.to_string_lossy().into_owned() }
            } else {
                let known = old.files.get(&path).filter(|o| o.0 == Stamp::of(&m));
                let (stamp, pieces) = match known {
                    Some(k) => k.clone(),
                    None => {
                        // Opened first, so a file that is replaced meanwhile has the stamp of what was read.
                        let f = fs::File::open(&at).with_context(|| format!("reading {}", at.display()))?;
                        let stamp = Stamp::of(&f.metadata()?);
                        (stamp, cut.each(f, keep)?)
                    }
                };
                let size = pieces.iter().map(|p| p.len as u64).sum();
                index.lock().unwrap().files.insert(path.clone(), (stamp, pieces.clone()));
                Kind::File { mode, size, pieces }
            };
            Ok(Entry { path, kind })
        })
        .collect::<Result<_>>()?;
    Ok((Manifest { entries }, index.into_inner().unwrap()))
}

fn walk(root: &Path, dir: &str, skip: &(dyn Fn(&str) -> bool + Sync), out: &mut Vec<(String, fs::Metadata)>) -> Result<()> {
    let mut names: Vec<_> = fs::read_dir(root.join(dir))?.collect::<Result<_, _>>()?;
    names.sort_by_key(|n| n.file_name());
    for n in names {
        let Ok(name) = n.file_name().into_string() else {
            // Paths are text everywhere else too.
            continue;
        };
        let path = if dir.is_empty() { name } else { format!("{dir}/{name}") };
        if skip(&path) {
            continue;
        }
        let m = match fs::symlink_metadata(root.join(&path)) {
            Ok(m) => m,
            // Gone since the folder was read.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e.into()),
        };
        if m.is_dir() {
            out.push((path.clone(), m));
            walk(root, &path, skip, out)?;
        } else if m.is_file() || m.is_symlink() {
            out.push((path, m));
        }
    }
    Ok(())
}

/// Makes a folder look like a manifest, touching only what differs from `old`. `get` returns a chunk by its hash.
pub fn restore(root: &Path, m: &Manifest, old: &Index, get: &(dyn Fn(&Hash) -> Result<Vec<u8>> + Sync)) -> Result<Index> {
    fs::create_dir_all(root)?;
    let want: HashSet<&str> = m.entries.iter().map(|e| e.path.as_str()).collect();
    let mut have = vec![];
    walk(root, "", &|_| false, &mut have)?;
    for (p, meta) in have.iter().rev() {
        if !want.contains(p.as_str()) {
            let at = root.join(p);
            if meta.is_dir() { fs::remove_dir(at)? } else { fs::remove_file(at)? }
        }
    }
    let have: BTreeMap<&str, &fs::Metadata> = have.iter().map(|(p, m)| (p.as_str(), m)).collect();
    for e in &m.entries {
        let (at, now) = (root.join(&e.path), have.get(e.path.as_str()));
        match &e.kind {
            Kind::Dir { mode } => {
                if now.is_some_and(|m| !m.is_dir()) {
                    fs::remove_file(&at)?;
                }
                if now.is_none_or(|m| !m.is_dir()) {
                    fs::create_dir(&at)?;
                }
                fs::set_permissions(&at, PermissionsExt::from_mode(*mode | 0o700))?;
            }
            kind => {
                if now.is_some_and(|m| m.is_dir()) {
                    fs::remove_dir_all(&at)?;
                }
                if let Kind::Link { to } = kind {
                    let _ = fs::remove_file(&at);
                    std::os::unix::fs::symlink(to, &at)?;
                }
            }
        }
    }
    let index = Mutex::new(Index::default());
    m.entries.par_iter().try_for_each(|e| {
        let Kind::File { mode, pieces, .. } = &e.kind else { return Ok(()) };
        let at = root.join(&e.path);
        let known = old.files.get(&e.path).filter(|o| o.1 == *pieces && fs::symlink_metadata(&at).is_ok_and(|m| Stamp::of(&m) == o.0 && m.mode() & 0o777 == *mode));
        let stamp = match known {
            Some(k) => k.0,
            None => {
                let tmp = at.with_file_name(format!(".hotdesk-{}", Hash::of(e.path.as_bytes()).hex()));
                let _ = fs::remove_file(&tmp);
                let mut f = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
                for p in pieces {
                    std::io::Write::write_all(&mut f, &get(&p.hash)?)?;
                }
                f.set_permissions(PermissionsExt::from_mode(*mode))?;
                fs::rename(&tmp, &at)?;
                Stamp::of(&f.metadata()?)
            }
        };
        index.lock().unwrap().files.insert(e.path.clone(), (stamp, pieces.clone()));
        anyhow::Ok(())
    })?;
    Ok(index.into_inner().unwrap())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Store;

    #[test]
    fn a_chunk_that_a_power_cut_emptied_is_stored_again() {
        let t = tempfile::tempdir().unwrap();
        let store = Store::open(t.path()).unwrap();
        let (h, _) = store.put(b"data", false).unwrap();
        let s = h.hex();
        fs::write(t.path().join(&s[..2]).join(&s[2..]), b"").unwrap();
        assert!(!store.has(&h) && store.read(&h).is_err());
        assert_eq!(store.put(b"data", false).unwrap(), (h, true));
        assert_eq!(store.read(&h).unwrap(), b"data");
    }

    #[test]
    fn a_folder_survives_the_round_trip() {
        let t = tempfile::tempdir().unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        fs::create_dir_all(a.join("bin/deep")).unwrap();
        fs::write(a.join("bin/x"), vec![1; 3_000_000]).unwrap();
        fs::set_permissions(a.join("bin/x"), PermissionsExt::from_mode(0o755)).unwrap();
        fs::write(a.join("bin-x"), b"").unwrap();
        fs::write(a.join("bin/deep/y"), b"hello").unwrap();
        std::os::unix::fs::symlink("bin/x", a.join("link")).unwrap();
        let store = Store::open(&t.path().join("s")).unwrap();
        let keep = |_: Hash, d: &[u8]| store.put(d, false).map(drop);
        let get = |h: &Hash| store.read(h);
        let (m, i) = scan(&a, Cut::default(), &Index::default(), &|_| false, &keep).unwrap();
        let m2 = Manifest::decode(&m.encode()).unwrap();
        assert_eq!(m, m2);
        let ib = restore(&b, &m, &Index::default(), &get).unwrap();
        assert_eq!(scan(&b, Cut::default(), &Index::default(), &|_| false, &keep).unwrap().0, m);
        // An unchanged folder isn't read again.
        let never = |_: Hash, _: &[u8]| -> Result<()> { panic!("read a file that didn't change") };
        assert_eq!(scan(&a, Cut::default(), &i, &|_| false, &never).unwrap().0, m);

        fs::remove_dir_all(a.join("bin/deep")).unwrap();
        fs::write(a.join("bin/deep"), b"now a file").unwrap();
        fs::remove_file(a.join("link")).unwrap();
        fs::create_dir(a.join("link")).unwrap();
        let (m, _) = scan(&a, Cut::default(), &i, &|_| false, &keep).unwrap();
        restore(&b, &m, &ib, &get).unwrap();
        assert_eq!(scan(&b, Cut::default(), &Index::default(), &|_| false, &keep).unwrap().0, m);
    }

    #[test]
    fn manifests_cannot_reach_outside() {
        let dir = |p: &str| Entry { path: p.into(), kind: Kind::Dir { mode: 0o755 } };
        let link = |p: &str| Entry { path: p.into(), kind: Kind::Link { to: "/etc".into() } };
        let bad = [vec![dir("..")], vec![dir("/etc")], vec![dir("a/../b")], vec![link("a"), dir("a/b")], vec![dir("a/b")], vec![dir("b"), dir("a")], vec![dir("a"), dir("a")], vec![dir("")]];
        for entries in bad {
            let m = Manifest { entries };
            assert!(Manifest::decode(&m.encode()).is_err(), "{m:?}");
        }
        assert!(Manifest::decode(&Manifest { entries: vec![dir("a"), dir("a/b"), dir("a-b"), link("c")] }.encode()).is_ok());
    }

    #[test]
    fn an_insertion_changes_few_chunks() {
        let mut x = 1u64;
        let mut data: Vec<u8> = (0..20_000_000).map(|_| { x = x.wrapping_mul(6364136223846793005).wrapping_add(1); (x >> 40) as u8 }).collect();
        let cut = |d: &[u8]| Cut::default().each(d, |_, _| Ok(())).unwrap();
        let a = cut(&data);
        data.splice(5_000_000..5_000_000, *b"inserted");
        let b = cut(&data);
        let old: HashSet<_> = a.iter().map(|p| p.hash).collect();
        assert!(b.iter().filter(|p| !old.contains(&p.hash)).count() <= 3);
    }

    #[test]
    fn releases_from_before_sound() {
        let h = Hash::of(b"x");
        let old = (("org.x.Y", "Y", "", "1", "x86_64"), (None::<Hash>, h, Some(h)), (vec!["y"], Vec::<(String, String)>::new()), [true, true, false, false, true], 300u64);
        let r = Release::decode(&postcard::to_stdvec(&old).unwrap()).unwrap();
        assert_eq!((r.app.as_str(), r.size, r.permissions.x11, r.permissions.devices, r.permissions.audio), ("org.x.Y", 300, true, false, true));
        let quiet = Release { permissions: Permissions { audio: false, ..r.permissions }, ..r };
        assert_eq!(Release::decode(&quiet.encode()).unwrap(), quiet);
    }
}
