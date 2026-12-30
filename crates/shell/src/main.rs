//! Runs shells for the server's terminals. It lives in a container of its own, so that neither they nor an admin with
//! `sudo` get at what the server keeps: its key, its list of PCs, and the data of apps.
//!
//! One connection is one shell. It starts with a line of JSON, and then has [`INPUT`] and [`RESIZE`] one way, and what
//! the shell prints the other way. Linked statically, because an admin may change every library in the container.

use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{PermissionsExt, chown},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
};

use anyhow::{Context, Result, ensure};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use serde_json::Value;

const DIR: &str = "/run/hotdesk-shell";
/// Only the server is in this group. The user of the shells isn't, or anyone could ask for the shell of an admin.
const GROUP: u32 = 7480;
const USER: u32 = 1000;
const HOME: &str = "/home/hotdesk";
const INPUT: u8 = 0;
const RESIZE: u8 = 1;

/// The first process of a container adopts what others leave behind, and has to end by itself. Docker's own program for
/// that can't be used, because the volume at `/usr` hides it.
fn first() -> Result<()> {
    extern "C" fn end(_: libc::c_int) {
        unsafe { libc::_exit(0) }
    }
    for s in [libc::SIGTERM, libc::SIGINT] {
        unsafe { libc::signal(s, end as *const () as libc::sighandler_t) };
    }
    let child = Command::new("/proc/self/exe").spawn()?.id() as i32;
    loop {
        let mut status = 0;
        let pid = unsafe { libc::wait(&mut status) };
        ensure!(pid != child, "it ended with {status}");
    }
}

fn main() -> Result<()> {
    if std::process::id() == 1 {
        return first();
    }
    if let Err(e) = password() {
        eprintln!("no password for sudo: {e:#}");
    }
    chown(DIR, Some(0), Some(GROUP))?;
    std::fs::set_permissions(DIR, PermissionsExt::from_mode(0o750))?;
    let at = Path::new(DIR).join("socket");
    let _ = std::fs::remove_file(&at);
    let l = UnixListener::bind(&at)?;
    chown(&at, Some(0), Some(GROUP))?;
    std::fs::set_permissions(&at, PermissionsExt::from_mode(0o660))?;
    static OPEN: AtomicUsize = AtomicUsize::new(0);
    for s in l.incoming().flatten() {
        std::thread::spawn(move || {
            if OPEN.fetch_add(1, Ordering::Relaxed) < 100
                && let Err(e) = shell(s)
            {
                eprintln!("a shell: {e:#}");
            }
            OPEN.fetch_sub(1, Ordering::Relaxed);
        });
    }
    Ok(())
}

/// `sudo` asks for the password of the server's page, until someone changes it with `passwd`.
fn password() -> Result<()> {
    let done = Path::new("/etc/hotdesk-password");
    let Some(p) = std::env::var("PASSWORD").ok().filter(|p| !p.is_empty()) else { return Ok(()) };
    if done.exists() {
        return Ok(());
    }
    let mut c = Command::new("chpasswd").stdin(Stdio::piped()).spawn()?;
    writeln!(c.stdin.take().unwrap(), "hotdesk:{p}")?;
    ensure!(c.wait()?.success(), "chpasswd failed");
    std::fs::write(done, "The first password was set. Change it with passwd.\n")?;
    Ok(())
}

fn size(v: &Value) -> PtySize {
    let n = |k: &str, or: u64| v[k].as_u64().unwrap_or(or).clamp(1, 1000) as u16;
    PtySize { rows: n("rows", 24), cols: n("cols", 80), pixel_width: 0, pixel_height: 0 }
}

fn shell(s: UnixStream) -> Result<()> {
    let mut from = BufReader::new(s.try_clone()?);
    let mut head = String::new();
    from.by_ref().take(4096).read_line(&mut head)?;
    let head: Value = serde_json::from_str(&head).context("no greeting")?;
    let pair = native_pty_system().openpty(size(&head))?;
    // Programs open their terminal by its name too.
    if let Some(t) = pair.master.tty_name() {
        chown(t, Some(USER), None)?;
    }
    let mut c = CommandBuilder::new("setpriv");
    c.args([format!("--reuid={USER}"), format!("--regid={USER}")]);
    c.arg("--init-groups");
    if head["admin"] != true {
        // Then `sudo` has no effect, whatever the password.
        c.arg("--no-new-privs");
    }
    let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    let program = passwd.lines().find(|l| l.split(':').nth(2) == Some("1000")).and_then(|l| l.split(':').nth(6)).filter(|p| Path::new(p).exists()).unwrap_or("/bin/bash");
    c.args(["--", program, "-l"]);
    c.env_clear();
    for (k, v) in [("HOME", HOME), ("USER", "hotdesk"), ("LOGNAME", "hotdesk"), ("SHELL", program), ("TERM", "xterm-256color"), ("LANG", "C.UTF-8"), ("PATH", "/usr/local/sbin:/usr/local/bin:/usr/bin")] {
        c.env(k, v);
    }
    c.cwd(if Path::new(HOME).is_dir() { HOME } else { "/" });
    let mut child = pair.slave.spawn_command(c)?;
    drop(pair.slave);
    let (mut out, mut input) = (pair.master.try_clone_reader()?, pair.master.take_writer()?);
    let mut to = s.try_clone()?;
    let printer = std::thread::spawn(move || {
        let mut b = [0; 16384];
        while let Ok(n @ 1..) = out.read(&mut b) {
            if to.write_all(&b[..n]).is_err() {
                break;
            }
        }
        let _ = to.shutdown(std::net::Shutdown::Both);
    });
    let mut h = [0; 5];
    while from.read_exact(&mut h).is_ok() {
        let n = u32::from_le_bytes(h[1..].try_into().unwrap()) as usize;
        ensure!(n <= 1 << 20, "a message of {n} bytes");
        let mut b = vec![0; n];
        from.read_exact(&mut b)?;
        match (h[0], &b[..]) {
            (INPUT, b) => input.write_all(b)?,
            (RESIZE, [r0, r1, c0, c1]) => {
                let (rows, cols) = (u16::from_le_bytes([*r0, *r1]).max(1), u16::from_le_bytes([*c0, *c1]).max(1));
                pair.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })?;
            }
            _ => {}
        }
    }
    // The window is closed, or the shell has ended.
    let _ = child.kill();
    let _ = child.wait();
    drop((input, pair.master));
    let _ = printer.join();
    Ok(())
}
