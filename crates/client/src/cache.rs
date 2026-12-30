//! Program files on this PC, as far as they have arrived. Each is one sparse file, so a complete one can be read by the
//! kernel without any detour, and a map beside it says which chunks are there.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Write,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use futures_util::{StreamExt, future::try_join_all, stream};
use hotdesk_store::{Piece, open_chunk};
use lift::{Class, Failure, Hash, link::Link, net};
use serde::{Deserialize, Serialize};

pub struct Blob {
    id: Hash,
    pub size: u64,
    pieces: Vec<Piece>,
    /// Where each piece starts.
    starts: Vec<u64>,
    file: OnceLock<File>,
    have: Mutex<Vec<bool>>,
    missing: AtomicUsize,
    unsaved: AtomicUsize,
    path: PathBuf,
}

/// The file beside a blob of more than one piece.
#[derive(Serialize, Deserialize)]
struct Map {
    pieces: Vec<Piece>,
    have: Vec<bool>,
}

impl Blob {
    fn id(pieces: &[Piece]) -> Hash {
        match pieces {
            // Files of one chunk, which most are, need no map: they are there or they aren't.
            [one] => one.hash,
            _ => Hash::of(&postcard::to_stdvec(pieces).expect("always encodes")),
        }
    }

    fn open(path: PathBuf, id: Hash, pieces: &[Piece]) -> Result<Self> {
        let size = pieces.iter().map(|p| p.len as u64).sum();
        let starts = pieces.iter().scan(0, |at, p| Some(std::mem::replace(at, *at + p.len as u64))).collect();
        let file = OnceLock::new();
        let mut have = vec![false; pieces.len()];
        if pieces.len() > 1 {
            let f = File::options().read(true).write(true).create(true).truncate(false).open(&path)?;
            // A file of the wrong size was cut short by a crash, so its map can't be right either.
            if f.metadata()?.len() == size {
                if let Some(m) = map(&path).filter(|m| m.pieces == pieces && m.have.len() == have.len()) {
                    have = m.have;
                }
            } else {
                f.set_len(size)?;
            }
            let _ = file.set(f);
        } else if let Ok(f) = File::open(&path)
            && f.metadata()?.len() == size
        {
            have.fill(true);
            let _ = file.set(f);
        }
        let missing = have.iter().filter(|h| !**h).count().into();
        Ok(Self { id, size, pieces: pieces.into(), starts, file, have: Mutex::new(have), missing, unsaved: 0.into(), path })
    }

    pub fn complete(&self) -> bool {
        self.missing.load(Ordering::Acquire) == 0
    }

    pub fn file(&self) -> Option<&File> {
        self.file.get()
    }

    /// Pieces that hold these bytes.
    pub fn span(&self, at: u64, len: usize) -> std::ops::Range<usize> {
        let end = (at + len as u64).min(self.size);
        if at >= end {
            return 0..0;
        }
        self.starts.partition_point(|s| *s <= at) - 1..self.starts.partition_point(|s| *s < end)
    }

    fn lacks(&self, r: std::ops::Range<usize>) -> Vec<usize> {
        if self.complete() {
            return vec![];
        }
        let h = self.have.lock().unwrap();
        r.filter(|i| h.get(*i) == Some(&false)).collect()
    }

    pub fn read(&self, at: u64, len: usize) -> std::io::Result<Vec<u8>> {
        let mut b = vec![0; len.min(self.size.saturating_sub(at) as usize)];
        if let Some(f) = self.file()
            && !b.is_empty()
        {
            f.read_exact_at(&mut b, at)?;
        }
        Ok(b)
    }

    /// Takes a chunk that has been checked.
    fn put(&self, i: usize, data: &[u8]) -> Result<()> {
        ensure!(data.len() == self.pieces[i].len as usize, "a chunk has the wrong size");
        if self.pieces.len() == 1 {
            let tmp = self.path.with_extension(format!("tmp{:?}", std::thread::current().id()));
            let mut f = File::options().read(true).write(true).create(true).truncate(true).open(&tmp)?;
            f.write_all(data)?;
            fs::rename(&tmp, &self.path)?;
            let _ = self.file.set(f);
        } else {
            self.file.get().context("no file")?.write_all_at(data, self.starts[i])?;
        }
        let new = !std::mem::replace(&mut self.have.lock().unwrap()[i], true);
        if new {
            let left = self.missing.fetch_sub(1, Ordering::AcqRel) - 1;
            if self.unsaved.fetch_add(1, Ordering::Relaxed) >= 256 || left == 0 {
                self.save();
            }
        }
        Ok(())
    }

