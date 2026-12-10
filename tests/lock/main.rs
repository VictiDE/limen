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
    let mut c = Compositor::start_launched(name, |o| {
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

/// `record-frames` keeps at most its budget of pictures not yet taken: a
/// frame past it is counted, not kept (a test that never took its frames
/// had limen keep every frame of the rest of its run, 17 GiB); taking them
/// makes room again and recording goes on; `record-frames off` ends it.
#[test]
fn recorded_frames_stay_within_their_budget() {
    let (mut c, _) = session("lock-record-budget");
    let one = (SIZE.0 * SIZE.1 * 4) as usize;
    let (before, dropped) = c.state.take_recorded_lock_frames();
    assert!(
        !before.is_empty() && dropped == 0,
        "the session's frames, all kept"
    );
    c.state.session_lock.frames_budget = one;
    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.roundtrip(&mut c).unwrap();
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_BLUE);
    wait_lock_drawn(&mut c, &mut lock);
    c.settle();
    let lock_state = &c.state.session_lock;
    assert_eq!(
        lock_state.frames.as_ref().unwrap().len(),
        1,
        "one frame's room"
    );
    assert!(
        lock_state.frames_dropped > 0,
        "the frames past it were counted"
    );
    let (kept, dropped) = c.state.take_recorded_lock_frames();
    assert_eq!(kept.len(), 1);
    assert!(dropped > 0);
    assert_eq!(c.state.session_lock.frames_dropped, 0, "counted afresh");
    // A buffer of the same size: the compositor has the commit (the round
    // trip) before the frame that shows it is waited for, else the frame
    // before it is current and nothing is waited for.
    lock.draw(0x80_00_00_80);
    lock.roundtrip(&mut c).unwrap();
    wait_lock_drawn(&mut c, &mut lock);
    c.settle();
    assert_eq!(
        c.state.session_lock.frames.as_ref().map(Vec::len),
        Some(1),
        "recording goes on after the frames were taken"
    );
    c.state.stop_recording_lock_frames();
    assert!(c.state.session_lock.frames.is_none());
    lock.draw(LOCK_BLUE);
    lock.roundtrip(&mut c).unwrap();
    wait_lock_drawn(&mut c, &mut lock);
    c.settle();
    assert!(
        c.state.session_lock.frames.is_none(),
        "nothing kept once off"
    );
}

/// While locked, keys and the pointer reach only the lock surface: not the
/// focused window, not the window manager's bindings, not the pointer
/// position the window manager hears. The window manager is told
/// `session_locked` and `session_unlocked`; focus and bindings come back.
#[test]
fn input_goes_only_to_the_lock() {
    use limen_protocols::window_management::client::limen_seat_v1;
    use support::wm::{Tag, WmKeyBinding};

    let mut c = Compositor::start_launched("lock-input", |o| o.size = SIZE);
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
/// black, input goes nowhere; a new lock client (the launcher's restarted
/// lock program) takes over, is told `locked`, and can unlock once a key
/// was typed into it.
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
    // A lock that took over unlocks only after a key reached it (the
    // password typed into it).
    c.state.tap(KEY_B);
    second.run_until(&mut c, "the key at the new lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_B} released"))
    });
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
    // It took over: it unlocks once a key reached it.
    c.state.tap(KEY_B);
    rescue.run_until(&mut c, "the key at the rescue lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_B} released"))
    });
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

