//! Effects over other programs' windows (`docs/window-effects.md`): the
//! test window manager gives a stub client's windows effects through
//! `limen_window_effects_v1`, and the frames show them: corners clipped
//! (the window and its subsurfaces, not its popups; input unchanged), a
//! shadow where it reaches and nowhere else (damage too), blur behind a
//! translucent window that follows what moves under it, dim and colour,
//! window shaders (ready, refused, switched off by the watchdog, animated
//! only while seen), and nothing more drawn once the scene is still.
//!
//! Every test checks its frames against a full repaint
//! (`verify_damage`).

use std::{cell::RefCell, rc::Rc, time::Duration};

use limen::state::DEFAULT_BACKGROUND;
use limen_protocols::window_management::client::limen_window_effects_v1::LimenWindowEffectsV1;
use smithay::utils::Point;
use wayland_client::QueueHandle;

use crate::{
    grey,
    harness::{Compositor, assert_pixel},
    linear, row_contrast,
    support::wm::WmState,
};

const FRAME: Duration = Duration::from_micros(16_667);

fn bg() -> [u8; 3] {
    DEFAULT_BACKGROUND.to_array()
}

/// What the window manager does to one window's effects object.
type FxChange = Box<dyn Fn(&LimenWindowEffectsV1)>;

/// A window by its app id, and where it goes (x, y, width, height).
type Place = (&'static str, (i32, i32, i32, i32));

/// The test window manager's places and pending effect changes.
#[derive(Default)]
struct Plan {
    places: Vec<Place>,
    effects: Vec<(&'static str, FxChange)>,
    /// Windows put on top, once.
    on_top: Vec<&'static str>,
    hidden: Vec<&'static str>,
}

type SharedPlan = Rc<RefCell<Plan>>;

/// A compositor with the test window manager, whose policy places windows
/// as the plan says and applies its pending effect changes (in the
/// update, as the protocol wants).
fn start(name: &str, options: impl FnOnce(&mut limen::Options)) -> (Compositor, usize, SharedPlan) {
    let mut c = Compositor::start_with(name, options);
    c.state.renderer.verify_damage = true;
    let wm = c.connect_wm();
    let plan: SharedPlan = Rc::default();
    let policy_plan = plan.clone();
    c.wm(wm).state.policy = Some(Box::new(
        move |wm: &mut WmState, qh: &QueueHandle<WmState>| {
            let mut plan = policy_plan.borrow_mut();
            for (app_id, rect) in &plan.places {
                wm.place(app_id, qh, *rect);
            }
            plan.effects.retain(|(app_id, change)| {
                let Some(index) = wm.window_index(app_id) else {
                    return true;
                };
                change(&wm.effects(index, qh));
                false
            });
            plan.on_top.retain(|app_id| {
                let Some(index) = wm.window_index(app_id) else {
                    return true;
                };
                wm.node(index, qh).place_top();
                false
            });
            for app_id in &plan.hidden {
                if let Some(index) = wm.window_index(app_id) {
                    wm.node(index, qh).hide();
                }
            }
        },
    ));
    (c, wm, plan)
}

/// Asks the window manager for an update, waits until it is finished and
/// the frame is current.
fn update(c: &mut Compositor, wm: usize) {
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
    c.settle();
}

fn effect(
    plan: &SharedPlan,
    app_id: &'static str,
    change: impl Fn(&LimenWindowEffectsV1) + 'static,
) {
    plan.borrow_mut().effects.push((app_id, Box::new(change)));
}

/// Corners: the window and its subsurface are clipped to the rounded
/// shape, its popup (reaching past the window) is not; the frame equals a
/// full repaint; hit testing still finds the window in the clipped corner.
#[test]
fn rounded_corners_clip_the_window_and_its_subsurface_not_its_popup() {
    let (mut c, wm, plan) = start("winfx-corners", |_| {});
    plan.borrow_mut().places.push(("red", (100, 100, 400, 240)));
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--subsurface",
        "00ff00",
        "--popup",
        "0000ff",
    ]);
    c.wait_for_windows_shown(&["red"]);
    c.settle();
    let plain = c.frame();
    c.save(&plain, "plain");
    assert_pixel(&plain, 101, 101, [255, 0, 0], 0);
    assert_pixel(&plain, 118, 118, [0, 255, 0], 0);

    effect(&plan, "red", |fx| {
        fx.set_corner_radius(80.0, 80.0, 80.0, 80.0)
    });
    update(&mut c, wm);
    // The popup may come after the first frames: wait for it.
    c.run_until("the popup", |c| {
        c.state.frame_done() && c.frame().pixel(150, 370)[2] > 200
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "rounded");
    // The window's corner: background; its middle: red.
    assert_pixel(&frame, 101, 101, bg(), 1);
    assert_pixel(&frame, 498, 101, bg(), 1);
    assert_pixel(&frame, 300, 220, [255, 0, 0], 0);
    // Along an edge, away from the corners: red to the last pixel.
    assert_pixel(&frame, 100, 220, [255, 0, 0], 0);
    // The subsurface (64x64 at 16,16): clipped by the same corner where
    // it reaches into it, whole further in.
    assert_pixel(&frame, 118, 118, bg(), 1);
    assert_pixel(&frame, 170, 170, [0, 255, 0], 0);
    // The popup (120x80 at 40,200 of the window): whole, past the
    // window's rounded corner too.
    assert_pixel(&frame, 145, 335, [0, 0, 255], 0);
    assert_pixel(&frame, 150, 370, [0, 0, 255], 0);
    // Input is unchanged: the clipped corner is still the window's.
    let under = c
        .state
        .scene
        .surface_under(Point::from((101.0, 101.0)))
        .map(|(s, _)| s.owner);
    let id = c.window_id("red");
    assert_eq!(under, Some(limen::scene::Owner::Window(id)));

    // Back to square corners when the object goes.
    let index = c.wm(wm).state.window_index("red").unwrap();
    let object = c.wm(wm).state.windows[index].effects.take().unwrap();
    object.destroy();
    update(&mut c, wm);
    assert_pixel(&c.frame(), 101, 101, [255, 0, 0], 0);
}

/// A shadow darkens around the window as far as its radius reaches and
/// no further, not under the window, follows the window when it moves
/// (the old place is background again: damage covers the shadow), and an
/// offset moves it.
#[test]
fn a_shadow_reaches_its_extent_and_moves_with_the_window() {
    let (mut c, wm, plan) = start("winfx-shadow", |_| {});
    plan.borrow_mut().places.push(("red", (400, 200, 200, 100)));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    // Black, radius 40 (σ 20).
    effect(&plan, "red", |fx| {
        fx.set_shadow(0xff00_0000, 40.0, 0.0, 0.0, 0.0)
    });
    update(&mut c, wm);
    let frame = c.frame();
    c.save(&frame, "shadow");
    let background = grey(&frame, 50, 50);
    let near = grey(&frame, 602, 250);
    assert!(
        near < 0.65 * background && near > 0.3 * background,
        "beside the window: {near} (background {background})"
    );
    // Further out it fades; past three σ (and the quad) it is gone.
    let mid = grey(&frame, 630, 250);
    assert!(mid > near && mid < background, "30 px out: {mid}");
    assert_pixel(&frame, 670, 250, bg(), 1);
    assert_pixel(&frame, 700, 250, bg(), 0);
    // Not under the window.
    assert_pixel(&frame, 500, 250, [255, 0, 0], 0);
    assert_pixel(&frame, 401, 201, [255, 0, 0], 0);

    // Moved: the old shadow is gone (a damage-tracked frame equal to the
    // full repaint, checked by `verify_damage`).
    plan.borrow_mut().places[0].1 = (200, 200, 200, 100);
    update(&mut c, wm);
    let moved = c.frame();
    c.save(&moved, "moved");
    assert_pixel(&moved, 602, 250, bg(), 0);
    assert!(grey(&moved, 402, 250) < 0.65 * background);

    // An offset of 30 down: lighter above the window than below it.
    effect(&plan, "red", |fx| {
        fx.set_shadow(0xff00_0000, 40.0, 0.0, 30.0, 0.0)
    });
    update(&mut c, wm);
    let offset = c.frame();
    c.save(&offset, "offset");
    let above = grey(&offset, 300, 195);
    let below = grey(&offset, 300, 305);
    assert!(below < above * 0.6, "above {above}, below {below}");
}

/// Blur behind a transparent window: the stripes under it are smooth, the
/// stripes beside it sharp; a window moving under it shows through it in
/// the next frame, blurred.
#[test]
fn blur_behind_follows_what_moves_under_the_window() {
    let (mut c, wm, plan) = start("winfx-blur", |_| {});
    {
        let mut p = plan.borrow_mut();
        p.places.push(("back", (0, 0, 1280, 720)));
        p.places.push(("green", (700, 100, 100, 100)));
        p.places.push(("glass", (100, 50, 400, 250)));
        p.on_top.push("glass");
    }
    c.spawn_client(&[
        "--window",
        "back=000000",
        "--pattern",
        "stripes",
        "--window",
        "green=00ff00",
        "--window",
        "glass=00000000",
    ]);
    c.wait_for_windows_shown(&["back", "green", "glass"]);
    effect(&plan, "glass", |fx| fx.set_blur(8.0, 0, 1.0));
    update(&mut c, wm);
    let frame = c.frame();
    c.save(&frame, "blur");
    let inside = row_contrast(&frame, 150, 150, 450);
    let outside = row_contrast(&frame, 150, 550, 680);
    assert!(inside < 0.1, "under the window: contrast {inside}");
    assert!(outside > 0.9, "beside it: contrast {outside}");
    let [r, g, _] = linear(&frame, 300, 150);
    assert!((g - r).abs() < 0.1, "before: {r} {g}");

    // The green window moves under the glass.
    plan.borrow_mut().places[1].1 = (250, 100, 100, 100);
    update(&mut c, wm);
    let frame = c.frame();
    c.save(&frame, "moved-under");
    let [r, g, _] = linear(&frame, 300, 150);
    assert!(g > r + 0.2, "the green window shows through: {r} {g}");
    // Its edge is soft under the glass.
    let edge = linear(&frame, 250, 150)[1];
    assert!(edge > 0.15 && edge < 0.85, "edge {edge}");
}

/// Dim, saturation, brightness and tint, and the node's opacity with them:
/// the popup follows the window's colour.
#[test]
fn dim_and_colour_change_the_window_and_its_popup() {
    let (mut c, wm, plan) = start("winfx-colour", |_| {});
    {
        let mut p = plan.borrow_mut();
        p.places.push(("red", (100, 100, 400, 240)));
        p.places.push(("green", (700, 100, 200, 200)));
    }
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--popup",
        "0000ff",
        "--window",
        "green=00ff00",
    ]);
    c.wait_for_windows_shown(&["red", "green"]);
    c.run_until("the popup", |c| {
        c.state.frame_done() && c.frame().pixel(150, 370)[2] > 200
    });
    // Dimmed half way to black (linear light).
    effect(&plan, "red", |fx| fx.set_dim(0.5, 0xff00_0000));
    effect(&plan, "green", |fx| fx.set_color(1.0, 0.5, 0));
    update(&mut c, wm);
    let frame = c.frame();
    c.save(&frame, "dim");
    assert_pixel(&frame, 300, 200, [188, 0, 0], 2);
    assert_pixel(&frame, 150, 370, [0, 0, 188], 2);
    assert_pixel(&frame, 800, 200, [0, 188, 0], 2);

    // No saturation: red becomes the grey of its luminance; a full blue
    // tint: blue.
    effect(&plan, "red", |fx| {
        fx.set_dim(0.0, 0);
        fx.set_color(0.0, 1.0, 0);
    });
    effect(&plan, "green", |fx| fx.set_color(1.0, 1.0, 0xff00_00ff));
    update(&mut c, wm);
    let frame = c.frame();
    c.save(&frame, "colour");
    assert_pixel(&frame, 300, 200, [127, 127, 127], 2);
    assert_pixel(&frame, 800, 200, [0, 0, 255], 1);

    // Neutral again: exactly the client's pixels.
    effect(&plan, "red", |fx| fx.set_color(1.0, 1.0, 0));
    effect(&plan, "green", |fx| fx.set_color(1.0, 1.0, 0));
    update(&mut c, wm);
    let frame = c.frame();
    assert_pixel(&frame, 300, 200, [255, 0, 0], 0);
    assert_pixel(&frame, 800, 200, [0, 255, 0], 0);
}

