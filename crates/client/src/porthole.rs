//! The connection to Porthole, which draws the desk and tells what the user does.

use std::path::PathBuf;

use anyhow::Result;
use porthole_ipc::{Conn, FromSession, Role, ToSession};
use tokio::{
    io::{Interest, unix::AsyncFd},
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};

pub enum News {
    /// A new connection. It knows nothing yet.
    Up(UnboundedSender<FromSession>),
    Said(ToSession),
    Down,
}

/// Connects, and connects again whenever Porthole was restarted.
pub fn start(path: PathBuf) -> UnboundedReceiver<News> {
    let (tx, rx) = unbounded_channel();
    tokio::spawn(async move {
        while !tx.is_closed() {
            match Conn::connect(&path, Role::Session) {
                Ok(c) => {
                    let (out, orders) = unbounded_channel();
                    let _ = tx.send(News::Up(out));
                    if let Err(e) = talk(c, &tx, orders).await {
                        tracing::warn!("Porthole is gone: {e:#}");
                    }
                    let _ = tx.send(News::Down);
                }
                Err(e) => tracing::debug!("{e:#}"),
            }
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        }
    });
    rx
}

async fn talk(mut c: Conn, tx: &UnboundedSender<News>, mut orders: UnboundedReceiver<FromSession>) -> Result<()> {
    // SAFETY: it owns this descriptor, which stays open and the same until it is dropped.
    let fd = unsafe { AsyncFd::register(rustix::io::fcntl_dupfd_cloexec(&c, 0)?) }?;
    loop {
        let interest = if c.is_behind() { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
        tokio::select! {
            g = fd.ready(interest) => {
                let mut g = g?;
                c.flush()?;
                while let Some((m, _)) = c.recv::<ToSession>()? {
                    let _ = tx.send(News::Said(m));
                }
                g.clear_ready();
            }
            m = orders.recv() => match m {
                Some(m) => c.send(&m)?,
                None => return Ok(()),
            }
        }
    }
}
