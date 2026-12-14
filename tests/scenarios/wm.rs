//! Scenarios with a window manager: the test window manager in
//! `tests/support/wm.rs` places windows through
//! `limen_window_management_v1`.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use limen::{
    backend::TestInput,
    render::color::{linear_to_srgb, srgb_to_linear},
    scene::NodeId,
    state::{DEFAULT_BACKGROUND, FrameRecord},
};
use limen_protocols::window_management::client::{
    limen_decoration_v1, limen_seat_v1, limen_window_manager_v1,
};

use crate::{
    harness::{Compositor, assert_pixel},
    support::wm::{Property, Tag, WmKeyBinding, WmPointerBinding},
};

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const GREEN: [u8; 3] = [0, 255, 0];
const YELLOW: [u8; 3] = [255, 255, 0];
const FRAME: Duration = Duration::from_micros(16_667);

fn bg() -> [u8; 3] {
    DEFAULT_BACKGROUND.to_array()
}

/// Lines a client prints arrive asynchronously; give them a moment.
fn wait_for_line(c: &mut Compositor, client: usize, line: &str) {
    c.run_until(&format!("the client to print {line:?}"), |c| {
        c.client(client).has_line(line)
    });
}

/// The x position of a node in every recorded frame.
fn xs(log: &[FrameRecord], id: NodeId) -> Vec<f64> {
    log.iter()
        .filter_map(|f| f.nodes.iter().find(|n| n.id == id).map(|n| n.rect[0]))
        .collect()
}

/// (a) Two windows go where the window manager puts them: by the size their
/// client was configured with (first configure already the chosen size) and
/// by the picture.
#[test]
fn windows_go_where_the_wm_puts_them() {
    let mut c = Compositor::start("wm-place");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (40, 60, 500, 400));
        wm.place("blue", qh, (700, 100, 300, 200));
    }));
    let client = c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);

    assert_eq!(
        c.window_geometry("red"),
        smithay::utils::Rectangle::new((40, 60).into(), (500, 400).into())
    );
    assert_eq!(
        c.window_geometry("blue"),
        smithay::utils::Rectangle::new((700, 100).into(), (300, 200).into())
    );
    // The initial configure waited for the window manager's choice.
    let lines = c.client(client).lines();
    let first = |app: &str| {
        lines
            .iter()
            .find(|l| l.starts_with(&format!("configure {app} ")))
            .cloned()
    };
    assert_eq!(first("red").as_deref(), Some("configure red 500 400"));
    assert_eq!(first("blue").as_deref(), Some("configure blue 300 200"));

    let frame = c.frame();
    c.save(&frame, "frame");
    assert_pixel(&frame, 40, 60, RED, 1);
    assert_pixel(&frame, 539, 459, RED, 1);
    assert_pixel(&frame, 39, 60, bg(), 1);
    assert_pixel(&frame, 540, 459, bg(), 1);
    assert_pixel(&frame, 850, 200, BLUE, 1);
    assert_pixel(&frame, 699, 100, bg(), 1);
    assert_pixel(&frame, 1000, 300, bg(), 1);

    // What the window manager was told.
    let state = &c.wm(wm).state;
    assert_eq!(state.window("red").dimensions, Some((500, 400)));
    assert_eq!(state.window("blue").title.as_deref(), Some("stub blue"));
    assert!(state.window("red").identifier.is_some());
    let output = &state.outputs[0];
    assert_eq!(output.geometry, Some((0, 0, 1280, 720)));
    assert_eq!(output.usable_area, Some((0, 0, 1280, 720)));
    assert_eq!(output.scale, Some(1.0));
    assert!(output.wl_output.is_some());
    // The output's identity: the connector name, and make and model as the
    // headless backend calls them (it has no serial number).
    assert_eq!(output.name.as_deref(), Some("HEADLESS-1"));
    assert_eq!(
        output.identity,
        Some([Some("VictiDE".into()), Some("limen headless".into()), None])
    );
    assert!(state.seats[0].wl_seat.is_some());
    // A first window manager: nothing was focused, no window was placed.
    assert_eq!(state.seats[0].focused_window, Some(None));
    assert!(state.windows.iter().all(|w| w.current.is_none()));
}

/// Without a window manager (and without the fallback placement) windows
/// are not shown.
#[test]
fn no_window_manager_shows_no_windows() {
    let mut c = Compositor::start("wm-none");
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    // The window is configured (the client may choose its size) and maps.
    c.run_until("the window to map", |c| {
        c.state.scene.toplevels().any(|n| n.mapped)
    });
    let _ = client;
    c.settle();
    let frame = c.frame();
    assert_pixel(&frame, 640, 360, bg(), 1);
    assert_pixel(&frame, 200, 150, bg(), 1);
}

/// (b) A retarget animates with the spring: stepping the clock shows
/// positions between start and target, never beyond it, and ends exactly on
/// the target; a retarget mid-way continues without a jump.
#[test]
fn retarget_animates_with_a_spring() {
    let mut c = Compositor::start_with("wm-spring", |o| {
        o.manual_clock = true;
        o.record_frames = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    let target = Rc::new(Cell::new(100));
    let policy_target = target.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("red") else {
            return;
        };
        let node = wm.node(index, qh);
        node.set_motion_spring(Property::Position, 400.0, 1.0);
        node.set_position(policy_target.get(), 100);
        wm.propose(index, 300, 200);
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    let id = c.window_id("red");
    assert_eq!(c.window_geometry("red").loc, (100, 100).into());

    // Move to 700.
    c.state.frame_log.as_mut().unwrap().clear();
    target.set(700);
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
    for _ in 0..120 {
        c.step(FRAME);
    }
    let path = xs(c.state.frame_log.as_ref().unwrap(), id);
    eprintln!("x per frame: {path:?}");
    let between = path.iter().filter(|x| **x > 100.0 && **x < 700.0).count();
    assert!(between >= 5, "too few intermediate positions: {path:?}");
    assert!(
        path.windows(2).all(|w| w[1] >= w[0]),
        "not monotonic: {path:?}"
    );
    assert!(path.iter().all(|x| *x <= 700.0), "overshoot: {path:?}");
    assert_eq!(path.last().copied(), Some(700.0));
    assert!(c.state.frame_is_current(), "still moving after two seconds");
    let frame = c.frame();
    c.save(&frame, "end");
    assert_pixel(&frame, 700, 100, RED, 1);
    assert_pixel(&frame, 999, 299, RED, 1);
    assert_pixel(&frame, 699, 150, bg(), 1);

    // Back towards 200, and half-way there on to 1000: the motion turns
    // around smoothly instead of jumping.
    c.state.frame_log.as_mut().unwrap().clear();
    target.set(200);
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
    for _ in 0..6 {
        c.step(FRAME);
    }
    target.set(900);
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
    for _ in 0..120 {
        c.step(FRAME);
    }
    let path = xs(c.state.frame_log.as_ref().unwrap(), id);
    eprintln!("x per frame: {path:?}");
    let steps: Vec<f64> = path.windows(2).map(|w| w[1] - w[0]).collect();
    let largest = steps.iter().fold(0.0f64, |m, s| m.max(s.abs()));
    // The first frames move left; after the retarget the steps change
    // gradually (no step much larger than the largest before it).
    assert!(steps[0] < 0.0, "{path:?}");
    let turn = steps.iter().position(|s| *s > 0.0).expect("never turned");
    let before = steps[..turn].iter().fold(0.0f64, |m, s| m.max(s.abs()));
    assert!(
        steps[turn] <= before * 1.5 + 1.0,
        "jump at the turn: {path:?}"
    );
    assert!(largest < 200.0, "{path:?}");
    assert!(path.iter().all(|x| *x <= 900.0), "overshoot: {path:?}");
    assert_eq!(path.last().copied(), Some(900.0));
}

/// (c) An update is atomic: two windows moved in one update never appear in
/// a frame with only one of them moved, even when the window manager sends
/// the two requests far apart and frames are made in between.
#[test]
fn an_update_applies_atomically() {
    let mut c = Compositor::start_with("wm-atomic", |o| {
        o.manual_clock = true;
        o.record_frames = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        for (app, y) in [("red", 0), ("blue", 300)] {
            if let Some(index) = wm.window_index(app)
                && wm.windows[index].node.is_none()
            {
                let node = wm.node(index, qh);
                node.set_motion_spring(Property::Position, 300.0, 1.0);
                node.set_position(0, y);
                wm.propose(index, 300, 200);
            }
        }
    }));
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows_shown(&["red", "blue"]);
    let (red, blue) = (c.window_id("red"), c.window_id("blue"));

    // The next update moves red at once, and blue only after some frames.
    c.state.frame_log.as_mut().unwrap().clear();
    c.wm(wm).state.auto_finish = false;
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        let index = wm.window_index("red").unwrap();
        wm.node(index, qh).set_position(500, 0);
    }));
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update to start", |c| c.wm(wm).state.updates > updates);
    for _ in 0..5 {
        c.step(FRAME);
        c.state.schedule_frame();
        c.run_for(Duration::from_millis(5));
    }
    assert_eq!(
        c.window_geometry("red").loc,
        (0, 0).into(),
        "red moved before the update finished"
    );
    let frame = c.frame();
    assert_pixel(&frame, 100, 100, RED, 1);

    let index = c.wm(wm).state.window_index("blue").unwrap();
    let qh = c.wm(wm).qh();
    c.wm(wm).state.node(index, &qh).set_position(500, 300);
    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    c.run_until("the update to apply", |c| c.state.scene.is_moving());
    for _ in 0..60 {
        c.step(FRAME);
    }
    let log = c.state.frame_log.clone().unwrap();
    assert!(log.len() > 5, "too few frames: {}", log.len());
    for frame in &log {
        let x = |id| frame.nodes.iter().find(|n| n.id == id).unwrap().rect[0];
        assert_eq!(
            x(red),
            x(blue),
            "one window moved without the other: {frame:?}"
        );
    }
    assert_eq!(c.window_geometry("red").loc, (500, 0).into());
    assert_eq!(c.window_geometry("blue").loc, (500, 300).into());
}