/// Out of range values are protocol errors.
#[test]
fn bad_values_are_refused() {
    let (mut c, wm, plan) = start("winfx-bad", |_| {});
    plan.borrow_mut().places.push(("red", (100, 100, 200, 200)));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    effect(&plan, "red", |fx| fx.set_dim(1.5, 0));
    c.wm(wm).request_update();
    c.run_until("the protocol error", |c| {
        c.wm(wm).conn.protocol_error().is_some()
    });
    let error = c.wm(wm).conn.protocol_error().unwrap();
    assert_eq!(error.object_interface, "limen_window_effects_v1");
    assert_eq!(error.code, 0, "invalid_value");
}

const SWAP: &str = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {
    let c = window_picture(coords);
    return vec4<f32>(c.g, c.r, c.b, c.a);
}
";

const HEAVY: &str = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {
    var acc = 0.0;
    for (var i = 0; i < 16; i++) {
        for (var j = 0; j < 16; j++) {
            let p = coords * w.size * (0.01 + f32(i) * 0.001) + vec2<f32>(f32(j), w.time);
            acc += sin(p.x * 3.1 + cos(p.y * 1.7)) * exp(-0.01 * f32(j))
                + pow(abs(sin(p.y)), 1.5) + atan2(p.x, p.y + 1.0) + log(2.0 + cos(p.x * p.y));
        }
    }
    let c = window_picture(coords);
    return vec4<f32>(c.rgb * (0.5 + 0.5 * fract(acc * 0.001)), c.a);
}
";

