//! Ordinary Linux apps: they run on one PC, with the programs and the home folder of the server.

use std::{os::unix::fs::MetadataExt, path::Path, process::Command, sync::atomic::Ordering, time::Duration};

use hotdesk_rig::*;

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

/// The button of a placeholder: under the middle of what is below the title bar, on a screen `k` times the size.
fn take(b: &mut Pc, k: f32) {
    let (_, p) = b.wait_window("Shell");
    pause(400);
    b.click(p.x + p.w / 2.0, p.y + 34.0 * k + (p.h - 34.0 * k) / 2.0 + 60.0 * k);
}

#[test]
fn an_app_runs_moves_and_writes_at_home() {
    install(None);
    let dir = folder();
    let mut s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    let mut b = Pc::new(&s, "Laptop", (1024, 640));
    a.live();
    b.live();
    a.launch("shell");
    let (id, r) = a.wait_window("Shell");
    pause(600);
    a.click(r.x + 100.0, r.y + 100.0);
    a.text("id -un > Documents/who; cmp /opt/rig/noise /opt/rig/noise && ls / /etc > what; echo $HOME > where; mount > mounts\n");
    until("the files", || (!read(s.home().join("mounts")).is_empty()).then_some(()));
    let who = s.home().join("Documents/who");
    assert_eq!((read(&who).as_str(), read(s.home().join("where")).as_str()), ("rig-alex\n", "/home/rig-alex\n"));
    assert_eq!(who.metadata().unwrap().uid(), s.home().metadata().unwrap().uid(), "it belongs to the login");
    // Both sides see what the other one does.
    std::fs::write(s.home().join("Documents/from-server"), "one\n").unwrap();
    a.text("cat Documents/from-server > got\n");
    until("the file of the server", || (read(s.home().join("got")) == "one\n").then_some(()));
    std::fs::write(s.home().join("Documents/from-server"), "two\n").unwrap();
    pause(1200);
    a.text("cat Documents/from-server > got\n");
    until("its new contents", || (read(s.home().join("got")) == "two\n").then_some(()));
    a.shot("app-here");

    // The other one sees a placeholder, asks for it, and the first one agrees.
    b.with_key(125, 106);
    let (_, p) = b.wait_window("Shell");
    b.shot("app-placeholder");
    let k = p.w / r.w;
    take(&mut b, k);
    pause(800);
    a.shot("app-asked");
    // "Move it", in the first card at the top right.
    a.click(1280.0 - 360.0 + 60.0, 105.0);
    within("the app over there", 40, || b.window("Shell").filter(|w| w.0 != id));
    until("it to be gone here", || a.info().windows.iter().all(|w| w.0 != id).then_some(()));
    pause(1200);
    let r = b.window("Shell").unwrap().1;
    b.click(r.x + 100.0, r.y + 100.0);
    b.text("cat got starts > moved\n");
    until("what it finds there", || (read(s.home().join("moved")) == "two\nstarted\nstarted\n").then_some(()));
    println!("  chunks fetched, reused, reads that waited: {}", b.status()["chunks"]);

    // It stops while the server is away, and goes on after.
    b.text("while sleep 0.1; do echo x; done >> ticks\n");
    let ticks = s.home().join("ticks");
    let count = || read(&ticks).lines().count();
    until("the first ones", || (count() > 1).then_some(()));
    b.wire.cut.store(true, Ordering::Relaxed);
    within("the freeze", 6, || b.info().frozen);
    b.wire.cut.store(false, Ordering::Relaxed);
    b.thawed();
    let n = count();
    until("it to go on", || (count() > n + 5).then_some(()));
    // With the file open all the time.
    s.crash();
    within("the freeze", 6, || b.info().frozen);
    s.start();
    b.thawed();
    let n = count();
    until("it to go on after a restart of the server", || (count() > n + 5).then_some(()));
    assert!(read(&ticks).lines().all(|l| l == "x"), "nothing was damaged");

    // The PC loses power, and another one takes over.
    b.crash();
    let n = count();
    until("the server to notice", || s.run(&["status"]).lines().any(|l| l.contains("Laptop") && l.contains("offline")).then_some(()));
    let old = a.wait_window("Shell").0;
    a.shot("app-lost");
    take(&mut a, 1.0);
    until("it to be taken over", || a.window("Shell").filter(|w| w.0 != old));
    pause(1000);
    let r = a.window("Shell").unwrap().1;
    a.click(r.x + 100.0, r.y + 100.0);
    a.text("cat ticks | wc -l > after\n");
    let after = until("the count", || Some(read(s.home().join("after"))).filter(|t| !t.is_empty()));
    assert_eq!(after.trim().parse::<usize>().unwrap(), n);
    a.text("exit\n");
    until("its end", || a.window("Shell").is_none().then_some(()));
    b.start(&[]);
    b.live();
}