/// Two outputs of different scales: each gets its own lock surface at its
/// own size, `locked` comes only once both have shown a locked frame, no
/// frame of either shows a session pixel while locked, and an output
/// plugged in while locked is black until the lock client gives it a lock
/// surface.
#[test]
fn lock_with_two_outputs() {
    let mut c = Compositor::start_launched("lock-two", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("400x300,400x300@2").unwrap();
    });
    c.state.record_lock_frames();
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--layer",
        "bar=8000ff00",
        "--layer-output",
        "HEADLESS-2",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x24",
        "--material",
        "rect=0,0,200,24;blur=8",
    ]);
    c.wait_for_windows(&["red"]);
    c.run_until("the bar", |c| c.state.scene.layers().any(|l| l.mapped));
    c.settle();
    assert!(session_pixels(&c.output_frame("HEADLESS-2")) > 1000);

    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.roundtrip(&mut c).unwrap();
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    {
        // `locked` only after both outputs drew a locked frame: no frame made
        // with the lock confirmed comes before the first locked frame of
        // either output.
        let frames = c.state.session_lock.frames.as_ref().unwrap();
        for name in ["HEADLESS-1", "HEADLESS-2"] {
            let first = frames
                .iter()
                .position(|f| f.locked && f.output == name)
                .unwrap_or_else(|| panic!("no locked frame of {name} before `locked`"));
            assert!(
                frames[..first].iter().all(|f| !f.confirmed),
                "confirmed before {name} showed the lock"
            );
        }
    }
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    let mut sizes: Vec<(u32, u32)> = lock
        .state
        .surfaces
        .iter()
        .filter_map(|s| s.configure.map(|(_, w, h)| (w, h)))
        .collect();
    sizes.sort();
    assert_eq!(sizes, [(200, 150), (400, 300)]);
    lock.draw(LOCK_BLUE);
    wait_lock_drawn(&mut c, &mut lock);
    for name in ["HEADLESS-1", "HEADLESS-2"] {
        let frame = c.output_frame(name);
        c.save(&frame, &format!("locked-{name}"));
        assert_eq!(session_pixels(&frame), 0, "{name}");
        assert_pixel(&frame, 390, 290, [0, 0, 188], 3);
    }

    // A third output while locked: black until its lock surface.
    c.state
        .headless_add_output("320x200".parse().unwrap())
        .unwrap();
    lock.run_until(&mut c, "the new output", |s, _| s.outputs.len() == 3);
    c.settle();
    let frame = c.output_frame("HEADLESS-3");
    c.save(&frame, "3-black");
    assert!(
        frame
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 0, 0])
    );
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_BLUE);
    wait_lock_drawn(&mut c, &mut lock);
    assert_pixel(&c.output_frame("HEADLESS-3"), 300, 190, [0, 0, 188], 3);
    assert!(c.state.session_lock.confirmed());

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    assert!(session_pixels(&c.output_frame("HEADLESS-2")) > 1000);
    let locked = check_frames(&c, "two outputs");
    let frames = c.state.session_lock.frames.as_ref().unwrap();
    for name in ["HEADLESS-1", "HEADLESS-2", "HEADLESS-3"] {
        assert!(
            frames.iter().any(|f| f.locked && f.output == name),
            "no locked frame of {name}"
        );
    }
    assert!(locked > 3);
}

/// The window manager's `exit_session` is ignored while the session is
/// locked (ending the session under the lock may
/// hand the VT to the shell it was started from), and honoured after.
#[test]
fn exit_session_is_ignored_while_locked() {
    let mut c = Compositor::start_launched("lock-exit", |o| o.size = SIZE);
    let wm = c.connect_wm();
    let exit = |c: &mut Compositor| {
        let w = c.wm(wm);
        w.state.manager.as_ref().unwrap().exit_session();
        let _ = w.conn.flush();
        c.run_for(Duration::from_millis(30));
    };
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    exit(&mut c);
    assert!(
        !c.state.exit_requested,
        "exit_session honoured while locked"
    );
    assert!(c.state.scene.lock.is_locked());
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    exit(&mut c);
    assert!(c.state.exit_requested);
}

/// The launcher hears the lock state on its channel (`L`, `U`), and the
/// state file says it (`protocol::lock::StateFile`), written as a whole
/// new file each time, mode 0600.
#[test]
fn the_lock_state_is_told_to_the_launcher_and_written_down() {
    use limen::protocol::launcher::{REPLY_LOCKED, REPLY_UNLOCKED, ROLE_LOCK};
    use std::os::unix::fs::PermissionsExt;
    let mut c = Compositor::start_launched("lock-state", |o| o.size = SIZE);
    let path = c.state.state_file.as_ref().unwrap().path().to_path_buf();
    assert_eq!(path, c.runtime_dir().join("limen-lock-state.state"));
    let read = || std::fs::read_to_string(&path).unwrap();
    assert_eq!(read(), "unlocked\n");
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    assert_eq!(read(), "locked\n");
    assert_eq!(c.launcher_replies(), [ROLE_LOCK, REPLY_LOCKED]);
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.dispatch(Duration::from_millis(10));
    assert_eq!(read(), "unlocked\n");
    assert_eq!(c.launcher_replies(), [REPLY_UNLOCKED]);
    // Nothing else was left in the directory (no half-written files).
    let names: Vec<String> = std::fs::read_dir(c.runtime_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains(".state"))
        .collect();
    assert_eq!(names, ["limen-lock-state.state"]);
}

/// A state file asked for by name goes into the runtime directory; one in
/// a directory others can read is not written.
#[test]
fn the_state_file_goes_only_into_a_private_directory() {
    let mut c = Compositor::start_with("lock-state-named", |o| {
        o.size = SIZE;
        o.state_file = Some("named.state".into());
    });
    let path = c.runtime_dir().join("named.state");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "unlocked\n");
    let _lock = lock_and_draw(&mut c, LOCK_BLUE);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "locked\n");

    let open = std::env::temp_dir().join(format!("limen-open-{}", std::process::id()));
    std::fs::create_dir_all(&open).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o755)).unwrap();
    let file = open.join("x.state");
    let refused = limen::protocol::lock::StateFile::open(
        Some(file.to_str().unwrap()),
        None,
        std::path::Path::new("/nowhere"),
    );
    assert!(refused.is_none());
    assert!(!file.exists());
    std::fs::remove_dir_all(&open).unwrap();
}