/// The test window manager's log lines about window shaders.
fn shader_answers(c: &mut Compositor, wm: usize) -> Vec<String> {
    let _ = c.wm(wm).pump();
    c.wm(wm)
        .state
        .log
        .iter()
        .filter(|l| l.starts_with("shader "))
        .cloned()
        .collect()
}

/// A window shader that swaps red and green draws the red window green;
/// one with a syntax error and one that reads the window too often are
/// refused with the reason; switching the shader off draws the window as
/// it is.
#[test]
fn a_window_shader_draws_the_window_and_bad_ones_are_refused() {
    let (mut c, wm, plan) = start("winfx-shader", |o| {
        o.material_budget = Duration::from_secs(2);
    });
    plan.borrow_mut().places.push(("red", (100, 100, 300, 200)));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    let qh = c.wm(wm).qh();
    let good = c.wm(wm).state.window_shader(&qh, SWAP, false);
    let broken =
        c.wm(wm)
            .state
            .window_shader(&qh, "fn window_effect(coords: vec2<f32>) -> {", false);
    let greedy_source = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {
    var c = vec4<f32>(0.0);
    for (var i = 0; i < 32; i++) { c += window_picture(coords + vec2<f32>(f32(i) * 0.001, 0.0)); }
    return c / 32.0;
}
";
    let greedy = c.wm(wm).state.window_shader(&qh, greedy_source, false);
    c.run_until("three answers", |c| shader_answers(c, wm).len() >= 3);
    let answers = shader_answers(&mut c, wm);
    assert_eq!(answers[0], "shader ready", "{answers:?}");
    assert!(answers[1].starts_with("shader failed 1:"), "{answers:?}");
    assert!(answers[2].contains("32 times"), "{answers:?}");
    drop((broken, greedy));

    let shader = good.clone();
    effect(&plan, "red", move |fx| fx.set_shader(Some(&shader)));
    update(&mut c, wm);
    let frame = c.frame();
    c.save(&frame, "swapped");
    assert_pixel(&frame, 250, 200, [0, 255, 0], 1);
    assert_pixel(&frame, 50, 50, bg(), 0);

    effect(&plan, "red", |fx| fx.set_shader(None));
    update(&mut c, wm);
    assert_pixel(&c.frame(), 250, 200, [255, 0, 0], 0);
    good.destroy();
}

