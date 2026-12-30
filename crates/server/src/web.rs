//! The page of the server, for approving PCs and installing apps, and the commands that do the same.
//!
//! It can be asked for a password, and other computers can't reach it without one.

use std::{
    io::{Read, Write},
    net::SocketAddr,
    sync::Arc,
};

use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse},
    routing::get,
};
use lift::{ClientId, Hash};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{desk, session::Server};

/// Everything that can be done from outside of the desktop.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub enum Cmd {
    Approve { code: String },
    Revoke { id: String },
    Admin { id: String, on: bool },
    Import { what: String },
    Rollback { app: String },
    Remove { app: String },
    /// Makes an older version of the data of an app the newest.
    Restore { app: String, version: String },
    Clean,
}

pub async fn serve(s: Arc<Server>, at: SocketAddr) -> Result<()> {
    if !at.ip().is_loopback() && password().is_none() {
        bail!("set HOTDESK_PASSWORD, because other computers can reach {at}");
    }
    let app = Router::new().route("/", get(async || (guard(), Html(include_str!("page.html"))))).route("/api", get(state).post(post_)).with_state(s);
    let l = tokio::net::TcpListener::bind(at).await.with_context(|| format!("opening {at}"))?;
    Ok(axum::serve(l, app).await?)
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

/// `HOTDESK_PASSWORD`, if there is one.
fn password() -> Option<String> {
    std::env::var("HOTDESK_PASSWORD").ok().filter(|p| !p.is_empty())
}

/// Whether a request may see and change things. The header is needed even without a password: a page elsewhere can't
/// send it without asking first, and nobody answers that question.
fn check(h: &HeaderMap, need: Option<&str>) -> Result<(), (StatusCode, Json<Value>)> {
    if !local(h) {
        return Err(refuse(StatusCode::FORBIDDEN, "unknown host name".into()));
    }
    let Some(have) = h.get("x-hotdesk") else { return Err(refuse(StatusCode::FORBIDDEN, "this didn't come from the page of the server".into())) };
    // Hashes, so the time it takes says nothing about how much was right.
    if need.is_some_and(|n| Hash::of(n.as_bytes()) != Hash::of(have.as_bytes())) {
        return Err(refuse(StatusCode::UNAUTHORIZED, "wrong password".into()));
    }
    Ok(())
}

type Answer = Result<Json<Value>, (StatusCode, Json<Value>)>;

fn refuse(code: StatusCode, why: String) -> (StatusCode, Json<Value>) {
    (code, Json(json!({ "error": why })))
}

async fn state(State(s): State<Arc<Server>>, h: HeaderMap) -> Result<impl IntoResponse, (StatusCode, Json<Value>)> {
    check(&h, password().as_deref())?;
    let v = tokio::task::spawn_blocking(move || overview(&s)).await.map_err(|e| refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(v)))
}

async fn post_(State(s): State<Arc<Server>>, h: HeaderMap, body: String) -> Answer {
    check(&h, password().as_deref())?;
    let cmd: Cmd = serde_json::from_str(&body).map_err(|e| refuse(StatusCode::BAD_REQUEST, e.to_string()))?;
    match tokio::task::spawn_blocking(move || run(&s, cmd)).await {
        Ok(Ok(text)) => Ok(Json(json!({ "text": text }))),
        Ok(Err(e)) => Err(refuse(StatusCode::BAD_REQUEST, format!("{e:#}"))),
        Err(e) => Err(refuse(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())),
    }
}

