//! The overlay that shows how busy everything is, and spaces that follow the screen in front of them.

use std::{path::PathBuf, time::Duration};

use hotdesk_rig::*;
use porthole_ipc::Rect;

fn logs() -> Vec<PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(home(ALEX).join("Performance")).into_iter().flatten().flatten().map(|e| e.path()).collect();
    v.sort();
    v
}

/// Lines of the newest log, each cell by the name of its column.
fn rows() -> Vec<std::collections::HashMap<String, String>> {
    let Some(text) = logs().last().map(|p| std::fs::read_to_string(p).unwrap()) else { return vec![] };
    let mut lines = text.lines().map(|l| l.split(',').map(String::from).collect::<Vec<_>>());
    let head = lines.next().unwrap_or_default();
    lines.map(|l| head.iter().cloned().zip(l).collect()).collect()
}

/// Whether something covers the place where the overlay is at first.
fn shown(p: &mut Pc, bare: &tiny_skia::Pixmap) -> bool {
    let now = p.shot("overlay");
    differ(&now, bare, Rect::new(200.0, 14.0, 100.0, 20.0))
}

#[test]
fn an_admin_sees_how_busy_everything_is() {
    let dir = folder();
    install(Some("#!/bin/sh\ncat \"$HOME/big.bin\" > /dev/null\nexec foot -T Shell sh -c 'while :; do date +%N; sleep 0.02; done'\n"));
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    std::thread::sleep(Duration::from_millis(500));
    let bare = a.shot("bare");
    assert!(logs().is_empty());
    a.launch("performance");
    within("the first lines", 15, || (rows().len() >= 3).then_some(()));
    assert!(shown(&mut a, &bare));
    // It belongs to whoever looks.
    use std::os::unix::fs::MetadataExt;
    assert_eq!(std::fs::metadata(&logs()[0]).unwrap().uid(), std::fs::metadata(home(ALEX)).unwrap().uid());
    let num = |r: &std::collections::HashMap<String, String>, k: &str| r[k].parse::<f64>().unwrap_or_else(|_| panic!("{k} is {:?}", r[k]));
    let last = rows().pop().unwrap();
    for who in ["server", "pc"] {
        assert!(num(&last, &format!("{who}_ram_used_mb")) > 100.0 && num(&last, &format!("{who}_disk_total_gb")) > 1.0);
        assert!((0.0..=100.0).contains(&num(&last, &format!("{who}_cpu_percent"))));
    }
    assert!(num(&last, "to_pc_mb_s") >= 0.0 && num(&last, "fps_of_screen") > 0.0 && num(&last, "screen_hz") == 60.0);

    // Something is sent, by an app of the PC that reads a file in the home folder.
    let big = home(ALEX).join("big.bin");
    std::fs::write(&big, vec![7u8; 60_000_000]).unwrap();
    a.launch("shell");
    within("the file to be sent", 40, || rows().iter().any(|r| r["files_mb_s"].parse::<f64>().is_ok_and(|n| n > 1.0) && r["being_sent"].contains("big.bin")).then_some(()));
    a.wait_window("Shell");
    a.with_key(125, 33);
    within("its frames to be counted", 10, || rows().last().is_some_and(|r| r["window_in_front"] == "Shell" && r["fps_of_app"].parse::<f64>().is_ok_and(|n| n > 10.0)).then_some(()));
    assert!(shown(&mut a, &bare), "also above an app in full screen");
    a.shot("overlay-sending");
    a.with_key(125, 33);

    // Nobody reads a lost connection as the end of it.
    let n = rows().len();
    a.wire.cut.store(true, std::sync::atomic::Ordering::Relaxed);
    std::thread::sleep(Duration::from_secs(4));
    a.wire.cut.store(false, std::sync::atomic::Ordering::Relaxed);
    a.thawed();
    within("figures of the PC again", 15, || {
        let all = rows();
        (all.iter().skip(n).any(|r| r["pc_cpu_percent"].is_empty()) && all.last().is_some_and(|r| !r["pc_cpu_percent"].is_empty())).then_some(())
    });
    assert_eq!(logs().len(), 1);
    within("the overlay again", 5, || shown(&mut a, &bare).then_some(()));

    // Less of it, and then none.
    a.click(12.0 + 470.0 - 24.0 - 8.0 - 24.0, 12.0 + 20.0);
    std::thread::sleep(Duration::from_millis(600));
    a.shot("overlay-less");
    a.click(12.0 + 470.0 - 24.0, 12.0 + 20.0);
    within("it to close", 5, || (!shown(&mut a, &bare)).then_some(()));
    let n = rows().len();
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(rows().len(), n, "nothing is written once it is closed");

    // Not for everyone.
    s.run(&["link", &s.code("Desk PC"), KIM]);
    std::thread::sleep(Duration::from_secs(2));
    a.live();
    a.launch("performance");
    std::thread::sleep(Duration::from_millis(1500));
    assert!(!shown(&mut a, &bare) && logs().len() == 1);
}

#[test]
fn a_space_follows_the_screen_in_front_of_it() {
    let dir = folder();
    let s = Server::new(dir.path());
    let mut small = Pc::new(&s, "Laptop", (1024, 644));
    small.live();
    small.launch("files");
    let (_, before) = small.wait_window("Home");
    small.launch("terminal");
    let (_, t) = small.wait_window("Terminal");
    // Everything there is, by its bar.
    for _ in 0..2 {
        small.click(t.x + 200.0, t.y + 12.0);
    }
    within("the large terminal", 5, || (small.window("Terminal")?.1.w > 1000.0).then_some(()));
    small.leave();
    let mut large = Pc::new(&s, "Desk PC", (1920, 1080));
    large.live();
    // The space of the laptop comes first.
    large.with_key(125, 106);
    large.wait_window("Terminal");
    within("the whole screen", 5, || (large.window("Terminal")?.1 == Rect::new(0.0, 0.0, 1920.0, 1036.0)).then_some(()));
    let (_, now) = large.window("Home").unwrap();
    assert_eq!((now.w, now.h), (before.w, before.h), "it isn't blown up");
    assert!(now.x > before.x && now.y > before.y, "{now:?}");
    std::thread::sleep(Duration::from_millis(700));
    large.shot("space-large");
}
