//! Hotdesk's server: holds the one shared desktop, runs the native apps, and sends the programs and
//! files of this system to the PCs.

mod apps;
mod desk;
mod disk;
mod home;
mod homes;
mod init;
mod logins;
mod native;
mod overlay;
mod pcs;
mod session;
mod system;
mod web;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use web::Cmd;

const HELP: &str = "\
Usage: hotdesk COMMAND

  run COMMAND…            run a program on the PC of this terminal, with its files from here
  status                  PCs and logins
  approve CODE [LOGIN]    let a PC in, by the code it shows
  link CODE LOGIN         make a PC belong to another login
  revoke CODE             lock a PC out
  serve                   run the server

All but the first need sudo. Apps come from pacman or wherever you like, and logins from useradd. Whoever is in the
group wheel can use sudo, and sign in on the page of the server.

Environment of the server:
  HOTDESK_DATA            where it keeps its things (/var/lib/hotdesk)
  HOTDESK_NAME            its name (its host name)
  HOTDESK_TOKEN           PCs that know this secret join without approval
  HOTDESK_LISTEN          address for PCs (0.0.0.0:7443, UDP)
  HOTDESK_WEB             address of the page (127.0.0.1:8080)
  HOTDESK_LOGIN           login to make if there is none yet
  HOTDESK_PASSWORD        password of that login";

fn env(k: &str, or: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or(or.into())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let web: std::net::SocketAddr = env("HOTDESK_WEB", "127.0.0.1:8080").parse().context("HOTDESK_WEB")?;
    let cmd = match args[..] {
        ["serve"] => return init::first(|| serve(web)),
        ["run", ref c @ ..] if !c.is_empty() => return web::on_pc(c),
        ["status"] => return status(web.port()),
        ["approve", c] => Cmd::Approve { code: c.into(), login: None },
        ["approve", c, l] => Cmd::Approve { code: c.into(), login: Some(l.into()) },
        ["link", c, l] => Cmd::Link { id: find(web.port(), c)?, login: l.into() },
        ["revoke", c] => Cmd::Revoke { id: find(web.port(), c)? },
        ["help" | "--help" | "-h"] => {
            println!("{HELP}");
            return Ok(());
        }
        ["--version" | "-V"] => {
            println!("hotdesk {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => bail!("{HELP}"),
    };
    println!("{}", web::ask(web.port(), Some(&cmd))?["text"].as_str().unwrap_or_default());
    Ok(())
}

/// ID of the PC with this code.
fn find(port: u16, code: &str) -> Result<String> {
    let v = web::ask(port, None)?;
    let all = v["devices"].as_array().context("no devices")?;
    let d = all.iter().find(|d| d["code"] == code || d["id"] == code).with_context(|| format!("no PC has the code {code}"))?;
    Ok(d["id"].as_str().unwrap_or_default().into())
}

fn status(port: u16) -> Result<()> {
    let v = web::ask(port, None)?;
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    for d in v["devices"].as_array().into_iter().flatten() {
        let state = if d["online"] == true { "online" } else if d["approved"] == true { "offline" } else { "waits for approval" };
        println!("PC     {:<10} {:<24} {:<16} {state}", text(&d["code"]), text(&d["name"]), text(&d["login"]));
    }
    for l in v["logins"].as_array().into_iter().flatten() {
        println!("Login  {:<16}{}", text(&l["name"]), if l["admin"] == true { " sudo" } else { "" });
    }
    Ok(())
}

#[tokio::main]
async fn serve(web: std::net::SocketAddr) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("HOTDESK_LOG").unwrap_or("info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    init::prepare()?;
    let host = std::fs::read_to_string("/etc/hostname").unwrap_or_default();
    let s = session::Server::open(PathBuf::from(env("HOTDESK_DATA", "/var/lib/hotdesk")), env("HOTDESK_NAME", host.trim()), std::env::var("HOTDESK_TOKEN").ok())?;
    let listen: std::net::SocketAddr = env("HOTDESK_LISTEN", "0.0.0.0:7443").parse().context("HOTDESK_LISTEN")?;
    let ep = lift::net::server(listen, &s.me)?;
    tracing::info!("{} waits for PCs on {listen}, and its page is on http://{web}", s.name);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        r = web::serve(s.clone(), web) => r?,
        _ = s.clone().serve(ep.clone()) => {}
        _ = s.clone().tend() => {}
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    s.save();
    ep.close(0u32.into(), b"server stops");
    ep.wait_idle().await;
    Ok(())
}
