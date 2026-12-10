//! A mouse at 8000 reports a second (`input::pointer`, `docs/performance.md`,
//! "The pointer at a mouse's report rate"): the client under the pointer is
//! told of the motion at most once per frame period, with one hit test each
//! time; its relative motion adds up to what the device reported; a button
//! comes after the motion before it; and once the mouse is still nothing
//! more is sent, drawn or armed.
//!
//! The motions come from limen's test feed (`input::feed`): a thread of its
//! own queues them at the rate asked for, and the loop takes what is queued
//! in one dispatch, as libinput's source does.

use std::{
    sync::atomic::Ordering,
    time::{Duration, Instant},
};

use limen::{backend::TestInput, input::InputEvent};
use wayland_protocols::wp::relative_pointer::zv1::client::zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1;

use crate::{
    client::{ClientState, TestClient},
    harness::Compositor,
};

const BTN_LEFT: u32 = 0x110;

/// What the client got: `pointer-motion` events, and the relative motion
/// summed (accelerated x, y).
fn received(state: &ClientState) -> (usize, [f64; 2]) {
    let motions = state
        .log
        .iter()
        .filter(|l| l.starts_with("pointer-motion"))
        .count();
    let mut sum = [0.0; 2];
    for l in state.log.iter().filter(|l| l.starts_with("relative ")) {
        let v: Vec<f64> = l
            .split(' ')
            .skip(1)
            .map(|v| v.parse().expect("a number"))
            .collect();
        sum[0] += v[0];
        sum[1] += v[1];
    }
    (motions, sum)
}

/// The time limen's loop spent in these stages so far (`wakes`), ms.
fn spent_ms(stages: &[&str]) -> f64 {
    // This test's compositor's alone: the tests beside it in this process
    // handle input too.
    stages.iter().map(|s| limen::wakes::spent_here_ms(s)).sum()
}

/// Pumps the client and the compositor for `d`.
fn pump_for(client: &mut TestClient, c: &mut Compositor, d: Duration) {
    let until = Instant::now() + d;
    while Instant::now() < until {
        client.pump(c).expect("the connection broke");
    }
}

#[test]
fn a_mouse_at_8000_reports_a_second_is_told_once_a_frame() {
    told_once_a_frame("pointer-rate", 60.0);
}

/// The same on a 240 Hz output: a frame period is shorter, the client is
/// told more often, and limen's own time per motion stays small.
#[test]
fn a_mouse_at_8000_reports_a_second_is_told_once_a_frame_at_240_hz() {
    told_once_a_frame("pointer-rate-240", 240.0);
}

