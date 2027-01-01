//! What the overlay says, in words.

use std::any::Any;

use dmfl_sdk::{Cx, Logic, scene::Value};
use lift::{ClientId, Machine};

use super::Ask;
use crate::overlay::Tick;

struct Overlay {
    me: ClientId,
}

pub fn make(me: ClientId) -> Box<dyn Logic> {
    Box::new(Overlay { me })
}

/// Bytes a second.
fn rate(b: u64) -> String {
    match b {
        0..1_000 => "0".into(),
        1_000..1_000_000 => format!("{} KB/s", b / 1_000),
        1_000_000..100_000_000 => format!("{:.1} MB/s", b as f64 / 1e6),
        _ => format!("{} MB/s", b / 1_000_000),
    }
}

/// Memory is counted in other units than drives.
fn gb(used: u64, all: u64, unit: f64) -> String {
    format!("{:.1} / {:.0} GB", used as f64 / unit, all as f64 / unit)
}

fn part(a: u64, b: u64) -> f32 {
    if b == 0 { 0.0 } else { 100.0 * a as f32 / b as f32 }
}

/// What a row says of one computer, and how full its bar is.
type Cell = (String, Option<f32>);

const MEMORY: f64 = (1u64 << 30) as f64;

fn cells(m: &Machine) -> [Cell; 7] {
    let join = |v: Vec<Option<String>>| v.into_iter().flatten().collect::<Vec<_>>().join("  ");
    let heat = |t: Option<f32>| t.map(|t| format!("{t:.0}°"));
    let g = m.gpu.clone().unwrap_or_default();
    let gpu = join(vec![g.busy.map(|b| format!("{b:.0}%")), heat(g.temp), g.watts.map(|w| format!("{w:.0} W"))]);
    [
        (join(vec![Some(format!("{:.0}%", m.cpu)), heat(m.cpu_temp), Some(format!("top core {:.0}%", m.core))]), Some(m.cpu)),
        (gb(m.ram_used, m.ram_total, MEMORY), Some(part(m.ram_used, m.ram_total))),
        (gpu, g.busy),
        g.memory.map_or((String::new(), None), |(a, b)| (gb(a, b, MEMORY), Some(part(a, b)))),
        (format!("R {}  W {}", rate(m.disk_read), rate(m.disk_write)), Some(m.disk_busy)),
        (gb(m.disk_used, m.disk_total, 1e9), Some(part(m.disk_used, m.disk_total))),
        (format!("↓ {}  ↑ {}", rate(m.net_in), rate(m.net_out)), None),
    ]
}

const ROWS: [&str; 7] = ["CPU", "RAM", "GPU", "VRAM", "Drive", "Space", "Net"];

fn show(cx: &mut Cx, t: &Tick) {
    let pc = t.pc.as_ref();
    let none: [Cell; 7] = Default::default();
    let (a, b) = (cells(&t.server), pc.map_or(none, |p| cells(&p.machine)));
    let cell = |c: Cell| {
        let text = if c.0.is_empty() { "–".to_string() } else { c.0 };
        Value::map([("text", Value::from(text)), ("bar", c.1.is_some().into()), ("part", (c.1.unwrap_or(0.0).round() as u64).into())])
    };
    let rows = ROWS.iter().zip(a.into_iter().zip(b)).map(|(n, (a, b))| Value::map([("name", Value::from(*n)), ("server", cell(a)), ("pc", cell(b))]));
    cx.set("rows", Value::list(rows));
    cx.set("pc", t.name.as_str());
    let screen = pc.and_then(|p| p.screen.as_ref());
    let hz = screen.map_or(0, |s| (s.rate as f64 / 1000.0).round() as u64);
    cx.set("fps", screen.map_or("–".into(), |s| format!("{:.0}", s.drawn.unwrap_or(s.shown))));
    cx.set("of", screen.map_or(if pc.is_some() { "measuring" } else { "this PC doesn't answer" }.into(), |s| match s.drawn {
        Some(_) => format!("fps of {}, {:.0} on the screen of {hz} Hz", t.front, s.shown),
        None => format!("fps on the screen of {hz} Hz"),
    }));
    let how = |s: &lift::Screen| match (s.vrr, s.direct) {
        (true, true) => ", VRR, direct",
        (true, false) => ", VRR",
        (false, true) => ", direct",
        _ => "",
    };
    cx.set("pace", screen.filter(|s| s.drawn.is_some()).map_or(String::new(), |s| format!("longest gap {:.1} ms, shown after {:.1} ms{}", s.gap, s.wait, how(s))));
    let gpu = |m: &Machine| m.gpu.as_ref().and_then(|g| g.busy).map_or(String::new(), |b| format!(", GPU {b:.0}%"));
    let brief = |m: &Machine| format!("CPU {:.0}%{}", m.cpu, gpu(m));
    let here = pc.map_or(String::new(), |p| format!("This PC: {}.  ", brief(&p.machine)));
    cx.set("brief", format!("{here}Server: {}.  ↓ {}", brief(&t.server), rate(t.wire.0)));
    let air = t.air.map_or("Wi-Fi".into(), |a| format!("{:.0} Mbit/s", a.mbit));
    let signal = pc.and_then(|p| p.machine.signal).map_or(String::new(), |s| format!(", {air} at {s:.0} dBm"));
    let lost = if t.lost > 0 { format!(", {} lost", t.lost) } else { String::new() };
    cx.set("link", format!("↓ {}  ↑ {}, {:.1} ms{signal}{lost}", rate(t.wire.0), rate(t.wire.1), pc.map_or(0.0, |p| p.reads.rtt)));
    let f = &t.flow;
    cx.set("flow", format!("programs {}, files {}, saved {}, windows {}", rate(f.programs), rate(f.files), rate(f.saved), rate(f.windows)));
    let waits = pc.map(|p| p.reads).filter(|r| r.waits > 0).map_or("No app waited for the server".into(), |r| format!("Apps waited {} times for the server, at most {:.0} ms", r.waits, r.longest));
    cx.set("waits", waits);
    let name = |n: &str| n.rsplit('/').next().unwrap_or(n).to_string();
    // Always as many lines, or everything below would jump.
    let mut names: Vec<_> = f.names.iter().filter(|n| n.1 >= 1000).take(3).map(|(n, b)| (name(n), rate(*b))).collect();
    names.resize(3, Default::default());
    cx.set("names", Value::list(names.into_iter().map(|(n, b)| Value::map([("name", Value::from(n)), ("rate", b.into())]))));
    cx.set("log", t.log.as_str());
}

impl Logic for Overlay {
    fn call(&mut self, cx: &mut Cx, func: &str, _: &[Value], _: u32) {
        if func == "close" {
            cx.ask(Ask::NoOverlay(self.me));
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        if let Ok(t) = e.downcast::<Tick>() {
            show(cx, &t);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rates_are_short() {
        assert_eq!([0, 999, 12_345, 3_456_789, 234_567_890].map(rate), ["0", "0", "12 KB/s", "3.5 MB/s", "234 MB/s"]);
    }
}