/// (d) A layer surface with an exclusive zone shrinks the usable area the
/// window manager is told, is reported with its geometry, and is drawn above
/// windows.
#[test]
fn layer_surface_reserves_space_and_draws_above_windows() {
    let mut c = Compositor::start("wm-layer");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        // Deliberately over the bar: the bar must stay on top.
        wm.place("red", qh, (0, 0, 1280, 720));
    }));
    let client = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--layer-exclusive",
        "40",
        "--window",
        "red=ff0000",
    ]);
    wait_for_line(&mut c, client, "layer-configure bar 1280 40");
    c.wait_for_windows(&["red"]);
    c.run_until("the usable area", |c| {
        c.wm(wm).state.outputs[0].usable_area == Some((0, 40, 1280, 680))
    });
    let state = &c.wm(wm).state;
    let layer = &state.layers[0];
    assert_eq!(layer.namespace.as_deref(), Some("bar"));
    assert_eq!(layer.layer, Some(2));
    assert_eq!(layer.geometry, Some((0, 0, 1280, 40)));

    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    assert_pixel(&frame, 640, 20, GREEN, 1);
    assert_pixel(&frame, 0, 0, GREEN, 1);
    assert_pixel(&frame, 640, 39, GREEN, 1);
    assert_pixel(&frame, 640, 40, RED, 1);
    assert_pixel(&frame, 640, 400, RED, 1);

    // Hidden by the window manager: not drawn, the zone still reserved.
    c.wm(wm).state.policy = Some(Box::new(|wm, _| wm.layers[0].object.hide()));
    c.wm(wm).request_update();
    c.run_until("the bar to hide", |c| {
        c.state.scene.layers().all(|l| l.hidden)
    });
    c.settle();
    assert_pixel(&c.frame(), 640, 20, RED, 1);
    assert_eq!(c.state.scene.usable_area().loc, (0, 40).into());

    // Shown again, at a position of the window manager's choosing; the
    // geometry event reports it.
    c.wm(wm).state.policy = Some(Box::new(|wm, _| {
        wm.layers[0].object.show();
        wm.layers[0].object.set_position(0, 680);
    }));
    c.wm(wm).request_update();
    c.run_until("the new layer geometry", |c| {
        c.wm(wm).state.layers[0].geometry == Some((0, 680, 1280, 40))
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "moved");
    assert_pixel(&frame, 640, 700, GREEN, 1);
    assert_pixel(&frame, 640, 20, RED, 1);
    assert_eq!(
        c.wm(wm).state.outputs[0].usable_area,
        Some((0, 40, 1280, 680))
    );
}

/// (e) A key binding of the window manager fires `pressed` and `released`
/// and its key does not reach the focused client; an unbound key does.
#[test]
fn key_binding_takes_its_key_and_others_reach_the_client() {
    let mut c = Compositor::start("wm-keys");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("red") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            // mod4 + a
            let object =
                wm.seats[0]
                    .object
                    .get_key_binding(0x61, limen_seat_v1::Modifiers::Mod4, qh, Tag);
            object.enable();
            wm.key_bindings.push(WmKeyBinding {
                object,
                pressed: 0,
                released: 0,
            });
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    wait_for_line(&mut c, client, "keyboard-enter red");

    const KEY_LEFTMETA: u32 = 125;
    const KEY_A: u32 = 30;
    const KEY_B: u32 = 48;
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    c.state.tap(KEY_B);
    wait_for_line(&mut c, client, &format!("key red {KEY_B} released"));
    c.run_until("the binding events", |c| {
        let b = &c.wm(wm).state.key_bindings[0];
        b.pressed == 1 && b.released == 1
    });
    let lines = c.client(client).lines();
    assert!(
        lines.contains(&format!("key red {KEY_LEFTMETA} pressed")),
        "{lines:?}"
    );
    assert!(
        lines.contains(&format!("key red {KEY_B} pressed")),
        "{lines:?}"
    );
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with(&format!("key red {KEY_A} "))),
        "the bound key reached the client: {lines:?}"
    );
}

/// A key's release is never a binding's press: a key that went to the
/// client goes up at the client, also when a binding matches it by the
/// time it is released (Super pressed after it, or a binding enabled
/// meanwhile, as when a keyboard mode of the window manager ends on that
/// key's press). The next press of the binding works.
#[test]
fn a_release_is_not_a_binding_press() {
    let mut c = Compositor::start("wm-keys-release");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("red") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            // mod4 + a
            let object =
                wm.seats[0]
                    .object
                    .get_key_binding(0x61, limen_seat_v1::Modifiers::Mod4, qh, Tag);
            object.enable();
            wm.key_bindings.push(WmKeyBinding {
                object,
                pressed: 0,
                released: 0,
            });
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    wait_for_line(&mut c, client, "keyboard-enter red");

    const KEY_LEFTMETA: u32 = 125;
    const KEY_A: u32 = 30;
    const KEY_B: u32 = 48;
    // a down, then Super, then a up: the press was the client's, so is the
    // release.
    c.state.key(KEY_A, true);
    c.state.key(KEY_LEFTMETA, true);
    c.state.key(KEY_A, false);
    c.state.key(KEY_LEFTMETA, false);
    wait_for_line(&mut c, client, &format!("key red {KEY_A} released"));
    c.state.tap(KEY_B);
    wait_for_line(&mut c, client, &format!("key red {KEY_B} released"));
    assert_eq!(
        c.wm(wm).state.key_bindings[0].pressed,
        0,
        "a release fired the binding"
    );
    // Super+a now: the binding, once.
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    c.run_until("the binding pressed", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 1
    });
}

/// The xkb layout index the seat's keyboard is in.
fn active_layout(c: &mut Compositor) -> u32 {
    let keyboard = c.state.seat.get_keyboard().unwrap();
    keyboard.with_xkb_state(&mut c.state, |ctx| {
        let xkb = ctx.xkb().lock().unwrap();
        // SAFETY: the state does not outlive the lock.
        let state = unsafe { xkb.state() };
        state.serialize_layout(smithay::input::keyboard::xkb::STATE_LAYOUT_EFFECTIVE)
    })
}

/// Key bindings do not depend on the keyboard layout: with `us,ru` and
/// Alt+Shift to switch, Super+Shift+S (bound as the Latin `s`) fires on the
/// physical S key in the Russian layout too, where that key is a Cyrillic
/// letter, and Super+period stays on the US period key although the
/// Russian layout has period elsewhere; the switch itself reaches the
/// client and fires nothing; a
/// keymap with no Latin layout at all still fires it. The bound key never
/// reaches the client.
#[test]
fn key_bindings_work_in_every_layout() {
    use smithay::input::keyboard::XkbConfig;

    const KEY_LEFTMETA: u32 = 125;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_LEFTALT: u32 = 56;
    const KEY_S: u32 = 31;
    const KEY_B: u32 = 48;
    const KEY_DOT: u32 = 52;
    const KEY_SLASH: u32 = 53;

    let mut c = Compositor::start("wm-keys-layouts");
    let set_layout = |c: &mut Compositor, layout: &str| {
        let keyboard = c.state.seat.get_keyboard().unwrap();
        keyboard
            .set_xkb_config(
                &mut c.state,
                XkbConfig {
                    rules: "evdev",
                    layout,
                    options: Some("grp:alt_shift_toggle".into()),
                    ..XkbConfig::default()
                },
            )
            .expect("the keymap");
    };
    set_layout(&mut c, "us,ru");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("red") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            // Super+Shift+S as metator registers it: the Latin s.
            let object = wm.seats[0].object.get_key_binding(
                0x73,
                limen_seat_v1::Modifiers::Mod4 | limen_seat_v1::Modifiers::Shift,
                qh,
                Tag,
            );
            object.enable();
            wm.key_bindings.push(WmKeyBinding {
                object,
                pressed: 0,
                released: 0,
            });
            // Super+period: ru has period too, on another key.
            let object =
                wm.seats[0]
                    .object
                    .get_key_binding(0x2e, limen_seat_v1::Modifiers::Mod4, qh, Tag);
            object.enable();
            wm.key_bindings.push(WmKeyBinding {
                object,
                pressed: 0,
                released: 0,
            });
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    wait_for_line(&mut c, client, "keyboard-enter red");

    let chord = |c: &mut Compositor| {
        c.state.key(KEY_LEFTMETA, true);
        c.state.key(KEY_LEFTSHIFT, true);
        c.state.tap(KEY_S);
        c.state.key(KEY_LEFTSHIFT, false);
        c.state.key(KEY_LEFTMETA, false);
    };
    let fired = |c: &mut Compositor, n: u32| {
        c.run_until(&format!("the binding to fire {n} times"), |c| {
            let b = &c.wm(wm).state.key_bindings[0];
            b.pressed == n && b.released == n
        });
    };

    // English layout.
    assert_eq!(active_layout(&mut c), 0);
    chord(&mut c);
    fired(&mut c, 1);

    // Alt+Shift switches to Russian, as a user does; the client sees it.
    c.state.key(KEY_LEFTALT, true);
    c.state.tap(KEY_LEFTSHIFT);
    c.state.key(KEY_LEFTALT, false);
    c.state.tap(KEY_B);
    wait_for_line(&mut c, client, &format!("key red {KEY_B} released"));
    assert_eq!(active_layout(&mut c), 1);
    assert!(
        c.client(client)
            .has_line(&format!("key red {KEY_LEFTALT} released"))
    );
    assert_eq!(c.wm(wm).state.key_bindings[0].pressed, 1);

    // Russian layout: the same physical key fires the binding.
    chord(&mut c);
    fired(&mut c, 2);
    // Super+period stays on the US period key; the key ru puts period on
    // (slash in us) reaches the client.
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_DOT);
    c.state.tap(KEY_SLASH);
    c.state.key(KEY_LEFTMETA, false);
    wait_for_line(&mut c, client, &format!("key red {KEY_SLASH} released"));
    c.run_until("Super+period", |c| {
        let b = &c.wm(wm).state.key_bindings[1];
        b.pressed == 1 && b.released == 1
    });
    // And back with Alt+Shift.
    c.state.key(KEY_LEFTALT, true);
    c.state.tap(KEY_LEFTSHIFT);
    c.state.key(KEY_LEFTALT, false);
    c.run_until("the English layout", |c| active_layout(c) == 0);
    chord(&mut c);
    fired(&mut c, 3);

    // Only Russian in the keymap: the key that is S on a US keyboard.
    set_layout(&mut c, "ru");
    chord(&mut c);
    fired(&mut c, 4);

    c.state.tap(KEY_B);
    let released_b = format!("key red {KEY_B} released");
    c.run_until("the last key at the client", |c| {
        c.client(client)
            .lines()
            .iter()
            .filter(|l| **l == released_b)
            .count()
            == 2
    });
    let lines = c.client(client).lines();
    assert!(
        !lines.iter().any(|l| {
            l.starts_with(&format!("key red {KEY_S} "))
                || l.starts_with(&format!("key red {KEY_DOT} "))
        }),
        "a bound key reached the client: {lines:?}"
    );
    assert_eq!(c.wm(wm).state.key_bindings[0].pressed, 4);
    assert_eq!(c.wm(wm).state.key_bindings[1].pressed, 1);
}