fn overview(s: &Server) -> Value {
    let name = |c: ClientId| s.desk.lock().unwrap().client(c).map(|c| c.name.clone());
    let devices: Vec<Value> = s
        .devices
        .lock()
        .unwrap()
        .iter()
        .map(|(id, d)| json!({ "id": id, "code": Hash::parse(id).map(|h| lift::DeviceId(h.0).code()), "name": d.name, "approved": d.approved, "admin": d.admin, "online": s.is_online(d.client), "seen": d.seen }))
        .collect();
    let apps: Vec<Value> = s
        .catalog
        .list(&s.store)
        .into_iter()
        .map(|(a, r)| json!({ "id": a.id, "name": a.name, "version": r.version, "size": r.size, "older": s.catalog.older(&a.id) }))
        .collect();
    let version = |v: &crate::state::Version| json!({ "version": v.version, "time": v.time, "hash": v.manifest.hex() });
    let states: Vec<Value> = s
        .states
        .list()
        .into_iter()
        .map(|(app, all, kept, on)| {
            let versions: Vec<_> = all.iter().rev().take(8).map(version).collect();
            json!({ "app": app, "name": desk::base(&app), "versions": versions, "kept": kept.iter().map(version).collect::<Vec<_>>(), "on": on.and_then(name) })
        })
        .collect();
    json!({ "server": s.name, "version": env!("CARGO_PKG_VERSION"), "devices": devices, "apps": apps, "states": states, "jobs": *s.jobs.lock().unwrap(), "stored": s.store.size() })
}

pub fn run(s: &Server, c: Cmd) -> Result<String> {
    Ok(match c {
        Cmd::Approve { code } => format!("{} can join now.", s.approve(&code)?),
        Cmd::Revoke { id } => {
            s.revoke(&id)?;
            "Locked out.".into()
        }
        Cmd::Admin { id, on } => {
            let name = s.set_admin(&id, on)?;
            if on { format!("{name} is an admin now.") } else { format!("{name} is no admin any more.") }
        }
        Cmd::Import { what } => {
            let what = what.trim().to_string();
            if s.jobs.lock().unwrap().insert(what.clone(), "Starting".into()).is_some() {
                bail!("{what} is being imported already");
            }
            let say = |t: &str| {
                tracing::info!("{what}: {t}");
                s.jobs.lock().unwrap().insert(what.clone(), t.into());
                s.refresh_shells();
            };
            let r = crate::import::any(&s.store, &s.data, &what, &say).and_then(|r| s.publish(&r).map(|_| r));
            s.jobs.lock().unwrap().remove(&what);
            let r = r?;
            s.mention(&format!("{} is ready", r.name), &format!("Version {} is on the server.", r.version));
            format!("{} {} is installed.", r.name, r.version)
        }
        Cmd::Rollback { app } => {
            s.catalog.roll_back(&app)?;
            s.refresh_apps();
            "Back to the release before.".into()
        }
        Cmd::Remove { app } => {
            s.catalog.remove(&app)?;
            s.refresh_apps();
            "Removed. Its data is kept.".into()
        }
        Cmd::Restore { app, version } => {
            s.states.restore(&app, Hash::parse(&version).context("no such version")?).map_err(|e| anyhow::anyhow!("{e}"))?;
            "Restored. The app has it at its next start.".into()
        }
        Cmd::Clean => {
            let (n, bytes) = s.collect()?;
            format!("{n} chunks removed, {} MB.", bytes / 1_000_000)
        }
    })
}

/// Sends a command to the server on this machine.
pub fn ask(port: u16, cmd: Option<&Cmd>) -> Result<Value> {
    let mut c = std::net::TcpStream::connect(("127.0.0.1", port)).context("Hotdesk isn't running here")?;
    let body = cmd.map(serde_json::to_string).transpose()?;
    let head = format!("{} /api HTTP/1.0\r\nHost: localhost\r\nX-Hotdesk: {}\r\nContent-Length: {}\r\n\r\n", if body.is_some() { "POST" } else { "GET" }, password().unwrap_or("1".into()), body.as_ref().map_or(0, String::len));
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
    fn only_from_here_and_with_the_password() {
        let ok = |h: &str| local(&[(header::HOST, h.parse().unwrap())].into_iter().collect());
        assert!(ok("192.168.1.5:8080") && ok("localhost:8080") && ok("server") && ok("[::1]:80") && ok("box.local:9600"));
        let may = |key: &str, need| check(&[(header::HOST, "server".parse().unwrap()), ("x-hotdesk".parse().unwrap(), key.parse().unwrap())].into_iter().collect(), need).is_ok();
        assert!(may("1", None) && may("right", Some("right")) && !may("wrong", Some("right")) && !may("1", Some("right")));
        assert!(!ok("evil.example:8080") && !ok("192.168.1.5.evil.example"));
    }
}
