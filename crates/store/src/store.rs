use std::{
    collections::HashSet,
    fs::File,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::{Context, Result, bail, ensure};
use lift::Hash;

use crate::Piece;

/// How files are cut. The sizes were chosen in `docs/decisions/03-chunk-size.md`.
#[derive(Clone, Copy, Debug)]
pub struct Cut {
    pub min: u32,
    pub avg: u32,
    pub max: u32,
}

impl Cut {
    pub const fn around(avg: u32) -> Self {
        Self { min: avg / 4, avg, max: avg * 4 }
    }

    /// Cuts a stream, and hands over each chunk with its hash.
    pub fn each(self, from: impl Read, mut f: impl FnMut(Hash, &[u8]) -> Result<()>) -> Result<Vec<Piece>> {
        let mut pieces = vec![];
        for c in fastcdc::v2020::StreamCDC::new(from, self.min as usize, self.avg as usize, self.max as usize) {
            let c = c.map_err(|e| anyhow::anyhow!("{e}"))?;
            let hash = Hash::of(&c.data);
            f(hash, &c.data)?;
            pieces.push(Piece { len: c.data.len() as u32, hash });
        }
        Ok(pieces)
    }
}

impl Default for Cut {
    fn default() -> Self {
        Self::around(256 << 10)
    }
}

/// A folder of compressed chunks, each stored once.
pub struct Store {
    root: PathBuf,
    count: AtomicU64,
}

impl Store {
    pub fn open(root: &Path) -> Result<Self> {
        for i in 0..=255u8 {
            std::fs::create_dir_all(root.join(format!("{i:02x}")))?;
        }
        Ok(Self { root: root.into(), count: AtomicU64::new(0) })
    }

    fn path(&self, h: &Hash) -> PathBuf {
        let s = h.hex();
        self.root.join(&s[..2]).join(&s[2..])
    }

    /// An empty file is what a power cut leaves of a chunk that was just written.
    pub fn has(&self, h: &Hash) -> bool {
        self.path(h).metadata().is_ok_and(|m| m.len() > 0)
    }

    /// Forgets a chunk that turned out to be damaged, so it can be stored again.
    pub fn discard(&self, h: &Hash) {
        let _ = std::fs::remove_file(self.path(h));
    }

    /// Stores data and returns its hash, and whether it was new. A durable one survives a power cut once this returns.
    pub fn put(&self, data: &[u8], durable: bool) -> Result<(Hash, bool)> {
        let h = Hash::of(data);
        if self.has(&h) {
            return Ok((h, false));
        }
        self.write(&h, &zstd::bulk::compress(data, 3)?, durable)?;
        Ok((h, true))
    }

    /// Stores a chunk that someone else has compressed, after checking that it is what they say.
    pub fn put_zstd(&self, h: &Hash, z: &[u8], durable: bool) -> Result<()> {
        open_chunk(h, z)?;
        if self.has(h) { Ok(()) } else { self.write(h, z, durable) }
    }

    fn write(&self, h: &Hash, z: &[u8], durable: bool) -> Result<()> {
        let n = self.count.fetch_add(1, Ordering::Relaxed);
        let tmp = self.root.join(format!("tmp-{}-{n}", std::process::id()));
        let to = self.path(h);
        let mut f = File::create(&tmp).context("writing a chunk")?;
        f.write_all(z)?;
        if durable {
            f.sync_data()?;
        }
        std::fs::rename(&tmp, &to)?;
        if durable {
            File::open(to.parent().unwrap())?.sync_all()?;
        }
        Ok(())
    }

    /// Makes everything written so far survive a power cut.
    pub fn sync(&self) -> Result<()> {
        Ok(rustix::fs::syncfs(File::open(&self.root)?)?)
    }

    pub fn read_zstd(&self, h: &Hash) -> Result<Vec<u8>> {
        std::fs::read(self.path(h)).with_context(|| format!("chunk {h:?} is missing"))
    }

    pub fn read(&self, h: &Hash) -> Result<Vec<u8>> {
        let d = unpack(&self.read_zstd(h)?)?;
        ensure!(Hash::of(&d) == *h, "chunk {h:?} is damaged on disk");
        Ok(d)
    }

    /// Removes every chunk that isn't in use. Returns how many, and their bytes. Chunks younger than an hour stay,
    /// because an import may be about to refer to them.
    pub fn collect(&self, live: &HashSet<Hash>, spare: std::time::Duration) -> Result<(u64, u64)> {
        let (mut n, mut bytes) = (0, 0);
        for d in std::fs::read_dir(&self.root)?.flatten() {
            let Ok(files) = std::fs::read_dir(d.path()) else { continue };
            for f in files.flatten() {
                let name = format!("{}{}", d.file_name().to_string_lossy(), f.file_name().to_string_lossy());
                let Some(h) = Hash::parse(&name) else { continue };
                let m = f.metadata()?;
                if !live.contains(&h) && m.modified()?.elapsed().unwrap_or_default() >= spare {
                    std::fs::remove_file(f.path())?;
                    (n, bytes) = (n + 1, bytes + m.len());
                }
            }
        }
        Ok((n, bytes))
    }

    /// Bytes on disk.
    pub fn size(&self) -> u64 {
        let dirs = std::fs::read_dir(&self.root).into_iter().flatten().flatten();
        dirs.flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten()).filter_map(|f| f.metadata().ok()).map(|m| m.len()).sum()
    }
}

/// Largest chunk anyone may send.
const MAX: usize = 16 << 20;

/// Unpacks a chunk that came from elsewhere, and checks it.
pub fn open_chunk(h: &Hash, z: &[u8]) -> Result<Vec<u8>> {
    let d = unpack(z)?;
    ensure!(Hash::of(&d) == *h, "a chunk isn't what it claims to be");
    Ok(d)
}

fn unpack(z: &[u8]) -> Result<Vec<u8>> {
    match zstd::bulk::decompress(z, MAX) {
        Ok(d) => Ok(d),
        Err(e) => bail!("a chunk can't be unpacked: {e}"),
    }
}
