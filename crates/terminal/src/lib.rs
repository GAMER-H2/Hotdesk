//! A terminal: keys go in, and what a program prints comes out as rows of coloured text.

use std::{
    any::Any,
    io::{Read, Write},
    path::Path,
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

use anyhow::Result;
use dmfl_sdk::{Cx, Logic, scene::Value};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};

/// Its window. `place` says where the shell is, and `more` whether to offer one of this PC.
pub const WINDOW: &str = include_str!("terminal.dmfl");

/// The window has a new size, in units.
pub struct Resized(pub f32, pub f32);

/// Something was printed.
struct Printed;
struct Ended(u32);

pub type Post = Arc<dyn Fn(Box<dyn Any + Send>) + Send + Sync>;

/// The near end of a shell. It ends when this is dropped.
pub trait Line: Send {
    fn write(&mut self, b: &[u8]) -> std::io::Result<()>;
    fn resize(&mut self, rows: u16, cols: u16);
}

/// Starts a shell of this size, and returns also what it prints.
pub type Open = Box<dyn FnMut(u16, u16) -> Result<(Box<dyn Line>, Box<dyn Read + Send>)> + Send>;

/// Size of a character, in units. Monospaced fonts agree on this closely enough.
const CELL: (f32, f32) = (7.83, 17.0);
/// Of the bar above the text.
const BAR: f32 = 28.0;

/// Answers to programs that ask the terminal something. Some, like fish, wait for them.
#[derive(Default)]
struct Answers(Vec<u8>);

impl vt100::Callbacks for Answers {
    fn unhandled_csi(&mut self, s: &mut vt100::Screen, i1: Option<u8>, _: Option<u8>, params: &[&[u16]], c: char) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            // A terminal with colours and nothing special.
            (None, 'c', 0) => self.0.extend(b"\x1b[?62;22c"),
            (None, 'n', 5) => self.0.extend(b"\x1b[0n"),
            (None, 'n', 6) => {
                let (y, x) = s.cursor_position();
                self.0.extend(format!("\x1b[{};{}R", y + 1, x + 1).bytes());
            }
            _ => {}
        }
    }
}

type Parser = vt100::Parser<Answers>;

fn parser(size: (u16, u16)) -> Arc<Mutex<Parser>> {
    Arc::new(Mutex::new(Parser::new_with_callbacks(size.0, size.1, 0, Answers::default())))
}

pub struct Terminal {
    post: Post,
    open: Open,
    size: (u16, u16),
    screen: Arc<Mutex<Parser>>,
    line: Arc<Mutex<Option<Box<dyn Line>>>>,
    /// Counts shells, so the end of an old one is not taken for the end of this one.
    turn: u32,
}

impl Terminal {
    pub fn new(open: Open, size: (u16, u16), post: Post) -> Self {
        Self { post, open, size, screen: parser(size), line: Arc::default(), turn: 0 }
    }

    fn spawn(&mut self) -> Result<()> {
        let (line, mut from) = (self.open)(self.size.0, self.size.1)?;
        self.screen = parser(self.size);
        self.turn += 1;
        self.line = Arc::new(Mutex::new(Some(line)));
        let (screen, post, turn) = (self.screen.clone(), self.post.clone(), self.turn);
        // Only the terminal itself keeps the shell alive.
        let line = Arc::downgrade(&self.line);
        let news = Arc::new((Mutex::new(false), Condvar::new()));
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
                let answer = {
                    let mut s = screen.lock().unwrap();
                    s.process(&b[..n]);
                    std::mem::take(&mut s.callbacks_mut().0)
                };
                if !answer.is_empty()
                    && let Some(l) = line.upgrade()
                    && let Some(l) = &mut *l.lock().unwrap()
                {
                    let _ = l.write(&answer);
                }
                *tell.0.lock().unwrap() = true;
                tell.1.notify_one();
            }
            post(Box::new(Ended(turn)));
        });
        Ok(())
    }

    pub fn begin(&mut self, cx: &mut Cx) {
        let r = self.spawn();
        cx.set("ended", r.is_err());
        if let Err(e) = r {
            tracing::warn!("no shell: {e:#}");
            self.screen = parser(self.size);
            self.screen.lock().unwrap().process(format!("No shell: {e:#}\r\n").as_bytes());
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
                if let Some(l) = &mut *self.line.lock().unwrap() {
                    let _ = l.write(&b);
                }
            }
            "restart" if cx.get("ended").truthy() => self.begin(cx),
            _ => {}
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        if e.is::<Printed>() {
            self.show(cx);
        } else if e.downcast_ref::<Ended>().is_some_and(|e| e.0 == self.turn) {
            self.line.lock().unwrap().take();
            self.show(cx);
            cx.set("ended", true);
        } else if let Some(Resized(w, h)) = e.downcast_ref() {
            let fit = |n: f32, cell: f32, least: u16| ((n - 16.0) / cell).clamp(least as f32, 400.0) as u16;
            let size = (fit(*h - BAR, CELL.1, 3), fit(*w, CELL.0, 20));
            if size != self.size {
                self.size = size;
                if let Some(l) = &mut *self.line.lock().unwrap() {
                    l.resize(size.0, size.1);
                }
                self.screen.lock().unwrap().screen_mut().set_size(size.0, size.1);
                self.show(cx);
            }
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        // The thread that reads may be looking at it right now.
        self.line.lock().unwrap().take();
    }
}

// ---- A shell on this machine ----------------------------------------------------------------------------------------

