use std::{any::Any, path::PathBuf};

use dmfl_sdk::{Cx, Logic, scene::Value};
use lift::Action;

use super::{Ask, Sys, Watch};

struct Changed;

struct Files {
    sys: Sys,
    path: PathBuf,
    /// Whether to list files whose names start with a dot.
    hidden: bool,
    watch: Option<Watch>,
}

pub fn make(sys: Sys) -> Box<dyn Logic> {
    let path = sys.home.root().join(sys.file.as_deref().unwrap_or_default());
    Box::new(Files { sys, path, hidden: false, watch: None })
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
    /// The folders that lead here, with their names.
    fn crumbs(&self) -> Vec<(String, PathBuf)> {
        let home = self.sys.home.root();
        let mut at = PathBuf::from("/");
        let mut all = vec![("Server".to_string(), at.clone())];
        let mut rest = self.path.as_path();
        if let Ok(r) = rest.strip_prefix(home) {
            at = home.into();
            all.push(("Home".into(), at.clone()));
            rest = r;
        }
        for c in rest.components() {
            if let std::path::Component::Normal(n) = c {
                at.push(n);
                all.push((n.to_string_lossy().into(), at.clone()));
            }
        }
        all
    }

    /// Shows another folder, or stays if it can't be read.
    fn show(&mut self, cx: &mut Cx, path: PathBuf) {
        let old = std::mem::replace(&mut self.path, path);
        if !self.list(cx) {
            self.path = old;
            return;
        }
        let post = self.sys.post.clone();
        self.watch = Some(Watch::new(&self.path, move || post(Box::new(Changed))));
        cx.set("path", Value::list(self.crumbs().into_iter().map(|c| Value::map([("name", c.0)]))));
        cx.ask(Ask::Remember(self.path.to_str().map(Into::into)));
    }

    fn list(&self, cx: &mut Cx) -> bool {
        match self.sys.home.list(&self.path) {
            Ok(l) => {
                let row = |f: crate::home::Item| {
                    let size = if f.dir { String::new() } else { bytes(f.size) };
                    Value::map([("name", Value::from(&f.name)), ("icon", icon(&f.name, f.dir).into()), ("size", size.into()), ("when", when(f.modified).into())])
                };
                cx.set("files", Value::list(l.into_iter().filter(|f| self.hidden || !f.name.starts_with('.')).map(row)));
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
        self.show(cx, self.path.clone());
        if self.watch.is_none() {
            self.show(cx, self.sys.home.root().into());
        }
    }

    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], viewer: u32) {
        cx.set("error", "");
        let name = args.first().map(Value::text).unwrap_or_default();
        let one = |n: &str| !n.is_empty() && !n.contains('/') && !matches!(n, "." | "..");
        let at = self.path.join(&name);
        let launch = |p: &PathBuf| Action::Launch { app: "notes".into(), file: p.to_str().map(Into::into) };
        let r = match func {
            "open" => {
                if self.sys.home.is_dir(&at) {
                    self.show(cx, at);
                } else if matches!(icon(&name, false), "icon:text") {
                    cx.ask(Ask::Act(viewer, launch(&at)));
                } else {
                    cx.set("error", format!("No installed app opens {name}."));
                }
                return;
            }
            "go" => {
                let n = args[0].num();
                if let Some(c) = self.crumbs().into_iter().nth(n as usize).filter(|_| n >= 0.0) {
                    self.show(cx, c.1);
                }
                return;
            }
            "hide" => {
                self.hidden = !self.hidden;
                cx.set("hidden", self.hidden);
                self.list(cx);
                return;
            }
            _ if !one(&name) => Err("that is no name for a file".to_string()),
            "makeFolder" => self.sys.home.make_dir(&at),
            "makeNote" => {
                let at = if name.contains('.') { at } else { self.path.join(format!("{name}.txt")) };
                let r = if self.sys.home.exists(&at) { Err("exists already".into()) } else { self.sys.home.write(&at, 0, b"").map(drop) };
                if r.is_ok() {
                    cx.ask(Ask::Act(viewer, launch(&at)));
                }
                r
            }
            "rename" => {
                let to = args[1].text();
                if !one(&to) {
                    Err("that is no name for a file".into())
                } else {
                    self.sys.home.rename(&at, &self.path.join(to))
                }
            }
            "remove" => self.sys.home.remove(&at),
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
            self.show(cx, self.sys.home.root().into());
        }
    }
}
