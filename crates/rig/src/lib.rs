//! A whole Hotdesk on one machine, for tests: a server, PCs with a screen that nobody sees, and a network between them
//! that can be slow or gone. Expects `porthole` and `ui-host` in the path, next to this workspace's own programs.
//!
//! It makes logins, so it only runs as root, which is best done in a container.

use std::{
    net::{SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use porthole_ipc::{Button, Conn, FromTest, Info, Rect, Role, ToTest};
use serde_json::{Value, json};

pub const TOKEN: &str = "a-token-for-tests";

pub fn until<T>(what: &str, f: impl FnMut() -> Option<T>) -> T {
    within(what, 20, f)
}

pub fn within<T>(what: &str, secs: u64, mut f: impl FnMut() -> Option<T>) -> T {
    let start = Instant::now();
    loop {
        if let Some(t) = f() {
            return t;
        }
        assert!(start.elapsed() < Duration::from_secs(secs), "waited too long for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A program of this workspace, as built for this test run.
fn program(name: &str) -> PathBuf {
    if let Some(d) = std::env::var_os("HOTDESK_BIN") {
        return Path::new(&d).join(name);
    }
    // Next to the test itself, or a folder up from it.
    let me = std::env::current_exe().unwrap();
    let found = me.ancestors().skip(1).map(|d| d.join(name)).find(|p| p.is_file());
    found.unwrap_or(name.into())
}

fn log(dir: &Path, name: &str) -> Stdio {
    std::fs::File::options().create(true).append(true).open(dir.join(name)).unwrap().into()
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        // Nicely, so that mounts go away.
        let _ = Command::new("kill").arg(self.0.id().to_string()).status();
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if self.0.try_wait().is_ok_and(|s| s.is_some()) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Can use `sudo`, and is who every PC belongs to at first.
pub const ALEX: &str = "rig-alex";
/// Can't.
pub const KIM: &str = "rig-kim";

fn run(program: &str, args: &[&str]) -> bool {
    Command::new(program).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().unwrap().success()
}

/// Makes the two logins, with empty home folders.
fn logins() {
    for name in [ALEX, KIM] {
        run("userdel", &["-rf", name]);
        assert!(run("useradd", &["-m", name]), "making a login. These tests run as root, best in a container");
        for d in ["Documents", "Downloads", "Music", "Pictures", "Videos"] {
            let d = home(name).join(d);
            std::fs::create_dir(&d).unwrap();
            assert!(run("chown", &[&format!("{name}:"), d.to_str().unwrap()]));
        }
    }
    assert!(run("gpasswd", &["-a", ALEX, "wheel"]));
}

pub fn home(login: &str) -> PathBuf {
    Path::new("/home").join(login)
}

pub struct Server {
    pub dir: PathBuf,
    port: u16,
    child: Option<Killed>,
}

impl Server {
    pub fn new(dir: &Path) -> Self {
        logins();
        let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let mut s = Self { dir: dir.into(), port, child: None };
        s.start();
        s
    }

    pub fn start(&mut self) {
        let mut c = Command::new(program("hotdesk-server"));
        c.arg("serve").env("HOTDESK_RUN", self.meet()).env("HOTDESK_DATA", self.dir.join("server")).env("HOTDESK_NAME", "Test server").env("HOTDESK_TOKEN", TOKEN);
        c.env("HOTDESK_LISTEN", format!("127.0.0.1:{}", self.port)).env("HOTDESK_WEB", format!("127.0.0.1:{}", self.port));
        c.env("HOTDESK_LOG", "info,hotdesk_server=debug").stdin(Stdio::null()).stdout(Stdio::null()).stderr(log(&self.dir, "server.log"));
        self.child = Some(Killed(c.spawn().expect("starting the server")));
        until("the server", || std::net::TcpStream::connect(("127.0.0.1", self.port)).ok());
    }

    /// As if its machine lost power.
    pub fn crash(&mut self) {
        let mut c = self.child.take().unwrap();
        c.0.kill().unwrap();
        c.0.wait().unwrap();
    }

    /// One command, as on the command line.
    pub fn run(&self, args: &[&str]) -> String {
        let o = Command::new(program("hotdesk-server")).args(args).env("HOTDESK_RUN", self.meet()).env("HOTDESK_WEB", format!("127.0.0.1:{}", self.port)).output().unwrap();
        assert!(o.status.success(), "{args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into()
    }

    /// The code of a PC, by its name.
    pub fn code(&self, pc: &str) -> String {
        let all = self.run(&["status"]);
        all.lines().find(|l| l.contains(pc)).and_then(|l| l.split_whitespace().nth(1)).expect("a PC with that name").into()
    }

    pub fn home(&self) -> PathBuf {
        home(ALEX)
    }

    /// Where commands find the server.
    fn meet(&self) -> PathBuf {
        self.dir.join("meet")
    }

    /// What to type in a terminal to run something on a PC.
    pub fn on_pc(&self) -> String {
        format!("HOTDESK_RUN={} {} run", self.meet().display(), program("hotdesk-server").display())
    }

    pub fn addr(&self) -> SocketAddr {
        ([127, 0, 0, 1], self.port).into()
    }
}

/// The network between one PC and the server.
pub struct Wire {
    pub addr: SocketAddr,
    /// Microseconds one way.
    pub delay: Arc<AtomicU64>,
    /// As fast as a Wi-Fi and with its losses, instead of as fast as it can.
    pub wifi: Arc<AtomicBool>,
    pub cut: Arc<AtomicBool>,
    pub bytes: Arc<AtomicU64>,
}

impl Wire {
    pub fn to(server: SocketAddr) -> Self {
        let near = UdpSocket::bind("127.0.0.1:0").unwrap();
        let far = UdpSocket::bind("127.0.0.1:0").unwrap();
        far.connect(server).unwrap();
        let w = Self { addr: near.local_addr().unwrap(), delay: Arc::default(), wifi: Arc::default(), cut: Arc::default(), bytes: Arc::default() };
        let client = Arc::new(std::sync::Mutex::new(None::<SocketAddr>));
        for back in [false, true] {
            let (near, far, client) = (near.try_clone().unwrap(), far.try_clone().unwrap(), client.clone());
            let (delay, wifi, cut, bytes) = (w.delay.clone(), w.wifi.clone(), w.cut.clone(), w.bytes.clone());
            let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
            let (n2, f2, c2) = (near.try_clone().unwrap(), far.try_clone().unwrap(), client.clone());
            std::thread::spawn(move || {
                let mut b = [0; 65536];
                let (begun, mut free, mut count) = (Instant::now(), Instant::now(), 0u64);
                loop {
                    let n = if back {
                        // Refused while the server is down, which the client should hear nothing of.
                        let Ok(n) = far.recv(&mut b) else { continue };
                        n
                    } else {
                        let Ok((n, from)) = near.recv_from(&mut b) else { continue };
                        *client.lock().unwrap() = Some(from);
                        n
                    };
                    if !cut.load(Ordering::Relaxed) {
                        let mut at = Instant::now();
                        if wifi.load(Ordering::Relaxed) {
                            // 500 Mbit/s, a queue of 1 MB, every 500th packet lost, and packets that come every 2 ms.
                            count += 1;
                            free = free.max(at);
                            if count.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32 < (1 << 32) / 500 || free - at > Duration::from_millis(16) {
                                continue;
                            }
                            free += Duration::from_nanos((n as u64 + 60) * 16);
                            at = begun + Duration::from_micros((free - begun).as_micros().next_multiple_of(2000) as u64);
                        }
                        bytes.fetch_add(n as u64, Ordering::Relaxed);
                        if tx.send((at + Duration::from_micros(delay.load(Ordering::Relaxed)), b[..n].to_vec())).is_err() {
                            return;
                        }
                    }
                }
            });
            std::thread::spawn(move || {
                while let Ok((at, b)) = rx.recv() {
                    std::thread::sleep(at.saturating_duration_since(Instant::now()));
                    let _ = if back { c2.lock().unwrap().map_or(Ok(0), |c| n2.send_to(&b, c)) } else { f2.send(&b) };
                }
            });
        }
        w
    }
}

pub struct Pc {
    pub name: String,
    pub dir: PathBuf,
    pub wire: Wire,
    screen: Option<Killed>,
    client: Option<Killed>,
    extra: Option<Killed>,
    user: Conn,
}

impl Pc {
    pub fn new(s: &Server, name: &str, size: (u32, u32)) -> Self {
        Self::with(s, name, size, &[])
    }

    pub fn with(s: &Server, name: &str, size: (u32, u32), env: &[(&str, &str)]) -> Self {
        let dir = s.dir.join(name);
        std::fs::create_dir_all(dir.join("run")).unwrap();
        let sock = dir.join("run/porthole.sock");
        let mut c = Command::new(std::env::var_os("PORTHOLE").unwrap_or("porthole".into()));
        c.args(["--headless", &format!("{}x{}", size.0, size.1), "--test", "--socket"]).arg(&sock).stderr(log(&dir, "porthole.log"));
        if let Some(gpu) = std::env::var_os("HOTDESK_GPU") {
            c.arg("--gpu").arg(gpu);
        }
        let screen = Some(Killed(c.spawn().expect("starting porthole")));
        let user = until("Porthole", || Conn::connect(&sock, Role::Test).ok());
        let mut p = Self { name: name.into(), dir, wire: Wire::to(s.addr()), screen, client: None, extra: None, user };
        p.start(env);
        p
    }

    /// Starts the client, again if it was there before.
    pub fn start(&mut self, env: &[(&str, &str)]) {
        self.client = None;
        // Few open files, so a test notices if it keeps too many.
        let mut c = Command::new("sh");
        c.args(["-c", "ulimit -n 800; exec \"$0\""]).arg(program("hotdesk-client"));
        c.env("PORTHOLE_SOCKET", self.dir.join("run/porthole.sock")).env("HOTDESK_DATA", self.dir.join("data")).env("HOTDESK_RUN", self.dir.join("run"));
        c.env("HOTDESK_SERVER", self.wire.addr.to_string()).env("HOTDESK_TOKEN", TOKEN).env("HOTDESK_NAME", &self.name);
        c.env("HOTDESK_LOG", "info,hotdesk_client=debug,fuser=error").envs(env.iter().copied()).stdin(Stdio::null()).stderr(log(&self.dir, "client.log"));
        self.client = Some(Killed(c.spawn().expect("starting the client")));
    }

    pub fn recovery(&mut self) {
        let mut c = Command::new(program("hotdesk-recovery"));
        c.env("PORTHOLE_SOCKET", self.dir.join("run/porthole.sock")).env("HOTDESK_RUN", self.dir.join("run")).stdin(Stdio::null()).stderr(log(&self.dir, "recovery.log"));
        self.extra = Some(Killed(c.spawn().expect("starting the recovery tools")));
    }

    /// Whether the client has ended by itself.
    pub fn ended(&mut self) -> bool {
        self.client.as_mut().unwrap().0.try_wait().unwrap().is_some_and(|s| s.success())
    }

    /// Logs out, and waits until that is done.
    pub fn leave(&mut self) {
        self.ask(json!({ "do": "leave", "now": true }));
        within("the end of the session", 10, || self.ended().then_some(()));
    }

    /// As if the PC lost power. Its files stay.
    pub fn crash(&mut self) {
        let mut c = self.client.take().unwrap();
        c.0.kill().unwrap();
        c.0.wait().unwrap();
    }

    pub fn act(&mut self, m: FromTest) -> ToTest {
        self.user.send(&m).unwrap();
        until("an answer from Porthole", || self.user.recv().unwrap().map(|m| m.0))
    }

    pub fn info(&mut self) -> Info {
        match self.act(FromTest::Info) {
            ToTest::Info(i) => i,
            m => panic!("{m:?}"),
        }
    }

    pub fn live(&mut self) {
        self.thawed();
        within("the panel", 10, || (self.info().surfaces >= 1).then_some(()));
    }

    pub fn thawed(&mut self) {
        within("the desk", 30, || self.info().frozen.is_none().then_some(()));
    }

    pub fn shot(&mut self, name: &str) -> tiny_skia::Pixmap {
        let path = self.dir.join("shot.png");
        assert_eq!(self.act(FromTest::Shot { path: path.to_str().unwrap().into() }), ToTest::Done);
        if let Some(keep) = std::env::var_os("HOTDESK_SHOTS") {
            std::fs::copy(&path, Path::new(&keep).join(format!("{name}.png"))).unwrap();
        }
        tiny_skia::Pixmap::load_png(path).unwrap()
    }

    pub fn window(&mut self, title: &str) -> Option<(u64, Rect)> {
        self.info().windows.into_iter().find(|w| w.1.contains(title)).map(|w| (w.0, w.2))
    }

    pub fn wait_window(&mut self, title: &str) -> (u64, Rect) {
        within(&format!("a window with {title:?} on {}", self.name), 60, || self.window(title))
    }

    pub fn to(&mut self, x: f32, y: f32) {
        self.act(FromTest::Move { x: x as f64, y: y as f64 });
    }

    pub fn click(&mut self, x: f32, y: f32) {
        self.to(x, y);
        self.button(true);
        self.button(false);
    }

    pub fn button(&mut self, down: bool) {
        self.act(FromTest::Button { button: Button::Left, down });
    }

    pub fn key(&mut self, code: u32) {
        self.act(FromTest::Key { code, down: true });
        self.act(FromTest::Key { code, down: false });
    }

    pub fn with_key(&mut self, held: u32, code: u32) {
        self.act(FromTest::Key { code: held, down: true });
        self.key(code);
        self.act(FromTest::Key { code: held, down: false });
    }

    /// Types on a US keyboard.
    pub fn text(&mut self, s: &str) {
        const ROWS: [(u32, &str); 4] = [(2, "1234567890-="), (16, "qwertyuiop[]"), (30, "asdfghjkl;'`"), (44, "zxcvbnm,./")];
        const SHIFTED: [(char, char); 10] = [('!', '1'), ('"', '\''), ('>', '.'), (':', ';'), ('_', '-'), ('$', '4'), ('&', '7'), ('?', '/'), ('*', '8'), ('|', '\\')];
        for c in s.chars() {
            let (c, shift) = match c {
                c if c.is_ascii_uppercase() => (c.to_ascii_lowercase(), true),
                c => SHIFTED.iter().find(|s| s.0 == c).map_or((c, false), |s| (s.1, true)),
            };
            let code = match c {
                ' ' => 57,
                '\n' => 28,
                '\\' => 43,
                c => ROWS.iter().find_map(|r| r.1.find(c).map(|i| r.0 + i as u32)).unwrap_or_else(|| panic!("no key for {c:?}")),
            };
            if shift { self.with_key(42, code) } else { self.key(code) }
        }
    }

    /// Opens an app the way a person does: the Super key, a few letters, Enter.
    pub fn launch(&mut self, name: &str) {
        self.key(125);
        until("the launcher", || self.info().launcher.then_some(()));
        std::thread::sleep(Duration::from_millis(50));
        self.text(name);
        std::thread::sleep(Duration::from_millis(50));
        self.key(28);
    }

    pub fn status(&self) -> Value {
        self.ask(json!({ "do": "status" }))
    }

    pub fn ask(&self, what: Value) -> Value {
        use std::io::{BufRead, BufReader, Write};
        let mut s = std::os::unix::net::UnixStream::connect(self.dir.join("run/control.sock")).unwrap();
        writeln!(s, "{what}").unwrap();
        let mut l = String::new();
        BufReader::new(s).read_line(&mut l).unwrap();
        serde_json::from_str(&l).unwrap()
    }
}

/// Installs an app, which is a terminal that runs `script`, or a shell.
pub fn install(script: Option<&str>) {
    let write = |p: &str, d: &[u8], mode| {
        std::fs::create_dir_all(Path::new(p).parent().unwrap()).unwrap();
        std::fs::write(p, d).unwrap();
        std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(mode)).unwrap();
    };
    let begin = "#!/bin/sh\nread x < /opt/rig/note\necho \"$x\" >> starts\nexec foot -o colors-dark.background=402010 -T Shell sh\n";
    write("/opt/rig/begin", script.unwrap_or(begin).as_bytes(), 0o755);
    write("/opt/rig/note", b"started\n", 0o644);
    // Some weight, so that it doesn't fit into one chunk.
    let mut x = 1u64;
    let noise: Vec<u8> = (0..3_000_000).map(|_| { x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407); (x >> 40) as u8 }).collect();
    write("/opt/rig/noise", &noise, 0o644);
    write("/usr/local/share/applications/rig.desktop", b"[Desktop Entry]\nType=Application\nName=Shell\nExec=/opt/rig/begin\n", 0o644);
}

/// Whether two pictures differ inside of a rectangle.
pub fn differ(a: &tiny_skia::Pixmap, b: &tiny_skia::Pixmap, r: Rect) -> bool {
    (r.y as u32..(r.y + r.h) as u32).any(|y| (r.x as u32..(r.x + r.w) as u32).any(|x| a.pixel(x, y) != b.pixel(x, y)))
}

/// Where things of this test are. Shown if it fails, and kept with `HOTDESK_KEEP`.
pub fn folder() -> tempfile::TempDir {
    let mut d = tempfile::Builder::new().prefix("hotdesk-").tempdir().unwrap();
    d.disable_cleanup(std::env::var_os("HOTDESK_KEEP").is_some());
    d
}

impl Drop for Pc {
    fn drop(&mut self) {
        (self.client, self.extra, self.screen) = (None, None, None);
        if std::thread::panicking() {
            for l in ["client.log", "porthole.log", "recovery.log"] {
                let t = std::fs::read_to_string(self.dir.join(l)).unwrap_or_default();
                let n = t.lines().count();
                eprintln!("---- {} {l}\n{}", self.name, t.lines().skip(n.saturating_sub(40)).collect::<Vec<_>>().join("\n"));
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.child = None;
        if std::thread::panicking() {
            eprintln!("---- server\n{}", std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default());
        }
    }
}
