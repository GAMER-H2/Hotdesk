//! Files as content-addressed chunks. A file is cut where its content says so, which means that an update of a program
//! shares most of its chunks with the version before it.

use std::{
    collections::HashSet,
    io::Read,
    path::{Component, Path},
};

use anyhow::{Context, Result, bail, ensure};
pub use lift::Hash;
use lift::Moment;
use serde::{Deserialize, Serialize};

/// How files are cut. The sizes were chosen in `docs/decisions/03-chunk-size.md`.
#[derive(Clone, Copy, Debug)]
pub struct Cut {
    pub min: u32,
    pub avg: u32,
    pub max: u32,
}

impl Default for Cut {
    fn default() -> Self {
        Self { min: 64 << 10, avg: 256 << 10, max: 1 << 20 }
    }
}

impl Cut {
    pub fn pieces(self, from: impl Read) -> Result<Vec<Piece>> {
        let all = fastcdc::v2020::StreamCDC::new(from, self.min as usize, self.avg as usize, self.max as usize);
        all.map(|c| c.map(|c| Piece { len: c.data.len() as u32, hash: Hash::of(&c.data) }).map_err(|e| anyhow::anyhow!("{e}"))).collect()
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
    /// When it was last changed. Caches, such as those of fonts, look at this to see whether they are still right.
    pub time: Moment,
    pub kind: Kind,
}

/// A tree of files, sorted by path, so a folder comes before what is in it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub entries: Vec<Entry>,
}

/// Largest list anyone may send, unpacked.
const LIST: usize = 512 << 20;

impl Manifest {
    pub fn encode(&self) -> Result<Vec<u8>> {
        Ok(zstd::bulk::compress(&postcard::to_stdvec(self)?, 3)?)
    }

    /// Refuses trees that would reach outside of their folder.
    pub fn decode(b: &[u8]) -> Result<Self> {
        let b = zstd::bulk::decompress(b, LIST).context("a list of files is damaged")?;
        let m: Self = postcard::from_bytes(&b).context("a list of files is damaged")?;
        let mut dirs = HashSet::from([""]);
        let mut last: Option<&str> = None;
        for e in &m.entries {
            ensure!(last.is_none_or(|l| order(l, &e.path).is_lt()), "a list of files is out of order");
            last = Some(&e.path);
            let plain = Path::new(&e.path).components().all(|c| matches!(c, Component::Normal(_)));
            ensure!(plain && !e.path.is_empty() && !e.path.contains("//") && !e.path.ends_with('/') && !e.path.contains('\0'), "a list of files has the path {:?}", e.path);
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
}

/// Orders paths part by part, so a folder and what is in it stay together.
pub fn order(a: &str, b: &str) -> std::cmp::Ordering {
    a.split('/').cmp(b.split('/'))
}

/// Largest chunk anyone may send.
const MAX: usize = 16 << 20;

/// Compresses a chunk for the way to a PC. It is made anew each time, so speed counts more than size.
pub fn pack(data: &[u8]) -> Result<Vec<u8>> {
    Ok(zstd::bulk::compress(data, 1)?)
}

/// A part of any file, and whether it is compressed. Much of what games have is already, so that isn't tried in full.
pub fn squeeze(data: Vec<u8>) -> (bool, Vec<u8>) {
    const TRY: usize = 16 << 10;
    let worth = |z: &[u8], n: usize| z.len() < n - n / 16;
    let try_it = |d: &[u8]| zstd::bulk::compress(d, 1).ok().filter(|z| worth(z, d.len()));
    if data.len() < 512 {
        return (false, data);
    }
    if data.len() > 4 * TRY {
        // At three places, as a file often begins unlike the rest of it.
        let at = |i: usize| &data[(data.len() - TRY) / 2 * i..][..TRY];
        if (0..3).all(|i| try_it(at(i)).is_none()) {
            return (false, data);
        }
    }
    match try_it(&data) {
        Some(z) => (true, z),
        None => (false, data),
    }
}

/// How long something is that was compressed here, once it is unpacked.
pub fn length(z: &[u8]) -> usize {
    zstd::zstd_safe::get_frame_content_size(z).ok().flatten().map_or(z.len(), |n| n as usize)
}

/// The other way round, for what can't be larger than this.
pub fn unsqueeze(zstd: bool, data: Vec<u8>, most: usize) -> Result<Vec<u8>> {
    ensure!(zstd || data.len() <= most, "more than was asked for");
    Ok(if zstd { zstd::bulk::decompress(&data, most)? } else { data })
}

/// Unpacks a chunk that came from elsewhere, and checks it.
pub fn open_chunk(h: &Hash, z: &[u8]) -> Result<Vec<u8>> {
    let d = match zstd::bulk::decompress(z, MAX) {
        Ok(d) => d,
        Err(e) => bail!("a chunk can't be unpacked: {e}"),
    };
    ensure!(Hash::of(&d) == *h, "a chunk isn't what it claims to be");
    Ok(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_what_gets_smaller_is_compressed() {
        let text = b"all of this is the same. ".repeat(10_000);
        // Nothing repeats in hashes.
        let noise: Vec<u8> = (0..8000u32).flat_map(|i| Hash::of(&i.to_le_bytes()).0).collect();
        for (d, small) in [(text.clone(), true), (noise.clone(), false), (b"short".to_vec(), false), ([noise, text].concat(), true)] {
            let (zstd, z) = squeeze(d.clone());
            assert_eq!(zstd, small);
            assert_eq!(if zstd { length(&z) } else { z.len() }, d.len());
            assert!(z.len() <= d.len() && unsqueeze(zstd, z.clone(), d.len()).unwrap() == d);
            assert!(unsqueeze(zstd, z, d.len() - 1).is_err());
        }
    }

    #[test]
    fn lists_cannot_reach_outside() {
        let entry = |p: &str, kind| Entry { path: p.into(), time: Moment(5, 6), kind };
        let dir = |p: &str| entry(p, Kind::Dir { mode: 0o755 });
        let link = |p: &str| entry(p, Kind::Link { to: "/etc".into() });
        let bad = [vec![dir("..")], vec![dir("/etc")], vec![dir("a/../b")], vec![link("a"), dir("a/b")], vec![dir("a/b")], vec![dir("b"), dir("a")], vec![dir("a"), dir("a")], vec![dir("")]];
        for entries in bad {
            let m = Manifest { entries };
            assert!(Manifest::decode(&m.encode().unwrap()).is_err(), "{m:?}");
        }
        let good = Manifest { entries: vec![dir("a"), dir("a/b"), dir("a-b"), link("c")] };
        assert_eq!(Manifest::decode(&good.encode().unwrap()).unwrap(), good);
    }

    #[test]
    fn an_insertion_changes_few_chunks() {
        let mut x = 1u64;
        let mut data: Vec<u8> = (0..20_000_000).map(|_| { x = x.wrapping_mul(6364136223846793005).wrapping_add(1); (x >> 40) as u8 }).collect();
        let cut = |d: &[u8]| Cut::default().pieces(d).unwrap();
        let a = cut(&data);
        data.splice(5_000_000..5_000_000, *b"inserted");
        let b = cut(&data);
        let old: HashSet<_> = a.iter().map(|p| p.hash).collect();
        assert!(b.iter().filter(|p| !old.contains(&p.hash)).count() <= 3);
    }

    #[test]
    fn a_chunk_is_checked() {
        let z = pack(b"data").unwrap();
        assert_eq!(open_chunk(&Hash::of(b"data"), &z).unwrap(), b"data");
        assert!(open_chunk(&Hash::of(b"other"), &z).is_err());
    }
}
