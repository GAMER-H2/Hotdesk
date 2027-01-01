//! The overlay: how busy the server and a PC are, and what goes from one to the other. An admin sees it above
//! everything else, and as long as it is open, every second of it is written to a file in their home folder.

use std::{
    collections::HashMap,
    fs,
    io::Write,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use lift::{Air, ClientId, Figures, Gpu, Login, Machine, Shell, ToClient, quinn::Connection};

use crate::{logins::{self, As}, session::Server};

/// Where the files go, in the home folder.
const FOLDER: &str = "Performance";
/// A PC that is gone may come back to it for so long.
const AWAY: Duration = Duration::from_secs(60);
/// Figures that are older say nothing about now.
const OLD: Duration = Duration::from_millis(2500);
/// Files that are named.
const NAMES: usize = 4;

/// What was sent to a PC since someone last looked.
#[derive(Default)]
pub struct Traffic {
    /// Bytes of programs, and of files in the home folder both ways.
    pub programs: AtomicU64,
    pub files: AtomicU64,
    pub saved: AtomicU64,
    /// What of those files didn't have to be sent, because they were compressed on the way.
    pub shrunk: AtomicU64,
    /// Of windows that the server draws.
    pub windows: AtomicU64,
    requests: AtomicU32,
    /// Microseconds.
    slowest: AtomicU64,
    /// Whether anyone wants to know the names.
    watched: AtomicBool,
    names: Mutex<HashMap<String, u64>>,
}

/// The same, so much a second.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Flow {
    pub programs: u64,
    pub files: u64,
    pub saved: u64,
    pub shrunk: u64,
    pub windows: u64,
    pub requests: u32,
    /// Milliseconds the server took for an answer at most.
    pub slowest: f32,
    /// The largest first.
    pub names: Vec<(String, u64)>,
}

impl Traffic {
    /// Something that was sent or saved. The name is only worked out if someone wants it.
    pub fn count(&self, what: &AtomicU64, bytes: usize, name: impl FnOnce() -> Option<String>) {
        what.fetch_add(bytes as u64, Relaxed);
        if self.watched.load(Relaxed)
            && let Some(n) = name()
        {
            *self.names.lock().unwrap().entry(n).or_default() += bytes as u64;
        }
    }

    pub fn answered(&self, since: Instant) {
        self.requests.fetch_add(1, Relaxed);
        self.slowest.fetch_max(since.elapsed().as_micros() as u64, Relaxed);
    }

    fn take(&self, secs: f64) -> Flow {
        let rate = |n: u64| (n as f64 / secs) as u64;
        let get = |n: &AtomicU64| rate(n.swap(0, Relaxed));
        let mut names: Vec<(String, u64)> = std::mem::take(&mut *self.names.lock().unwrap()).into_iter().map(|(n, b)| (n, rate(b))).collect();
        names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        names.truncate(NAMES);
        Flow {
            programs: get(&self.programs),
            files: get(&self.files),
            saved: get(&self.saved),
            shrunk: get(&self.shrunk),
            windows: get(&self.windows),
            requests: (self.requests.swap(0, Relaxed) as f64 / secs).round() as u32,
            slowest: self.slowest.swap(0, Relaxed) as f32 / 1000.0,
            names,
        }
    }
}

/// One second.
#[derive(Clone, Debug, Default)]
pub struct Tick {
    pub server: Machine,
    /// `None` if the PC said nothing.
    pub pc: Option<Figures>,
    pub flow: Flow,
    /// Everything between the two, with what it takes to send it: to the PC and back, in bytes a second.
    pub wire: (u64, u64),
    /// Packets that were sent in vain.
    pub lost: u64,
    /// The PC, and the window in front there.
    pub name: String,
    pub front: String,
    /// Where this is written, as people write it.
    pub log: String,
    pub air: Option<Air>,
}

/// Names of the columns and what is in them.
type Row = Vec<(String, String)>;

