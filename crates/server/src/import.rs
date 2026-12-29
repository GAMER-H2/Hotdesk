//! Turns packages into releases. Every importer ends in [`Files`], and nothing after that knows where an app came from.

use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    process::Command,
};

use anyhow::{Context, Result, bail, ensure};
use hotdesk_store::{Cut, Index, Permissions, Release, Store, scan};
use lift::Hash;
use serde::Deserialize;

/// What to say about a long import while it runs.
pub type Say<'a> = &'a dyn Fn(&str);

fn tree(store: &Store, dir: &Path) -> Result<(Hash, u64)> {
    let (m, _) = scan(dir, Cut::default(), &Index::default(), &|_| false, &|_, data| store.put(data, false).map(drop))?;
    let size = m.size();
    let (hash, _) = store.put(&m.encode(), true)?;
    // There are many chunks, so one sync at the end covers them all.
    store.sync()?;
    Ok((hash, size))
}

// ---- Folders --------------------------------------------------------------------------------------------------------

/// `hotdesk.json` in a folder with an app. `app` and `runtime` are folders beside it.
#[derive(Deserialize)]
struct Folder {
    id: String,
    name: String,
    #[serde(default)]
    summary: String,
    version: String,
    command: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    permissions: Vec<String>,
    #[serde(default)]
    icon: Option<PathBuf>,
    app: PathBuf,
    #[serde(default)]
    runtime: Option<PathBuf>,
}

/// Imports an app from a plain folder.
pub fn folder(store: &Store, dir: &Path, say: Say) -> Result<Release> {
    let text = fs::read_to_string(dir.join("hotdesk.json")).context("reading hotdesk.json")?;
    let f: Folder = serde_json::from_str(&text).context("reading hotdesk.json")?;
    ensure!(valid(&f.id), "{:?} is no name for an app", f.id);
    ensure!(!f.command.is_empty(), "there is no command");
    let has = |p: &str| f.permissions.iter().any(|x| x == p);
    say("Reading files");
    let (manifest, mut size) = tree(store, &dir.join(&f.app))?;
    let runtime = match &f.runtime {
        Some(r) => {
            let (h, n) = tree(store, &dir.join(r))?;
            size += n;
            Some(h)
        }
        None => None,
    };
    let icon = f.icon.map(|i| anyhow::Ok(store.put(&fs::read(dir.join(i))?, true)?.0)).transpose()?;
    let permissions = Permissions { network: has("network"), gpu: has("gpu"), documents: has("documents"), devices: has("devices"), x11: has("x11") };
    Ok(Release { app: f.id, name: f.name, summary: f.summary, version: f.version, arch: std::env::consts::ARCH.into(), icon, manifest, runtime, command: f.command, env: f.env.into_iter().collect(), permissions, size })
}

fn valid(id: &str) -> bool {
    !id.is_empty() && id.len() < 200 && !id.starts_with(['.', '-']) && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

// ---- Flatpak --------------------------------------------------------------------------------------------------------

/// Groups and keys of an `.ini` file, which is what Flatpak and desktop entries use.
fn ini(text: &str) -> HashMap<(String, String), String> {
    let (mut group, mut all) = (String::new(), HashMap::new());
    for l in text.lines().map(str::trim) {
        if let Some(g) = l.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            group = g.into();
        } else if let Some((k, v)) = l.split_once('=') {
            all.entry((group.clone(), k.trim().into())).or_insert(v.trim().into());
        }
    }
    all
}

struct Flathub<'a> {
    repo: PathBuf,
    work: &'a Path,
    say: Say<'a>,
}

const FLATHUB: &str = "https://dl.flathub.org/repo";

