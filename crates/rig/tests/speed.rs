//! How fast files of a game come over a Wi-Fi. This says nothing about right or wrong, so it only runs when asked for.

use std::{process::Command, sync::atomic::Ordering, time::Duration};

use hotdesk_rig::*;

fn read(p: impl AsRef<std::path::Path>) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

#[test]
#[ignore]
fn files_of_a_game_come_fast() {
    install(Some(include_str!("speed.py")));
    let dir = folder();
    let s = Server::new(dir.path());
    let g = s.home().join("Games");
    let sh = format!(
        "mkdir -p {g} && cd {g} && head -c 120000000 /dev/urandom > big1 && head -c 520000000 /dev/urandom > big2 && head -c 750000000 /dev/urandom > big3 && mkdir small && cp -r /usr/lib/python3*/{{asyncio,email,encodings,json,importlib,unittest,xml,http,logging,multiprocessing,concurrent,ctypes,curses,dbm}} small/ && mkdir libs && \
         for f in $(find /usr/lib -maxdepth 1 -type f -name '*.so.*' -size +1M -size -8M | sort | head -20); do cp $f libs/; done; find . -exec touch -d '1 day ago' {{}} +; sleep 0; chown -R rig-alex: {h}",
        g = g.display(),
        h = s.home().display()
    );
    assert!(Command::new("bash").args(["-c", &sh]).status().unwrap().success());
    // Files that were just changed are no games yet.
    std::thread::sleep(Duration::from_secs(41));
    let drive = dir.path().join("drive");
    let env = [("HOTDESK_SESSION", "1"), ("HOTDESK_STORAGE", "keep"), ("HOTDESK_CACHE_GB", "3"), ("HOTDESK_PROGRAMS", drive.to_str().unwrap())];
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &env);
    a.live();
    // Programs first, so that only the files count.
    a.launch("shell");
    within("the programs", 30, || s.home().join("ready").exists().then_some(()));
    std::thread::sleep(Duration::from_secs(1));
    a.wire.delay.store(1500, Ordering::Relaxed);
    a.wire.wifi.store(true, Ordering::Relaxed);
    std::fs::write(s.home().join("go"), "").unwrap();
    let sent = || a.wire.bytes.load(Ordering::Relaxed);
    within("the first part", 200, || s.home().join("holds").exists().then_some(()));
    std::thread::sleep(Duration::from_secs(5));
    let n = sent();
    std::thread::sleep(Duration::from_secs(4));
    println!("  the rest of a file that is open     {:6.1} MB/s", (sent() - n) as f64 / 4e6);
    within("the first time", 60, || s.home().join("end").exists().then_some(()));
    print!("{}", read(s.home().join("said")));
    std::fs::remove_file(s.home().join("end")).unwrap();
    within("the app to end", 20, || s.home().join("bye").exists().then_some(()));
    std::thread::sleep(Duration::from_secs(1));
    a.launch("shell");
    within("the second time", 100, || s.home().join("end").exists().then_some(()));
    print!("when it is started again:\n{}", read(s.home().join("said")));
}
