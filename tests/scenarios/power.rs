//! Monitors powered off and woken by input, outputs that join while they
//! sleep, the debug socket's `power`, and the laptop lid
//! (`limen::output::power`).

use std::time::Duration;

use limen::{
    backend::TestInput,
    input::InputEvent,
    output::{OutputSpec, spec::parse_list},
};

use crate::harness::{Compositor, assert_pixel};

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];

fn specs(s: &str) -> Vec<OutputSpec> {
    parse_list(s).unwrap()
}

fn output(c: &Compositor, name: &str) -> smithay::output::Output {
    c.state
        .scene
        .output_named(name)
        .unwrap_or_else(|| panic!("no output {name} in the layout"))
        .clone()
}

fn power(c: &Compositor, name: &str) -> String {
    c.state.power_debug_state()["outputs"][name]
        .as_str()
        .unwrap_or("absent")
        .to_string()
}

/// Powered off, the outputs keep their place, their globals and their
/// windows, and draw nothing while a window keeps changing; the window
/// manager hears nothing. A key release does not wake them; a key press
/// does, and is delivered; every output then draws again, in full.
#[test]
fn powered_off_outputs_stay_put_draw_nothing_and_wake_on_input() {
    let mut c = Compositor::start_with("power-off-wake", |o| {
        o.outputs = specs("320x240,320x240");
        o.fallback_placement = true;
    });
    let client = c.spawn_client(&["--window", "a=ff0000"]);
    c.wait_for_windows_shown(&["a"]);
    c.run_until("keyboard-enter a", |c| {
        c.client(client).has_line("keyboard-enter a")
    });
    c.settle();
    let one = output(&c, "HEADLESS-1");
    let two = output(&c, "HEADLESS-2");
    let geometry = c.window_geometry("a");
    let areas: Vec<_> = [&one, &two]
        .iter()
        .map(|o| limen::output::logical_area(o))
        .collect();
    let frames = [&one, &two].map(|o| c.state.backend.frames_submitted(o));

    c.state.power_off_monitors("a test");
    assert_eq!(power(&c, "HEADLESS-1"), "off");
    assert_eq!(power(&c, "HEADLESS-2"), "off");
    assert_eq!(c.state.power_debug_state()["asleep"], true);
    assert!(!c.state.backend.output_presents(&one));
    // A change on screen: nothing is drawn while off.
    c.state.mark_changed();
    c.run_for(Duration::from_millis(300));
    assert_eq!(
        [&one, &two].map(|o| c.state.backend.frames_submitted(o)),
        frames,
        "a powered-off output drew"
    );
    // Still in the layout, with globals, windows where they were.
    assert_eq!(c.state.scene.outputs().len(), 2);
    for (o, area) in [&one, &two].iter().zip(&areas) {
        assert!(c.state.backend.output_global(o).is_some());
        assert_eq!(limen::output::logical_area(o), *area);
    }
    assert_eq!(c.window_geometry("a"), geometry);

    // A release from before is no one at the machine.
    c.state.key(30, false);
    c.run_for(Duration::from_millis(50));
    assert_eq!(power(&c, "HEADLESS-1"), "off");

    // A press wakes them and reaches the window.
    c.state.key(30, true);
    assert_eq!(power(&c, "HEADLESS-1"), "on");
    assert_eq!(power(&c, "HEADLESS-2"), "on");
    assert_eq!(c.state.power_debug_state()["asleep"], false);
    c.state.key(30, false);
    c.run_until("the key at the window", |c| {
        c.client(client).has_line("key a 30 pressed")
    });
    c.settle();
    assert!(c.state.backend.frames_submitted(&one) > frames[0]);
    assert!(c.state.backend.frames_submitted(&two) > frames[1]);
    let frame = c.output_frame("HEADLESS-1");
    let g = c.window_geometry("a");
    assert_pixel(&frame, (g.loc.x + 10) as u32, (g.loc.y + 10) as u32, RED, 2);
    assert_eq!(c.state.power_debug_state()["wakes"], 2);
}