/// An animated window shader keeps frames coming while its window is
/// shown, none once the window is hidden, and again once it is shown.
#[test]
fn animated_window_shaders_run_only_while_seen() {
    let (mut c, wm, plan) = start("winfx-shader-time", |o| {
        o.manual_clock = true;
        o.material_budget = Duration::from_secs(2);
    });
    plan.borrow_mut().places.push(("red", (100, 100, 300, 200)));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    let qh = c.wm(wm).qh();
    let pulse = c.wm(wm).state.window_shader(
        &qh,
        "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {
    let c = window_picture(coords);
    return vec4<f32>(c.rgb * (0.75 + 0.25 * sin(w.time * 3.0)), c.a);
}
",
        true,
    );
    c.run_until("the answer", |c| !shader_answers(c, wm).is_empty());
    let shader = pulse.clone();
    effect(&plan, "red", move |fx| fx.set_shader(Some(&shader)));
    update(&mut c, wm);
    // Shown: every step is a frame.
    let rendered = c.state.stats.rendered;
    for _ in 0..5 {
        c.step(FRAME);
    }
    assert!(
        c.state.stats.rendered >= rendered + 4,
        "{} frames in 5 steps",
        c.state.stats.rendered - rendered
    );
    // Hidden: no frames.
    plan.borrow_mut().hidden.push("red");
    update(&mut c, wm);
    for _ in 0..3 {
        c.step(FRAME);
    }
    let rendered = c.state.stats.rendered;
    for _ in 0..5 {
        c.step(FRAME);
    }
    assert_eq!(c.state.stats.rendered, rendered, "frames while hidden");
    plan.borrow_mut().hidden.clear();
    let index = c.wm(wm).state.window_index("red").unwrap();
    let node = c.wm(wm).state.node(index, &qh);
    let shader = pulse.clone();
    effect(&plan, "red", move |fx| fx.set_shader(Some(&shader)));
    c.wm(wm).state.policy = {
        let mut old = c.wm(wm).state.policy.take().unwrap();
        Some(Box::new(move |wm, qh| {
            node.show();
            old(wm, qh);
        }))
    };
    update(&mut c, wm);
    c.step(FRAME);
    let rendered = c.state.stats.rendered;
    c.step(FRAME);
    c.step(FRAME);
    assert!(
        c.state.stats.rendered > rendered,
        "no frames once shown again"
    );
}