fn machine(who: &str, m: Option<&Machine>, out: &mut Row) {
    let gpu = m.and_then(|m| m.gpu.as_ref());
    let mut put = |k: &str, v: Option<f64>| out.push((format!("{who}_{k}"), v.map(|v| format!("{v:.1}")).unwrap_or_default()));
    let of = |f: &dyn Fn(&Machine) -> f64| m.map(f);
    let card = |f: &dyn Fn(&Gpu) -> Option<f32>| gpu.and_then(f).map(f64::from);
    put("cpu_percent", of(&|m| m.cpu as f64));
    put("busiest_core_percent", of(&|m| m.core as f64));
    put("cpu_celsius", m.and_then(|m| m.cpu_temp).map(f64::from));
    put("ram_used_mb", of(&|m| m.ram_used as f64 / 1e6));
    put("ram_total_mb", of(&|m| m.ram_total as f64 / 1e6));
    put("gpu_percent", card(&|g| g.busy));
    put("gpu_celsius", card(&|g| g.temp));
    put("gpu_watts", card(&|g| g.watts));
    put("vram_used_mb", gpu.and_then(|g| g.memory).map(|m| m.0 as f64 / 1e6));
    put("vram_total_mb", gpu.and_then(|g| g.memory).map(|m| m.1 as f64 / 1e6));
    put("disk_read_mb_s", of(&|m| m.disk_read as f64 / 1e6));
    put("disk_write_mb_s", of(&|m| m.disk_write as f64 / 1e6));
    put("disk_busy_percent", of(&|m| m.disk_busy as f64));
    put("disk_used_gb", of(&|m| m.disk_used as f64 / 1e9));
    put("disk_total_gb", of(&|m| m.disk_total as f64 / 1e9));
    put("net_in_mb_s", of(&|m| m.net_in as f64 / 1e6));
    put("net_out_mb_s", of(&|m| m.net_out as f64 / 1e6));
}

impl Tick {
    fn row(&self) -> Row {
        let mut out = vec![("time".into(), chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()), ("window_in_front".into(), self.front.clone())];
        let num = |k: &str, v: Option<f64>| (k.to_string(), v.map(|v| format!("{v:.1}")).unwrap_or_default());
        let screen = self.pc.as_ref().and_then(|p| p.screen.as_ref());
        let of = |f: &dyn Fn(&lift::Screen) -> f64| screen.map(f);
        out.extend([
            num("fps_of_app", screen.and_then(|s| s.drawn).map(f64::from)),
            num("fps_of_screen", of(&|s| s.shown as f64)),
            num("screen_hz", of(&|s| s.rate as f64 / 1000.0)),
            num("longest_gap_ms", of(&|s| s.gap as f64)),
            num("longest_wait_for_screen_ms", of(&|s| s.wait as f64)),
            num("longest_compose_ms", of(&|s| s.compose as f64)),
        ]);
        let yes = |k: &str, v: Option<bool>| (k.to_string(), v.map(|v| if v { "1" } else { "0" }).unwrap_or_default().into());
        out.extend([yes("vrr", screen.map(|s| s.vrr)), yes("direct", screen.map(|s| s.direct))]);
        machine("server", Some(&self.server), &mut out);
        machine("pc", self.pc.as_ref().map(|p| &p.machine), &mut out);
        let (f, mb) = (&self.flow, |b: u64| Some(b as f64 / 1e6));
        let reads = self.pc.as_ref().map(|p| p.reads);
        out.extend([
            num("pc_wifi_dbm", self.pc.as_ref().and_then(|p| p.machine.signal).map(f64::from)),
            num("pc_wifi_link_mbit_s", self.air.map(|a| a.mbit as f64)),
            num("pc_wifi_mhz", self.air.map(|a| a.mhz as f64)),
            num("to_pc_mb_s", mb(self.wire.0)),
            num("from_pc_mb_s", mb(self.wire.1)),
            ("lost_packets".into(), self.lost.to_string()),
            num("round_trip_ms", reads.map(|r| r.rtt as f64)),
            num("programs_mb_s", mb(f.programs)),
            num("files_mb_s", mb(f.files)),
            num("saved_mb_s", mb(f.saved)),
            num("not_sent_as_compressed_mb_s", mb(f.shrunk)),
            num("windows_mb_s", mb(f.windows)),
            ("requests_s".into(), f.requests.to_string()),
            num("slowest_answer_ms", Some(f.slowest as f64)),
            num("read_on_pc_mb_s", reads.and_then(|r| mb(r.here))),
            num("read_from_server_mb_s", reads.and_then(|r| mb(r.fetched))),
            ("waits_for_server".into(), reads.map(|r| r.waits.to_string()).unwrap_or_default()),
            num("longest_wait_for_server_ms", reads.map(|r| r.longest as f64)),
            ("being_sent".into(), f.names.iter().map(|(n, b)| format!("{n} {:.1}", *b as f64 / 1e6)).collect::<Vec<_>>().join("; ")),
        ]);
        out
    }
}