/// (f) When the window manager goes away, windows stay where they are; a
/// window manager that connects later is told about them and takes them
/// over from where they are.
#[test]
fn windows_survive_a_window_manager_restart() {
    let mut c = Compositor::start("wm-restart");
    let first = c.connect_wm();
    c.wm(first).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
        wm.place("blue", qh, (600, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);

    c.disconnect_wm(first);
    c.run_until("limen to notice", |c| !c.state.wm.is_bound());
    c.run_for(Duration::from_millis(100));
    c.settle();
    assert_eq!(c.window_geometry("red").loc, (100, 100).into());
    let frame = c.frame();
    assert_pixel(&frame, 250, 200, RED, 1);
    assert_pixel(&frame, 750, 200, BLUE, 1);

    // A new window manager: told everything in its first update.
    let second = c.connect_wm();
    c.run_until("the first update", |c| c.wm(second).state.updates >= 1);
    {
        let state = &c.wm(second).state;
        let mut apps: Vec<_> = state
            .windows
            .iter()
            .filter_map(|w| w.app_id.clone())
            .collect();
        apps.sort();
        assert_eq!(apps, ["blue", "red"]);
        assert_eq!(state.window("red").dimensions, Some((300, 200)));
        assert_eq!(state.outputs.len(), 1);
        assert_eq!(state.seats.len(), 1);
    }
    // Taking a node does not move the window...
    c.wm(second).state.policy = Some(Box::new(|wm, qh| {
        for index in 0..wm.windows.len() {
            wm.node(index, qh);
        }
    }));
    c.wm(second).request_update();
    c.run_until("the nodes", |c| {
        c.wm(second).state.windows.iter().all(|w| w.node.is_some()) && !c.wm(second).state.in_update
    });
    c.settle();
    assert_eq!(c.window_geometry("red").loc, (100, 100).into());
    assert_eq!(c.window_geometry("blue").loc, (600, 100).into());
    // ...and the new window manager moves it from there.
    c.wm(second).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 400, 300, 200));
    }));
    c.wm(second).request_update();
    c.run_until("red to move", |c| {
        c.window_geometry("red").loc == (100, 400).into()
    });
    c.settle();
    let frame = c.frame();
    assert_pixel(&frame, 250, 500, RED, 1);
    assert_pixel(&frame, 250, 200, bg(), 1);
}

/// (g) A second window manager gets `already_bound`; ordinary clients do not
/// even see the global.
#[test]
fn second_window_manager_is_refused() {
    let mut c = Compositor::start("wm-second");
    let first = c.connect_wm();
    c.run_until("the first update", |c| c.wm(first).state.updates >= 1);
    let second = c.connect_wm();
    c.run_until("the protocol error", |c| {
        c.wm(second).conn.protocol_error().is_some()
    });
    let error = c.wm(second).conn.protocol_error().unwrap();
    assert_eq!(
        error.code,
        limen_window_manager_v1::Error::AlreadyBound as u32
    );
    assert_eq!(error.object_interface, "limen_window_manager_v1");
    c.run_for(Duration::from_millis(50));
    assert!(c.wm(first).conn.protocol_error().is_none());
    assert!(c.state.wm.is_bound());

    // A client on the ordinary socket does not see the global.
    let mut plain = crate::support::wm::TestWm::connect_registry_only(&c.socket_path()).unwrap();
    let deadline = std::time::Instant::now() + crate::harness::TIMEOUT;
    while !plain.state.registry_done {
        assert!(std::time::Instant::now() < deadline);
        c.dispatch(Duration::from_millis(5));
        plain.pump().unwrap();
    }
    assert!(plain.has_global("wl_compositor"));
    assert!(!plain.has_global("limen_window_manager_v1"));
    assert!(c.wm(first).has_global("limen_window_manager_v1"));
}

/// The sixth revision tells revisions apart at bind: a window manager of an
/// earlier one binds version 1 and is refused with `revision`, whose message
/// names both, before it is sent anything else; limen goes on and takes a
/// window manager of its own revision, whose first event is `capabilities`.
#[test]
fn a_window_manager_of_an_earlier_revision_is_refused() {
    let mut c = Compositor::start("wm-revision");
    let path = c.state.wm_socket_path.clone();
    let mut old = crate::support::wm::TestWm::connect_at_version(&path, 1).unwrap();
    let deadline = std::time::Instant::now() + crate::harness::TIMEOUT;
    while old.conn.protocol_error().is_none() {
        assert!(std::time::Instant::now() < deadline, "no protocol error");
        c.dispatch(Duration::from_millis(5));
        let _ = old.pump();
    }
    let error = old.conn.protocol_error().unwrap();
    assert_eq!(error.code, limen_window_manager_v1::Error::Revision as u32);
    assert_eq!(error.object_interface, "limen_window_manager_v1");
    // The message (`wm::revision_message`, tested there) is not readable
    // through libwayland's client, which only prints it.
    if !error.message.is_empty() {
        assert!(error.message.contains("revision 6"), "{}", error.message);
    }
    assert!(old.state.capabilities.is_none());
    assert!(old.state.windows.is_empty() && old.state.updates == 0);
    assert!(!c.state.wm.is_bound());
    drop(old);

    let wm = c.connect_wm();
    c.run_until("the first update", |c| c.wm(wm).state.updates >= 1);
    let state = &c.wm(wm).state;
    assert_eq!(state.log.first().map(String::as_str), Some("capabilities"));
    assert_eq!(
        state.capabilities,
        Some(
            (limen_window_manager_v1::Capabilities::NestedPopups
                | limen_window_manager_v1::Capabilities::PointerRegions
                | limen_window_manager_v1::Capabilities::Workspaces
                | limen_window_manager_v1::Capabilities::ToplevelManagement
                | limen_window_manager_v1::Capabilities::OutputDetails
                | limen_window_manager_v1::Capabilities::WindowEffects
                | limen_window_manager_v1::Capabilities::EffectHooks
                | limen_window_manager_v1::Capabilities::KeyRemaps
                | limen_window_manager_v1::Capabilities::CaptureIdentifiers
                | limen_window_manager_v1::Capabilities::SecretWindows
                | limen_window_manager_v1::Capabilities::CaptureMarks
                | limen_window_manager_v1::Capabilities::PointerWarp
                | limen_window_manager_v1::Capabilities::WheelBindings
                | limen_window_manager_v1::Capabilities::CaptureState)
                .bits()
        )
    );
    assert!(c.state.wm.is_bound());
}

/// The window manager's socket serves one process at a time: a program of
/// another process that connects while the window manager runs is not
/// served (it cannot even read the registry) until the window manager is
/// gone.
#[test]
fn another_process_waits_on_the_window_manager_socket() {
    let mut c = Compositor::start_fallback("wm-socket-process");
    let wm = c.connect_wm();
    c.run_until("the first update", |c| c.wm(wm).state.updates >= 1);
    let wm_display = c.state.wm_socket_name.clone();
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_stub-client"));
    command
        .args(["--window", "intruder=ff00ff"])
        .env("XDG_RUNTIME_DIR", c.runtime_dir())
        .env("WAYLAND_DISPLAY", &wm_display)
        .env_remove("WAYLAND_SOCKET");
    c.spawn_process(command);
    c.run_for(Duration::from_millis(300));
    assert_eq!(
        c.state.scene.toplevels().count(),
        0,
        "a program of another process was served"
    );
    assert!(c.state.wm.is_bound());
    // The window manager goes: the waiting program is served.
    c.disconnect_wm(wm);
    c.run_until("the waiting program's window", |c| {
        c.state.scene.toplevels().count() == 1
    });
}

/// (h) Opacity, scale and a rounded clip, at sampled pixels.
#[test]
fn opacity_scale_and_clip_render() {
    let mut c = Compositor::start("wm-looks");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        if let Some(index) = wm.window_index("faded") {
            let node = wm.node(index, qh);
            node.set_position(100, 100);
            node.set_opacity(0.5);
            wm.propose(index, 400, 200);
        }
        if let Some(index) = wm.window_index("small") {
            let node = wm.node(index, qh);
            node.set_position(600, 100);
            node.set_scale(0.5);
            wm.propose(index, 400, 200);
        }
        if let Some(index) = wm.window_index("round") {
            let node = wm.node(index, qh);
            node.set_position(100, 400);
            node.set_clip(0, 0, 400, 200, 50.0, 50.0, 0.0, 20.0);
            wm.propose(index, 400, 200);
        }
    }));
    c.spawn_client(&[
        "--window",
        "faded=ff0000",
        "--window",
        "small=0000ff",
        "--window",
        "round=00ff00",
    ]);
    c.wait_for_windows(&["faded", "small", "round"]);
    let frame = c.frame();
    c.save(&frame, "frame");

    // Half opacity: red and the background mixed in linear light.
    let mix = |fg: u8, bg: u8| {
        let fg = srgb_to_linear(f32::from(fg) / 255.0);
        let bg = srgb_to_linear(f32::from(bg) / 255.0);
        (linear_to_srgb(fg * 0.5 + bg * 0.5) * 255.0).round() as u8
    };
    let b = bg();
    let expected = [mix(255, b[0]), mix(0, b[1]), mix(0, b[2])];
    assert_pixel(&frame, 300, 200, expected, 2);

    // Half scale around the top-left corner: 200x100 at (600, 100).
    assert_pixel(&frame, 600, 100, BLUE, 1);
    assert_pixel(&frame, 799, 199, BLUE, 1);
    assert_pixel(&frame, 801, 150, bg(), 1);
    assert_pixel(&frame, 700, 201, bg(), 1);

    // Clip with radii 50 (top-left, top-right), 0 (bottom-right), 20
    // (bottom-left).
    assert_pixel(&frame, 300, 500, GREEN, 1);
    assert_pixel(&frame, 101, 401, bg(), 1);
    assert_pixel(&frame, 498, 401, bg(), 1);
    assert_pixel(&frame, 499, 599, GREEN, 1);
    assert_pixel(&frame, 101, 598, bg(), 1);
    assert_pixel(&frame, 115, 585, GREEN, 1);
    assert_pixel(&frame, 300, 400, GREEN, 1);
}

/// (i) A decoration surface is drawn with its window, below it at its
/// offset, and moves with it.
#[test]
fn decoration_is_drawn_with_its_window_and_moves_with_it() {
    let mut c = Compositor::start("wm-decoration");
    let wm = c.connect_wm();
    let x = Rc::new(Cell::new(200));
    let decorated = Rc::new(Cell::new(false));
    let (policy_x, policy_decorated) = (x.clone(), decorated.clone());
    let keep = Rc::new(RefCell::new(Vec::new()));
    let policy_keep = keep.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (policy_x.get(), 200, 400, 300));
        let Some(index) = wm.window_index("red") else {
            return;
        };
        if !policy_decorated.get() {
            policy_decorated.set(true);
            let (surface, buffer) = wm.solid_surface(qh, (420, 320), YELLOW);
            let decoration = wm.windows[index].object.get_decoration(
                &surface,
                limen_decoration_v1::Placement::Below,
                qh,
                Tag,
            );
            decoration.set_offset(-10, -10);
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, 420, 320);
            surface.commit();
            policy_keep.borrow_mut().push((surface, decoration));
        }
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "before");
    assert_pixel(&frame, 195, 195, YELLOW, 1);
    assert_pixel(&frame, 605, 505, YELLOW, 1);
    assert_pixel(&frame, 400, 350, RED, 1);
    assert_pixel(&frame, 185, 195, bg(), 1);

    x.set(600);
    c.wm(wm).request_update();
    c.run_until("red to move", |c| {
        c.window_geometry("red").loc == (600, 200).into()
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "after");
    assert_pixel(&frame, 595, 195, YELLOW, 1);
    assert_pixel(&frame, 800, 350, RED, 1);
    assert_pixel(&frame, 195, 195, bg(), 1);
    assert_pixel(&frame, 400, 350, bg(), 1);
    drop(keep);
}

