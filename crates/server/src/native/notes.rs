use std::{any::Any, time::Duration};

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
    fn title(&self, cx: &mut Cx) {
        let name = self.sys.file.as_deref().map_or("Untitled", |f| f.rsplit('/').next().unwrap_or(f));
        cx.set("name", name);
        cx.ask(Ask::Remember(self.sys.file.clone()));
    }

    fn save(&mut self, cx: &mut Cx) {
        let (Some(file), Some(text)) = (self.sys.file.clone(), cx.doc("text")) else {
            cx.set("status", "Not saved yet");
            return;
        };
        // The app goes through the same checks as a client does.
        match self.sys.home.write(0, "Notes", &file, self.base, 0o644, text.as_bytes()) {
            Ok(Ok(v)) => {
                (self.base, self.saved) = (v, self.edits);
                cx.set("status", "Saved");
                cx.set("error", "");
            }
            Ok(Err(other)) => {
                // Goes on in the copy, so nothing is overwritten.
                cx.set("error", format!("{file} was changed elsewhere, so this text is now {other}."));
                self.base = self.sys.home.read(&other).map_or(0, |r| r.0);
                self.sys.file = Some(other);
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
        if let Some(f) = self.sys.file.clone() {
            match self.sys.home.read(&f).map(|(v, d)| (v, String::from_utf8(d))) {
                Ok((v, Ok(t))) if t.len() <= 2 << 20 => (self.base, text) = (v, t),
                r => {
                    self.sys.file = None;
                    let why = match r {
                        Ok((_, Ok(_))) => "it is too large".into(),
                        Ok(_) => "it is not a text".into(),
                        Err(e) => e.to_string(),
                    };
                    cx.set("error", format!("{f} can't be opened: {why}."));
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
                let mut name = args[0].text().trim().trim_start_matches('/').to_string();
                if name.is_empty() {
                    return;
                }
                if !name.rsplit('/').next().unwrap_or_default().contains('.') {
                    name.push_str(".txt");
                }
                let dir = self.sys.file.as_deref().and_then(|f| f.rsplit_once('/')).map_or("Documents", |f| f.0);
                let path = if name.contains('/') { name } else { format!("{dir}/{name}") };
                if self.sys.home.root.join(&path).exists() {
                    cx.set("error", format!("{path} exists already."));
                    return;
                }
                (self.sys.file, self.base) = (Some(path), 0);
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
