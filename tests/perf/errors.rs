//! Frames the GPU rejects (`render::errors`, `docs/gpu-errors.md`): a
//! submission wgpu refuses is dropped whole, so the frame was never drawn.
//! The renderer must notice, forget what it believed the frame changed, and
//! draw the frame again without what caused the error, so that one bad
//! surface (or one bad plan) never freezes an output with stale pixels.
//!
//! The errors are made by the renderer's test hook
//! (`Renderer::inject_invalid_draw`), and by a client's oversized buffer.
//! Every frame is checked against a full repaint (`render::verify`).

use limen::render::InvalidDraw;
use smithay::reexports::wayland_server::Resource as _;

use crate::scenes::{self, Scene};

const SIZE: &str = "640x360";

/// The scene with the damage check on; its GPU errors are the test's to
/// look at.
fn checked(name: &str) -> Scene {
    let mut scene = scenes::desktop(name, SIZE, true, true);
    scene.c.state.renderer.verify_damage = true;
    scene.c.allow_gpu_errors = true;
    // One frame drawn as usual first.
    scene.frame();
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
    scene
}

/// Whether the output's last frame drew `surface`.
fn shows(
    scene: &mut Scene,
    surface: &smithay::reexports::wayland_server::backend::ObjectId,
) -> bool {
    scene
        .c
        .state
        .backend
        .as_headless_mut()
        .unwrap()
        .render_states()
        .next()
        .unwrap()
        .shows(surface)
}

/// Runs `n` frames; each is rendered (none failed, none left on the
/// screen stale: every one is checked against a full repaint).
fn frames_keep_coming(scene: &mut Scene, n: u64) {
    let rendered = scene.c.state.stats.rendered;
    for _ in 0..n {
        scene.frame();
    }
    assert_eq!(scene.c.state.stats.rendered, rendered + n);
    assert_eq!(scene.c.state.stats.failed, 0);
}

#[test]
fn a_refused_import_leaves_the_surface_out_until_it_commits_again() {
    let mut scene = checked("errors-import");
    let terminal = scene.server_surface("terminal").id();
    assert!(shows(&mut scene, &terminal));
    scene
        .c
        .state
        .renderer
        .inject_invalid_draw(InvalidDraw::Import(terminal.clone()));
    // The cursor blinks: the terminal's new buffer is imported, and the GPU
    // refuses the import. The frame is drawn without it; no frame is
    // rejected.
    frames_keep_coming(&mut scene, 1);
    let errors = &scene.c.state.renderer.gpu_errors;
    assert_eq!(errors.total, 1);
    assert_eq!(errors.rejected_frames, 0);
    assert!(scene.c.state.renderer.is_quarantined(&terminal));
    assert!(!shows(&mut scene, &terminal));
    let messages = scene.c.state.renderer.gpu_errors.take_new();
    assert!(
        messages.len() == 1 && messages[0].contains("importing a buffer"),
        "{messages:?}"
    );
    // Its next commit is drawn again.
    frames_keep_coming(&mut scene, 3);
    assert!(!scene.c.state.renderer.is_quarantined(&terminal));
    assert!(shows(&mut scene, &terminal));
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 1);
}

#[test]
fn a_rejected_plan_is_drawn_again_in_full() {
    let mut scene = checked("errors-scissor");
    let verified = scene.c.state.renderer.verified_frames;
    // An error of the renderer's own that no surface caused (an invalid
    // scissor): the partial frame is rejected, and drawn
    // again in full, which the GPU takes.
    scene
        .c
        .state
        .renderer
        .inject_invalid_draw(InvalidDraw::Scissor);
    let before = scene.c.state.renderer.stats();
    frames_keep_coming(&mut scene, 1);
    let full = scene.c.state.renderer.stats().since(&before);
    let errors = &scene.c.state.renderer.gpu_errors;
    assert_eq!(errors.rejected_frames, 1);
    assert_eq!(errors.total, 1);
    assert!(
        scene.c.state.renderer.verified_frames > verified,
        "the frame drawn again was checked"
    );
    // Nothing is left out, and the frames after it are partial again.
    let terminal = scene.server_surface("terminal").id();
    assert!(shows(&mut scene, &terminal));
    // (The first takes the bar's capture again after the full repaint.)
    frames_keep_coming(&mut scene, 1);
    let before = scene.c.state.renderer.stats();
    frames_keep_coming(&mut scene, 4);
    let after = scene.c.state.renderer.stats().since(&before);
    assert!(
        after.pixels / after.frames.max(1) * 3 < full.pixels,
        "{after:?} against the frame drawn in full: {full:?}"
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 1);
}

