//! State folders of apps: one lease each, and a history of versions. A commit is on disk before it is answered.

use std::{
    collections::{BTreeMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::Mutex,
};

use anyhow::Result;
use hotdesk_store::{Manifest, Store};
use lift::{ClientId, Failure, Hash, LeaseId, RunId};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

/// How long the lease of a client that vanished is kept for it, in seconds.
pub const GRACE: i64 = 600;
/// Versions kept of each folder.
const KEEP: usize = 30;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Lease {
    id: LeaseId,
    client: ClientId,
    run: RunId,
    /// Set while its client is away.
    ends: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Version {
    pub version: u64,
    #[serde(with = "hex")]
    pub manifest: Hash,
    pub time: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Folder {
    versions: Vec<Version>,
    lease: Option<Lease>,
    /// Changes that came too late, beside the version that won.
    kept: Vec<Version>,
}

impl Folder {
    fn version(&self) -> u64 {
        self.versions.last().map_or(0, |v| v.version)
    }

    fn push(&mut self, manifest: Hash) -> u64 {
        let version = self.version() + 1;
        self.versions.push(Version { version, manifest, time: now() });
        if self.versions.len() > KEEP {
            // Thins out the older half, so there is something from today and from last week.
            let n = (version as usize) % (KEEP / 2);
            self.versions.remove(n);
        }
        version
    }
}

mod hex {
    use lift::Hash;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(h: &Hash, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&h.hex())
    }

    pub fn deserialize<'d, D: Deserializer<'d>>(d: D) -> Result<Hash, D::Error> {
        Hash::parse(&String::deserialize(d)?).ok_or_else(|| D::Error::custom("not a hash"))
    }
}

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// Reads a JSON file, or starts with the default. A damaged file is an error, because starting over would lose data.
pub fn load<T: DeserializeOwned + Default>(p: &Path) -> Result<T> {
    match std::fs::read(p) {
        Ok(b) => serde_json::from_slice(&b).map_err(|e| anyhow::anyhow!("{} is damaged: {e}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e.into()),
    }
}

/// Replaces a JSON file so that a power cut leaves either the old or the new one.
pub fn store(p: &Path, v: &impl Serialize) -> Result<()> {
    let tmp = p.with_extension("tmp");
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec_pretty(v)?)?;
    f.sync_all()?;
    std::fs::rename(&tmp, p)?;
    std::fs::File::open(p.parent().unwrap())?.sync_all()?;
    Ok(())
}

pub struct States {
    path: PathBuf,
    all: Mutex<BTreeMap<String, Folder>>,
}

pub enum Leftover {
    /// Nobody had touched the folder since, so the changes simply went in.
    Merged(u64),
    /// There were newer changes. These are kept beside them.
    Kept,
}

impl States {
    pub fn open(path: PathBuf) -> Result<Self> {
        let mut all: BTreeMap<String, Folder> = load(&path)?;
        // Everyone is away after a restart, and gets the usual time to come back.
        for l in all.values_mut().filter_map(|f| f.lease.as_mut()) {
            l.ends.get_or_insert(now() + GRACE);
        }
        Ok(Self { path, all: Mutex::new(all) })
    }

    fn save(&self, all: &BTreeMap<String, Folder>) -> Result<(), Failure> {
        store(&self.path, all).map_err(|e| Failure::Other(format!("saving failed: {e:#}")))
    }

    pub fn lease(&self, client: ClientId, name: impl Fn(ClientId) -> String, app: &str, run: RunId) -> Result<(LeaseId, u64, Option<Hash>), Failure> {
        let mut all = self.all.lock().unwrap();
        let next = all.values().filter_map(|f| f.lease.as_ref()).map(|l| l.id).max().unwrap_or(0).max(now() as u64 * 1000) + 1;
        let f = all.entry(app.into()).or_default();
        if let Some(l) = &f.lease
            && l.client != client
            && l.ends.is_none_or(|t| t > now())
        {
            return Err(Failure::Busy(name(l.client)));
        }
        f.lease = Some(Lease { id: next, client, run, ends: None });
        let r = (next, f.version(), f.versions.last().map(|v| v.manifest));
        self.save(&all)?;
        Ok(r)
    }

    /// Saves a version. Asking again with the same data gets the same answer, in case the first one was lost.
    pub fn commit(&self, store: &Store, client: ClientId, lease: LeaseId, base: u64, manifest: &[u8], release: bool) -> Result<u64, Failure> {
        let mut all = self.all.lock().unwrap();
        let hash = keep(store, manifest)?;
        let Some(f) = all.values_mut().find(|f| f.lease.as_ref().is_some_and(|l| l.id == lease && l.client == client)) else {
            // The answer to a release may have been lost, and then the lease is gone but all is well.
            let done = all.values().find_map(|f| f.versions.last().filter(|v| release && v.manifest == hash && (v.version == base || v.version == base + 1)));
            return done.map(|v| v.version).ok_or(Failure::LeaseEnded);
        };
        let version = match f.versions.last() {
            Some(v) if v.manifest == hash && (v.version == base || v.version == base + 1) => v.version,
            _ if f.version() == base => f.push(hash),
            _ => return Err(Failure::LeaseEnded),
        };
        if release {
            f.lease = None;
        }
        self.save(&all)?;
        Ok(version)
    }

    pub fn leftover(&self, store: &Store, client: ClientId, app: &str, base: u64, manifest: &[u8]) -> Result<Leftover, Failure> {
        let mut all = self.all.lock().unwrap();
        let hash = keep(store, manifest)?;
        let f = all.entry(app.into()).or_default();
        let taken = f.lease.as_ref().is_some_and(|l| l.client != client);
        if !taken {
            // Whatever run that was, it is over.
            f.lease = None;
        }
        let r = if f.versions.last().is_some_and(|v| v.manifest == hash) {
            Leftover::Merged(f.version())
        } else if !taken && f.version() == base {
            Leftover::Merged(f.push(hash))
        } else {
            if !f.kept.iter().any(|k| k.manifest == hash) {
                f.kept.push(Version { version: base, manifest: hash, time: now() });
            }
            Leftover::Kept
        };
        self.save(&all)?;
        Ok(r)
    }

    /// Whether this run may go on after its client was away.
    pub fn holds(&self, client: ClientId, lease: LeaseId, run: RunId) -> bool {
        self.all.lock().unwrap().values().any(|f| f.lease.as_ref().is_some_and(|l| (l.id, l.client, l.run) == (lease, client, run)))
    }

    /// A client went away, or came back.
    pub fn presence(&self, client: ClientId, here: bool) {
        let mut all = self.all.lock().unwrap();
        for l in all.values_mut().filter_map(|f| f.lease.as_mut()).filter(|l| l.client == client) {
            l.ends = (!here).then_some(now() + GRACE);
        }
        let _ = self.save(&all);
    }

    /// A client was removed, and holds nothing any more.
    pub fn forget(&self, client: ClientId) -> Result<(), Failure> {
        let mut all = self.all.lock().unwrap();
        all.values_mut().for_each(|f| drop(f.lease.take_if(|l| l.client == client)));
        self.save(&all)
    }

    /// A client is back. Runs it no longer has lose their lease soon, but not before it had time to send what they left.
    pub fn settle(&self, client: ClientId, running: &[RunId]) {
        let mut all = self.all.lock().unwrap();
        for l in all.values_mut().filter_map(|f| f.lease.as_mut()).filter(|l| l.client == client) {
            l.ends = (!running.contains(&l.run)).then_some(now() + 60);
        }
        let _ = self.save(&all);
    }

    /// Goes back to an older version, or to changes that were kept, by making it the newest.
    pub fn restore(&self, app: &str, manifest: Hash) -> Result<u64, Failure> {
        let mut all = self.all.lock().unwrap();
        let f = all.get_mut(app).ok_or(Failure::NotFound)?;
        if f.lease.as_ref().is_some_and(|l| l.ends.is_none_or(|t| t > now())) {
            return Err(Failure::Busy("a PC that runs it".into()));
        }
        if !f.versions.iter().chain(&f.kept).any(|v| v.manifest == manifest) {
            return Err(Failure::NotFound);
        }
        let v = f.push(manifest);
        self.save(&all)?;
        Ok(v)
    }

    pub fn list(&self) -> Vec<(String, Vec<Version>, Vec<Version>, Option<ClientId>)> {
        self.all.lock().unwrap().iter().map(|(a, f)| (a.clone(), f.versions.clone(), f.kept.clone(), f.lease.as_ref().map(|l| l.client))).collect()
    }

    pub fn live(&self) -> HashSet<Hash> {
        self.all.lock().unwrap().values().flat_map(|f| f.versions.iter().chain(&f.kept)).map(|v| v.manifest).collect()
    }
}

/// Stores a manifest from a client, if it makes sense and all of its chunks are here.
fn keep(store: &Store, manifest: &[u8]) -> Result<Hash, Failure> {
    let m = Manifest::decode(manifest).map_err(|e| Failure::Other(format!("{e:#}")))?;
    if m.chunks().any(|p| !store.has(&p.hash)) {
        return Err(Failure::NotFound);
    }
    store.put(manifest, true).map(|r| r.0).map_err(|e| Failure::Other(format!("{e:#}")))
}

#[cfg(test)]
mod tests {
    use hotdesk_store::{Entry, Kind, Piece};

    use super::*;

    fn data(s: &Store, text: &str) -> Vec<u8> {
        let (hash, _) = s.put(text.as_bytes(), true).unwrap();
        let len = text.len();
        Manifest { entries: vec![Entry { path: "f".into(), kind: Kind::File { mode: 0o644, size: len as u64, pieces: vec![Piece { len: len as u32, hash }] } }] }.encode()
    }

    #[test]
    fn leases_and_leftovers() {
        let t = tempfile::tempdir().unwrap();
        let s = Store::open(&t.path().join("s")).unwrap();
        let st = States::open(t.path().join("state.json")).unwrap();
        let name = |c| format!("PC {c}");
        let (l, v, m) = st.lease(1, name, "ff", 10).unwrap();
        assert_eq!((v, m), (0, None));
        assert_eq!(st.lease(2, name, "ff", 11).unwrap_err(), Failure::Busy("PC 1".into()));
        assert_eq!(st.commit(&s, 2, l, 0, &data(&s, "a"), false), Err(Failure::LeaseEnded), "only its holder commits");
        assert_eq!(st.commit(&s, 1, l, 0, &data(&s, "a"), false), Ok(1));
        assert_eq!(st.commit(&s, 1, l, 0, &data(&s, "a"), false), Ok(1), "the same again is no new version");
        let missing = Manifest { entries: vec![Entry { path: "f".into(), kind: Kind::File { mode: 0, size: 1, pieces: vec![Piece { len: 1, hash: Hash([9; 32]) }] } }] };
        assert_eq!(st.commit(&s, 1, l, 1, &missing.encode(), false), Err(Failure::NotFound));

        // It vanishes for longer than its lease, and someone else goes on.
        st.presence(1, false);
        assert!(st.lease(2, name, "ff", 11).is_err());
        st.all.lock().unwrap().get_mut("ff").unwrap().lease.as_mut().unwrap().ends = Some(now() - 1);
        let (l2, v, _) = st.lease(2, name, "ff", 11).unwrap();
        assert_eq!(st.commit(&s, 2, l2, v, &data(&s, "theirs"), true), Ok(2));
        assert_eq!(st.commit(&s, 2, l2, v, &data(&s, "theirs"), true), Ok(2), "a lost answer to a release");
        assert!(!st.holds(1, l, 10));
        assert_eq!(st.commit(&s, 1, l, 1, &data(&s, "late"), false), Err(Failure::LeaseEnded));
        assert!(matches!(st.leftover(&s, 1, "ff", 1, &data(&s, "late")), Ok(Leftover::Kept)));
        assert!(matches!(st.leftover(&s, 1, "ff", 2, &data(&s, "after")), Ok(Leftover::Merged(3))));

        // Its holder is removed for good.
        st.lease(1, name, "ff", 12).unwrap();
        st.forget(1).unwrap();
        assert!(st.lease(2, name, "ff", 13).is_ok());
        st.forget(2).unwrap();

        let again = States::open(t.path().join("state.json")).unwrap();
        let (_, versions, kept, _) = again.list().remove(0);
        assert_eq!((versions.len(), kept.len()), (3, 1));
        assert_eq!(again.restore("ff", kept[0].manifest), Ok(4));
    }
}