/// A window shader whose frames take more than the budget (15 ms; on
/// lavapipe the heavy one over the whole output takes far more; on a card,
/// `watchdog_budget`'s) is switched off after three of them: `failed` with
/// the reason, and the window is drawn as it is.
#[test]
fn the_watchdog_switches_a_slow_window_shader_off() {
    let budget = crate::shaders::watchdog_budget();
    let (mut c, wm, plan) = start("winfx-shader-watchdog", |o| {
        o.manual_clock = true;
        o.material_budget = budget;
    });
    plan.borrow_mut().places.push(("red", (0, 0, 1280, 720)));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    if !c.state.renderer.material_watch().available() {
        eprintln!("no GPU timestamps on this device: nothing to watch");
        return;
    }
    let qh = c.wm(wm).qh();
    let heavy = c.wm(wm).state.window_shader(&qh, HEAVY, true);
    c.run_until("the answer", |c| !shader_answers(c, wm).is_empty());
    assert_eq!(shader_answers(&mut c, wm), ["shader ready"]);
    let shader = heavy.clone();
    effect(&plan, "red", move |fx| fx.set_shader(Some(&shader)));
    update(&mut c, wm);
    let mut steps = 0;
    while !shader_answers(&mut c, wm)
        .iter()
        .any(|a| a.starts_with("shader failed"))
    {
        steps += 1;
        if steps >= 40
            && crate::shaders::too_fast(
                "the_watchdog_switches_a_slow_window_shader_off",
                &c,
                budget,
            )
        {
            return;
        }
        let w = c.state.renderer.material_watch();
        assert!(
            steps < 40,
            "not switched off after {steps} frames: {} measured, {} over, the longest {:?}",
            w.measured,
            w.over,
            w.longest
        );
        c.step(FRAME);
    }
    let answers = shader_answers(&mut c, wm);
    let failed = answers
        .iter()
        .find(|a| a.starts_with("shader failed"))
        .unwrap();
    assert!(
        failed.contains(&crate::shaders::over_budget(budget)) && failed.contains("switched off"),
        "{failed}"
    );
    c.step(FRAME);
    c.settle();
    assert_pixel(&c.frame(), 640, 360, [255, 0, 0], 0);
    // Nothing animates any more.
    let rendered = c.state.stats.rendered;
    c.step(FRAME);
    c.step(FRAME);
    assert_eq!(c.state.stats.rendered, rendered);
}

