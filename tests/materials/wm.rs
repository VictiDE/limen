//! Glass in the world of the window manager: regions on layer surfaces,
//! decorations, shell surfaces and windows follow the node transform of
//! their owner (position under a spring, box fitting, scale, opacity, clip,
//! show and hide, stacking), and region changes are held together with the
//! buffer they were committed with.
//!
//! The window manager is the test one from `tests/support/wm.rs`; it gives
//! its own surfaces glass through `limen_materials_v1`. The backdrop is the
//! stub client's `stripes` pattern in a full-output window at the bottom:
//! black and white stripes 8 px wide over y < 360, which glass turns into a
//! flat grey (low contrast along a row) and which are sharp elsewhere.

use std::{
    any::Any,
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use limen::{
    protocol::materials::current_regions,
    render::capture::RgbaImage,
    scene::{NodeId, tree::surface_size},
    state::DEFAULT_BACKGROUND,
};
use limen_protocols::{
    materials::client::{
        limen_material_region_v1::LimenMaterialRegionV1,
        limen_surface_materials_v1::LimenSurfaceMaterialsV1,
    },
    window_management::client::limen_decoration_v1::{self, LimenDecorationV1},
};
use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface as ServerSurface,
    utils::{Logical, Size},
};
use wayland_client::protocol::wl_surface::WlSurface;

use crate::{
    grey,
    harness::{Compositor, assert_pixel},
    linear, row_contrast,
    support::wm::{Glass, Property, Tag, WmState},
};

const FRAME: Duration = Duration::from_micros(16_667);
const RED: [u8; 3] = [255, 0, 0];
/// Row contrast (linear light, peak to peak) of sharp stripes, and the most
/// that stripes under σ ≥ 8 glass keep.
const SHARP: f32 = 0.9;
const BLURRED: f32 = 0.1;

/// The window manager's own objects, kept alive for the test.
type Keep = Rc<RefCell<Vec<Box<dyn Any>>>>;

/// A glass frame decoration's objects, for tests that redraw it.
struct GlassFrame {
    surface: WlSurface,
    decoration: LimenDecorationV1,
    _materials: LimenSurfaceMaterialsV1,
    regions: Vec<LimenMaterialRegionV1>,
}

/// Gives window `index` a decoration below it: a transparent surface
/// `margin` larger than `size` at every side, all of it glass of `glass`'s
/// blur, radius and tint, committed with its first buffer.
fn glass_frame(
    wm: &mut WmState,
    qh: &wayland_client::QueueHandle<WmState>,
    index: usize,
    size: (i32, i32),
    margin: i32,
    glass: Glass,
) -> GlassFrame {
    let (w, h) = (size.0 + 2 * margin, size.1 + 2 * margin);
    let surface = wm.compositor.as_ref().unwrap().create_surface(qh, Tag);
    let decoration = wm.windows[index].object.get_decoration(
        &surface,
        limen_decoration_v1::Placement::Below,
        qh,
        Tag,
    );
    decoration.set_offset(-margin, -margin);
    let (materials, regions) = wm.glass(
        qh,
        &surface,
        &[Glass {
            rect: (0.0, 0.0, f64::from(w), f64::from(h)),
            ..glass
        }],
    );
    let buffer = wm.buffer(qh, (w, h), [0, 0, 0, 0]);
    surface.attach(Some(&buffer), 0, 0);
    surface.damage_buffer(0, 0, w, h);
    surface.commit();
    GlassFrame {
        surface,
        decoration,
        _materials: materials,
        regions,
    }
}

fn bg() -> [u8; 3] {
    DEFAULT_BACKGROUND.to_array()
}

fn wait_for_line(c: &mut Compositor, client: usize, line: &str) {
    c.run_until(&format!("the client to print {line:?}"), |c| {
        c.client(client).has_line(line)
    });
}

