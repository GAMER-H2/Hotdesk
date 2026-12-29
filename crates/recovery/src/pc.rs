//! What the tools can find out about this PC and do to it. Everything here may take a while, so it runs in threads.

use std::{
    io::{BufRead, BufReader, Write},
    net::{IpAddr, ToSocketAddrs, UdpSocket},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use dmfl_sdk::scene::Value;
use serde_json::{Value as Json, json};

#[derive(Clone)]
pub struct Pc {
    pub run: PathBuf,
    /// Where to note how to wake the server.
    pub keys: PathBuf,
    /// Where the log is, if not in the journal.
    pub log: Option<PathBuf>,
    /// Whether there is a login screen to go back to.
    pub leaves: bool,
}

/// What to do, asked for by the interface.
pub enum Do {
    Retry,
    Wake,
    Server(String, bool),
    Scan,
    Join(String, String),
    Vpn(String, bool, String),
    Log,
    Power(String),
    Leave,
}

pub type Found = Vec<(&'static str, Value)>;

/// Runs a program and returns what it printed.
fn out(cmd: &str, args: &[&str], stdin: Option<&str>) -> Result<String> {
    let mut c = Command::new(cmd)
        .args(args)
        .env("LC_ALL", "C.UTF-8")
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("{cmd} can't be started"))?;
    if let Some(s) = stdin {
        c.stdin.take().unwrap().write_all(s.as_bytes())?;
    }
    let o = c.wait_with_output()?;
    if !o.status.success() {
        let e = String::from_utf8_lossy(&o.stderr);
        bail!("{}", e.trim().trim_start_matches("Error: ").lines().next().unwrap_or("it failed"));
    }
    Ok(String::from_utf8_lossy(&o.stdout).into())
}

/// One line of `nmcli --terse`, where a colon inside a value has a backslash.
pub fn terse(l: &str) -> Vec<String> {
    let (mut all, mut one, mut chars) = (vec![], String::new(), l.chars());
    while let Some(c) = chars.next() {
        match c {
            '\\' => one.extend(chars.next()),
            ':' => all.push(std::mem::take(&mut one)),
            c => one.push(c),
        }
    }
    all.push(one);
    all
}

fn nm(args: &[&str]) -> Result<Vec<Vec<String>>> {
    Ok(out("nmcli", &[&["--terse"], args].concat(), None)?.lines().map(terse).collect())
}

/// The address without a port.
pub fn host(server: &str) -> &str {
    match server.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() && (!h.contains(':') || h.ends_with(']')) => h.trim_matches(['[', ']']),
        _ => server,
    }
}

pub fn mac(s: &str) -> Option<[u8; 6]> {
    let v: Vec<u8> = s.trim().split(':').map(|x| u8::from_str_radix(x, 16)).collect::<Result<_, _>>().ok()?;
    v.try_into().ok().filter(|m| *m != [0; 6])
}

impl Pc {
    fn ask(&self, v: Json) -> Result<Json> {
        let mut s = UnixStream::connect(self.run.join("control.sock")).context("Hotdesk's client service isn't running")?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        writeln!(s, "{v}")?;
        let mut l = String::new();
        BufReader::new(s).read_line(&mut l)?;
        let v: Json = serde_json::from_str(&l)?;
        match v["error"].as_str() {
            Some(e) => bail!("{e}"),
            None => Ok(v),
        }
    }

    fn mac_file(&self) -> PathBuf {
        self.keys.join("server.mac")
    }

    /// The server can only be woken by its network card's address, which has to be noted while it is on.
    fn note_mac(&self, server: &str) -> Option<()> {
        let ip = (host(server), 1u16).to_socket_addrs().ok()?.find(|a| a.is_ipv4())?.ip().to_string();
        let arp = std::fs::read_to_string("/proc/net/arp").ok()?;
        let m = arp.lines().map(|l| l.split_whitespace().collect::<Vec<_>>()).find(|l| l.first() == Some(&&*ip))?.get(3)?.to_string();
        mac(&m)?;
        if std::fs::read_to_string(self.mac_file()).ok().as_deref() != Some(&m) {
            std::fs::write(self.mac_file(), m).ok()?;
        }
        Some(())
    }

