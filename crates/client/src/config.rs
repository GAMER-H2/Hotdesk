use std::path::PathBuf;

use anyhow::Result;
use lift::Storage;

/// How the choice is written down, which the session script reads too.
const STORAGE: [(&str, Storage); 3] = [("memory", Storage::Memory), ("session", Storage::Session), ("keep", Storage::Keep)];

fn storage(s: &str) -> Storage {
    STORAGE.iter().find(|x| x.0 == s.trim()).map_or(Storage::Memory, |x| x.1)
}

#[derive(Clone)]
pub struct Config {
    pub data: PathBuf,
    /// Programs are kept in here. The user's own data never is.
    pub programs: PathBuf,
    /// Where that is, if this PC has a choice.
    pub storage: Option<Storage>,
    pub run: PathBuf,
    /// The key of this PC and the address of its server, which is all that has to last.
    pub keys: PathBuf,
    /// Started from a login screen, by the user themselves.
    pub session: bool,
    pub server: String,
    pub name: String,
    pub token: Option<String>,
    pub user: Option<u32>,
    /// How much programs may take, if that was said.
    pub cache: Option<u64>,
    pub fill: u64,
    pub sync: u64,
}

impl Config {
    /// From the environment, then what was saved here, then the kernel's command line.
    pub fn load() -> Result<Self> {
        let boot = std::fs::read_to_string("/proc/cmdline").unwrap_or_default();
        let boot = |k: &str| boot.split_whitespace().find_map(|w| w.strip_prefix(&format!("hotdesk.{k}="))).map(String::from);
        let env = |k: &str| std::env::var(format!("HOTDESK_{}", k.to_uppercase())).ok().filter(|v| !v.is_empty());
        let root = rustix::process::getuid().is_root();
        let data = PathBuf::from(env("data").unwrap_or("/var/lib/hotdesk-client".into()));
        let run = PathBuf::from(env("run").unwrap_or("/run/hotdesk".into()));
        let keys = env("keys").map_or_else(|| data.clone(), PathBuf::from);
        let saved = std::fs::read_to_string(keys.join("server")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        let host = std::fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default().trim().to_string();
        let gb = |k: &str| env(k).and_then(|v| v.parse::<u64>().ok()).map(|n| n << 30);
        Ok(Self {
            server: env("server").or(saved).or(boot("server")).unwrap_or_default(),
            name: env("name").or(boot("name")).unwrap_or(if host.is_empty() { "PC".into() } else { host }),
            token: env("token").or(boot("token")),
            user: if root { Some(env("user").and_then(|u| u.parse().ok()).unwrap_or(1000)) } else { None },
            cache: gb("cache_gb"),
            fill: gb("fill_gb").unwrap_or(3 << 30),
            sync: env("sync_seconds").and_then(|v| v.parse().ok()).unwrap_or(10),
            session: env("session").is_some(),
            programs: env("programs").map_or_else(|| data.clone(), PathBuf::from),
            storage: env("storage").map(|s| storage(&s)),
            data,
            run,
            keys,
        })
    }

    pub fn save_server(&self, a: &str) -> Result<()> {
        Ok(std::fs::write(self.keys.join("server"), a)?)
    }

    /// Where programs go from the next session on.
    pub fn next_storage(&self) -> Storage {
        storage(&std::fs::read_to_string(self.keys.join("storage")).unwrap_or_default())
    }

    pub fn save_storage(&self, s: Storage) -> Result<()> {
        let name = STORAGE.iter().find(|x| x.1 == s).map_or("memory", |x| x.0);
        Ok(std::fs::write(self.keys.join("storage"), name)?)
    }

    /// Which server this PC belongs to.
    pub fn pin(&self) -> PathBuf {
        self.keys.join("server.id")
    }
}
