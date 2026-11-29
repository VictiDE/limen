//! Kiosk placement (`--kiosk`, `crate::kiosk`) inside the test process:
//! the program's windows full-screen on the primary output, the newest
//! shown again on the other outputs, and the keyboard on the newest. The
//! program's lifetime (exit status, SIGTERM) is tested on the binary in
//! `cli.rs`.

use limen::scene::Owner;

use crate::harness::{Compositor, assert_pixel};

#[test]
fn kiosk_windows_fill_every_output() {
    let mut c = Compositor::start_with("kiosk", |o| {
        o.kiosk = true;
        o.outputs = limen::output::spec::parse_list("640x360,800x600+640+0").unwrap();
    });
    let client = c.spawn_client(&["--window", "first=ff0000"]);
    c.wait_for_windows(&["first"]);
    assert_eq!(
        c.window_geometry("first"),
        smithay::utils::Rectangle::new((0, 0).into(), (640, 360).into())
    );
    // Configured full-screen at the primary output's size.
    c.run_until("the configure", |c| {
        c.client(client).has_line("configure first 640 360")
    });
    let first = c.window_id("first");
    assert!(
        c.state
            .scene
            .node(first)
            .unwrap()
            .toplevel()
            .with_pending_state(|s| s.states.contains(
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State::Fullscreen
            ))
    );
    // The second output shows it again, fitted and centred (16:9 into 4:3).
    let views: Vec<_> = c
        .state
        .scene
        .views()
        .filter(|v| v.window == first)
        .collect();
    assert_eq!(views.len(), 1);
    c.settle();
    let second = c.output_frame("HEADLESS-2");
    assert_pixel(&second, 400, 300, [255, 0, 0], 1);
    assert_pixel(
        &second,
        400,
        10,
        limen::state::DEFAULT_BACKGROUND.to_array(),
        1,
    );
    assert_pixel(&second, 0, 81, [255, 0, 0], 1);

    // A newer window goes on top, with the keyboard, and on both outputs.
    c.spawn_client(&["--window", "second=0000ff"]);
    c.wait_for_windows(&["second"]);
    c.settle();
    let second_id = c.window_id("second");
    assert_eq!(
        c.state.input.wm_focus,
        limen::input::FocusTarget::Window(second_id)
    );
    assert_eq!(
        c.state
            .scene
            .surface_under((320.0, 180.0).into())
            .map(|(s, _)| s.owner),
        Some(Owner::Window(second_id))
    );
    assert_pixel(&c.output_frame("HEADLESS-1"), 320, 180, [0, 0, 255], 1);
    assert_pixel(&c.output_frame("HEADLESS-2"), 400, 300, [0, 0, 255], 1);
    assert_eq!(c.state.scene.views().count(), 1, "the old view went");
}

/// Kiosk mode under a session launcher (`--launcher-fd`): still no
/// window-manager socket, the program's window full-screen; a window
/// manager the launcher hands in later takes the window over (its views go).
#[test]
fn kiosk_mode_works_with_a_launcher_channel() {
    let mut c = Compositor::start_launched("kiosk-launched", |o| {
        o.kiosk = true;
        o.outputs = limen::output::spec::parse_list("640x360,800x600+640+0").unwrap();
    });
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
    c.spawn_client(&["--window", "only=00ff00"]);
    c.wait_for_windows(&["only"]);
    c.settle();
    assert_pixel(&c.output_frame("HEADLESS-1"), 320, 180, [0, 255, 0], 1);
    assert_pixel(&c.output_frame("HEADLESS-2"), 400, 300, [0, 255, 0], 1);
    assert_eq!(c.state.scene.views().count(), 1);
    c.connect_wm();
    assert_eq!(c.state.scene.views().count(), 0, "kiosk views left");
}