/// Every kind of input that shows someone is there wakes the monitors:
/// pointer motion (absolute and relative), a button, scrolling, a touch.
#[test]
fn motion_buttons_scrolling_and_touch_wake_the_monitors() {
    let mut c = Compositor::start_with("power-wake-kinds", |o| o.size = (320, 240));
    c.settle();
    let wakers = [
        InputEvent::PointerMotion { x: 10.0, y: 10.0 },
        InputEvent::PointerRelative {
            dx: 1.0,
            dy: 0.0,
            dx_unaccel: 1.0,
            dy_unaccel: 0.0,
        },
        InputEvent::PointerButton {
            button: 0x110,
            pressed: true,
        },
        InputEvent::PointerAxis {
            source: smithay::backend::input::AxisSource::Wheel,
            horizontal: 0.0,
            vertical: 15.0,
            v120: (None, Some(120)),
            stop: false,
        },
        InputEvent::Touch(limen::protocol::pointer_ext::Touch::Down {
            slot: 0,
            x: 5.0,
            y: 5.0,
        }),
    ];
    for event in wakers {
        c.state.power_off_monitors("a test");
        assert_eq!(power(&c, "HEADLESS-1"), "off");
        c.state.inject(event);
        assert_eq!(power(&c, "HEADLESS-1"), "on", "{event:?} did not wake");
        c.settle();
    }
}

/// While every output sleeps, one plugged in starts off too (a monitor
/// that disconnects itself when it powers off must not wake itself when it
/// comes back); input wakes them all. One output powered off alone is not
/// sleep: a new one starts on. Unplugged while off, an output comes back on.
#[test]
fn an_output_that_joins_while_the_monitors_sleep_starts_off() {
    let mut c = Compositor::start_with("power-join-asleep", |o| {
        o.outputs = specs("320x240");
    });
    c.settle();
    c.state.power_off_monitors("a test");
    let added = c
        .state
        .headless_add_output(specs("320x240")[0].clone())
        .unwrap();
    c.run_for(Duration::from_millis(100));
    assert_eq!(power(&c, &added.name()), "off");
    assert_eq!(c.state.backend.frames_submitted(&added), 0);
    c.state.pointer_to(5.0, 5.0);
    assert_eq!(power(&c, "HEADLESS-1"), "on");
    assert_eq!(power(&c, &added.name()), "on");
    c.settle();
    assert!(c.state.backend.frames_submitted(&added) > 0);

    // One off, one on: not asleep, a newcomer is on.
    c.state.headless_set_power("HEADLESS-1", false).unwrap();
    assert_eq!(c.state.power_debug_state()["asleep"], false);
    let third = c
        .state
        .headless_add_output(specs("320x240")[0].clone())
        .unwrap();
    assert_eq!(power(&c, &third.name()), "on");

    // Unplugged while off: it comes back on (the backend's switch too).
    c.state.headless_remove_output("HEADLESS-1").unwrap();
    assert_eq!(
        c.state.power_debug_state()["outputs"]
            .as_object()
            .unwrap()
            .len(),
        2
    );
    let back = c
        .state
        .headless_add_output(specs("320x240:name=HEADLESS-1")[0].clone())
        .unwrap();
    assert_eq!(power(&c, &back.name()), "on");
    c.settle();
    assert!(c.state.backend.output_presents(&back));
}