/// Asks the window manager for an update and waits until it is finished
/// and a frame has looked at it.
fn update(c: &mut Compositor, wm: usize) {
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
}

/// Where node `id` is drawn now: x, y.
fn node_position(c: &Compositor, id: NodeId) -> (i32, i32) {
    let b = c
        .state
        .scene
        .node_boxes()
        .into_iter()
        .find(|b| b.id == id)
        .expect("the node is shown");
    (b.rect[0] as i32, b.rect[1] as i32)
}

/// The linear value of the stripes backdrop at x (the stripes cover
/// y < 360).
fn stripe(x: i32) -> f32 {
    if x.rem_euclid(16) < 8 { 0.0 } else { 1.0 }
}

/// Contrast along row `y` from `x0` to `x1` (exclusive).
fn contrast(frame: &RgbaImage, y: i32, x0: i32, x1: i32) -> f32 {
    row_contrast(frame, y as u32, x0 as u32, x1 as u32)
}

/// The stub client arguments of the stripes backdrop window.
const BACKDROP: [&str; 4] = ["--window", "back=000000", "--pattern", "stripes"];

/// (a) A glass layer surface across the top (the future bar) with a window
/// moved under it by the window manager with a spring: the blurred strip
/// shows the window's colour only where the window is, and follows it frame
/// by frame as the test clock steps. Frames keep coming while it moves, the
/// strip costs one capture per frame, and once the window has settled an
/// unchanged scene renders nothing.
#[test]
fn glass_bar_shows_the_window_moving_under_it() {
    let mut c = Compositor::start_with("glass-wm-bar", |o| {
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    let target = Rc::new(Cell::new(200));
    let policy_target = target.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("red") else {
            return;
        };
        let node = wm.node(index, qh);
        node.set_motion_spring(Property::Position, 400.0, 1.0);
        node.set_position(policy_target.get(), 0);
        wm.windows[index].object.propose_size(400, 300);
    }));
    let client = c.spawn_client(&[
        "--layer",
        "bar=00000000",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--material",
        "rect=0,0,1280,40;blur=4",
        "--window",
        "red=ff0000",
    ]);
    wait_for_line(&mut c, client, "materials bar 1");
    c.wait_for_windows_shown(&["red"]);
    c.run_until("a frame with the bar's glass", |c| {
        c.state.frame_done() && c.state.renderer.material_stats().glass_regions > 0
    });
    let id = c.window_id("red");
    assert_eq!(node_position(&c, id), (200, 0));

    let check = |c: &Compositor, label: &str| {
        let (x, _) = node_position(c, id);
        let frame = c.frame();
        c.save(&frame, label);
        // In the strip: red over the window (σ 4 is far from its edges),
        // the background more than 3.5 σ away from it.
        assert_pixel(&frame, (x + 200) as u32, 20, RED, 3);
        if x >= 20 {
            assert_pixel(&frame, (x - 20) as u32, 20, bg(), 3);
        }
        assert_pixel(&frame, (x + 420) as u32, 20, bg(), 3);
        // The edge of the window is soft in the strip, sharp below it.
        let edge = linear(&frame, x as u32, 20)[0];
        assert!(edge > 0.2 && edge < 0.8, "{label}: edge {edge}");
        assert_pixel(&frame, x as u32, 100, RED, 1);
        x
    };
    check(&c, "start");

    target.set(700);
    update(&mut c, wm);
    let mut seen = Vec::new();
    let mut last = 200;
    for step in 0..90 {
        let rendered = c.state.stats.rendered;
        let material = c.state.renderer.material_stats();
        c.step(FRAME);
        let (x, _) = node_position(&c, id);
        // Every step that moves the window (by a whole pixel: positions are
        // rounded) is a new frame with one capture for the strip, or the
        // last frame's capture brought up to date where the window moved;
        // a step that leaves it where it was is no frame.
        let moved = u64::from(x != last);
        assert_eq!(c.state.stats.rendered, rendered + moved, "step {step}");
        let after = c.state.renderer.material_stats();
        assert_eq!(
            after.captures + after.updates,
            material.captures + material.updates + moved,
            "step {step}"
        );
        last = x;
        if x == 700 {
            break;
        }
        if step % 4 == 2 {
            seen.push(check(&c, &format!("step-{step}")));
        }
    }
    eprintln!("sampled positions: {seen:?}");
    assert!(
        seen.iter().filter(|x| **x > 250 && **x < 650).count() >= 2,
        "too few intermediate frames sampled: {seen:?}"
    );
    while !c.state.frame_is_current() {
        c.step(FRAME);
    }
    assert_eq!(check(&c, "end"), 700);
    // The old place is background again.
    assert_pixel(&c.frame(), 400, 20, bg(), 3);

    // Settled: a frame asked for finds nothing changed.
    let before = (c.state.stats, c.state.renderer.material_stats());
    c.state.schedule_frame();
    c.run_until("the forced frame", |c| c.state.frame_done());
    c.run_for(Duration::from_millis(50));
    assert_eq!(c.state.stats.rendered, before.0.rendered);
    assert!(c.state.stats.unchanged > before.0.unchanged);
    assert_eq!(c.state.renderer.material_stats(), before.1);
}