    /// How things are. The second part says whether the server is there.
    pub fn status(&self) -> (Found, bool) {
        let s = match self.ask(json!({ "do": "status" })) {
            Ok(s) => s,
            Err(e) => return (vec![("reason", format!("{e:#}").into())], false),
        };
        let server = s["server"].as_str().unwrap_or_default().to_string();
        if s["live"] == true {
            self.note_mac(&server);
            return (vec![("address", server.into())], true);
        }
        let reason = self.reason(&server, s["trouble"].as_str());
        let wake = std::fs::read_to_string(self.mac_file()).is_ok_and(|m| mac(&m).is_some());
        (vec![("reason", reason.into()), ("address", server.into()), ("canWake", wake.into())], false)
    }

    fn reason(&self, server: &str, trouble: Option<&str>) -> String {
        if server.is_empty() {
            return "No server is set".into();
        }
        if !linked(Path::new("/sys/class/net")) {
            return "This PC has no network".into();
        }
        let Some(ip) = (host(server), 1u16).to_socket_addrs().ok().and_then(|mut a| a.next()).map(|a| a.ip()) else {
            return format!("No “{}” on this network", host(server));
        };
        if answers(ip) {
            // The server knows best why it doesn't let this PC in.
            return trouble.unwrap_or("The server is on, but Hotdesk doesn't answer").trim_end_matches('.').into();
        }
        if vpns().is_ok_and(|v| !v.is_empty() && v.iter().all(|v| !v.1)) {
            return "The server can't be reached, and the VPN is off".into();
        }
        "The server can't be reached".into()
    }

    pub fn act(&self, d: Do) -> Result<Found> {
        let note = |s: &str| Ok(vec![("note", s.into()), ("bad", false.into())]);
        match d {
            Do::Retry => {
                self.ask(json!({ "do": "retry" }))?;
                note("Trying again.")
            }
            Do::Server(a, forget) => {
                self.ask(json!({ "do": "server", "address": a, "forget": forget }))?;
                note("Saved. Trying the new address.")
            }
            Do::Wake => {
                let m = std::fs::read_to_string(self.mac_file()).ok().and_then(|m| mac(&m)).context("the server's network card isn't known")?;
                let s = UdpSocket::bind("0.0.0.0:0")?;
                s.set_broadcast(true)?;
                s.send_to(&magic(m), "255.255.255.255:9")?;
                note("Asked the server to wake up. That works only on its own network, and can take a minute.")
            }
            Do::Join(name, secret) => {
                let mut a = vec!["device", "wifi", "connect", &name];
                if !secret.is_empty() {
                    a.extend(["password", &secret]);
                }
                out("nmcli", &a, None)?;
                self.after()
            }
            Do::Vpn(name, on, secret) => {
                if secret.is_empty() {
                    out("nmcli", &["connection", if on { "up" } else { "down" }, "id", &name], None)?;
                } else {
                    out("nmcli", &["connection", "up", "id", &name, "passwd-file", "/dev/stdin"], Some(&format!("vpn.secrets.password:{secret}\n")))?;
                }
                self.after()
            }
            Do::Scan => Ok(network()),
            Do::Log => {
                let all = match &self.log {
                    Some(f) => String::from_utf8_lossy(&std::fs::read(f)?).into_owned(),
                    None => out("journalctl", &["--boot", "--no-pager", "--output=cat", "--lines=200", "--unit=hotdesk-client", "--unit=porthole", "--unit=hotdesk-recovery"], None)?,
                };
                Ok(vec![("log", Value::List(all.lines().rev().take(200).map(|l| plain(l).into()).collect::<Vec<Value>>().into()))])
            }
            Do::Leave => {
                self.ask(json!({ "do": "leave", "now": true }))?;
                note("Logging out.")
            }
            Do::Power(what) => {
                out("systemctl", &[if what == "restart" { "reboot" } else { "poweroff" }], None)?;
                note("One moment.")
            }
        }
    }

    /// The network has changed.
    fn after(&self) -> Result<Found> {
        let _ = self.ask(json!({ "do": "retry" }));
        let mut f = network();
        f.extend([("note", "Done. Looking for the server.".into()), ("bad", false.into())]);
        Ok(f)
    }
}

