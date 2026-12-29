use std::any::Any;

use dmfl_sdk::{Cx, Logic, scene::Value};
use lift::Action;

use super::{Ask, Sys, Watch};

struct Changed;

struct Files {
    sys: Sys,
    path: Vec<String>,
    watch: Option<Watch>,
}

pub fn make(sys: Sys) -> Box<dyn Logic> {
    let path = sys.file.iter().flat_map(|f| f.split('/')).filter(|p| !p.is_empty()).map(Into::into).collect();
    Box::new(Files { sys, path, watch: None })
}

fn icon(name: &str, dir: bool) -> &'static str {
    let ext = name.rsplit_once('.').map(|e| e.1.to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        _ if dir => "icon:folder",
        "txt" | "md" | "log" | "toml" | "json" | "ini" | "conf" => "icon:text",
        "png" | "jpg" | "jpeg" | "webp" | "gif" | "svg" => "icon:image",
        "mp3" | "ogg" | "flac" | "wav" | "opus" => "icon:music",
        "zip" | "gz" | "xz" | "zst" | "tar" | "7z" => "icon:archive",
        _ => "icon:file",
    }
}

fn bytes(n: u64) -> String {
    let mut x = n as f64;
    for unit in ["B", "kB", "MB", "GB"] {
        if x < 1000.0 {
            return if unit == "B" || x >= 100.0 { format!("{x:.0} {unit}") } else { format!("{x:.1} {unit}") };
        }
        x /= 1000.0;
    }
    format!("{x:.1} TB")
}

fn when(t: i64) -> String {
    let Some(t) = chrono::DateTime::from_timestamp(t, 0).map(|t| t.with_timezone(&chrono::Local)) else { return String::new() };
    let now = chrono::Local::now();
    if t.date_naive() == now.date_naive() { t.format("%H:%M").to_string() } else { t.format("%-d %b %Y").to_string() }
}

impl Files {
    fn at(&self, name: &str) -> String {
        self.path.iter().map(String::as_str).chain([name]).filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/")
    }

    /// Shows another folder, or stays if it can't be read.
    fn show(&mut self, cx: &mut Cx, path: Vec<String>) {
        let old = std::mem::replace(&mut self.path, path);
        if !self.list(cx) {
            self.path = old;
            return;
        }
        let post = self.sys.post.clone();
        self.watch = Some(Watch::new(&self.sys.home.root.join(self.at("")), move || post(Box::new(Changed))));
        let names = std::iter::once("Home").chain(self.path.iter().map(String::as_str));
        cx.set("path", Value::list(names.map(|n| Value::map([("name", n)]))));
        cx.ask(Ask::Remember(Some(self.at(""))));
    }

    fn list(&self, cx: &mut Cx) -> bool {
        match self.sys.home.list(&self.at("")) {
            Ok(l) => {
                let row = |f: lift::DocStat| {
                    let size = if f.dir { String::new() } else { bytes(f.size) };
                    Value::map([("name", Value::from(&f.name)), ("icon", icon(&f.name, f.dir).into()), ("size", size.into()), ("when", when(f.modified).into())])
                };
                cx.set("files", Value::list(l.into_iter().filter(|f| !f.name.starts_with('.')).map(row)));
                cx.set("error", "");
                true
            }
            Err(e) => {
                cx.set("error", format!("This folder can't be opened: {e}."));
                false
            }
        }
    }
}

impl Logic for Files {
    fn start(&mut self, cx: &mut Cx) {
        let path = std::mem::take(&mut self.path);
        self.show(cx, path);
        if self.watch.is_none() {
            self.show(cx, vec![]);
        }
    }

    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], viewer: u32) {
        cx.set("error", "");
        let name = args.first().map(Value::text).unwrap_or_default();
        let one = |n: &str| !n.is_empty() && !n.contains('/') && !n.starts_with('.');
        let r = match func {
            "open" => {
                let dir = self.sys.home.root.join(self.at(&name)).is_dir();
                if dir {
                    let path = self.path.iter().cloned().chain([name]).collect();
                    self.show(cx, path);
                } else if matches!(icon(&name, false), "icon:text") {
                    cx.ask(Ask::Act(viewer, Action::Launch { app: "notes".into(), file: Some(self.at(&name)) }));
                } else {
                    cx.set("error", format!("No installed app opens {name}."));
                }
                return;
            }
            "go" => {
                let n = args[0].num();
                if n >= 0.0 {
                    let path = self.path.iter().take(n as usize).cloned().collect();
                    self.show(cx, path);
                }
                return;
            }
            _ if !one(&name) => Err(lift::Failure::Other("that is no name for a file".into())),
            "makeFolder" => self.sys.home.make_dir(&self.at(&name)),
            "makeNote" => {
                let name = if name.contains('.') { name.clone() } else { format!("{name}.txt") };
                let r = self.sys.home.write(0, "", &self.at(&name), 0, 0o644, b"");
                if let Ok(Ok(_)) = r {
                    cx.ask(Ask::Act(viewer, Action::Launch { app: "notes".into(), file: Some(self.at(&name)) }));
                }
                r.map(drop)
            }
            "rename" => {
                let to = args[1].text();
                if !one(&to) {
                    Err(lift::Failure::Other("that is no name for a file".into()))
                } else if self.sys.home.root.join(self.at(&to)).exists() {
                    Err(lift::Failure::Exists)
                } else {
                    self.sys.home.rename(0, &self.at(&name), &self.at(&to))
                }
            }
            "remove" => self.sys.home.remove(0, &self.at(&name)),
            _ => return,
        };
        match r {
            // Seen by the watcher too, but this is sooner.
            Ok(()) => drop(self.list(cx)),
            Err(e) => cx.set("error", format!("{name}: {e}.")),
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        if e.is::<Changed>() && !self.list(cx) {
            // The folder itself is gone.
            self.show(cx, vec![]);
        }
    }
}
