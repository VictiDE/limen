//! Found in a soak run: limen woke 90 to 176 times a second in the walks' calm
//! periods, 12 in a fresh session. Two things are measured here.
//!
//! - **Idle after mixed use.** What a walk leaves behind (outputs added,
//!   turned, rescaled and removed, windows opened and closed, a gamma ramp
//!   set and let go, glass, popups, a client's dmabufs, monitors powered off
//!   and on with clients drawing) leaves no timer, frame clock or retry
//!   running: on a still desktop the loop's thread wakes a few times a
//!   second, as fresh, and no frame is drawn.
//! - **What a frame costs in wake-ups on lavapipe.** Every thread of the
//!   process is counted while frames are drawn: llvmpipe rasterizes on a
//!   pool of its own threads (one a core), woken several times for each
//!   frame (here, a small desktop, about 110 a frame). The soak counted
//!   every thread of limen's process: over its 33 calm periods the
//!   wake-ups were about 760 times the frames a second (r = 0.93; its
//!   desktops had bars, docks, wallpapers and glass on up to three
//!   outputs), and about 8 a second with no frame at all; so a calm
//!   period's wake-ups were its frames (one every few seconds), not limen
//!   waking for nothing.

use std::time::{Duration, Instant};

use limen::output::OutputSpec;

use crate::harness::Compositor;

/// Context switches of the calling thread (the loop's: the test runs it).
fn thread_switches() -> u64 {
    switches("/proc/thread-self/status")
}

/// Context switches of every thread of the process.
fn process_switches() -> u64 {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(Result::ok)
        .map(|t| switches(&t.path().join("status").display().to_string()))
        .sum()
}

fn switches(status: &str) -> u64 {
    std::fs::read_to_string(status)
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            l.starts_with("voluntary_ctxt_switches") || l.starts_with("nonvoluntary_ctxt_switches")
        })
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

fn frames(c: &Compositor) -> u64 {
    c.state
        .scene
        .outputs()
        .iter()
        .map(|o| c.state.backend.frames_submitted(o))
        .sum()
}

/// Runs the loop for `secs` with nothing to do but what limen asks of
/// itself (each turn waits up to a second): the loop's wake-ups a second
/// and the frames drawn.
fn idle(c: &mut Compositor, secs: f64) -> (f64, u64) {
    let (switches, drawn, started) = (thread_switches(), frames(c), Instant::now());
    let deadline = started + Duration::from_secs_f64(secs);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        c.dispatch(left.min(Duration::from_secs(1)));
    }
    (
        (thread_switches() - switches) as f64 / started.elapsed().as_secs_f64(),
        frames(c) - drawn,
    )
}

fn spec(size: (u32, u32), scale: f64, at: (i32, i32)) -> OutputSpec {
    OutputSpec {
        scale: Some(scale),
        position: Some(at),
        ..OutputSpec::with_size(size)
    }
}

/// See the module documentation. The budget on a still desktop: at most
/// 15 wake-ups of the loop's thread a second (a fresh one wakes about 5
/// times: the frame callback sweep and the clients' own), and no frame.
#[test]
fn limen_is_idle_after_mixed_use() {
    let mut c = Compositor::start_with("perf-idle", |o| {
        o.fallback_placement = true;
        o.outputs = vec![spec((1280, 720), 1.1, (0, 0))];
    });
    c.spawn_client(&[
        "--layer",
        "bar=203040",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--layer-exclusive",
        "40",
    ]);
    c.spawn_client(&["--window", "a=c84040", "--window", "b=4060c8"]);
    c.wait_for_windows_shown(&["a", "b"]);
    c.settle();
    let (fresh, fresh_frames) = idle(&mut c, 3.0);
    eprintln!("fresh: {fresh:.1} wake-ups a second, {fresh_frames} frames");

    // Mixed use, as a walk's steps.
    let busy = c.spawn_client(&[
        "--window",
        "glass=00000000",
        "--material",
        "inset=0;radius=12;blur=24;refraction=8,16;tint=80ffffff,0.2",
        "--window",
        "menu=505050",
        "--popup",
        "a06040",
        "--layer",
        "anim=305030",
        "--layer-anchor",
        "bottom,left,right",
        "--layer-size",
        "0x30",
        "--layer-frames",
    ]);
    let ramp = c.spawn_client(&["--gamma", "1,0.8,0.6"]);
    let dmabuf = c.spawn_client(&["--window", "dma=40c860", "--dmabuf"]);
    c.wait_for_windows_shown(&["glass", "menu"]);
    c.state
        .headless_add_output(spec((1024, 768), 1.5, (1164, 0)))
        .unwrap();
    c.settle();
    for (scale, transform) in [
        (1.75, smithay::utils::Transform::_90),
        (1.25, smithay::utils::Transform::_270),
    ] {
        let name = c.state.scene.outputs().last().unwrap().name();
        c.state
            .headless_reconfigure(
                &name,
                OutputSpec {
                    transform: Some(transform),
                    ..spec((1024, 768), scale, (1164, 0))
                },
            )
            .unwrap();
        c.settle();
    }
    c.state.power_off_monitors("the test");
    c.run_for(Duration::from_millis(1500));
    c.client(dmabuf).terminate();
    c.client(ramp).terminate();
    c.run_for(Duration::from_millis(500));
    c.state.power_on_monitors("the test");
    c.settle();
    let name = c.state.scene.outputs().last().unwrap().name();
    c.state.headless_remove_output(&name).unwrap();
    c.client(busy).terminate();
    c.run_until("the busy client's surfaces gone", |c| {
        c.state.scene.toplevels().count() == 2
    });
    c.settle();

    // Frames: every thread's wake-ups for each (windows opened and
    // closed: the frames that show them come and go).
    let (all, drawn) = (process_switches(), frames(&c));
    for i in 0..4 {
        let app = format!("f{i}");
        let w = c.spawn_client(&["--window", &format!("{app}=808080")]);
        c.wait_for_windows_shown(&[app.as_str()]);
        c.settle();
        c.client(w).terminate();
        c.run_until("the window gone", |c| {
            c.state.scene.toplevels().count() == 2
        });
        c.settle();
    }
    let drawn = frames(&c) - drawn;
    let per_frame = (process_switches() - all) as f64 / drawn.max(1) as f64;
    eprintln!("{drawn} frames: {per_frame:.0} wake-ups of the process's threads a frame");
    assert!(drawn > 0, "the windows drew no frame");

    c.run_for(Duration::from_millis(500));
    let (after, after_frames) = idle(&mut c, 3.0);
    eprintln!("after mixed use: {after:.1} wake-ups a second, {after_frames} frames");
    assert!(
        after <= 15.0,
        "limen's loop wakes {after:.1} times a second on a still desktop after mixed use (fresh: {fresh:.1})"
    );
    assert_eq!(
        after_frames, 0,
        "frames drawn on a still desktop after mixed use"
    );
}