/// A commit with a new size is held until the window manager has finished
/// the update that reported the new dimensions: while it works, the old
/// buffer stays on screen.
#[test]
fn a_resized_buffer_waits_for_the_update_that_reports_it() {
    let mut c = Compositor::start_with("wm-resize-hold", |o| {
        // Long enough that only the update can release it.
        o.hold_timeouts.buffer = Duration::from_secs(20);
    });
    let wm = c.connect_wm();
    let width = Rc::new(Cell::new(300));
    let policy_width = width.clone();
    let held = Rc::new(Cell::new(false));
    let policy_held = held.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 0, policy_width.get(), 200));
        // Keep the update that reports the new size open.
        let reported = wm
            .window_index("red")
            .and_then(|i| wm.windows[i].dimensions);
        if !policy_held.get() && reported == Some((600, 200)) {
            policy_held.set(true);
            wm.auto_finish = false;
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    assert_eq!(c.window_geometry("red").size, (300, 200).into());

    width.set(600);
    c.wm(wm).request_update();
    wait_for_line(&mut c, client, "configure red 600 200");
    // The next update reports the new size; it stays open.
    c.run_until("the dimensions", |c| {
        c.wm(wm).state.window("red").dimensions == Some((600, 200)) && c.wm(wm).state.in_update
    });
    c.run_for(Duration::from_millis(200));
    c.settle();
    assert_eq!(
        c.state
            .scene
            .node(c.window_id("red"))
            .unwrap()
            .committed_size(),
        (300, 200).into()
    );
    let frame = c.frame();
    assert_pixel(&frame, 450, 100, bg(), 1);

    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    c.run_until("the new size", |c| {
        c.window_geometry("red").size == (600, 200).into()
    });
    c.settle();
    let frame = c.frame();
    assert_pixel(&frame, 450, 100, RED, 1);
}

/// A drag: a pointer binding starts a pointer operation and direct mode,
/// the window follows the pointer's motion exactly, and on release a spring
/// takes over from the last direct position with the pointer's velocity.
#[test]
fn pointer_binding_drags_a_window_in_direct_mode() {
    #[derive(Default)]
    struct Drag {
        handled_presses: u32,
        start: Option<(f64, f64)>,
        dragging: bool,
        released: bool,
    }
    let mut c = Compositor::start("wm-drag");
    let wm = c.connect_wm();
    let drag = Rc::new(RefCell::new(Drag::default()));
    let policy_drag = drag.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("red") else {
            return;
        };
        if wm.windows[index].node.is_none() {
            wm.place("red", qh, (100, 100, 300, 200));
        }
        if wm.pointer_bindings.is_empty() {
            const BTN_LEFT: u32 = 0x110;
            let object = wm.seats[0].object.get_pointer_binding(
                BTN_LEFT,
                limen_seat_v1::Modifiers::Mod4,
                qh,
                Tag,
            );
            object.enable();
            wm.pointer_bindings.push(WmPointerBinding {
                object,
                pressed: 0,
                released: 0,
                pressed_on: None,
            });
        }
        let node = wm.node(index, qh);
        let mut drag = policy_drag.borrow_mut();
        if wm.pointer_bindings[0].pressed > drag.handled_presses {
            drag.handled_presses = wm.pointer_bindings[0].pressed;
            wm.seats[0].object.start_pointer_op();
            node.begin_direct();
            drag.dragging = true;
        }
        if drag.start.is_none() {
            drag.start = wm.direct_started.first().copied();
        }
        if let (true, Some((x, y)), Some((dx, dy))) =
            (drag.dragging, drag.start, wm.pointer_op_motion)
        {
            node.set_direct_position(x + dx, y + dy);
            if let Some((vx, vy)) = wm.pointer_op_release.take() {
                // Land where the pointer let go.
                node.set_motion_spring(Property::Position, 600.0, 1.0);
                node.set_position((x + dx).round() as i32, (y + dy).round() as i32);
                node.end_direct(vx, vy);
                wm.seats[0].object.end_pointer_op();
                drag.dragging = false;
                drag.released = true;
            }
        }
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);

    const KEY_LEFTMETA: u32 = 125;
    const BTN_LEFT: u32 = 0x110;
    c.state.pointer_to(150.0, 150.0);
    c.state.key(KEY_LEFTMETA, true);
    c.state.button(BTN_LEFT, true);
    c.run_until("direct mode", |_| drag.borrow().start.is_some());
    assert_eq!(drag.borrow().start, Some((100.0, 100.0)));
    // The press said what was under the pointer, and where it was.
    {
        let state = &c.wm(wm).state;
        let (window, x, y) = state.pointer_bindings[0].pressed_on.clone().unwrap();
        assert_eq!(window.as_ref(), Some(&state.window("red").object));
        assert_eq!((x, y), (150.0, 150.0));
    }

    c.state.pointer_to(200.0, 180.0);
    c.run_until("the window to follow", |c| {
        c.window_geometry("red").loc == (150, 130).into()
    });
    c.state.pointer_to(250.0, 200.0);
    c.run_until("the window to follow", |c| {
        c.window_geometry("red").loc == (200, 150).into()
    });
    c.state.button(BTN_LEFT, false);
    c.state.key(KEY_LEFTMETA, false);
    c.run_until("the release", |_| drag.borrow().released);
    c.run_until("the binding release", |c| {
        c.wm(wm).state.pointer_bindings[0].released == 1
    });
    c.settle();
    assert_eq!(c.window_geometry("red").loc, (200, 150).into());
    let frame = c.frame();
    assert_pixel(&frame, 350, 250, RED, 1);
    assert_pixel(&frame, 150, 120, bg(), 1);
}