impl<'a> Flathub<'a> {
    /// A repository in `work`, which the caller removes. Chunks replace it, and it would only take space.
    fn open(work: &'a Path, say: Say<'a>) -> Result<Self> {
        let f = Self { repo: work.join("repo"), work, say };
        f.ostree(&["init", "--mode=bare-user-only"])?;
        // The key comes over HTTPS from Flathub itself, as it does for `flatpak remote-add`.
        let about = run(Command::new("curl").args(["-fsSL", "--proto", "=https", &format!("{FLATHUB}/flathub.flatpakrepo")]))?;
        let key = ini(&about).remove(&("Flatpak Repo".into(), "GPGKey".into())).context("Flathub has no key")?;
        let key = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, key)?;
        fs::write(work.join("key"), key)?;
        f.ostree(&["remote", "add", "--gpg-import", &work.join("key").to_string_lossy(), "flathub", FLATHUB])?;
        Ok(f)
    }

    fn ostree(&self, args: &[&str]) -> Result<String> {
        run(Command::new("ostree").arg(format!("--repo={}", self.repo.display())).args(args))
    }

    /// Downloads one, checks its signature and unpacks it.
    fn get(&self, r: &str) -> Result<(PathBuf, String)> {
        (self.say)(&format!("Downloading {}", r.split('/').nth(1).unwrap_or(r)));
        self.ostree(&["pull", "--depth=0", "flathub", r])?;
        let to = self.work.join(r.replace('/', "_"));
        self.ostree(&["checkout", "-U", r, &to.to_string_lossy()]).or_else(|_| self.ostree(&["checkout", "-U", &format!("flathub:{r}"), &to.to_string_lossy()]))?;
        let commit = self.ostree(&["rev-parse", &format!("flathub:{r}")])?;
        Ok((to, commit.trim().into()))
    }
}

fn run(c: &mut Command) -> Result<String> {
    let what = format!("{:?}", c.get_program());
    let o = c.output().with_context(|| format!("starting {what}"))?;
    let err = String::from_utf8_lossy(&o.stderr);
    ensure!(o.status.success(), "{what}: {}", err.trim().lines().last().unwrap_or("failed"));
    Ok(String::from_utf8_lossy(&o.stdout).into())
}

/// Imports an app from Flathub, with the runtime it asks for.
pub fn flathub(store: &Store, work: &Path, id: &str, say: Say) -> Result<Release> {
    ensure!(valid(id), "{id:?} is no name for an app");
    let arch = std::env::consts::ARCH;
    let hub = Flathub::open(work, say)?;
    let (app, commit) = hub.get(&format!("app/{id}/{arch}/stable"))?;
    let meta = ini(&fs::read_to_string(app.join("metadata"))?);
    let key = |g: &str, k: &str| meta.get(&(g.into(), k.into())).map(String::as_str).unwrap_or_default();
    let has = |k: &str, any: &[&str]| key("Context", k).split(';').any(|v| any.contains(&v));

    let runtime = key("Application", "runtime").to_string();
    let branch = runtime.rsplit('/').next().context("it has no runtime")?.to_string();
    say("Reading files");
    let (manifest, mut size) = tree(store, &app.join("files"))?;
    let (rt, _) = hub.get(&format!("runtime/{runtime}"))?;
    graphics(&hub, &rt, &branch)?;
    say("Reading the runtime");
    let (h, n) = tree(store, &rt.join("files"))?;
    size += n;

    let entry = ini(&fs::read_to_string(app.join(format!("export/share/applications/{id}.desktop"))).unwrap_or_default());
    let text = |k: &str| entry.get(&("Desktop Entry".into(), k.into())).cloned().unwrap_or_default();
    let icon = ["128x128", "256x256", "64x64", "512x512", "48x48"].iter().find_map(|s| fs::read(app.join(format!("export/share/icons/hicolor/{s}/apps/{id}.png"))).ok());
    let env = meta.iter().filter(|((g, _), _)| g == "Environment").map(|((_, k), v)| (k.clone(), v.clone())).collect();
    let command = key("Application", "command").to_string();
    ensure!(!command.is_empty(), "it has no command");
    let documents = key("Context", "filesystems").split(';').any(|f| f.starts_with("xdg-") || f.starts_with("home") || f.starts_with("host"));
    Ok(Release {
        app: id.into(),
        name: Some(text("Name")).filter(|n| !n.is_empty()).unwrap_or_else(|| id.into()),
        summary: Some(text("Comment")).filter(|n| !n.is_empty()).unwrap_or_else(|| text("GenericName")),
        version: version(&app.join("files/share"), id).unwrap_or_else(|| commit.chars().take(10).collect()),
        arch: arch.into(),
        icon: icon.map(|i| store.put(&i, true)).transpose()?.map(|i| i.0),
        manifest,
        runtime: Some(h),
        command: vec![command],
        env,
        permissions: Permissions { network: has("shared", &["network"]), gpu: has("devices", &["dri", "all"]), documents, devices: has("devices", &["all", "input"]), x11: has("sockets", &["x11", "fallback-x11"]) && !has("sockets", &["wayland"]) },
        size,
    })
}