/// The window manager's policy for a red window with a glass frame over the
/// stripes backdrop: places the backdrop, the window at `x` (spring motion
/// on its position) and, once, the frame. Returns the kept frame.
fn framed_window_policy(
    c: &mut Compositor,
    wm: usize,
    x: Rc<Cell<i32>>,
    glass: Glass,
) -> Rc<RefCell<Option<GlassFrame>>> {
    let frame: Rc<RefCell<Option<GlassFrame>>> = Rc::new(RefCell::new(None));
    let policy_frame = frame.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (0, 0, 1280, 720));
        let Some(index) = wm.window_index("red") else {
            return;
        };
        let node = wm.node(index, qh);
        node.set_motion_spring(Property::Position, 400.0, 1.0);
        node.set_position(x.get(), 100);
        wm.windows[index].object.propose_size(400, 200);
        if policy_frame.borrow().is_none() {
            *policy_frame.borrow_mut() = Some(glass_frame(wm, qh, index, (400, 200), 24, glass));
        }
    }));
    frame
}

/// The checks of a window with a 24 px glass frame at (x, 100): glass in
/// the frame's left band and its top band, sharp stripes beyond it.
#[track_caller]
fn assert_frame_at(frame: &RgbaImage, x: i32, label: &str) {
    let left = contrast(frame, 200, x - 21, x - 3);
    let top = contrast(frame, 88, x + 60, x + 160);
    let outside = contrast(frame, 200, x - 44, x - 27);
    let above = contrast(frame, 60, x + 60, x + 160);
    assert!(left < BLURRED, "{label}: left band contrast {left}");
    assert!(top < BLURRED, "{label}: top band contrast {top}");
    assert!(
        outside > SHARP,
        "{label}: contrast left of the frame {outside}"
    );
    assert!(above > SHARP, "{label}: contrast above the frame {above}");
    assert_pixel(frame, (x + 200) as u32, 200, RED, 1);
}

