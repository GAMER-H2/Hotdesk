//! Compares chunk sizes on two versions of an app: `cuts OLD NEW`. The results are in `docs/decisions/03-chunk-size.md`.

use std::{collections::HashMap, path::Path, sync::Mutex, time::Instant};

use hotdesk_store::{Cut, Index, scan};

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    println!("{:>8} {:>8} {:>9} {:>11} {:>12} {:>13} {:>8}", "average", "chunks", "manifest", "stored MiB", "update MiB", "of it fetched", "seconds");
    for kib in [64, 128, 256, 512, 1024] {
        let mib = |n: u64| n as f64 / 1048576.0;
        let seen = Mutex::new(HashMap::new());
        let read = |dir: &str| {
            let new = Mutex::new((0, 0));
            let r = scan(Path::new(dir), Cut::around(kib << 10), &Index::default(), &|_| false, &|h, d| {
                if seen.lock().unwrap().insert(h, ()).is_none() {
                    let z = zstd::bulk::compress(d, 3)?.len().min(d.len()) as u64;
                    let mut n = new.lock().unwrap();
                    *n = (n.0 + 1, n.1 + z);
                }
                Ok(())
            });
            r.map(|(m, _)| (m, new.into_inner().unwrap()))
        };
        let (_, old) = read(&args[0])?;
        let start = Instant::now();
        let (m, new) = read(&args[1])?;
        println!("{:>5} KiB {:>8} {:>5} KiB {:>11.1} {:>12.1} {:>12.1}% {:>8.2}", kib, old.0, m.encode().len() >> 10, mib(old.1), mib(new.1), 100.0 * new.1 as f64 / old.1 as f64, start.elapsed().as_secs_f64());
    }
    Ok(())
}