/// A shell surface of the window manager is placed through its node, on top
/// of the stacking order when its node is made.
#[test]
fn shell_surface_is_placed_through_its_node() {
    let mut c = Compositor::start("wm-shell");
    let wm = c.connect_wm();
    let keep = Rc::new(RefCell::new(Vec::new()));
    let policy_keep = keep.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (100, 100, 400, 300));
        if policy_keep.borrow().is_empty() && wm.window_index("red").is_some() {
            let (surface, buffer) = wm.solid_surface(qh, (200, 100), YELLOW);
            let shell = wm.manager().get_shell_surface(&surface, qh, Tag);
            let node = shell.get_node(qh, Tag);
            node.set_position(300, 250);
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, 200, 100);
            surface.commit();
            policy_keep.borrow_mut().push((surface, shell, node));
        }
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.run_until("the shell surface", |c| {
        c.state.scene.shells().any(|s| s.is_visible())
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    assert_pixel(&frame, 350, 300, YELLOW, 1);
    assert_pixel(&frame, 499, 349, YELLOW, 1);
    assert_pixel(&frame, 200, 200, RED, 1);
    assert_pixel(&frame, 550, 300, bg(), 1);
    drop(keep);
}

/// Update-state requests outside an update are the `sequence_order` error.
#[test]
fn update_state_outside_an_update_is_an_error() {
    let mut c = Compositor::start("wm-sequence");
    let wm = c.connect_wm();
    c.run_until("the first update", |c| c.wm(wm).state.updates >= 1);
    c.wm(wm).state.manager().update_finish();
    c.run_until("the protocol error", |c| {
        c.wm(wm).conn.protocol_error().is_some()
    });
    let error = c.wm(wm).conn.protocol_error().unwrap();
    assert_eq!(
        error.code,
        limen_window_manager_v1::Error::SequenceOrder as u32
    );
    c.run_until("limen to drop the window manager", |c| {
        !c.state.wm.is_bound()
    });
}

/// A window manager that does not finish an update in time is disconnected
/// with `unresponsive`; windows stay.
#[test]
fn unresponsive_window_manager_is_disconnected() {
    let mut c = Compositor::start_with("wm-unresponsive", |o| {
        o.hold_timeouts.unresponsive = Duration::from_millis(300);
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.wm(wm).state.auto_finish = false;
    c.wm(wm).request_update();
    c.run_until("the update to start", |c| c.wm(wm).state.in_update);
    let started = std::time::Instant::now();
    c.run_until("the protocol error", |c| {
        c.wm(wm).conn.protocol_error().is_some()
    });
    let error = c.wm(wm).conn.protocol_error().unwrap();
    assert_eq!(
        error.code,
        limen_window_manager_v1::Error::Unresponsive as u32
    );
    // The first look, halfway, only warns.
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "ended after {:?}, before the timeout",
        started.elapsed()
    );
    assert!(!c.state.wm.is_bound());
    c.settle();
    assert_pixel(&c.frame(), 250, 200, RED, 1);
}

/// Found in a soak run: a window manager that keeps working on an update (here:
/// a request every 100 ms) is not disconnected after the unresponsive
/// timeout, only once it stops (a timeout after its last sign of life), or
/// at the cap of `UNRESPONSIVE_CAP` timeouts.
#[test]
fn a_slow_window_manager_keeps_its_connection_while_it_works() {
    use limen::protocol::wm::UNRESPONSIVE_CAP;
    const TIMEOUT: Duration = Duration::from_millis(400);
    let mut c = Compositor::start_with("wm-slow", |o| {
        o.hold_timeouts.unresponsive = TIMEOUT;
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.wm(wm).state.auto_finish = false;
    c.wm(wm).request_update();
    c.run_until("the update to start", |c| c.wm(wm).state.in_update);
    let started = std::time::Instant::now();
    // Busy for three timeouts, with a request now and then.
    let mut x = 100;
    while started.elapsed() < TIMEOUT * 3 {
        x += 1;
        let qh = c.wm(wm).qh();
        c.wm(wm).state.place("red", &qh, (x, 100, 300, 200));
        c.run_for(Duration::from_millis(100));
        assert!(
            c.wm(wm).conn.protocol_error().is_none(),
            "disconnected after {:?} while sending requests",
            started.elapsed()
        );
    }
    // Then nothing: disconnected about a timeout later.
    let quiet = std::time::Instant::now();
    c.run_until("the protocol error", |c| {
        c.wm(wm).conn.protocol_error().is_some()
    });
    let error = c.wm(wm).conn.protocol_error().unwrap();
    assert_eq!(
        error.code,
        limen_window_manager_v1::Error::Unresponsive as u32
    );
    let waited = quiet.elapsed();
    assert!(
        waited >= TIMEOUT / 2 && waited < TIMEOUT * 3,
        "disconnected {waited:?} after its last request"
    );

    // A window manager that never stops sending but never finishes goes at
    // the cap.
    let wm = c.connect_wm();
    c.wm(wm).state.auto_finish = false;
    c.wm(wm).request_update();
    c.run_until("the update to start", |c| c.wm(wm).state.in_update);
    let started = std::time::Instant::now();
    let cap = TIMEOUT * UNRESPONSIVE_CAP;
    while c.wm(wm).conn.protocol_error().is_none() {
        assert!(started.elapsed() < cap * 2, "never disconnected");
        x += 1;
        let qh = c.wm(wm).qh();
        c.wm(wm).state.place("red", &qh, (x, 100, 300, 200));
        c.run_for(Duration::from_millis(100));
    }
    assert!(
        started.elapsed() >= cap - TIMEOUT / 2,
        "disconnected after {:?}, before the cap of {cap:?}",
        started.elapsed()
    );
}

/// Waits until nothing moves and every change is drawn, then checks that
/// no frame is drawn while nothing changes (found in a soak run).
fn assert_rests(c: &mut Compositor, what: &str) {
    c.run_until(&format!("rest after {what}"), |c| {
        !c.state.scene.is_moving() && c.state.is_settled()
    });
    let frames = c.state.stats.rendered;
    c.run_for(Duration::from_millis(300));
    assert_eq!(
        c.state.stats.rendered, frames,
        "frames drawn with nothing changing after {what}"
    );
    let motion = &c.state.debug_state()["motion"];
    assert_eq!(motion["moving"], false, "{what}: {motion}");
    assert_eq!(motion["unseen_frames"], 0, "{what}: {motion}");
}

/// Found in a soak run: a motion that shows nothing (a window crawling off
/// every output) ends instead of waking limen every frame; the debug state
/// says so.
#[test]
fn motion_that_shows_nothing_ends() {
    let mut c = Compositor::start("wm-unseen-motion");
    let wm = c.connect_wm();
    let target = Rc::new(Cell::new(100));
    let policy_target = target.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("red") else {
            return;
        };
        let node = wm.node(index, qh);
        // Soft: it would take minutes to settle 10000 px away.
        node.set_motion_spring(Property::Position, 0.5, 1.0);
        node.set_position(policy_target.get(), 100);
        wm.propose(index, 300, 200);
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    target.set(10_000);
    let started = std::time::Instant::now();
    c.wm(wm).request_update();
    c.run_until("the window to start moving", |c| c.state.scene.is_moving());
    assert_rests(&mut c, "a motion off every output");
    assert!(
        started.elapsed() < limen::motion::target::MAX_MOTION,
        "it ran until the motion limit"
    );
    assert!(c.state.stats.motions_ended_unseen >= 1);
    assert_eq!(c.window_geometry("red").loc.x, 10_000, "not on its target");
}

/// Found in a soak run: a move cut short (the window manager gone mid-motion
/// or mid-drag, the client gone mid-motion) leaves nothing moving or held,
/// and no frames drawn after it.
#[test]
fn interrupted_moves_come_to_rest() {
    const KEY_LEFTMETA: u32 = 125;
    const BTN_LEFT: u32 = 0x110;
    let mut c = Compositor::start("wm-interrupted");
    let start_wm = |c: &mut Compositor, x: Rc<Cell<i32>>, drag: bool| {
        let wm = c.connect_wm();
        c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
            for app_id in ["red", "blue"] {
                let Some(index) = wm.window_index(app_id) else {
                    continue;
                };
                let node = wm.node(index, qh);
                node.set_motion_spring(Property::Position, 20.0, 1.0);
                let y = if app_id == "red" { 100 } else { 400 };
                node.set_position(x.get(), y);
                wm.propose(index, 300, 200);
            }
            if drag && wm.pointer_bindings.is_empty() {
                let object = wm.seats[0].object.get_pointer_binding(
                    BTN_LEFT,
                    limen_seat_v1::Modifiers::Mod4,
                    qh,
                    Tag,
                );
                object.enable();
                wm.pointer_bindings.push(WmPointerBinding {
                    object,
                    pressed: 0,
                    released: 0,
                    pressed_on: None,
                });
            }
            if drag && wm.pointer_bindings[0].pressed > 0 && wm.direct_started.is_empty() {
                wm.seats[0].object.start_pointer_op();
                if let Some(index) = wm.window_index("red") {
                    wm.node(index, qh).begin_direct();
                }
            }
        }));
        wm
    };
    let x = Rc::new(Cell::new(100));
    let wm = start_wm(&mut c, x.clone(), false);
    let client = c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows_shown(&["red", "blue"]);

    // The window manager goes while its windows are on their way.
    x.set(800);
    c.wm(wm).request_update();
    c.run_until("the move to start", |c| c.state.scene.is_moving());
    c.disconnect_wm(wm);
    assert_rests(&mut c, "the window manager went mid-motion");

    // The client goes while its windows are on their way.
    let x = Rc::new(Cell::new(100));
    let wm = start_wm(&mut c, x.clone(), false);
    c.settle();
    x.set(700);
    c.wm(wm).request_update();
    c.run_until("the move to start", |c| c.state.scene.is_moving());
    c.client(client).terminate();
    c.run_until("the windows to go", |c| {
        c.state.scene.toplevels().count() == 0
    });
    assert_rests(&mut c, "the client went mid-motion");
    c.disconnect_wm(wm);
    c.run_until("the window manager to go", |c| !c.state.wm.is_bound());

    // The window manager goes in the middle of a drag.
    let x = Rc::new(Cell::new(100));
    let wm = start_wm(&mut c, x, true);
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    c.state.pointer_to(150.0, 150.0);
    c.state.key(KEY_LEFTMETA, true);
    c.state.button(BTN_LEFT, true);
    c.run_until("the drag", |c| c.state.input.pointer_op.is_some());
    c.state.pointer_to(300.0, 250.0);
    c.run_for(Duration::from_millis(50));
    c.disconnect_wm(wm);
    c.run_until("the window manager to go", |c| !c.state.wm.is_bound());
    assert!(
        c.state.input.pointer_op.is_none(),
        "the drag outlived its window manager"
    );
    c.state.button(BTN_LEFT, false);
    c.state.key(KEY_LEFTMETA, false);
    assert_rests(&mut c, "the window manager went mid-drag");
}

/// Found in a soak run: an output plugged in while the window manager was busy
/// sent it more than its socket took, and wayland-backend's 4 KiB queue per
/// client then disconnected it (no protocol error, a broken pipe). Here the
/// window manager does not read while limen sends it one large update (64
/// windows with long names, a new output); it must keep its connection and
/// get all of it once it reads again.
#[test]
fn a_window_manager_that_reads_late_loses_nothing() {
    let mut c = Compositor::start("wm-late-reader");
    let wm = c.connect_wm();
    c.wm(wm).state.auto_finish = false;
    c.wm(wm).request_update();
    c.run_until("an update", |c| c.wm(wm).state.in_update);
    // While it is in that update, the changes pile up in limen.
    let names: Vec<String> = (0..64)
        .map(|i| format!("w{i:02}-{}", "x".repeat(1900)))
        .collect();
    // Eight clients of eight windows: one client's own requests must fit in
    // its socket.
    for chunk in names.chunks(8) {
        let mut args = Vec::new();
        for name in chunk {
            args.push("--window".to_string());
            args.push(format!("{name}=ff0000"));
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        c.spawn_client(&args);
    }
    c.run_until("64 windows", |c| c.state.scene.toplevels().count() == 64);
    c.state
        .headless_add_output("1024x768@1.5:name=HEADLESS-2".parse().unwrap())
        .unwrap();
    // It finishes, and then reads nothing for a while: limen sends the whole
    // pile (about 260 KB) into a socket that takes less.
    c.wm(wm).finish_update();
    let mut sleeping = c.wms[wm].take();
    c.run_for(Duration::from_millis(500));
    assert!(c.state.wm.is_bound(), "the window manager was disconnected");
    c.wms[wm] = sleeping.take();
    c.wm(wm).state.auto_finish = true;
    let known = |c: &mut Compositor| -> Vec<String> {
        c.wm(wm)
            .state
            .windows
            .iter()
            .filter(|w| !w.closed)
            .filter_map(|w| w.app_id.clone())
            .collect()
    };
    c.run_until("every window to reach the window manager", |c| {
        known(c).len() == 64
    });
    assert!(c.wm(wm).conn.protocol_error().is_none());
    assert!(c.state.wm.is_bound());
    let known = known(&mut c);
    for name in &names {
        assert!(known.contains(name), "{} is missing", &name[..4]);
    }
}

/// The hold time of a window's new buffer counts from the update that
/// reports it, not from the commit: a window that commits while the window
/// manager is busy in an earlier update (redrawing a frame, under load)
/// still has its buffer held for the whole hold time of the update that
/// reports it.
#[test]
fn a_held_buffer_waits_for_its_update_also_after_a_busy_one() {
    let mut c = Compositor::start_with("wm-resize-busy", |o| {
        o.hold_timeouts.buffer = Duration::from_millis(300);
    });
    let wm = c.connect_wm();
    let width = Rc::new(Cell::new(300));
    let policy_width = width.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 0, policy_width.get(), 200));
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    let id = c.window_id("red");
    let committed = |c: &Compositor| c.state.scene.node(id).unwrap().committed_size();

    // The new size goes out with an update; right after it the window
    // manager is busy in another one when the client commits.
    c.wm(wm).state.auto_finish = false;
    width.set(600);
    c.wm(wm).request_update();
    c.run_until("the update with the new size", |c| c.wm(wm).state.in_update);
    c.wm(wm).finish_update();
    c.wm(wm).request_update();
    c.run_until("a busy update", |c| c.wm(wm).state.in_update);
    wait_for_line(&mut c, client, "configure red 600 200");
    c.run_until("the commit, held", |c| {
        c.state.scene.node(id).unwrap().latest_size == Some((600, 200).into())
    });
    let committed_at = std::time::Instant::now();
    c.run_for(Duration::from_millis(250));
    c.wm(wm).finish_update();
    // The update that reports the size; the window manager takes 200 ms.
    c.run_until("the dimensions", |c| {
        c.wm(wm).state.window("red").dimensions == Some((600, 200)) && c.wm(wm).state.in_update
    });
    c.run_for(Duration::from_millis(200));
    assert!(committed_at.elapsed() > Duration::from_millis(400));
    assert_eq!(
        committed(&c),
        (300, 200).into(),
        "released before its update was finished"
    );
    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    c.run_until("the new size", |c| committed(c) == (600, 200).into());
}

/// The same for a new window's initial configure: it is
/// held for the configure hold time from the update that announces the
/// window, not from the window's initial commit, so a window manager busy
/// in an earlier update still places it before its first configure.
#[test]
fn an_initial_configure_waits_for_its_update_also_after_a_busy_one() {
    let mut c = Compositor::start_with("wm-configure-busy", |o| {
        o.hold_timeouts.configure = Duration::from_millis(300);
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 640, 360));
    }));
    // Busy in an update when the window appears.
    c.wm(wm).state.auto_finish = false;
    c.wm(wm).request_update();
    c.run_until("a busy update", |c| c.wm(wm).state.in_update);
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.run_until("the window, its configure held", |c| {
        c.state.scene.toplevels().count() == 1
    });
    let created = std::time::Instant::now();
    c.run_for(Duration::from_millis(250));
    c.wm(wm).finish_update();
    // The update that announces the window; the window manager takes 200 ms.
    c.run_until("the window announced", |c| {
        c.wm(wm).state.window_index("red").is_some() && c.wm(wm).state.in_update
    });
    c.run_for(Duration::from_millis(200));
    assert!(created.elapsed() > Duration::from_millis(400));
    assert!(
        !c.client(client)
            .lines()
            .iter()
            .any(|l| l.starts_with("configure red")),
        "configured before its update was finished: {:?}",
        c.client(client).lines()
    );
    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    wait_for_line(&mut c, client, "configure red 640 360");
}

