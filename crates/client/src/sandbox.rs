//! Starts an app so that it sees its own files, its own state and its own window server, and nothing else.

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Mutex,
};

use anyhow::{Context, Result};
use hotdesk_store::Release;
use rustix::process::{Pid, Signal, kill_process};
use tokio::{io::AsyncWriteExt, process::Child};

/// Home folder of every app, inside.
const HOME: &str = "/home/hotdesk";
/// Folders in there that are not part of an app's state.
pub const OUTSIDE: [&str; 3] = [".cache", "Files", ".ld"];

pub struct Places<'a> {
    pub release: &'a Release,
    pub app: &'a Path,
    /// `None` if the app brings no runtime and uses the files of this PC.
    pub runtime: Option<&'a Path>,
    pub state: &'a Path,
    pub cache: &'a Path,
    pub files: Option<&'a Path>,
    pub wayland: &'a Path,
    /// Number of the X11 display, if there is one for this app.
    pub x11: Option<u32>,
    /// Scratch folder of this run.
    pub run: &'a Path,
    /// A document to open, relative to the shared home folder.
    pub file: Option<&'a str>,
    /// Where sounds go, if the app may make any.
    pub pulse: Option<&'a Path>,
    /// The user that apps run as, if this program is root.
    pub user: Option<u32>,
}

pub fn give(at: &Path, user: Option<u32>) -> Result<()> {
    if let Some(u) = user {
        std::os::unix::fs::chown(at, Some(u), Some(u))?;
    }
    Ok(())
}

