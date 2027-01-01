//! How busy this computer is, from what Linux tells in `/proc` and `/sys`.

use std::{
    fs,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use lift::{Air, Gpu, Machine};

/// Looks at the graphics card in a second, whose driver only tells about the moment.
const LOOKS: u32 = 5;
const SECTOR: u64 = 512;

fn read(p: impl AsRef<Path>) -> Option<String> {
    fs::read_to_string(p).ok().map(|t| t.trim().into())
}

fn number(p: impl AsRef<Path>) -> Option<f64> {
    read(p)?.parse().ok()
}

fn folder(p: impl AsRef<Path>) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = fs::read_dir(p).into_iter().flatten().flatten().map(|e| e.path()).collect();
    v.sort();
    v
}

fn name(p: &Path) -> &str {
    p.file_name().and_then(|n| n.to_str()).unwrap_or_default()
}

/// Time that every core, and all of them together at first, was busy, and all the time there was.
fn cores(stat: &str) -> Vec<(u64, u64)> {
    let one = |l: &str| {
        let t: Vec<u64> = l.split_whitespace().skip(1).take(8).filter_map(|n| n.parse().ok()).collect();
        let (all, idle) = (t.iter().sum::<u64>(), t.get(3)? + t.get(4)?);
        Some((all - idle, all))
    };
    stat.lines().take_while(|l| l.starts_with("cpu")).filter_map(one).collect()
}

/// Used and there.
fn memory(info: &str) -> (u64, u64) {
    let get = |k: &str| info.lines().find_map(|l| l.strip_prefix(k)?.trim().trim_end_matches(" kB").parse::<u64>().ok()).unwrap_or(0) * 1024;
    let all = get("MemTotal:");
    (all.saturating_sub(get("MemAvailable:")), all)
}

/// Bytes read and written, and milliseconds with something to do, of one drive or of all real ones.
fn drive(stats: &str, which: Option<&str>) -> [u64; 3] {
    let mut sum = [0; 3];
    for l in stats.lines() {
        let f: Vec<&str> = l.split_whitespace().collect();
        let Some(n) = f.get(2) else { continue };
        let wanted = match which {
            Some(w) => w == *n,
            None => !["loop", "ram", "zram", "dm-", "md", "sr"].iter().any(|s| n.starts_with(s)) && Path::new("/sys/block").join(n).exists(),
        };
        let get = |i: usize| f.get(i).and_then(|n| n.parse::<u64>().ok()).unwrap_or(0);
        if wanted {
            sum = [sum[0] + get(5) * SECTOR, sum[1] + get(9) * SECTOR, sum[2].max(get(12))];
        }
    }
    sum
}

/// The drive that holds a folder, if it is a real one.
fn drive_of(mounts: &str, at: &Path) -> Option<String> {
    let one = |l: &str| {
        let (left, right) = l.split_once(" - ")?;
        let (at, from) = (left.split(' ').nth(4)?, right.split(' ').nth(1)?);
        Some((PathBuf::from(at), from.to_string()))
    };
    let m = mounts.lines().filter_map(one).filter(|m| at.starts_with(&m.0)).max_by_key(|m| m.0.as_os_str().len())?;
    let dev = fs::canonicalize(&m.1).unwrap_or(m.1.into());
    let node = fs::canonicalize(Path::new("/sys/class/block").join(name(&dev))).ok()?;
    let whole = if node.join("partition").exists() { node.parent()? } else { &node };
    Some(name(whole).into())
}

/// Bytes received and sent. Cards that are really there count, or in a container whatever it has.
fn network(dev: &str, real: impl Fn(&str) -> bool) -> (u64, u64) {
    let one = |l: &str| {
        let (n, rest) = l.split_once(':')?;
        let f: Vec<u64> = rest.split_whitespace().filter_map(|n| n.parse().ok()).collect();
        Some((n.trim().to_string(), *f.first()?, *f.get(8)?))
    };
    let all: Vec<_> = dev.lines().filter_map(one).filter(|n| n.0 != "lo").collect();
    let any = all.iter().any(|n| real(&n.0));
    all.iter().filter(|n| !any || real(&n.0)).fold((0, 0), |s, n| (s.0 + n.1, s.1 + n.2))
}