/// What programs do with files, done by one that checks the results.
#[test]
fn the_home_folder_is_an_ordinary_one() {
    install(Some(include_str!("files.py")));
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("shell");
    let said = within("the end of the checks", 60, || Some(read(s.home().join("result"))).filter(|t| t.ends_with(".\n")));
    println!("{said}");
    assert!(said.ends_with("all good.\n"));
    assert_eq!(std::fs::read(s.home().join("work/big")).unwrap().len(), 20_000_000);
}

/// Real programs open hundreds of files from many threads.
#[test]
fn many_files_can_be_opened_at_once() {
    let run = "#!/bin/sh\nfor t in 1 2 3 4 5 6 7 8; do (i=0; while [ $i -lt 1500 ]; do read x < /opt/rig/note; read y < /opt/rig/many/$i; i=$((i+1)); done) & done; wait\necho done > finished\n";
    install(Some(run));
    std::fs::create_dir_all("/opt/rig/many").unwrap();
    for i in 0..1500 {
        std::fs::write(format!("/opt/rig/many/{i}"), format!("file {i}\n")).unwrap();
    }
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("shell");
    within("every file", 60, || (read(s.home().join("finished")) == "done\n").then_some(()));
}

/// Steam goes on without a window when its own is closed, and shows it again when it is started once more.
#[test]
fn an_app_without_a_window_is_started_again_where_it_is() {
    install(Some("#!/bin/sh\necho \"$1\" >> asked\n[ -e /tmp/here ] && exec foot -T Second sh\ntouch /tmp/here\nfoot -T First sh\nsleep 100\n"));
    let entry = |id: &str, name: &str, what: &str| {
        let text = format!("[Desktop Entry]\nType=Application\nName={name}\nExec=/opt/rig/begin {what}\n");
        std::fs::write(format!("/usr/local/share/applications/{id}.desktop"), text).unwrap();
    };
    entry("rig", "Shell", "%U");
    entry("rig-game", "Race", "rig://game/it's");
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    let asked = || read(s.home().join("asked"));
    a.launch("shell");
    let (_, r) = a.wait_window("First");
    pause(600);
    a.click(r.x + 100.0, r.y + 100.0);
    a.text("exit\n");
    until("the window to go", || a.window("First").is_none().then_some(()));
    pause(300);
    a.launch("shell");
    let (_, r) = a.wait_window("Second");
    assert_eq!(asked(), "\n\n");
    pause(600);
    a.click(r.x + 100.0, r.y + 100.0);
    a.text("exit\n");
    until("that window to go", || a.window("Second").is_none().then_some(()));
    // What stands for something in the app opens there, too.
    a.launch("race");
    a.wait_window("Second");
    assert_eq!(asked(), "\n\nrig://game/it's\n");
    std::fs::remove_file("/usr/local/share/applications/rig-game.desktop").unwrap();
}

/// Programs from before Wayland get an X server of their own.
#[test]
fn an_x11_app_runs() {
    install(Some("#!/bin/sh\nxmessage -title Old -geometry 300x100 -default okay hello && echo typed > typed\n"));
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("shell");
    let (_, r) = a.wait_window("Old");
    pause(1000);
    a.shot("app-x11");
    a.to(r.x + 150.0, r.y + 80.0);
    a.text("\n");
    until("the key", || (read(s.home().join("typed")) == "typed\n").then_some(()));
}

#[test]
fn programs_stay_on_the_drive_if_they_may() {
    install(None);
    let dir = folder();
    let s = Server::new(dir.path());
    let drive = dir.path().join("drive");
    let env = [("HOTDESK_SESSION", "1"), ("HOTDESK_STORAGE", "keep"), ("HOTDESK_CACHE_GB", "1"), ("HOTDESK_PROGRAMS", drive.to_str().unwrap())];
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &env);
    a.live();
    let open = |a: &mut Pc, note: &str| {
        a.launch("shell");
        let (_, r) = a.wait_window("Shell");
        pause(600);
        a.click(r.x + 100.0, r.y + 100.0);
        a.text(&format!("cmp /opt/rig/noise /opt/rig/noise; echo my-{note}-secret > data; cp data .cache/data; echo x > {note}\n"));
        until("the app to have done it", || s.home().join(note).exists().then_some(()));
        a.status()["chunks"][0].as_u64().unwrap()
    };
    let first = open(&mut a, "one");
    assert!(first > 0, "{first} chunks came from the server");
    pause(1500);
    // Everything in memory is gone after logging out.
    a.leave();
    assert!(!read("/proc/mounts").contains(a.dir.to_str().unwrap()), "nothing of the server is left in there");
    std::fs::remove_dir_all(a.dir.join("data")).unwrap();
    let all = Command::new("grep").args(["-rl", "my-one-secret"]).arg(&drive).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&all.stdout), "", "nothing of the user is on the drive");
    a.start(&env);
    a.live();
    let again = open(&mut a, "two");
    println!("  chunks from the server: {first}, then {again}");
    assert_eq!(again, 0, "all of it was on the drive");
}

