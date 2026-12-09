//! A lost GPU device: the compositor never panics, clients keep
//! getting their frame callbacks and buffers, and a new device takes over
//! (`crate::gpu_loss`, `docs/gpu-errors.md`).
//!
//! The loss is made by the device's test hooks: the next submission finds
//! the device lost (`GpuDevice::lose_on_next_submit`), or it is lost now
//! (`GpuDevice::lose_for_test`, wgpu's `Device::destroy`). Each test makes
//! devices of its own, so these tests are a process of their own and run
//! one at a time (devices made and dropped while other threads use theirs
//! deadlock the NVIDIA driver). On the GPU with
//! `LIMEN_TEST_GPU=hardware`, on lavapipe otherwise.

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../perf/scenes.rs"]
mod scenes;
#[path = "../support/mod.rs"]
mod support;
// The watchdog's own test, so that this target is shown to be watched too.
#[path = "../scenarios/watchdog.rs"]
mod watchdog;

use std::time::{Duration, Instant};

use smithay::reexports::wayland_server::Resource as _;

use scenes::{Change, Scene, Setup};
use support::wm::Tag;

/// One test at a time (see the module documentation).
fn one_at_a_time() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|e| e.into_inner())
}

const SIZE: (i32, i32) = (480, 270);

/// A wallpaper and a terminal whose cursor blinks, on a compositor with a
/// GPU device of its own; every frame checked against a full repaint.
fn scene(name: &str) -> Scene {
    let size = SIZE;
    let tsize = (27 * 9, 6 * 18);
    let setup: Setup = Box::new(move |wm, qh, o| {
        let wp = scenes::buffer(wm, qh, size, true, scenes::wallpaper(size));
        scenes::panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
        let a = scenes::buffer(wm, qh, tsize, true, scenes::terminal(None));
        let b = scenes::buffer(wm, qh, tsize, true, scenes::terminal(Some((2, 1))));
        scenes::panel(
            wm,
            qh,
            o,
            "terminal",
            (40, 40),
            tsize,
            vec![a, b],
            &[],
            true,
        );
        true
    });
    let mut scene = Scene::start(
        name,
        &format!("{}x{}", size.0, size.1),
        // Not the process's shared device: this one is lost.
        |o| o.gpu = None,
        &[],
        2,
        setup,
        Change::Blink {
            panel: "terminal".into(),
            rect: (18, 18, 9, 18),
        },
    );
    scene.c.state.renderer.verify_damage = true;
    scene
}

/// Asks for a frame callback of the terminal; it comes with its next commit.
fn ask_for_frame(scene: &mut Scene) {
    let qh = scene.c.wm(scene.wm).qh();
    scene.objects.borrow().panels["terminal"]
        .surface
        .frame(&qh, Tag);
}

fn callbacks(scene: &mut Scene) -> u32 {
    scene.c.wm(scene.wm).state.frame_callbacks
}

fn shows_terminal(scene: &mut Scene) -> bool {
    let terminal = scene.server_surface("terminal").id();
    scene
        .c
        .state
        .backend
        .as_headless_mut()
        .unwrap()
        .render_states()
        .next()
        .unwrap()
        .shows(&terminal)
}

/// Runs frames (each with a frame callback asked for) until the device was
/// replaced `n` times in all and the next frame was drawn.
fn frames_until_recovered(scene: &mut Scene, n: u64) {
    let deadline = Instant::now() + harness::TIMEOUT;
    while scene.c.state.gpu_recovery.recoveries < n {
        assert!(Instant::now() < deadline, "the device was not replaced");
        ask_for_frame(scene);
        scene.frame();
    }
    ask_for_frame(scene);
    scene.frame();
}

