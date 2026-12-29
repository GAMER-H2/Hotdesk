use std::{
    any::Any,
    io::{Read, Write},
    sync::{Arc, Mutex},
    time::Duration,
};

use dmfl_sdk::{Cx, Logic, scene::Value};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

use super::{Resized, Sys};

/// Something was printed.
struct Printed;
struct Ended(u32);

/// Size of a character, in units. Monospaced fonts agree on this closely enough.
const CELL: (f32, f32) = (7.83, 17.0);

struct Terminal {
    sys: Sys,
    size: (u16, u16),
    screen: Arc<Mutex<vt100::Parser>>,
    shell: Option<(Box<dyn MasterPty + Send>, Box<dyn Write + Send>, Box<dyn Child + Send + Sync>)>,
    /// Counts shells, so the end of an old one is not taken for the end of this one.
    turn: u32,
}

pub fn make(sys: Sys) -> Box<dyn Logic> {
    let size = (24, 86);
    Box::new(Terminal { sys, size, screen: Arc::new(Mutex::new(vt100::Parser::new(size.0, size.1, 0))), shell: None, turn: 0 })
}

impl Terminal {
    fn spawn(&mut self) -> anyhow::Result<()> {
        let (rows, cols) = self.size;
        let pair = native_pty_system().openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
        let mut c = CommandBuilder::new(std::env::var("SHELL").unwrap_or("/bin/bash".into()));
        c.arg("-l");
        c.cwd(&self.sys.home.root);
        c.env("HOME", &self.sys.home.root);
        c.env("TERM", "xterm-256color");
        // The server's own secrets are no business of a shell.
        for k in std::env::vars().map(|v| v.0).filter(|k| k.starts_with("HOTDESK_")) {
            c.env_remove(k);
        }
        let child = pair.slave.spawn_command(c)?;
        let (mut from, to) = (pair.master.try_clone_reader()?, pair.master.take_writer()?);
        self.screen = Arc::new(Mutex::new(vt100::Parser::new(rows, cols, 0)));
        self.turn += 1;
        self.shell = Some((pair.master, to, child));
        let (screen, post, turn) = (self.screen.clone(), self.sys.post.clone(), self.turn);
        let news = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let (tell, open) = (news.clone(), Arc::new(()));
        let alive = Arc::downgrade(&open);
        let poster = post.clone();
        // Draws at most sixty times a second, however fast something prints.
        std::thread::spawn(move || {
            loop {
                let mut n = news.0.lock().unwrap();
                while !*n {
                    n = news.1.wait_timeout(n, Duration::from_secs(1)).unwrap().0;
                    if alive.upgrade().is_none() && !*n {
                        return;
                    }
                }
                *n = false;
                drop(n);
                poster(Box::new(Printed));
                std::thread::sleep(Duration::from_millis(16));
            }
        });
        std::thread::spawn(move || {
            let _open = open;
            let mut b = [0; 16384];
            while let Ok(n @ 1..) = from.read(&mut b) {
                screen.lock().unwrap().process(&b[..n]);
                *tell.0.lock().unwrap() = true;
                tell.1.notify_one();
            }
            post(Box::new(Ended(turn)));
        });
        Ok(())
    }

    fn begin(&mut self, cx: &mut Cx) {
        match self.spawn() {
            Ok(()) => cx.set("ended", false),
            Err(e) => {
                tracing::warn!("no shell: {e:#}");
                cx.set("ended", true);
            }
        }
        self.show(cx);
    }

    fn show(&self, cx: &mut Cx) {
        let p = self.screen.lock().unwrap();
        let s = p.screen();
        let (rows, cols) = s.size();
        let cursor = (!s.hide_cursor()).then_some(s.cursor_position());
        let row = |y: u16| {
            let mut runs: Vec<(String, Value, Value)> = vec![];
            let mut end = 0;
            for x in 0..cols {
                let Some(c) = s.cell(y, x).filter(|c| !c.is_wide_continuation()) else { continue };
                let on = cursor == Some((y, x));
                let (mut fg, mut bg) = (color(c.fgcolor(), c.bold()), color(c.bgcolor(), false));
                if c.inverse() != on {
                    (fg, bg) = (bg.or(Some("#17151a".into())), fg.or(Some("#ece8ef".into())));
                }
                if c.has_contents() || bg.is_some() {
                    end = x + 1;
                }
                let (fg, bg) = (Value::from(fg), Value::from(bg));
                let text = if c.has_contents() { c.contents() } else { " " };
                match runs.last_mut() {
                    Some(r) if r.1 == fg && r.2 == bg => r.0.push_str(text),
                    _ => runs.push((text.into(), fg, bg)),
                }
            }
            // Spaces at the end of a line would only cost time.
            let mut left = end as usize;
            runs.retain_mut(|r| {
                let n = r.0.chars().count().min(left);
                r.0 = r.0.chars().take(n).collect();
                left -= n;
                n > 0
            });
            let runs = Value::list(runs.into_iter().map(|(t, fg, bg)| Value::map([("text", t.into()), ("fg", fg), ("bg", bg)])));
            Value::map([("n", Value::from(y as u32)), ("runs", runs)])
        };
        cx.set("rows", Value::list((0..rows).map(row)));
    }