/// The launcher going away while the session is locked: the lock rules
/// win. limen stays up and locked (the lock program can still unlock), and
/// stops once it unlocked.
#[test]
fn a_launcher_gone_while_locked_leaves_the_lock_in_place() {
    let mut c = Compositor::start_launched("lock-launcher-gone", |o| o.size = SIZE);
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.close_launcher();
    c.dispatch(Duration::from_millis(10));
    assert!(c.state.launcher.as_ref().unwrap().gone);
    assert!(!c.state.launcher_lost(), "stopped while locked");
    assert!(c.state.scene.lock.is_locked());
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.dispatch(Duration::from_millis(10));
    assert!(!c.state.scene.lock.is_locked());
    assert!(c.state.launcher_lost(), "limen goes on after the unlock");
}

/// limen as a process: a panic while the session is locked (here a test
/// hook's, outside any client's requests) exits with status 3, like an
/// orderly stop while locked; and the state file still says `locked`
/// after limen is gone, which is what tells the launcher after an abort or
/// a signal.
#[test]
fn a_panic_while_locked_exits_with_3_and_the_state_file_stays_locked() {
    use std::io::{Read, Write};
    // Only pumped while the lock client waits for answers.
    let mut pump = Compositor::start("lock-process-pump");
    let dir = pump.runtime_dir().to_path_buf();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_limen"));
    command
        .env("XDG_RUNTIME_DIR", &dir)
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("LIMEN_SOCKET")
        .env("RUST_LOG", "warn")
        .env("LIMEN_TEST_HOOKS", "1")
        .args(["--backend", "headless", "--socket", "limen-process"])
        .args(["--size", "320x200", "--debug-socket"])
        .arg(dir.join("debug"));
    if harness::software_gpu() {
        command.env("VK_ICD_FILENAMES", harness::LAVAPIPE_ICD);
    }
    let mut limen = harness::ChildProcess::spawn(command);
    pump.run_until("limen to start", |_| {
        limen
            .lines()
            .iter()
            .any(|l| l.starts_with("LIMEN_STATE_FILE="))
    });
    let state_file = dir.join("limen-process.state");
    assert_eq!(std::fs::read_to_string(&state_file).unwrap(), "unlocked\n");

    let mut lock = LockClient::connect_to(&mut pump, &dir.join("limen-process"));
    lock.lock();
    lock.roundtrip(&mut pump).unwrap();
    lock.make_surfaces();
    lock.roundtrip(&mut pump).unwrap();
    lock.draw(LOCK_BLUE);
    lock.run_until(&mut pump, "locked", |s, _| s.locked);
    assert_eq!(std::fs::read_to_string(&state_file).unwrap(), "locked\n");

    let mut debug = std::os::unix::net::UnixStream::connect(dir.join("debug")).unwrap();
    writeln!(debug, "test-panic").unwrap();
    let mut rest = Vec::new();
    let _ = debug.read_to_end(&mut rest);
    let status = limen.wait(harness::TIMEOUT);
    assert_eq!(status.code(), Some(3), "limen exited with {status}");
    assert_eq!(std::fs::read_to_string(&state_file).unwrap(), "locked\n");
    drop(lock);
}

/// The frames recorded from `from` on (`check_frames` checks each for
/// session pixels): the first is the first frame after the monitors woke.
fn frames_since(c: &Compositor, from: usize) -> Vec<(bool, usize)> {
    c.state.session_lock.frames.as_ref().unwrap()[from..]
        .iter()
        .map(|f| (f.locked, session_pixels(&f.image)))
        .collect()
}

