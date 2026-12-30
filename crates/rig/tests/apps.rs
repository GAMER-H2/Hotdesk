//! Ordinary Linux apps: they run on one PC, and take their data along when they move.

use std::{path::Path, process::Command, time::Duration};

use hotdesk_rig::*;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Files of the newest version of the app's data, as the server has it.
fn versions(s: &Server) -> String {
    std::fs::read_to_string(s.dir.join("server/state.json")).unwrap_or_default()
}

#[test]
fn an_app_runs_moves_and_keeps_its_data() {
    let dir = folder();
    let s = Server::new(dir.path());
    println!("\n  {}", s.run(&["import", &package(dir.path())]).trim());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    let mut b = Pc::new(&s, "Laptop", (1024, 640));
    a.live();
    b.live();
    a.launch("shell");
    let (id, r) = a.wait_window("Shell");
    pause(600);
    // Its state folder, the shared files, and nothing of this PC.
    a.click(r.x + 100.0, r.y + 100.0);
    a.text("echo one > data; echo two > Files/Documents/from-app; cmp /app/share/noise /app/share/noise && ls / /app > what; ls /home > homes\n");
    until("the shared file", || std::fs::read_to_string(s.home().join("Documents/from-app")).ok().filter(|t| t == "two\n"));
    pause(1500);
    a.shot("app-here");

    // The other one sees a placeholder, asks for it, and the first one agrees.
    b.with_key(125, 106);
    let (_, p) = b.wait_window("Shell");
    pause(400);
    b.shot("app-placeholder");
    // The button: under the middle of what is below the title bar. This screen shows the space smaller.
    let k = p.w / r.w;
    b.click(p.x + p.w / 2.0, p.y + 34.0 * k + (p.h - 34.0 * k) / 2.0 + 60.0 * k);
    pause(800);
    a.shot("app-asked");
    // "Move it", in the first card at the top right.
    a.click(1280.0 - 360.0 + 60.0, 105.0);
    within("the app over there", 40, || b.window("Shell").filter(|w| w.0 != id));
    until("it to be gone here", || a.info().windows.iter().all(|w| w.0 != id).then_some(()));
    pause(1200);
    let r = b.window("Shell").unwrap().1;
    b.click(r.x + 100.0, r.y + 100.0);
    b.text("cat data starts > Files/Documents/moved\n");
    let moved = until("what it brought", || std::fs::read_to_string(s.home().join("Documents/moved")).ok().filter(|t| !t.is_empty()));
    assert_eq!(moved, "one\nstarted\nstarted\n");
    let what = b.status();
    println!("  chunks fetched, reused, reads that waited: {}", what["chunks"]);
    b.shot("app-moved");

    // It stops while the server is away, and goes on after.
    b.text("while sleep 0.1; do echo x >> ticks; done\n");
    pause(500);
    let ticks = b.dir.join("data/state/test.Shell/ticks");
    let count = |p: &Path| std::fs::read_to_string(p).unwrap_or_default().lines().count();
    assert!(count(&ticks) > 1);
    b.wire.cut.store(true, std::sync::atomic::Ordering::Relaxed);
    within("the freeze", 6, || b.info().frozen);
    pause(200);
    let n = count(&ticks);
    pause(1000);
    assert_eq!(count(&ticks), n, "a frozen app doesn't run");
    b.wire.cut.store(false, std::sync::atomic::Ordering::Relaxed);
    b.thawed();
    until("it to go on", || (count(&ticks) > n).then_some(()));

    // The PC loses power. What was on its disk still reaches the server.
    b.text("\u{3}".trim_matches('\u{3}'));
    pause(1500);
    b.crash();
    let n = count(&ticks);
    let before = versions(&s);
    pause(300);
    b.start(&[]);
    b.live();
    until("the rest of its data", || (versions(&s) != before).then_some(()));
    println!("  {n} lines were on the disk of the PC that lost power");
    b.with_key(125, 106);
    b.launch("shell");
    let (_, r) = b.wait_window("Shell");
    pause(1000);
    b.click(r.x + 100.0, r.y + 100.0);
    b.text("cat ticks | wc -l > Files/Documents/after\n");
    let after = until("the count", || std::fs::read_to_string(s.home().join("Documents/after")).ok().filter(|t| !t.is_empty()));
    assert_eq!(after.trim().parse::<usize>().unwrap(), n);

    // Closing it gives its data back.
    b.text("exit\n");
    until("its end", || b.window("Shell").is_none().then_some(()));
}