fn signal(wireless: &str) -> Option<f32> {
    let level = wireless.lines().nth(2)?.split_whitespace().nth(3)?;
    level.trim_end_matches('.').parse().ok().filter(|n| *n < 0.0)
}

/// What the Wi-Fi is set to, if this computer uses one.
pub fn air() -> Option<Air> {
    let all = read("/proc/net/wireless")?;
    let card = all.lines().nth(2)?.split_once(':')?.0.trim();
    // Requests of Linux's older interface: 16 bytes for the name of the card, and 16 for the answer.
    let ask = |what: u32| {
        let mut r = [0u8; 32];
        r.get_mut(..card.len()).filter(|n| n.len() < 16)?.copy_from_slice(card.as_bytes());
        let s = std::net::UdpSocket::bind("127.0.0.1:0").ok()?;
        // Safety: these requests are of this size, and the kernel keeps nothing of it.
        let done = unsafe { libc::ioctl(s.as_raw_fd(), what as _, r.as_mut_ptr()) };
        (done == 0).then(|| (i32::from_ne_bytes(r[16..20].try_into().unwrap()), i16::from_ne_bytes(r[20..22].try_into().unwrap())))
    };
    const RATE: u32 = 0x8b21;
    const FREQUENCY: u32 = 0x8b05;
    let (rate, _) = ask(RATE)?;
    let (m, e) = ask(FREQUENCY)?;
    Some(Air { mbit: rate as f32 / 1e6, mhz: (m as f64 * 10f64.powi(e.into()) / 1e6) as u32 })
}

fn sensor(hwmon: &Path, names: &[&str]) -> Option<PathBuf> {
    folder(hwmon).into_iter().find(|h| names.is_empty() || read(h.join("name")).is_some_and(|n| names.contains(&n.as_str())))
}

/// A graphics card, and what there is of it to read.
struct Card {
    /// A share in percent.
    busy: Option<PathBuf>,
    /// Milliseconds that each of its parts slept, for drivers that tell no share.
    asleep: Vec<PathBuf>,
    hwmon: Option<PathBuf>,
    at: PathBuf,
}

impl Card {
    fn all(drm: &Path) -> Vec<Self> {
        let real = |p: &PathBuf| name(p).strip_prefix("card").is_some_and(|n| n.parse::<u32>().is_ok());
        let one = |p: PathBuf| {
            let at = p.join("device");
            let parts = |dir: PathBuf, file: &str| folder(dir).into_iter().map(|g| g.join(file)).filter(|f| f.exists()).collect::<Vec<_>>();
            let mut asleep = parts(p.join("gt"), "rc6_residency_ms");
            for tile in folder(&at).into_iter().filter(|t| name(t).starts_with("tile")) {
                asleep.extend(parts(tile, "gtidle/idle_residency_ms"));
            }
            Self { busy: Some(at.join("gpu_busy_percent")).filter(|f| f.exists()), asleep, hwmon: sensor(&at.join("hwmon"), &[]), at }
        };
        folder(drm).into_iter().filter(real).map(one).collect()
    }

    fn memory(&self) -> Option<(u64, u64)> {
        let get = |f: &str| number(self.at.join(f)).map(|n| n as u64);
        Some((get("mem_info_vram_used")?, get("mem_info_vram_total")?))
    }

    fn sensor(&self, f: &str) -> Option<f64> {
        number(self.hwmon.as_ref()?.join(f))
    }

    fn slept(&self) -> Vec<f64> {
        self.asleep.iter().map(|f| number(f).unwrap_or(0.0)).collect()
    }
}

/// What only counts up, as it was at one time.
#[derive(Default)]
struct Counted {
    cores: Vec<(u64, u64)>,
    drive: [u64; 3],
    network: (u64, u64),
    slept: Vec<f64>,
    /// Millionths of a joule.
    energy: Option<f64>,
}

