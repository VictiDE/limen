//! The card out of memory (found in a soak run, `render::memory`): what limen
//! does when the GPU has no memory for its own allocations, made to happen
//! on any device by the test hook (`CardMemory::fail_next`: the next N
//! allocations of a class report out of memory after the thing was made).
//!
//! Every frame is checked against a full repaint (`render::verify`), and no
//! GPU error may reach the test: nothing invalid is ever used.

use std::time::{Duration, Instant};

use limen::render::{capture::RgbaImage, memory::AllocClass};
use smithay::reexports::wayland_server::Resource as _;

use crate::scenes::{self, BAR, Scene};

const SIZE: &str = "640x360";

fn checked(name: &str) -> Scene {
    let mut scene = scenes::desktop(name, SIZE, true, true);
    scene.c.state.renderer.verify_damage = true;
    scene.frame();
    scene
}

/// The pixels of `rect` (x, y, width, height) of `frame`.
fn crop(frame: &RgbaImage, rect: (u32, u32, u32, u32)) -> Vec<u8> {
    let (x, y, w, h) = rect;
    (y..y + h)
        .flat_map(|row| {
            let i = ((row * frame.width + x) * 4) as usize;
            frame.pixels[i..i + (w * 4) as usize].to_vec()
        })
        .collect()
}

/// The terminal of the desktop scene (640x360: at 40, 56, 360x216).
fn terminal_of(frame: &RgbaImage) -> Vec<u8> {
    crop(frame, (40, 56, 360, 216))
}

/// The inside of the glass bar, away from its rim light.
fn bar_inside(frame: &RgbaImage) -> Vec<u8> {
    crop(frame, (8, 8, frame.width - 16, BAR as u32 - 16))
}

/// The largest difference of two pictures' bytes.
fn max_difference(a: &[u8], b: &[u8]) -> u8 {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.abs_diff(*y))
        .max()
        .unwrap_or(0)
}

/// The next frame drawn in full.
fn full_frame(scene: &mut Scene) -> RgbaImage {
    scene.c.state.backend.forget_frames();
    scene.c.state.mark_changed();
    scene.frame();
    scene.c.frame()
}

/// Runs the compositor until `done`, failing after `within`.
fn run_until(scene: &mut Scene, what: &str, within: Duration, done: impl Fn(&Scene) -> bool) {
    let deadline = Instant::now() + within;
    while !done(scene) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        scene.c.dispatch(Duration::from_millis(5));
    }
}

