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

/// One desktop for all, but what is in a window is only for its login, and for whoever can use `sudo`.
#[test]
fn a_window_is_closed_to_other_logins() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    let mut b = Pc::new(&s, "Laptop", (1280, 720));
    a.live();
    b.live();
    s.run(&["link", &s.code("Laptop"), KIM]);
    pause(1500);
    b.live();
    let wrote = |who: &str, f: &str| std::fs::read_to_string(home(who).join(f)).unwrap_or_default();
    a.launch("terminal");
    a.wait_window("Terminal");
    pause(800);
    say(&mut a, "Terminal", "id -un > one; id > Documents/groups\n");
    until("what it wrote", || (wrote(ALEX, "one") == "rig-alex\n").then_some(()));
    assert!(until("its groups", || Some(wrote(ALEX, "Documents/groups")).filter(|g| !g.is_empty())).contains("wheel"));
    b.with_key(125, 106);
    b.wait_window("Terminal");
    pause(500);
    b.shot("terminal-locked");
    say(&mut b, "Terminal", "echo x > two\n");
    pause(1000);
    assert!(wrote(ALEX, "two").is_empty() && wrote(KIM, "two").is_empty(), "it is someone else's");
    // Their own has their own files and rights.
    b.with_key(125, 106);
    b.launch("terminal");
    pause(1500);
    say(&mut b, "Terminal", "id -un > three; cat /home/rig-alex/one > stolen; groups > groups\n");
    until("what the other one wrote", || (wrote(KIM, "three") == "rig-kim\n" && !wrote(KIM, "groups").is_empty()).then_some(()));
    assert!(wrote(KIM, "stolen").is_empty() && !wrote(KIM, "groups").contains("wheel"));
    // Whoever can use `sudo` can get at everything anyway.
    a.with_key(125, 106);
    pause(800);
    a.shot("terminal-of-kim");
    say(&mut a, "Terminal", "id -un > four\n");
    until("what an admin typed", || (wrote(KIM, "four") == "rig-kim\n").then_some(()));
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