/// Locked, then the monitors powered off (the lock daemon's
/// `monitors_off_after`): nothing is drawn while they are off, the outputs
/// stay in the layout; a key wakes them, reaches the lock surface, and the
/// first frame after waking is the lock, never the session.
#[test]
fn monitors_off_while_locked_wake_to_the_lock() {
    let (mut c, _) = session("lock-power-off");
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    let output = c.state.scene.outputs()[0].clone();
    c.state.power_off_monitors("a test");
    assert!(!c.state.backend.output_presents(&output));
    let recorded = c.state.session_lock.frames.as_ref().unwrap().len();
    c.state.mark_changed();
    c.run_for(Duration::from_millis(300));
    assert_eq!(
        c.state.session_lock.frames.as_ref().unwrap().len(),
        recorded,
        "drawn while powered off"
    );
    assert!(c.state.backend.output_global(&output).is_some());
    assert_eq!(c.state.scene.outputs().len(), 1);

    c.state.tap(KEY_A);
    assert!(c.state.backend.output_presents(&output));
    lock.run_until(&mut c, "the waking key at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_A} pressed"))
    });
    wait_lock_drawn(&mut c, &mut lock);
    let after = frames_since(&c, recorded);
    assert!(!after.is_empty(), "no frame after waking");
    assert!(
        after.iter().all(|&(locked, leaked)| locked && leaked == 0),
        "a frame after waking was not the lock: {after:?}"
    );
    assert_pixel(&c.frame(), 200, 150, [0, 0, 188], 3);
    check_frames(&c, "monitors_off_while_locked");
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
}

/// The monitors off first, then a lock (idle locking after the monitors
/// went off, `loginctl lock-session`): `locked` comes without waking them,
/// a powered-off output showing nothing; motion wakes them and the first
/// frame shown is the lock.
#[test]
fn a_lock_while_the_monitors_are_off_is_confirmed_and_wakes_to_the_lock() {
    let (mut c, _) = session("lock-while-off");
    let output = c.state.scene.outputs()[0].clone();
    c.state.power_off_monitors("a test");
    let recorded = c.state.session_lock.frames.as_ref().unwrap().len();
    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_BLUE);
    lock.run_until(&mut c, "locked while off", |s, _| s.locked);
    assert!(
        !c.state.backend.output_presents(&output),
        "woken by the lock"
    );
    assert_eq!(
        c.state.session_lock.frames.as_ref().unwrap().len(),
        recorded,
        "drawn while powered off"
    );

    c.state.pointer_to(20.0, 20.0);
    assert!(c.state.backend.output_presents(&output));
    wait_lock_drawn(&mut c, &mut lock);
    let after = frames_since(&c, recorded);
    assert!(!after.is_empty(), "no frame after waking");
    assert!(
        after.iter().all(|&(locked, leaked)| locked && leaked == 0),
        "a frame after waking was not the lock: {after:?}"
    );
    check_frames(&c, "lock_while_off");
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), 200, 150, [255, 0, 0], 2);
}

// Bindings at the lock screen (`docs/lock-security.md`, "Bindings at the
// lock screen"): the window manager marks them with
// `limen_key_binding_v1.set_switches(when_locked)` (revision 5).

const KEY_S: u32 = 31;
const KEY_E: u32 = 18;
const KEY_M: u32 = 50;
const KEY_LEFTSHIFT: u32 = 42;
const KEY_VOLUMEUP: u32 = 115;
const XF86_AUDIO_RAISE_VOLUME: u32 = 0x1008_ff13;
const SYM_A: u32 = 0x61;
const SYM_S: u32 = 0x73;
const MOD4: u32 = 64;

/// The window manager's bindings, in this order: the volume key, `s` alone,
/// Super+`s`, Super+`a`; all but Super+`a` marked `when_locked` (so would
/// `s` alone be taken, but limen refuses to take a letter from the lock).
/// It focuses `late` once there is one, else `red`.
fn session_with_lock_bindings(name: &str) -> (Compositor, usize, usize) {
    use limen_protocols::window_management::client::limen_key_binding_v1::Switches;
    use limen_protocols::window_management::client::limen_seat_v1::Modifiers;
    session_with_bindings(
        name,
        vec![
            (
                XF86_AUDIO_RAISE_VOLUME,
                Modifiers::empty(),
                Switches::WhenLocked,
            ),
            (SYM_S, Modifiers::empty(), Switches::WhenLocked),
            (SYM_S, Modifiers::Mod4, Switches::WhenLocked),
            (SYM_A, Modifiers::Mod4, Switches::empty()),
        ],
    )
}

type BindingSpec = (
    u32,
    limen_protocols::window_management::client::limen_seat_v1::Modifiers,
    limen_protocols::window_management::client::limen_key_binding_v1::Switches,
);

