//! Starts an app so that it sees the files of the server and the home folder of its login there, and of this PC only
//! what it needs to show something. That is no wall: whoever can start apps may do so anyway.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
};

use anyhow::{Context, Result};
use lift::{Hash, StartApp};
use rustix::process::{Pid, Signal, kill_process};
use tokio::{io::AsyncWriteExt, process::{Child, ChildStdin}};

/// Runs an app, and beside it whatever else is to be started where it is, one command per line. That part belongs to
/// nobody, so the app doesn't see a child that it never had.
const BESIDE: &str = r#"(while IFS= read -r c; do eval "$c" & done <&3 3<&- &); exec "$@" 3<&-"#;
/// Where all files of the server are, inside.
const SYSTEM: &str = "/run/system";
/// What games would otherwise do again and again, in `~/.cache`: the copy that Steam's container makes of its system
/// whenever a game starts, and what shaders became for this graphics card. In the home folder, the copy would take
/// thousands of hard links over the network, which also make each file look changed.
const KEPT: [&str; 4] = ["pressure-vessel", "mesa_shader_cache", "mesa_shader_cache_db", "radv_builtin_shaders"];
/// These are about this PC.
const OURS: [&str; 6] = ["resolv.conf", "hosts", "hostname", "localtime", "machine-id", "mtab"];

pub struct Places<'a> {
    pub start: &'a StartApp,
    pub system: &'a Path,
    pub home: &'a Path,
    /// What apps can make again if they have to, which stays on this PC.
    pub cache: &'a Path,
    pub wayland: &'a Path,
    /// Number of the X11 display.
    pub x11: Option<u32>,
    /// Scratch folder of this run.
    pub run: &'a Path,
    /// Folder with the sockets of the sound services, if there are any.
    pub sound: Option<&'a Path>,
    /// Stands for the server.
    pub machine: Hash,
    /// The user that apps run as, if this program is root.
    pub user: Option<u32>,
    /// Where on the drive of this PC to keep [`KEPT`], if it may be used.
    pub drive: Option<PathBuf>,
}

pub fn give(at: &Path, user: Option<u32>) -> Result<()> {
    if let Some(u) = user {
        std::os::unix::fs::chown(at, Some(u), Some(u))?;
    }
    Ok(())
}

