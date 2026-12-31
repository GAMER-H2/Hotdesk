//! The apps in the launcher: whatever has a desktop entry, however it got here.

use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::Mutex,
};

use lift::{App, Hash, Login};

use crate::logins::As;

/// For everyone. Later ones win.
const PLACES: [&str; 2] = ["/usr/share", "/usr/local/share"];
/// Of a login, in the home folder.
const OWN: &str = ".local/share";
const SIZES: [&str; 8] = ["128x128", "256x256", "96x96", "64x64", "512x512", "scalable", "48x48", "32x32"];
/// Pictures larger than this are no icons.
const LARGE: u64 = 4 << 20;

/// How to start an app.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Program {
    pub name: String,
    pub summary: String,
    pub icon: Option<Hash>,
    /// With `%f` where a file goes.
    command: Vec<String>,
    pub folder: Option<String>,
}

impl Program {
    pub fn command(&self, file: Option<&str>) -> Vec<String> {
        let mut all: Vec<String> = self.command.iter().filter(|a| *a != "%f").cloned().collect();
        if let Some(f) = file {
            let at = self.command.iter().position(|a| a == "%f").unwrap_or(all.len());
            all.insert(at, f.into());
        }
        all
    }
}

#[derive(Default)]
pub struct Apps {
    all: Mutex<BTreeMap<String, Program>>,
    icons: Mutex<BTreeMap<Hash, Vec<u8>>>,
}

/// Whose app it is, if it isn't everyone's.
pub fn owner(id: &str) -> Option<&str> {
    id.split_once('/').map(|p| p.0)
}

fn entry(text: &str) -> BTreeMap<&str, &str> {
    let mut on = false;
    let mut all = BTreeMap::new();
    for l in text.lines().map(str::trim) {
        if l.starts_with('[') {
            on = l == "[Desktop Entry]";
        } else if let Some((k, v)) = l.split_once('=').filter(|_| on) {
            all.insert(k.trim_end(), v.trim_start());
        }
    }
    all
}

/// Escapes that every value may have.
fn text(s: &str) -> String {
    let (mut out, mut it) = (String::new(), s.chars());
    while let Some(c) = it.next() {
        match (c, if c == '\\' { it.next() } else { None }) {
            ('\\', Some('s')) => out.push(' '),
            ('\\', Some('n' | 't' | 'r')) => out.push(' '),
            ('\\', Some('\\') | None) => out.push('\\'),
            // Programs that write entries often forget that a quote needs two of these.
            ('\\', Some(x)) => out.extend(['\\', x]),
            (c, _) => out.push(c),
        }
    }
    out
}

/// Splits a command as the desktop entry specification says, and leaves only `%f` in it.
fn command(exec: &str) -> Vec<String> {
    let (mut all, mut word, mut quoted, mut any) = (vec![], String::new(), false, false);
    let exec = text(exec);
    let mut it = exec.chars();
    while let Some(c) = it.next() {
        match c {
            '"' => (quoted, any) = (!quoted, true),
            '\\' if quoted => word.extend(it.next()),
            c if c.is_whitespace() && !quoted => {
                if any || !word.is_empty() {
                    all.push(std::mem::take(&mut word));
                }
                any = false;
            }
            c => word.push(c),
        }
    }
    if any || !word.is_empty() {
        all.push(word);
    }
    let mut had = false;
    all.retain_mut(|w| match w.as_str() {
        "%f" | "%F" | "%u" | "%U" => {
            *w = "%f".into();
            !std::mem::replace(&mut had, true)
        }
        "%i" | "%c" | "%k" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => false,
        _ => {
            *w = w.replace("%%", "%");
            true
        }
    });
    all
}