/// Puts Mesa where the runtime looks for it. Flatpak mounts it there as an extension.
fn graphics(hub: &Flathub, rt: &Path, branch: &str) -> Result<()> {
    let meta = ini(&fs::read_to_string(rt.join("metadata"))?);
    let group = "Extension org.freedesktop.Platform.GL";
    // Runtimes that build on another one name its version.
    let versions = meta.get(&(group.into(), "versions".into())).or(meta.get(&(group.into(), "version".into()))).cloned().unwrap_or(branch.into());
    let version = versions.split(';').find(|v| v.starts_with(|c: char| c.is_ascii_digit())).unwrap_or(branch);
    let (gl, _) = hub.get(&format!("runtime/org.freedesktop.Platform.GL.default/{}/{version}", std::env::consts::ARCH))?;
    let dir = meta.get(&(group.into(), "directory".into())).cloned().unwrap_or("lib/x86_64-linux-gnu/GL".into());
    let at = rt.join("files").join(&dir);
    fs::create_dir_all(&at)?;
    if at.join("default").exists() {
        fs::remove_dir_all(at.join("default"))?;
    }
    fs::rename(gl.join("files"), at.join("default"))?;
    // Some of its folders are looked for one level up, together with those of other drivers.
    for sub in meta.get(&(group.into(), "merge-dirs".into())).map_or("", String::as_str).split(';').filter(|s| !s.is_empty()) {
        let Ok(files) = fs::read_dir(at.join("default").join(sub)) else { continue };
        fs::create_dir_all(at.join(sub))?;
        let up = "../".repeat(sub.split('/').count());
        for f in files.flatten() {
            let to = at.join(sub).join(f.file_name());
            if !to.exists() {
                std::os::unix::fs::symlink(format!("{up}default/{sub}/{}", f.file_name().to_string_lossy()), to)?;
            }
        }
    }
    Ok(())
}

/// The newest version in the description of an app.
fn version(share: &Path, id: &str) -> Option<String> {
    let names = [format!("metainfo/{id}.metainfo.xml"), format!("metainfo/{id}.appdata.xml"), format!("appdata/{id}.appdata.xml")];
    let mut text = names.iter().find_map(|n| fs::read_to_string(share.join(n)).ok()).unwrap_or_default();
    if text.is_empty() {
        let f = fs::File::open(share.join(format!("app-info/xmls/{id}.xml.gz"))).ok()?;
        flate2::read::GzDecoder::new(f).take(4 << 20).read_to_string(&mut text).ok()?;
    }
    let tag = &text[text.find("<release ")?..];
    let tag = &tag[..tag.find('>')?];
    let v = tag.split_once("version=")?.1;
    let quote = v.chars().next()?;
    Some(v[1..].split(quote).next()?.chars().take(40).collect())
}

/// Imports from wherever `what` is: a folder on the server, or an app on Flathub.
pub fn any(store: &Store, scratch: &Path, what: &str, say: Say) -> Result<Release> {
    if what.starts_with('/') {
        return folder(store, Path::new(what), say);
    }
    if !what.contains('.') {
        bail!("give the ID of an app on Flathub, such as org.mozilla.firefox, or the path of a folder");
    }
    let work = scratch.join(format!("import-{}", crate::state::now()));
    fs::create_dir_all(&work)?;
    let r = flathub(store, &work, what, say);
    fs::remove_dir_all(&work).ok();
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flatpak_metadata() {
        let m = ini("[Application]\nname=org.x.Y\nruntime=org.freedesktop.Platform/x86_64/24.08\n\n[Context]\nsockets=x11;wayland;\n");
        assert_eq!(m[&("Application".into(), "runtime".into())], "org.freedesktop.Platform/x86_64/24.08");
        assert_eq!(m[&("Context".into(), "sockets".into())], "x11;wayland;");
        assert!(valid("org.mozilla.firefox") && !valid("../x") && !valid("a/b") && !valid(""));
    }

    #[test]
    fn a_folder_becomes_a_release() {
        let (d, s) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        fs::create_dir_all(d.path().join("files/bin")).unwrap();
        fs::write(d.path().join("files/bin/hello"), "#!/bin/sh\necho hello\n").unwrap();
        fs::write(d.path().join("hotdesk.json"), r#"{"id":"hello","name":"Hello","version":"1","command":["hello"],"app":"files","permissions":["network"]}"#).unwrap();
        let store = Store::open(s.path()).unwrap();
        let r = folder(&store, d.path(), &|_| {}).unwrap();
        assert!(r.permissions.network && !r.permissions.gpu && r.size == 21);
        assert_eq!(hotdesk_store::Manifest::decode(&store.read(&r.manifest).unwrap()).unwrap().entries.len(), 2);
    }
}