/// Those in the home folder, unlike anything else in there.
#[test]
fn games_stay_on_the_drive_if_they_may() {
    install(None);
    let dir = folder();
    let s = Server::new(dir.path());
    let (game, letter) = (s.home().join("Games/big"), s.home().join("Documents/big"));
    let script = format!(
        "for f in {} {}; do mkdir -p $(dirname $f); (echo start-$(basename $(dirname $f)); head -c 3000000 /dev/zero | tr '\\0' x) > $f; done; (head -c 9000000 /dev/zero; echo the-far-end) > {}; chown -R rig-alex: {}",
        game.display(),
        letter.display(),
        s.home().join("Games/far").display(),
        s.home().display()
    );
    assert!(Command::new("sh").args(["-c", &script]).status().unwrap().success());
    let drive = dir.path().join("drive");
    let env = [("HOTDESK_SESSION", "1"), ("HOTDESK_STORAGE", "keep"), ("HOTDESK_CACHE_GB", "1"), ("HOTDESK_PROGRAMS", drive.to_str().unwrap())];
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &env);
    a.live();
    // What changed just now isn't kept.
    pause(42_000);
    let has = |what: &str| {
        let o = Command::new("grep").args(["-rl", what]).arg(&drive).output().unwrap();
        String::from_utf8(o.stdout).unwrap().lines().map(String::from).collect::<Vec<_>>()
    };
    let shell = |a: &mut Pc| {
        a.launch("shell");
        let (_, r) = a.wait_window("Shell");
        pause(600);
        a.click(r.x + 100.0, r.y + 100.0);
    };
    let done = |note: &str| until("the app to have done it", || Some(read(s.home().join(note))).filter(|t| t.ends_with('\n')));
    shell(&mut a);
    a.text("cat Games/big Documents/big | wc -c > one\n");
    assert_eq!(done("one").trim(), "6000028");
    let copy = until("the game on the drive", || has("start-Games").pop());
    assert_eq!(has("start-Documents").len(), 0, "a letter isn't a game");
    // What an app has open for a while is fetched to its end, though it has only read the start.
    assert_eq!(has("the-far-end").len(), 0);
    std::fs::write(s.home().join("hold.py"), "import time\nf = open('Games/far', 'rb')\nf.read(9)\ntime.sleep(30)\n").unwrap();
    a.text("python3 hold.py\n");
    within("the rest of the file", 15, || has("the-far-end").pop());
    pause(1500);
    a.leave();

    // Were this what the app sees next time, it would be from the drive.
    let f = std::fs::File::options().write(true).open(&copy).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&f, b"drive", 0).unwrap();
    a.start(&env);
    a.live();
    shell(&mut a);
    let again = "import os, time\n\
        f = os.open('Games/big', os.O_RDONLY)\n\
        def say(to): b = os.pread(f, 11, 0).decode(); open(to, 'w').write(b + '\\n')\n\
        say('two')\n\
        while not os.path.exists('now'): time.sleep(0.1)\n\
        time.sleep(1.5); os.fstat(f); say('three')\n";
    std::fs::write(s.home().join("again.py"), again).unwrap();
    a.text("python3 again.py\n");
    assert_eq!(done("two").trim(), "drive-Games");
    // Not even an app that has it open gets the old one, once it was changed.
    let f = std::fs::File::options().write(true).open(&game).unwrap();
    std::os::unix::fs::FileExt::write_all_at(&f, b"fresh", 0).unwrap();
    std::fs::write(s.home().join("now"), "").unwrap();
    assert_eq!(done("three").trim(), "fresh-Games");
    a.leave();
}

/// `hotdesk run` in a terminal of the server.
#[test]
fn a_terminal_opens_programs_on_its_pc() {
    install(None);
    let dir = folder();
    let s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("terminal");
    let (_, r) = a.wait_window("Terminal");
    pause(1000);
    a.click(r.x + r.w / 2.0, r.y + r.h * 0.8);
    // Too long for this keyboard.
    std::fs::write(s.home().join("go"), format!("cd Documents\n{} foot -T \"From here\" sh -c 'pwd > ran; sleep 2'\n", s.on_pc())).unwrap();
    a.text("sh go\n");
    a.wait_window("From here");
    assert_eq!(read(s.home().join("Documents/ran")), "/home/rig-alex/Documents\n");
    until("its end", || a.window("From here").is_none().then_some(()));
}