    fn save(&self) {
        if self.pieces.len() < 2 || self.unsaved.swap(0, Ordering::Relaxed) == 0 {
            return;
        }
        // The data first. A map that promises too much would be worse than none.
        let have = self.have.lock().unwrap().clone();
        let r = self.file.get().map_or(Ok(()), File::sync_data).map_err(anyhow::Error::from).and_then(|_| {
            let tmp = self.path.with_extension("newmap");
            fs::write(&tmp, postcard::to_stdvec(&Map { pieces: self.pieces.clone(), have })?)?;
            Ok(fs::rename(tmp, self.path.with_extension("map"))?)
        });
        if let Err(e) = r {
            tracing::warn!("cache: {e:#}");
        }
    }
}

impl Drop for Blob {
    fn drop(&mut self) {
        self.save();
    }
}

fn map(blob: &Path) -> Option<Map> {
    postcard::from_bytes(&fs::read(blob.with_extension("map")).ok()?).ok()
}

pub struct Cache {
    dir: PathBuf,
    open: Mutex<HashMap<Hash, Weak<Blob>>>,
    /// Where chunks of larger files are, so a new version of a file takes what it can from the old one.
    index: Mutex<HashMap<Hash, (Hash, u64)>>,
    link: Link,
    /// Chunks that someone waits for, so they are asked for once.
    busy: Mutex<HashMap<Hash, Arc<tokio::sync::Mutex<()>>>>,
    pub stats: Stats,
    room: Room,
    /// Bytes in the cache, and bytes free where it is, when someone last looked.
    pub used: AtomicU64,
    pub free: AtomicU64,
}

/// How much the cache may take.
#[derive(Clone, Copy, Debug)]
pub enum Room {
    /// So many bytes.
    Fixed(u64),
    /// All but a tenth of the drive, and never the last 5 GB.
    Drive,
}

impl Room {
    fn limit(self, used: u64, free: u64, total: u64) -> u64 {
        match self {
            Room::Fixed(n) => n,
            Room::Drive => (used + free).saturating_sub((total / 10).max(5 << 30)),
        }
    }
}

#[derive(Default)]
pub struct Stats {
    pub fetched: AtomicUsize,
    pub reused: AtomicUsize,
    /// Reads that had to wait for the network.
    pub waited: AtomicUsize,
}

impl Cache {
    pub fn open(dir: &Path, link: Link, room: Room) -> Result<Arc<Self>> {
        for i in 0..=255u8 {
            fs::create_dir_all(dir.join(format!("{i:02x}")))?;
        }
        let c = Arc::new(Self { dir: dir.into(), open: Mutex::default(), index: Mutex::default(), link, busy: Mutex::default(), stats: Stats::default(), room, used: 0.into(), free: 0.into() });
        let d = c.clone();
        std::thread::spawn(move || d.load());
        Ok(c)
    }

