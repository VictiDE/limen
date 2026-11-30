//! What the window manager gets for touchpad gestures and strip scrolling:
//! gesture bindings (`limen_gesture_binding_v1`), groups of nodes moved by
//! one position (`get_group`, `set_group`), and what a window says about
//! its process (`limen_window_v1.pid`) and the keyboard's layouts.

use std::{cell::RefCell, rc::Rc};

use limen::{backend::TestInput, input::InputEvent, protocol::pointer_ext::Gesture};
use limen_protocols::window_management::client::{limen_node_v1::LimenNodeV1, limen_seat_v1};

use crate::{
    harness::Compositor,
    support::wm::{Property, Tag, WmGestureBinding},
};

/// The test window manager's strip: two windows in a group, a three-finger
/// swipe binding that drags the group in direct mode and lands it.
#[derive(Default)]
struct Strip {
    group: Option<LimenNodeV1>,
    begins: usize,
    ends: usize,
    updates: usize,
    start: Option<(f64, f64)>,
    dragging: bool,
    /// Where the strip lands on release.
    landing: i32,
    /// The velocity the end said.
    released: Option<(f64, f64)>,
}

fn strip_wm(c: &mut Compositor, strip: Rc<RefCell<Strip>>) -> usize {
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let mut strip = strip.borrow_mut();
        let (Some(red), Some(blue)) = (wm.window_index("red"), wm.window_index("blue")) else {
            return;
        };
        if strip.group.is_none() {
            let group = wm.manager().get_group(qh, Tag);
            group.set_motion_spring(Property::Position, 800.0, 1.0);
            wm.place("red", qh, (100, 100, 300, 200));
            wm.place("blue", qh, (500, 100, 300, 200));
            wm.node(red, qh).set_group(Some(&group));
            wm.node(blue, qh).set_group(Some(&group));
            strip.group = Some(group);
            let object = wm.seats[0].object.get_gesture_binding(
                limen_seat_v1::GestureKind::Swipe,
                3,
                limen_seat_v1::Modifiers::None,
                qh,
                Tag,
            );
            object.enable();
            wm.gesture_bindings.push(WmGestureBinding {
                object,
                begins: Vec::new(),
                updates: Vec::new(),
                ends: Vec::new(),
            });
        }
        let group = strip.group.clone().unwrap();
        let binding = &wm.gesture_bindings[0];
        if binding.begins.len() > strip.begins {
            strip.begins = binding.begins.len();
            group.begin_direct();
            strip.dragging = true;
            strip.start = None;
        }
        if strip.dragging && strip.start.is_none() {
            strip.start = wm.direct_started.last().copied();
        }
        if binding.updates.len() > strip.updates {
            strip.updates = binding.updates.len();
            if let (true, Some((x, y))) = (strip.dragging, strip.start) {
                let [dx, ..] = *binding.updates.last().unwrap();
                group.set_direct_position(x + dx, y);
            }
        }
        if binding.ends.len() > strip.ends && strip.start.is_some() {
            strip.ends = binding.ends.len();
            let (_, vx, vy) = *binding.ends.last().unwrap();
            strip.released = Some((vx, vy));
            group.set_position(strip.landing, 0);
            group.end_direct(vx, 0.0);
            strip.dragging = false;
        }
    }));
    wm
}

