//! Settings of a PC, and logging out of it.

use std::time::Duration;

use hotdesk_rig::*;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
fn a_mode_is_tried_kept_and_remembered() {
    let dir = folder();
    let s = Server::new(dir.path());
    let env = [("HOTDESK_SESSION", "1")];
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &env);
    a.live();
    a.launch("settings");
    let (_, r) = a.wait_window("Settings");
    pause(700);
    a.shot("settings");
    // The second resolution.
    let small = |a: &mut Pc| {
        let (_, r) = a.wait_window("Settings");
        a.click(r.x + 290.0, r.y + 185.0);
        within("the other mode", 5, || (a.info().screen == (1024, 640)).then_some(()));
    };
    small(&mut a);
    pause(700);
    a.shot("settings-trial");
    // Nobody keeps it.
    within("the mode before", 20, || (a.info().screen == (1280, 720)).then_some(()));
    small(&mut a);
    pause(700);
    // Keep it, at the top right.
    a.click(1024.0 - 360.0 + 60.0, 105.0);
    pause(16_000);
    assert_eq!(a.info().screen, (1024, 640), "it was kept");
    let _ = r;
    // Larger, at once.
    let before = a.window("Settings").unwrap().1;
    a.click(before.x + 436.0, before.y + 335.0);
    pause(700);
    a.shot("settings-larger");
    assert!(a.window("Settings").unwrap().1.w > before.w * 1.2, "everything is larger");

    // Log out, and come back.
    a.key(125);
    until("the launcher", || a.info().launcher.then_some(()));
    pause(500);
    a.shot("log-out");
    let k = a.window("Settings").unwrap().1.w / before.w;
    a.click((8.0 + 345.0) * k, 640.0 - (44.0 + 8.0 + 22.0) * k);
    within("the end of the session", 5, || a.ended().then_some(()));
    until("the server to notice", || s.run(&["status"]).contains("offline").then_some(()));
    a.start(&env);
    a.live();
    within("the mode that was kept", 5, || (a.info().screen == (1024, 640)).then_some(()));
}

#[test]
fn the_screen_may_be_told_never_to_wait() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::with(&s, "Desk PC", (1280, 900), &[("HOTDESK_SESSION", "1")]);
    a.live();
    a.launch("settings");
    let (_, r) = a.wait_window("Settings");
    pause(700);
    a.shot("settings-vrr");
    a.click(r.x + 363.0, r.y + 454.0);
    let list = s.dir.join("server/devices.json");
    let kept = || std::fs::read_to_string(&list).is_ok_and(|t| t.replace(' ', "").contains("\"steady\":true"));
    until("the server to remember it", || kept().then_some(()));
    pause(500);
    a.shot("settings-vrr-never");
}

#[test]
fn storage_can_be_chosen() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &[("HOTDESK_SESSION", "1"), ("HOTDESK_STORAGE", "memory")]);
    a.live();
    a.launch("settings");
    let (_, r) = a.wait_window("Settings");
    pause(700);
    a.click(r.x + 60.0, r.y + 34.0 + 12.0 + 36.0 * 2.0 + 17.0);
    pause(500);
    a.shot("settings-storage");
    a.click(r.x + 400.0, r.y + 290.0);
    let written = a.dir.join("data/storage");
    until("the choice", || std::fs::read_to_string(&written).is_ok_and(|t| t == "keep").then_some(()));
    pause(500);
    a.shot("settings-storage-later");
}