/// (b) A decoration with a glass region attached to a window (the future
/// window frame) moves with the window during a spring: sampled at
/// intermediate steps, the glass is exactly around the window where it is
/// drawn in that frame, and not where it was.
#[test]
fn glass_frame_moves_with_its_window_during_a_spring() {
    let mut c = Compositor::start_with("glass-wm-frame-spring", |o| {
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    let x = Rc::new(Cell::new(100));
    let kept = framed_window_policy(&mut c, wm, x.clone(), Glass::new((0, 0, 0, 0), 8.0));
    c.spawn_client(&[
        BACKDROP[0],
        BACKDROP[1],
        BACKDROP[2],
        BACKDROP[3],
        "--window",
        "red=ff0000",
    ]);
    c.wait_for_windows_shown(&["back", "red"]);
    c.run_until("the frame's glass", |c| {
        c.state.frame_done()
            && c.state.scene.toplevels().any(|n| {
                n.decorations
                    .iter()
                    .any(|d| !current_regions(&d.surface).is_empty())
            })
    });
    let id = c.window_id("red");
    let frame = c.frame();
    c.save(&frame, "start");
    assert_eq!(node_position(&c, id), (100, 100));
    assert_frame_at(&frame, 100, "start");

    x.set(700);
    update(&mut c, wm);
    let mut sampled = Vec::new();
    for step in 0..90 {
        c.step(FRAME);
        let (nx, _) = node_position(&c, id);
        if nx == 700 {
            break;
        }
        if nx > 150 && nx < 650 && step % 3 == 0 {
            let frame = c.frame();
            c.save(&frame, &format!("step-{step}"));
            assert_frame_at(&frame, nx, &format!("step {step} at x {nx}"));
            // Where the frame was at the start, the stripes are sharp.
            if nx > 200 {
                assert!(contrast(&frame, 200, 79, 97) > SHARP, "step {step}");
            }
            sampled.push(nx);
        }
    }
    eprintln!("sampled positions: {sampled:?}");
    assert!(
        sampled.len() >= 2,
        "too few intermediate frames: {sampled:?}"
    );
    while !c.state.frame_is_current() {
        c.step(FRAME);
    }
    let frame = c.frame();
    c.save(&frame, "end");
    assert_frame_at(&frame, 700, "end");
    drop(kept);
}

/// (c) Node opacity 0.5 on a window with a glass frame fades the glass:
/// each pixel of the frame is half the glass of the opaque node and half
/// the stripes behind it, in linear light.
#[test]
fn node_opacity_fades_the_glass_frame() {
    let mut c = Compositor::start("glass-wm-opacity");
    let wm = c.connect_wm();
    let kept = framed_window_policy(
        &mut c,
        wm,
        Rc::new(Cell::new(300)),
        Glass::new((0, 0, 0, 0), 8.0),
    );
    c.spawn_client(&[
        BACKDROP[0],
        BACKDROP[1],
        BACKDROP[2],
        BACKDROP[3],
        "--window",
        "red=ff0000",
    ]);
    c.wait_for_windows(&["back", "red"]);
    c.run_until("the frame's glass", |c| {
        c.state.renderer.material_stats().glass_regions > 0
    });
    c.settle();
    let opaque = c.frame();
    c.save(&opaque, "opaque");
    assert_frame_at(&opaque, 300, "opaque");

    let inner = Rc::new(RefCell::new(c.wm(wm).state.policy.take().unwrap()));
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        (*inner.borrow_mut())(wm, qh);
        if let Some(index) = wm.window_index("red") {
            wm.node(index, qh).set_opacity(0.5);
        }
    }));
    update(&mut c, wm);
    c.settle();
    let faded = c.frame();
    c.save(&faded, "faded");
    let mut worst: f32 = 0.0;
    for (x, y) in (279..297)
        .map(|x| (x, 200))
        .chain((360..460).map(|x| (x, 88)))
    {
        let glass = grey(&opaque, x as u32, y as u32);
        let expected = 0.5 * glass + 0.5 * stripe(x);
        let actual = grey(&faded, x as u32, y as u32);
        worst = worst.max((actual - expected).abs());
    }
    assert!(worst < 0.03, "faded glass is off by {worst}");
    // The faded frame still shows the stripes through it, half as strong.
    let band = contrast(&faded, 200, 279, 297);
    assert!(band > 0.4 && band < 0.6, "band contrast {band}");
    // The window itself is faded too: half red over what is below it, the
    // faded glass (a grey of 0.5) over the stripes.
    let red = linear(&faded, 500, 200);
    let below = 0.5 * 0.5 + 0.5 * stripe(500);
    assert!((red[0] - (0.5 + 0.5 * below)).abs() < 0.02, "{red:?}");
    assert!((red[1] - 0.5 * below).abs() < 0.02, "{red:?}");
    drop(kept);
}