/// A three-finger swipe bound by the window manager scrolls a group of two
/// windows with one direct position per update; the release velocity goes
/// to the group's spring, which lands both; destroying the group leaves
/// them where they are drawn.
#[test]
fn a_swipe_binding_scrolls_a_group_of_windows() {
    let mut c = Compositor::start("gesture-strip");
    let strip = Rc::new(RefCell::new(Strip {
        landing: -400,
        ..Strip::default()
    }));
    let wm = strip_wm(&mut c, strip.clone());
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);
    c.state.pointer_to(150.0, 150.0);

    let swipe = |c: &mut Compositor, g: Gesture| c.state.inject(InputEvent::Gesture(g));
    swipe(&mut c, Gesture::SwipeBegin { fingers: 3 });
    c.run_until("the group in direct mode", |_| {
        strip.borrow().start.is_some()
    });
    assert_eq!(strip.borrow().start, Some((0.0, 0.0)));
    {
        // The begin said what was under the pointer.
        let state = &c.wm(wm).state;
        let (window, x, y) = state.gesture_bindings[0].begins[0].clone();
        assert_eq!(window.as_ref(), Some(&state.window("red").object));
        assert_eq!((x, y), (150.0, 150.0));
    }
    for dx in [-30.0, -20.0] {
        swipe(
            &mut c,
            Gesture::SwipeUpdate {
                dx,
                dy: 4.0,
                dx_unaccel: dx / 2.0,
                dy_unaccel: 2.0,
            },
        );
    }
    // Both updates in one update of the window manager: merged into the
    // totals, both windows moved by them together.
    c.run_until("the strip to follow", |c| {
        c.window_geometry("red").loc.x == 50 && c.window_geometry("blue").loc.x == 450
    });
    let updates = c.wm(wm).state.gesture_bindings[0].updates.clone();
    assert_eq!(
        updates.last().copied(),
        Some([-50.0, 8.0, -25.0, 4.0, 1.0, 0.0])
    );
    assert!(
        updates.len() <= 2,
        "updates are merged between two updates: {updates:?}"
    );
    swipe(
        &mut c,
        Gesture::SwipeUpdate {
            dx: -50.0,
            dy: 0.0,
            dx_unaccel: -25.0,
            dy_unaccel: 0.0,
        },
    );
    c.run_until("the strip to follow", |c| {
        c.window_geometry("red").loc.x == 0
    });
    assert_eq!(c.window_geometry("blue").loc.x, 400);
    assert_eq!(c.window_geometry("red").loc.y, 100, "only the x moved");

    swipe(&mut c, Gesture::SwipeEnd { cancelled: false });
    c.run_until("the release", |_| strip.borrow().released.is_some());
    let (vx, _) = strip.borrow().released.unwrap();
    assert!(vx <= 0.0, "the swipe went left: {vx}");
    assert_eq!(
        c.wm(wm).state.gesture_bindings[0].ends,
        vec![(
            0,
            strip.borrow().released.unwrap().0,
            strip.borrow().released.unwrap().1
        )]
    );
    c.settle();
    assert_eq!(c.window_geometry("red").loc, (-300, 100).into());
    assert_eq!(c.window_geometry("blue").loc, (100, 100).into());
    // Hit testing sees the group too: the pointer at 150, 150 is over blue.
    assert_eq!(
        c.state
            .scene
            .surface_under((150.0, 150.0).into())
            .map(|(s, _)| s.owner),
        Some(limen::scene::Owner::Window(c.window_id("blue")))
    );
    let frame = c.frame();
    crate::harness::assert_pixel(&frame, 150, 150, [0, 0, 255], 1);

    // The group goes: its windows stay where they are drawn, now by their
    // own positions.
    strip.borrow_mut().group.take().unwrap().destroy();
    c.run_for(std::time::Duration::from_millis(50));
    c.settle();
    assert_eq!(c.window_geometry("red").loc, (-300, 100).into());
    assert_eq!(c.window_geometry("blue").loc, (100, 100).into());
    let red = c.window_id("red");
    let props = &c.state.scene.node(red).unwrap().props;
    assert_eq!(props.group, None);
    assert_eq!(props.position.target(), [-300.0, 100.0]);
}

/// Found in a soak run, the window manager's side: the window manager goes
/// (a crash, a restart) in the middle of a swipe, its strip in direct mode
/// under the fingers: the group goes, nothing stays in direct mode or moving, the rest of the gesture
/// moves nothing, and the scene settles on the targets (the group's offset
/// folded into its windows) and draws no more frames.
#[test]
fn the_window_manager_going_mid_gesture_leaves_nothing_moving() {
    let mut c = Compositor::start("gesture-wm-gone");
    let strip = Rc::new(RefCell::new(Strip::default()));
    let wm = strip_wm(&mut c, strip.clone());
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);
    c.settle();
    c.state.pointer_to(150.0, 150.0);
    let swipe = |c: &mut Compositor, g: Gesture| c.state.inject(InputEvent::Gesture(g));
    swipe(&mut c, Gesture::SwipeBegin { fingers: 3 });
    c.run_until("the group in direct mode", |_| {
        strip.borrow().start.is_some()
    });
    swipe(
        &mut c,
        Gesture::SwipeUpdate {
            dx: -60.0,
            dy: 0.0,
            dx_unaccel: -30.0,
            dy_unaccel: 0.0,
        },
    );
    c.run_until("the strip to follow", |c| {
        c.window_geometry("red").loc.x == 40
    });
    assert!(c.state.scene.groups().any(|g| g.props.direct));

    c.disconnect_wm(wm);
    c.run_until("the window manager to go", |c| !c.state.wm.is_bound());
    // The rest of the gesture is withheld, moving nothing.
    swipe(
        &mut c,
        Gesture::SwipeUpdate {
            dx: -100.0,
            dy: 0.0,
            dx_unaccel: -50.0,
            dy_unaccel: 0.0,
        },
    );
    swipe(&mut c, Gesture::SwipeEnd { cancelled: false });
    c.run_until("rest", |c| {
        !c.state.scene.is_moving() && c.state.is_settled()
    });
    assert_eq!(
        c.state.scene.groups().count(),
        0,
        "a group outlived its window manager"
    );
    for app_id in ["red", "blue"] {
        let props = &c.state.scene.node(c.window_id(app_id)).unwrap().props;
        assert!(!props.direct, "{app_id} left in direct mode");
        assert!(!props.is_moving(), "{app_id} left moving");
        assert_eq!(props.group, None);
        assert_eq!(
            props.position.value(),
            props.position.target(),
            "{app_id} not on its target"
        );
    }
    let frames = c.state.stats.rendered;
    c.run_for(std::time::Duration::from_millis(300));
    assert_eq!(
        c.state.stats.rendered, frames,
        "frames with nothing changing"
    );
    let motion = &c.state.debug_state()["motion"];
    assert_eq!(motion["moving"], false, "{motion}");
}