    fn load(&self) {
        for d in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            for f in fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if name.contains(".tmp") || name.ends_with(".newmap") {
                    // From before a crash. New ones can't be this old.
                    if f.metadata().and_then(|m| m.modified()).is_ok_and(|t| t.elapsed().is_ok_and(|e| e > Duration::from_secs(600))) {
                        let _ = fs::remove_file(f.path());
                    }
                } else if let Some(id) = name.strip_suffix(".map").and_then(|n| Hash::parse(&format!("{}{n}", d.file_name().to_string_lossy())))
                    && let Some(m) = map(&f.path())
                {
                    self.learn(id, &m.pieces, |i| m.have.get(i) == Some(&true));
                }
            }
        }
    }

    fn learn(&self, id: Hash, pieces: &[Piece], have: impl Fn(usize) -> bool) {
        let mut at = 0;
        let mut index = self.index.lock().unwrap();
        for (i, p) in pieces.iter().enumerate() {
            if have(i) {
                index.insert(p.hash, (id, at));
            }
            at += p.len as u64;
        }
    }

    fn path(&self, id: &Hash) -> PathBuf {
        let s = id.hex();
        self.dir.join(&s[..2]).join(&s[2..])
    }

    pub fn blob(&self, pieces: &[Piece]) -> Result<Arc<Blob>> {
        let id = Blob::id(pieces);
        let mut open = self.open.lock().unwrap();
        if let Some(b) = open.get(&id).and_then(Weak::upgrade) {
            return Ok(b);
        }
        let b = Arc::new(Blob::open(self.path(&id), id, pieces)?);
        open.insert(id, Arc::downgrade(&b));
        if open.len() > 4096 {
            open.retain(|_, b| b.strong_count() > 0);
        }
        Ok(b)
    }

    /// A chunk that is somewhere on this PC already.
    fn local(&self, p: &Piece) -> Option<Vec<u8>> {
        let (id, at) = self.index.lock().unwrap().get(&p.hash).copied().unwrap_or((p.hash, 0));
        let f = File::open(self.path(&id)).ok()?;
        let mut b = vec![0; p.len as usize];
        f.read_exact_at(&mut b, at).ok()?;
        (Hash::of(&b) == p.hash).then_some(b)
    }

    fn put(&self, b: &Blob, i: usize, data: &[u8]) -> Result<()> {
        b.put(i, data)?;
        if b.pieces.len() > 1 {
            self.index.lock().unwrap().insert(b.pieces[i].hash, (b.id, b.starts[i]));
        }
        Ok(())
    }

    /// Takes pieces from other files on this PC, and returns those that the server has to send.
    fn reuse(&self, b: &Blob, want: Vec<usize>) -> Result<Vec<usize>> {
        let mut left = vec![];
        for i in want {
            match self.local(&b.pieces[i]) {
                Some(d) => {
                    self.put(b, i, &d)?;
                    self.stats.reused.fetch_add(1, Ordering::Relaxed);
                }
                None => left.push(i),
            }
        }
        Ok(left)
    }

    /// Gets a number of chunks, and goes on after the server was away for a while.
    async fn fetch(&self, class: Class, want: &[(Arc<Blob>, usize)]) -> Result<()> {
        loop {
            let hashes: Vec<Hash> = want.iter().filter(|(b, i)| !b.lacks(*i..*i + 1).is_empty()).map(|(b, i)| b.pieces[*i].hash).collect();
            if hashes.is_empty() {
                return Ok(());
            }
            let Some(conn) = self.link.conn() else {
                // Whoever waits for this is paused too.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let r = net::chunks(&conn, class, hashes, |h, z| {
                let data = open_chunk(&h, &z)?;
                for (b, i) in want.iter().filter(|(b, i)| b.pieces[*i].hash == h) {
                    self.put(b, *i, &data)?;
                }
                self.stats.fetched.fetch_add(1, Ordering::Relaxed);
                Ok(())
            })
            .await;
            match r {
                Ok(()) => {}
                Err(e) if matches!(net::failure(&e), Some(Failure::NotFound)) => return Err(e.context("the server has lost a chunk")),
                Err(e) => {
                    tracing::debug!("chunks: {e:#}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    /// Makes sure that pieces are here. Someone is waiting for them.
    pub async fn need(self: &Arc<Self>, b: &Arc<Blob>, span: std::ops::Range<usize>, class: Class) -> Result<()> {
        let one = async |i: usize| {
            let hash = b.pieces[i].hash;
            let lock = self.busy.lock().unwrap().entry(hash).or_default().clone();
            let r = {
                let _turn = lock.lock().await;
                match b.lacks(i..i + 1).is_empty() || self.reuse(b, vec![i])?.is_empty() {
                    true => Ok(()),
                    false => self.fetch(class, &[(b.clone(), i)]).await,
                }
            };
            let mut busy = self.busy.lock().unwrap();
            // Only this one and the map still hold it.
            if Arc::strong_count(&lock) == 2 {
                busy.remove(&hash);
            }
            r
        };
        try_join_all(b.lacks(span).into_iter().map(one)).await.map(drop)
    }

    /// The same for a read by an app, which likely goes on where this one ends.
    pub async fn read(self: &Arc<Self>, b: &Arc<Blob>, at: u64, len: usize) -> Result<Vec<u8>> {
        let span = b.span(at, len);
        if !b.lacks(span.clone()).is_empty() {
            self.stats.waited.fetch_add(1, Ordering::Relaxed);
            let (c, b2, next) = (self.clone(), b.clone(), span.end..(span.end + 8).min(b.pieces.len()));
            tokio::spawn(async move { c.need(&b2, next, Class::Data).await });
            self.need(b, span, Class::Blocking).await?;
        }
        Ok(b.read(at, len)?)
    }

    /// Gets everything in this list that isn't here yet, in order, without getting in the way of anything else.
    pub async fn fill(self: Arc<Self>, want: Vec<(Vec<Piece>, usize)>) -> Result<()> {
        let (mut batches, mut bytes) = (vec![vec![]], 0);
        for (pieces, i) in want {
            bytes += pieces[i].len;
            batches.last_mut().unwrap().push((pieces, i));
            if bytes > 2 << 20 || batches.last().unwrap().len() >= 128 {
                batches.push(vec![]);
                bytes = 0;
            }
        }
        // A batch opens its files when it is its turn, because there may be more than can be open at once.
        let get = async |batch: Vec<(Vec<Piece>, usize)>| {
            let mut left = vec![];
            for (pieces, i) in batch {
                let b = self.blob(&pieces)?;
                left.extend(self.reuse(&b, b.lacks(i..i + 1))?.into_iter().map(|i| (b.clone(), i)));
            }
            self.fetch(Class::Background, &left).await
        };
        let mut all = std::pin::pin!(stream::iter(batches).map(get).buffered(4));
        while let Some(r) = all.next().await {
            r?;
        }
        Ok(())
    }

    /// Makes the cache fit again. `marks` say which apps are here as a whole, which may not hold after that.
    pub fn trim(&self, marks: &Path, keep: &HashSet<Hash>) -> Result<()> {
        let s = rustix::fs::statvfs(&self.dir)?;
        let (free, total) = (s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize);
        let mut used = self.evict(u64::MAX, keep)?;
        let limit = self.room.limit(used, free, total);
        if used > limit {
            let _ = fs::remove_dir_all(marks);
            used = self.evict(limit, keep)?;
        }
        self.used.store(used, Ordering::Relaxed);
        self.free.store(free, Ordering::Relaxed);
        Ok(())
    }

    /// Removes what was used longest ago, until the rest fits. Files in `keep` stay in any case.
    fn evict(&self, limit: u64, keep: &HashSet<Hash>) -> Result<u64> {
        let mut all = vec![];
        for d in fs::read_dir(&self.dir)?.flatten() {
            for f in fs::read_dir(d.path())?.flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if let Some(id) = Hash::parse(&format!("{}{name}", d.file_name().to_string_lossy())) {
                    let m = f.metadata()?;
                    // What it takes on disk, not how long it will be.
                    all.push((m.modified()?, std::os::unix::fs::MetadataExt::blocks(&m) * 512, id));
                }
            }
        }
        let mut total: u64 = all.iter().map(|a| a.1).sum();
        all.sort_by_key(|a| a.0);
        let mut gone = HashSet::new();
        for (_, size, id) in all {
            if total <= limit {
                break;
            }
            let open = self.open.lock().unwrap();
            if keep.contains(&id) || open.get(&id).is_some_and(|b| b.strong_count() > 0) {
                continue;
            }
            let p = self.path(&id);
            let _ = (fs::remove_file(p.with_extension("map")), fs::remove_file(&p));
            total -= size;
            gone.insert(id);
        }
        self.index.lock().unwrap().retain(|_, v| !gone.contains(&v.0));
        Ok(total)
    }

    /// Notes that a file was used now, and returns its ID.
    pub fn touch(&self, pieces: &[Piece]) -> Hash {
        let id = Blob::id(pieces);
        if let Ok(f) = File::open(self.path(&id)) {
            let _ = f.set_modified(std::time::SystemTime::now());
        }
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drive_never_fills_up() {
        let gb = 1u64 << 30;
        assert_eq!(Room::Fixed(3 * gb).limit(9 * gb, 0, 100 * gb), 3 * gb);
        assert_eq!(Room::Drive.limit(20 * gb, 30 * gb, 100 * gb), 40 * gb);
        assert_eq!(Room::Drive.limit(2 * gb, 6 * gb, 20 * gb), 3 * gb);
        assert_eq!(Room::Drive.limit(gb, gb, 100 * gb), 0);
    }
}
