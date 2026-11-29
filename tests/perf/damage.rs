//! The benchmark's scenes, small, with the damage check on: every frame is
//! also rendered in full and compared byte for byte (`render::verify`), and
//! what a frame repaints is measured against a full repaint.

use limen::render::profile::FrameStats;

use crate::scenes::{self, Change, Scene};

/// Runs `frames` frames of the scene with the damage check on; returns the
/// work of those frames.
fn checked(scene: &mut Scene, frames: u32) -> FrameStats {
    scene.c.state.renderer.verify_damage = true;
    // With a simulated swapchain (`LIMEN_TEST_SWAPCHAIN`), images older
    // than the last full frame get it first, in full; checked too, but not
    // measured: the costs are those of frames that follow each other.
    for _ in 1..limen::backend::headless::swapchain_from_env() {
        scene.frame();
    }
    let verified = scene.c.state.renderer.verified_frames;
    let rendered = scene.c.state.stats.rendered;
    let before = scene.c.state.renderer.stats();
    for _ in 0..frames {
        scene.frame();
    }
    let stats = scene.c.state.renderer.stats().since(&before);
    let rendered = scene.c.state.stats.rendered - rendered;
    assert_eq!(
        scene.c.state.renderer.verified_frames - verified,
        rendered,
        "every rendered frame was checked"
    );
    if !matches!(scene.change, Change::None) {
        // A spring's retarget may take a frame to reach the scene.
        assert!(
            rendered + 2 >= u64::from(frames),
            "{rendered} frames rendered"
        );
    }
    stats
}

/// What one frame of the scene costs when painted in full.
fn full_frame(scene: &mut Scene) -> FrameStats {
    scene.c.state.renderer.verify_damage = false;
    scene.c.state.backend.reset_damage();
    let before = scene.c.state.renderer.stats();
    scene.frame();
    scene.c.state.renderer.stats().since(&before)
}

const SIZE: &str = "1280x720";

#[test]
fn a_blinking_cursor_repaints_its_cell() {
    let mut scene = scenes::desktop("damage-blink", SIZE, false, true);
    let full = full_frame(&mut scene);
    let stats = checked(&mut scene, 8);
    // Each frame: the cell (and a texel of filtering around it), not the
    // output.
    let per_frame = stats.pixels / stats.frames.max(1);
    assert!(
        per_frame * 100 < full.pixels,
        "{per_frame} pixels a frame, {} in full",
        full.pixels
    );
    // Only the damaged cell of the terminal is uploaded.
    assert_eq!(stats.upload_bytes, 8 * 9 * 18 * 4, "{stats:?} {full:?}");
}

#[test]
fn a_blinking_cursor_under_a_glass_bar() {
    let mut scene = scenes::desktop("damage-blink-bar", SIZE, true, true);
    let full = full_frame(&mut scene);
    // One frame to take the capture again after the full one.
    scene.frame();
    let captures = scene.c.state.renderer.material_stats().captures;
    let stats = checked(&mut scene, 8);
    // The cell is within reach of the bar's blur: the bar's capture is
    // brought up to date around it, and the glass redrawn where it reads
    // that; no capture is taken again.
    assert_eq!(scene.c.state.renderer.material_stats().captures, captures);
    let per_frame = stats.pixels / stats.frames.max(1);
    assert!(
        per_frame * 5 < full.pixels,
        "{per_frame} pixels a frame, {} in full",
        full.pixels
    );
}

/// The clock on the glass bar changes the bar's own surface, not what is
/// behind its glass: the capture the last frame left is drawn from again,
/// none is taken.
#[test]
fn a_clock_on_the_glass_bar_reuses_the_capture() {
    let mut scene = scenes::clock("damage-clock", SIZE);
    let captures = scene.c.state.renderer.material_stats().captures;
    let stats = checked(&mut scene, 8);
    assert_eq!(scene.c.state.renderer.material_stats().captures, captures);
    // The digits' box, its glass and the bar's surface over it.
    assert!(stats.pixels / stats.frames.max(1) < 40_000, "{stats:?}");
}

