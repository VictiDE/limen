//! The cursor plane (`limen::cursor_plane`) in the benchmark's terms: the
//! pointer moving over a still desktop, on the headless backend's made-up
//! cursor plane, draws no frame, renders nothing and sends no frame
//! callback; each step is a commit of the plane alone. Without the plane
//! every step is a frame (the cursor's old and new place repainted).
//!
//! Frame callbacks go out only when an output is due a frame
//! (`Limen::output_due`: rendered or unchanged) or, for a committed
//! callback nothing answered, about a second later (the sweep): both are
//! counted.

use std::time::Duration;

use limen::{backend::TestInput, render::profile::FrameStats};

use crate::scenes::{self, FRAME};

/// What the steps cost: frames due (rendered + unchanged), the renderer's
/// work, frame callbacks the sweep answered, plane-only commits.
#[derive(Debug, Default)]
struct Cost {
    due: u64,
    rendered: u64,
    work: FrameStats,
    swept: u64,
    plane_commits: u64,
}

fn moves(scene: &mut scenes::Scene, steps: u32, plane: bool) -> Cost {
    let c = &mut scene.c;
    let due = |c: &crate::harness::Compositor| c.state.stats.rendered + c.state.stats.unchanged;
    let commits = |c: &crate::harness::Compositor| {
        c.state
            .backend
            .as_headless()
            .unwrap()
            .fake_cursor_plane("HEADLESS-1")
            .map_or(0, |p| p.commits)
    };
    let (due0, rendered0, work0, swept0, commits0) = (
        due(c),
        c.state.stats.rendered,
        c.state.renderer.stats(),
        c.state.frame_callbacks.swept,
        commits(c),
    );
    for i in 0..steps {
        c.state
            .pointer_to(200.0 + f64::from(i) * 2.0, 300.0 + f64::from(i % 7));
        if plane {
            c.dispatch(Duration::ZERO);
        } else {
            // The frame the motion asks for, at the next step of the
            // manual clock.
            c.step(FRAME);
        }
    }
    c.run_for(Duration::from_millis(20));
    Cost {
        due: due(c) - due0,
        rendered: c.state.stats.rendered - rendered0,
        work: c.state.renderer.stats().since(&work0),
        swept: c.state.frame_callbacks.swept - swept0,
        plane_commits: commits(c) - commits0,
    }
}

#[test]
fn pointer_motion_over_a_still_desktop_draws_nothing_on_a_cursor_plane() {
    let mut scene = scenes::desktop("cursor-plane-idle", "1280x720", true, false);
    scene.c.state.clients.cursor.draw = true;
    scene.c.state.pointer_to(100.0, 300.0);
    scene.c.state.headless_fake_cursor_plane(Some((64, 64)));
    scene.c.step(FRAME);
    scene.c.settle();
    assert!(
        scene
            .c
            .state
            .backend
            .as_headless()
            .unwrap()
            .fake_cursor_plane("HEADLESS-1")
            .and_then(|p| p.shown.as_ref())
            .is_some(),
        "the cursor is on the plane"
    );
    let steps = 200;
    let on = moves(&mut scene, steps, true);
    eprintln!("with the cursor plane, {steps} pointer steps: {on:?}");
    assert_eq!(on.due, 0, "frames were due for pointer motion");
    assert_eq!(on.rendered, 0);
    assert_eq!(on.work.frames, 0);
    assert_eq!(on.work.pixels, 0);
    assert_eq!(on.swept, 0, "frame callbacks were answered");
    assert_eq!(
        on.plane_commits,
        u64::from(steps),
        "one plane commit per step"
    );

    // The same without the plane: a frame per step, the cursor's places
    // repainted.
    scene.c.state.headless_fake_cursor_plane(None);
    scene.c.step(FRAME);
    scene.c.settle();
    let off = moves(&mut scene, steps, false);
    eprintln!("composed, {steps} pointer steps: {off:?}");
    assert!(off.rendered >= u64::from(steps) - 1, "{off:?}");
    assert!(off.work.pixels > 0);
}