/// A session whose window manager makes `bindings` (keysym, modifiers,
/// switches) in that order, enabled, in its first update. It focuses
/// `late` once there is one, else `red`.
fn session_with_bindings(name: &str, bindings: Vec<BindingSpec>) -> (Compositor, usize, usize) {
    use support::wm::{Tag, WmKeyBinding};

    let mut c = Compositor::start_launched(name, |o| o.size = SIZE);
    c.state.record_lock_frames();
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        wm.place("late", qh, (0, 0, 200, 150));
        let focus = wm.window_index("late").or_else(|| wm.window_index("red"));
        if let Some(index) = focus {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            for (keysym, modifiers, switches) in bindings.iter().copied() {
                let object = wm.seats[0]
                    .object
                    .get_key_binding(keysym, modifiers, qh, Tag);
                object.enable();
                object.set_switches(switches);
                wm.key_bindings.push(WmKeyBinding {
                    object,
                    pressed: 0,
                    released: 0,
                });
            }
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.run_until("keyboard-enter red", |c| {
        c.client(client).has_line("keyboard-enter red")
    });
    (c, wm, client)
}

fn pressed(c: &mut Compositor, wm: usize) -> Vec<u32> {
    c.wm(wm)
        .state
        .key_bindings
        .iter()
        .map(|b| b.pressed)
        .collect()
}

/// While locked, a binding marked as working at the lock screen triggers
/// and takes its key (press and release) from the lock; every other key,
/// including the letter of a marked binding without its Super, and the
/// chord of an unmarked one, goes to the lock surface and to nothing else.
/// What the window manager does about it (focusing a window, one the
/// binding's program opens) gives no other surface a key or a pixel.
#[test]
fn a_binding_that_works_at_the_lock_screen_triggers_there_and_nothing_else_does() {
    let (mut c, wm, client) = session_with_lock_bindings("lock-bindings");
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.run_until("the window manager hears the lock", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "SessionLocked")
    });
    c.run_until("keyboard-leave red", |c| {
        c.client(client).has_line("keyboard-leave red")
    });
    let lines_at_lock = c.client(client).lines().len();

    c.state.tap(KEY_VOLUMEUP);
    c.state.tap(KEY_S);
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_S);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    lock.run_until(&mut c, "the keys at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_LEFTMETA} released"))
    });
    c.run_until("the bindings at the window manager", |c| {
        c.wm(wm).state.key_bindings[2].released == 1
    });
    assert_eq!(pressed(&mut c, wm), [1, 0, 1, 0]);
    assert_eq!(c.wm(wm).state.key_bindings[0].released, 1);
    let keys: Vec<&String> = lock
        .state
        .keyboard
        .iter()
        .filter(|l| l.starts_with("key "))
        .collect();
    assert_eq!(
        keys,
        [
            &format!("key {KEY_S} pressed"),
            &format!("key {KEY_S} released"),
            &format!("key {KEY_LEFTMETA} pressed"),
            &format!("key {KEY_A} pressed"),
            &format!("key {KEY_A} released"),
            &format!("key {KEY_LEFTMETA} released"),
        ],
        "the lock gets every key but those of the marked bindings"
    );

    // The binding's program opens a window, and the window manager focuses
    // it: it gets neither the keyboard nor the screen.
    let late = c.spawn_client(&["--window", "late=00ff00"]);
    c.wait_for_windows(&["late"]);
    c.run_for(Duration::from_millis(150));
    c.state.tap(KEY_E);
    lock.run_until(&mut c, "a key after the new window", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_E} released"))
    });
    c.run_for(Duration::from_millis(100));
    assert!(
        !c.client(late)
            .lines()
            .iter()
            .any(|l| l.starts_with("keyboard-enter") || l.starts_with("key ")),
        "the new window got the keyboard while locked: {:?}",
        c.client(late).lines()
    );
    let after: Vec<String> = c.client(client).lines()[lines_at_lock..].to_vec();
    assert!(
        after
            .iter()
            .all(|l| !l.starts_with("key ") && !l.starts_with("keyboard-enter")),
        "keys reached the session while locked: {after:?}"
    );

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.run_until("the window manager hears the unlock", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "SessionUnlocked")
    });
    check_frames(&c, "bindings");
}

/// A password made of the letters of the marked bindings (`s` alone, which
/// limen refuses to take from the lock, and the `s` and `a` of Super+S and
/// Super+A), typed without Super, reaches the lock whole: the lock checks it
/// and unlocks. No binding triggers.
#[test]
fn a_password_with_the_letters_of_bindings_that_work_there_unlocks() {
    let (mut c, wm, _client) = session_with_lock_bindings("lock-password");
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.run_until("the window manager hears the lock", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "SessionLocked")
    });
    // "sesame", "s" again with Shift: "sesameS".
    let password = [KEY_S, KEY_E, KEY_S, KEY_A, KEY_M, KEY_E];
    for key in password {
        c.state.tap(key);
    }
    c.state.key(KEY_LEFTSHIFT, true);
    c.state.tap(KEY_S);
    c.state.key(KEY_LEFTSHIFT, false);
    lock.run_until(&mut c, "the password at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_LEFTSHIFT} released"))
    });
    // The lock program's check: what it was typed is the password.
    let typed: Vec<u32> = lock
        .state
        .keyboard
        .iter()
        .filter_map(|l| {
            l.strip_prefix("key ")?
                .strip_suffix(" pressed")?
                .parse()
                .ok()
        })
        .collect();
    let mut want = password.to_vec();
    want.extend([KEY_LEFTSHIFT, KEY_S]);
    assert_eq!(typed, want, "the lock got the password whole");
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.run_until("unlocked", |c| !c.state.scene.lock.is_locked());
    assert_eq!(pressed(&mut c, wm), [0, 0, 0, 0], "a binding triggered");
    check_frames(&c, "password");
}