pub struct Meter {
    /// Whose drive is meant.
    folder: PathBuf,
    drive: Option<String>,
    card: Option<Card>,
    cpu: Option<PathBuf>,
    before: Counted,
    then: Instant,
}

impl Meter {
    /// For the drive that this folder is on, and the graphics card with the most memory.
    pub fn new(folder: &Path) -> Self {
        let cards = Card::all(Path::new("/sys/class/drm"));
        let card = cards.into_iter().max_by_key(|c| (c.memory().map_or(0, |m| m.1), c.busy.is_some() || !c.asleep.is_empty()));
        let mut m = Self {
            folder: folder.into(),
            drive: read("/proc/self/mountinfo").and_then(|t| drive_of(&t, folder)),
            card,
            cpu: sensor(Path::new("/sys/class/hwmon"), &["k10temp", "zenpower", "coretemp", "cpu_thermal"]),
            before: Counted::default(),
            then: Instant::now(),
        };
        m.before = m.count();
        m
    }

    fn count(&self) -> Counted {
        let get = |p: &str| fs::read_to_string(p).unwrap_or_default();
        Counted {
            cores: cores(&get("/proc/stat")),
            drive: drive(&get("/proc/diskstats"), self.drive.as_deref()),
            network: network(&get("/proc/net/dev"), |n| Path::new("/sys/class/net").join(n).join("device").exists()),
            slept: self.card.as_ref().map(Card::slept).unwrap_or_default(),
            energy: self.card.as_ref().and_then(|c| c.sensor("energy1_input")),
        }
    }

    /// Waits for a second, and tells what happened in it.
    pub fn next(&mut self) -> Machine {
        let mut busy = vec![];
        for _ in 0..LOOKS {
            std::thread::sleep(Duration::from_secs(1) / LOOKS);
            busy.extend(self.card.as_ref().and_then(|c| number(c.busy.as_ref()?)));
        }
        let now = self.count();
        let t = self.then.elapsed().as_secs_f64();
        self.then = Instant::now();
        let old = std::mem::replace(&mut self.before, now);
        let new = &self.before;
        let rate = |a: u64, b: u64| (b.saturating_sub(a) as f64 / t) as u64;
        let share = |(a, b): (&(u64, u64), &(u64, u64))| 100.0 * b.0.saturating_sub(a.0) as f32 / b.1.saturating_sub(a.1).max(1) as f32;
        let shares: Vec<f32> = old.cores.iter().zip(&new.cores).map(share).collect();
        let ram = memory(&read("/proc/meminfo").unwrap_or_default());
        let room = rustix::fs::statvfs(&self.folder).ok();
        let gpu = self.card.as_ref().map(|c| {
            let awake = old.slept.iter().zip(&new.slept).map(|(a, b)| (100.0 - (b - a) / t / 10.0).clamp(0.0, 100.0) as f32).reduce(f32::max);
            let drawn = old.energy.zip(new.energy).map(|(a, b)| (b - a) / t / 1e6);
            let milli = |f: &str| c.sensor(f).map(|n| (n / 1e3) as f32);
            Gpu {
                busy: if busy.is_empty() { awake } else { Some((busy.iter().sum::<f64>() / busy.len() as f64) as f32) },
                temp: milli("temp1_input"),
                watts: c.sensor("power1_average").or_else(|| c.sensor("power1_input")).map(|n| n / 1e6).or(drawn).map(|w| w.max(0.0) as f32),
                memory: c.memory(),
            }
        });
        Machine {
            cpu: shares.first().copied().unwrap_or(0.0),
            core: shares.iter().skip(1).copied().fold(0.0, f32::max),
            cpu_temp: self.cpu.as_ref().and_then(|h| number(h.join("temp1_input"))).map(|n| (n / 1e3) as f32),
            ram_used: ram.0,
            ram_total: ram.1,
            gpu: gpu.filter(|g| *g != Gpu::default()),
            disk_read: rate(old.drive[0], new.drive[0]),
            disk_write: rate(old.drive[1], new.drive[1]),
            net_in: rate(old.network.0, new.network.0),
            net_out: rate(old.network.1, new.network.1),
            disk_busy: (new.drive[2].saturating_sub(old.drive[2]) as f64 / t / 10.0).min(100.0) as f32,
            disk_used: room.as_ref().map_or(0, |r| (r.f_blocks - r.f_bfree) * r.f_frsize),
            disk_total: room.as_ref().map_or(0, |r| r.f_blocks * r.f_frsize),
            signal: signal(&read("/proc/net/wireless").unwrap_or_default()),
        }
    }
}

