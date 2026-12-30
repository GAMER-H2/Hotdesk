use std::{any::Any, path::PathBuf, time::Duration};

use dmfl_sdk::{Cx, Logic, scene::Value};

use super::{Ask, Sys};

/// Time to save, if nobody has typed since edit number so-and-so.
struct Rest(u64);

struct Notes {
    sys: Sys,
    /// The version on disk that the text was made from.
    base: u64,
    edits: u64,
    saved: u64,
}

pub fn make(sys: Sys) -> Box<dyn Logic> {
    Box::new(Notes { sys, base: 0, edits: 0, saved: 0 })
}

impl Notes {
    fn at(&self) -> Option<PathBuf> {
        self.sys.file.as_ref().map(|f| self.sys.home.root().join(f))
    }

    fn title(&self, cx: &mut Cx) {
        let name = self.sys.file.as_deref().map_or("Untitled", |f| f.rsplit('/').next().unwrap_or(f));
        cx.set("name", name);
        cx.ask(Ask::Remember(self.sys.file.clone()));
    }

    fn save(&mut self, cx: &mut Cx) {
        let (Some(file), Some(text)) = (self.at(), cx.doc("text")) else {
            cx.set("status", "Not saved yet");
            return;
        };
        match self.sys.home.write(&file, self.base, text.as_bytes()) {
            Ok(Ok(v)) => {
                (self.base, self.saved) = (v, self.edits);
                cx.set("status", "Saved");
                cx.set("error", "");
            }
            Ok(Err(other)) => {
                // Goes on in the copy, so nothing is overwritten.
                cx.set("error", format!("The file was changed elsewhere, so this text is now {}.", other.display()));
                self.base = self.sys.home.read(&other).map_or(0, |r| r.0);
                self.sys.file = other.to_str().map(Into::into);
                self.saved = self.edits;
                self.title(cx);
            }
            Err(e) => cx.set("error", format!("Not saved: {e}.")),
        }
    }
}

impl Logic for Notes {
    fn start(&mut self, cx: &mut Cx) {
        let mut text = String::new();
        if let Some(f) = self.at() {
            match self.sys.home.read(&f).map(|(v, d)| (v, String::from_utf8(d))) {
                Ok((v, Ok(t))) if t.len() <= 2 << 20 => (self.base, text) = (v, t),
                r => {
                    self.sys.file = None;
                    let why = match r {
                        Ok((_, Ok(_))) => "it is too large".into(),
                        Ok(_) => "it is not a text".into(),
                        Err(e) => e,
                    };
                    cx.set("error", format!("{} can't be opened: {why}.", f.display()));
                }
            }
        }
        cx.open_doc("text", text);
        self.title(cx);
    }

    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], _: u32) {
        match func {
            "save" => self.save(cx),
            "saveAs" => {
                let mut name = args[0].text().trim().to_string();
                if name.is_empty() {
                    return;
                }
                if !name.rsplit('/').next().unwrap_or_default().contains('.') {
                    name.push_str(".txt");
                }
                // Next to where it was, or else with the other documents.
                let home = self.sys.home.root();
                let dir = self.at().and_then(|f| Some(f.parent()?.to_path_buf())).or(Some(home.join("Documents")).filter(|d| self.sys.home.is_dir(d))).unwrap_or(home.into());
                let path = if name.contains('/') { home.join(name) } else { dir.join(name) };
                if self.sys.home.exists(&path) {
                    cx.set("error", format!("{} exists already.", path.display()));
                    return;
                }
                (self.sys.file, self.base) = (path.to_str().map(Into::into), 0);
                self.title(cx);
                self.save(cx);
            }
            _ => {}
        }
    }

    fn edited(&mut self, cx: &mut Cx, _: &str) {
        self.edits += 1;
        cx.set("status", if self.sys.file.is_some() { "Saving…" } else { "Not saved yet" });
        let (post, n) = (self.sys.post.clone(), self.edits);
        if self.sys.file.is_some() {
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                post(Box::new(Rest(n)));
            });
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        // Saves at a pause, and also every 20 edits of someone who never pauses.
        if let Some(Rest(n)) = e.downcast_ref()
            && (*n == self.edits || self.edits - self.saved >= 20)
        {
            self.save(cx);
        }
    }
}
