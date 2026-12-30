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
mod sound;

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
  join ADDRESS       ask a server to let this PC in, and wait until it does
  leave              close the apps here, save their data and end

Environment:
  HOTDESK_SERVER         address of the server, with a port if it isn't 7443
  HOTDESK_TOKEN          the server's secret, to join without approval
  HOTDESK_NAME           name of this PC (its host name)
  HOTDESK_DATA           cache, state folders and keys (/var/lib/hotdesk-client)
  HOTDESK_KEYS           the key of this PC and the address of its server, if they are kept elsewhere
  HOTDESK_RUN            sockets and mounts (/run/hotdesk)
  HOTDESK_USER           user ID that apps run as, if this runs as root (1000)
  HOTDESK_CACHE_GB       room for programs (20, or most of the drive if HOTDESK_STORAGE says so)
  HOTDESK_PROGRAMS       folder for programs, if not in HOTDESK_DATA
  HOTDESK_STORAGE        memory, session or keep: what that folder is, for PCs where the user can choose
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
        ["join", a] => join(a),
        ["leave"] => ask(json!({ "do": "leave", "now": true })).map(drop),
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

/// Makes a key for this PC and gets it approved, so that the first login goes straight to the desktop.
#[tokio::main]
async fn join(address: &str) -> Result<()> {
    let mut cfg = config::Config::load()?;
    if std::env::var_os("HOTDESK_KEYS").is_none() && cfg.user.is_none() {
        cfg.keys = std::env::home_dir().context("no home folder")?.join(".config/hotdesk");
    }
    std::fs::create_dir_all(&cfg.keys)?;
    std::fs::set_permissions(&cfg.keys, PermissionsExt::from_mode(0o700))?;
    cfg.save_server(address)?;
    // Whoever joins again may mean another server.
    let _ = std::fs::remove_file(cfg.pin());
    let identity = lift::Identity::load_or_create(&cfg.keys)?;
    let presence = Presence { name: cfg.name.clone(), screen: (1920, 1036), ..Default::default() };
    let link_cfg = link::Config { server: address.into(), identity, token: cfg.token.clone(), pin: cfg.pin(), timing: Timing::default() };
    let (link, mut events) = Link::start(link_cfg, presence)?;
    let mut asked = false;
    loop {
        // Someone has to walk over to the server's page, but a server that isn't there is worth no wait.
        let wait = Duration::from_secs(if asked { 900 } else { 15 });
        match tokio::time::timeout(wait, events.recv()).await {
            Ok(Some(link::Event::Live(w))) => {
                println!("{} knows this PC as {}.", w.server, cfg.name);
                link.close().await;
                return Ok(());
            }
            Ok(Some(link::Event::Lost(link::Trouble::Pending(code)))) => {
                let host = address.rsplit_once(':').map_or(address, |h| h.0);
                println!("Now let this PC in on the server's page, http://{host}:7480 unless you changed it.\n\n    Code: {code}\n\nWaiting…");
                asked = true;
            }
            Ok(Some(link::Event::Lost(t))) => eprintln!("{t}"),
            Ok(Some(_)) => {}
            Ok(None) => bail!("the connection ended"),
            Err(_) => bail!("{}", if asked { "nobody has let this PC in" } else { "no answer from the server" }),
        }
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
    std::fs::create_dir_all(&cfg.keys)?;
    // Other users of this PC have no business in here, but apps must get through to what they are shown.
    for d in [&cfg.data, &cfg.run] {
        std::fs::set_permissions(d, PermissionsExt::from_mode(0o711))?;
    }
    let identity = lift::Identity::load_or_create(&cfg.keys)?;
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
    let drive = cfg.storage.is_some_and(|s| s != lift::Storage::Memory);
    let room = match cfg.cache {
        None if drive => cache::Room::Drive,
        n => cache::Room::Fixed(n.unwrap_or(20 << 30)),
    };
    let ctx = Arc::new(run::Ctx {
        cache: cache::Cache::open(&cfg.programs.join("programs"), link.clone(), room)?,
        link: link.clone(),
        data: cfg.data.clone(),
        programs: cfg.programs.clone(),
        run: cfg.run.clone(),
        store: hotdesk_store::Store::open(&cfg.data.join("chunks"))?,
        files: docs.as_ref().map(|_| cfg.run.join("files")),
        user: cfg.user,
        pulse: sound::socket().filter(|_| cfg.user.is_none()),
        fill: cfg.fill,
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
    if cfg.session {
        // The PC is also used for other things, and nobody would notice before its memory or drive is full.
        let c = ctx.clone();
        std::thread::spawn(move || {
            loop {
                if let Err(e) = c.cache.trim(&c.programs.join("complete"), &Default::default()) {
                    tracing::warn!("cache: {e:#}");
                }
                std::thread::sleep(Duration::from_secs(15));
            }
        });
    }
    let (asks, asked) = unbounded_channel();
    control::serve(&cfg.run.join("control.sock"), link.clone(), cfg.clone(), asks.clone(), cfg.user)?;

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
    let speaker = if cfg.user.is_none() { sound::start() } else { None };
    let s = session::Session::new(ctx, cfg.clone(), speaker);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).context("signals")?;
    let mut all = std::pin::pin!(s.run(events, port_rx, tells, asked));
    tokio::select! {
        _ = &mut all => {}
        _ = term.recv() => {
            // The PC is turned off, or its screen has crashed. What is only here won't be here for long.
            if cfg.session && asks.send(session::Ask::Leave { now: true }).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(20), all).await;
            }
        }
        _ = tokio::signal::ctrl_c() => {}
    }
    link.close().await;
    drop(docs);
    Ok(())
}