// Revision 5's lock rule, decided per press on what the key produces
// (`limen_key_binding_v1.set_switches`).

const KEY_LEFTCTRL: u32 = 29;
const KEY_F5: u32 = 63;
const KEY_KP4: u32 = 75;
const KEY_CAPSLOCK: u32 = 58;
const SYM_SHIFT_L: u32 = 0xffe1;
const SYM_KP_LEFT: u32 = 0xff96;
const SYM_F5: u32 = 0xffc2;

/// The keys the lock surface got (`key N pressed|released`).
fn lock_keys(lock: &LockClient) -> Vec<String> {
    lock.state
        .keyboard
        .iter()
        .filter(|l| l.starts_with("key "))
        .cloned()
        .collect()
}

/// While locked: a modifier key never triggers a binding, not even in a
/// chord with Ctrl; a key that produces an editing keysym (the keypad's 4
/// without Num Lock is KP_Left) does not either; F5 does. Of two bindings
/// of the volume key, the one created last has no `when_locked`: it is
/// passed over while locked and the earlier one triggers; unlocked, the
/// last one wins again.
#[test]
fn the_lock_rule_is_decided_per_press() {
    use limen_protocols::window_management::client::limen_key_binding_v1::Switches;
    use limen_protocols::window_management::client::limen_seat_v1::Modifiers;
    let (mut c, wm, _client) = session_with_bindings(
        "lock-rule-per-press",
        vec![
            (SYM_SHIFT_L, Modifiers::Ctrl, Switches::WhenLocked),
            (SYM_KP_LEFT, Modifiers::empty(), Switches::WhenLocked),
            (SYM_F5, Modifiers::empty(), Switches::WhenLocked),
            (
                XF86_AUDIO_RAISE_VOLUME,
                Modifiers::empty(),
                Switches::WhenLocked,
            ),
            (
                XF86_AUDIO_RAISE_VOLUME,
                Modifiers::empty(),
                Switches::empty(),
            ),
        ],
    );
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.state.key(KEY_LEFTCTRL, true);
    c.state.tap(KEY_LEFTSHIFT);
    c.state.key(KEY_LEFTCTRL, false);
    c.state.tap(KEY_KP4);
    c.state.tap(KEY_F5);
    c.state.tap(KEY_VOLUMEUP);
    c.state.tap(KEY_E);
    lock.run_until(&mut c, "the keys at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_E} released"))
    });
    c.run_until("the bindings", |c| {
        c.wm(wm).state.key_bindings[3].released == 1
    });
    assert_eq!(pressed(&mut c, wm), [0, 0, 1, 1, 0]);
    assert_eq!(
        lock_keys(&lock),
        [
            format!("key {KEY_LEFTCTRL} pressed"),
            format!("key {KEY_LEFTSHIFT} pressed"),
            format!("key {KEY_LEFTSHIFT} released"),
            format!("key {KEY_LEFTCTRL} released"),
            format!("key {KEY_KP4} pressed"),
            format!("key {KEY_KP4} released"),
            format!("key {KEY_E} pressed"),
            format!("key {KEY_E} released"),
        ]
    );
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.run_until("unlocked", |c| !c.state.scene.lock.is_locked());
    c.state.tap(KEY_VOLUMEUP);
    c.run_until("the last binding", |c| {
        c.wm(wm).state.key_bindings[4].pressed == 1
    });
    assert_eq!(pressed(&mut c, wm), [0, 0, 1, 1, 1]);
    check_frames(&c, "lock_rule");
}

