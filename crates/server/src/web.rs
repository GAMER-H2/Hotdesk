//! The page of the server, for letting PCs in and for its logins, and the commands that do the same.
//!
//! Whoever may use `sudo` can sign in on the page, with the password of their login. The commands run as root, and show
//! that with a key that only root can read.

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::SocketAddr,
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse},
    routing::{get, post},
};
use lift::{Hash, InstanceId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{logins, session::Server};

/// Everything that can be done from outside of the desktop.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub enum Cmd {
    /// Lets a PC in, as this login or the first one.
    Approve { code: String, login: Option<String> },
    Link { id: String, login: String },
    Revoke { id: String },
    Add { name: String, password: String, admin: bool },
    Admin { name: String, on: bool },
    Password { name: String, password: String },
}

/// Something typed in a terminal of the server, to run on a PC.
#[derive(Serialize, Deserialize)]
struct Typed {
    command: Vec<String>,
    folder: String,
    window: Option<InstanceId>,
}

/// Who is signed in.
struct Page {
    s: Arc<Server>,
    /// Of the commands. Whoever has it is root.
    root: String,
    /// The others, and whose they are.
    keys: Mutex<HashMap<String, String>>,
    /// Passwords are tried one after another, wherever they come from.
    turn: tokio::sync::Mutex<()>,
}

/// Where the commands find the server.
fn meet() -> PathBuf {
    std::env::var_os("HOTDESK_RUN").map_or("/run/hotdesk".into(), PathBuf::from)
}

fn new_key() -> Result<String> {
    let mut b = [0; 32];
    rustix::rand::getrandom(&mut b, rustix::rand::GetRandomFlags::empty())?;
    Ok(Hash(b).hex())
}

pub async fn serve(s: Arc<Server>, at: SocketAddr) -> Result<()> {
    let root = new_key()?;
    let dir = meet();
    std::fs::create_dir_all(&dir).with_context(|| format!("making {}", dir.display()))?;
    let key = dir.join("key");
    let _ = std::fs::remove_file(&key);
    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&key)?.write_all(root.as_bytes())?;
    let open = dir.join("open");
    let _ = std::fs::remove_file(&open);
    let l = UnixListener::bind(&open)?;
    std::fs::set_permissions(&open, PermissionsExt::from_mode(0o666))?;
    let s2 = s.clone();
    std::thread::spawn(move || listen(&s2, l));

    let page = Arc::new(Page { s, root, keys: Mutex::default(), turn: Default::default() });
    let app = Router::new().route("/", get(async || (guard(), Html(include_str!("page.html"))))).route("/api", get(state).post(post_)).route("/enter", post(enter)).with_state(page);
    let l = tokio::net::TcpListener::bind(at).await.with_context(|| format!("opening {at}"))?;
    Ok(axum::serve(l, app).await?)
}

/// Waits for `hotdesk run`. Anyone may ask, and the system says who does.
fn listen(s: &Arc<Server>, l: UnixListener) {
    for c in l.incoming().flatten() {
        let s = s.clone();
        std::thread::spawn(move || -> Result<()> {
            c.set_read_timeout(Some(Duration::from_secs(5)))?;
            let uid = rustix::net::sockopt::socket_peercred(&c)?.uid.as_raw();
            let mut text = String::new();
            (&c).take(1 << 20).read_to_string(&mut text)?;
            let r = serde_json::from_str(&text).map_err(Into::into).and_then(|t: Typed| s.typed(uid, t.window, t.command, t.folder));
            let r = match r {
                Ok(pc) => json!({ "text": pc }),
                Err(e) => json!({ "error": format!("{e:#}") }),
            };
            (&c).write_all(r.to_string().as_bytes())?;
            Ok(())
        });
    }
}

/// Runs a command on the PC of this terminal.
pub fn on_pc(command: &[&str]) -> Result<()> {
    let mut c = UnixStream::connect(meet().join("open")).context("Hotdesk isn't running here")?;
    let window = std::env::var("HOTDESK_WINDOW").ok().and_then(|w| w.parse().ok());
    let t = Typed { command: command.iter().map(|c| c.to_string()).collect(), folder: std::env::current_dir()?.to_string_lossy().into_owned(), window };
    c.write_all(serde_json::to_string(&t)?.as_bytes())?;
    c.shutdown(std::net::Shutdown::Write)?;
    let mut r = String::new();
    c.read_to_string(&mut r)?;
    if let Some(e) = serde_json::from_str::<Value>(&r)?["error"].as_str() {
        bail!("{e}");
    }
    Ok(())
}