/// Real programs open hundreds of files from many threads.
#[test]
fn many_files_can_be_opened_at_once() {
    let dir = folder();
    let s = Server::new(dir.path());
    let p = package(dir.path());
    let run = "#!/bin/sh\nfor t in 1 2 3 4 5 6 7 8; do (i=0; while [ $i -lt 1500 ]; do read x < /app/share/note; read y < /app/bin/begin; i=$((i+1)); done) & done; wait\necho done > $HOME/Files/finished\n";
    std::fs::write(Path::new(&p).join("files/bin/begin"), run).unwrap();
    for i in 0..3000 {
        std::fs::write(Path::new(&p).join(format!("files/share/{i}")), format!("file {i}\n")).unwrap();
    }
    s.run(&["import", &p]);
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("shell");
    within("every file", 60, || std::fs::read(s.home().join("finished")).ok().filter(|t| t == b"done\n"));
    within("the rest of the app", 20, || (a.status()["chunks"][0].as_u64().unwrap() > 3000).then_some(()));
}

/// Programs from before Wayland get an X server of their own.
#[test]
fn an_x11_app_runs() {
    let dir = folder();
    let s = Server::new(dir.path());
    let p = package(dir.path());
    std::fs::write(Path::new(&p).join("files/bin/begin"), "#!/bin/sh\nxmessage -title Old -geometry 300x100 -default okay hello && echo typed > $HOME/Files/typed\n").unwrap();
    let about = std::fs::read_to_string(Path::new(&p).join("hotdesk.json")).unwrap();
    std::fs::write(Path::new(&p).join("hotdesk.json"), about.replace("\"documents\"", "\"documents\", \"x11\"")).unwrap();
    s.run(&["import", &p]);
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("shell");
    let (_, r) = a.wait_window("Old");
    pause(1000);
    a.shot("app-x11");
    a.to(r.x + 150.0, r.y + 80.0);
    a.text("\n");
    until("the key", || std::fs::read(s.home().join("typed")).ok().filter(|t| t == b"typed\n"));
}

#[test]
fn programs_stay_on_the_drive_if_they_may() {
    let dir = folder();
    let s = Server::new(dir.path());
    s.run(&["import", &package(dir.path())]);
    let drive = dir.path().join("drive");
    let env = [("HOTDESK_SESSION", "1"), ("HOTDESK_STORAGE", "keep"), ("HOTDESK_CACHE_GB", "1"), ("HOTDESK_FILL_GB", "0"), ("HOTDESK_PROGRAMS", drive.to_str().unwrap())];
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &env);
    a.live();
    let open = |a: &mut Pc, note: &str| {
        a.launch("shell");
        let (_, r) = a.wait_window("Shell");
        pause(600);
        a.click(r.x + 100.0, r.y + 100.0);
        a.text(&format!("cmp /app/share/noise /app/share/noise; echo my-{note}-secret > data; echo x > Files/Documents/{note}\n"));
        until("the app to have done it", || s.home().join("Documents").join(note).exists().then_some(()));
        a.status()["chunks"][0].as_u64().unwrap()
    };
    let first = open(&mut a, "one");
    assert!(first > 0, "{first} chunks came from the server");
    pause(1500);
    // Everything in memory is gone after logging out.
    a.leave();
    std::fs::remove_dir_all(a.dir.join("data")).unwrap();
    let all = Command::new("grep").args(["-rlE", "my-one-secret|user-dirs"]).arg(&drive).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&all.stdout), "", "nothing of the user is on the drive");
    a.start(&env);
    a.live();
    let again = open(&mut a, "two");
    println!("  chunks from the server: {first}, then {again}");
    assert_eq!(again, 0, "all of it was on the drive");
}