#[test]
fn a_surface_whose_draw_is_rejected_is_left_out() {
    let mut scene = checked("errors-draw");
    let terminal = scene.server_surface("terminal").id();
    // The terminal commits, and its draw (not its import) is refused from
    // now on: the frame fails as it is and in full, and is drawn without
    // the surfaces that changed since the last frame drawn, the terminal.
    scene.change();
    scene
        .c
        .state
        .renderer
        .inject_invalid_draw(InvalidDraw::Draw(terminal.clone()));
    scene.advance();
    assert_eq!(scene.c.state.stats.failed, 0);
    assert_eq!(scene.c.state.renderer.gpu_errors.rejected_frames, 2);
    assert!(scene.c.state.renderer.is_quarantined(&terminal));
    assert!(!shows(&mut scene, &terminal));
    let wallpaper = scene.server_surface("wallpaper").id();
    assert!(
        shows(&mut scene, &wallpaper),
        "only the terminal is left out"
    );
    // Its next commit draws (the hook went with the quarantine).
    frames_keep_coming(&mut scene, 2);
    assert!(shows(&mut scene, &terminal));
    assert_eq!(scene.c.state.renderer.gpu_errors.rejected_frames, 2);
}

#[test]
fn a_rejected_draw_of_an_unchanged_surface_leaves_the_clients_out_for_a_frame() {
    let mut scene = checked("errors-draw-unchanged");
    let wallpaper = scene.server_surface("wallpaper").id();
    let terminal = scene.server_surface("terminal").id();
    // The wallpaper did not change, the terminal did: leaving out the
    // terminal does not help; the frame is drawn without any client
    // surface (the background and the cursor), not left stale.
    scene.change();
    scene
        .c
        .state
        .renderer
        .inject_invalid_draw(InvalidDraw::Draw(wallpaper.clone()));
    scene.advance();
    assert_eq!(scene.c.state.stats.failed, 0);
    assert_eq!(scene.c.state.renderer.gpu_errors.rejected_frames, 3);
    assert!(!shows(&mut scene, &wallpaper));
    // Each surface comes back with its next commit: the terminal at once.
    frames_keep_coming(&mut scene, 2);
    assert!(shows(&mut scene, &terminal));
    assert!(!shows(&mut scene, &wallpaper));
}

#[test]
fn an_oversized_shm_buffer_is_left_out_and_the_output_keeps_drawing() {
    // 40000x1 is beyond every device's texture limit. Whether
    // the import refuses it before the GPU sees it or the GPU refuses it,
    // the surface is not drawn and the output keeps drawing the rest.
    let mut scene = checked("errors-oversized");
    let terminal = scene.server_surface("terminal").id();
    let (wide, size) = {
        let wm = scene.wm;
        let qh = scene.c.wm(wm).qh();
        let wide = scenes::buffer(&scene.c.wm(wm).state, &qh, (40_000, 1), true, |_, _| {
            [200, 30, 30, 255]
        });
        let size = scene.objects.borrow().panels["terminal"].size;
        (wide, size)
    };
    {
        let objects = scene.objects.borrow();
        let p = &objects.panels["terminal"];
        p.surface.attach(Some(&wide), 0, 0);
        p.surface.damage_buffer(0, 0, 40_000, 1);
        p.surface.commit();
    }
    let _ = scene.c.wm(scene.wm).conn.flush();
    let rendered = scene.c.state.stats.rendered;
    scene.advance();
    assert_eq!(scene.c.state.stats.failed, 0);
    assert_eq!(scene.c.state.stats.rendered, rendered + 1);
    assert!(!shows(&mut scene, &terminal));
    // Buffers of a sane size (the blinking cursor's) are drawn again.
    assert!(size.0 > 0);
    frames_keep_coming(&mut scene, 2);
    assert!(shows(&mut scene, &terminal));
    assert_eq!(scene.c.state.renderer.gpu_errors.rejected_frames, 0);
}
