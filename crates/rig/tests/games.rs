//! Much is remembered of the files of a game, so that it loads fast. None of it may ever be wrong.

use std::{path::Path, process::Command, time::Duration};

use hotdesk_rig::*;

fn read(p: impl AsRef<Path>) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

#[test]
fn what_is_remembered_of_a_game_is_right() {
    install(Some(include_str!("games.py")));
    let dir = folder();
    let mut s = Server::new(dir.path());
    let home = s.home();
    let own = |p: &Path| assert!(Command::new("chown").args(["-R", "rig-alex:"]).arg(p).status().unwrap().success());
    let pack = home.join("Games/pack");
    std::fs::create_dir_all(pack.join("sub")).unwrap();
    for i in 0..300 {
        std::fs::write(pack.join(format!("f{i:03}")), format!("file {i}\n").repeat(i % 50 + 1)).unwrap();
    }
    std::fs::write(pack.join("sub/deep"), "deep\n").unwrap();
    std::fs::write(home.join("Games/big"), (0..500_000u32).flat_map(|i| i.to_le_bytes()).collect::<Vec<_>>()).unwrap();
    std::fs::write(home.join("Games/still"), "still".repeat(1_000_000)).unwrap();
    own(&home);
    // It only counts as a game if nobody has changed it lately.
    std::thread::sleep(Duration::from_secs(41));
    let drive = dir.path().join("drive");
    let env = [("HOTDESK_SESSION", "1"), ("HOTDESK_STORAGE", "keep"), ("HOTDESK_CACHE_GB", "1"), ("HOTDESK_PROGRAMS", drive.to_str().unwrap())];
    let mut a = Pc::with(&s, "Desk PC", (1280, 720), &env);
    a.live();
    a.launch("shell");
    let result = home.join("result");
    let wait = |name: &str| {
        within(name, 60, || {
            assert!(!read(&result).ends_with("failed.\n"), "{}", read(&result));
            home.join(name).exists().then_some(())
        })
    };
    wait("edit");
    std::fs::write(pack.join("f032"), "edited on the server").unwrap();
    std::fs::write(pack.join("x"), "replaced on the server").unwrap();
    std::fs::rename(pack.join("x"), pack.join("f033")).unwrap();
    std::fs::remove_file(pack.join("f034")).unwrap();
    std::fs::write(pack.join("fresh"), "fresh").unwrap();
    own(&pack);
    std::fs::write(home.join("edited"), "").unwrap();
    wait("restart");
    s.crash();
    within("the freeze", 6, || a.info().frozen);
    s.start();
    a.thawed();
    std::fs::write(home.join("restarted"), "").unwrap();
    let said = within("the end of the checks", 60, || Some(read(&result)).filter(|t| t.ends_with("good.\n") || t.ends_with("failed.\n")));
    print!("{said}");
    assert!(said.ends_with("all good.\n"));
    assert_eq!(read(pack.join("f022")), "FI");
    assert!(std::fs::read(home.join("Games/big")).unwrap()[1_000_000..].starts_with(b"patched"));
}
