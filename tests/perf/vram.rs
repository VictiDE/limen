//! limen's GPU memory (`render::accounting`, `docs/memory.md`): the glass
//! ladder has its full-resolution levels only while a blur reads them, and
//! draws the same picture without them; outputs that are dark, or have
//! had no glass for a while, keep none.

use limen::render::{accounting::Report, capture::RgbaImage};

use crate::scenes::{self, Scene};

/// The bytes of the backdrop ladder of every output (its textures are
/// labelled `backdrop ...`, `render::passes::backdrop`).
fn ladder_bytes(scene: &Scene) -> u64 {
    scene.c.state.renderer.gpu.poll();
    Report::of(&scene.c.state.renderer.gpu)
        .items
        .iter()
        .filter(|i| i.what.starts_with("backdrop"))
        .map(|i| i.bytes)
        .sum()
}

/// Whether each output keeps a pyramid, and whether it has the
/// full-resolution levels.
fn pyramids(scene: &mut Scene) -> Vec<Option<bool>> {
    scene
        .c
        .state
        .backend
        .as_headless_mut()
        .expect("a headless compositor")
        .render_states()
        .map(|s| s.pyramid_kind())
        .collect()
}

/// The next frame drawn in full.
fn full_frame(scene: &mut Scene) -> RgbaImage {
    scene.c.state.backend.forget_frames();
    scene.c.state.mark_changed();
    scene.frame();
    scene.c.frame()
}