/// Other pages can't put this one in a frame and trick someone into a click.
fn guard() -> [(header::HeaderName, &'static str); 2] {
    [(header::X_FRAME_OPTIONS, "DENY"), (header::CONTENT_SECURITY_POLICY, "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-ancestors 'none'")]
}

/// Another website can point its own name at this address, so only names that nobody can register are answered.
fn local(h: &HeaderMap) -> bool {
    let Some(host) = h.get(header::HOST).and_then(|h| h.to_str().ok()) else { return false };
    if host.parse::<SocketAddr>().is_ok() || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    let name = host.rsplit_once(':').map_or(host, |h| h.0).to_lowercase();
    !name.contains('.') || [".local", ".lan", ".home.arpa", ".internal", ".ts.net"].iter().any(|e| name.ends_with(e))
}

type No = (StatusCode, Json<Value>);
type Answer = Result<Json<Value>, No>;

fn refuse(code: StatusCode, why: &str) -> No {
    (code, Json(json!({ "error": why })))
}

/// The key of a request. The header is always needed: a page elsewhere can't send it without asking first, and nobody
/// answers that question.
fn key(h: &HeaderMap) -> Result<&str, No> {
    if !local(h) {
        return Err(refuse(StatusCode::FORBIDDEN, "unknown host name"));
    }
    h.get("x-hotdesk").and_then(|k| k.to_str().ok()).ok_or(refuse(StatusCode::FORBIDDEN, "this didn't come from the page of the server"))
}

impl Page {
    /// Whether a request may see and change things.
    fn check(&self, h: &HeaderMap) -> Result<(), No> {
        let k = key(h)?;
        // Hashes, so the time it takes says nothing about how much was right.
        if Hash::of(self.root.as_bytes()) == Hash::of(k.as_bytes()) {
            return Ok(());
        }
        // `sudo` may have been taken away since they signed in.
        match self.keys.lock().unwrap().get(k).is_some_and(|l| logins::is_admin(l)) {
            true => Ok(()),
            false => Err(refuse(StatusCode::UNAUTHORIZED, "sign in first")),
        }
    }
}

#[derive(Deserialize)]
struct Enter {
    name: String,
    password: String,
}

async fn enter(State(p): State<Arc<Page>>, h: HeaderMap, body: String) -> Answer {
    key(&h)?;
    let e: Enter = serde_json::from_str(&body).map_err(|e| refuse(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let _turn = p.turn.lock().await;
    let name = e.name.clone();
    if !tokio::task::spawn_blocking(move || logins::check(&e.name, &e.password)).await.unwrap_or(false) {
        tracing::warn!("someone tried to sign in on the page as {name:?}");
        tokio::time::sleep(Duration::from_secs(1)).await;
        return Err(refuse(StatusCode::UNAUTHORIZED, "The name or the password is wrong."));
    }
    if !logins::is_admin(&name) {
        return Err(refuse(StatusCode::UNAUTHORIZED, "This login may not use sudo."));
    }
    let k = new_key().map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    p.keys.lock().unwrap().insert(k.clone(), name);
    Ok(Json(json!({ "key": k })))
}

async fn state(State(p): State<Arc<Page>>, h: HeaderMap) -> Result<impl IntoResponse, No> {
    p.check(&h)?;
    let v = tokio::task::spawn_blocking(move || overview(&p.s)).await.map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()))?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(v)))
}

