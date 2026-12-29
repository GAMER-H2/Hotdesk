//! A terminal starts slower than other apps of the server, because of its shell. PCs can ask for it before it is there.

use hotdesk_rig::*;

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
            (r.y as u32 + 38..r.y as u32 + 58).any(|y| (r.x as u32 + 8..r.x as u32 + 160).any(|x| bright(x, y))).then_some(())
        });
        // Alt + F4
        a.with_key(56, 62);
        until("it to close", || a.window("Terminal").is_none().then_some(()));
    }
}