/// A new window's first picture waits for the update that reports it to
/// finish, past the buffer hold time (here 500 ms of a window manager
/// drawing the window's frame on a loaded machine, against 300): the window
/// is not on screen yet, and shown in the middle of that update it was
/// shown without the frame the window manager was still drawing (metator's
/// invariant I-T4). It still goes on screen
/// once the update finishes, and at most four hold times after its commit
/// for a window manager stuck in it.
#[test]
fn a_new_windows_first_picture_waits_for_its_update_to_finish() {
    let mut c = Compositor::start_with("wm-first-picture", |o| {
        o.hold_timeouts.buffer = Duration::from_millis(300);
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 640, 360));
        let reported = wm
            .window_index("red")
            .and_then(|i| wm.windows[i].dimensions);
        if reported.is_some() {
            // The window manager takes its time with this one.
            wm.auto_finish = false;
        }
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.run_until("the update that reports the first picture", |c| {
        let st = &c.wm(wm).state;
        st.window_index("red")
            .is_some_and(|i| st.windows[i].dimensions.is_some())
            && st.in_update
    });
    let id = c.window_id("red");
    c.run_for(Duration::from_millis(500));
    assert!(
        !c.state.scene.node(id).unwrap().mapped,
        "the first picture was shown before its update was finished"
    );
    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    c.run_until("the window shown", |c| {
        c.state.scene.node(id).unwrap().mapped
    });
}

/// A held buffer is shown after the hold timeout even if the window manager
/// never finishes the update that reported it.
#[test]
fn a_held_buffer_shows_after_the_timeout() {
    let mut c = Compositor::start_with("wm-resize-timeout", |o| {
        o.hold_timeouts.buffer = Duration::from_millis(200);
    });
    let wm = c.connect_wm();
    let width = Rc::new(Cell::new(300));
    let policy_width = width.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 0, policy_width.get(), 200));
        let reported = wm
            .window_index("red")
            .and_then(|i| wm.windows[i].dimensions);
        if reported == Some((600, 200)) {
            // Never finish this one.
            wm.auto_finish = false;
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    width.set(600);
    c.wm(wm).request_update();
    wait_for_line(&mut c, client, "configure red 600 200");
    c.run_until("the update that stays open", |c| {
        c.wm(wm).state.window("red").dimensions == Some((600, 200))
    });
    assert!(c.wm(wm).state.in_update);
    c.run_until("the new size", |c| {
        c.window_geometry("red").size == (600, 200).into()
    });
    assert!(
        c.wm(wm).state.in_update,
        "the update was finished after all"
    );
    c.settle();
    assert_pixel(&c.frame(), 450, 100, RED, 1);
}

/// A window focused in the update that announces it is activated in its
/// first configure, but gets the keyboard only once it has mapped: no
/// `wl_keyboard.enter` before the surface has been configured and shown.
#[test]
fn keyboard_focus_waits_for_the_window_to_map() {
    let mut c = Compositor::start("wm-focus-map");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("red") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    wait_for_line(&mut c, client, "keyboard-enter red");
    let lines = c.client(client).lines();
    let at = |line: &str| lines.iter().position(|l| l.starts_with(line));
    let configure = at("configure red").expect("a configure");
    let enter = at("keyboard-enter red").expect("keyboard enter");
    assert!(
        configure < enter,
        "keyboard enter before the first configure: {lines:?}"
    );
}

/// A node is new state for the window manager that makes it: a window the
/// previous window manager hid is shown again when the next one takes its
/// node (`get_node` keeps position, size, scale, opacity, clip and
/// stacking, not the hidden state).
#[test]
fn a_new_node_shows_a_window_the_previous_window_manager_hid() {
    let mut c = Compositor::start("wm-restart-hidden");
    let first = c.connect_wm();
    c.wm(first).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
        wm.place("blue", qh, (600, 100, 300, 200));
        if let Some(index) = wm.window_index("blue") {
            wm.node(index, qh).hide();
        }
    }));
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red"]);
    c.run_until("blue to be hidden", |c| {
        c.state
            .scene
            .toplevels()
            .any(|n| n.app_id().as_deref() == Some("blue") && n.mapped && n.props.hidden)
    });
    c.disconnect_wm(first);
    c.run_until("limen to notice", |c| !c.state.wm.is_bound());
    c.settle();
    assert_pixel(&c.frame(), 750, 200, bg(), 1);

    let second = c.connect_wm();
    c.wm(second).state.policy = Some(Box::new(|wm, qh| {
        for index in 0..wm.windows.len() {
            wm.node(index, qh);
        }
    }));
    c.run_until("the nodes", |c| {
        let state = &c.wm(second).state;
        state.windows.len() == 2
            && state.windows.iter().all(|w| w.node.is_some())
            && !state.in_update
    });
    c.settle();
    let frame = c.frame();
    assert_pixel(&frame, 250, 200, RED, 1);
    assert_pixel(&frame, 750, 200, BLUE, 1);
}

/// A window manager that takes over learns what the previous one left: the
/// stacking order (window events bottom to top), each placed window's node
/// (`current_node`, `current_clip`) and the focused window. Taking the
/// nodes without any request changes nothing on screen but the hidden
/// window, which comes back shown.
#[test]
fn a_new_window_manager_learns_stacking_nodes_and_focus() {
    let mut c = Compositor::start("wm-takeover");
    let first = c.connect_wm();
    c.wm(first).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
        wm.place("blue", qh, (600, 100, 300, 200));
        wm.place("green", qh, (350, 400, 300, 200));
    }));
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--window",
        "blue=0000ff",
        "--window",
        "green=00ff00",
    ]);
    c.wait_for_windows(&["red", "blue", "green"]);

    // Restack, hide, fade, clip and focus, in one update.
    c.wm(first).state.policy = Some(Box::new(|wm, qh| {
        let red = wm.window_index("red").unwrap();
        let blue = wm.window_index("blue").unwrap();
        let green = wm.window_index("green").unwrap();
        let red_node = wm.node(red, qh);
        red_node.place_top();
        red_node.set_clip(0, 0, 300, 200, 12.0, 12.0, 0.0, 0.0);
        wm.node(blue, qh).set_opacity(0.5);
        wm.node(green, qh).hide();
        let window = wm.windows[blue].object.clone();
        wm.seats[0].object.focus_window(&window);
    }));
    c.wm(first).request_update();
    c.run_until("the first window manager's changes", |c| {
        let green = c.window_id("green");
        c.state.scene.props(green).is_some_and(|p| p.hidden) && !c.wm(first).state.in_update
    });
    c.settle();
    let stacking: Vec<NodeId> = ["blue", "green", "red"].map(|a| c.window_id(a)).to_vec();
    assert_eq!(c.state.scene.stacking(), &stacking[..]);

    c.disconnect_wm(first);
    c.run_until("limen to notice", |c| !c.state.wm.is_bound());
    c.settle();

    let second = c.connect_wm();
    c.run_until("the first update", |c| c.wm(second).state.updates >= 1);
    {
        let state = &c.wm(second).state;
        // Window events in stacking order, bottom to top.
        let order: Vec<_> = state
            .windows
            .iter()
            .map(|w| w.app_id.clone().unwrap())
            .collect();
        assert_eq!(order, ["blue", "green", "red"]);
        // What is kept of each node: targets, box following the content.
        assert_eq!(
            state.window("red").current,
            Some((100, 100, 0, 0, 1.0, 1.0, 1))
        );
        assert_eq!(
            state.window("red").current_clip,
            Some((0, 0, 300, 200, [12.0, 12.0, 0.0, 0.0]))
        );
        assert_eq!(
            state.window("blue").current,
            Some((600, 100, 0, 0, 1.0, 0.5, 1))
        );
        assert_eq!(state.window("blue").current_clip, None);
        assert_eq!(
            state.window("green").current,
            Some((350, 400, 0, 0, 1.0, 1.0, 0))
        );
        // The focused window.
        let focused = state.seats[0]
            .focused_window
            .clone()
            .expect("focused_window was sent");
        assert_eq!(focused.as_ref(), Some(&state.window("blue").object));
    }

    // Taking every node in announcement order changes neither the places
    // nor the stacking; the hidden window is shown again.
    c.wm(second).state.policy = Some(Box::new(|wm, qh| {
        for index in 0..wm.windows.len() {
            wm.node(index, qh);
        }
    }));
    c.wm(second).request_update();
    c.run_until("the nodes", |c| {
        c.wm(second).state.windows.iter().all(|w| w.node.is_some()) && !c.wm(second).state.in_update
    });
    c.settle();
    assert_eq!(c.state.scene.stacking(), &stacking[..]);
    assert_eq!(c.window_geometry("red").loc, (100, 100).into());
    assert_eq!(c.window_geometry("green").loc, (350, 400).into());
    let green = c.window_id("green");
    assert!(!c.state.scene.props(green).unwrap().hidden);
    let frame = c.frame();
    assert_pixel(&frame, 500, 500, GREEN, 1);
}

/// A window object the window manager destroys before `closed` is not
/// announced again to it; the window stays where it is.
#[test]
fn a_window_destroyed_early_is_not_announced_again() {
    let mut c = Compositor::start("wm-destroy-early");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    let windows_before = c.wm(wm).state.windows.len();
    c.wm(wm).state.policy = None;
    let object = c.wm(wm).state.window("red").object.clone();
    object.destroy();
    c.wm(wm).request_update();
    let updates = c.wm(wm).state.updates;
    c.run_until("an update after the destroy", |c| {
        c.wm(wm).state.updates > updates
    });
    c.run_for(Duration::from_millis(50));
    assert_eq!(
        c.wm(wm).state.windows.len(),
        windows_before,
        "the window was announced again"
    );
    assert_eq!(c.window_geometry("red").loc, (100, 100).into());
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

/// Destroying a node object in direct mode ends the direct mode, as
/// `end_direct` would: the node moves to the position target that was
/// stored meanwhile.
#[test]
fn destroying_a_node_in_direct_mode_ends_it() {
    let mut c = Compositor::start("wm-node-destroy-direct");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        let red = wm.window_index("red").unwrap();
        let node = wm.node(red, qh);
        node.begin_direct();
        // Stored, not moved to, while the position is direct.
        node.set_position(400, 100);
    }));
    c.wm(wm).request_update();
    let id = c.window_id("red");
    c.run_until("direct mode", |c| {
        c.state.scene.props(id).is_some_and(|p| p.direct) && !c.wm(wm).state.in_update
    });
    c.wm(wm).state.policy = None;
    c.settle();
    assert_eq!(c.window_geometry("red").loc, (100, 100).into());

    let index = c.wm(wm).state.window_index("red").unwrap();
    let node = c.wm(wm).state.windows[index].node.take().unwrap();
    node.destroy();
    let _ = c.wm(wm).queue.flush();
    c.run_until("direct mode to end", |c| {
        c.state.scene.props(id).is_some_and(|p| !p.direct)
    });
    c.run_until("red to reach its target", |c| {
        c.window_geometry("red").loc == (400, 100).into()
    });
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