/// Returns also where to write what else to start.
pub async fn start(p: Places<'_>, procs: &Procs) -> Result<(Child, ChildStdin)> {
    let login = &p.start.login;
    let (uid, home) = (login.uid, &login.home);
    let mut a: Vec<String> = vec![];
    let path = |p: &Path| p.to_string_lossy().into_owned();
    macro_rules! arg { ($($x:expr),*) => { a.extend([$($x.to_string()),*]) }; }
    // Stays until the end of its launcher, so nothing is left running unseen.
    arg!("bwrap", "--die-with-parent", "--new-session", "--unshare-user", "--uid", uid, "--gid", login.gid, "--unshare-pid", "--unshare-uts", "--hostname", "hotdesk");
    arg!("--proc", "/proc", "--dev-bind", "/dev", "/dev", "--perms", "1777", "--tmpfs", "/dev/shm", "--perms", "1777", "--tmpfs", "/tmp", "--tmpfs", "/run", "--tmpfs", "/var", "--tmpfs", "/etc", "--ro-bind", "/sys", "/sys");
    arg!("--ro-bind", path(p.system), SYSTEM);
    for d in ["usr", "opt", "var/cache/fontconfig"] {
        arg!("--ro-bind-try", path(&p.system.join(d)), format!("/{d}"));
    }
    for (to, at) in [("usr/lib", "/lib"), ("usr/lib", "/lib64"), ("usr/bin", "/bin"), ("usr/bin", "/sbin"), ("../run", "/var/run"), ("../tmp", "/var/tmp")] {
        arg!("--symlink", to, at);
    }
    for e in fs::read_dir(p.system.join("etc")).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if !OURS.contains(&name.as_str()) {
            arg!("--symlink", format!("{SYSTEM}/etc/{name}"), format!("/etc/{name}"));
        }
    }
    for f in ["/etc/resolv.conf", "/etc/hosts", "/etc/localtime"] {
        if let Ok(real) = fs::canonicalize(f) {
            arg!("--ro-bind", path(&real), f);
        }
    }
    // Apps recognize the machine that a home folder belongs to by this.
    for (name, text) in [("hostname", "hotdesk\n".into()), ("machine-id", format!("{}\n", &p.machine.hex()[..32]))] {
        let f = p.run.join(name);
        fs::write(&f, text)?;
        fs::set_permissions(&f, PermissionsExt::from_mode(0o644))?;
        arg!("--ro-bind", path(&f), format!("/etc/{name}"));
    }
    arg!("--symlink", "/proc/self/mounts", "/etc/mtab");
    let runtime = format!("/run/user/{uid}");
    arg!("--perms", "0700", "--dir", runtime);
    arg!("--bind", path(p.home), home, "--bind", path(p.cache), format!("{home}/.cache"));
    arg!("--ro-bind", path(p.wayland), format!("{runtime}/wayland-0"), "--ro-bind-try", "/run/udev", "/run/udev");
    let lang = fs::read_to_string(p.system.join("etc/locale.conf")).ok().and_then(|t| t.lines().find_map(|l| l.strip_prefix("LANG=")).map(|l| l.trim_matches('"').to_string()));
    let mut env: Vec<(&str, String)> = vec![
        ("HOME", home.clone()),
        ("USER", login.name.clone()),
        ("LOGNAME", login.name.clone()),
        ("SHELL", login.shell.clone()),
        ("PATH", format!("{home}/.local/bin:/usr/local/bin:/usr/bin")),
        ("LANG", lang.filter(|l| !l.is_empty()).unwrap_or("C.UTF-8".into())),
        ("XDG_RUNTIME_DIR", runtime.clone()),
        ("WAYLAND_DISPLAY", "wayland-0".into()),
        ("XDG_SESSION_TYPE", "wayland".into()),
        ("XDG_CURRENT_DESKTOP", "Hotdesk".into()),
        ("QT_QPA_PLATFORM", "wayland;xcb".into()),
        ("SDL_VIDEODRIVER", "wayland,x11".into()),
        ("SDL_VIDEO_DRIVER", "wayland,x11".into()),
        ("ELECTRON_OZONE_PLATFORM_HINT", "auto".into()),
        // There is no way to mount something inside.
        ("APPIMAGE_EXTRACT_AND_RUN", "1".into()),
    ];
    if let Some(d) = &p.drive {
        for name in KEPT {
            let at = d.join(name);
            for f in [&at, &p.cache.join(name)] {
                fs::create_dir_all(f)?;
                give(f, p.user)?;
            }
            fs::set_permissions(d, PermissionsExt::from_mode(0o700))?;
            give(d, p.user)?;
            arg!("--bind", path(&at), format!("{home}/.cache/{name}"));
        }
        env.push(("PRESSURE_VESSEL_VARIABLE_DIR", format!("{home}/.cache/{}", KEPT[0])));
    }
    if let Some(n) = p.x11 {
        arg!("--ro-bind", format!("/tmp/.X11-unix/X{n}"), format!("/tmp/.X11-unix/X{n}"));
        env.push(("DISPLAY", format!(":{n}")));
    }
    if let Some(s) = p.sound {
        // The two can't see each other's shared memory.
        let conf = p.run.join("pulse.conf");
        fs::write(&conf, "enable-shm=no\nautospawn=no\n")?;
        arg!("--ro-bind-try", path(&s.join("pulse/native")), format!("{runtime}/pulse/native"), "--ro-bind", path(&conf), format!("{runtime}/pulse/client.conf"));
        arg!("--ro-bind-try", path(&s.join("pipewire-0")), format!("{runtime}/pipewire-0"));
        env.push(("PULSE_SERVER", format!("unix:{runtime}/pulse/native")));
        env.push(("PULSE_CLIENTCONFIG", format!("{runtime}/pulse/client.conf")));
    }
    arg!("--clearenv");
    for (k, v) in env {
        arg!("--setenv", k, v);
    }
    let folder = p.start.folder.as_deref().filter(|f| Path::new(f).starts_with(home) || Path::new(f).starts_with("/usr") || Path::new(f).starts_with("/opt"));
    arg!("--chdir", folder.unwrap_or(home), "--");
    if p.system.join("usr/bin/dbus-run-session").exists() {
        arg!("dbus-run-session", "--");
    }
    arg!("sh", "-c", BESIDE, "sh");
    a.extend(p.start.command.iter().cloned());

    // Old programs can't handle more open files than this, see `man 2 select`.
    // Waits for a line, so it is in its group before it can start anything.
    let mut c = tokio::process::Command::new("/bin/sh");
    c.args(["-c", "ulimit -Sn 1024 2>/dev/null; read _ && exec \"$0\" \"$@\" 3<&0 </dev/null"]).args(&a).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(u) = p.user {
        c.uid(u).gid(u);
    }
    let mut child = c.spawn().context("starting bwrap")?;
    procs.begin(child.id().context("it ended at once")?);
    let mut more = child.stdin.take().context("no input")?;
    more.write_all(b"\n").await?;
    Ok((child, more))
}