/// (d) A node clip with rounded corners clips the glass of the window's
/// content: the corner outside the clip shows the sharp backdrop, inside it
/// the glass, and without the clip the corner is glass.
#[test]
fn node_clip_cuts_the_glass() {
    let mut c = Compositor::start("glass-wm-clip");
    let wm = c.connect_wm();
    let clipped = Rc::new(Cell::new(false));
    let policy_clipped = clipped.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (0, 0, 1280, 720));
        wm.place("lens", qh, (400, 100, 400, 200));
        if let Some(index) = wm.window_index("lens") {
            let node = wm.node(index, qh);
            if policy_clipped.get() {
                node.set_clip(0, 0, 400, 200, 60.0, 60.0, 60.0, 60.0);
            }
        }
    }));
    c.spawn_client(&[
        BACKDROP[0],
        BACKDROP[1],
        BACKDROP[2],
        BACKDROP[3],
        "--window",
        "lens=00000000",
        "--material",
        "inset=0;blur=8",
    ]);
    c.wait_for_windows(&["back", "lens"]);
    c.run_until("the glass", |c| {
        c.state.renderer.material_stats().glass_regions > 0
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "unclipped");
    // The corner is glass: flat grey.
    assert!(contrast(&frame, 104, 401, 419) < BLURRED);
    assert!(contrast(&frame, 295, 781, 799) < BLURRED);

    clipped.set(true);
    update(&mut c, wm);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "clipped");
    // Outside the rounded corners: the sharp backdrop, exactly.
    for (x, y) in [
        (401, 101),
        (405, 110),
        (410, 104),
        (798, 102),
        (402, 298),
        (797, 296),
    ] {
        let value = grey(&frame, x, y);
        let expected = stripe(x as i32);
        assert!(
            (value - expected).abs() < 0.01,
            "({x}, {y}) is {value}, the stripes there are {expected}"
        );
    }
    // Inside the clip: glass, also next to the straight edges.
    assert!(contrast(&frame, 104, 480, 720) < BLURRED);
    assert!(contrast(&frame, 200, 401, 419) < BLURRED);
    // Just inside the arc (45° from the corner's centre (460, 160), a few
    // pixels within the radius): glass.
    let (ax, ay) = (460.0 - 60.0 * 0.5f32.sqrt(), 160.0 - 60.0 * 0.5f32.sqrt());
    let inside = grey(&frame, (ax + 4.0) as u32, (ay + 4.0) as u32);
    assert!(
        (inside - 0.5).abs() < 0.1,
        "inside the arc: {inside} is not the glass's grey"
    );
}