/// Pointer tracking: with `windows`, a change of the window under the
/// pointer starts an update and is reported with `pointer_window`; the
/// background is null; moving within one window reports nothing. Without
/// it nothing is reported.
#[test]
fn pointer_tracking_reports_the_window_under_the_pointer() {
    let mut c = Compositor::start("wm-pointer-tracking");
    let wm = c.connect_wm();
    let track = Rc::new(Cell::new(false));
    let policy_track = track.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 100, 400, 300));
        wm.place("blue", qh, (600, 100, 400, 300));
        if policy_track.replace(false) {
            wm.seats[0]
                .object
                .set_pointer_tracking(limen_seat_v1::PointerTracking::Windows);
        }
    }));
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);
    c.state.pointer_to(100.0, 200.0);
    c.run_for(Duration::from_millis(50));
    assert!(c.wm(wm).state.seats[0].pointer_windows.is_empty());

    // Switching it on reports the window under the pointer at once.
    track.set(true);
    c.wm(wm).request_update();
    c.run_until("red under the pointer", |c| {
        c.wm(wm).state.seats[0].pointer_windows.len() == 1
    });
    let red = c.wm(wm).state.window("red").object.clone();
    let blue = c.wm(wm).state.window("blue").object.clone();
    assert_eq!(
        c.wm(wm).state.seats[0].pointer_windows[0].as_ref(),
        Some(&red)
    );

    // A move within red: nothing, and no update.
    let updates = c.wm(wm).state.updates;
    c.state.pointer_to(150.0, 250.0);
    c.run_for(Duration::from_millis(50));
    assert_eq!(c.wm(wm).state.updates, updates);
    // Onto the background: null, in an update of its own.
    c.state.pointer_to(500.0, 200.0);
    c.run_until("nothing under the pointer", |c| {
        c.wm(wm).state.seats[0].pointer_windows.len() == 2
    });
    assert!(c.wm(wm).state.updates > updates);
    assert_eq!(c.wm(wm).state.seats[0].pointer_windows[1], None);
    // Onto blue.
    c.state.pointer_to(700.0, 200.0);
    c.run_until("blue under the pointer", |c| {
        c.wm(wm).state.seats[0].pointer_windows.len() == 3
    });
    assert_eq!(
        c.wm(wm).state.seats[0].pointer_windows[2].as_ref(),
        Some(&blue)
    );
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

/// `limen_seat_v1.warp_pointer` moves the pointer with the update: the
/// window there is under it (as pointer tracking says), the position is the
/// one asked for. With a button held it is ignored. Only the window manager
/// has a seat: a client of the ordinary socket does not see the global a
/// seat comes from, and a second window manager is refused before it has
/// one, so neither can move the pointer.
#[test]
fn the_window_manager_moves_the_pointer_and_no_other_client_can() {
    let mut c = Compositor::start("wm-warp");
    let wm = c.connect_wm();
    let warp: Rc<Cell<Option<(f64, f64)>>> = Rc::new(Cell::new(None));
    let policy_warp = warp.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 100, 400, 300));
        wm.place("blue", qh, (600, 100, 400, 300));
        wm.seats[0]
            .object
            .set_pointer_tracking(limen_seat_v1::PointerTracking::Windows);
        if let Some((x, y)) = policy_warp.take() {
            wm.seats[0].object.warp_pointer(x, y);
        }
    }));
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    let caps = c.wm(wm).state.capabilities.unwrap();
    assert_ne!(
        caps & limen_window_manager_v1::Capabilities::PointerWarp.bits(),
        0
    );
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows(&["red", "blue"]);
    c.state.pointer_to(100.0, 200.0);
    let red = c.wm(wm).state.window("red").object.clone();
    let blue = c.wm(wm).state.window("blue").object.clone();
    c.run_until("red under the pointer", |c| {
        c.wm(wm).state.seats[0]
            .pointer_windows
            .last()
            .cloned()
            .flatten()
            .as_ref()
            == Some(&red)
    });

    // Into the middle of blue.
    warp.set(Some((800.0, 250.0)));
    c.wm(wm).request_update();
    c.run_until("blue under the pointer", |c| {
        c.wm(wm).state.seats[0]
            .pointer_windows
            .last()
            .unwrap()
            .as_ref()
            == Some(&blue)
    });
    assert_eq!(c.state.input.pointer, [800.0, 250.0]);
    // Past every output: onto the nearest edge of the layout.
    warp.set(Some((-500.0, 250.0)));
    c.wm(wm).request_update();
    c.run_until("the pointer at the left edge", |c| {
        c.state.input.pointer[0] == 0.0
    });
    assert_eq!(c.state.input.pointer[1], 250.0);

    // A button held (a drag of the person's): the pointer stays.
    const BTN_LEFT: u32 = 0x110;
    c.state.pointer_to(100.0, 200.0);
    c.state.button(BTN_LEFT, true);
    let updates = c.wm(wm).state.updates;
    warp.set(Some((800.0, 250.0)));
    c.wm(wm).request_update();
    c.run_until("the update", |c| c.wm(wm).state.updates > updates);
    c.settle();
    assert_eq!(c.state.input.pointer, [100.0, 200.0]);
    c.state.button(BTN_LEFT, false);
    assert!(c.wm(wm).conn.protocol_error().is_none());

    // No other client gets a seat: the ordinary socket has no global for
    // it, and a second window manager is refused.
    let mut plain = crate::support::wm::TestWm::connect_registry_only(&c.socket_path()).unwrap();
    let deadline = std::time::Instant::now() + crate::harness::TIMEOUT;
    while !plain.state.registry_done {
        assert!(std::time::Instant::now() < deadline);
        c.dispatch(Duration::from_millis(5));
        plain.pump().unwrap();
    }
    assert!(!plain.has_global("limen_window_manager_v1"));
    let second = c.connect_wm();
    c.run_until("the second one refused", |c| {
        c.wm(second).conn.protocol_error().is_some()
    });
    assert!(c.wm(second).state.seats.is_empty());
    assert_eq!(c.state.input.pointer, [100.0, 200.0]);
}

/// Wheel bindings: with Super held, a notch of the wheel down is one press
/// and release of the Super+wheel-down binding, the window under the
/// pointer hears nothing of it (nor of a notch up, which no binding has),
/// a high-resolution wheel steps once its fractions make a notch, and the
/// touchpad steps every 15 pixels of the fingers; without Super the wheel
/// is the window's again.
#[test]
fn wheel_bindings_take_steps_of_the_wheel_and_the_touchpad() {
    use limen::input::InputEvent;
    use smithay::backend::input::AxisSource;
    const KEY_LEFTMETA: u32 = 125;
    let mut c = Compositor::start("wm-wheel");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 0, 400, 300));
        if wm.pointer_bindings.is_empty() {
            for step in [
                limen_seat_v1::WheelStep::WheelDown,
                limen_seat_v1::WheelStep::TouchpadRight,
            ] {
                let object = wm.seats[0].object.get_wheel_binding(
                    step,
                    limen_seat_v1::Modifiers::Mod4,
                    qh,
                    Tag,
                );
                object.enable();
                wm.pointer_bindings.push(WmPointerBinding {
                    object,
                    pressed: 0,
                    released: 0,
                    pressed_on: None,
                });
            }
        }
    }));
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    let caps = c.wm(wm).state.capabilities.unwrap();
    assert_ne!(
        caps & limen_window_manager_v1::Capabilities::WheelBindings.bits(),
        0
    );
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.state.pointer_to(100.0, 100.0);
    c.settle();
    let wheel = |c: &mut Compositor, v120: i32| {
        c.state.inject(InputEvent::PointerAxis {
            source: AxisSource::Wheel,
            horizontal: 0.0,
            vertical: f64::from(v120) / 8.0,
            v120: (None, Some(v120)),
            stop: false,
        });
        c.settle();
    };
    let presses = |c: &mut Compositor, n: usize| {
        let b = &c.wm(wm).state.pointer_bindings[n];
        (b.pressed, b.released)
    };

    wheel(&mut c, 120);
    c.run_until("the window scrolled", |c| {
        c.client(client).has_line("axis red vertical 15 v120 120")
    });
    assert_eq!(presses(&mut c, 0), (0, 0));

    c.state.key(KEY_LEFTMETA, true);
    wheel(&mut c, 240);
    c.run_until("two steps down", |c| presses(c, 0) == (2, 2));
    let red = c.wm(wm).state.window("red").object.clone();
    assert_eq!(
        c.wm(wm).state.pointer_bindings[0].pressed_on,
        Some((Some(red), 100.0, 100.0))
    );
    // Up has no binding: still not the window's.
    wheel(&mut c, -120);
    // A high-resolution wheel: three quarters, then the fourth.
    for _ in 0..3 {
        wheel(&mut c, 30);
    }
    assert_eq!(presses(&mut c, 0), (2, 2));
    wheel(&mut c, 30);
    c.run_until("a step of fractions", |c| presses(c, 0) == (3, 3));
    // Two fingers to the right: 31 pixels are two steps.
    c.state.inject(InputEvent::PointerAxis {
        source: AxisSource::Finger,
        horizontal: 31.0,
        vertical: 0.0,
        v120: (None, None),
        stop: false,
    });
    c.run_until("two touchpad steps", |c| presses(c, 1) == (2, 2));
    c.state.key(KEY_LEFTMETA, false);
    c.settle();
    for line in [
        "axis red vertical 30 v120 240",
        "axis red vertical -15 v120 -120",
        "axis red vertical 3.75 v120 30",
        "axis red horizontal 31",
    ] {
        assert!(
            !c.client(client).has_line(line),
            "{line} reached the window"
        );
    }

    // Without Super the wheel is the window's again.
    wheel(&mut c, 360);
    c.run_until("the window scrolled again", |c| {
        c.client(client).has_line("axis red vertical 45 v120 360")
    });
    assert_eq!(presses(&mut c, 0), (3, 3));
}