fn picture(name: &str, share: &[PathBuf]) -> Option<Vec<u8>> {
    let read = |p: PathBuf| std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() < LARGE).then(|| std::fs::read(p).ok())?;
    if name.starts_with('/') {
        return read(name.into());
    }
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let ends = |s: &str| if s == "scalable" { "svg" } else { "png" };
    let themed = |d: &PathBuf| SIZES.iter().find_map(|s| read(d.join(format!("icons/hicolor/{s}/apps/{name}.{}", ends(s)))));
    let name = name.strip_suffix(".png").unwrap_or(name);
    share.iter().find_map(themed).or_else(|| share.iter().find_map(|d| ["png", "svg"].iter().find_map(|e| read(d.join(format!("pixmaps/{name}.{e}"))))))
}

fn program(text_: &str, share: &[PathBuf]) -> Option<(Program, Option<Vec<u8>>)> {
    let e = entry(text_);
    let is = |k: &str| e.get(k) == Some(&"true");
    let get = |k: &str| e.get(k).map(|v| text(v)).filter(|v| !v.is_empty());
    let elsewhere = e.get("OnlyShowIn").is_some_and(|v| !v.split(';').any(|d| d == "Hotdesk"));
    // What wants a terminal is started in one.
    if e.get("Type") != Some(&"Application") || is("NoDisplay") || is("Hidden") || is("Terminal") || elsewhere {
        return None;
    }
    let command = command(e.get("Exec")?);
    if command.is_empty() || command[0] == "%f" {
        return None;
    }
    let icon = get("Icon").and_then(|i| picture(&i, share));
    let p = Program { name: get("Name")?, summary: get("Comment").or(get("GenericName")).unwrap_or_default(), icon: icon.as_deref().map(Hash::of), command, folder: get("Path") };
    Some((p, icon))
}

fn read(share: &Path, own: Option<&Login>, all: &mut BTreeMap<String, Program>, icons: &mut BTreeMap<Hash, Vec<u8>>) {
    let mut found = vec![];
    let dir = share.join("applications");
    let mut dirs = vec![dir.clone()];
    let look: Vec<PathBuf> = std::iter::once(share.to_path_buf()).chain(PLACES.map(PathBuf::from)).collect();
    while let Some(d) = dirs.pop() {
        for f in std::fs::read_dir(d).into_iter().flatten().flatten() {
            let p = f.path();
            if f.file_type().is_ok_and(|t| t.is_dir()) {
                if dirs.len() < 100 {
                    dirs.push(p);
                }
            } else if p.extension().is_some_and(|e| e == "desktop")
                && std::fs::metadata(&p).is_ok_and(|m| m.is_file() && m.len() < LARGE)
                && let Ok(t) = std::fs::read_to_string(&p)
            {
                let id = p.strip_prefix(&dir).unwrap_or(&p).with_extension("").to_string_lossy().replace(['/', '#'], "-");
                found.push((id, program(&t, &look)));
            }
        }
    }
    for (id, p) in found {
        let id = own.map_or(id.clone(), |l| format!("{}/{id}", l.name));
        match p {
            Some((p, icon)) => {
                icons.extend(p.icon.zip(icon));
                all.insert(id, p);
            }
            // This is how someone takes an app out of the list.
            None => drop(all.remove(&id)),
        }
    }
}

/// Folders where a new app may appear.
pub fn places(logins: &[Login]) -> Vec<PathBuf> {
    PLACES.iter().map(PathBuf::from).chain(logins.iter().map(|l| Path::new(&l.home).join(OWN))).map(|p| p.join("applications")).collect()
}

impl Apps {
    /// Looks for them again.
    pub fn refresh(&self, logins: &[Login]) {
        let (mut all, mut icons) = Default::default();
        for p in PLACES {
            read(Path::new(p), None, &mut all, &mut icons);
        }
        for l in logins {
            let _them = As::new(l);
            read(&Path::new(&l.home).join(OWN), Some(l), &mut all, &mut icons);
        }
        *self.all.lock().unwrap() = all;
        *self.icons.lock().unwrap() = icons;
    }

    pub fn list(&self) -> Vec<App> {
        let all = self.all.lock().unwrap();
        all.iter().map(|(id, p)| App { id: id.clone(), name: p.name.clone(), summary: p.summary.clone(), icon: p.icon, native: false }).collect()
    }