/// Without the colour codes.
fn plain(l: &str) -> String {
    let (mut s, mut chars) = (String::new(), l.chars());
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            chars.by_ref().find(|c| c.is_ascii_alphabetic());
        } else {
            s.push(c);
        }
    }
    s
}

pub fn magic(m: [u8; 6]) -> Vec<u8> {
    [vec![0xff; 6], m.repeat(16)].concat()
}

/// Whether any network but the PC's own loopback is up.
fn linked(net: &Path) -> bool {
    std::fs::read_dir(net).is_ok_and(|d| {
        d.flatten().any(|e| e.file_name() != "lo" && std::fs::read_to_string(e.path().join("carrier")).is_ok_and(|c| c.trim() == "1"))
    })
}

fn answers(ip: IpAddr) -> bool {
    out("ping", &["-c1", "-W1", "-n", &ip.to_string()], None).is_ok()
}

/// Name, whether it is on, and whether it asks for a password.
fn vpns() -> Result<Vec<(String, bool, bool)>> {
    let all = nm(&["--fields", "NAME,TYPE,ACTIVE", "connection", "show"])?;
    Ok(all.into_iter().filter(|c| c.len() == 3 && matches!(&*c[1], "vpn" | "wireguard")).map(|c| (c[0].clone(), c[2] == "yes", c[1] == "vpn")).collect())
}

fn network() -> Found {
    let list = |v: Vec<Value>| Value::List(v.into());
    let Ok(dev) = nm(&["--fields", "DEVICE,TYPE,STATE,CONNECTION", "device"]) else {
        return vec![("manager", false.into())];
    };
    let known: Vec<String> = nm(&["--fields", "NAME,TYPE", "connection", "show"]).unwrap_or_default().into_iter().filter(|c| c[1].contains("wireless")).map(|c| c[0].clone()).collect();
    let devices = dev
        .into_iter()
        .filter(|d| d.len() == 4 && matches!(&*d[1], "ethernet" | "wifi"))
        .map(|d| {
            let kind = if d[1] == "wifi" { "Wi-Fi" } else { "Cable" };
            let state = match &*d[2] {
                "connected" => format!("Connected to {}", d[3]),
                "unavailable" if d[1] == "ethernet" => "Not plugged in".into(),
                s => s[..1].to_uppercase() + &s[1..],
            };
            Value::map([("name", d[0].clone()), ("kind", kind.to_string()), ("state", state)])
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    let wifi = nm(&["--fields", "SSID,SIGNAL,SECURITY,IN-USE", "device", "wifi", "list"])
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.len() == 4 && !w[0].is_empty() && seen.insert(w[0].clone()))
        .map(|w| {
            let known = known.contains(&w[0]);
            Value::map([("name", Value::from(w[0].clone())), ("signal", w[1].clone().into()), ("locked", (!w[2].is_empty()).into()), ("on", (w[3] == "*").into()), ("known", known.into())])
        })
        .collect();
    let vpns = vpns().unwrap_or_default().into_iter().map(|(n, on, asks)| Value::map([("name", Value::from(n)), ("on", on.into()), ("asks", asks.into())])).collect();
    vec![("manager", true.into()), ("devices", list(devices)), ("wifi", list(wifi)), ("vpns", list(vpns))]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_things() {
        assert_eq!(terse(r"Home\: 5G:80:WPA2:*"), ["Home: 5G", "80", "WPA2", "*"]);
        assert_eq!(["pc", "pc:7443", "10.0.0.2:1", "[fe80::1]:7443", "fe80::1"].map(host), ["pc", "pc", "10.0.0.2", "fe80::1", "fe80::1"]);
        assert_eq!(mac("52:54:00:12:34:56"), Some([0x52, 0x54, 0, 0x12, 0x34, 0x56]));
        assert_eq!(mac("00:00:00:00:00:00"), None);
        let m = magic([1, 2, 3, 4, 5, 6]);
        assert_eq!((m.len(), &m[..6], &m[96..]), (102, &[255; 6][..], &[1, 2, 3, 4, 5, 6][..]));
        assert_eq!(plain("\x1b[2mhello\x1b[0m you"), "hello you");
    }
}