/// A binding that passes the rule triggers while the lock surface cannot
/// take keys yet (the keys typed meanwhile are kept for the lock, not the
/// binding's) and after the lock client died; and limen does not hold the
/// keys that follow for the window manager's update: with the window
/// manager not finishing its update, the next key reaches the lock at once.
#[test]
fn a_binding_at_the_lock_triggers_whatever_the_lock_can_take() {
    let (mut c, wm, _client) = session_with_lock_bindings("lock-binding-any-time");
    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.roundtrip(&mut c).unwrap();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    // No buffer yet.
    c.state.tap(KEY_S);
    c.state.tap(KEY_VOLUMEUP);
    c.run_until("the volume binding", |c| {
        c.wm(wm).state.key_bindings[0].released == 1
    });
    lock.draw(LOCK_BLUE);
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    lock.run_until(&mut c, "the kept key", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_S} released"))
    });
    assert_eq!(
        lock_keys(&lock),
        [
            format!("key {KEY_S} pressed"),
            format!("key {KEY_S} released")
        ],
        "the volume key was the binding's"
    );

    // The window manager sits on its update: the lock's keys still go.
    c.wm(wm).state.auto_finish = false;
    let updates = c.wm(wm).state.updates;
    c.state.tap(KEY_VOLUMEUP);
    c.state.tap(KEY_E);
    lock.run_until(&mut c, "a key while the update is open", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_E} released"))
    });
    assert!(c.wm(wm).state.updates > updates, "pressed starts an update");
    assert!(c.wm(wm).state.in_update, "the update is still open");
    c.wm(wm).state.auto_finish = true;
    c.wm(wm).finish_update();

    // The lock client dies: the session stays locked, the binding works.
    lock.die();
    c.run_until("the lock client gone", |c| {
        !c.state.session_lock.client_alive()
    });
    assert!(c.state.scene.lock.is_locked());
    c.state.tap(KEY_VOLUMEUP);
    c.run_until("the binding with no lock client", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 3
    });
    assert_eq!(pressed(&mut c, wm), [3, 0, 0, 0]);
}

/// A key a binding took before the lock stays the binding's: its release
/// while locked reaches no client (not the lock) and `released` is sent.
#[test]
fn a_bound_key_held_across_the_lock_stays_the_bindings() {
    let (mut c, wm, _client) = session_with_lock_bindings("lock-held-binding");
    c.state.key(KEY_LEFTMETA, true);
    c.state.key(KEY_A, true);
    c.run_until("Super+A", |c| c.wm(wm).state.key_bindings[3].pressed == 1);
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.state.key(KEY_A, false);
    c.state.key(KEY_LEFTMETA, false);
    lock.run_until(&mut c, "Super's release at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_LEFTMETA} released"))
    });
    c.run_until("released", |c| c.wm(wm).state.key_bindings[3].released == 1);
    assert!(
        !lock_keys(&lock)
            .iter()
            .any(|l| l.starts_with(&format!("key {KEY_A} "))),
        "{:?}",
        lock_keys(&lock)
    );
}

/// Seat state is reported while locked: Caps Lock (typed at the lock) and
/// the lid.
#[test]
fn seat_state_is_reported_while_locked() {
    let (mut c, wm, _client) = session_with_lock_bindings("lock-seat-state");
    c.run_until("the first locks", |c| c.wm(wm).state.keyboard_locks == [0]);
    let mut lock = lock_and_draw(&mut c, LOCK_BLUE);
    c.state.tap(KEY_CAPSLOCK);
    c.run_until("Caps Lock told", |c| {
        c.wm(wm).state.keyboard_locks == [0, 1]
    });
    c.state.lid_switch(true);
    c.run_until("the lid told", |c| c.wm(wm).state.switches == [(1, 1)]);
    lock.run_until(&mut c, "Caps Lock at the lock", |s, _| {
        s.keyboard
            .iter()
            .any(|l| l == &format!("key {KEY_CAPSLOCK} released"))
    });
    assert!(c.state.scene.lock.is_locked());
}

/// A colour nothing else draws, for the transition tests.
const UNIQUE: [u8; 3] = [0x13, 0xf7, 0xa9];
/// The lock's colour in the transition tests: opaque blue.
const LOCK_OPAQUE: u32 = 0xff_00_00_ff;

fn unique_pixels(image: &RgbaImage) -> usize {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3].iter().zip(UNIQUE).all(|(a, e)| a.abs_diff(e) <= 6))
        .count()
}

/// Two outputs, each with something of the unique colour on it: a window
/// on the first, a layer on the second. Returns the background's colour.
fn unique_session(name: &str) -> (Compositor, [u8; 3]) {
    let mut c = Compositor::start_launched(name, |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("400x300,400x300").unwrap();
    });
    c.settle();
    let bg = c.output_frame("HEADLESS-1").pixel(200, 150);
    c.state.record_lock_frames();
    c.spawn_client(&[
        "--window",
        "unique=13f7a9",
        "--layer",
        "panel=ff13f7a9",
        "--layer-output",
        "HEADLESS-2",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x150",
    ]);
    c.wait_for_windows(&["unique"]);
    c.run_until("the panel", |c| c.state.scene.layers().any(|l| l.mapped));
    c.settle();
    for output in ["HEADLESS-1", "HEADLESS-2"] {
        assert!(
            unique_pixels(&c.output_frame(output)) > 1000,
            "{output}: the session is not on screen"
        );
    }
    (c, [bg[0], bg[1], bg[2]])
}

