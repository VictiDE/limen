//! The session lock (`ext-session-lock-v1`) and idle notification, against
//! the headless compositor: a session of stub-client windows, layers and a
//! popup, and a lock client inside the test (`client.rs`).
//!
//! Every frame the compositor renders during a test is read back
//! (`Limen::record_lock_frames`), and every frame made while locked is
//! checked for session pixels: the session's colours all have red or green
//! in them (a red window, a yellow popup, a green glass bar, a magenta
//! overlay, the blue-grey background), the lock's are black and blue only.
//!
//! Pictures land in `target/scenarios/lock-*`.

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../support/mod.rs"]
mod support;
// The watchdog's own test, so that this target is shown to be watched too.
#[path = "../scenarios/watchdog.rs"]
mod watchdog;

mod client;

use std::time::Duration;

use client::LockClient;
use harness::{Compositor, assert_pixel};
use limen::{backend::TestInput, render::capture::RgbaImage};

const SIZE: (u32, u32) = (400, 300);
/// The lock's colour: translucent blue (straight alpha), over black.
const LOCK_BLUE: u32 = 0x80_00_00_ff;
const KEY_A: u32 = 30;
const KEY_B: u32 = 48;
const KEY_LEFTMETA: u32 = 125;
const BTN_LEFT: u32 = 0x110;

/// A pixel the session could have drawn: anything with red or green.
fn is_session_pixel(p: &[u8]) -> bool {
    p[0] > 12 || p[1] > 12
}

fn session_pixels(image: &RgbaImage) -> usize {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| is_session_pixel(&p[..]))
        .count()
}

/// Starts a compositor with the session: a red window over the whole
/// output with a yellow popup, a green glass bar on the top layer and a
/// magenta panel on the overlay layer.
fn session(name: &str) -> (Compositor, usize) {
    let mut c = Compositor::start_with(name, |o| {
        o.size = SIZE;
        o.fallback_placement = true;
    });
    c.state.record_lock_frames();
    let client = c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--popup",
        "ffff00",
        "--layer",
        "bar=8000ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x24",
        "--material",
        "rect=0,0,400,24;blur=8",
        "--layer",
        "osd=ff00ff",
        "--layer-layer",
        "overlay",
        "--layer-anchor",
        "bottom",
        "--layer-size",
        "100x30",
    ]);
    c.wait_for_windows(&["red"]);
    c.run_until("the layers and the popup", |c| {
        c.state.scene.layers().filter(|l| l.mapped).count() == 2
            && c.client(client)
                .lines()
                .iter()
                .any(|l| l.starts_with("popup-configure"))
    });
    c.run_for(Duration::from_millis(100));
    c.settle();
    let frame = c.frame();
    assert!(
        session_pixels(&frame) > 1000,
        "the session is not on screen"
    );
    (c, client)
}

/// Locks with surfaces drawn in `argb` and waits for `locked`.
fn lock_and_draw(c: &mut Compositor, argb: u32) -> LockClient {
    let mut lock = LockClient::connect(c);
    lock.lock();
    lock.roundtrip(c).unwrap();
    assert!(c.state.scene.lock.is_locked());
    lock.make_surfaces();
    lock.roundtrip(c).unwrap();
    lock.draw(argb);
    lock.run_until(c, "locked", |s, _| s.locked);
    wait_lock_drawn(c, &mut lock);
    lock
}

/// Waits until a frame shows the lock surfaces' last buffers.
fn wait_lock_drawn(c: &mut Compositor, lock: &mut LockClient) {
    let sizes: Vec<(u32, u32)> = lock.state.surfaces.iter().filter_map(|s| s.drawn).collect();
    lock.run_until(c, "the lock surfaces on screen", |_, c| {
        let drawn: Vec<(u32, u32)> = c
            .state
            .scene
            .lock
            .entries()
            .iter()
            .filter(|e| e.surface.alive())
            .map(|e| {
                let s = limen::scene::tree::surface_size(e.surface.wl_surface());
                (s.w as u32, s.h as u32)
            })
            .collect();
        let done = drawn == sizes && c.state.frame_is_current();
        if !done && std::env::var_os("LOCK_DEBUG").is_some() {
            eprintln!(
                "drawn {drawn:?} want {sizes:?} done {} moving {} stats {:?}",
                c.state.frame_done(),
                c.state.scene.is_moving(),
                c.state.stats
            );
        }
        done
    });
}

