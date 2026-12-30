//! Hotdesk's server: holds the one shared desktop, runs the native apps, and stores programs and data.

mod catalog;
mod desk;
mod home;
mod import;
mod native;
mod pcs;
mod session;
mod state;
mod web;

use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use web::Cmd;

const HELP: &str = "\
Usage: hotdesk-server [COMMAND]

  run                     run the server; the same as no command
  status                  PCs, apps and running imports
  approve CODE            let a PC in, by the code it shows
  revoke CODE             lock a PC out
  admin CODE [off]        let a PC use sudo in the terminal and change apps
  import ID | FOLDER      install or update an app from Flathub, or from a folder with a hotdesk.json
  rollback ID             go back to the release before
  remove ID               remove an app; its data is kept
  clean                   remove chunks that nothing uses any more

Environment:
  HOTDESK_DATA            where everything is kept (/var/lib/hotdesk)
  HOTDESK_NAME            name of the server (its host name)
  HOTDESK_TOKEN           PCs that know this secret join without approval
  HOTDESK_LISTEN          address for PCs (0.0.0.0:7443, UDP)
  HOTDESK_WEB             address of the page (127.0.0.1:8080)
  HOTDESK_PASSWORD        for the page, needed if other computers can reach it
  HOTDESK_SHELL           socket of hotdesk-shell. Without it, terminals run as the user of the server";

fn env(k: &str, or: &str) -> String {
    std::env::var(k).ok().filter(|v| !v.is_empty()).unwrap_or(or.into())
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let web: std::net::SocketAddr = env("HOTDESK_WEB", "127.0.0.1:8080").parse().context("HOTDESK_WEB")?;
    let cmd = match args[..] {
        [] | ["run"] => return serve(web),
        ["status"] => return status(web.port()),
        ["approve", c] => Cmd::Approve { code: c.into() },
        ["revoke", c] => Cmd::Revoke { id: find(web.port(), c)? },
        ["admin", c] => Cmd::Admin { id: find(web.port(), c)?, on: true },
        ["admin", c, "off"] => Cmd::Admin { id: find(web.port(), c)?, on: false },
        ["import", w] => Cmd::Import { what: w.into() },
        ["rollback", a] => Cmd::Rollback { app: a.into() },
        ["remove", a] => Cmd::Remove { app: a.into() },
        ["clean"] => Cmd::Clean,
        ["help" | "--help" | "-h"] => {
            println!("{HELP}");
            return Ok(());
        }
        ["--version" | "-V"] => {
            println!("hotdesk-server {}", env!("CARGO_PKG_VERSION"));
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
        let admin = if d["admin"] == true { ", admin" } else { "" };
        println!("PC   {:<10} {:<24} {state}{admin}", text(&d["code"]), text(&d["name"]));
    }
    for a in v["apps"].as_array().into_iter().flatten() {
        println!("App  {:<34} {} ({} MB)", text(&a["id"]), text(&a["version"]), a["size"].as_u64().unwrap_or(0) / 1_000_000);
    }
    for (k, j) in v["jobs"].as_object().into_iter().flatten() {
        println!("Now  {k}: {}", text(j));
    }
    Ok(())
}

#[tokio::main]
async fn serve(web: std::net::SocketAddr) -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("HOTDESK_LOG").unwrap_or("info".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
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