/// The debug socket's `power`: every output, or one by name.
#[test]
fn the_debug_socket_powers_outputs_off_and_on() {
    let mut c = Compositor::start_with("power-debug", |o| {
        o.outputs = specs("320x240,320x240");
    });
    c.settle();
    let ok = |v: serde_json::Value| assert_eq!(v["ok"], true, "{v}");
    ok(c.state.debug_request("power off HEADLESS-2"));
    assert_eq!(power(&c, "HEADLESS-1"), "on");
    assert_eq!(power(&c, "HEADLESS-2"), "off");
    let state = c.state.debug_request("state");
    assert_eq!(state["power"]["outputs"]["HEADLESS-2"], "off");
    ok(c.state.debug_request("power on HEADLESS-2"));
    assert_eq!(power(&c, "HEADLESS-2"), "on");
    ok(c.state.debug_request("power off"));
    assert_eq!(c.state.power_debug_state()["asleep"], true);
    ok(c.state.debug_request("power on"));
    assert_eq!(power(&c, "HEADLESS-1"), "on");
    assert_eq!(power(&c, "HEADLESS-2"), "on");
    assert_eq!(c.state.debug_request("power off NOPE")["ok"], false);
    assert_eq!(c.state.debug_request("power dim")["ok"], false);
    // The lid is a test hook only.
    assert_eq!(c.state.debug_request("switch lid closed")["ok"], false);
}

/// A laptop: the panel (eDP-1) leaves the layout while the lid is closed
/// and an external monitor is enabled, its window goes to the monitor, and
/// it comes back when the lid opens. With the monitor disabled or
/// unplugged the closed lid leaves the panel alone (logind's to suspend).
#[test]
fn the_lid_turns_the_panel_off_only_with_another_monitor() {
    let mut c = Compositor::start_with("power-lid", |o| {
        o.outputs = specs("320x240:name=eDP-1,320x240:name=HDMI-A-1");
        o.fallback_placement = true;
    });
    let _client = c.spawn_client(&["--window", "a=0000ff"]);
    c.wait_for_windows_shown(&["a"]);
    c.settle();
    let names = |c: &Compositor| -> Vec<String> {
        c.state.scene.outputs().iter().map(|o| o.name()).collect()
    };
    assert_eq!(names(&c), ["eDP-1", "HDMI-A-1"]);

    c.state.lid_switch(true);
    c.settle();
    assert_eq!(names(&c), ["HDMI-A-1"]);
    assert_eq!(c.state.power_debug_state()["lid"], "closed");
    let frame = c.output_frame("HDMI-A-1");
    let g = c.window_geometry("a");
    let hdmi = limen::output::logical_area(&output(&c, "HDMI-A-1"));
    assert!(
        hdmi.contains(g.loc),
        "the window is not on the monitor: {g:?}"
    );
    assert_pixel(
        &frame,
        (g.loc.x - hdmi.loc.x + 10) as u32,
        (g.loc.y - hdmi.loc.y + 10) as u32,
        BLUE,
        2,
    );

    c.state.lid_switch(false);
    c.settle();
    assert_eq!(names(&c), ["eDP-1", "HDMI-A-1"]);

    // The monitor unplugged while the lid is closed: the panel comes back
    // (the only output); plugged in again, the panel goes.
    c.state.lid_switch(true);
    c.settle();
    c.state.headless_remove_output("HDMI-A-1").unwrap();
    c.settle();
    assert_eq!(names(&c), ["eDP-1"]);
    c.state
        .headless_add_output(specs("320x240:name=HDMI-A-1")[0].clone())
        .unwrap();
    c.settle();
    assert_eq!(names(&c), ["HDMI-A-1"]);
    c.state.lid_switch(false);
    c.settle();
    assert_eq!(names(&c), ["eDP-1", "HDMI-A-1"]);
}

/// A laptop alone: the lid closing changes nothing (logind suspends).
#[test]
fn the_lid_leaves_a_lone_panel_alone() {
    let mut c = Compositor::start_with("power-lid-alone", |o| {
        o.outputs = specs("320x240:name=eDP-1");
    });
    c.settle();
    c.state.lid_switch(true);
    c.settle();
    assert_eq!(c.state.scene.outputs().len(), 1);
    assert!(c.state.backend.output_presents(&output(&c, "eDP-1")));
}

