//! Program files on this PC, as far as they have arrived. Each is one sparse file, so a complete one can be read by the
//! kernel without any detour, and a map beside it says which chunks are there.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Write,
    os::unix::fs::{FileExt, MetadataExt},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, Weak,
        atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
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

/// Size of the parts in which a [`Copy`] arrives.
pub const BLOCK: u64 = 128 << 10;

/// A file of a home folder at one time, as far as it was read. It is a sparse file too, with a note beside it.
pub struct Copy {
    pub size: u64,
    file: File,
    path: PathBuf,
    have: Mutex<Bits>,
    unsaved: AtomicUsize,
    /// Someone is getting the rest of it.
    pub filling: AtomicBool,
}

/// Which blocks are there, in the file with this number. Were the file made anew, the note would be about another one.
#[derive(Serialize, Deserialize)]
struct Bits {
    file: u64,
    bits: Vec<u64>,
}

impl Copy {
    fn open(path: PathBuf, size: u64) -> Result<Self> {
        let file = File::options().read(true).write(true).create(true).truncate(false).open(&path)?;
        let m = file.metadata()?;
        let words = size.div_ceil(BLOCK).div_ceil(64) as usize;
        let old = fs::read(path.with_extension("bits")).ok().and_then(|b| postcard::from_bytes::<Bits>(&b).ok());
        let have = old.filter(|b| m.len() == size && b.file == m.ino() && b.bits.len() == words).unwrap_or(Bits { file: m.ino(), bits: vec![0; words] });
        file.set_len(size)?;
        // The oldest go first when there is no room.
        file.set_modified(std::time::SystemTime::now())?;
        Ok(Self { size, file, path, have: Mutex::new(have), unsaved: 0.into(), filling: false.into() })
    }

    /// What is there of these bytes, if that is all of them.
    pub fn read(&self, at: u64, len: usize) -> Option<Vec<u8>> {
        let end = (at + len as u64).min(self.size);
        if at >= end {
            return Some(vec![]);
        }
        {
            let h = self.have.lock().unwrap();
            if !(at / BLOCK..end.div_ceil(BLOCK)).all(|i| h.bits[i as usize / 64] >> (i % 64) & 1 == 1) {
                return None;
            }
        }
        let mut b = vec![0; (end - at) as usize];
        self.file.read_exact_at(&mut b, at).ok()?;
        Some(b)
    }

    /// The next part from here on that is missing, at most so long.
    pub fn gap(&self, from: u64, most: u64) -> Option<(u64, u64)> {
        let h = self.have.lock().unwrap();
        let lacks = |i: &u64| h.bits[*i as usize / 64] >> (i % 64) & 1 == 0;
        let first = (from / BLOCK..self.size.div_ceil(BLOCK)).find(lacks)?;
        let last = (first..self.size.div_ceil(BLOCK).min(first + most / BLOCK)).take_while(lacks).last()?;
        Some((first * BLOCK, ((last + 1) * BLOCK).min(self.size) - first * BLOCK))
    }

    /// Takes whole blocks, or the end of the file.
    fn put(&self, at: u64, data: &[u8]) -> Result<()> {
        let end = at + data.len() as u64;
        ensure!(at % BLOCK == 0 && end <= self.size && (end % BLOCK == 0 || end == self.size), "not whole blocks");
        self.file.write_all_at(data, at)?;
        let mut h = self.have.lock().unwrap();
        (at / BLOCK..end.div_ceil(BLOCK)).for_each(|i| h.bits[i as usize / 64] |= 1 << (i % 64));
        drop(h);
        if self.unsaved.fetch_add(1, Ordering::Relaxed) >= 256 {
            self.save();
        }
        Ok(())
    }

    fn save(&self) {
        if self.unsaved.swap(0, Ordering::Relaxed) == 0 {
            return;
        }
        // The data first, as with programs.
        let note = postcard::to_stdvec(&*self.have.lock().unwrap()).expect("always encodes");
        let tmp = self.path.with_extension("newbits");
        if let Err(e) = self.file.sync_data().and_then(|_| fs::write(&tmp, note)).and_then(|_| fs::rename(&tmp, self.path.with_extension("bits"))) {
            tracing::warn!("cache: {e:#}");
        }
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        self.save();
    }
}