#[test]
fn a_device_lost_at_a_submission_is_replaced_and_clients_never_notice() {
    let _turn = one_at_a_time();
    let mut scene = scene("loss-at-submit");
    scene.frame();
    let before = scene.c.frame();
    let showing = scene.objects.borrow().panels["terminal"].showing;
    let old = scene.c.state.renderer.gpu.id;
    let rendered = scene.c.state.stats.rendered;
    // The cursor blinks; the frame's submission finds the device lost.
    scene.c.state.renderer.gpu.lose_on_next_submit();
    ask_for_frame(&mut scene);
    let asked = callbacks(&mut scene);
    frames_until_recovered(&mut scene, 1);
    assert!(!scene.c.state.renderer.gpu.is_lost());
    assert_ne!(scene.c.state.renderer.gpu.id, old, "a new device");
    assert_eq!(scene.c.state.gpu_recovery.attempts, 1);
    assert!(!scene.c.state.gpu_recovery.given_up);
    // The frame that was lost was not counted as drawn; the ones after it
    // are, in full, then partial again, checked against full repaints.
    assert!(scene.c.state.stats.rendered > rendered);
    assert!(
        shows_terminal(&mut scene),
        "imported again on the new device"
    );
    // The terminal's frame callbacks kept coming.
    scene.c.run_for(Duration::from_millis(50));
    assert!(
        callbacks(&mut scene) >= asked + 2,
        "frame callbacks went on"
    );
    // The same picture once the terminal shows the buffer it showed before
    // the loss (the wallpaper, never committed again, came from the shm
    // buffer its surface still holds).
    if scene.objects.borrow().panels["terminal"].showing != showing {
        scene.frame();
    }
    let after = scene.c.frame();
    assert_eq!(after.pixels, before.pixels, "the picture is the same");
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

#[test]
fn a_destroyed_device_is_replaced_between_frames() {
    let _turn = one_at_a_time();
    let mut scene = scene("loss-destroyed");
    scene.frame();
    scene.c.state.renderer.gpu.lose_for_test();
    frames_until_recovered(&mut scene, 1);
    assert!(shows_terminal(&mut scene));
    // And again: each loss is replaced (a device that lasted counts anew
    // only after a minute, so this is the second attempt of the same
    // trouble).
    scene.c.state.renderer.gpu.lose_for_test();
    frames_until_recovered(&mut scene, 2);
    assert_eq!(scene.c.state.gpu_recovery.attempts, 2);
    assert!(shows_terminal(&mut scene));
}

#[test]
fn a_device_that_cannot_be_replaced_leaves_the_session_running() {
    let _turn = one_at_a_time();
    let mut scene = scene("loss-gives-up");
    scene.frame();
    // Every new device fails as well.
    scene.c.state.gpu_recovery.fail_next = u32::MAX;
    scene.c.state.renderer.gpu.lose_for_test();
    let deadline = Instant::now() + harness::TIMEOUT;
    let mut asked = 0;
    while !scene.c.state.gpu_recovery.given_up {
        assert!(Instant::now() < deadline, "never gave up");
        ask_for_frame(&mut scene);
        asked += 1;
        scene.change();
        scene.c.run_for(Duration::from_millis(20));
    }
    assert_eq!(
        scene.c.state.gpu_recovery.attempts,
        limen::gpu_loss::MAX_ATTEMPTS
    );
    assert_eq!(scene.c.state.gpu_recovery.recoveries, 0);
    // Nothing was drawn, and nothing was counted as drawn or failed...
    let rendered = scene.c.state.stats.rendered;
    // ...but the clients still get their frame callbacks, and the window
    // manager its updates.
    let before = callbacks(&mut scene);
    for _ in 0..5 {
        ask_for_frame(&mut scene);
        scene.change();
        scene.c.run_for(Duration::from_millis(40));
    }
    assert!(
        callbacks(&mut scene) >= before + 4,
        "frame callbacks still come"
    );
    assert!(asked > 0);
    let wm = scene.wm;
    let updates = scene.c.wm(wm).state.updates;
    scene.c.wm(wm).request_update();
    scene.c.run_until("a window manager update", |c| {
        c.wm(wm).state.updates > updates
    });
    assert_eq!(scene.c.state.stats.rendered, rendered);
}

/// Window animation shaders (`render::effects`): their pipelines are made
/// again on the new device, from the sources the lost one had.
#[test]
fn animation_shaders_are_made_again_on_a_new_device() {
    use limen::render::effects::EffectKind;
    let _turn = one_at_a_time();
    let mut scene = scene("loss-shaders");
    scene.frame();
    let mut config = limen::config::LimenConfig::default();
    config.motion.shaders.open = Some(
        "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * anim.progress;\n}\n"
            .into(),
    );
    scene.c.state.apply_config(&config);
    // Its pipeline is made on another thread.
    scene.c.run_until("the open shader's pipeline", |c| {
        c.state.renderer.effects.has(EffectKind::Open)
    });
    assert!(!scene.c.state.renderer.effects.has(EffectKind::Close));
    let old = scene.c.state.renderer.gpu.id;
    scene.c.state.renderer.gpu.lose_for_test();
    frames_until_recovered(&mut scene, 1);
    assert_ne!(scene.c.state.renderer.gpu.id, old, "a new device");
    assert!(
        scene.c.state.renderer.effects.has(EffectKind::Open),
        "the open shader on the new device"
    );
    assert!(!scene.c.state.renderer.effects.has(EffectKind::Close));
}
