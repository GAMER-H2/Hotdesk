//! The taskbar, the launcher and the notifications. Each client has its own, because they show where it is.

use std::{any::Any, collections::{HashMap, HashSet}, sync::Arc};

use dmfl_sdk::{Cx, Logic, scene::Value};
use lift::{Action, ClientId, Content, DeskState, NoticeId, Shell, WindowState};

use super::Ask;
use crate::{desk::{self, Prompt}, pcs::{Known, PcAsk}};

/// The desk as it is now, for every shell app.
pub struct ShellState {
    pub desk: DeskState,
    pub prompts: Vec<Prompt>,
    /// Apps that run somewhere: which, where, and as whom.
    pub runs: Vec<(String, ClientId, String)>,
    /// The login of each PC.
    pub logins: HashMap<ClientId, String>,
    /// Those that can use `sudo`.
    pub admins: HashSet<String>,
    /// What each PC that is here has.
    pub pcs: Vec<Known>,
    pub server: String,
    pub time: chrono::DateTime<chrono::Local>,
}

struct App {
    what: Shell,
    me: ClientId,
    now: Option<Arc<ShellState>>,
}

pub fn make(what: Shell, me: ClientId) -> Box<dyn Logic> {
    Box::new(App { what, me, now: None })
}

fn icon(d: &DeskState, app: &str) -> Value {
    match app {
        "files" => "icon:folder".into(),
        "notes" => "icon:notes".into(),
        "terminal" => "icon:terminal".into(),
        "settings" => "icon:settings".into(),
        desk::OVERLAY => "icon:meter".into(),
        _ => d.apps.iter().find(|a| a.id == app).and_then(|a| a.icon).map(|h| h.hex()).into(),
    }
}

fn name(d: &DeskState, c: ClientId) -> String {
    d.clients.iter().find(|x| x.id == c).map_or("another PC".into(), |c| c.name.clone())
}

impl App {
    fn panel(&self, cx: &mut Cx, s: &ShellState) {
        let d = &s.desk;
        let Some(me) = d.clients.iter().find(|c| c.id == self.me) else { return };
        let mut windows: Vec<_> = d.windows.iter().filter(|w| w.space == me.space).collect();
        windows.sort_by_key(|w| w.id);
        let row = |w: &&lift::Window| {
            let host = match w.content {
                Content::Hosted { client, .. } if client != self.me => Value::from(name(d, client)),
                _ => Value::Null,
            };
            Value::map([
                ("id", Value::from(w.id)),
                ("title", w.title.as_str().into()),
                ("app", d.apps.iter().find(|a| a.id == w.app).map_or(w.app.as_str(), |a| &a.name).into()),
                ("icon", icon(d, &w.app)),
                ("active", (me.focus == Some(w.id) && w.state != WindowState::Minimized).into()),
                ("hidden", (w.state == WindowState::Minimized).into()),
                ("host", host),
            ])
        };
        cx.set("windows", Value::list(windows.iter().map(row)));
        let shown = |app: &str| d.windows.iter().any(|w| w.app == app && matches!(w.content, Content::Hosted { client, .. } if client == self.me));
        let wait = |r: &(String, ClientId, String)| {
            let id = desk::base(&r.0);
            let name = d.apps.iter().find(|a| a.id == id).map_or(id, |a| &a.name);
            Value::map([("id", Value::from(r.0.as_str())), ("name", name.into()), ("icon", icon(d, id))])
        };
        cx.set("starting", Value::list(s.runs.iter().filter(|r| r.1 == self.me && !shown(desk::base(&r.0))).map(wait)));
        let space = |x: &lift::Space| {
            let who: Vec<&str> = d.clients.iter().filter(|c| c.online && c.space == x.id).map(|c| c.name.as_str()).collect();
            let label = if who.is_empty() { format!("{}, nobody here", x.name) } else { format!("{}, with {}", x.name, who.join(", ")) };
            let initials = who.iter().map(|n| Value::from(n.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default()));
            Value::map([("id", Value::from(x.id)), ("name", x.name.as_str().into()), ("here", (x.id == me.space).into()), ("people", Value::list(initials)), ("label", label.into())])
        };
        cx.set("spaces", Value::list(d.spaces.iter().map(space)));
        let sound = s.pcs.iter().find(|p| p.client == self.me).and_then(|p| p.pc.sound.as_ref());
        cx.set("volume", sound.map_or(Value::Null, |x| Value::from(x.volume as u64)));
        cx.set("muted", sound.is_some_and(|x| x.muted));
        cx.set("clock", s.time.format("%H:%M").to_string());
        cx.set("date", s.time.format("%a %-d %b").to_string());
    }

    fn login(&self, s: &ShellState) -> String {
        s.logins.get(&self.me).cloned().unwrap_or_default()
    }

