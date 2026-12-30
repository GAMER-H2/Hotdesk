//! A PC that can't find its server still offers the tools to fix that.

use std::time::Duration;

use hotdesk_rig::*;
use porthole_ipc::Rect;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[test]
fn a_pc_without_a_server_opens_its_recovery_tools() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &[("HOTDESK_SERVER", "127.0.0.1:9")]);
    a.recovery();
    within("the recovery tools", 5, || (a.info().surfaces >= 1).then_some(()));
    pause(1500);
    let first = a.shot("recovery");
    // The window is 760x470 in the middle, and its pages are listed on the left.
    let (x, y) = (260.0, 125.0);
    for (n, name) in ["network", "log", "shell", "power"].iter().enumerate() {
        a.click(x + 60.0, y + 145.0 + 32.0 * n as f32);
        pause(700);
        assert!(differ(&first, &a.shot(&format!("recovery-{name}")), Rect::new(460.0, 260.0, 480.0, 250.0)), "{name} shows something else");
    }
    // The shell of this PC. A button that was clicked before must not get its keys.
    let file = dir.path().join("said");
    a.click(x + 60.0, y + 113.0);
    a.click(x + 270.0, y + 151.0);
    a.click(x + 60.0, y + 145.0 + 64.0);
    pause(500);
    a.text(&format!("echo here > {}\n", file.display()));
    until("the shell", || std::fs::read_to_string(&file).ok().filter(|t| t == "here\n"));
    a.shot("recovery-shell-used");
    a.click(x + 60.0, y + 113.0);
    pause(300);
    // Change, then the right address.
    a.click(x + 705.0, y + 119.0);
    pause(300);
    a.with_key(29, 30);
    let to = a.wire.addr.to_string();
    a.text(&to);
    pause(300);
    a.shot("recovery-address");
    a.text("\n");
    a.live();
    a.shot("recovery-gone");
}
