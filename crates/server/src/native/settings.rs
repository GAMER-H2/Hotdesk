//! Settings of the PCs. The window is shared like any other, so it says which PC it is about.

use std::{any::Any, collections::BTreeSet, sync::Arc};

use dmfl_sdk::{Cx, Logic, scene::Value};
use lift::{ClientId, Content, Display, Mode, SoundChange, Storage};

use super::{Ask, ShellState, Sys};
use crate::{pcs::{Known, PcAsk}, web::Cmd};

const STORAGE: [(&str, Storage); 3] = [("memory", Storage::Memory), ("session", Storage::Session), ("keep", Storage::Keep)];

struct Settings {
    sys: Sys,
    /// The PC it shows, by default the one it was opened on.
    pc: Option<ClientId>,
    now: Option<Arc<ShellState>>,
}

pub fn make(sys: Sys) -> Box<dyn Logic> {
    Box::new(Settings { sys, pc: None, now: None })
}

/// Largest first, each once.
fn sizes(modes: &[Mode]) -> Vec<(u32, u32)> {
    let mut all: Vec<_> = modes.iter().map(|m| (m.w, m.h)).collect::<BTreeSet<_>>().into_iter().collect();
    all.sort_by_key(|s| std::cmp::Reverse((s.0 * s.1, s.0)));
    all
}

/// Fastest first.
fn rates(modes: &[Mode], size: (u32, u32)) -> Vec<u32> {
    let all: BTreeSet<u32> = modes.iter().filter(|m| (m.w, m.h) == size).map(|m| m.rate).collect();
    all.into_iter().rev().collect()
}

fn hertz(rate: u32) -> String {
    match rate % 1000 {
        0 => format!("{} Hz", rate / 1000),
        _ => format!("{:.2} Hz", rate as f32 / 1000.0),
    }
}

fn bytes(n: u64) -> String {
    match n {
        1_000_000_000.. => format!("{:.1} GB", n as f64 / 1e9),
        _ => format!("{} MB", n / 1_000_000),
    }
}

impl Settings {
    fn known(&self) -> Option<&Known> {
        self.now.as_ref()?.pcs.iter().find(|p| Some(p.client) == self.pc)
    }

    fn show(&mut self, cx: &mut Cx) {
        let Some(s) = self.now.clone() else { return };
        if !s.pcs.iter().any(|p| Some(p.client) == self.pc) {
            let window = s.desk.windows.iter().find(|w| w.content == Content::Native(self.sys.id)).map(|w| w.id);
            let opener = s.desk.clients.iter().find(|c| c.focus == window && s.pcs.iter().any(|p| p.client == c.id)).map(|c| c.id);
            self.pc = opener.or(s.pcs.first().map(|p| p.client));
        }
        let apps = s.desk.apps.iter().filter(|a| !a.native).map(|a| {
            Value::map([("id", Value::from(a.id.as_str())), ("name", a.name.as_str().into()), ("size", bytes(a.size).into())])
        });
        cx.set("apps", Value::list(apps));
        cx.set("jobs", Value::list(s.jobs.iter().map(|j| Value::map([("id", Value::from(j.0.as_str())), ("text", j.1.as_str().into())]))));
        let pick = |on: bool, id: Value, name: String| Value::map([("id", id), ("name", name.into()), ("on", on.into())]);
        cx.set("pcs", Value::list(s.pcs.iter().map(|p| pick(Some(p.client) == self.pc, p.client.into(), p.name.clone()))));
        let Some(k) = self.known() else {
            for n in ["monitors", "sizes", "rates", "scales", "outputs"] {
                cx.set(n, Value::list([]));
            }
            cx.set("storage", "");
            return cx.set("volume", Value::Null);
        };
        let st = k.local.storage;
        let id = |s: Storage| STORAGE.iter().find(|x| x.1 == s).map_or("", |x| x.0);
        cx.set("storage", st.map_or("", |s| id(s.next)));
        cx.set("later", st.is_some_and(|s| s.next != s.now));
        // A PC knows this a few seconds after it has started.
        cx.set("room", st.filter(|s| s.free > 0).map_or(String::new(), |s| {
            let place = if s.now == Storage::Memory { "of memory" } else { "on the drive" };
            format!("Programs take up {} {place} now, and {} is free.", bytes(s.used), bytes(s.free))
        }));
        let look = k.pc.look.as_ref();
        let m = look.and_then(|l| k.pc.monitors.iter().find(|m| m.id == l.monitor));
        cx.set("monitors", Value::list(k.pc.monitors.iter().map(|x| pick(m == Some(x), x.id.as_str().into(), if x.name == x.id { x.id.clone() } else { format!("{} ({})", x.name, x.id) }))));
        let (modes, mode) = (m.map_or(&[][..], |m| &m.modes), look.map(|l| l.mode));
        let size = mode.map(|m| (m.w, m.h));
        cx.set("sizes", Value::list(sizes(modes).into_iter().map(|x| pick(Some(x) == size, format!("{}x{}", x.0, x.1).into(), format!("{} × {}", x.0, x.1)))));
        cx.set("rates", Value::list(size.map(|s| rates(modes, s)).unwrap_or_default().into_iter().map(|r| pick(mode.is_some_and(|m| m.rate == r), (r as u64).into(), hertz(r)))));
        let scale = look.map_or(1.0, |l| l.scale);
        let auto = k.display.scale.is_none();
        let mut scales = vec![pick(auto, 0u64.into(), if auto { format!("Automatic ({:.0}%)", scale * 100.0) } else { "Automatic".into() })];
        scales.extend([100u64, 125, 150, 175, 200, 250, 300].map(|n| pick(!auto && (scale * 100.0).round() as u64 == n, n.into(), format!("{n}%"))));
        cx.set("scales", Value::list(if look.is_some() { scales } else { vec![] }));
        let sound = k.pc.sound.as_ref();
        cx.set("volume", sound.map_or(Value::Null, |x| (x.volume as u64).into()));
        cx.set("muted", sound.is_some_and(|x| x.muted));
        cx.set("outputs", Value::list(sound.iter().flat_map(|x| &x.outputs).map(|o| pick(sound.is_some_and(|x| x.output == o.id), o.id.as_str().into(), o.name.clone()))));
    }
}

