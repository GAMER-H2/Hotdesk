//! The logins of this system. They are ordinary Unix users, made and changed with the ordinary tools, and whoever may
//! use `sudo` is an admin.

use std::{
    io::Write,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail, ensure};
pub use lift::Login;

/// Members may use `sudo`, as is the custom on Arch.
const ADMINS: &str = "wheel";
/// Other than the folder of someone, there is nothing for these.
const SHELLS: [&str; 3] = ["nologin", "false", "sync"];

fn me() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Whether this server can act for others. Without that, it only knows whoever started it.
pub fn root() -> bool {
    me() == 0
}

/// Everyone who can log in, in the order they were made.
pub fn all() -> Vec<Login> {
    let text = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
    parse(&text, |uid| if root() { (1000..60_000).contains(&uid) } else { uid == me() })
}

fn parse(text: &str, wanted: impl Fn(u32) -> bool) -> Vec<Login> {
    let one = |l: &str| {
        let f: Vec<&str> = l.split(':').collect();
        let [name, _, uid, gid, _, home, shell] = f[..] else { return None };
        let l = Login { name: name.into(), uid: uid.parse().ok()?, gid: gid.parse().ok()?, home: home.into(), shell: if shell.is_empty() { "/bin/sh" } else { shell }.into() };
        (wanted(l.uid) && home.starts_with('/') && !SHELLS.iter().any(|s| shell.ends_with(s))).then_some(l)
    };
    let mut v: Vec<Login> = text.lines().filter_map(one).collect();
    v.sort_by_key(|l| l.uid);
    v
}

pub fn find(name: &str) -> Option<Login> {
    all().into_iter().find(|l| l.name == name)
}

/// The groups someone is in, besides their own.
fn groups(name: &str) -> Vec<(String, u32)> {
    let text = std::fs::read_to_string("/etc/group").unwrap_or_default();
    members(&text, name)
}

fn members(text: &str, name: &str) -> Vec<(String, u32)> {
    let one = |l: &str| {
        let f: Vec<&str> = l.split(':').collect();
        let [group, _, gid, who] = f[..] else { return None };
        who.split(',').any(|w| w == name).then_some((group.to_string(), gid.parse().ok()?))
    };
    text.lines().filter_map(one).collect()
}

pub fn is_admin(name: &str) -> bool {
    groups(name).iter().any(|g| g.0 == ADMINS)
}

/// The one a PC belongs to if nobody chose: the first that may use `sudo`.
pub fn first() -> Option<Login> {
    let all = all();
    all.iter().find(|l| is_admin(&l.name)).or(all.first()).cloned()
}

fn run(c: &mut Command, input: &str) -> Result<()> {
    let name = c.get_program().to_string_lossy().into_owned();
    let mut p = c.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().with_context(|| format!("starting {name}"))?;
    // It may have ended already, and says why.
    let _ = p.stdin.take().unwrap().write_all(input.as_bytes());
    let o = p.wait_with_output()?;
    let said = String::from_utf8_lossy(&o.stderr);
    ensure!(o.status.success(), "{}", said.lines().last().filter(|l| !l.is_empty()).unwrap_or(&format!("{name} failed")));
    Ok(())
}

pub fn set_password(name: &str, password: &str) -> Result<()> {
    ensure!(!password.is_empty() && !password.contains(['\n', '\0']), "that is no password");
    ensure!(find(name).is_some(), "there is no login {name}");
    run(&mut Command::new("chpasswd"), &format!("{name}:{password}\n"))
}

pub fn add(name: &str, password: &str, admin: bool) -> Result<()> {
    let mut chars = name.chars();
    let good = chars.next().is_some_and(|c| c.is_ascii_lowercase()) && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c)) && name.len() <= 32;
    ensure!(good, "a login has small letters, digits, _ and - only, and starts with a letter");
    ensure!(!password.is_empty() && !password.contains(['\n', '\0']), "it needs a password");
    run(Command::new("useradd").args(["-m", name]), "")?;
    set_password(name, password)?;
    if admin { set_admin(name, true) } else { Ok(()) }
}

pub fn set_admin(name: &str, on: bool) -> Result<()> {
    ensure!(find(name).is_some(), "there is no login {name}");
    if !on && is_admin(name) && all().iter().filter(|l| is_admin(&l.name)).count() == 1 {
        bail!("someone has to be able to use sudo");
    }
    if on == is_admin(name) {
        return Ok(());
    }
    run(Command::new("gpasswd").args([if on { "-a" } else { "-d" }, name, ADMINS]), "")
}

/// Whether this is their password. Asks the program that lock screens ask.
pub fn check(name: &str, password: &str) -> bool {
    let Some(l) = find(name) else { return false };
    let c = Command::new("unix_chkpwd").args([l.name.as_str(), "nonull"]).env("PATH", "/usr/bin:/usr/sbin:/sbin").stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let Ok(mut c) = c else {
        tracing::error!("unix_chkpwd is missing, so nobody can sign in");
        return false;
    };
    let sent = c.stdin.take().unwrap().write_all(&[password.as_bytes(), &[0]].concat()).is_ok();
    c.wait().is_ok_and(|s| s.success()) && sent
}

/// While this lives, whatever this thread does with files happens with the rights of a login.
pub struct As(());

impl As {
    pub fn new(l: &Login) -> Self {
        if root() {
            let mut all: Vec<libc::gid_t> = groups(&l.name).into_iter().map(|g| g.1).collect();
            all.push(l.gid);
            // The library would change every thread, and these calls only this one.
            unsafe {
                libc::syscall(libc::SYS_setgroups, all.len(), all.as_ptr());
                libc::syscall(libc::SYS_setfsgid, l.gid);
                libc::syscall(libc::SYS_setfsuid, l.uid);
            }
            // The answer is always the one before, so asking for nobody tells what it is now.
            let now = unsafe { libc::syscall(libc::SYS_setfsuid, u32::MAX) };
            assert_eq!(now as u32, l.uid, "acting for someone else must never fail silently");
        }
        Self(())
    }
}

impl Drop for As {
    fn drop(&mut self) {
        if root() {
            unsafe {
                libc::syscall(libc::SYS_setfsuid, 0);
                libc::syscall(libc::SYS_setfsgid, 0);
                libc::syscall(libc::SYS_setgroups, 0, std::ptr::null::<libc::gid_t>());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_people_can_log_in() {
        let text = "root:x:0:0::/root:/usr/bin/bash\nkim:x:1001:1001::/home/kim:/usr/bin/fish\nalex:x:1000:1000::/home/alex:\nhttp:x:33:33::/srv:/usr/bin/nologin\nbuild:x:1002:1002::/:/usr/bin/nologin\nbroken";
        let all = parse(text, |u| u >= 1000);
        assert_eq!(all.iter().map(|l| (l.name.as_str(), l.shell.as_str())).collect::<Vec<_>>(), [("alex", "/bin/sh"), ("kim", "/usr/bin/fish")]);
        assert_eq!(members("wheel:x:998:alex,kim\naudio:x:996:alexa\n", "alex"), [("wheel".to_string(), 998)]);
    }

    #[test]
    fn names_are_checked() {
        for n in ["", "-r", "Root", "a:b", "a b", "../x", "1a"] {
            assert!(add(n, "x", false).unwrap_err().to_string().contains("small letters"), "{n}");
        }
    }
}
