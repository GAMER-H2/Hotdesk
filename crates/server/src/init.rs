//! What a machine does when it starts. In a container, the server is the first program, and has the duties of one.

use std::{
    os::unix::{fs::PermissionsExt, process::CommandExt},
    process::Command,
};

use anyhow::{Context, Result};

use crate::logins;

/// Runs the server. If this is the first program of the system, the server gets a process of its own, and this one
/// looks after whatever nobody else waits for.
pub fn first(serve: impl FnOnce() -> Result<()>) -> Result<()> {
    if std::process::id() != 1 {
        return serve();
    }
    unsafe {
        let mut set = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for s in [libc::SIGTERM, libc::SIGINT, libc::SIGCHLD] {
            libc::sigaddset(&mut set, s);
        }
        libc::sigprocmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        let mut c = Command::new("/proc/self/exe");
        c.arg0("hotdesk-server").args(std::env::args_os().skip(1)).pre_exec(move || {
            libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
            Ok(())
        });
        let child = c.spawn().context("starting the server")?.id() as libc::pid_t;
        loop {
            match libc::sigwaitinfo(&set, std::ptr::null_mut()) {
                libc::SIGCHLD => loop {
                    let mut status = 0;
                    let who = libc::waitpid(-1, &mut status, libc::WNOHANG);
                    if who == child {
                        std::process::exit(if libc::WIFEXITED(status) { libc::WEXITSTATUS(status) } else { 1 });
                    }
                    if who <= 0 {
                        break;
                    }
                },
                s if s > 0 => _ = libc::kill(child, s),
                _ => {}
            }
        }
    }
}

/// Before anything else: enough open files, the command for terminals, and the first login.
pub fn prepare() -> Result<()> {
    unsafe {
        let mut l: libc::rlimit = std::mem::zeroed();
        libc::getrlimit(libc::RLIMIT_NOFILE, &mut l);
        l.rlim_cur = l.rlim_max;
        libc::setrlimit(libc::RLIMIT_NOFILE, &l);
    }
    if !logins::root() {
        tracing::warn!("this doesn't run as root, so everyone who joins is whoever started it");
        return Ok(());
    }
    // Terminals of a container find the command, even though it isn't part of a package.
    let (me, name) = (std::env::current_exe()?, std::path::Path::new("/usr/local/bin/hotdesk"));
    if me.parent() == Some(std::path::Path::new("/")) && std::fs::read_link(name).ok().as_ref() != Some(&me) {
        let _ = std::fs::remove_file(name);
        std::fs::create_dir_all("/usr/local/bin")?;
        std::os::unix::fs::symlink(&me, name)?;
    }
    let get = |k| std::env::var(k).ok().filter(|v: &String| !v.is_empty());
    if logins::all().is_empty()
        && let (Some(name), Some(password)) = (get("HOTDESK_LOGIN"), get("HOTDESK_PASSWORD"))
    {
        logins::add(&name, &password, true).with_context(|| format!("making the login {name}"))?;
        tracing::info!("made the login {name}, which can use sudo");
    }
    Ok(())
}

/// What the server keeps is about everyone, so nobody else reads it.
pub fn private(dir: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    Ok(std::fs::set_permissions(dir, PermissionsExt::from_mode(0o700))?)
}