impl Logic for Settings {
    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], viewer: u32) {
        let n = args.first().map_or(0.0, Value::num);
        let text = args.first().map(Value::text).unwrap_or_default();
        if func == "pc" {
            self.pc = Some(n as ClientId);
            return self.show(cx);
        }
        let id = text.trim().to_string();
        let named = id.contains('.') && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        match func {
            // Folders on the server can only be imported there.
            "install" if named => return cx.ask(Ask::Apps(viewer, Cmd::Import { what: id })),
            "install" => return cx.set("hint", "That is no name of an app on Flathub. They look like org.mozilla.firefox."),
            "remove" => return cx.ask(Ask::Apps(viewer, Cmd::Remove { app: id })),
            _ => {}
        }
        let Some(k) = self.known() else { return };
        let (look, d) = (k.pc.look.clone(), k.display.clone());
        let modes = look.as_ref().and_then(|l| k.pc.monitors.iter().find(|m| m.id == l.monitor)).map_or(&[][..], |m| &m.modes);
        let ask = match (func, look) {
            ("monitor", Some(l)) if l.monitor != text => PcAsk::Display(Display { monitor: Some(text), mode: None, scale: None }, true),
            ("size", Some(l)) => {
                let size = text.split_once('x').and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)));
                // As fast as before if that is possible, so a fast screen stays fast.
                let all = size.map(|s| rates(modes, s)).unwrap_or_default();
                let rate = all.iter().find(|r| r.abs_diff(l.mode.rate) < 1000).or(all.first());
                let (Some((w, h)), Some(rate)) = (size, rate) else { return };
                let mode = Mode { w, h, rate: *rate };
                if mode == l.mode {
                    return;
                }
                PcAsk::Display(Display { monitor: Some(l.monitor), mode: Some(mode), ..d }, true)
            }
            ("rate", Some(l)) if l.mode.rate != n as u32 => PcAsk::Display(Display { monitor: Some(l.monitor), mode: Some(Mode { rate: n as u32, ..l.mode }), ..d }, true),
            ("scale", Some(_)) => PcAsk::Display(Display { scale: (n >= 50.0).then_some(n as f32 / 100.0), ..d }, false),
            ("setVolume", _) => PcAsk::Sound(SoundChange::Volume(n.clamp(0.0, 100.0) as u32)),
            ("mute", _) => PcAsk::Sound(SoundChange::Mute(args[0].truthy())),
            ("store", _) => match STORAGE.iter().find(|s| s.0 == text) {
                Some(s) => PcAsk::Storage(s.1),
                None => return,
            },
            ("output", _) => PcAsk::Sound(SoundChange::Output(text)),
            _ => return,
        };
        cx.ask(Ask::Pc(k.client, ask));
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        if let Ok(s) = e.downcast::<Arc<ShellState>>() {
            self.now = Some(*s);
            self.show(cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes_are_listed_once() {
        let m = |w, h, rate| Mode { w, h, rate };
        let all = [m(1920, 1080, 60_000), m(2560, 1440, 59_951), m(2560, 1440, 143_998), m(1920, 1080, 59_940)];
        assert_eq!(sizes(&all), [(2560, 1440), (1920, 1080)]);
        assert_eq!(rates(&all, (2560, 1440)), [143_998, 59_951]);
        assert_eq!((hertz(60_000), hertz(59_940)), ("60 Hz".into(), "59.94 Hz".into()));
    }
}