pub struct Cache {
    dir: PathBuf,
    open: Mutex<HashMap<Hash, Weak<Blob>>>,
    copies: Mutex<HashMap<Hash, Weak<Copy>>>,
    /// Bytes that copies may still take, and when that was found out.
    left: AtomicI64,
    looked: Mutex<Option<Instant>>,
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
        let c = Arc::new(Self { dir: dir.into(), open: Mutex::default(), copies: Mutex::default(), left: 0.into(), looked: Mutex::default(), index: Mutex::default(), link, busy: Mutex::default(), stats: Stats::default(), room, used: 0.into(), free: 0.into() });
        let d = c.clone();
        std::thread::spawn(move || d.load());
        Ok(c)
    }

    fn load(&self) {
        for d in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            for f in fs::read_dir(d.path()).into_iter().flatten().flatten() {
                let name = f.file_name().to_string_lossy().into_owned();
                if name.contains(".tmp") || name.ends_with(".newmap") || name.ends_with(".newbits") {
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
            let begun = Instant::now();
            self.need(b, span, Class::Blocking).await?;
            crate::figures::waited(begun);
            crate::figures::fetched(len.min(b.size.saturating_sub(at) as usize));
        } else {
            crate::figures::here(len.min(b.size.saturating_sub(at) as usize));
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

    /// Where a file of a home folder is kept. The ID stands for its contents at one time.
    pub fn copy(&self, id: Hash, size: u64) -> Result<Arc<Copy>> {
        let mut copies = self.copies.lock().unwrap();
        if let Some(c) = copies.get(&id).and_then(Weak::upgrade) {
            return Ok(c);
        }
        let c = Arc::new(Copy::open(self.path(&id), size)?);
        copies.retain(|_, c| c.strong_count() > 0);
        copies.insert(id, Arc::downgrade(&c));
        Ok(c)
    }

    /// Keeps a part of a file. Says whether there was room.
    pub fn keep(&self, c: &Copy, at: u64, data: &[u8]) -> bool {
        if self.left.load(Ordering::Relaxed) < data.len() as i64 {
            let mut looked = self.looked.lock().unwrap();
            if looked.is_some_and(|t| t.elapsed() < Duration::from_secs(30)) {
                return false;
            }
            *looked = Some(Instant::now());
            drop(looked);
            // A tenth more than it has to, or it would look all the time.
            if let Err(e) = self.make_room(&HashSet::new(), 10) {
                tracing::warn!("cache: {e:#}");
            }
            if self.left.load(Ordering::Relaxed) < data.len() as i64 {
                return false;
            }
        }
        self.left.fetch_sub(data.len() as i64, Ordering::Relaxed);
        if let Err(e) = c.put(at, data) {
            tracing::warn!("cache: {e:#}");
            self.left.store(0, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Makes the cache fit again.
    pub fn trim(&self, keep: &HashSet<Hash>) -> Result<()> {
        self.make_room(keep, 0)
    }

    /// The same, with so many percent to spare if it is nearly full.
    fn make_room(&self, keep: &HashSet<Hash>, spare: u64) -> Result<()> {
        let s = rustix::fs::statvfs(&self.dir)?;
        let (free, total) = (s.f_bavail * s.f_frsize, s.f_blocks * s.f_frsize);
        let mut used = self.evict(u64::MAX, keep)?;
        let limit = self.room.limit(used, free, total);
        let goal = limit - limit / 100 * spare;
        if used > goal {
            used = self.evict(goal, keep)?;
        }
        self.left.store(limit as i64 - used as i64, Ordering::Relaxed);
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
                    all.push((m.modified()?, m.blocks() * 512, id));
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
            let copies = self.copies.lock().unwrap();
            if keep.contains(&id) || open.get(&id).is_some_and(|b| b.strong_count() > 0) || copies.get(&id).is_some_and(|c| c.strong_count() > 0) {
                continue;
            }
            let p = self.path(&id);
            let _ = (fs::remove_file(p.with_extension("map")), fs::remove_file(p.with_extension("bits")), fs::remove_file(&p));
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
    fn copies_know_what_they_have() {
        let dir = tempfile::tempdir().unwrap();
        let at = dir.path().join("x");
        let size = 2 * BLOCK + 5;
        let c = Copy::open(at.clone(), size).unwrap();
        assert!(c.read(0, 1).is_none() && c.read(size, 9).unwrap().is_empty());
        c.put(BLOCK, &vec![7; BLOCK as usize + 5]).unwrap();
        assert!(c.put(1, &[1]).is_err() && c.read(BLOCK - 1, 2).is_none());
        assert_eq!((c.gap(0, 4 * BLOCK), c.gap(1, 4 * BLOCK), c.gap(BLOCK, BLOCK)), (Some((0, BLOCK)), Some((0, BLOCK)), None));
        drop(c);
        let c = Copy::open(at.clone(), size).unwrap();
        assert_eq!(c.read(size - 6, 100).unwrap(), [7; 6]);
        drop(c);
        let c = Copy::open(dir.path().join("z"), size).unwrap();
        assert_eq!((c.gap(0, 9 * BLOCK), c.gap(BLOCK, BLOCK), c.gap(2 * BLOCK, BLOCK)), (Some((0, size)), Some((BLOCK, BLOCK)), Some((2 * BLOCK, 5))));
        // The note alone promises nothing.
        fs::rename(&at, dir.path().join("y")).unwrap();
        assert!(Copy::open(at, size).unwrap().read(BLOCK, 1).is_none());
    }

    #[test]
    fn a_drive_never_fills_up() {
        let gb = 1u64 << 30;
        assert_eq!(Room::Fixed(3 * gb).limit(9 * gb, 0, 100 * gb), 3 * gb);
        assert_eq!(Room::Drive.limit(20 * gb, 30 * gb, 100 * gb), 40 * gb);
        assert_eq!(Room::Drive.limit(2 * gb, 6 * gb, 20 * gb), 3 * gb);
        assert_eq!(Room::Drive.limit(gb, gb, 100 * gb), 0);
    }
}