pub async fn start(p: Places<'_>, procs: &Procs) -> Result<Child> {
    let r = p.release;
    let mut a: Vec<String> = vec![];
    let path = |p: &Path| p.to_string_lossy().into_owned();
    macro_rules! arg { ($($x:expr),*) => { a.extend([$($x.to_string()),*]) }; }
    // Stays until the end of its launcher, so nothing is left running unseen.
    arg!("bwrap", "--die-with-parent", "--new-session", "--unshare-user-try", "--unshare-pid", "--unshare-ipc", "--unshare-uts", "--unshare-cgroup-try", "--hostname", "hotdesk");
    if !r.permissions.network {
        arg!("--unshare-net");
    }
    arg!("--proc", "/proc", "--dev", "/dev", "--perms", "1777", "--tmpfs", "/dev/shm", "--perms", "1777", "--tmpfs", "/tmp", "--tmpfs", "/run", "--perms", "0755", "--dir", "/var");
    match p.runtime {
        Some(rt) => {
            arg!("--ro-bind", path(rt), "/usr", "--perms", "0755", "--tmpfs", "/etc");
            for e in fs::read_dir(rt.join("etc")).into_iter().flatten().flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if !["resolv.conf", "hosts", "passwd", "group", "machine-id", "localtime"].contains(&name.as_str()) {
                    arg!("--symlink", format!("/usr/etc/{name}"), format!("/etc/{name}"));
                }
            }
            for f in ["/etc/resolv.conf", "/etc/hosts", "/etc/localtime"] {
                if let Ok(real) = fs::canonicalize(f) {
                    arg!("--ro-bind", path(&real), f);
                }
            }
        }
        None => arg!("--ro-bind", "/usr", "/usr", "--ro-bind", "/etc", "/etc"),
    }
    for (to, at) in [("usr/lib", "/lib"), ("usr/lib64", "/lib64"), ("usr/bin", "/bin"), ("usr/sbin", "/sbin"), ("../run", "/var/run"), ("../tmp", "/var/tmp")] {
        arg!("--symlink", to, at);
    }
    let (uid, gid) = (p.user.unwrap_or(rustix::process::getuid().as_raw()), p.user.unwrap_or(rustix::process::getgid().as_raw()));
    if p.runtime.is_some() {
        let own = [
            ("passwd", format!("hotdesk:x:{uid}:{gid}:Hotdesk:{HOME}:/bin/sh\nnobody:x:65534:65534::/:/bin/false\n")),
            ("group", format!("hotdesk:x:{gid}:\nnobody:x:65534:\n")),
            // Differs per run, so it doesn't tell apps which PC this is.
            ("machine-id", format!("{}\n", &lift::Hash::of(path(p.run).as_bytes()).hex()[..32])),
        ];
        for (name, text) in own {
            let f = p.run.join(name);
            fs::write(&f, text)?;
            fs::set_permissions(&f, PermissionsExt::from_mode(0o644))?;
            arg!("--ro-bind", path(&f), format!("/etc/{name}"));
        }
    }
    arg!("--ro-bind", path(p.app), "/app", "--perms", "0700", "--dir", format!("/run/user/{uid}"));
    arg!("--bind", path(p.state), HOME, "--bind", path(p.cache), format!("{HOME}/.cache"));
    if let Some(f) = p.files {
        arg!("--bind", path(f), format!("{HOME}/Files"));
    }
    arg!("--ro-bind", path(p.wayland), format!("/run/user/{uid}/wayland-0"));
    if r.permissions.gpu || r.permissions.devices {
        arg!("--dev-bind-try", "/dev/dri", "/dev/dri");
        for d in ["/sys/block", "/sys/bus", "/sys/class", "/sys/dev", "/sys/devices"] {
            arg!("--ro-bind-try", d, d);
        }
    }
    if r.permissions.devices {
        arg!("--dev-bind-try", "/dev/input", "/dev/input", "--ro-bind-try", "/run/udev", "/run/udev");
    }
    let mut env: Vec<(String, String)> = [
        ("HOME", HOME.to_string()),
        ("USER", "hotdesk".into()),
        ("PATH", "/app/bin:/usr/bin".into()),
        ("LANG", "C.UTF-8".into()),
        ("XDG_RUNTIME_DIR", format!("/run/user/{uid}")),
        ("WAYLAND_DISPLAY", "wayland-0".into()),
        ("XDG_SESSION_TYPE", "wayland".into()),
        ("XDG_CURRENT_DESKTOP", "Hotdesk".into()),
        ("XDG_CONFIG_DIRS", "/app/etc/xdg:/etc/xdg".into()),
        ("XDG_DATA_DIRS", "/app/share:/usr/share:/usr/share/runtime/share".into()),
        ("QT_QPA_PLATFORM", "wayland;xcb".into()),
        ("GI_TYPELIB_PATH", "/app/lib/girepository-1.0".into()),
        ("GST_PLUGIN_SYSTEM_PATH", "/app/lib/gstreamer-1.0:/usr/lib/extensions/gstreamer-1.0:/usr/lib/x86_64-linux-gnu/gstreamer-1.0".into()),
    ]
    .map(|(k, v)| (k.into(), v))
    .into();
    if p.runtime.is_some() {
        const GL: &str = "/usr/lib/x86_64-linux-gnu/GL";
        env.push(("LD_LIBRARY_PATH".into(), format!("/app/lib:{GL}/default/lib:{GL}/lib")));
    } else if p.app.join("lib").is_dir() {
        env.push(("LD_LIBRARY_PATH".into(), "/app/lib".into()));
    }
    if let Some(n) = p.x11 {
        arg!("--ro-bind", format!("/tmp/.X11-unix/X{n}"), format!("/tmp/.X11-unix/X{n}"));
        env.push(("DISPLAY".into(), format!(":{n}")));
    }
    if let Some(s) = p.pulse {
        // The two can't see each other's shared memory.
        let conf = p.run.join("pulse.conf");
        fs::write(&conf, "enable-shm=no\nautospawn=no\n")?;
        let dir = format!("/run/user/{uid}/pulse");
        arg!("--ro-bind", path(s), format!("{dir}/native"), "--ro-bind", path(&conf), format!("{dir}/client.conf"));
        env.push(("PULSE_SERVER".into(), format!("unix:{dir}/native")));
        env.push(("PULSE_CLIENTCONFIG".into(), format!("{dir}/client.conf")));
    }
    env.extend(r.env.iter().cloned());
    arg!("--clearenv");
    for (k, v) in env {
        arg!("--setenv", k, v);
    }
    arg!("--chdir", HOME, "--");
    a.extend(r.command.iter().cloned());
    if let Some(f) = p.file {
        arg!(format!("{HOME}/Files/{f}"));
    }

    // Old programs can't handle more open files than this, see `man 2 select`.
    // Waits for a line, so it is in its group before it can start anything.
    let mut c = tokio::process::Command::new("/bin/sh");
    c.args(["-c", "ulimit -Sn 1024 2>/dev/null; read _ && exec \"$0\" \"$@\" </dev/null"]).args(&a).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped()).kill_on_drop(true);
    if let Some(u) = p.user {
        c.uid(u).gid(u);
    }
    let mut child = c.spawn().context("starting bwrap")?;
    procs.begin(child.id().context("it ended at once")?);
    child.stdin.take().context("no input")?.write_all(b"\n").await?;
    Ok(child)
}

/// The processes of one run, to pause and to end.
pub struct Procs(Mutex<Inner>);

struct Inner {
    /// The first process, outside of the sandbox.
    pid: Option<u32>,
    group: Option<PathBuf>,
    lost: bool,
    saving: bool,
}

pub enum Why {
    /// The server is away.
    Lost,
    /// Its files are being copied.
    Saving,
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
        Self(Mutex::new(Inner { pid: None, group, lost: false, saving: false }))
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

    /// Pauses the app, or lets it go on once nothing speaks against it.
    pub fn hold(&self, why: Why, on: bool) {
        let mut i = self.0.lock().unwrap();
        let before = i.lost || i.saving;
        *(match why {
            Why::Lost => &mut i.lost,
            Why::Saving => &mut i.saving,
        }) = on;
        if before != (i.lost || i.saving) {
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
        let on = self.lost || self.saving;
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
