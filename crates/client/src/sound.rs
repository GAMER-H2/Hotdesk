//! The volume and the outputs of this PC, by way of `pactl`, which works with PipeWire and PulseAudio.

use std::{path::PathBuf, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use lift::{Output, Sound, SoundChange};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};

pub enum Do {
    Set(SoundChange),
    /// Louder or quieter, in percent.
    Step(i32),
    Toggle,
}

pub struct Speaker {
    pub orders: UnboundedSender<Do>,
    /// `None` if there is nothing to hear with.
    pub news: UnboundedReceiver<Option<Sound>>,
}

/// Where apps send their sounds.
pub fn folder() -> Option<PathBuf> {
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?)).filter(|p| p.join("pulse/native").exists())
}

pub fn start() -> Option<Speaker> {
    folder()?;
    let (orders, mut todo) = unbounded_channel();
    let (tx, news) = unbounded_channel();
    tokio::spawn(async move {
        let mut last = None;
        while !tx.is_closed() {
            if let Err(e) = follow(&mut todo, &tx, &mut last).await {
                tracing::warn!("sound: {e:#}");
            }
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
    });
    Some(Speaker { orders, news })
}

async fn pactl(args: &[&str]) -> Result<String> {
    let o = Command::new("pactl").args(args).env("LC_ALL", "C.UTF-8").stdin(Stdio::null()).output().await.context("pactl")?;
    if !o.status.success() {
        bail!("{}: {}", args.join(" "), String::from_utf8_lossy(&o.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().into())
}

/// Reads the answer of `pactl list sinks`.
fn read(sinks: &str, now: &str) -> Result<Option<Sound>> {
    let all: Vec<Value> = serde_json::from_str(sinks)?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_string();
    // The one that PipeWire makes up when there is none leads nowhere.
    let all: Vec<&Value> = all.iter().filter(|s| s["name"] != "auto_null").collect();
    let Some(s) = all.iter().find(|s| s["name"] == now) else { return Ok(None) };
    let loud = |c: &Value| c["value_percent"].as_str()?.trim_end_matches('%').trim().parse().ok();
    let volume = s["volume"].as_object().into_iter().flat_map(|v| v.values()).filter_map(loud).max().unwrap_or(0);
    let outputs = all.iter().map(|s| Output { id: text(&s["name"]), name: text(&s["description"]) }).collect();
    Ok(Some(Sound { outputs, output: now.into(), volume, muted: s["mute"] == true }))
}

async fn follow(todo: &mut UnboundedReceiver<Do>, tx: &UnboundedSender<Option<Sound>>, last: &mut Option<Sound>) -> Result<()> {
    const NOW: &str = "@DEFAULT_SINK@";
    let mut events = Command::new("pactl").arg("subscribe").env("LC_ALL", "C.UTF-8").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn().context("pactl")?;
    let mut lines = BufReader::new(events.stdout.take().context("no output")?).lines();
    let mut fresh = true;
    loop {
        if fresh {
            let now = read(&pactl(&["--format=json", "list", "sinks"]).await?, &pactl(&["get-default-sink"]).await?)?;
            if now != *last || last.is_none() {
                last.clone_from(&now);
                let _ = tx.send(now);
            }
        }
        fresh = tokio::select! {
            l = lines.next_line() => {
                let l = l?.context("the sound service has ended")?;
                l.contains(" on sink #") || l.contains(" on server")
            }
            d = todo.recv() => {
                let volume = async |n: u32| {
                    pactl(&["set-sink-mute", NOW, "0"]).await?;
                    pactl(&["set-sink-volume", NOW, &format!("{}%", n.min(100))]).await
                };
                let r = match d.context("nobody listens")? {
                    Do::Set(SoundChange::Volume(n)) => volume(n).await,
                    Do::Step(n) => volume(last.as_ref().map_or(50, |l| l.volume).saturating_add_signed(n)).await,
                    Do::Set(SoundChange::Mute(on)) => pactl(&["set-sink-mute", NOW, if on { "1" } else { "0" }]).await,
                    Do::Toggle => pactl(&["set-sink-mute", NOW, "toggle"]).await,
                    // The name comes from the network, and must not be taken for an option.
                    Do::Set(SoundChange::Output(id)) if last.as_ref().is_some_and(|l| l.outputs.iter().any(|o| o.id == id)) => pactl(&["set-default-sink", &id]).await,
                    Do::Set(SoundChange::Output(_)) => Ok(String::new()),
                };
                if let Err(e) = r {
                    tracing::warn!("sound: {e:#}");
                }
                true
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sinks_are_read() {
        let s = r#"[{"index":51,"name":"alsa_output.pci","description":"Built-in Audio","mute":false,"volume":{"front-left":{"value":26214,"value_percent":"40%","db":"-23.88 dB"},"front-right":{"value":29491,"value_percent":"45%"}}},{"name":"auto_null","description":"Dummy Output","mute":false,"volume":{}}]"#;
        let x = read(s, "alsa_output.pci").unwrap().unwrap();
        assert_eq!((x.volume, x.muted, x.outputs.len(), x.outputs[0].name.as_str()), (45, false, 1, "Built-in Audio"));
        assert_eq!(read(s, "auto_null").unwrap(), None);
        assert_eq!(read("[]", "").unwrap(), None);
    }
}