/// A gesture no binding takes (four fingers, or the binding's swipe with a
/// modifier held) does not start an update; a cancelled one ends with
/// `cancelled`.
#[test]
fn only_matching_gestures_reach_the_binding() {
    let mut c = Compositor::start("gesture-match");
    let strip = Rc::new(RefCell::new(Strip::default()));
    let wm = strip_wm(&mut c, strip.clone());
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);
    c.settle();
    let inject = |c: &mut Compositor, g: Gesture| c.state.inject(InputEvent::Gesture(g));
    inject(&mut c, Gesture::SwipeBegin { fingers: 4 });
    inject(
        &mut c,
        Gesture::SwipeUpdate {
            dx: 40.0,
            dy: 0.0,
            dx_unaccel: 40.0,
            dy_unaccel: 0.0,
        },
    );
    inject(&mut c, Gesture::SwipeEnd { cancelled: false });
    inject(&mut c, Gesture::PinchBegin { fingers: 3 });
    inject(&mut c, Gesture::PinchEnd { cancelled: false });
    c.run_for(std::time::Duration::from_millis(100));
    assert!(c.wm(wm).state.gesture_bindings[0].begins.is_empty());
    assert_eq!(c.window_geometry("red").loc.x, 100);

    // The binding's own gesture, cancelled.
    inject(&mut c, Gesture::SwipeBegin { fingers: 3 });
    inject(&mut c, Gesture::SwipeEnd { cancelled: true });
    c.run_until("the cancelled end", |c| {
        !c.wm(wm).state.gesture_bindings[0].ends.is_empty()
    });
    let binding = &c.wm(wm).state.gesture_bindings[0];
    assert_eq!(binding.begins.len(), 1);
    assert!(binding.updates.is_empty());
    assert_eq!(binding.ends[0].0, 1);
}

/// A window says which process it belongs to, before its first update.
#[test]
fn a_window_names_its_process() {
    let mut c = Compositor::start("wm-pid");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 200, 100));
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    let pid = c.client(client).pid().as_raw_nonzero().get();
    let window = c.wm(wm).state.window("red");
    let (got, uid, gid) = window.pid.expect("no pid event");
    assert_eq!(got, pid);
    assert_eq!(uid, rustix::process::getuid().as_raw());
    assert_eq!(gid, rustix::process::getgid().as_raw());
    // Before the window's first update_start: right after its identifier.
    let log = &c.wm(wm).state.log;
    let at = |prefix: &str| log.iter().position(|l| l.starts_with(prefix)).unwrap();
    let (identifier, pid) = (at("window Identifier"), at("window Pid"));
    assert_eq!(pid, identifier + 1, "{log:?}");
    assert!(
        log[identifier..pid]
            .iter()
            .all(|l| !l.contains("update_start")),
        "{log:?}"
    );
}

/// The keyboard's layouts reach the window manager, which can switch them;
/// the keymap's own switching is reported too.
#[test]
fn the_window_manager_reads_and_switches_keyboard_layouts() {
    let mut c = Compositor::start("wm-layouts");
    let wm = c.connect_wm();
    c.run_until("the layouts", |c| c.wm(wm).state.keyboard_layout.is_some());
    assert_eq!(c.wm(wm).state.keyboard_layouts.len(), 1);

    let mut config = limen::config::LimenConfig::default();
    config.input.keyboard.layout = "us,de".into();
    config.input.keyboard.options = "grp:alt_shift_toggle".into();
    c.state.apply_config(&config);
    c.run_until("two layouts", |c| {
        c.wm(wm).state.keyboard_layouts.len() == 2
    });
    assert_eq!(c.wm(wm).state.keyboard_layouts, ["English (US)", "German"]);
    assert_eq!(c.wm(wm).state.keyboard_layout, Some(0));

    // The window manager switches.
    c.wm(wm).state.policy = Some(Box::new(|wm, _| {
        if wm.keyboard_layout == Some(0) && wm.updates < 1000 {
            wm.seats[0].object.set_keyboard_layout(1);
        }
    }));
    c.wm(wm).request_update();
    c.run_until("the second layout", |c| {
        c.wm(wm).state.keyboard_layout == Some(1)
    });
    assert_eq!(c.state.keyboard_layouts().1, 1);
    c.wm(wm).state.policy = None;

    // The keymap's own switch (Alt+Shift) is reported.

    const KEY_LEFTALT: u32 = 56;
    const KEY_LEFTSHIFT: u32 = 42;
    c.state.key(KEY_LEFTALT, true);
    c.state.key(KEY_LEFTSHIFT, true);
    c.state.key(KEY_LEFTSHIFT, false);
    c.state.key(KEY_LEFTALT, false);
    c.run_until("the first layout again", |c| {
        c.wm(wm).state.keyboard_layout == Some(0)
    });
    // The debug state says the same.
    let state = c.state.debug_state();
    assert_eq!(state["keyboard"]["active"], 0);
    assert_eq!(state["keyboard"]["layouts"][1], "German");
}

