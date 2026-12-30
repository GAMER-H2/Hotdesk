//! A terminal starts slower than other apps of the server, because of its shell. PCs can ask for it before it is there.

use std::time::Duration;

use hotdesk_rig::*;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Types into a window.
fn say(a: &mut Pc, title: &str, text: &str) {
    let (_, r) = a.wait_window(title);
    a.click(r.x + r.w / 2.0, r.y + r.h * 0.8);
    a.text(text);
}

#[test]
fn every_terminal_shows_its_prompt() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    for n in 0..12 {
        a.launch("terminal");
        let (_, r) = a.wait_window("Terminal");
        within(&format!("prompt {n}"), 5, || {
            let p = a.shot("terminal");
            let bright = |x, y| p.pixel(x, y).is_some_and(|c| c.red() > 180);
            (r.y as u32 + 66..r.y as u32 + 86).any(|y| (r.x as u32 + 8..r.x as u32 + 160).any(|x| bright(x, y))).then_some(())
        });
        // Alt + F4
        a.with_key(56, 62);
        until("it to close", || a.window("Terminal").is_none().then_some(()));
    }
}

#[test]
fn an_admins_terminal_is_closed_to_others() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    let mut b = Pc::new(&s, "Laptop", (1280, 720));
    a.live();
    b.live();
    s.run(&["admin", &s.code("Desk PC")]);
    pause(1500);
    a.live();
    a.launch("terminal");
    a.wait_window("Terminal (admin)");
    pause(800);
    let wrote = |f: &str| s.home().join(f).exists().then_some(());
    say(&mut a, "Terminal", "echo x > one\n");
    until("what the admin typed", || wrote("one"));
    b.with_key(125, 106);
    b.wait_window("Terminal (admin)");
    pause(500);
    b.shot("terminal-locked");
    say(&mut b, "Terminal", "echo x > two\n");
    pause(1000);
    assert!(wrote("two").is_none(), "only admins can type here");
    // Another admin can, and one that is none any more can't.
    s.run(&["admin", &s.code("Laptop")]);
    s.run(&["admin", &s.code("Desk PC"), "off"]);
    pause(1500);
    a.live();
    b.live();
    pause(500);
    b.shot("terminal-admin");
    say(&mut b, "Terminal", "echo x > three\n");
    until("what the other admin typed", || wrote("three"));
    say(&mut a, "Terminal", "echo x > four\n");
    pause(1000);
    assert!(wrote("four").is_none(), "it is no admin any more");
    // Its next terminal is an ordinary one, for everyone.
    b.with_key(56, 62);
    until("it to close", || a.window("Terminal").is_none().then_some(()));
    a.launch("terminal");
    a.wait_window("Terminal");
    pause(800);
    b.wait_window("Terminal");
    say(&mut b, "Terminal", "echo x > five\n");
    until("what the other PC typed", || wrote("five"));
}

#[test]
fn a_shell_of_a_pc_stays_there() {
    let dir = folder();
    let mut s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    let mut b = Pc::new(&s, "Laptop", (1280, 720));
    a.live();
    b.live();
    a.launch("terminal");
    let (_, r) = a.wait_window("Terminal");
    pause(1000);
    a.click(r.x + r.w - 70.0, r.y + 34.0 + 14.0);
    let own = "Terminal on Desk PC";
    a.wait_window(own);
    pause(1000);
    let file = dir.path().join("said");
    let said = || std::fs::read_to_string(&file).unwrap_or_default();
    a.text(&format!("x=kept; echo [$HOTDESK_TOKEN$HOTDESK_RUN] > {}\n", file.display()));
    until("the shell", || (said() == "[]\n").then_some(()));
    a.shot("shell-here");
    // Elsewhere it is only a placeholder, and it can't be moved.
    b.with_key(125, 106);
    let (_, p) = b.wait_window(own);
    pause(500);
    b.shot("shell-there");
    b.click(p.x + p.w / 2.0, p.y + 34.0 + (p.h - 34.0) / 2.0 + 60.0);
    pause(500);
    b.text("echo stolen\n");
    // It goes on in another space, and when the server has been away.
    a.with_key(125, 106);
    pause(500);
    a.with_key(125, 106);
    a.wait_window(own);
    s.crash();
    until("the freeze", || a.info().frozen);
    s.start();
    a.thawed();
    pause(1500);
    say(&mut a, own, &format!("echo $x > {}\n", file.display()));
    until("the same shell", || (said() == "kept\n").then_some(()));
    say(&mut a, own, "exit\n");
    pause(500);
    a.shot("shell-ended");
    a.with_key(56, 62);
    until("it to close", || a.window(own).is_none().then_some(()));
    assert!(a.window("Terminal").is_some(), "the other one is still open");
}