/// Measures every second in a thread of its own, until `to` says that nobody listens any more.
pub fn watch(folder: &Path, mut to: impl FnMut(Machine) -> bool + Send + 'static) {
    let folder = folder.to_path_buf();
    std::thread::spawn(move || {
        let mut m = Meter::new(&folder);
        while to(m.next()) {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_linux_tells_is_understood() {
        let c = cores("cpu  30 0 20 140 10 0 0 0 0 0\ncpu0 25 0 20 50 5 0 0 0 0 0\ncpu1 5 0 0 90 5 0 0 0 0 0\nintr 1 2");
        assert_eq!(c, [(50, 200), (45, 100), (5, 100)]);
        assert_eq!(memory("MemTotal:       1000 kB\nMemFree: 1 kB\nMemAvailable:    400 kB"), (600 * 1024, 1000 * 1024));
        let d = "   8 0 sda 1 2 10 4 5 6 20 8 0 900 0\n   8 1 sda1 1 2 99 4 5 6 99 8 0 99 0\n";
        assert_eq!(drive(d, Some("sda")), [5120, 10240, 900]);
        let n = "Inter-|   Receive |\n face |bytes packets\n    lo: 9 0 0 0 0 0 0 0 9 0\n  eth0: 100 1 0 0 0 0 0 0 200 2\n  veth: 7 1 0 0 0 0 0 0 7 2";
        assert_eq!(network(n, |n| n == "eth0"), (100, 200));
        assert_eq!(network(n, |_| false), (107, 207));
        let w = "Inter-| sta-|   Quality        |\n face | tus | link level noise |\n wlan0: 0000   54.  -56.  -256        0\n";
        assert_eq!((signal(w), signal("a\nb\n")), (Some(-56.0), None));
    }

    #[test]
    fn cards_tell_what_their_driver_knows() {
        let t = std::env::temp_dir().join(format!("hotdesk-meter-{}", std::process::id()));
        let put = |p: &str, v: &str| {
            fs::create_dir_all(t.join(p).parent().unwrap()).unwrap();
            fs::write(t.join(p), v).unwrap();
        };
        put("card0/device/gpu_busy_percent", "87\n");
        put("card0/device/mem_info_vram_used", "1000\n");
        put("card0/device/mem_info_vram_total", "4000\n");
        put("card0/device/hwmon/hwmon3/temp1_input", "65000\n");
        put("card1/gt/gt0/rc6_residency_ms", "1234\n");
        put("card1/device/vendor", "0x8086\n");
        put("card0-DP-1/status", "connected\n");
        let all = Card::all(&t);
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].memory(), all[0].sensor("temp1_input"), number(all[0].busy.as_ref().unwrap())), (Some((1000, 4000)), Some(65000.0), Some(87.0)));
        assert_eq!((all[1].slept(), all[1].memory()), (vec![1234.0], None));
        fs::remove_dir_all(t).unwrap();
    }

    #[test]
    fn a_second_of_this_computer() {
        let m = Meter::new(Path::new("/")).next();
        assert!((0.0..=100.0).contains(&m.cpu) && m.core >= m.cpu * 0.9 && m.ram_used > 0 && m.ram_used < m.ram_total && m.disk_used < m.disk_total, "{m:?}");
        println!("{m:#?}");
    }
}