/// Every frame rendered while locked shows nothing of the session; the
/// frames from the first locked one to the last locked one are all locked.
/// Returns how many locked frames there were.
fn check_frames(c: &Compositor, name: &str) -> usize {
    let frames = c
        .state
        .session_lock
        .frames
        .as_ref()
        .expect("frames are recorded");
    let mut locked = 0;
    for (i, frame) in frames.iter().enumerate() {
        if !frame.locked {
            continue;
        }
        locked += 1;
        let n = session_pixels(&frame.image);
        if n > 0 {
            let path = c.save(&frame.image, &format!("leak-{i}"));
            panic!(
                "{name}: frame {} (#{i} recorded) was made while locked and has {n} session pixels; saved to {}",
                frame.number,
                path.display()
            );
        }
    }
    locked
}

/// The session under the lock, the lock before its surface has a buffer
/// (black), the lock, and the session after unlocking; every frame in
/// between is checked. `locked` comes only after a locked frame is on
/// screen. Layers, popups and glass do not show through, and the lock
/// surface's own glass sees only black.
#[test]
fn only_lock_surfaces_are_shown_in_every_frame() {
    let (mut c, _) = session("lock-frames");
    c.save(&c.frame(), "1-session");

    let mut lock = LockClient::connect(&mut c);
    lock.with_glass();
    lock.lock();
    lock.roundtrip(&mut c).unwrap();
    assert!(c.state.scene.lock.is_locked());
    assert!(c.state.scene.visible_surfaces().is_empty());
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    {
        let frames = c.state.session_lock.frames.as_ref().unwrap();
        let first_locked = frames
            .iter()
            .position(|f| f.locked)
            .expect("a locked frame before `locked`");
        assert!(
            frames[first_locked..].iter().all(|f| f.locked),
            "an unlocked frame after a locked one"
        );
        assert!(
            !frames[first_locked].confirmed,
            "confirmed before a locked frame was shown"
        );
    }
    c.settle();
    let black = c.frame();
    c.save(&black, "2-locked-no-surface");
    assert!(
        black
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 0, 0]),
        "the lock without a surface is not black"
    );

    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    assert_eq!(
        lock.state.surfaces[0].configure.map(|(_, w, h)| (w, h)),
        Some(SIZE),
        "the lock surface is not configured to the output's size"
    );
    lock.draw(LOCK_BLUE);
    wait_lock_drawn(&mut c, &mut lock);
    let shown = c.frame();
    c.save(&shown, "3-lock");
    // Translucent blue over black (blended in linear light: 50 % of full
    // blue is sRGB 188), glass under it blurring only black.
    assert_pixel(&shown, 200, 150, [0, 0, 188], 3);
    assert_pixel(&shown, 2, 2, [0, 0, 188], 3);
    assert_eq!(session_pixels(&shown), 0);
    // Hit testing sees the lock surface only.
    let under = c
        .state
        .scene
        .surface_under((200.0, 10.0).into())
        .map(|(s, _)| s.owner);
    assert_eq!(under, Some(limen::scene::Owner::Lock));

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    assert!(!c.state.scene.lock.is_locked());
    c.settle();
    let after = c.frame();
    c.save(&after, "4-unlocked");
    assert_pixel(&after, 200, 150, [255, 0, 0], 2);
    assert_pixel(&after, 200, 290, [255, 0, 255], 2);

    let locked = check_frames(&c, "only_lock_surfaces");
    assert!(locked >= 2, "only {locked} locked frames");
    let frames = c.state.session_lock.frames.as_ref().unwrap();
    assert!(!frames.last().unwrap().locked);
}

