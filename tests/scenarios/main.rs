//! Scenario tests: limen headless with the stub client.
//!
//! Pictures land in `target/scenarios/` for inspection.

mod cli;
mod effects;
mod fx_strips;
mod gestures;
mod harness;
mod kiosk;
mod launcher;
mod layer_popups;
mod look_effects;
mod outputs;
mod power;
mod reference;
mod scanout;
mod seat_state;
mod still_pointer;
#[path = "../support/mod.rs"]
mod support;
mod views;
mod watchdog;
mod windows;
mod wm;

use std::time::Duration;

use harness::{Compositor, assert_pixel};
use limen::state::DEFAULT_BACKGROUND;

/// With no clients the frame is the background colour, everywhere.
#[test]
fn empty_output_is_the_background() {
    let mut compositor = Compositor::start("empty");
    compositor.settle();
    let frame = compositor.frame();
    compositor.save(&frame, "frame");

    assert_eq!((frame.width, frame.height), (1280, 720));
    let expected = DEFAULT_BACKGROUND.to_array();
    let off = frame
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3].iter().zip(expected).any(|(a, e)| a.abs_diff(e) > 1) || p[3] != 255)
        .count();
    assert_eq!(
        off, 0,
        "{off} pixels are not the background {DEFAULT_BACKGROUND}"
    );
}

/// The output size comes from the options.
#[test]
fn output_has_the_requested_size() {
    let mut compositor = Compositor::start_with("size", |o| o.size = (320, 200));
    compositor.settle();
    let frame = compositor.frame();
    assert_eq!((frame.width, frame.height), (320, 200));
    assert_pixel(&frame, 319, 199, DEFAULT_BACKGROUND.to_array(), 1);
}

/// When nothing changed, no frame is rendered, even if one is asked for.
#[test]
fn unchanged_scene_renders_no_new_frame() {
    let mut compositor = Compositor::start_fallback("unchanged");
    compositor.spawn_client(&["--window", "still=00ff00"]);
    compositor.wait_for_windows(&["still"]);

    let before = compositor.state.stats;
    compositor.run_for(Duration::from_millis(300));
    assert_eq!(
        compositor.state.stats.rendered, before.rendered,
        "a frame was rendered while idle"
    );

    // Ask for a frame explicitly: the output is due one, damage finds nothing.
    compositor.state.schedule_frame();
    compositor.run_until("the forced frame to be looked at", |c| {
        c.state.frame_is_current()
    });
    compositor.run_for(Duration::from_millis(50));
    let after = compositor.state.stats;
    assert_eq!(
        after.rendered, before.rendered,
        "an unchanged scene was rendered again"
    );
    assert!(
        after.unchanged > before.unchanged,
        "the forced frame was not evaluated"
    );
}