/// Shadow, blur, rounded corners and dim on windows that do not change:
/// once settled, no frame is drawn.
#[test]
fn still_windows_with_effects_draw_nothing_more() {
    let (mut c, wm, plan) = start("winfx-idle", |_| {});
    {
        let mut p = plan.borrow_mut();
        p.places.push(("back", (0, 0, 1280, 720)));
        p.places.push(("a", (100, 100, 300, 200)));
        p.places.push(("b", (500, 300, 300, 200)));
    }
    c.spawn_client(&[
        "--window",
        "back=000000",
        "--pattern",
        "stripes",
        "--window",
        "a=80ff0000",
        "--window",
        "b=ff00ff00",
    ]);
    c.wait_for_windows_shown(&["back", "a", "b"]);
    for app in ["a", "b"] {
        effect(&plan, app, |fx| {
            fx.set_corner_radius(12.0, 12.0, 12.0, 12.0);
            fx.set_shadow(0x8000_0000, 30.0, 0.0, 8.0, 0.0);
            fx.set_blur(10.0, 0, 1.2);
            fx.set_dim(0.2, 0xff00_0000);
        });
    }
    update(&mut c, wm);
    c.run_for(Duration::from_millis(100));
    c.settle();
    let before = (c.state.stats.rendered, c.state.renderer.material_stats());
    c.run_for(Duration::from_millis(300));
    assert_eq!(
        c.state.stats.rendered, before.0,
        "frames while nothing changes"
    );
    c.state.schedule_frame();
    c.run_until("the forced frame", |c| c.state.frame_done());
    c.run_for(Duration::from_millis(50));
    assert_eq!(c.state.stats.rendered, before.0);
    assert_eq!(c.state.renderer.material_stats(), before.1);
}