/// One line of a table, as spreadsheets read it.
fn line(all: impl Iterator<Item = String>) -> String {
    let cell = |s: String| {
        // A name that looks like a formula must stay a name.
        let s = if s.starts_with(['=', '+', '@']) { format!("'{s}") } else { s };
        if s.contains([',', '"', '\n']) { format!("\"{}\"", s.replace('"', "\"\"")) } else { s }
    };
    all.map(cell).collect::<Vec<_>>().join(",") + "\n"
}

/// An overlay that is open.
struct Open {
    login: String,
    file: fs::File,
    log: String,
    figures: Option<(Instant, Figures)>,
    air: Option<Air>,
    /// When the PC was last there.
    here: Instant,
    /// The connection, and what had gone over it.
    wire: (usize, u64, u64, u64),
}

#[derive(Default)]
pub struct Overlays {
    open: HashMap<ClientId, Open>,
    /// Someone measures.
    running: bool,
}

/// Makes the file, which belongs to whoever looks.
fn log(l: &Login, pc: &str) -> Result<(fs::File, String)> {
    let _them = As::new(l);
    let dir = Path::new(&l.home).join(FOLDER);
    if !dir.is_dir() {
        fs::create_dir(&dir).with_context(|| format!("making the folder {FOLDER}"))?;
    }
    let pc: String = pc.chars().map(|c| if c == '/' || c.is_control() { '-' } else { c }).collect();
    let now = chrono::Local::now().format("%Y-%m-%d %H.%M.%S");
    for n in 1.. {
        let name = if n == 1 { format!("{now} {pc}.csv") } else { format!("{now} {pc} {n}.csv") };
        match fs::File::options().create_new(true).append(true).open(dir.join(&name)) {
            Ok(mut f) => {
                f.write_all(line(Tick::default().row().into_iter().map(|c| c.0)).as_bytes())?;
                return Ok((f, format!("~/{FOLDER}/{name}")));
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e).with_context(|| format!("writing to {FOLDER}")),
        }
    }
    unreachable!("some number is free")
}

fn sent(c: &Connection) -> (usize, u64, u64, u64) {
    let s = c.stats();
    (c.stable_id(), s.udp_tx.bytes, s.udp_rx.bytes, s.path.lost_packets)
}

impl Server {
    fn login_of(&self, c: ClientId) -> Option<String> {
        self.desk.lock().unwrap().logins.get(&c).cloned()
    }

    /// Opens it, or closes it if it is there.
    pub fn toggle_overlay(&self, c: ClientId) {
        if self.overlays.lock().unwrap().open.contains_key(&c) {
            return self.close_overlay(c);
        }
        let Some(login) = self.login_of(c).and_then(|l| logins::find(&l)).filter(|l| logins::is_admin(&l.name)) else {
            return self.mention("Not allowed", "Only logins that can use sudo may see how busy the server is.");
        };
        if !self.has(c, "figures") {
            return self.mention("Not shown", "This PC can't tell how busy it is. Update Hotdesk on it first.");
        }
        let name = self.desk.lock().unwrap().client(c).map(|c| c.name.clone()).unwrap_or_default();
        let (file, log) = match log(&login, &name) {
            Ok(l) => l,
            Err(e) => return self.notice("Not shown", &format!("It can't be written down: {e:#}.")),
        };
        tracing::info!("{} looks at how busy {name} is, written to {log}", login.name);
        self.traffic(c).watched.store(true, Relaxed);
        let start = {
            let mut o = self.overlays.lock().unwrap();
            o.open.insert(c, Open { login: login.name, file, log, figures: None, air: None, here: Instant::now(), wire: Default::default() });
            !std::mem::replace(&mut o.running, true)
        };
        if start {
            let s = self.weak.clone();
            hotdesk_meter::watch(Path::new("/home"), move |m| s.upgrade().is_some_and(|s| s.tick(m)));
        }
        self.send(c, ToClient::Overlay(true));
    }

    pub fn close_overlay(&self, c: ClientId) {
        self.overlays.lock().unwrap().open.remove(&c);
        self.traffic(c).watched.store(false, Relaxed);
        self.send(c, ToClient::Overlay(false));
    }