/// `[[output]] vrr = "fullscreen"`: variable refresh is wanted while a
/// full-screen window is on the output (here kiosk mode's), not on the
/// desktop; `"on"` always, `"off"` never.
#[test]
fn vrr_fullscreen_follows_a_full_screen_window() {
    let mut c = Compositor::start_with("power-vrr-fullscreen", |o| {
        o.kiosk = true;
        o.outputs = specs("320x240,320x240");
    });
    let entry = |name: &str, vrr| victi_config::OutputConfig {
        name: Some(name.into()),
        vrr,
        ..Default::default()
    };
    c.state.outputs.config = vec![
        entry("HEADLESS-1", victi_config::Vrr::Fullscreen),
        entry("HEADLESS-2", victi_config::Vrr::On),
    ];
    let one = output(&c, "HEADLESS-1");
    let two = output(&c, "HEADLESS-2");
    assert!(!c.state.shows_fullscreen(&one));
    assert!(!c.state.output_settings(&one).vrr, "no window: off");
    assert!(c.state.output_settings(&two).vrr);
    c.spawn_client(&["--window", "game=00ff00"]);
    c.wait_for_windows_shown(&["game"]);
    c.run_until("the full-screen state committed", |c| {
        c.state.shows_fullscreen(&one)
    });
    assert!(
        c.state.output_settings(&one).vrr,
        "a full-screen window: on"
    );
    assert!(
        !c.state.shows_fullscreen(&two),
        "only shown again there, as a view"
    );
    c.state.outputs.config[0].vrr = victi_config::Vrr::Off;
    assert!(!c.state.output_settings(&one).vrr);
}

/// Found in a soak run: a motion that starts while every output is off (a
/// window manager placing its windows again after a restart, in the dark)
/// ends on its target at once: no frame advances motion there, and it used
/// to stay "moving" (the scene never settled) until the monitors woke. The
/// wake then draws the window where it is, in one fresh frame.
#[test]
fn motion_in_the_dark_ends_on_its_target() {
    use std::{cell::Cell, rc::Rc};

    use crate::support::wm::Property;

    let mut c = Compositor::start_with("power-dark-motion", |o| o.size = (640, 480));
    let wm = c.connect_wm();
    let x = Rc::new(Cell::new(20));
    let policy_x = x.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("a") else {
            return;
        };
        let node = wm.node(index, qh);
        // A spring of a few seconds.
        node.set_motion_spring(Property::Position, 4.0, 1.0);
        node.set_position(policy_x.get(), 20);
        wm.windows[index].object.propose_size(200, 150);
    }));
    c.spawn_client(&["--window", "a=ff0000"]);
    c.wait_for_windows_shown(&["a"]);
    c.settle();
    let one = output(&c, "HEADLESS-1");
    c.state.power_off_monitors("a test");
    let frames = c.state.backend.frames_submitted(&one);

    x.set(400);
    c.wm(wm).request_update();
    c.run_until("the window manager's move, settled in the dark", |c| {
        c.state
            .scene
            .toplevels()
            .any(|n| n.props.position.target()[0] == 400.0)
            && c.state.is_settled()
    });
    assert!(!c.state.scene.is_moving());
    assert_eq!(c.window_geometry("a").loc.x, 400, "not on its target");
    let motion = &c.state.debug_state()["motion"];
    assert_eq!(motion["moving"], false, "{motion}");
    assert!(motion["ended_dark"].as_u64().unwrap() >= 1, "{motion}");
    assert_eq!(
        c.state.backend.frames_submitted(&one),
        frames,
        "drew in the dark"
    );

    // Waking draws at once, the window where it went.
    c.state.pointer_to(5.0, 5.0);
    c.run_until("a frame after the wake", |c| {
        c.state.backend.frames_submitted(&one) > frames
    });
    c.settle();
    let frame = c.output_frame("HEADLESS-1");
    assert_pixel(&frame, 410, 30, RED, 2);
}
