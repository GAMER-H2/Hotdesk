//! What each PC has, and what was chosen for it. That is kept here, because a PC keeps nothing.

use std::time::Duration;

use lift::*;

use crate::session::{Device, Server};

/// Time to say that a new mode works, before the old one comes back.
const TRIAL: Duration = Duration::from_secs(15);

/// A PC that is here now.
#[derive(Clone, Debug, PartialEq)]
pub struct Known {
    pub client: ClientId,
    pub name: String,
    pub pc: Pc,
    pub local: Local,
    /// How its monitors are to be used.
    pub display: Display,
    /// What comes back if nobody keeps the new one, and its number.
    pub trial: Option<(Display, u64)>,
    /// Whether its screen may wait for a game, if it can be told.
    pub vrr: Option<bool>,
}

/// What someone wants from a PC.
pub enum PcAsk {
    /// `true` if it could leave the screen black, so it has to be confirmed.
    Display(Display, bool),
    Keep(bool),
    Vrr(bool),
    Sound(SoundChange),
    Storage(Storage),
    Leave,
}

impl Server {
    fn device(&self, c: ClientId) -> Device {
        self.devices.lock().unwrap().values().find(|d| d.client == c).cloned().unwrap_or_default()
    }

    /// A PC says what it has.
    pub fn told(&self, client: ClientId, name: &str, pc: Pc) {
        let first = {
            let mut all = self.pcs.lock().unwrap();
            match all.get_mut(&client) {
                Some(k) if k.pc == pc => return,
                Some(k) => {
                    k.pc = pc;
                    None
                }
                None => {
                    let d = self.device(client);
                    let vrr = self.has(client, "vrr").then_some(!d.steady);
                    all.insert(client, Known { client, name: name.into(), pc, local: Local::default(), display: d.display.clone(), trial: None, vrr });
                    Some((d.display, vrr))
                }
            }
        };
        if let Some((d, vrr)) = first {
            if d != Display::default() {
                self.send(client, ToClient::Display(d));
            }
            // It may have been told otherwise before the server was restarted.
            vrr.into_iter().for_each(|on| self.send(client, ToClient::Vrr(on)));
        }
        self.refresh_shells();
    }

    /// The rest of it, which always comes after the first part.
    pub fn told_more(&self, client: ClientId, local: Local) {
        if let Some(k) = self.pcs.lock().unwrap().get_mut(&client) {
            if k.local == local {
                return;
            }
            k.local = local;
        }
        self.refresh_shells();
    }

    pub fn ask_pc(&self, c: ClientId, a: PcAsk) {
        match a {
            PcAsk::Display(d, risky) => self.display(c, d, risky),
            PcAsk::Keep(yes) => self.keep(c, yes, None),
            PcAsk::Vrr(on) => {
                match self.pcs.lock().unwrap().get_mut(&c).and_then(|k| k.vrr.as_mut()) {
                    Some(v) => *v = on,
                    None => return,
                }
                self.send(c, ToClient::Vrr(on));
                self.remember(c, |x| x.steady = !on);
                self.refresh_shells();
            }
            PcAsk::Sound(s) => self.send(c, ToClient::Sound(s)),
            // The PC keeps this choice, because it needs it before it can ask anyone.
            PcAsk::Storage(s) => {
                if self.pcs.lock().unwrap().get(&c).is_some_and(|k| k.local.storage.is_some()) {
                    self.send(c, ToClient::Storage(s));
                }
            }
            PcAsk::Leave => {
                if self.desk.lock().unwrap().runs.values().any(|r| r.client == c) {
                    let name = self.pcs.lock().unwrap().get(&c).map(|k| k.name.clone()).unwrap_or_default();
                    self.mention(&format!("{name} is logging out"), "Its apps are closing.");
                }
                self.send(c, ToClient::Leave);
            }
        }
    }

    fn display(&self, c: ClientId, d: Display, risky: bool) {
        let number = {
            let mut all = self.pcs.lock().unwrap();
            let Some(k) = all.get_mut(&c) else { return };
            let before = std::mem::replace(&mut k.display, d.clone());
            // Several tries in a row all go back to the one that was kept.
            if risky || k.trial.is_some() {
                let (kept, n) = k.trial.take().unwrap_or((before, 0));
                k.trial = Some((kept, n + 1));
            }
            k.trial.as_ref().map(|t| t.1)
        };
        self.send(c, ToClient::Display(d.clone()));
        match number {
            Some(n) => {
                let s = self.weak.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(TRIAL);
                    if let Some(s) = s.upgrade() {
                        s.keep(c, false, Some(n));
                    }
                });
            }
            None => self.remember(c, |x| x.display = d),
        }
        self.refresh_shells();
    }

    /// Ends a trial. With a number, only if it is still that one.
    fn keep(&self, c: ClientId, yes: bool, number: Option<u64>) {
        let now = {
            let mut all = self.pcs.lock().unwrap();
            let Some(k) = all.get_mut(&c) else { return };
            let Some((before, _)) = k.trial.take_if(|t| number.is_none_or(|n| n == t.1)) else { return };
            if !yes {
                k.display = before;
            }
            k.display.clone()
        };
        match yes {
            true => self.remember(c, |x| x.display = now),
            false => self.send(c, ToClient::Display(now)),
        }
        self.refresh_shells();
    }

    fn remember(&self, c: ClientId, what: impl FnOnce(&mut Device)) {
        let mut all = self.devices.lock().unwrap();
        if let Some(x) = all.values_mut().find(|x| x.client == c) {
            what(x);
            self.save_devices(&all);
        }
    }
}