/// While locked, keys and the pointer reach only the lock surface: not the
/// focused window, not the window manager's bindings, not the pointer
/// position the window manager hears. The window manager is told
/// `session_locked` and `session_unlocked`; focus and bindings come back.
#[test]
fn input_goes_only_to_the_lock() {
    use limen_protocols::window_management::client::limen_seat_v1;
    use support::wm::{Tag, WmKeyBinding};

    let mut c = Compositor::start_with("lock-input", |o| o.size = SIZE);
    c.state.record_lock_frames();
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("red") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            let object =
                wm.seats[0]
                    .object
                    .get_key_binding(0x61, limen_seat_v1::Modifiers::Mod4, qh, Tag);
            object.enable();
            wm.seats[0]
                .object
                .set_pointer_tracking(limen_seat_v1::PointerTracking::Windows);
            wm.key_bindings.push(WmKeyBinding {
                object,
                pressed: 0,
                released: 0,
            });
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.run_until("keyboard-enter red", |c| {
        c.client(client).has_line("keyboard-enter red")
    });
    c.state.pointer_to(100.0, 100.0);
    c.run_until("the window under the pointer reported", |c| {
        !c.wm(wm).state.seats[0].pointer_windows.is_empty()
    });
    let pointer_windows_before = c.wm(wm).state.seats[0].pointer_windows.len();

    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.run_until("keyboard-leave red", |c| {
        c.client(client).has_line("keyboard-leave red")
    });
    c.run_until("the window manager hears the lock", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "SessionLocked")
    });
    let lines_at_lock = c.client(client).lines().len();
    let position_at_lock = c.wm(wm).state.pointer_position;

    // A key, the window manager's binding, the pointer.
    c.state.tap(KEY_B);
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    c.state.pointer_to(300.0, 200.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    lock.run_until(&mut c, "the keys at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_A} released"))
            && s.pointer.iter().any(|l| l == &format!("button {BTN_LEFT}"))
    });
    lock.roundtrip(&mut c).unwrap();
    assert!(lock.state.keyboard.contains(&"enter".to_string()));
    assert!(
        lock.state
            .keyboard
            .contains(&format!("key {KEY_B} pressed"))
    );
    assert!(lock.state.pointer.contains(&"enter".to_string()));
    c.run_for(Duration::from_millis(100));
    let late: Vec<String> = c.client(client).lines()[lines_at_lock..].to_vec();
    assert!(
        late.iter().all(|l| !l.starts_with("key ")),
        "keys reached the window while locked: {late:?}"
    );
    assert_eq!(
        c.wm(wm).state.key_bindings[0].pressed,
        0,
        "a binding triggered while locked"
    );
    assert_eq!(
        c.wm(wm).state.pointer_position,
        position_at_lock,
        "the window manager heard the pointer while locked"
    );
    assert_eq!(
        c.wm(wm).state.seats[0].pointer_windows.len(),
        pointer_windows_before,
        "the window manager heard which window is under the pointer while locked"
    );

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.run_until("focus back on the window", |c| {
        c.client(client)
            .lines()
            .iter()
            .filter(|l| *l == "keyboard-enter red")
            .count()
            == 2
    });
    c.run_until("the window manager hears the unlock", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "SessionUnlocked")
    });
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    c.run_until("the binding after the unlock", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 1
    });
    check_frames(&c, "input");
}

