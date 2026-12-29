//! Hotdesk's client: follows the shared desktop, and runs apps on this PC.

mod cache;
mod config;
mod control;
mod docs;
mod host;
mod mount;
mod porthole;
mod run;
mod sandbox;
mod session;

use std::{
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use lift::link::{self, Link, Presence, Timing};
use serde_json::json;
use rustix::process::{Resource, getrlimit, setrlimit};
use tokio::sync::mpsc::unbounded_channel;

const HELP: &str = "\
Usage: hotdesk-client [COMMAND]

  run                follow the desktop; the same as no command. Needs Porthole and ui-host
  status             connection, running apps and chunks
  retry              try to connect now
  server ADDRESS     use another server from now on

Environment:
  HOTDESK_SERVER         address of the server, with a port if it isn't 7443
  HOTDESK_TOKEN          the server's secret, to join without approval
  HOTDESK_NAME           name of this PC (its host name)
  HOTDESK_DATA           cache, state folders and keys (/var/lib/hotdesk-client)
  HOTDESK_RUN            sockets and mounts (/run/hotdesk)
  HOTDESK_USER           user ID that apps run as, if this runs as root (1000)
  HOTDESK_CACHE_GB       room for programs (20)
  HOTDESK_FILL_GB        apps up to this size are completed in the background (3)
  HOTDESK_SYNC_SECONDS   how often the data of running apps goes to the server (10)";

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let ask = |v| control::ask(&config::Config::load()?.run.join("control.sock"), &v);
    match args[..] {
        [] | ["run"] => run(),
        ["status"] => {
            println!("{}", serde_json::to_string_pretty(&ask(json!({ "do": "status" }))?)?);
            Ok(())
        }
        ["retry"] => ask(json!({ "do": "retry" })).map(drop),
        ["server", a] => ask(json!({ "do": "server", "address": a, "forget": true })).map(drop),
        ["help" | "--help" | "-h"] => {
            println!("{HELP}");
            Ok(())
        }
        ["--version" | "-V"] => {
            println!("hotdesk-client {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => bail!("{HELP}"),
    }
}

#[tokio::main]
async fn run() -> Result<()> {
    let filter = tracing_subscriber::EnvFilter::try_from_env("HOTDESK_LOG").unwrap_or("info,fuser=error".into());
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    // Each open file of an app is open here too.
    let mut files = getrlimit(Resource::Nofile);
    files.current = files.maximum;
    let _ = setrlimit(Resource::Nofile, files);
    let cfg = config::Config::load()?;
    for d in ["state", "cache", "blobs"] {
        std::fs::create_dir_all(cfg.data.join(d))?;
    }
    std::fs::create_dir_all(cfg.run.join("mnt"))?;
    // Other users of this PC have no business in here, but apps must get through to what they are shown.
    for d in [&cfg.data, &cfg.run] {
        std::fs::set_permissions(d, PermissionsExt::from_mode(0o711))?;
    }
    let identity = lift::Identity::load_or_create(&cfg.data)?;
    tracing::info!("this PC is {} with code {}", cfg.name, identity.id().code());

    // Porthole first: the server wants to know how large the screen is.
    let mut port = porthole::start(porthole_ipc::default_path());
    let mut early = vec![];
    let mut screen = (1280, 676);
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(n) = port.recv().await {
            if let porthole::News::Said(porthole_ipc::ToSession { event: porthole_ipc::Event::Screen { w, h }, .. }) = &n {
                screen = (*w, *h);
                early.push(n);
                return;
            }
            early.push(n);
        }
    })
    .await;

    let timing = Timing::default();
    let presence = Presence { name: cfg.name.clone(), screen, ..Default::default() };
    let link_cfg = link::Config { server: cfg.server.clone(), identity, token: cfg.token.clone(), pin: cfg.pin(), timing };
    let (link, events) = Link::start(link_cfg, presence)?;
    let owner = cfg.user.unwrap_or(rustix::process::getuid().as_raw());
    let docs = docs::mount(link.clone(), &cfg.run.join("files"), owner).inspect_err(|e| tracing::error!("no shared files for apps: {e:#}")).ok();
    let (tell, tells) = unbounded_channel();
    let ctx = Arc::new(run::Ctx {
        cache: cache::Cache::open(&cfg.data.join("programs"), link.clone())?,
        link: link.clone(),
        data: cfg.data.clone(),
        run: cfg.run.clone(),
        store: hotdesk_store::Store::open(&cfg.data.join("chunks"))?,
        files: docs.as_ref().map(|_| cfg.run.join("files")),
        user: cfg.user,
        fill: cfg.fill,
        limit: cfg.cache,
        sync: Duration::from_secs(cfg.sync.max(1)),
        mounts: Mutex::default(),
        tell,
        begun: Default::default(),
    });
    let c = ctx.clone();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = run::tidy(&c) {
            tracing::warn!("tidying up: {e:#}");
        }
    });
    let (asks, asked) = unbounded_channel();
    control::serve(&cfg.run.join("control.sock"), link, cfg.clone(), asks, cfg.user)?;

    // Hands on what came before there was anyone to listen.
    let (port_tx, port_rx) = unbounded_channel();
    for n in early {
        let _ = port_tx.send(n);
    }
    tokio::spawn(async move {
        while let Some(n) = port.recv().await {
            if port_tx.send(n).is_err() {
                return;
            }
        }
    });
    let s = session::Session::new(ctx, cfg.name.clone(), cfg.pin());
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).context("signals")?;
    tokio::select! {
        _ = s.run(events, port_rx, tells, asked) => {}
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    drop(docs);
    Ok(())
}