struct Here {
    master: Box<dyn MasterPty + Send>,
    to: Box<dyn Write + Send>,
    child: Option<Box<dyn Child + Send + Sync>>,
}

impl Line for Here {
    fn write(&mut self, b: &[u8]) -> std::io::Result<()> {
        self.to.write_all(b)?;
        self.to.flush()
    }

    fn resize(&mut self, rows: u16, cols: u16) {
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
    }
}

impl Drop for Here {
    fn drop(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            std::thread::spawn(move || c.wait());
        }
    }
}

/// Variables that are about Hotdesk, and no business of a shell. Some are secrets.
fn ours(k: &str) -> bool {
    k.starts_with("HOTDESK_") || matches!(k, "PORTHOLE_SOCKET" | "XDG_CACHE_HOME" | "XDG_CURRENT_DESKTOP" | "XDG_SESSION_TYPE" | "NO_COLOR" | "RUST_LOG")
}

/// A program in a new terminal of this size, as `user` if that is someone else.
fn begin(program: &str, args: &[&str], user: Option<(u32, u32)>, size: (u16, u16), prepare: impl FnOnce(&mut CommandBuilder)) -> Result<(Box<dyn Line>, Box<dyn Read + Send>)> {
    let pair = native_pty_system().openpty(PtySize { rows: size.0, cols: size.1, pixel_width: 0, pixel_height: 0 })?;
    let mut c = match user {
        None => CommandBuilder::new(program),
        Some((uid, gid)) => {
            // Programs open their terminal by its name too.
            if let Some(t) = pair.master.tty_name() {
                rustix::fs::chown(&t, Some(rustix::fs::Uid::from_raw(uid)), None)?;
            }
            let mut c = CommandBuilder::new("setpriv");
            c.args([format!("--reuid={uid}"), format!("--regid={gid}")]);
            c.args(["--init-groups", "--", program]);
            c
        }
    };
    c.args(args);
    prepare(&mut c);
    let child = pair.slave.spawn_command(c)?;
    let (from, to) = (pair.master.try_clone_reader()?, pair.master.take_writer()?);
    Ok((Box::new(Here { master: pair.master, to, child: Some(child) }), from))
}

/// A login shell on this machine. A program that runs as root names someone else as the user, because whoever sits at
/// the screen isn't necessarily an admin.
pub fn local(user: Option<u32>) -> Open {
    Box::new(move |rows, cols| {
        let me = rustix::process::getuid();
        let uid = user.unwrap_or(me.as_raw());
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let entry: Vec<&str> = passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|e| e.len() == 7 && e[2] == uid.to_string()).unwrap_or_default();
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty() && uid == me.as_raw());
        let shell = env("SHELL").or(entry.get(6).map(|s| s.to_string())).filter(|s| Path::new(s).exists() && !s.ends_with("nologin")).unwrap_or("/bin/bash".into());
        let folder = entry.get(5).map(std::path::PathBuf::from).filter(|h| h.is_dir()).unwrap_or("/".into());
        let gid = entry.get(3).and_then(|g| g.parse().ok()).unwrap_or(uid);
        begin(&shell, &["-l"], Some((uid, gid)).filter(|_| uid != me.as_raw()), (rows, cols), |c| {
            c.cwd(&folder);
            c.env("HOME", &folder);
            c.env("SHELL", &shell);
            c.env("TERM", "xterm-256color");
            if let Some(n) = entry.first() {
                c.env("USER", n);
                c.env("LOGNAME", n);
            }
            std::env::vars().map(|v| v.0).filter(|k| ours(k)).for_each(|k| c.env_remove(k));
        })
    })
}

/// The login shell of someone, who gets nothing from the environment of this program but what `extra` says.
pub fn login(name: &str, uid: u32, gid: u32, home: &str, shell: &str, extra: Vec<(String, String)>) -> Open {
    let (name, home, shell) = (name.to_string(), home.to_string(), shell.to_string());
    Box::new(move |rows, cols| {
        let shell = if Path::new(&shell).exists() { &shell } else { "/bin/sh" };
        let other = Some((uid, gid)).filter(|_| uid != rustix::process::getuid().as_raw());
        begin(shell, &["-l"], other, (rows, cols), |c| {
            c.env_clear();
            let lang = std::fs::read_to_string("/etc/locale.conf").ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("LANG=")).map(|l| l.trim_matches('"').to_string()));
            for (k, v) in [("HOME", home.as_str()), ("USER", &name), ("LOGNAME", &name), ("SHELL", shell), ("TERM", "xterm-256color"), ("LANG", lang.as_deref().unwrap_or("C.UTF-8")), ("PATH", "/usr/local/sbin:/usr/local/bin:/usr/bin")] {
                c.env(k, v);
            }
            extra.iter().for_each(|(k, v)| c.env(k, v));
            c.cwd(if Path::new(&home).is_dir() { &home } else { "/" });
        })
    })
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

    #[test]
    fn questions_are_answered() {
        let p = parser((24, 80));
        let mut p = p.lock().unwrap();
        p.process(b"hi\x1b[6n\x1b[c\x1b[>c\x1b[5n");
        assert_eq!(p.callbacks().0, b"\x1b[1;3R\x1b[?62;22c\x1b[0n");
    }

    #[test]
    fn a_shell_here_knows_nothing_of_hotdesk() {
        assert!(ours("HOTDESK_TOKEN") && ours("PORTHOLE_SOCKET") && !ours("PATH") && !ours("XDG_RUNTIME_DIR"));
    }
}