/// (e) Hiding a node removes its glass, and with no glass visible the
/// backdrop pass does not run at all; showing it restores the glass.
#[test]
fn hiding_a_node_removes_its_glass() {
    let mut c = Compositor::start("glass-wm-hide");
    let wm = c.connect_wm();
    let hidden = Rc::new(Cell::new(false));
    let blue_x = Rc::new(Cell::new(900));
    let kept = framed_window_policy(
        &mut c,
        wm,
        Rc::new(Cell::new(300)),
        Glass::new((0, 0, 0, 0), 8.0),
    );
    let inner = Rc::new(RefCell::new(c.wm(wm).state.policy.take().unwrap()));
    let (policy_hidden, policy_blue) = (hidden.clone(), blue_x.clone());
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        (*inner.borrow_mut())(wm, qh);
        wm.place("blue", qh, (policy_blue.get(), 500, 100, 100));
        if let Some(index) = wm.window_index("red") {
            let node = wm.node(index, qh);
            if policy_hidden.get() {
                node.hide();
            } else {
                node.show();
            }
        }
    }));
    c.spawn_client(&[
        BACKDROP[0],
        BACKDROP[1],
        BACKDROP[2],
        BACKDROP[3],
        "--window",
        "red=ff0000",
        "--window",
        "blue=0000ff",
    ]);
    c.wait_for_windows(&["back", "red", "blue"]);
    c.run_until("the frame's glass", |c| {
        c.state.renderer.material_stats().glass_regions > 0
    });
    c.settle();
    assert_frame_at(&c.frame(), 300, "shown");

    let before = c.state.renderer.material_stats();
    let rendered = c.state.stats.rendered;
    hidden.set(true);
    update(&mut c, wm);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "hidden");
    // No window and no glass: the stripes everywhere they were covered.
    assert!(contrast(&frame, 200, 279, 297) > SHARP);
    assert!(contrast(&frame, 200, 300, 700) > SHARP);
    // Something else changes: frames are rendered, the backdrop pass is not
    // run and no glass is drawn.
    blue_x.set(950);
    update(&mut c, wm);
    c.settle();
    assert!(c.state.stats.rendered >= rendered + 2);
    assert_pixel(&c.frame(), 1000, 550, [0, 0, 255], 1);
    let after = c.state.renderer.material_stats();
    assert_eq!(after.captures, before.captures, "a capture without glass");
    assert_eq!(
        after.frames, before.frames,
        "a material frame without glass"
    );
    assert_eq!(after.blur_passes, before.blur_passes);

    hidden.set(false);
    update(&mut c, wm);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "shown-again");
    assert_frame_at(&frame, 300, "shown again");
    assert!(c.state.renderer.material_stats().captures > before.captures);
    drop(kept);
}

/// Glass on glass with the new stacking: the bar (a top layer, above every
/// window) over a window with a glass frame sees the frame's glass and the
/// window, which takes a second capture; with the window away from the bar,
/// the bar reuses the frame's capture.
#[test]
fn glass_bar_over_a_glass_frame_captures_again() {
    let mut c = Compositor::start("glass-wm-glass-on-glass");
    let wm = c.connect_wm();
    let y = Rc::new(Cell::new(20));
    let kept: Keep = Rc::new(RefCell::new(Vec::new()));
    let (policy_y, policy_keep) = (y.clone(), kept.clone());
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (0, 0, 1280, 720));
        let Some(index) = wm.window_index("red") else {
            return;
        };
        wm.node(index, qh).set_position(200, policy_y.get());
        wm.windows[index].object.propose_size(300, 200);
        if policy_keep.borrow().is_empty() {
            let frame = glass_frame(wm, qh, index, (300, 200), 24, Glass::new((0, 0, 0, 0), 8.0));
            policy_keep.borrow_mut().push(Box::new(frame));
        }
    }));
    let client = c.spawn_client(&[
        BACKDROP[0],
        BACKDROP[1],
        BACKDROP[2],
        BACKDROP[3],
        "--layer",
        "bar=00000000",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--material",
        "rect=0,0,1280,40;blur=4",
        "--window",
        "red=ff0000",
    ]);
    wait_for_line(&mut c, client, "materials bar 1");
    c.wait_for_windows(&["back", "red"]);
    c.run_until("both glasses", |c| {
        c.state.renderer.material_stats().glass_regions > 1
    });
    c.settle();

    // Captures per glass frame, over the next frames.
    let per_frame = |c: &mut Compositor, to: i32| {
        y.set(to);
        let before = c.state.renderer.material_stats();
        update(c, wm);
        c.settle();
        let after = c.state.renderer.material_stats();
        let frames = after.frames - before.frames;
        assert!(frames > 0, "no frame with glass");
        (after.captures - before.captures) as f64 / frames as f64
    };
    // At the top of the output (the blur mirrors the window at the edge).
    assert_eq!(per_frame(&mut c, 0), 2.0);
    let frame = c.frame();
    c.save(&frame, "under");
    // The bar sees the window, drawn after the frame's capture.
    assert_pixel(&frame, 350, 20, RED, 3);

    assert_eq!(per_frame(&mut c, 300), 1.0);
    let frame = c.frame();
    c.save(&frame, "apart");
    // The bar over the bare stripes (no red left in it); the frame is
    // glass below.
    let [r, g, _] = linear(&frame, 350, 20);
    assert!((r - g).abs() < 0.02, "the bar still shows red: {r} {g}");
    assert!(contrast(&frame, 320, 179, 197) < BLURRED);
    drop(kept);
}

