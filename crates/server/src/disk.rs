//! Small files of JSON that hold what the server remembers.

use std::{io::Write, path::Path};

use anyhow::Result;
use serde::{Serialize, de::DeserializeOwned};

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