    pub fn get(&self, id: &str) -> Option<Program> {
        self.all.lock().unwrap().get(id).cloned()
    }

    /// Entries that only ask another app for something, as those that Steam makes for its games: that app, and what they ask.
    pub fn links(&self) -> HashMap<String, (String, String)> {
        let all = self.all.lock().unwrap();
        let program = |c: &str| c.rsplit('/').next().unwrap_or(c).to_string();
        let whole = all.iter().filter(|(id, p)| owner(id).is_none() && p.command.len() == 2 && p.command[1] == "%f").map(|(id, p)| (program(&p.command[0]), id)).collect::<HashMap<_, _>>();
        let link = |(id, p): (&String, &Program)| match &p.command[..] {
            [c, what] if what.contains("://") => Some((id.clone(), (whole.get(&program(c))?.to_string(), what.clone()))),
            _ => None,
        };
        all.iter().filter_map(link).collect()
    }

    pub fn icon(&self, h: &Hash) -> Option<Vec<u8>> {
        self.icons.lock().unwrap().get(h).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_split() {
        assert_eq!(command("/usr/lib/firefox/firefox %u"), ["/usr/lib/firefox/firefox", "%f"]);
assert_eq!(command(r#"sh -c "echo \"a  b\" \\$HOME 100%%" --icon %i"#), ["sh", "-c", r#"echo "a  b" $HOME 100%"#, "--icon"]);
        assert_eq!(command("app \"\" x"), ["app", "", "x"]);
        let p = Program { command: command("app --open %U --now"), ..Default::default() };
        assert_eq!(p.command(Some("/a b")), ["app", "--open", "/a b", "--now"]);
        assert_eq!(p.command(None), ["app", "--open", "--now"]);
    }

    #[test]
    fn games_belong_to_their_launcher() {
        let p = |c: &str| Program { command: command(c), ..Default::default() };
        let all = [("steam", "/usr/bin/steam %U"), ("kim/Race", "steam steam://rungameid/5"), ("kim/tool", "tool web://x"), ("other", "steam -x")];
        let a = Apps { all: Mutex::new(all.map(|(id, c)| (id.to_string(), p(c))).into()), ..Apps::default() };
        assert_eq!(a.links(), HashMap::from([("kim/Race".into(), ("steam".into(), "steam://rungameid/5".into()))]));
    }

    #[test]
    fn entries_that_are_no_apps() {
        let t = tempfile::tempdir().unwrap();
        let at = t.path().join("applications");
        std::fs::create_dir_all(at.join("kde")).unwrap();
        std::fs::create_dir_all(t.path().join("icons/hicolor/64x64/apps")).unwrap();
        std::fs::write(t.path().join("icons/hicolor/64x64/apps/race.png"), "a picture").unwrap();
        let put = |n: &str, more: &str| std::fs::write(at.join(n), format!("[Desktop Entry]\nType=Application\nName=Race\nName[de]=Rennen\nExec=race\nIcon=race\n{more}\n[Desktop Action x]\nName=Other\nExec=y\n")).unwrap();
        put("race.desktop", "Comment=Fast");
        put("kde/car.desktop", "GenericName=Car");
        put("hidden.desktop", "NoDisplay=true");
        put("htop.desktop", "Terminal=true");
        put("panel.desktop", "OnlyShowIn=GNOME;");
        let (mut all, mut icons) = Default::default();
        read(t.path(), None, &mut all, &mut icons);
        assert_eq!(all.keys().collect::<Vec<_>>(), ["kde-car", "race"]);
        let r = &all["race"];
        assert_eq!((r.name.as_str(), r.summary.as_str(), r.command(None)), ("Race", "Fast", vec!["race".to_string()]));
        assert_eq!(icons[&r.icon.unwrap()], b"a picture");
        assert_eq!((owner("kim/race"), owner("race")), (Some("kim"), None));
    }
}