/// A line for [`BESIDE`], if it can be one.
pub fn line(command: &[String]) -> Option<String> {
    let words: Vec<_> = command.iter().map(|w| format!("'{}'", w.replace('\'', r"'\''"))).collect();
    (!command.is_empty() && !command.iter().any(|w| w.contains(['\n', '\0']))).then(|| words.join(" ") + "\n")
}

/// The processes of one run, to pause and to end.
pub struct Procs(Mutex<Inner>);

struct Inner {
    /// The first process, outside of the sandbox.
    pid: Option<u32>,
    group: Option<PathBuf>,
    lost: bool,
}

/// Folder of this program's own control group, if it may make others in it.
fn groups() -> Option<PathBuf> {
    let own = fs::read_to_string("/proc/self/cgroup").ok()?;
    let p = Path::new("/sys/fs/cgroup").join(own.lines().find_map(|l| l.strip_prefix("0::/"))?);
    p.join("cgroup.freeze").exists().then_some(p)
}

impl Procs {
    pub fn new(run: u64) -> Self {
        let group = groups().map(|g| g.join(format!("run-{run}"))).filter(|g| fs::create_dir(g).is_ok() && g.join("cgroup.freeze").exists());
        Self(Mutex::new(Inner { pid: None, group, lost: false }))
    }

    fn begin(&self, pid: u32) {
        let mut i = self.0.lock().unwrap();
        i.pid = Some(pid);
        if let Some(g) = &i.group
            && let Err(e) = fs::write(g.join("cgroup.procs"), pid.to_string())
        {
            tracing::info!("pausing with signals, because there are no control groups: {e}");
            let _ = fs::remove_dir(g);
            i.group = None;
        }
        if i.lost {
            i.apply();
        }
    }

    /// Pauses the app while the server is away.
    pub fn hold(&self, on: bool) {
        let mut i = self.0.lock().unwrap();
        if std::mem::replace(&mut i.lost, on) != on {
            i.apply();
        }
    }

    /// Asks every process to end.
    pub fn ask(&self) {
        let i = self.0.lock().unwrap();
        // The outermost ones belong to the sandbox, and would take the app with them.
        i.signal(Signal::TERM, 3);
    }

    pub fn kill(&self) {
        if let Some(p) = self.0.lock().unwrap().pid.and_then(|p| Pid::from_raw(p as i32)) {
            let _ = kill_process(p, Signal::KILL);
        }
    }

    /// The first process was waited for, so its number means nothing any more.
    pub fn ended(&self) {
        let mut i = self.0.lock().unwrap();
        i.pid = None;
        if let Some(g) = i.group.take() {
            let _ = fs::write(g.join("cgroup.kill"), "1");
            for _ in 0..50 {
                if fs::remove_dir(&g).is_ok() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
    }
}

impl Inner {
    fn apply(&self) {
        let on = self.lost;
        match &self.group {
            Some(g) => {
                if let Err(e) = fs::write(g.join("cgroup.freeze"), if on { "1" } else { "0" }) {
                    tracing::error!("can't pause an app: {e}");
                }
            }
            None => self.signal(if on { Signal::STOP } else { Signal::CONT }, 1),
        }
    }

    /// Everything below the first process, parents first. `depth` skips the outermost ones.
    fn signal(&self, s: Signal, depth: usize) {
        let mut level: Vec<u32> = self.pid.into_iter().collect();
        for d in 0.. {
            if d >= depth {
                for p in level.iter().filter_map(|p| Pid::from_raw(*p as i32)) {
                    let _ = kill_process(p, s);
                }
            }
            let next = |p: &u32| {
                let tasks = fs::read_dir(format!("/proc/{p}/task")).into_iter().flatten().flatten();
                tasks.filter_map(|t| fs::read_to_string(t.path().join("children")).ok()).flat_map(|c| c.split_whitespace().filter_map(|c| c.parse().ok()).collect::<Vec<u32>>()).collect::<Vec<_>>()
            };
            level = level.iter().flat_map(next).collect();
            if level.is_empty() {
                break;
            }
        }
    }
}