/// A client's new buffer the card has no memory to import: the surface
/// keeps its last content (it is not left out, as a buffer the GPU refuses
/// is), the import is tried again with back-off, not at every frame, and
/// the same buffer shows once the card takes it.
#[test]
fn a_buffer_the_card_cannot_take_keeps_the_last_content() {
    let mut scene = checked("memory-import");
    let terminal = scene.server_surface("terminal").id();
    let before = scene.c.frame();
    scene
        .c
        .state
        .renderer
        .memory
        .fail_next(AllocClass::Import, u32::MAX);
    // The cursor blinks: the terminal commits its other buffer, and the
    // card refuses it.
    scene.frame();
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(400) {
        scene.c.dispatch(Duration::from_millis(5));
    }
    let memory = &scene.c.state.renderer.memory;
    let refused = memory.refused_count(AllocClass::Import);
    // At the first try, and after 100 ms (the next is 500 ms later).
    assert!(
        (1..=3).contains(&refused),
        "tried {refused} times in 400 ms"
    );
    assert!(memory.short());
    assert!(!scene.c.state.renderer.is_quarantined(&terminal));
    let kept = scene.c.frame();
    assert_eq!(
        terminal_of(&kept),
        terminal_of(&before),
        "the terminal's last content did not stay"
    );
    // The card takes it again: the same buffer shows, by itself.
    scene
        .c
        .state
        .renderer
        .memory
        .fail_next(AllocClass::Import, 0);
    run_until(
        &mut scene,
        "the import tried again",
        Duration::from_secs(8),
        |s| terminal_of(&s.c.frame()) != terminal_of(&before) && s.c.state.frame_done(),
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
    assert_eq!(scene.c.state.stats.failed, 0);
}

/// The images of a glass capture (the blur ladder) the card has no memory
/// for: the glass is drawn without blur (its tint over the sharp
/// wallpaper), nothing fails; once frames are whole again, every output is
/// repainted with the blur, and the episode ends.
#[test]
fn glass_without_memory_for_its_blur_is_drawn_without_it() {
    let mut scene = checked("memory-blur");
    let blurred = full_frame(&mut scene);
    // What the bar's glass is without blur: its tint over the sharp
    // wallpaper (the blur limited to nothing, `[render] max_blur_radius`).
    scene.c.state.renderer.max_blur_sigma = Some(0.0);
    let sharp = full_frame(&mut scene);
    scene.c.state.renderer.max_blur_sigma = None;
    assert_eq!(bar_inside(&full_frame(&mut scene)), bar_inside(&blurred));
    assert!(
        max_difference(&bar_inside(&sharp), &bar_inside(&blurred)) > 8,
        "the scene's bar shows no blur to lose"
    );

    scene.c.state.renderer.memory.fail_next(AllocClass::Blur, 1);
    // The output's images go (as after a lost frame): the next frame makes
    // its capture again, and the card refuses it.
    let lean = full_frame(&mut scene);
    let memory = &scene.c.state.renderer.memory;
    assert_eq!(memory.refused_count(AllocClass::Blur), 1);
    assert!(memory.lean());
    let d = max_difference(&bar_inside(&lean), &bar_inside(&sharp));
    assert!(
        d <= 3,
        "the bar is not its tint over the sharp wallpaper: {d} off"
    );
    // Lean frames go on, with the damage check.
    for _ in 0..3 {
        scene.frame();
    }
    assert!(scene.c.state.renderer.material_stats().lean_regions >= 1);

    // The card has room again: the next frames are whole.
    scene.c.state.renderer.memory.end_lean_for_test();
    scene.frame();
    run_until(&mut scene, "a whole frame", Duration::from_secs(3), |s| {
        !s.c.state.renderer.memory.short() && s.c.state.frame_done()
    });
    let whole = scene.c.frame();
    // As before, up to the kept capture's updates (a few levels).
    let d = max_difference(&bar_inside(&whole), &bar_inside(&blurred));
    assert!(d <= 6, "the blur did not come back: {d} off");
    let from_lean = max_difference(&bar_inside(&whole), &bar_inside(&lean));
    assert!(from_lean > 8, "still drawn without blur: {from_lean} off");
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
    assert_eq!(scene.c.state.stats.failed, 0);
    assert_eq!(
        scene.c.state.renderer.memory.describe()["episodes"],
        1,
        "one episode"
    );
}

/// A frame whose own image the card has no memory for, even lean: nothing
/// is presented (the output keeps its last frame), and the next try waits
/// out the back-off instead of asking the card at every refresh; once the
/// card has room, the frame is drawn by itself.
#[test]
fn a_frame_the_card_cannot_take_keeps_the_last_one_and_backs_off() {
    let mut scene = checked("memory-frame");
    let output = scene.c.state.scene.outputs()[0].clone();
    let shown = scene.c.frame();
    let submitted = scene.c.state.backend.frames_submitted(&output);
    scene
        .c
        .state
        .renderer
        .memory
        .fail_next(AllocClass::Frame, u32::MAX);
    scene.c.state.backend.forget_frames();
    scene.c.state.mark_changed();
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(400) {
        scene.c.dispatch(Duration::from_millis(5));
    }
    let refused = scene
        .c
        .state
        .renderer
        .memory
        .refused_count(AllocClass::Frame);
    // The first try and its lean retry, the same 100 ms later; the next
    // ones are 500 ms after that (at the output's rate it would be dozens).
    assert!((2..=4).contains(&refused), "{refused} tries in 400 ms");
    assert_eq!(
        scene.c.state.backend.frames_submitted(&output),
        submitted,
        "a frame was presented"
    );
    assert_eq!(
        scene.c.frame().pixels,
        shown.pixels,
        "the last frame did not stay"
    );
    scene
        .c
        .state
        .renderer
        .memory
        .fail_next(AllocClass::Frame, 0);
    run_until(
        &mut scene,
        "the frame drawn again",
        Duration::from_secs(4),
        |s| s.c.state.backend.frames_submitted(&output) > submitted,
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}