/// The lock client dies without unlocking: the session stays locked and
/// black, input goes nowhere; a new lock client takes over, is told
/// `locked`, and can unlock.
#[test]
fn lock_client_dying_keeps_the_session_locked() {
    let (mut c, client) = session("lock-dies");
    let lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.save(&c.frame(), "1-lock");
    lock.die();
    c.run_until("the lock client gone", |c| {
        !c.state.session_lock.client_alive() && c.state.frame_is_current()
    });
    c.settle();
    assert!(
        c.state.scene.lock.is_locked(),
        "the session was unlocked by the client dying"
    );
    let frame = c.frame();
    c.save(&frame, "2-abandoned");
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 0, 0]),
        "the abandoned lock is not black"
    );
    let lines = c.client(client).lines().len();
    c.state.tap(KEY_B);
    c.run_for(Duration::from_millis(100));
    assert!(
        c.client(client).lines()[lines..]
            .iter()
            .all(|l| !l.starts_with("key ")),
        "a key reached the window while the abandoned lock held"
    );

    let mut second = lock_and_draw(&mut c, 0xff_00_00_c0);
    assert_eq!(c.state.session_lock.takeovers, 1);
    let frame = c.frame();
    c.save(&frame, "3-taken-over");
    assert_pixel(&frame, 200, 150, [0, 0, 0xc0], 2);
    second.unlock();
    second.roundtrip(&mut c).unwrap();
    c.settle();
    assert!(!c.state.scene.lock.is_locked());
    assert_pixel(&c.frame(), 200, 150, [255, 0, 0], 2);
    check_frames(&c, "dies");
}

/// A second lock while one holds the session is refused (`finished`); its
/// unlock is a protocol error and unlocks nothing. An unlock before
/// `locked` is an error too, and the session stays locked.
#[test]
fn only_the_holding_lock_can_unlock() {
    let (mut c, _) = session("lock-second");
    let mut first = lock_and_draw(&mut c, LOCK_BLUE);

    let mut intruder = LockClient::connect(&mut c);
    intruder.lock();
    intruder.roundtrip(&mut c).unwrap();
    assert!(intruder.state.finished, "a second lock was not refused");
    intruder.make_surfaces();
    intruder.roundtrip(&mut c).unwrap();
    assert!(
        intruder
            .state
            .surfaces
            .iter()
            .all(|s| s.configure.is_none()),
        "the refused lock's surface was configured"
    );
    intruder.unlock();
    assert!(
        intruder.roundtrip(&mut c).is_err(),
        "the refused lock's unlock was accepted"
    );
    c.settle();
    assert!(c.state.scene.lock.is_locked());
    assert_pixel(&c.frame(), 200, 150, [0, 0, 188], 3);

    first.unlock();
    first.roundtrip(&mut c).unwrap();
    c.settle();

    // Lock and unlock in one go, before `locked`.
    let mut hasty = LockClient::connect(&mut c);
    hasty.lock();
    hasty.unlock();
    assert!(
        hasty.roundtrip(&mut c).is_err(),
        "an unlock before `locked` was accepted"
    );
    c.settle();
    assert!(
        c.state.scene.lock.is_locked(),
        "an unlock before `locked` unlocked"
    );
    let mut rescue = lock_and_draw(&mut c, LOCK_BLUE);
    rescue.unlock();
    rescue.roundtrip(&mut c).unwrap();
    c.settle();
    assert!(!c.state.scene.lock.is_locked());
    check_frames(&c, "second");
}

/// The output is unplugged while locked, and a bigger one is plugged in:
/// the lock client replaces its lock surface; until the new one has a
/// buffer the output is black, then it is shown at the new size.
#[test]
fn output_unplugged_and_plugged_while_locked() {
    let (mut c, _) = session("lock-hotplug");
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    let old = lock.state.outputs[0].0;

    c.state.headless_unplug();
    lock.run_until(&mut c, "the output removed", |s, _| {
        s.removed.contains(&old)
    });
    lock.forget_removed_outputs();
    lock.roundtrip(&mut c).unwrap();
    assert!(c.state.scene.lock.is_locked());

    c.state.headless_plug((480, 320));
    lock.run_until(&mut c, "a new output", |s, _| s.outputs.len() == 1);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "1-replugged-black");
    assert_eq!((frame.width, frame.height), (480, 320));
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 0, 0]),
        "the new output is not black before its lock surface"
    );

    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    assert_eq!(
        lock.state.surfaces[0].configure.map(|(_, w, h)| (w, h)),
        Some((480, 320))
    );
    lock.draw(LOCK_BLUE);
    wait_lock_drawn(&mut c, &mut lock);
    let frame = c.frame();
    c.save(&frame, "2-replugged-lock");
    assert_pixel(&frame, 470, 310, [0, 0, 188], 3);

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    c.save(&c.frame(), "3-unlocked");
    assert!(session_pixels(&c.frame()) > 1000);
    check_frames(&c, "hotplug");
}

