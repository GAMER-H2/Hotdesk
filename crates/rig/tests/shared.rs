//! The shared desktop, as two people at two PCs see it.

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use hotdesk_rig::*;
use porthole_ipc::{FromTest, Rect};

fn pause(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn show(what: &str, mut v: Vec<f64>) -> f64 {
    v.sort_by(f64::total_cmp);
    let m = v[v.len() / 2];
    println!("\n  {what}: median {m:.1} ms, worst {:.1} ms, of {}", v[v.len() - 1], v.len());
    m
}

#[test]
fn two_pcs_write_in_one_note() {
    let dir = folder();
    let mut s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    let mut b = Pc::new(&s, "Laptop", (1024, 640));
    a.live();
    b.live();
    a.launch("notes");
    let (note, at) = a.wait_window("Untitled");
    pause(400);
    a.text("Hello from here");
    assert!(b.window("Untitled").is_none(), "each PC starts in its own space");

    // Super and an arrow: the next space, which is the one of the other PC.
    let start = Instant::now();
    b.with_key(125, 106);
    let (_, seen) = b.wait_window("Untitled");
    println!("\n  visiting another space: {:?}", start.elapsed());
    assert!(seen.w < at.w, "the whole space is scaled to fit");
    pause(500);
    b.shot("b-visits");
    let old = b.shot("b-visits");
    // Click into the text, and write there too.
    b.click(seen.x + 100.0, seen.y + 200.0);
    b.text(" and there");
    pause(300);
    let new = b.shot("b-writes");
    assert!(differ(&old, &new, Rect::new(seen.x, seen.y + 80.0, seen.w, 60.0)));

    // How long until the other one sees it.
    let mut took = vec![];
    for i in 0..12 {
        // The other one's cursor blinks too, which is rare enough not to matter for a median.
        let old = b.info().frames;
        let start = Instant::now();
        a.text(if i % 2 == 0 { "x" } else { "y" });
        until("the letter over there", || (b.info().frames > old).then_some(()));
        took.push(start.elapsed().as_secs_f64() * 1000.0);
        pause(40);
    }
    assert!(show("a letter typed on one PC, seen on the other", took) < 50.0);

    // Saved under a name, it is a file, and both see its title.
    a.with_key(29, 31);
    let r = at;
    a.click(r.x + r.w - 40.0, r.y + 57.0);
    pause(150);
    a.with_key(29, 30);
    a.shot("a-naming");
    a.text("shared note\n");
    pause(500);
    a.shot("a-named");
    b.wait_window("shared note.txt");
    let file = s.home().join("Documents/shared note.txt");
    let text = until("the file", || std::fs::read_to_string(&file).ok().filter(|t| !t.is_empty()));
    assert!(text.starts_with("Hello from here") && text.ends_with(" and there"), "{text}");

    // One moves the window, both see it there.
    a.to(at.x + 100.0, at.y + 15.0);
    a.button(true);
    a.to(at.x + 160.0, at.y + 75.0);
    a.button(false);
    until("the new place", || a.window("shared").filter(|w| w.1.x == at.x + 60.0));
    until("the new place over there", || b.window("shared").filter(|w| w.1.x > seen.x + 20.0));

    // The server restarts. Everything is where it was, and the text too.
    s.crash();
    within("both to notice", 8, || (a.info().frozen.is_some() && b.info().frozen.is_some()).then_some(()));
    s.start();
    a.live();
    b.live();
    assert_eq!(a.wait_window("shared note.txt").0, note);
    pause(700);
    a.text("!");
    until("the edit after a restart", || std::fs::read_to_string(&file).ok().filter(|t| t.contains('!')));
    a.shot("a-after-restart");
}

#[test]
fn a_slow_network_is_not_felt_and_a_lost_one_freezes() {
    let dir = folder();
    let mut s = Server::new(dir.path());
    let mut a = Pc::new(&s, "Desk PC", (1280, 720));
    a.live();
    a.launch("files");
    let (_, at) = a.wait_window("Home");
    pause(500);
    a.shot("files");

    let drag = |a: &mut Pc| {
        a.act(FromTest::ResetStats);
        let w = a.window("Home").unwrap().1;
        a.to(w.x + 80.0, w.y + 15.0);
        a.button(true);
        for i in 0..60 {
            a.to(w.x + 80.0 + i as f32, w.y + 15.0 + i as f32 / 2.0);
            pause(8);
        }
        a.button(false);
        a.info().input_to_frame.iter().map(|v| *v as f64).collect::<Vec<_>>()
    };
    let near = show("dragging a window, no delay", drag(&mut a));
    a.wire.delay.store(25_000, Ordering::Relaxed);
    pause(300);
    let far = show("dragging a window, 50 ms to the server and back", drag(&mut a));
    assert!(far < near + 8.0, "a drag doesn't wait for the network");
    pause(300);
    // Hover is drawn by the client as well.
    let r = a.window("Home").unwrap().1;
    let mut took = vec![];
    for i in 0..6 {
        a.to(r.x + r.w / 2.0, r.y + r.h - 20.0);
        pause(120);
        let old = a.info().frames;
        let start = Instant::now();
        a.to(r.x + 100.0, r.y + 110.0 + (i % 2) as f32);
        // The pointer moves in the first frame, and the row lights up in the next one or two.
        until("the hover", || (a.info().frames > old + 1).then_some(()));
        took.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    show("hovering a file, 50 ms to the server and back", took);
    a.wire.delay.store(0, Ordering::Relaxed);

    // Shorter than the limit: a sign, no freeze.
    let _ = at;
    a.wire.cut.store(true, Ordering::Relaxed);
    pause(2000);
    assert!(a.info().frozen.is_none());
    a.shot("stalled");
    a.wire.cut.store(false, Ordering::Relaxed);
    pause(1500);
    assert!(a.info().frozen.is_none());

    a.wire.cut.store(true, Ordering::Relaxed);
    let start = Instant::now();
    let why = within("the freeze", 6, || a.info().frozen);
    println!("\n  frozen {:?} after the cut: {why}", start.elapsed());
    pause(2500);
    a.shot("frozen");
    a.wire.cut.store(false, Ordering::Relaxed);
    let start = Instant::now();
    a.thawed();
    println!("  back {:?} after the network", start.elapsed());
    assert!(start.elapsed() < Duration::from_secs(5));

    // The server's machine is there, but its service isn't.
    s.crash();
    within("the freeze", 6, || a.info().frozen);
    pause(1500);
    println!("  with the service down: {}", a.info().frozen.unwrap());
}