    /// Whether a PC that has just come should show it, which it may not know.
    pub fn has_overlay(&self, c: ClientId) -> bool {
        let login = self.login_of(c);
        let mut o = self.overlays.lock().unwrap();
        // It may belong to someone else by now.
        o.open.retain(|k, x| *k != c || Some(&x.login) == login.as_ref() && logins::is_admin(&x.login));
        o.open.contains_key(&c)
    }

    pub fn figures(&self, c: ClientId, f: Figures) {
        if let Some(o) = self.overlays.lock().unwrap().open.get_mut(&c) {
            o.figures = Some((Instant::now(), f));
        }
    }

    pub fn air(&self, c: ClientId, a: Option<Air>) {
        if let Some(o) = self.overlays.lock().unwrap().open.get_mut(&c) {
            o.air = a;
        }
    }

    /// A second is over. Returns whether anyone wants to know about the next one.
    fn tick(&self, server: Machine) -> bool {
        let mut shown = vec![];
        {
            // The same order everywhere: the desk is never asked while this is held.
            let who: HashMap<ClientId, (String, String)> = {
                let d = self.desk.lock().unwrap();
                let front = |c: &lift::Client| c.focus.and_then(|f| d.state.window(f)).map(|w| w.title.clone()).unwrap_or_default();
                d.state.clients.iter().map(|c| (c.id, (c.name.clone(), front(c)))).collect()
            };
            let wires: HashMap<ClientId, _> = self.links.lock().unwrap().iter().map(|(c, l)| (*c, sent(&l.0))).collect();
            let mut all = self.overlays.lock().unwrap();
            all.open.retain(|c, o| {
                let wire = wires.get(c);
                if wire.is_some() {
                    o.here = Instant::now();
                }
                let mut t = Tick { server: server.clone(), flow: self.traffic(*c).take(1.0), log: o.log.clone(), ..Tick::default() };
                (t.name, t.front) = who.get(c).cloned().unwrap_or_default();
                if let Some(w) = wire {
                    // A new connection counts from the start.
                    if o.wire.0 == w.0 {
                        t.wire = (w.1.saturating_sub(o.wire.1), w.2.saturating_sub(o.wire.2));
                        t.lost = w.3.saturating_sub(o.wire.3);
                    }
                    o.wire = *w;
                }
                t.pc = o.figures.as_ref().filter(|f| f.0.elapsed() < OLD).map(|f| f.1.clone());
                t.air = o.air.filter(|_| t.pc.is_some());
                let r = o.file.write_all(line(t.row().into_iter().map(|c| c.1)).as_bytes());
                if let Err(e) = &r {
                    tracing::warn!("{}: {e}", o.log);
                    t.log = format!("It can't be written down: {e}");
                }
                shown.push((*c, t));
                let keep = o.here.elapsed() < AWAY;
                if !keep {
                    self.traffic(*c).watched.store(false, Relaxed);
                }
                keep
            });
            all.running = !all.open.is_empty();
            if !all.running {
                return false;
            }
        }
        for (c, t) in shown {
            self.native_event(Shell::Overlay.instance(c), Box::new(t));
        }
        true
    }

    pub fn traffic(&self, c: ClientId) -> Arc<Traffic> {
        self.traffic.lock().unwrap().entry(c).or_default().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traffic_is_counted_and_named_only_if_wanted() {
        let t = Traffic::default();
        t.count(&t.files, 500, || panic!("nobody asked"));
        t.watched.store(true, Relaxed);
        for (n, b) in [("a", 100), ("b", 700), ("a", 900), ("c", 1), ("d", 2), ("e", 3)] {
            t.count(&t.files, b, || Some(n.into()));
        }
        t.answered(Instant::now());
        let f = t.take(2.0);
        assert_eq!((f.files, f.programs, f.names.len()), ((500 + 1706) / 2, 0, NAMES));
        assert_eq!(f.names[..2], [("a".to_string(), 500), ("b".to_string(), 350)]);
        assert_eq!(t.take(1.0), Flow::default());
    }

    #[test]
    fn a_line_has_as_many_cells_as_the_first() {
        let t = Tick { pc: Some(Figures { screen: Some(Default::default()), ..Default::default() }), front: "=a \"b\", c".into(), ..Default::default() };
        let (head, row): (Vec<_>, Vec<_>) = t.row().into_iter().unzip();
        assert_eq!(Tick::default().row().into_iter().map(|c| c.0).collect::<Vec<_>>(), head);
        assert!(line(row.into_iter()).contains(",\"'=a \"\"b\"\", c\","));
    }
}
