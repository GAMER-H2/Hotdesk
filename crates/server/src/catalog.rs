//! Installed apps and their releases.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Mutex,
};

use anyhow::{Context, Result};
use hotdesk_store::{Manifest, Release, Store};
use lift::{App, Hash, Identity, Signed};
use serde::{Deserialize, Serialize};

use crate::state::{load, store};

/// Older releases kept, to roll back to.
const KEEP: usize = 3;

#[derive(Clone, Default, Serialize, Deserialize)]
struct Installed {
    /// Hashes of signed releases, the newest last.
    releases: Vec<String>,
    current: usize,
}

pub struct Catalog {
    dir: PathBuf,
    all: Mutex<BTreeMap<String, Installed>>,
}

impl Catalog {
    pub fn open(dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(dir.join("traces"))?;
        Ok(Self { all: Mutex::new(load(&dir.join("apps.json"))?), dir })
    }

    fn save(&self, all: &BTreeMap<String, Installed>) -> Result<()> {
        store(&self.dir.join("apps.json"), all)
    }

    /// Signs a release and makes it the current one.
    pub fn publish(&self, store: &Store, me: &Identity, r: &Release) -> Result<Hash> {
        let signed = me.sign(postcard::to_stdvec(r)?)?;
        let (hash, _) = store.put(&postcard::to_stdvec(&signed)?, true)?;
        let mut all = self.all.lock().unwrap();
        let i = all.entry(r.app.clone()).or_default();
        i.releases.retain(|h| *h != hash.hex());
        i.releases.push(hash.hex());
        while i.releases.len() > KEEP {
            i.releases.remove(0);
        }
        i.current = i.releases.len() - 1;
        self.save(&all)?;
        Ok(hash)
    }

    pub fn current(&self, app: &str) -> Option<Hash> {
        let all = self.all.lock().unwrap();
        let i = all.get(app)?;
        Hash::parse(i.releases.get(i.current)?)
    }

    /// Goes back to the release before this one.
    pub fn roll_back(&self, app: &str) -> Result<()> {
        let mut all = self.all.lock().unwrap();
        let i = all.get_mut(app).context("not installed")?;
        i.current = i.current.checked_sub(1).context("there is no older release")?;
        self.save(&all)
    }

    /// How many releases there are to go back to.
    pub fn older(&self, app: &str) -> usize {
        self.all.lock().unwrap().get(app).map_or(0, |i| i.current)
    }

    pub fn remove(&self, app: &str) -> Result<()> {
        let mut all = self.all.lock().unwrap();
        all.remove(app).context("not installed")?;
        self.save(&all)
    }

    pub fn read(store: &Store, h: &Hash) -> Result<Release> {
        let s: Signed = postcard::from_bytes(&store.read(h)?)?;
        // Our own signature. Clients check it, and against the right key.
        Ok(postcard::from_bytes(s.data())?)
    }

    pub fn list(&self, store: &Store) -> Vec<(App, Release)> {
        let ids: Vec<String> = self.all.lock().unwrap().keys().cloned().collect();
        let get = |id: String| {
            let r = Self::read(store, &self.current(&id)?).inspect_err(|e| tracing::error!("{id}: {e:#}")).ok()?;
            Some((App { id, name: r.name.clone(), summary: r.summary.clone(), icon: r.icon, native: false, size: r.size }, r))
        };
        ids.into_iter().filter_map(get).collect()
    }

    // ---- Launch traces ------------------------------------------------------------------------------------------------

    fn trace_path(&self, release: &Hash) -> PathBuf {
        self.dir.join("traces").join(release.hex())
    }

    pub fn trace(&self, release: &Hash) -> Vec<Hash> {
        std::fs::read(self.trace_path(release)).ok().and_then(|b| postcard::from_bytes(&b).ok()).unwrap_or_default()
    }

    /// Keeps the trace of a launch. Only chunks of that release count, whatever a client claims.
    pub fn put_trace(&self, store: &Store, release: &Hash, chunks: Vec<Hash>) -> Result<()> {
        let known: HashSet<Hash> = self.all.lock().unwrap().values().flat_map(|i| &i.releases).filter_map(|h| Hash::parse(h)).collect();
        anyhow::ensure!(known.contains(release), "no such release");
        let r = Self::read(store, release)?;
        let mut left: HashSet<Hash> = HashSet::new();
        for m in [Some(r.manifest), r.runtime].into_iter().flatten() {
            left.extend(Manifest::decode(&store.read(&m)?)?.chunks().map(|p| p.hash));
        }
        let chunks: Vec<Hash> = chunks.into_iter().filter(|c| left.remove(c)).collect();
        // A launch from a warm cache sees little, so the longest one is the best.
        if chunks.len() > self.trace(release).len() {
            std::fs::write(self.trace_path(release), postcard::to_stdvec(&chunks)?)?;
        }
        Ok(())
    }

    /// What releases need from the store: single blobs, and manifests.
    pub fn live(&self, store: &Store) -> Result<(HashSet<Hash>, HashSet<Hash>)> {
        let hashes: Vec<Hash> = self.all.lock().unwrap().values().flat_map(|i| &i.releases).filter_map(|h| Hash::parse(h)).collect();
        let (mut live, mut manifests) = (HashSet::new(), HashSet::new());
        for h in hashes {
            let r = Self::read(store, &h)?;
            live.insert(h);
            live.extend(r.icon);
            manifests.extend([Some(r.manifest), r.runtime].into_iter().flatten());
        }
        Ok((live, manifests))
    }
}

/// Adds the chunks of every manifest in the set, and removes everything else from the store.
pub fn collect(store: &Store, mut live: HashSet<Hash>, manifests: &HashSet<Hash>) -> Result<(u64, u64)> {
    for m in manifests {
        live.extend(Manifest::decode(&store.read(m)?)?.chunks().map(|p| p.hash));
        live.insert(*m);
    }
    store.collect(&live, std::time::Duration::from_secs(3600))
}