    fn write(&mut self, b: &[u8]) {
        if let Some((_, to, _)) = &mut self.shell {
            let _ = to.write_all(b).and_then(|_| to.flush());
        }
    }
}

fn color(c: vt100::Color, bold: bool) -> Option<String> {
    const BASE: [&str; 16] = [
        "#3a363f", "#ef7a6d", "#8fc27a", "#e5b567", "#7fa7e0", "#c593d6", "#6fc3c0", "#d5d0da", "#6d6875", "#ff9a8d", "#a9dc94", "#ffd08a", "#a0c2f5", "#deb0ee", "#8ee0dc", "#ffffff",
    ];
    match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i @ 0..8) if bold => Some(BASE[i as usize + 8].into()),
        vt100::Color::Idx(i @ 0..16) => Some(BASE[i as usize].into()),
        vt100::Color::Idx(i @ 16..232) => {
            let part = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
            let i = i - 16;
            Some(format!("#{:02x}{:02x}{:02x}", part(i / 36), part(i / 6 % 6), part(i % 6)))
        }
        vt100::Color::Idx(i) => Some(format!("#{0:02x}{0:02x}{0:02x}", 8 + (i - 232) * 10)),
        vt100::Color::Rgb(r, g, b) => Some(format!("#{r:02x}{g:02x}{b:02x}")),
    }
}

/// What a terminal sends for a key.
fn sequence(key: &str, text: &str, ctrl: bool, alt: bool, app: bool) -> Vec<u8> {
    let arrow = |c: char| if app { format!("\x1bO{c}") } else { format!("\x1b[{c}") };
    let s = match key {
        "Enter" => "\r".into(),
        "Backspace" => "\x7f".into(),
        "Tab" => "\t".into(),
        "Escape" => "\x1b".into(),
        "ArrowUp" => arrow('A'),
        "ArrowDown" => arrow('B'),
        "ArrowRight" => arrow('C'),
        "ArrowLeft" => arrow('D'),
        "Home" => arrow('H'),
        "End" => arrow('F'),
        "Insert" => "\x1b[2~".into(),
        "Delete" => "\x1b[3~".into(),
        "PageUp" => "\x1b[5~".into(),
        "PageDown" => "\x1b[6~".into(),
        "Paste" => text.replace('\n', "\r"),
        k if ctrl && k.len() == 1 => match k.as_bytes()[0].to_ascii_uppercase() {
            c @ b'@'..=b'_' => ((c - b'@') as char).to_string(),
            b' ' => "\0".into(),
            _ => String::new(),
        },
        k if alt && !k.is_empty() => format!("\x1b{k}"),
        k => match k.strip_prefix('F').and_then(|n| n.parse::<usize>().ok()).filter(|n| (1..=12).contains(n)) {
            Some(n @ 1..=4) => format!("\x1bO{}", ['P', 'Q', 'R', 'S'][n - 1]),
            Some(n) => format!("\x1b[{}~", [15, 17, 18, 19, 20, 21, 23, 24][n - 5]),
            None => text.into(),
        },
    };
    s.into_bytes()
}

impl Logic for Terminal {
    fn start(&mut self, cx: &mut Cx) {
        self.begin(cx);
    }

    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], _: u32) {
        match func {
            "key" => {
                let app = self.screen.lock().unwrap().screen().application_cursor();
                let b = sequence(&args[0].text(), &args[1].text(), args[2].truthy(), args[3].truthy(), app);
                self.write(&b);
            }
            "restart" if cx.get("ended").truthy() => self.begin(cx),
            _ => {}
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        if e.is::<Printed>() {
            self.show(cx);
        } else if e.downcast_ref::<Ended>().is_some_and(|e| e.0 == self.turn) {
            self.shell = None;
            self.show(cx);
            cx.set("ended", true);
        } else if let Some(Resized(w, h)) = e.downcast_ref() {
            let fit = |n: f32, cell: f32, least: u16| ((n - 16.0) / cell).clamp(least as f32, 400.0) as u16;
            let size = (fit(*h, CELL.1, 3), fit(*w, CELL.0, 20));
            if size != self.size {
                self.size = size;
                if let Some((m, ..)) = &self.shell {
                    let _ = m.resize(PtySize { rows: size.0, cols: size.1, pixel_width: 0, pixel_height: 0 });
                }
                self.screen.lock().unwrap().screen_mut().set_size(size.0, size.1);
                self.show(cx);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        if let Some((_, _, mut child)) = self.shell.take() {
            let _ = child.kill();
            std::thread::spawn(move || child.wait());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(sequence("c", "", true, false, false), b"\x03");
        assert_eq!(sequence("a", "a", false, false, false), b"a");
        assert_eq!(sequence("ArrowUp", "", false, false, true), b"\x1bOA");
        assert_eq!(sequence("F5", "", false, false, false), b"\x1b[15~");
        assert_eq!(sequence("b", "", false, true, false), b"\x1bb");
    }
}