    /// Everyone's, and those of this login.
    fn apps<'a>(&self, s: &'a ShellState) -> impl Iterator<Item = &'a lift::App> {
        let login = self.login(s);
        s.desk.apps.iter().filter(move |a| crate::apps::owner(&a.id).is_none_or(|o| o == login) && (a.id != desk::OVERLAY || s.admins.contains(&login)))
    }

    fn launcher(&self, cx: &mut Cx, s: &ShellState) {
        let d = &s.desk;
        let login = self.login(s);
        let row = |a: &lift::App| {
            let at = s.runs.iter().find(|r| r.0 == a.id && r.1 != self.me && r.2 == login).map(|r| format!("on {}", name(d, r.1)));
            Value::map([("id", Value::from(&a.id)), ("name", a.name.as_str().into()), ("summary", a.summary.as_str().into()), ("icon", icon(d, &a.id)), ("where", at.into())])
        };
        cx.set("apps", Value::list(self.apps(s).map(row)));
        cx.set("me", format!("{login} on {}", name(d, self.me)));
        cx.set("host", s.server.as_str());
        cx.set("leaves", s.pcs.iter().any(|p| p.client == self.me && p.pc.leaves));
    }

    fn notices(&self, cx: &mut Cx, s: &ShellState) {
        let ask = |p: &Prompt| {
            let (title, yes, no) = match &p.kind {
                desk::Ask::GiveAway { .. } => ("Move an app?", "Move it", "Keep it here"),
                desk::Ask::Elsewhere { .. } => ("Already open", "Move here", "Leave it there"),
            };
            Value::map([("id", Value::from(p.id)), ("title", title.into()), ("text", p.text.as_str().into()), ("yes", yes.into()), ("no", no.into())])
        };
        cx.set("prompts", Value::list(s.prompts.iter().filter(|p| p.client == self.me).map(ask)));
        cx.set("trial", s.pcs.iter().any(|p| p.client == self.me && p.trial.is_some()));
        let row = |n: &lift::Notice| Value::map([("id", Value::from(n.id)), ("title", n.title.as_str().into()), ("text", n.text.as_str().into())]);
        cx.set("notices", Value::list(s.desk.notices.iter().rev().take(5).map(row)));
    }
}

impl Logic for App {
    fn call(&mut self, cx: &mut Cx, func: &str, args: &[Value], viewer: u32) {
        let Some(s) = self.now.clone() else { return };
        let id = args.first().map_or(0, |a| a.num() as u64);
        let mut act = |a: Action| cx.ask(Ask::Act(viewer, a));
        match func {
            "activate" => {
                let me = s.desk.clients.iter().find(|c| c.id == self.me);
                let front = me.and_then(|c| c.focus) == Some(id) && s.desk.window(id).is_some_and(|w| w.state != WindowState::Minimized);
                act(if front { Action::SetState { window: id, state: WindowState::Minimized } } else { Action::Raise { window: id } });
            }
            "close" => act(Action::Close { window: id }),
            "enter" => act(Action::EnterSpace { space: id as u32 }),
            "addSpace" => act(Action::CreateSpace { name: None }),
            "removeSpace" => act(Action::CloseSpace { space: id as u32 }),
            "renameSpace" if !args[1].text().trim().is_empty() => act(Action::RenameSpace { space: id as u32, name: args[1].text() }),
            "launch" => act(Action::Launch { app: args[0].text(), file: None }),
            "launchFirst" => {
                let q = args[0].text().to_lowercase();
                if let Some(a) = self.apps(&s).find(|a| a.name.to_lowercase().contains(&q)) {
                    act(Action::Launch { app: a.id.clone(), file: None });
                }
            }
            "answer" => match s.prompts.iter().find(|p| p.id == id && p.client == self.me).map(|p| &p.kind) {
                Some(desk::Ask::GiveAway { window, .. }) => act(Action::AnswerMove { window: *window, allow: args[1].truthy() }),
                Some(desk::Ask::Elsewhere { .. }) => cx.ask(Ask::Elsewhere { by: viewer, prompt: id, move_it: args[1].truthy() }),
                None => {}
            },
            "keep" => cx.ask(Ask::Pc(self.me, PcAsk::Keep(args[0].truthy()))),
            "leave" => cx.ask(Ask::Pc(self.me, PcAsk::Leave)),
            "mute" => cx.ask(Ask::Pc(self.me, PcAsk::Sound(lift::SoundChange::Mute(args[0].truthy())))),
            "dismiss" => act(Action::Dismiss { notice: id }),
            "clear" => {
                let all: Vec<NoticeId> = s.desk.notices.iter().map(|n| n.id).collect();
                all.into_iter().for_each(|notice| act(Action::Dismiss { notice }));
            }
            _ => {}
        }
    }

    fn event(&mut self, cx: &mut Cx, e: Box<dyn Any + Send>) {
        let Ok(s) = e.downcast::<Arc<ShellState>>() else { return };
        match self.what {
            Shell::Panel => self.panel(cx, &s),
            Shell::Launcher => self.launcher(cx, &s),
            Shell::Notices => self.notices(cx, &s),
            Shell::Overlay => {}
        }
        self.now = Some(*s);
    }
}