/// The bar's blur (22 px) reads no full-resolution level: the pyramid has
/// none, takes about half the memory, and the frame is the same, byte for
/// byte, as one drawn with them.
#[test]
fn the_ladder_without_its_finest_levels_draws_the_same_picture() {
    let mut scene = scenes::desktop("vram-same", "640x360", true, false);
    scene.c.state.renderer.verify_damage = true;
    let half = full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    let half_bytes = ladder_bytes(&scene);

    scene.c.state.renderer.set_fine_ladder(true);
    let fine = full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(true)]);
    let fine_bytes = ladder_bytes(&scene);
    assert!(
        half.pixels == fine.pixels,
        "the frame differs without the ladder's full-resolution levels"
    );
    // 640x360 (640x384 padded): about 9 MB with them, 4 without (the
    // damage check's reference has a ladder too).
    assert!(
        half_bytes * 10 < fine_bytes * 6,
        "the ladder took {half_bytes} bytes without its finest levels, {fine_bytes} with them"
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// A blur that reads the full-resolution levels (here the bar's, held
/// under 2 px by `max_blur_sigma`) gets a pyramid that has them at once;
/// it keeps them while such blurs come and go, and lets go of them
/// `FINE_GRACE_FRAMES` frames after the last.
#[test]
fn a_fine_blur_gets_the_finest_levels_and_they_go_later() {
    use limen::render::passes::material::FINE_GRACE_FRAMES;
    let mut scene = scenes::desktop("vram-fine", "320x200", true, true);
    scene.c.state.renderer.verify_damage = true;
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);

    scene.c.state.renderer.max_blur_sigma = Some(1.5);
    full_frame(&mut scene);
    assert_eq!(
        pyramids(&mut scene),
        [Some(true)],
        "no fine levels for a fine blur"
    );

    // The blinking cursor's frames (painted in part: a full repaint
    // forgets the pyramid), checked against full repaints.
    scene.c.state.renderer.max_blur_sigma = None;
    scene.frame();
    assert_eq!(
        pyramids(&mut scene),
        [Some(true)],
        "the fine levels went at once"
    );
    let mut frames = 1;
    while pyramids(&mut scene) == [Some(true)] {
        scene.frame();
        frames += 1;
        assert!(
            frames <= FINE_GRACE_FRAMES + 2,
            "the fine levels stayed {frames} frames"
        );
    }
    assert!(
        frames >= FINE_GRACE_FRAMES,
        "the fine levels went after {frames} frames"
    );
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// The bytes of every image an output keeps between frames: its working
/// image, glass ladder and animation layers (`Kind::Output` and
/// `Kind::Effects`; the headless backend's own target apart).
fn output_bytes(scene: &Scene) -> u64 {
    use limen::render::accounting::Kind;
    scene.c.state.renderer.gpu.poll();
    Report::of(&scene.c.state.renderer.gpu)
        .items
        .iter()
        .filter(|i| matches!(i.kind, Some(Kind::Output | Kind::Effects)))
        .filter(|i| i.what != "headless output")
        .map(|i| i.bytes)
        .sum()
}

/// Monitors powered off let go of every image their outputs keep between
/// frames; the wake draws the same frame again, in full.
#[test]
fn dark_outputs_keep_no_images() {
    let mut scene = scenes::desktop("vram-dark", "640x360", true, false);
    scene.c.state.renderer.verify_damage = true;
    let lit = full_frame(&mut scene);
    let kept = output_bytes(&scene);
    // The working image (640x360) and the ladder at least.
    assert!(kept > 640 * 360 * 8, "{kept} bytes kept while lit");

    scene.c.state.power_off_monitors("a test");
    let states: Vec<bool> = scene
        .c
        .state
        .backend
        .as_headless_mut()
        .unwrap()
        .render_states()
        .map(|s| s.has_working_image() || s.pyramid_kind().is_some())
        .collect();
    assert_eq!(states, [false], "a dark output kept its images");
    let dark = output_bytes(&scene);
    assert!(dark < 64 * 1024, "{dark} bytes kept while dark");

    scene.c.state.power_on_monitors("a test");
    let woken = full_frame(&mut scene);
    assert!(
        woken.pixels == lit.pixels,
        "the frame after the wake is not the one before"
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// Frames without glass (high contrast draws none) let go of the output's
/// pyramid `IDLE_GLASS_FRAMES` frames later; glass coming back makes it
/// again.
#[test]
fn an_output_without_glass_lets_go_of_its_ladder() {
    use limen::render::passes::material::IDLE_GLASS_FRAMES;
    let mut scene = scenes::desktop("vram-no-glass", "320x200", true, true);
    scene.c.state.renderer.verify_damage = true;
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    scene.c.state.set_high_contrast(true);
    let mut frames = 0;
    while pyramids(&mut scene) != [None] {
        scene.frame();
        frames += 1;
        assert!(
            frames <= IDLE_GLASS_FRAMES + 2,
            "the ladder stayed {frames} frames without glass"
        );
    }
    assert!(
        frames > IDLE_GLASS_FRAMES,
        "the ladder went after {frames} frames"
    );
    assert_eq!(
        ladder_bytes(&scene),
        0,
        "the ladder's images are still there"
    );
    scene.c.state.set_high_contrast(false);
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// Under a full-screen video that hides the glass bar, the output keeps
/// no ladder for long.
#[test]
fn a_full_screen_video_leaves_no_ladder() {
    use limen::render::passes::material::IDLE_GLASS_FRAMES;
    let mut scene = scenes::video_over("vram-video", "640x360", true);
    for _ in 0..IDLE_GLASS_FRAMES + 2 {
        scene.frame();
    }
    assert_eq!(pyramids(&mut scene), [None]);
    assert_eq!(ladder_bytes(&scene), 0);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// `memory trim` (and the card short of memory) lets go of the glass
/// ladders; the next frames make them again and draw the same.
#[test]
fn trimming_lets_go_of_the_ladders() {
    let mut scene = scenes::desktop("vram-trim", "640x360", true, false);
    scene.c.state.renderer.verify_damage = true;
    let before = full_frame(&mut scene);
    assert!(ladder_bytes(&scene) > 0);
    scene.c.state.backend.trim();
    assert_eq!(pyramids(&mut scene), [None]);
    assert_eq!(
        ladder_bytes(&scene),
        0,
        "the ladder's images are still there"
    );
    let after = full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    assert!(before.pixels == after.pixels, "the frame changed");
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}