/// A lock asked for while no output is plugged in is confirmed at once;
/// the first frame after plugging one in is black.
#[test]
fn lock_without_outputs_is_confirmed_at_once() {
    let (mut c, _) = session("lock-unplugged");
    c.state.headless_unplug();
    let rendered = c.state.stats.rendered;
    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    assert_eq!(
        c.state.stats.rendered, rendered,
        "a frame was made with no output"
    );
    c.state.headless_plug(SIZE);
    c.settle();
    let frames = c.state.session_lock.frames.as_ref().unwrap();
    let first = frames.iter().find(|f| f.number > 0 && f.locked).unwrap();
    assert_eq!(session_pixels(&first.image), 0);
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_BLUE);
    wait_lock_drawn(&mut c, &mut lock);
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    check_frames(&c, "unplugged");
}

/// `ext-idle-notify`: idle after the timeout without input, resumed on a
/// key. An inhibitor counts only while its surface is drawn: a lock surface
/// holds idleness off while locked, not after the unlock.
#[test]
fn idle_notification_and_inhibitors() {
    let (mut c, _) = session("lock-idle");
    let mut lock = LockClient::connect(&mut c);
    lock.idle_notification(200);
    lock.roundtrip(&mut c).unwrap();
    lock.run_until(&mut c, "idled", |s, _| s.idle.iter().any(|l| l == "idled"));
    c.state.tap(KEY_B);
    lock.run_until(&mut c, "resumed", |s, _| {
        s.idle.iter().any(|l| l == "resumed")
    });

    lock.lock();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_BLUE);
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    wait_lock_drawn(&mut c, &mut lock);
    let _inhibitor = lock.inhibit_idle();
    lock.roundtrip(&mut c).unwrap();
    assert!(c.state.idle_inhibited());
    c.state.tap(KEY_B);
    let idled = lock.state.idle.len();
    c.run_for(Duration::from_millis(500));
    lock.roundtrip(&mut c).unwrap();
    assert_eq!(
        lock.state.idle.len(),
        idled,
        "idle while a drawn surface inhibits it"
    );

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    assert!(
        !c.state.idle_inhibited(),
        "an inhibitor on a surface no longer drawn counts"
    );
    lock.run_until(&mut c, "idled again", |s, _| {
        s.idle.iter().filter(|l| *l == "idled").count() == 2
    });
}

/// Keys typed after the lock began but before its surface has a buffer
/// (the lock program is still drawing its first frame) reach the lock
/// surface once it has one, in order; a key held since before the lock is
/// not among them, nor its release.
#[test]
fn keys_typed_before_the_lock_surface_shows_reach_it() {
    let (mut c, _client) = session("lock-early-keys");
    // Held since before the lock.
    c.state.key(KEY_LEFTMETA, true);
    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.roundtrip(&mut c).unwrap();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.run_until(&mut c, "the lock surface's configure", |s, _| {
        s.surfaces.iter().all(|s| s.configure.is_some())
    });
    // Typed before the lock surface has a buffer.
    c.state.key(KEY_LEFTMETA, false);
    c.state.tap(KEY_A);
    c.state.tap(KEY_B);
    lock.roundtrip(&mut c).unwrap();
    assert!(lock.state.keyboard.is_empty(), "{:?}", lock.state.keyboard);
    lock.draw(LOCK_BLUE);
    lock.run_until(&mut c, "the keys at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_B} released"))
    });
    let keys: Vec<&String> = lock
        .state
        .keyboard
        .iter()
        .filter(|l| l.starts_with("key "))
        .collect();
    assert_eq!(
        keys,
        [
            &format!("key {KEY_A} pressed"),
            &format!("key {KEY_A} released"),
            &format!("key {KEY_B} pressed"),
            &format!("key {KEY_B} released"),
        ],
        "{:?}",
        lock.state.keyboard
    );
}
