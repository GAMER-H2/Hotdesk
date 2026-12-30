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