fn recorded(c: &Compositor) -> &[limen::protocol::lock::RecordedFrame] {
    c.state.session_lock.frames.as_ref().unwrap()
}

/// From the lock request until the lock is fully shown, every frame of
/// both outputs is a locked one with nothing of the session in it (the
/// lock client's own entrance is drawn by it on its surface, over black).
/// After the unlock, the lock's last picture fades out over the session:
/// the first frame of each output still shows the whole lock, later ones
/// the session coming through, the last the session; none shows the bare
/// background.
#[test]
fn the_lock_comes_in_over_black_and_fades_out_over_the_session() {
    let (mut c, bg) = unique_session("lock-transitions");
    let from = recorded(&c).len();
    let mut lock = LockClient::connect(&mut c);
    lock.lock();
    lock.roundtrip(&mut c).unwrap();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_OPAQUE);
    lock.run_until(&mut c, "locked", |s, _| s.locked);
    wait_lock_drawn(&mut c, &mut lock);
    let frames = &recorded(&c)[from..];
    assert!(!frames.is_empty());
    for (i, f) in frames.iter().enumerate() {
        c.save(&f.image, &format!("in-{i:02}-{}", f.output));
        assert!(
            f.locked,
            "frame {i} of {} after the request is not locked",
            f.output
        );
        assert_eq!(unique_pixels(&f.image), 0, "frame {i} of {}", f.output);
    }
    for output in ["HEADLESS-1", "HEADLESS-2"] {
        assert!(
            frames.iter().any(|f| f.output == output),
            "no frame of {output}"
        );
    }

    let from = recorded(&c).len();
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    assert!(c.state.scene.effects.veil.is_some(), "the lock fades out");
    c.settle();
    assert!(c.state.scene.effects.veil.is_none(), "and is gone at rest");
    assert_eq!(c.state.scene.effects.veils, 1);
    let frames = &recorded(&c)[from..];
    for (i, f) in frames.iter().enumerate() {
        c.save(&f.image, &format!("out-{i:02}-{}", f.output));
        assert!(!f.locked);
    }
    for output in ["HEADLESS-1", "HEADLESS-2"] {
        let mine: Vec<&RgbaImage> = frames
            .iter()
            .filter(|f| f.output == output)
            .map(|f| &f.image)
            .collect();
        assert!(
            mine.len() >= 3,
            "{output}: {} frames for the fade",
            mine.len()
        );
        // The first one after the unlock: the lock, nearly whole (its fade
        // has begun by the frame's time), nothing of the session plain.
        let first = mine[0].pixel(200, 60);
        assert!(
            first[2] > 200 && first[1] < 160,
            "{output}: the first frame after the unlock is {first:?}"
        );
        assert_eq!(unique_pixels(mine[0]), 0, "{output}: the session at once");
        // Then the session comes through: the lock's blue and the session's
        // green together.
        assert!(
            mine.iter().any(|f| {
                let p = f.pixel(200, 60);
                p[2] > 175 && (40..230).contains(&p[1])
            }),
            "{output}: no frame between the lock and the session"
        );
        // The last: the session.
        assert!(unique_pixels(mine.last().unwrap()) > 1000, "{output}");
        // Never the bare background where the session is.
        for (i, f) in mine.iter().enumerate() {
            let p = f.pixel(200, 60);
            assert!(
                p[..3].iter().zip(bg).any(|(a, b)| a.abs_diff(b) > 24),
                "{output}: frame {i} after the unlock shows the bare background"
            );
        }
    }
    check_frames(&c, "transitions");
}

/// With reduced motion, the session shows at once after the unlock: no
/// frame of the lock fading out.
#[test]
fn with_reduced_motion_the_unlock_shows_the_session_at_once() {
    let (mut c, _) = unique_session("lock-transitions-still");
    c.state.clients.appearance.reduced_motion = true;
    let mut lock = lock_and_draw(&mut c, LOCK_OPAQUE);
    let from = recorded(&c).len();
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    assert!(c.state.scene.effects.veil.is_none());
    c.settle();
    assert_eq!(c.state.scene.effects.veils, 0);
    let frames = &recorded(&c)[from..];
    for output in ["HEADLESS-1", "HEADLESS-2"] {
        let first = frames
            .iter()
            .find(|f| f.output == output)
            .unwrap_or_else(|| panic!("no frame of {output} after the unlock"));
        c.save(&first.image, &format!("first-{output}"));
        assert!(
            unique_pixels(&first.image) > 1000,
            "{output}: the first frame is not the session"
        );
    }
}
