//! Keeps a `ui-host` for one native surface, and carries its scene from the server and the user's input back.

use std::process::Stdio;

use anyhow::{Context, Result, bail};
use dmfl_scene::host::{FromHost, MAX, ToHost, write};
use lift::{Class, Frame, InstanceId, StreamHead, link::Link, net, wire};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdout, Command},
    sync::{mpsc, watch},
    task::JoinHandle,
};

/// Ends its `ui-host` when it is dropped.
pub struct Host(JoinHandle<()>);

impl Drop for Host {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// `live` changes with every new connection to the server.
pub fn start(link: Link, target: String, instance: InstanceId, live: watch::Receiver<u64>, user: Option<u32>) -> Host {
    Host(tokio::spawn(async move {
        loop {
            if let Err(e) = keep(&link, &target, instance, live.clone(), user).await {
                tracing::warn!("ui-host {target}: {e:#}");
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    }))
}

async fn read(from: &mut ChildStdout) -> Result<FromHost> {
    let n = from.read_u32_le().await? as usize;
    if n > MAX {
        bail!("a message of {n} bytes");
    }
    let mut b = vec![0; n];
    from.read_exact(&mut b).await?;
    Ok(postcard::from_bytes(&b)?)
}

async fn keep(link: &Link, target: &str, instance: InstanceId, mut live: watch::Receiver<u64>, user: Option<u32>) -> Result<()> {
    let mut c = Command::new(std::env::var_os("HOTDESK_UI_HOST").unwrap_or("ui-host".into()));
    c.arg(target).stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true);
    if let Some(u) = user {
        c.uid(u).gid(u);
    }
    let mut child = c.spawn().context("starting ui-host")?;
    let (mut to, mut from) = (child.stdin.take().unwrap(), child.stdout.take().unwrap());
    // Reading a message is not something to stop halfway, so each has its own task.
    let (said_tx, mut said) = mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        loop {
            let m = read(&mut from).await;
            let end = m.is_err();
            if said_tx.send(m).is_err() || end {
                return;
            }
        }
    });
    let _reader = Host(reader);
    let mut stream: Option<Stream> = None;
    loop {
        let down = async {
            match &mut stream {
                Some(s) => s.down.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            m = said.recv() => match m.context("it ended")?? {
                FromHost::Want { have } => stream = open(link, instance, have).await.inspect_err(|e| tracing::debug!("{target}: {e:#}")).ok(),
                FromHost::Up(b) => if let Some(s) = &stream {
                    let _ = s.up.send(Frame(b));
                }
            },
            d = down => match d {
                Some(Frame(b)) => {
                    let mut all = vec![];
                    write(&mut all, &ToHost::Down(b))?;
                    to.write_all(&all).await?;
                }
                // The connection broke, or the app has ended. If it is the former, `live` says when there is another.
                None => stream = None,
            },
            r = live.changed() => {
                r?;
                let mut all = vec![];
                write(&mut all, &ToHost::Linked)?;
                to.write_all(&all).await?;
            }
        }
    }
}

struct Stream {
    up: mpsc::UnboundedSender<Frame>,
    down: mpsc::Receiver<Frame>,
    _tasks: [Host; 2],
}

async fn open(link: &Link, instance: InstanceId, have_revision: Option<u64>) -> Result<Stream> {
    let conn = link.conn().context("no server")?;
    let (mut tx, mut rx) = net::open(&conn, &StreamHead::App { instance, have_revision }, Class::App).await?;
    let (up, mut ups) = mpsc::unbounded_channel::<Frame>();
    let (downs, down) = mpsc::channel(64);
    let writer = tokio::spawn(async move {
        while let Some(f) = ups.recv().await {
            if wire::send(&mut tx, &f).await.is_err() {
                return;
            }
        }
    });
    let reader = tokio::spawn(async move {
        while let Ok(Some(f)) = wire::recv_opt::<Frame>(&mut rx).await {
            if downs.send(f).await.is_err() {
                return;
            }
        }
    });
    Ok(Stream { up, down, _tasks: [Host(writer), Host(reader)] })
}