/// Glass on a shell surface (the future panel) follows its node: the box
/// set larger than the content fits it, and the node scale scales it; the
/// region, in surface coordinates, lands where the surface's pixels land.
#[test]
fn shell_surface_glass_follows_box_and_scale() {
    let mut c = Compositor::start("glass-wm-shell");
    let wm = c.connect_wm();
    let kept: Keep = Rc::new(RefCell::new(Vec::new()));
    let policy_keep = kept.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (0, 0, 1280, 720));
        if policy_keep.borrow().is_empty() && wm.window_index("back").is_some() {
            let surface = wm.compositor.as_ref().unwrap().create_surface(qh, Tag);
            let shell = wm.manager().get_shell_surface(&surface, qh, Tag);
            let node = shell.get_node(qh, Tag);
            node.set_motion_instant(Property::all());
            node.set_position(300, 50);
            // Content 200x100 in a 400x200 box at scale 0.75: drawn 300x150.
            node.set_size(400, 200);
            node.set_scale(0.75);
            let objects = wm.glass(qh, &surface, &[Glass::new((20, 20, 160, 60), 8.0)]);
            let buffer = wm.buffer(qh, (200, 100), [0, 0, 0, 0]);
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, 200, 100);
            surface.commit();
            policy_keep
                .borrow_mut()
                .push(Box::new((surface, shell, node, objects, buffer)));
        }
    }));
    c.spawn_client(&BACKDROP);
    c.wait_for_windows(&["back"]);
    c.run_until("the shell surface's glass", |c| {
        c.state.scene.shells().any(|s| s.is_visible())
            && c.state.renderer.material_stats().glass_regions > 0
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    // The region (20, 20, 160, 60) at factor 1.5: (330, 80, 240, 90).
    assert!(contrast(&frame, 125, 334, 566) < BLURRED);
    assert!(contrast(&frame, 84, 334, 566) < BLURRED);
    assert!(contrast(&frame, 125, 304, 326) > SHARP);
    assert!(contrast(&frame, 125, 574, 596) > SHARP);
    assert!(contrast(&frame, 175, 334, 566) > SHARP);
    assert!(contrast(&frame, 76, 334, 566) > SHARP);
    drop(kept);
}

/// The commit holds of the window-manager protocol hold the material
/// regions too: a window committing a new size together with a region of
/// the new size, and a decoration redrawn with `sync_next_commit` with its
/// region, keep showing the old buffer and the old regions until the update
/// that reported the size is finished; then buffers and regions change in
/// the same frame.
#[test]
fn held_commits_hold_their_regions() {
    let mut c = Compositor::start_with("glass-wm-hold", |o| {
        // Long enough that only the update can release it.
        o.hold_timeouts.buffer = Duration::from_secs(20);
    });
    let wm = c.connect_wm();
    let width = Rc::new(Cell::new(300));
    let held = Rc::new(Cell::new(false));
    let frame: Rc<RefCell<Option<GlassFrame>>> = Rc::new(RefCell::new(None));
    let (policy_width, policy_held, policy_frame) = (width.clone(), held.clone(), frame.clone());
    const MARGIN: i32 = 16;
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (0, 0, 1280, 720));
        wm.place("lens", qh, (100, 100, policy_width.get(), 200));
        let Some(index) = wm.window_index("lens") else {
            return;
        };
        if policy_frame.borrow().is_none() {
            let glass = Glass::new((0, 0, 0, 0), 8.0);
            *policy_frame.borrow_mut() =
                Some(glass_frame(wm, qh, index, (300, 200), MARGIN, glass));
        }
        let reported = wm.windows[index].dimensions;
        if !policy_held.get() && reported == Some((600, 200)) {
            // The update that reports the new size: redraw the frame at the
            // new size with a matching region, synchronized with the window,
            // and keep the update open.
            policy_held.set(true);
            wm.auto_finish = false;
            let kept = policy_frame.borrow();
            let f = kept.as_ref().unwrap();
            let (w, h) = (600 + 2 * MARGIN, 200 + 2 * MARGIN);
            f.regions[0].set_rounded_rect(0.0, 0.0, f64::from(w), f64::from(h), 0.0, 0.0, 0.0, 0.0);
            let buffer = wm.buffer(qh, (w, h), [0, 0, 0, 0]);
            f.decoration.sync_next_commit();
            f.surface.attach(Some(&buffer), 0, 0);
            f.surface.damage_buffer(0, 0, w, h);
            f.surface.commit();
        }
    }));
    let client = c.spawn_client(&[
        BACKDROP[0],
        BACKDROP[1],
        BACKDROP[2],
        BACKDROP[3],
        "--window",
        "lens=00000000",
        "--material",
        "inset=0;blur=8",
    ]);
    c.wait_for_windows(&["back", "lens"]);
    let id = c.window_id("lens");
    c.run_until("the frame's glass", |c| {
        c.state
            .scene
            .node(id)
            .unwrap()
            .decorations
            .iter()
            .any(|d| !current_regions(&d.surface).is_empty() && surface_size(&d.surface).w > 0)
    });
    c.settle();
    let surfaces = |c: &Compositor| {
        let node = c.state.scene.node(id).unwrap();
        (
            node.wl_surface().clone(),
            node.decorations[0].surface.clone(),
        )
    };
    let (window, decoration) = surfaces(&c);
    let size = |w: i32, h: i32| -> Size<i32, Logical> { (w, h).into() };
    assert_eq!(region_width(&window), 300);
    assert_eq!(surface_size(&decoration), size(332, 232));

    width.set(600);
    c.wm(wm).request_update();
    wait_for_line(&mut c, client, "configure lens 600 200");
    c.run_until("the update that reports the size", |c| {
        c.wm(wm).state.window("lens").dimensions == Some((600, 200)) && c.wm(wm).state.in_update
    });
    c.run_for(Duration::from_millis(200));
    c.settle();
    // Held: old buffers, old regions, on screen and in the state.
    assert_eq!(surface_size(&window), size(300, 200));
    assert_eq!(region_width(&window), 300);
    assert_eq!(surface_size(&decoration), size(332, 232));
    assert_eq!(region_width(&decoration), 332);
    let frame = c.frame();
    c.save(&frame, "held");
    assert!(contrast(&frame, 200, 120, 380) < BLURRED);
    assert!(contrast(&frame, 200, 440, 680) > SHARP);

    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    c.run_until("the new size", |c| {
        let (window, decoration) = surfaces(c);
        let resized = surface_size(&window) == size(600, 200);
        if resized {
            // Applied in one go: no state with the buffer but not the
            // regions, or the window but not its frame.
            assert_eq!(region_width(&window), 600);
            assert_eq!(surface_size(&decoration), size(632, 232));
            assert_eq!(region_width(&decoration), 632);
        }
        resized
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "released");
    assert!(contrast(&frame, 200, 120, 680) < BLURRED);
    assert!(contrast(&frame, 200, 720, 900) > SHARP);
}

/// The width of the first committed region of `surface`.
fn region_width(surface: &ServerSurface) -> i32 {
    current_regions(surface)[0].shape.expect("a shape").width as i32
}