async fn post_(State(p): State<Arc<Page>>, h: HeaderMap, body: String) -> Answer {
    p.check(&h)?;
    let cmd: Cmd = serde_json::from_str(&body).map_err(|e| refuse(StatusCode::BAD_REQUEST, &e.to_string()))?;
    let mine = key(&h)?.to_string();
    let r = tokio::task::spawn_blocking(move || {
        // Whoever knew the old password is out.
        if let Cmd::Password { name, .. } = &cmd {
            p.keys.lock().unwrap().retain(|k, l| l != name || *k == mine);
        }
        run(&p.s, cmd)
    });
    match r.await {
        Ok(Ok(text)) => Ok(Json(json!({ "text": text }))),
        Ok(Err(e)) => Err(refuse(StatusCode::BAD_REQUEST, &format!("{e:#}"))),
        Err(e) => Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string())),
    }
}

fn overview(s: &Server) -> Value {
    let devices: Vec<Value> = s
        .devices
        .lock()
        .unwrap()
        .iter()
        .map(|(id, d)| json!({ "id": id, "code": Hash::parse(id).map(|h| lift::DeviceId(h.0).code()), "name": d.name, "approved": d.approved, "login": d.login, "online": s.is_online(d.client), "seen": d.seen }))
        .collect();
    let all: Vec<Value> = logins::all().iter().map(|l| json!({ "name": l.name, "admin": logins::is_admin(&l.name) })).collect();
    json!({ "server": s.name, "version": env!("CARGO_PKG_VERSION"), "devices": devices, "logins": all, "first": logins::first().map(|l| l.name) })
}

fn run(s: &Server, c: Cmd) -> Result<String> {
    // Whatever changes who someone is also changes what their PCs may see.
    let again = |name: &str| {
        let d = s.desk.lock().unwrap().logins.clone();
        s.reconnect(|c| d.get(&c).is_some_and(|l| l == name));
    };
    Ok(match c {
        Cmd::Approve { code, login } => {
            let login = login.or(logins::first().map(|l| l.name)).context("make a login first")?;
            format!("{} can join now, as {login}.", s.approve(&code, &login)?)
        }
        Cmd::Link { id, login } => format!("{} belongs to {login} now.", s.link(&id, &login)?),
        Cmd::Revoke { id } => {
            s.revoke(&id)?;
            "Locked out.".into()
        }
        Cmd::Add { name, password, admin } => {
            logins::add(&name, &password, admin)?;
            format!("{name} can log in now.")
        }
        Cmd::Admin { name, on } => {
            logins::set_admin(&name, on)?;
            again(&name);
            if on { format!("{name} can use sudo now.") } else { format!("{name} can't use sudo any more.") }
        }
        Cmd::Password { name, password } => {
            logins::set_password(&name, &password)?;
            format!("{name} has a new password.")
        }
    })
}

/// Sends a command to the server on this machine.
pub fn ask(port: u16, cmd: Option<&Cmd>) -> Result<Value> {
    let key = match std::fs::read_to_string(meet().join("key")) {
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => bail!("this needs sudo"),
        r => r.context("Hotdesk isn't running here")?,
    };
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).context("Hotdesk isn't running here")?;
    let body = cmd.map(serde_json::to_string).transpose()?;
    let head = format!("{} /api HTTP/1.0\r\nHost: localhost\r\nX-Hotdesk: {}\r\nContent-Length: {}\r\n\r\n", if body.is_some() { "POST" } else { "GET" }, key, body.as_ref().map_or(0, String::len));
    c.write_all((head + &body.unwrap_or_default()).as_bytes())?;
    let mut r = String::new();
    c.read_to_string(&mut r)?;
    let v: Value = serde_json::from_str(r.split_once("\r\n\r\n").context("no answer")?.1)?;
    if let Some(e) = v["error"].as_str() {
        bail!("{e}");
    }
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_from_here() {
        let ok = |h: &str| local(&[(header::HOST, h.parse().unwrap())].into_iter().collect());
        assert!(ok("192.168.1.5:8080") && ok("localhost:8080") && ok("server") && ok("[::1]:80") && ok("box.local:9600"));
        assert!(!ok("evil.example:8080") && !ok("192.168.1.5.evil.example"));
        let mut h: HeaderMap = [(header::HOST, "server".parse().unwrap())].into_iter().collect();
        assert!(key(&h).is_err());
        h.insert("x-hotdesk", "1".parse().unwrap());
        assert_eq!(key(&h).unwrap(), "1");
    }
}
