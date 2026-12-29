//! A socket for the recovery tools and the command line. It answers whatever else is going on: one line of JSON each way.

use std::{
    io::{BufRead, BufReader, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
};

use anyhow::{Context, Result, bail};
use lift::link::Link;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt},
    net::UnixListener,
    sync::{mpsc::UnboundedSender, oneshot},
};

use crate::{config::Config, session::Ask};

pub fn serve(at: &Path, link: Link, cfg: Config, asks: UnboundedSender<Ask>, user: Option<u32>) -> Result<()> {
    let _ = std::fs::remove_file(at);
    let l = UnixListener::bind(at).with_context(|| format!("listening on {}", at.display()))?;
    std::fs::set_permissions(at, PermissionsExt::from_mode(0o600))?;
    crate::sandbox::give(at, user)?;
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            let (link, cfg, asks) = (link.clone(), cfg.clone(), asks.clone());
            tokio::spawn(async move {
                let (r, mut w) = s.into_split();
                let mut lines = tokio::io::BufReader::new(r).lines();
                while let Ok(Some(l)) = lines.next_line().await {
                    let a = answer(&l, &link, &cfg, &asks).await.unwrap_or_else(|e| json!({ "error": format!("{e:#}") }));
                    if w.write_all(format!("{a}\n").as_bytes()).await.is_err() {
                        return;
                    }
                }
            });
        }
    });
    Ok(())
}

async fn answer(line: &str, link: &Link, cfg: &Config, asks: &UnboundedSender<Ask>) -> Result<Value> {
    let v: Value = serde_json::from_str(line)?;
    match v["do"].as_str().unwrap_or_default() {
        "status" => {
            let (tx, rx) = oneshot::channel();
            asks.send(Ask::Status(tx))?;
            return Ok(serde_json::to_value(rx.await?)?);
        }
        "leave" => asks.send(Ask::Leave { now: v["now"] == true })?,
        "retry" => link.retry_now(),
        "server" => {
            let a = v["address"].as_str().context("no address")?.trim();
            if a.chars().any(|c| c.is_whitespace() || c == '/') {
                bail!("{a} is no address");
            }
            cfg.save_server(a)?;
            // A server at another address is likely another server.
            if v["forget"] == true {
                let _ = std::fs::remove_file(cfg.pin());
            }
            link.set_server(a);
        }
        x => bail!("can't do {x:?}"),
    }
    Ok(json!({}))
}

pub fn ask(at: &Path, v: &Value) -> Result<Value> {
    let mut s = std::os::unix::net::UnixStream::connect(at).context("the Hotdesk client isn't running")?;
    writeln!(s, "{v}")?;
    let mut l = String::new();
    BufReader::new(s).read_line(&mut l)?;
    let v: Value = serde_json::from_str(&l)?;
    match v["error"].as_str() {
        Some(e) => bail!("{e}"),
        None => Ok(v),
    }
}