#[test]
fn a_window_moving_under_a_spring() {
    let mut scene = scenes::spring("damage-spring", SIZE);
    checked(&mut scene, 30);
}

#[test]
fn a_video_like_surface() {
    let mut scene = scenes::video("damage-video", SIZE);
    let stats = checked(&mut scene, 6);
    // The surface and the present pass; no background under it.
    let output = 1280 * 720;
    assert_eq!(stats.pixels / stats.frames.max(1), 2 * output, "{stats:?}");
}

/// Under an opaque full-screen surface nothing is drawn: not the
/// wallpaper, not the window, not the glass bar, and no capture is taken
/// for the bar.
#[test]
fn what_a_full_screen_surface_hides_is_not_drawn() {
    let mut scene = scenes::video_over("damage-video-over", SIZE, true);
    let captures = scene.c.state.renderer.material_stats().captures;
    let stats = checked(&mut scene, 6);
    assert_eq!(scene.c.state.renderer.material_stats().captures, captures);
    let output = 1280 * 720;
    assert_eq!(stats.pixels / stats.frames.max(1), 2 * output, "{stats:?}");
    assert_eq!(stats.draws / stats.frames.max(1), 2, "{stats:?}");
}

#[test]
fn windows_with_glass_frames() {
    let mut scene = scenes::glass_frames("damage-frames", SIZE);
    checked(&mut scene, 30);
}

#[test]
fn an_overview_of_views() {
    let mut scene = scenes::overview("damage-overview", SIZE);
    checked(&mut scene, 30);
}

#[test]
fn two_outputs_one_of_them_changing() {
    let mut scene = scenes::two_outputs("damage-two", (1280, 720), (960, 540));
    let unchanged = scene.c.state.stats.unchanged;
    checked(&mut scene, 8);
    // The second output found nothing to do every time.
    assert!(scene.c.state.stats.unchanged - unchanged >= 8);
}

#[test]
fn an_idle_desktop_renders_nothing() {
    let mut scene = scenes::desktop("damage-idle", SIZE, true, false);
    let rendered = scene.c.state.stats.rendered;
    let before = scene.c.state.renderer.stats();
    for output in scene.c.state.backend.outputs() {
        scene.c.state.output_due(&output);
    }
    scene.c.run_for(std::time::Duration::from_millis(300));
    assert_eq!(scene.c.state.stats.rendered, rendered);
    assert_eq!(
        scene.c.state.renderer.stats().since(&before),
        FrameStats::default()
    );
}

/// Glass half off the output's left (and top) edge over a
/// cursor cell that blinks at the edge. The glass's kept capture is brought
/// up to date around the cell; its repaint once reached outside the image,
/// wgpu rejected every such frame and the output kept stale pixels. Every
/// frame is checked against a full repaint, and any GPU error fails the
/// test (`harness::Compositor::dispatch`).
#[test]
fn glass_off_the_edge_over_a_blinking_cell() {
    for (name, off, off_top) in [
        ("damage-glass-left-edge", 100, 0),
        ("damage-glass-corner", 100, 60),
    ] {
        let mut scene = scenes::glass_at_the_edge(name, SIZE, off, off_top);
        // One frame to take the capture after the scene settled.
        scene.frame();
        let captures = scene.c.state.renderer.material_stats().captures;
        let updates = scene.c.state.renderer.material_stats().updates;
        checked(&mut scene, 8);
        let stats = scene.c.state.renderer.material_stats();
        assert_eq!(stats.captures, captures, "{name}: the capture is kept");
        assert!(
            stats.updates >= updates + 8,
            "{name}: and brought up to date"
        );
        assert_eq!(scene.c.state.stats.failed, 0);
        assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
    }
}