/// Pointer regions (hot corners): once declared, entering one, leaving it,
/// and a button pressed and let go inside it are each reported, each in an
/// update of its own; motion inside it or outside every region reports
/// nothing and starts no update; a button pressed outside reports nothing.
#[test]
fn pointer_regions_report_entry_exit_and_what_holds_the_pointer() {
    let mut c = Compositor::start("wm-pointer-regions");
    let wm = c.connect_wm();
    let declare = Rc::new(Cell::new(false));
    let policy_declare = declare.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (300, 300, 200, 200));
        if policy_declare.replace(false) {
            // The top-left corner, 4 x 4, and one at the right edge.
            let regions: Vec<u8> = [0i32, 0, 4, 4, 1000, 0, 4, 4]
                .iter()
                .flat_map(|v| v.to_ne_bytes())
                .collect();
            wm.seats[0].object.set_pointer_regions(regions);
        }
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.state.pointer_to(100.0, 100.0);
    declare.set(true);
    c.wm(wm).request_update();
    c.run_for(Duration::from_millis(50));
    // Outside both: nothing said, nothing started.
    assert!(c.wm(wm).state.seats[0].pointer_regions.is_empty());
    let updates = c.wm(wm).state.updates;
    c.state.pointer_to(150.0, 120.0);
    c.state.button(0x110, true);
    c.state.button(0x110, false);
    c.run_for(Duration::from_millis(50));
    assert_eq!(
        c.wm(wm).state.updates,
        updates,
        "motion and a click outside start nothing"
    );
    assert!(c.wm(wm).state.seats[0].pointer_regions.is_empty());

    // Into the corner: region 1, nothing holds it, in an update.
    c.state.pointer_to(1.0, 2.0);
    c.run_until("the corner", |c| {
        c.wm(wm).state.seats[0].pointer_regions.len() == 1
    });
    assert!(c.wm(wm).state.updates > updates);
    assert_eq!(c.wm(wm).state.seats[0].pointer_regions[0], (1, 0));
    // Within it: nothing.
    let updates = c.wm(wm).state.updates;
    c.state.pointer_to(3.0, 0.0);
    c.run_for(Duration::from_millis(50));
    assert_eq!(c.wm(wm).state.updates, updates);
    // A button held there, then let go.
    c.state.button(0x110, true);
    c.run_until("the button", |c| {
        c.wm(wm).state.seats[0].pointer_regions.len() == 2
    });
    let buttons = limen_seat_v1::PointerRegionBlock::Buttons.bits();
    assert_eq!(c.wm(wm).state.seats[0].pointer_regions[1].0, 1);
    assert_ne!(c.wm(wm).state.seats[0].pointer_regions[1].1 & buttons, 0);
    c.state.button(0x110, false);
    c.run_until("the release", |c| {
        c.wm(wm).state.seats[0].pointer_regions.len() == 3
    });
    assert_eq!(c.wm(wm).state.seats[0].pointer_regions[2], (1, 0));
    // Out of it, then into the second.
    c.state.pointer_to(500.0, 100.0);
    c.run_until("out", |c| {
        c.wm(wm).state.seats[0].pointer_regions.len() == 4
    });
    assert_eq!(c.wm(wm).state.seats[0].pointer_regions[3], (0, 0));
    c.state.pointer_to(1002.0, 1.0);
    c.run_until("the second", |c| {
        c.wm(wm).state.seats[0].pointer_regions.len() == 5
    });
    assert_eq!(c.wm(wm).state.seats[0].pointer_regions[4], (2, 0));
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

/// A pointer operation started with no button held is released at once:
/// `pointer_op_release` with no velocity, before the next update.
#[test]
fn a_pointer_op_without_a_button_held_is_released_at_once() {
    let mut c = Compositor::start("wm-pointer-op-released");
    let wm = c.connect_wm();
    let start = Rc::new(Cell::new(false));
    let policy_start = start.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
        if policy_start.replace(false) {
            wm.seats[0].object.start_pointer_op();
        }
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    start.set(true);
    c.wm(wm).request_update();
    c.run_until("the release", |c| {
        c.wm(wm).state.pointer_op_release.is_some()
    });
    assert_eq!(c.wm(wm).state.pointer_op_release, Some((0.0, 0.0)));
}

/// xdg-activation: a token made with the serial of the client's keyboard
/// enter is accepted and reported as `activation_requested`, with the seat;
/// one without a serial makes the window urgent until it gets the keyboard.
#[test]
fn activation_requests_and_urgency_reach_the_window_manager() {
    let mut c = Compositor::start("wm-activation");
    let wm = c.connect_wm();
    let focus = Rc::new(RefCell::new(String::from("red")));
    let policy_focus = focus.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (0, 100, 400, 300));
        wm.place("blue", qh, (600, 100, 400, 300));
        wm.place("green", qh, (0, 450, 200, 200));
        wm.place("yellow", qh, (600, 450, 200, 200));
        if let Some(index) = wm.window_index(&policy_focus.borrow()) {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    // Red gets the keyboard; the client then asks for blue with a token of
    // that keyboard enter.
    let accepted = c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--window",
        "blue=0000ff",
        "--activate",
        "blue",
    ]);
    c.wait_for_windows(&["red", "blue"]);
    wait_for_line(&mut c, accepted, "activation-requested blue");
    c.run_until("the activation request", |c| {
        !c.wm(wm).state.window("blue").activation_requests.is_empty()
    });
    assert_eq!(c.wm(wm).state.window("blue").activation_requests, [true]);
    assert_eq!(c.wm(wm).state.window("blue").urgent, None);

    // A second client asks for its window without a serial: not accepted,
    // the window asks for attention instead.
    *focus.borrow_mut() = "yellow".into();
    let refused = c.spawn_client(&[
        "--window",
        "yellow=ffff00",
        "--window",
        "green=00ff00",
        "--activate-without-serial",
        "green",
    ]);
    wait_for_line(&mut c, refused, "activation-requested green");
    c.run_until("green to be urgent", |c| {
        c.wm(wm)
            .state
            .window_index("green")
            .is_some_and(|i| c.wm(wm).state.windows[i].urgent == Some(1))
    });
    assert!(
        c.wm(wm)
            .state
            .window("green")
            .activation_requests
            .is_empty()
    );
    // Focused, it no longer is.
    *focus.borrow_mut() = "green".into();
    c.wm(wm).request_update();
    c.run_until("green no longer urgent", |c| {
        c.wm(wm).state.window("green").urgent == Some(0)
    });
}

/// `get_popup`: an xdg_popup made without a parent gets a shell surface or
/// a decoration as its parent; it is drawn with that node, placed relative
/// to that surface, and moves with it. A popup that has a parent already
/// is an error.
#[test]
fn window_manager_surfaces_have_popups() {
    const MAGENTA: [u8; 3] = [255, 0, 255];
    let mut c = Compositor::start("wm-popups");
    let wm = c.connect_wm();
    let made = Rc::new(Cell::new(false));
    let shell_node = Rc::new(RefCell::new(None));
    let keep = Rc::new(RefCell::new(Vec::new()));
    let (policy_made, policy_node, policy_keep) = (made.clone(), shell_node.clone(), keep.clone());
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("red", qh, (100, 100, 300, 200));
        let Some(index) = wm.window_index("red") else {
            return;
        };
        if policy_made.replace(true) {
            return;
        }
        // A shell surface at (500, 400) with a popup at its (10, 100).
        let (surface, buffer) = wm.solid_surface(qh, (200, 100), YELLOW);
        let shell = wm.manager().get_shell_surface(&surface, qh, Tag);
        let node = shell.get_node(qh, Tag);
        node.set_position(500, 400);
        node.set_motion_instant(Property::all());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 200, 100);
        surface.commit();
        let popup = wm.popup(qh, (80, 60), (10, 100), GREEN, |p| shell.get_popup(p));
        // A decoration of red, 20 px around it, with a popup at its
        // top-right corner.
        let (deco_surface, deco_buffer) = wm.solid_surface(qh, (340, 240), BLUE);
        let decoration = wm.windows[index].object.get_decoration(
            &deco_surface,
            limen_decoration_v1::Placement::Below,
            qh,
            Tag,
        );
        decoration.set_offset(-20, -20);
        deco_surface.attach(Some(&deco_buffer), 0, 0);
        deco_surface.damage_buffer(0, 0, 340, 240);
        deco_surface.commit();
        let deco_popup = wm.popup(qh, (50, 40), (340, 0), MAGENTA, |p| decoration.get_popup(p));
        *policy_node.borrow_mut() = Some(node);
        policy_keep.borrow_mut().push((
            surface,
            shell,
            popup,
            deco_surface,
            decoration,
            deco_popup,
        ));
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    c.run_until("both popups configured and drawn", |c| {
        c.wm(wm).state.popup_configures.len() == 2 && c.wm(wm).state.popups_pending.is_empty()
    });
    c.settle();
    // Relative to their parents: the shell's popup at (500 + 10, 400 + 100),
    // the decoration's at (100 - 20 + 340, 100 - 20).
    let mut configures = c.wm(wm).state.popup_configures.clone();
    configures.sort();
    assert_eq!(configures, [(10, 100, 80, 60), (340, 0, 50, 40)]);
    let frame = c.frame();
    c.save(&frame, "popups");
    assert_pixel(&frame, 550, 530, GREEN, 1);
    assert_pixel(&frame, 440, 100, MAGENTA, 1);
    assert_pixel(&frame, 550, 450, YELLOW, 1);

    // The shell surface moves; its popup goes with it.
    c.wm(wm).state.policy = Some(Box::new(move |_, _| {
        if let Some(node) = shell_node.borrow().as_ref() {
            node.set_position(700, 400);
        }
    }));
    c.wm(wm).request_update();
    c.run_until("the shell surface to move", |c| {
        c.state
            .scene
            .shells()
            .any(|s| s.props.position.value() == [700.0, 400.0])
    });
    c.settle();
    let frame = c.frame();
    assert_pixel(&frame, 750, 530, GREEN, 1);
    assert_pixel(&frame, 550, 530, bg(), 1);

    // A popup that already has a parent cannot get another.
    assert!(c.wm(wm).conn.protocol_error().is_none());
    let shell = keep.borrow()[0].1.clone();
    let qh = c.wm(wm).qh();
    c.wm(wm).state.popup(&qh, (10, 10), (0, 0), GREEN, |p| {
        shell.get_popup(p);
        shell.get_popup(p);
    });
    let _ = c.wm(wm).queue.flush();
    c.run_until("the protocol error", |c| {
        c.wm(wm).conn.protocol_error().is_some()
    });
    let error = c.wm(wm).conn.protocol_error().unwrap();
    assert_eq!(error.object_interface, "limen_shell_surface_v1");
    assert_eq!(
        error.code,
        limen_protocols::window_management::client::limen_shell_surface_v1::Error::InvalidPopup
            as u32
    );
}

/// With a launcher channel (`--launcher-fd`) there is
/// no window-manager socket to connect to early: the window manager is
/// handed in by the launcher, an ordinary client never sees the global,
/// and after the window manager goes only the launcher's next one binds.
#[test]
fn the_window_manager_comes_through_the_launcher() {
    let mut c = Compositor::start_launched("wm-launcher", |o| o.fallback_placement = true);
    assert!(c.state.wm_socket_name.is_empty());
    let leftovers: Vec<String> = std::fs::read_dir(c.runtime_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with("-wm"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "a window-manager socket: {leftovers:?}"
    );
    let first = c.connect_wm();
    let mut plain = crate::support::wm::TestWm::connect_registry_only(&c.socket_path()).unwrap();
    for _ in 0..10 {
        c.dispatch(Duration::from_millis(5));
        plain.pump().unwrap();
    }
    assert!(plain.has_global("wl_compositor"));
    assert!(!plain.has_global("limen_window_manager_v1"));
    c.disconnect_wm(first);
    c.run_until("the window manager gone", |c| !c.state.wm.is_bound());
    plain.pump().unwrap();
    assert!(!plain.has_global("limen_window_manager_v1"));
    c.connect_wm();
    assert!(c.state.wm.is_bound());
}