fn told_once_a_frame(name: &str, hz: f64) {
    let mut c = Compositor::start_with(name, |o| {
        o.fallback_placement = true;
        o.outputs = vec![format!("1280x800:hz={hz}").parse().expect("an output spec")];
    });
    c.state.clients.cursor.draw = true;
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    let relative: ZwpRelativePointerManagerV1 = client.bind(1);
    let _relative_pointer = relative.get_relative_pointer(&pointer, &client.qh, ());
    client.window(&mut c, "mouse", 0x203040);
    let g = c.window_geometry("mouse");
    let centre = (
        f64::from(g.loc.x + g.size.w / 2),
        f64::from(g.loc.y + g.size.h / 2),
    );
    c.state.pointer_to(centre.0, centre.1);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    pump_for(&mut client, &mut c, Duration::from_millis(100));
    client.state.log.clear();

    let rendered0 = c.state.stats.rendered;
    let spent0 = spent_ms(&["input", "after-dispatch"]);
    let hits0 = c.state.scene.hit_tests.load(Ordering::Relaxed);
    let fed0 = c.state.input.feed.state;
    // A second at 8000 a second along a circle of 40 pixels inside the
    // window, one way and back (the path is a whole turn).
    let seconds = 1.0;
    c.state.feed_motion(8000.0, seconds, 40.0, 1).unwrap();
    let started = Instant::now();
    client.pump_until(&mut c, "the feed to end", |_, c| {
        !c.state.input.feed.state.running || c.state.input.feed.state.fed - fed0.fed >= 8000
    });
    // What the last motions owe is told within a frame period.
    pump_for(&mut client, &mut c, Duration::from_millis(100));
    let elapsed = started.elapsed().as_secs_f64();
    let feed = c.state.input.feed.state;
    let fed = feed.fed - fed0.fed;
    assert!(fed >= 7900, "the feed made only {fed} motions");
    let (motions, sum) = received(&client.state);
    let frames = c.state.stats.rendered - rendered0;
    let hits = c.state.scene.hit_tests.load(Ordering::Relaxed) - hits0;
    let per_frame = (hz * elapsed).ceil() as usize;
    let spent = spent_ms(&["input", "after-dispatch"]) - spent0;
    eprintln!(
        "pointer rate at {hz} Hz: {fed} motions in {elapsed:.2} s, {} dispatches: {motions} motion events, \
         {frames} frames, {hits} hit tests (at most {per_frame} frames' worth); {spent:.0} ms handling input",
        feed.dispatches - fed0.dispatches
    );
    // Handling a motion is small: well under a sixth of the time in a
    // release build (wall time of the loop's thread, which on a loaded
    // host waits too; a debug build is several times slower).
    if !cfg!(debug_assertions) {
        assert!(
            spent <= 150.0 * elapsed,
            "{spent:.0} ms of input handling in {elapsed:.2} s"
        );
    }
    // At most one motion event per frame period (a few more for the first
    // and the last), never one per report.
    assert!(
        motions <= per_frame + 4,
        "{motions} motion events for {per_frame} frame periods"
    );
    assert!(motions >= 10, "the client heard almost nothing: {motions}");
    // Two hit tests a time the client is told (its motion and its
    // relative motion), and one a frame for the cursor's damage at most.
    assert!(
        hits as usize <= 3 * (per_frame + 4),
        "{hits} hit tests for {per_frame} frame periods"
    );
    assert!(
        frames as usize <= per_frame + 2,
        "{frames} frames for {per_frame} frame periods"
    );
    // The relative motion adds up to what the device reported: coalesced,
    // and carried over the protocol's 1/256 steps.
    let want = [feed.sum[0] - fed0.sum[0], feed.sum[1] - fed0.sum[1]];
    for i in 0..2 {
        assert!(
            (sum[i] - want[i]).abs() <= 1.0 / 256.0,
            "relative motion summed to {sum:?}, the device's to {want:?}"
        );
    }

    // Still: nothing more is sent, drawn or armed.
    c.settle();
    let log_len = client.state.log.len();
    let rendered = c.state.stats.rendered;
    pump_for(&mut client, &mut c, Duration::from_millis(300));
    assert_eq!(
        client.state.log[log_len..],
        [] as [String; 0],
        "events after the mouse stopped"
    );
    assert_eq!(
        c.state.stats.rendered, rendered,
        "frames after the mouse stopped"
    );
    assert!(c.state.input.motion.timer.is_none() && !c.state.input.motion.pending());
}

#[test]
fn a_button_comes_after_the_motion_before_it() {
    let mut c = Compositor::start_fallback("pointer-order");
    let mut client = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = client.seat();
    client.window(&mut c, "order", 0x405060);
    let g = c.window_geometry("order");
    let (x, y) = (g.loc.x + 50, g.loc.y + 50);
    c.state.pointer_to(f64::from(x), f64::from(y));
    client.roundtrip(&mut c).unwrap();
    pump_for(&mut client, &mut c, Duration::from_millis(50));
    client.state.log.clear();
    // Several motions and a press in one dispatch, as a fast mouse's
    // reports come: the press is at the last position, told before it.
    for i in 1..=5 {
        c.state.inject(InputEvent::PointerMotion {
            x: f64::from(x + i * 3),
            y: f64::from(y),
        });
    }
    c.state.button(BTN_LEFT, true);
    c.state.inject(InputEvent::PointerMotion {
        x: f64::from(x + 40),
        y: f64::from(y),
    });
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    pump_for(&mut client, &mut c, Duration::from_millis(50));
    let log: Vec<&String> = client
        .state
        .log
        .iter()
        .filter(|l| l.starts_with("pointer-motion") || l.starts_with("button"))
        .collect();
    assert!(log.len() >= 4, "{log:?}");
    assert_eq!(log[0], "pointer-motion 65 50", "{log:?}");
    assert!(
        log[1].starts_with("button") && log[1].contains("pressed"),
        "{log:?}"
    );
    assert_eq!(log[2], "pointer-motion 90 50", "{log:?}");
    assert!(log[3].starts_with("button"), "{log:?}");
}