/// The quads direct scan-out decides from (`backend::drm::planes`), for
/// the frame as it is now, with the full-screen window's quad standing for
/// an opaque client dmabuf of the output's size.
fn scanout(
    c: &Compositor,
    size: (u32, u32),
) -> (Vec<limen::backend::drm::planes::ScanoutQuad>, bool) {
    use limen::backend::drm::{formats::PlaneFormats, planes};
    let surfaces = c.state.scene.visible_surfaces();
    let quads: Vec<_> = limen::render::frame::scanout_quads(
        &c.state.renderer,
        &surfaces,
        &[],
        limen::render::frame::FrameView::plain(1.0),
    )
    .into_iter()
    .map(|(q, _)| q)
    .collect();
    let xr24 = u32::from_le_bytes(*b"XR24");
    let mut plane = PlaneFormats::default();
    plane.formats.insert(xr24, vec![0]);
    let whole = [0.0, 0.0, size.0 as f32, size.1 as f32];
    let as_dmabuf: Vec<_> = quads
        .iter()
        .cloned()
        .map(|mut q| {
            if q.dst == whole && !q.cursor {
                q.dmabuf = Some((xr24, 0, size));
                q.opaque = true;
            }
            q
        })
        .collect();
    let direct = planes::direct_scanout(&as_dmabuf, size, false, false, false, &plane).is_ok();
    (quads, direct)
}

/// A full-screen window: what metator sends it (every effect at nothing,
/// `[effects] fullscreen = false`) leaves its quads as they are without an
/// effects object, so direct scan-out still takes it; corners or a shadow
/// make the frame composed.
#[test]
fn a_full_screen_window_without_effects_is_still_scanned_out() {
    const SIZE: (u32, u32) = (320, 240);
    let (mut c, wm, plan) = start("winfx-scanout", |o| o.size = SIZE);
    plan.borrow_mut().places.push(("full", (0, 0, 320, 240)));
    c.spawn_client(&["--window", "full=ff0000"]);
    c.wait_for_windows_shown(&["full"]);
    update(&mut c, wm);
    let (plain, direct) = scanout(&c, SIZE);
    assert!(direct, "no direct scan-out without effects: {plain:?}");

    // Every effect at nothing, as metator sends a full-screen window.
    effect(&plan, "full", |fx| {
        fx.set_corner_radius(0.0, 0.0, 0.0, 0.0);
        fx.set_shadow(0, 0.0, 0.0, 0.0, 0.0);
        fx.set_blur(0.0, 0, 1.0);
        fx.set_dim(0.0, 0);
        fx.set_color(1.0, 1.0, 0);
        fx.set_shader(None);
    });
    update(&mut c, wm);
    let (neutral, direct) = scanout(&c, SIZE);
    assert_eq!(
        neutral, plain,
        "an effects object at nothing changed the frame"
    );
    assert!(direct);

    effect(&plan, "full", |fx| fx.set_corner_radius(8.0, 8.0, 8.0, 8.0));
    update(&mut c, wm);
    let (rounded, direct) = scanout(&c, SIZE);
    assert!(!direct, "rounded corners scanned out: {rounded:?}");

    effect(&plan, "full", |fx| {
        fx.set_corner_radius(0.0, 0.0, 0.0, 0.0);
        fx.set_dim(0.3, 0xff00_0000);
    });
    update(&mut c, wm);
    let (dimmed, direct) = scanout(&c, SIZE);
    assert!(!direct, "a dimmed window scanned out: {dimmed:?}");

    effect(&plan, "full", |fx| {
        fx.set_dim(0.0, 0);
        fx.set_shadow(0x8000_0000, 20.0, 0.0, 4.0, 0.0);
    });
    update(&mut c, wm);
    let (shadowed, _) = scanout(&c, SIZE);
    assert!(shadowed.len() > plain.len(), "no shadow quad: {shadowed:?}");

    effect(&plan, "full", |fx| fx.set_shadow(0, 0.0, 0.0, 0.0, 0.0));
    update(&mut c, wm);
    let (back, direct) = scanout(&c, SIZE);
    assert_eq!(back, plain);
    assert!(direct);
}