/// Without a layout in `limen.toml`, the keymap is the system's (localed's
/// X11 keyboard file), and the window manager hears its layouts; a layout
/// the file writes wins.
#[test]
fn the_system_keymap_applies_without_a_layout_in_the_file() {
    let root = crate::harness::RuntimeDir::new("keymap-root");
    let x11 = root.path().join("etc/X11/xorg.conf.d");
    std::fs::create_dir_all(&x11).unwrap();
    std::fs::write(
        x11.join("00-keyboard.conf"),
        "Section \"InputClass\"\n  Identifier \"system-keyboard\"\n  Option \"XkbLayout\" \"us,de\"\nEndSection\n",
    )
    .unwrap();
    let config = crate::harness::RuntimeDir::new("keymap-config");
    std::fs::write(
        config.path().join("limen.toml"),
        "version = 1\n[input.keyboard]\nrepeat_rate = 30\n",
    )
    .unwrap();
    let (root_path, config_path) = (root.path().to_path_buf(), config.path().to_path_buf());
    let mut c = Compositor::start_with("keymap", move |o| {
        o.clients.config.system_root = Some(root_path);
        o.clients.config.dir = Some(config_path);
    });
    let wm = c.connect_wm();
    c.run_until("the layouts", |c| {
        c.wm(wm).state.keyboard_layouts.len() == 2
    });
    assert_eq!(
        c.state.debug_state()["keyboard"]["keymap_source"],
        "localed"
    );

    // The file names a layout: it wins (the watcher applies it).
    std::fs::write(
        config.path().join("limen.toml"),
        "version = 1\n[input.keyboard]\nlayout = \"fr\"\n",
    )
    .unwrap();
    c.run_until("the file's layout", |c| {
        c.wm(wm).state.keyboard_layouts == ["French"]
    });
    assert_eq!(
        c.state.debug_state()["keyboard"]["keymap_source"],
        "limen.toml"
    );
}

/// While the session is locked the window manager hears nothing of the
/// touchpad: a gesture its binding held when the lock began sends no
/// updates and no end while locked; its end (cancelled) comes after the
/// unlock.
#[test]
fn a_held_gesture_goes_silent_while_locked() {
    let mut c = Compositor::start("gesture-lock");
    let strip = Rc::new(RefCell::new(Strip::default()));
    let wm = strip_wm(&mut c, strip.clone());
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);
    let inject = |c: &mut Compositor, g: Gesture| c.state.inject(InputEvent::Gesture(g));
    let update = Gesture::SwipeUpdate {
        dx: -10.0,
        dy: 0.0,
        dx_unaccel: -10.0,
        dy_unaccel: 0.0,
    };
    inject(&mut c, Gesture::SwipeBegin { fingers: 3 });
    inject(&mut c, update);
    c.run_until("the first update", |c| {
        !c.wm(wm).state.gesture_bindings[0].updates.is_empty()
    });
    let before = c.wm(wm).state.gesture_bindings[0].updates.len();

    c.state.scene.lock.lock();
    inject(&mut c, update);
    inject(&mut c, Gesture::SwipeEnd { cancelled: false });
    c.wm(wm).request_update();
    c.run_for(std::time::Duration::from_millis(300));
    let binding = &c.wm(wm).state.gesture_bindings[0];
    assert_eq!(binding.updates.len(), before, "an update while locked");
    assert!(binding.ends.is_empty(), "an end while locked");
    // A new gesture while locked takes no binding either.
    inject(&mut c, Gesture::SwipeBegin { fingers: 3 });
    inject(&mut c, Gesture::SwipeEnd { cancelled: false });
    c.run_for(std::time::Duration::from_millis(100));
    assert_eq!(c.wm(wm).state.gesture_bindings[0].begins.len(), 1);

    c.state.scene.lock.unlock();
    c.wm(wm).request_update();
    c.run_until("the cancelled end", |c| {
        !c.wm(wm).state.gesture_bindings[0].ends.is_empty()
    });
    assert_eq!(c.wm(wm).state.gesture_bindings[0].ends[0].0, 1);
}
