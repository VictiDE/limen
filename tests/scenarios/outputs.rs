//! Several outputs: the layout, windows and glass across a seam, a rotated
//! output, outputs coming and going with clients alive, the pointer and the
//! cursor crossing outputs, damage and frame clocks per output, and
//! `[[output]]` settings applied live.
//!
//! Pictures go to `target/scenarios/`; references per output are
//! `tests/references/outputs-*.png`.

use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use limen::{
    backend::TestInput,
    input::InputEvent,
    output::{OutputSpec, spec::parse_list},
    state::DEFAULT_BACKGROUND,
};
use smithay::utils::Transform;

use crate::{
    harness::{Compositor, assert_pixel},
    reference::{Tolerance, check_reference},
    support::wm::Property,
};

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const GREEN: [u8; 3] = [0, 255, 0];

fn bg() -> [u8; 3] {
    DEFAULT_BACKGROUND.to_array()
}

fn specs(s: &str) -> Vec<OutputSpec> {
    parse_list(s).unwrap()
}

fn area(c: &Compositor, name: &str) -> (i32, i32, i32, i32) {
    let output = c.state.scene.output_named(name).unwrap();
    let a = limen::output::logical_area(output);
    (a.loc.x, a.loc.y, a.size.w, a.size.h)
}

/// Outputs without a position go left to right after the placed ones; each
/// has its own area, scale and usable area, and the window manager gets one
/// `limen_output_v1` for each, with its connector name, identity,
/// geometry and scale.
#[test]
fn outputs_are_laid_out_and_announced() {
    let mut c = Compositor::start_with("outputs-layout", |o| {
        o.outputs = specs("1280x720,1920x1080@1.5:make=Acme:model=Wide:serial=7,800x600+-800+0");
    });
    let wm = c.connect_wm();
    c.run_until("three outputs announced", |c| {
        let s = &c.wm(wm).state;
        s.outputs.len() == 3 && s.outputs.iter().all(|o| o.usable_area.is_some())
    });
    assert_eq!(area(&c, "HEADLESS-1"), (0, 0, 1280, 720));
    assert_eq!(area(&c, "HEADLESS-2"), (1280, 0, 1280, 720));
    assert_eq!(area(&c, "HEADLESS-3"), (-800, 0, 800, 600));
    assert_eq!(c.state.scene.primary_output().unwrap().name(), "HEADLESS-1");
    let state = &c.wm(wm).state;
    let by_name = |n: &str| {
        state
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(n))
            .unwrap()
    };
    let two = by_name("HEADLESS-2");
    assert_eq!(two.geometry, Some((1280, 0, 1280, 720)));
    assert_eq!(two.scale, Some(1.5));
    assert_eq!(two.usable_area, Some((1280, 0, 1280, 720)));
    assert_eq!(
        two.identity,
        Some([Some("Acme".into()), Some("Wide".into()), Some("7".into())])
    );
    assert!(two.wl_output.is_some());
    assert_eq!(by_name("HEADLESS-3").geometry, Some((-800, 0, 800, 600)));
    // Each output's frame has its own size.
    c.settle();
    let frame = c.output_frame("HEADLESS-2");
    assert_eq!((frame.width, frame.height), (1920, 1080));
    let frame = c.output_frame("HEADLESS-3");
    assert_eq!((frame.width, frame.height), (800, 600));
    // The debug state lists them.
    let debug = c.state.debug_state();
    let outputs = debug["outputs"].as_array().unwrap();
    assert_eq!(outputs.len(), 3);
    assert_eq!(outputs[1]["rect"], serde_json::json!([1280, 0, 1280, 720]));
    assert_eq!(outputs[1]["scale"], 1.5);
    assert_eq!(debug["output"]["name"], "HEADLESS-1");
    assert_eq!(debug["layout"], serde_json::json!([-800, 0, 3360, 720]));
}

/// Output scales are multiples of 1/120 and the window manager is told
/// them exactly, in 120ths: 1.1 as 132, a configured 1.33 snapped to 4/3
/// (160), 1.25 as 150.
#[test]
fn output_scales_are_told_in_120ths() {
    let mut c = Compositor::start_with("outputs-scale-120", |o| {
        o.outputs = specs("1100x700@1.1,1330x700@1.33,1000x800@1.25");
    });
    let wm = c.connect_wm();
    c.run_until("three outputs announced", |c| {
        let s = &c.wm(wm).state;
        s.outputs.len() == 3 && s.outputs.iter().all(|o| o.scale_120.is_some())
    });
    let told = |c: &mut Compositor, name: &str| {
        c.wm(wm)
            .state
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some(name))
            .and_then(|o| o.scale_120)
    };
    assert_eq!(told(&mut c, "HEADLESS-1"), Some(132));
    assert_eq!(told(&mut c, "HEADLESS-2"), Some(160));
    assert_eq!(told(&mut c, "HEADLESS-3"), Some(150));
    let scale = |c: &Compositor, name: &str| {
        c.state
            .scene
            .output_named(name)
            .unwrap()
            .current_scale()
            .fractional_scale()
    };
    assert_eq!(scale(&c, "HEADLESS-1"), 1.1);
    assert_eq!(scale(&c, "HEADLESS-2"), 160.0 / 120.0);
    // Logical sizes follow the snapped scale: 1100 / 1.1, 1330 / (4/3).
    assert_eq!(area(&c, "HEADLESS-1").2, 1000);
    assert_eq!(area(&c, "HEADLESS-2").2, 998);
}

/// A window across the seam between an output of scale 1 and one of scale
/// 1.5 is drawn on both, each part at its output's scale.
#[test]
fn window_across_a_seam_is_drawn_on_both_outputs() {
    let mut c = Compositor::start_with("outputs-seam", |o| {
        o.outputs = specs("1280x720,1920x1080@1.5");
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("span", qh, (1080, 100, 400, 300));
        wm.place("left", qh, (100, 100, 200, 200));
        wm.place("right", qh, (2200, 400, 200, 200));
    }));
    c.spawn_client(&[
        "--window",
        "span=000000",
        "--pattern",
        "stripes",
        "--window",
        "left=ff0000",
        "--window",
        "right=0000ff",
    ]);
    c.wait_for_windows_shown(&["span", "left", "right"]);
    c.settle();
    let one = c.output_frame("HEADLESS-1");
    let two = c.output_frame("HEADLESS-2");
    c.save(&one, "1");
    c.save(&two, "2");
    // HEADLESS-1 shows the left half of the window up to its edge, its own
    // window, and nothing of the other output's.
    assert_pixel(&one, 150, 150, RED, 1);
    assert_pixel(&one, 1079, 300, bg(), 1);
    // The stripes' bottom half: red, green, blue, yellow blocks of 100 px.
    assert_pixel(&one, 1130, 350, RED, 1);
    assert_pixel(&one, 1230, 350, GREEN, 1);
    // HEADLESS-2 shows the right half at 1.5: the blue block from logical
    // 1280 (its x 0) to 1380 (150 px), then yellow.
    assert_pixel(&two, 10, (350.0 * 1.5) as u32, BLUE, 1);
    assert_pixel(&two, 140, (350.0 * 1.5) as u32, BLUE, 1);
    assert_pixel(&two, 160, (350.0 * 1.5) as u32, [255, 255, 0], 1);
    assert_pixel(&two, 301, 300, bg(), 1);
    assert_pixel(&two, ((2300 - 1280) as f64 * 1.5) as u32, 750, BLUE, 1);
    check_reference("outputs-seam-1", &one, Tolerance::default());
    check_reference("outputs-seam-2", &two, Tolerance::default());
    // The layout picture puts them side by side.
    let layout = c.layout_frame(1.0);
    assert_eq!((layout.width, layout.height), (2560, 720));
    c.save(&layout, "layout");
    assert_pixel(&layout, 1300, 350, BLUE, 1);
}

/// Glass across a seam blurs what is on the other side too: the layout of
/// two outputs of scale 1 side by side equals one output as wide as both
/// showing the same scene.
#[test]
fn glass_across_a_seam_matches_one_wide_output() {
    let scene = |c: &mut Compositor| {
        let wm = c.connect_wm();
        c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
            wm.place("stripes", qh, (1000, 100, 560, 400));
            wm.place("glass", qh, (1080, 160, 400, 220));
        }));
        c.spawn_client(&[
            "--window",
            "stripes=000000",
            "--pattern",
            "stripes",
            "--window",
            "glass=00000000",
            "--material",
            "inset=0;radius=24;blur=12;tint=ffffff,0.1;rim=0.6,1.5;refraction=8,20",
        ]);
        c.wait_for_windows_shown(&["stripes", "glass"]);
        c.settle();
    };
    let mut two = Compositor::start_with("outputs-glass-two", |o| {
        o.outputs = specs("1280x720,1280x720");
    });
    scene(&mut two);
    let layout = two.layout_frame(1.0);
    two.save(&layout, "layout");
    two.save(&two.output_frame("HEADLESS-1"), "1");
    two.save(&two.output_frame("HEADLESS-2"), "2");
    let mut wide = Compositor::start_with("outputs-glass-wide", |o| o.size = (2560, 720));
    scene(&mut wide);
    let reference = wide.frame();
    wide.save(&reference, "frame");
    assert_eq!(
        (layout.width, layout.height),
        (reference.width, reference.height)
    );
    // Equal within the dither (one 8-bit step), everywhere, the seam too.
    let mut worst = 0u8;
    let mut off = 0usize;
    for (a, b) in layout
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(reference.pixels.as_chunks::<4>().0)
    {
        let d = a.iter().zip(b).map(|(x, y)| x.abs_diff(*y)).max().unwrap();
        worst = worst.max(d);
        if d > 2 {
            off += 1;
        }
    }
    assert!(
        off == 0,
        "{off} pixels differ by more than 2 (worst {worst})"
    );
    // The glass is there on both sides of the seam: not the stripes'
    // sharp black and white.
    let seam = layout.pixel(1280, 200);
    assert!(seam[0] > 40 && seam[0] < 230, "{seam:?}");
    check_reference("outputs-glass-seam", &layout, Tolerance::default());
}

/// A rotated output's frame is turned into its mode's orientation: with
/// transform 90 (the rule of `wl_surface.set_buffer_transform`), the
/// upright frame's top-left corner is the mode's top-right.
#[test]
fn rotated_output_turns_its_frame() {
    let mut c = Compositor::start_with("outputs-rotated", |o| {
        o.outputs = specs("640x480:transform=90");
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (0, 0, 100, 50));
        wm.place("blue", qh, (380, 590, 100, 50));
    }));
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows_shown(&["red", "blue"]);
    // Upright the output is 480 wide and 640 high.
    assert_eq!(area(&c, "HEADLESS-1"), (0, 0, 480, 640));
    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    assert_eq!((frame.width, frame.height), (640, 480));
    let at = |x, y| limen::output::frame_pixel(Transform::_90, (x, y), (480, 640));
    assert_eq!(at(20, 20), (619, 20));
    assert_pixel(&frame, 619, 20, RED, 1);
    assert_pixel(&frame, 635, 95, RED, 1);
    assert_pixel(&frame, 585, 5, bg(), 1);
    assert_eq!(at(450, 620), (19, 450));
    assert_pixel(&frame, 19, 450, BLUE, 1);
    assert_pixel(&frame, 320, 240, bg(), 1);
    check_reference("outputs-rotated", &frame, Tolerance::default());
    // Every transform puts the red window where `frame_pixel` says.
    for transform in limen::output::ALL_TRANSFORMS {
        c.state
            .headless_reconfigure(
                "HEADLESS-1",
                OutputSpec {
                    transform: Some(transform),
                    ..OutputSpec::with_size((640, 480))
                },
            )
            .unwrap();
        c.run_until("the new transform", |c| {
            c.state.scene.primary_output().unwrap().current_transform() == transform
        });
        c.settle();
        let frame = c.frame();
        let upright = transform.transform_size(
            smithay::utils::Size::<u32, smithay::utils::Logical>::from((640, 480)),
        );
        let (x, y) = limen::output::frame_pixel(transform, (20, 20), (upright.w, upright.h));
        assert_pixel(&frame, x, y, RED, 1);
    }
}

/// Outputs plugged in and out while clients run: the window manager hears
/// of each (`output`, `removed`); a layer surface on an output that goes is
/// closed; windows and clients stay; the pointer stays in the layout; a
/// monitor plugged in again is a new output with the same name.
#[test]
fn outputs_come_and_go_with_clients_alive() {
    let mut c = Compositor::start_with("outputs-hotplug", |o| {
        o.outputs = specs("1280x720");
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("a", qh, (100, 100, 400, 300));
        wm.place("b", qh, (1400, 100, 300, 200));
    }));
    let windows = c.spawn_client(&["--window", "a=ff0000"]);
    c.wait_for_windows_shown(&["a"]);

    let added = c
        .state
        .headless_add_output("1024x768@2".parse().unwrap())
        .unwrap();
    assert_eq!(added.name(), "HEADLESS-2");
    c.run_until("the new output announced", |c| {
        c.wm(wm).state.outputs.iter().any(|o| {
            o.name.as_deref() == Some("HEADLESS-2") && o.geometry == Some((1280, 0, 512, 384))
        })
    });
    let bar = c.spawn_client(&[
        "--layer",
        "bar=ff00ff00",
        "--layer-output",
        "HEADLESS-2",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x30",
        "--layer-exclusive",
        "30",
        "--window",
        "b=0000ff",
    ]);
    c.wait_for_windows_shown(&["b"]);
    c.run_until("the bar's exclusive zone on HEADLESS-2", |c| {
        c.wm(wm).state.outputs.iter().any(|o| {
            o.name.as_deref() == Some("HEADLESS-2") && o.usable_area == Some((1280, 30, 512, 354))
        })
    });
    // Only HEADLESS-2's usable area changed.
    assert_eq!(c.state.scene.usable_area().size.h, 720);
    c.settle();
    let two = c.output_frame("HEADLESS-2");
    c.save(&two, "two");
    assert_eq!((two.width, two.height), (1024, 768));
    assert_pixel(&two, 500, 20, GREEN, 1);
    assert_pixel(&two, (1450 - 1280) * 2, 200 * 2, BLUE, 1);
    let layer_output = c.wm(wm).state.layers[0].output.clone().unwrap();
    let two_object = c
        .wm(wm)
        .state
        .outputs
        .iter()
        .find(|o| o.name.as_deref() == Some("HEADLESS-2"))
        .unwrap()
        .object
        .clone();
    assert_eq!(layer_output, two_object, "the bar is on HEADLESS-2");

    // Unplugged, with the pointer on it.
    c.state.pointer_to(1500.0, 300.0);
    c.state.headless_remove_output("HEADLESS-2").unwrap();
    c.run_until("HEADLESS-2 removed", |c| {
        c.wm(wm)
            .state
            .outputs
            .iter()
            .any(|o| o.name.as_deref() == Some("HEADLESS-2") && o.removed)
    });
    c.run_until("the bar closed", |c| {
        c.client(bar).has_line("layer-closed bar")
    });
    assert!(c.client(bar).try_wait().is_none(), "the client is alive");
    assert!(
        c.client(windows).try_wait().is_none(),
        "the client is alive"
    );
    assert!(
        c.state
            .scene
            .toplevels()
            .any(|n| n.app_id().as_deref() == Some("b"))
    );
    let p = c.state.input.pointer;
    assert!(
        p[0] < 1280.0 && p[1] < 720.0,
        "the pointer is in the layout: {p:?}"
    );
    assert_eq!(c.state.scene.outputs().len(), 1);
    c.settle();

    // Plugged in again: a new output object with the same name.
    c.state
        .headless_add_output("1024x768@2:name=HEADLESS-2".parse().unwrap())
        .unwrap();
    c.run_until("HEADLESS-2 again", |c| {
        c.wm(wm)
            .state
            .outputs
            .iter()
            .filter(|o| o.name.as_deref() == Some("HEADLESS-2"))
            .count()
            == 2
    });
    c.settle();
    let two = c.output_frame("HEADLESS-2");
    assert_pixel(&two, (1450 - 1280) * 2, 200 * 2, BLUE, 1);
}

/// The pointer moves between outputs as the layout lies: across a seam,
/// along an edge where one output is taller than the other (no corner
/// traps it); the cursor is drawn on each output it is on, at that
/// output's scale.
#[test]
fn pointer_crosses_outputs() {
    let mut c = Compositor::start_with("outputs-pointer", |o| {
        o.outputs = specs("1280x1024,1920x1080@2");
        o.clients.draw_cursor = true;
    });
    c.settle();
    assert_eq!(area(&c, "HEADLESS-2"), (1280, 0, 960, 540));
    let relative = |c: &mut Compositor, dx: f64, dy: f64| {
        c.state.inject(InputEvent::PointerRelative {
            dx,
            dy,
            dx_unaccel: dx,
            dy_unaccel: dy,
        });
        c.state.input.pointer
    };
    c.state.pointer_to(1270.0, 300.0);
    assert_eq!(relative(&mut c, 30.0, 0.0), [1300.0, 300.0]);
    // Below HEADLESS-2's bottom edge HEADLESS-1 goes on: moving down-right
    // from HEADLESS-1's corner area stays on HEADLESS-1, against its right
    // edge.
    c.state.pointer_to(1270.0, 800.0);
    assert_eq!(relative(&mut c, 30.0, 0.0), [1279.0, 800.0]);
    // From HEADLESS-2 down past its bottom: along its bottom edge.
    c.state.pointer_to(1500.0, 530.0);
    assert_eq!(relative(&mut c, 0.0, 100.0), [1500.0, 539.0]);
    // Diagonally out of HEADLESS-2's bottom-left corner into HEADLESS-1.
    c.state.pointer_to(1285.0, 535.0);
    assert_eq!(relative(&mut c, -20.0, 20.0), [1265.0, 555.0]);
    // An absolute position outside the layout lands on its nearest point.
    c.state.pointer_to(3000.0, -50.0);
    assert_eq!(c.state.input.pointer, [2239.0, 0.0]);

    // The cursor on the seam: on both outputs.
    c.state.pointer_to(1276.0, 200.0);
    c.settle();
    let one = c.output_frame("HEADLESS-1");
    let two = c.output_frame("HEADLESS-2");
    c.save(&one, "1");
    c.save(&two, "2");
    let not_bg = |img: &limen::render::capture::RgbaImage, x0: u32, x1: u32, y0: u32, y1: u32| {
        (y0..y1)
            .flat_map(|y| (x0..x1).map(move |x| (x, y)))
            .filter(|&(x, y)| {
                let p = img.pixel(x, y);
                p[..3].iter().zip(bg()).any(|(a, b)| a.abs_diff(b) > 8)
            })
            .count()
    };
    assert!(
        not_bg(&one, 1270, 1280, 195, 230) > 10,
        "no cursor on HEADLESS-1"
    );
    // On HEADLESS-2 (scale 2) the part right of the seam, twice as large.
    assert!(
        not_bg(&two, 0, 40, 390, 460) > 20,
        "no cursor on HEADLESS-2"
    );
}

/// A frame is rendered on an output only when something it shows changed;
/// a window moving on one output does not repaint the other.
#[test]
fn only_outputs_with_damage_render() {
    let mut c = Compositor::start_with("outputs-damage", |o| {
        o.outputs = specs("1280x720,1280x720");
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("a", qh, (1500, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "a=00ff00"]);
    c.wait_for_windows_shown(&["a"]);
    c.settle();
    let one = c.state.scene.output_named("HEADLESS-1").unwrap().clone();
    let two = c.state.scene.output_named("HEADLESS-2").unwrap().clone();
    let before = (
        c.state.backend.frames_submitted(&one),
        c.state.backend.frames_submitted(&two),
    );
    // Moved within HEADLESS-2, far from the seam.
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("a", qh, (1700, 300, 300, 200));
    }));
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update
    });
    c.run_until("the move", |c| {
        c.window_geometry("a").loc == (1700, 300).into()
    });
    c.settle();
    let after = (
        c.state.backend.frames_submitted(&one),
        c.state.backend.frames_submitted(&two),
    );
    assert_eq!(after.0, before.0, "HEADLESS-1 was repainted");
    assert!(after.1 > before.1, "HEADLESS-2 was not repainted");
}

/// Outputs with different refresh rates each show motion at their own
/// pace and sample it at their own frame times: a window moving across
/// both (fast enough to move every frame) is drawn about 144 times a second
/// on the 144 Hz output and 60 on the other, and all frames of both lie on
/// one curve (no output's frames use the other's times).
#[test]
fn motion_follows_each_outputs_clock() {
    let mut c = Compositor::start_with("outputs-clocks", |o| {
        // Small outputs, so that drawing (on the CPU, with lavapipe) keeps up
        // with 144 Hz.
        o.outputs = specs("120x600:hz=60,120x600:hz=144");
        o.record_frames = true;
    });
    // This test measures pacing, not pixels: the damage check
    // (`LIMEN_VERIFY_DAMAGE`) renders every frame twice and reads four
    // images back, synchronously, which under a loaded host keeps the
    // 144 Hz output from its pace.
    c.state.renderer.verify_damage = false;
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("a", qh, (60, 0, 120, 20));
    }));
    c.spawn_client(&["--window", "a=ff0000"]);
    c.wait_for_windows_shown(&["a"]);
    c.settle();
    let id = c.window_id("a");
    c.state.frame_log.as_mut().unwrap().clear();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        let index = wm.window_index("a").unwrap();
        let node = wm.node(index, qh);
        node.set_motion_timed(Property::Position, 1000, 0.0, 0.0, 1.0, 1.0);
        node.set_position(60, 560);
    }));
    c.wm(wm).request_update();
    c.run_until("the spring to settle", |c| {
        c.window_geometry("a").loc == (60, 560).into() && c.state.frame_is_current()
    });
    let log = c.state.frame_log.clone().unwrap();
    // When each output's frame timer was due: its own pacing, whatever the
    // machine's load did to when the frame was drawn.
    let dues = |name: &str| -> Vec<std::time::Instant> {
        log.iter()
            .filter(|f| f.output == name)
            .filter_map(|f| f.due)
            .collect()
    };
    let ys = |name: &str| -> Vec<(Duration, f64)> {
        log.iter()
            .filter(|f| f.output == name)
            .filter_map(|f| {
                f.nodes
                    .iter()
                    .find(|n| n.id == id)
                    .map(|n| (f.time, n.rect[1]))
            })
            .collect()
    };
    let slow = ys("HEADLESS-1");
    let fast = ys("HEADLESS-2");
    assert!(
        slow.len() > 10 && fast.len() > 10,
        "{} {}",
        slow.len(),
        fast.len()
    );
    // Each output's frames are paced by its own refresh: the 60 Hz one
    // never faster than every 16.7 ms, the 144 Hz one faster than that
    // (on a GPU about 2.4 times as many frames; lavapipe under load may
    // not keep up with every 144 Hz slot).
    let intervals = |dues: &[std::time::Instant]| -> Vec<f64> {
        dues.windows(2)
            .map(|w| (w[1] - w[0]).as_secs_f64() * 1000.0)
            .collect()
    };
    let slow_min = intervals(&dues("HEADLESS-1"))
        .into_iter()
        .fold(f64::MAX, f64::min);
    let fast_min = intervals(&dues("HEADLESS-2"))
        .into_iter()
        .fold(f64::MAX, f64::min);
    assert!(
        slow_min > 16.6,
        "the 60 Hz output's frames were due {slow_min} ms apart"
    );
    assert!(
        (6.9..16.0).contains(&fast_min),
        "the 144 Hz output's frames were due at best {fast_min} ms apart"
    );
    if !crate::harness::software_gpu() {
        let ratio = fast.len() as f64 / slow.len() as f64;
        assert!(
            ratio > 1.7,
            "144 Hz drew {} frames, 60 Hz {}",
            fast.len(),
            slow.len()
        );
    }
    for frames in [&slow, &fast] {
        assert!(
            frames
                .windows(2)
                .all(|w| w[0].0 < w[1].0 && w[0].1 <= w[1].1)
        );
    }
    let mut all: Vec<(Duration, f64)> = slow.iter().chain(&fast).copied().collect();
    all.sort_by_key(|(t, _)| *t);
    assert!(
        all.windows(2).all(|w| w[0].1 <= w[1].1),
        "the outputs' frames do not lie on one curve"
    );
}

/// Targets and timed durations (ms) for windows `a` and `b`, set by the
/// test, applied by the window manager's policy at each update.
type Moves = Rc<Cell<[((i32, i32), u32); 2]>>;

/// A window manager that puts `a` and `b` (40x40) where `moves` says, with
/// a linear timed motion of the given duration.
fn mover_wm(c: &mut Compositor, moves: &Moves) -> usize {
    let wm = c.connect_wm();
    let moves = Rc::clone(moves);
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        for (i, app_id) in ["a", "b"].iter().enumerate() {
            let Some(index) = wm.window_index(app_id) else {
                continue;
            };
            let fresh = wm.windows[index].node.is_none();
            let node = wm.node(index, qh);
            let ((x, y), ms) = moves.get()[i];
            if fresh {
                wm.propose(index, 40, 40);
            } else {
                node.set_motion_timed(Property::Position, ms, 0.0, 0.0, 1.0, 1.0);
            }
            node.set_position(x, y);
        }
    }));
    wm
}

/// Waits until `app_id` has arrived at `x` and nothing moves.
fn wait_arrived(c: &mut Compositor, app_id: &str, x: i32) {
    c.run_until(&format!("{app_id} to arrive at {x}"), |c| {
        c.window_geometry(app_id).loc.x == x && !c.state.scene.is_moving()
    });
}

/// A motion one output shows is not ended as unseen by another output's
/// frames, however many of them come between two of its own: a window
/// moving on a 10 Hz output next to a 1000 Hz one that shows nothing of it
/// moves to its end, frame by frame. (One count of unseen frames for every
/// output ended it after the first frame: a hundred unchanged frames of the
/// fast output came between two of the slow one's.)
#[test]
fn another_outputs_frames_do_not_end_a_motion_shown_here() {
    let mut c = Compositor::start_with("outputs-unseen-rates", |o| {
        o.outputs = specs("320x240:hz=10,320x240:hz=1000");
    });
    c.state.renderer.verify_damage = false;
    let moves: Moves = Rc::new(Cell::new([((0, 100), 0), ((400, 100), 0)]));
    let wm = mover_wm(&mut c, &moves);
    c.spawn_client(&["--window", "a=ff0000"]);
    c.wait_for_windows_shown(&["a"]);
    c.settle();
    let one = c.state.scene.output_named("HEADLESS-1").unwrap().clone();
    let frames = c.state.backend.frames_submitted(&one);
    let unchanged = c.state.stats.unchanged;
    moves.set([((270, 100), 1500), ((400, 100), 0)]);
    c.wm(wm).request_update();
    wait_arrived(&mut c, "a", 270);
    let drawn = c.state.backend.frames_submitted(&one) - frames;
    eprintln!(
        "{drawn} frames on the 10 Hz output, {} unchanged frames in all",
        c.state.stats.unchanged - unchanged
    );
    assert_eq!(
        c.state.stats.motions_ended_unseen, 0,
        "the motion was ended as unseen"
    );
    assert!(drawn >= 10, "the 10 Hz output drew {drawn} frames of it");
}

/// An output that stops presenting (powered off, as DPMS does; unplugged)
/// in the middle of a motion on another output does not end that motion,
/// and has no say about a motion only it would show: that one ends as
/// unseen once the outputs that present have shown nothing of it, long
/// before it would arrive. The same rule as on DRM with one monitor off or
/// unplugged mid-animation (`docs/drm.md`).
#[test]
fn a_motion_goes_on_when_another_output_stops_presenting() {
    let mut c = Compositor::start_with("outputs-unseen-off", |o| {
        o.outputs = specs("320x240,320x240");
    });
    c.state.renderer.verify_damage = false;
    let moves: Moves = Rc::new(Cell::new([((0, 100), 0), ((400, 100), 0)]));
    let wm = mover_wm(&mut c, &moves);
    c.spawn_client(&["--window", "a=ff0000", "--window", "b=0000ff"]);
    c.wait_for_windows_shown(&["a", "b"]);
    c.settle();
    let one = c.state.scene.output_named("HEADLESS-1").unwrap().clone();
    let two = c.state.scene.output_named("HEADLESS-2").unwrap().clone();

    // HEADLESS-2 powered off while `a` moves on HEADLESS-1.
    let frames = c.state.backend.frames_submitted(&one);
    moves.set([((270, 100), 1000), ((400, 100), 0)]);
    c.wm(wm).request_update();
    c.run_for(Duration::from_millis(200));
    assert!(c.state.scene.is_moving());
    c.state.headless_set_power("HEADLESS-2", false).unwrap();
    let off_frames = c.state.backend.frames_submitted(&two);
    wait_arrived(&mut c, "a", 270);
    let drawn = c.state.backend.frames_submitted(&one) - frames;
    assert_eq!(
        c.state.stats.motions_ended_unseen, 0,
        "the motion was ended as unseen"
    );
    assert!(
        drawn >= 15,
        "HEADLESS-1 drew {drawn} frames of a 1 s motion"
    );
    assert_eq!(
        c.state.backend.frames_submitted(&two),
        off_frames,
        "a powered-off output drew"
    );
    assert!(c.state.backend.output_presents(&one));
    assert!(!c.state.backend.output_presents(&two));

    // A motion only the powered-off output would show ends unseen.
    let started = Instant::now();
    moves.set([((270, 100), 0), ((500, 100), 5000)]);
    c.wm(wm).request_update();
    wait_arrived(&mut c, "b", 500);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "a motion no output shows ran for {:?}",
        started.elapsed()
    );
    assert_eq!(c.state.stats.motions_ended_unseen, 1);

    // Back on: it draws again, in full.
    c.state.headless_set_power("HEADLESS-2", true).unwrap();
    c.settle();
    assert!(c.state.backend.frames_submitted(&two) > off_frames);
    let frame = c.output_frame("HEADLESS-2");
    assert_pixel(&frame, 180 + 20, 120, BLUE, 2);

    // HEADLESS-2 unplugged while `a` moves on HEADLESS-1.
    let frames = c.state.backend.frames_submitted(&one);
    moves.set([((0, 100), 1000), ((500, 100), 0)]);
    c.wm(wm).request_update();
    c.run_for(Duration::from_millis(200));
    assert!(c.state.scene.is_moving());
    c.state.headless_remove_output("HEADLESS-2").unwrap();
    wait_arrived(&mut c, "a", 0);
    let drawn = c.state.backend.frames_submitted(&one) - frames;
    assert_eq!(
        c.state.stats.motions_ended_unseen, 1,
        "the motion was ended as unseen"
    );
    assert!(
        drawn >= 15,
        "HEADLESS-1 drew {drawn} frames of a 1 s motion"
    );
}

/// `[[output]]` settings apply live: position, transform, scale, mode and
/// enabled; outputs without a position are placed after the others again.
#[test]
fn output_settings_apply_live() {
    let dir = std::env::temp_dir().join(format!("limen-outputs-config-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |text: &str| {
        let tmp = dir.join(".limen.toml.tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, dir.join("limen.toml")).unwrap();
    };
    write(
        r#"
        [[output]]
        name = "HEADLESS-2"
        position = { x = -1280, y = 100 }
        transform = "90"
        "#,
    );
    let mut c = Compositor::start_with("outputs-config", |o| {
        o.outputs = specs("1280x720,1280x720,640x480");
        o.clients.config.dir = Some(dir.clone());
    });
    c.settle();
    assert_eq!(area(&c, "HEADLESS-2"), (-1280, 100, 720, 1280));
    assert_eq!(area(&c, "HEADLESS-1"), (-560, 100, 1280, 720));
    assert_eq!(area(&c, "HEADLESS-3"), (720, 100, 640, 480));

    write(
        r#"
        [[output]]
        name = "HEADLESS-2"
        enabled = false
        [[output]]
        name = "HEADLESS-3"
        mode = "800x600"
        scale = 2.0
        "#,
    );
    c.run_until("HEADLESS-2 disabled", |c| {
        c.state.scene.outputs().len() == 2
    });
    c.run_until("the new mode", |c| {
        c.state
            .scene
            .output_named("HEADLESS-3")
            .and_then(|o| o.current_mode())
            .is_some_and(|m| m.size == (800, 600).into())
    });
    assert_eq!(area(&c, "HEADLESS-1"), (0, 0, 1280, 720));
    assert_eq!(area(&c, "HEADLESS-3"), (1280, 0, 400, 300));
    c.settle();
    assert_eq!(c.output_frame("HEADLESS-3").width, 800);

    write("");
    c.run_until("HEADLESS-2 back", |c| c.state.scene.outputs().len() == 3);
    assert_eq!(area(&c, "HEADLESS-2"), (1280, 0, 1280, 720));
    assert_eq!(area(&c, "HEADLESS-3"), (2560, 0, 640, 480));
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The primary output: the one `limen.toml` marks with `[[output]] primary
/// = true`, else the one at the layout's origin (so swapping two outputs'
/// positions swaps it), else the first. The window manager hears it with
/// `limen_output_v1.primary`, the debug state says it, and changing it
/// moves no window; a layer surface that names no output goes to it.
#[test]
fn the_primary_output_is_chosen_and_moves_nothing() {
    let dir = std::env::temp_dir().join(format!("limen-outputs-primary-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let write = |text: &str| {
        let tmp = dir.join(".limen.toml.tmp");
        std::fs::write(&tmp, text).unwrap();
        std::fs::rename(&tmp, dir.join("limen.toml")).unwrap();
    };
    write("version = 1\n");
    let mut c = Compositor::start_with("outputs-primary", |o| {
        o.outputs = specs("1280x720,1920x1080");
        o.clients.config.dir = Some(dir.clone());
    });
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("red", qh, (1400, 100, 300, 200));
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows(&["red"]);
    let primary = |c: &Compositor| c.state.scene.primary_output().map(|o| o.name());
    let wm_primary = |c: &mut Compositor| {
        c.wm(wm)
            .state
            .outputs
            .iter()
            .filter(|o| o.primary == Some(1))
            .map(|o| o.name.clone().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(primary(&c).as_deref(), Some("HEADLESS-1"));
    assert_eq!(wm_primary(&mut c), ["HEADLESS-1"]);

    // Marked in the settings: HEADLESS-2, live; the window stays.
    write("version = 1\n[[output]]\nname = \"HEADLESS-2\"\nprimary = true\n");
    c.run_until("HEADLESS-2 primary", |c| {
        c.state.scene.primary_output().map(|o| o.name()).as_deref() == Some("HEADLESS-2")
    });
    c.wm(wm).request_update();
    c.run_until("the window manager told", |c| {
        wm_primary(c) == ["HEADLESS-2"]
    });
    assert_eq!(c.window_geometry("red").loc, (1400, 100).into());
    let state = c.state.debug_state();
    assert_eq!(state["outputs"][1]["primary"], true);
    assert_eq!(state["outputs"][0]["primary"], false);
    // A layer surface that names no output goes to the primary one.
    c.spawn_client(&[
        "--layer",
        "panel=00ff00",
        "--layer-anchor",
        "top",
        "--layer-size",
        "100x30",
    ]);
    c.run_until("the layer surface", |c| {
        c.state.scene.layers().next().is_some()
    });
    assert_eq!(
        c.state.scene.layers().next().unwrap().output.name(),
        "HEADLESS-2"
    );

    // Unmarked, positions swapped: the output at the origin is primary.
    write(
        "version = 1\n[[output]]\nname = \"HEADLESS-1\"\nposition = { x = 1920, y = 0 }\n\
         [[output]]\nname = \"HEADLESS-2\"\nposition = { x = 0, y = 0 }\n",
    );
    c.run_until("HEADLESS-1 moved right", |c| {
        area(c, "HEADLESS-1").0 == 1920
    });
    assert_eq!(primary(&c).as_deref(), Some("HEADLESS-2"));
    write("version = 1\n");
    c.run_until("HEADLESS-1 back at the origin", |c| {
        area(c, "HEADLESS-1").0 == 0
    });
    assert_eq!(primary(&c).as_deref(), Some("HEADLESS-1"));
    c.wm(wm).request_update();
    c.run_until("the window manager told", |c| {
        wm_primary(c) == ["HEADLESS-1"]
    });
    assert_eq!(c.window_geometry("red").loc, (1400, 100).into());

    // Two primaries: an error, the last good settings stay.
    write(
        "version = 1\n[[output]]\nname = \"HEADLESS-1\"\nprimary = true\n\
         [[output]]\nname = \"HEADLESS-2\"\nprimary = true\nscale = 2.0\n",
    );
    c.run_for(Duration::from_millis(400));
    assert_eq!(primary(&c).as_deref(), Some("HEADLESS-1"));
    assert_eq!(area(&c, "HEADLESS-2").2, 1920, "the file was not applied");
    drop(c);
    let _ = std::fs::remove_dir_all(&dir);
}

/// What the test window manager does for the confinement test, set by the
/// test between updates.
#[derive(Default, Clone, Copy, PartialEq)]
enum ConfineStep {
    #[default]
    Place,
    /// Move red (confined) to x with the spring.
    Move(i32),
    /// Put red into a group confined to the first output, the group in
    /// direct mode at this offset.
    Group(f64),
}

/// A node confined to its output (`limen_node_v1.set_output`) is cut at
/// the output's edge in every frame of a spring across the seam, drawn on
/// no other output, hit only on its own, and a group confined to the output
/// confines its members in direct mode too; cut away entirely, the window
/// counts as hidden for frame callbacks.
#[test]
fn a_node_confined_to_its_output_is_cut_at_the_seam() {
    use std::{cell::Cell, rc::Rc};
    let mut c = Compositor::start_with("outputs-confine", |o| {
        o.outputs = specs("640x360,640x360");
        o.manual_clock = true;
        o.record_frames = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    let step = Rc::new(Cell::new(ConfineStep::Place));
    let policy_step = step.clone();
    let group: Rc<
        std::cell::RefCell<
            Option<limen_protocols::window_management::client::limen_node_v1::LimenNodeV1>,
        >,
    > = Default::default();
    let policy_group = group.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let (Some(red), Some(blue)) = (wm.window_index("red"), wm.window_index("blue")) else {
            return;
        };
        let first = wm
            .outputs
            .iter()
            .find(|o| o.name.as_deref() == Some("HEADLESS-1"))
            .map(|o| o.object.clone());
        match policy_step.get() {
            ConfineStep::Place => {
                wm.place("blue", qh, (640, 0, 640, 360));
                wm.place("red", qh, (100, 80, 400, 200));
                let node = wm.node(red, qh);
                node.set_output(
                    first.as_ref(),
                    limen_protocols::window_management::client::limen_node_v1::ConfineArea::Output,
                );
                node.place_top();
                let _ = blue;
            }
            ConfineStep::Move(x) => {
                let node = wm.node(red, qh);
                node.set_motion_spring(Property::Position, 300.0, 1.0);
                node.set_position(x, 80);
            }
            ConfineStep::Group(dx) => {
                let mut group = policy_group.borrow_mut();
                if group.is_none() {
                    let g = wm.manager().get_group(qh, crate::support::wm::Tag);
                    g.set_output(first.as_ref(), limen_protocols::window_management::client::limen_node_v1::ConfineArea::Output);
                    g.begin_direct();
                    let node = wm.node(red, qh);
                    // Only the group confines it now.
                    node.set_output(None, limen_protocols::window_management::client::limen_node_v1::ConfineArea::Output);
                    node.set_motion_instant(Property::Position);
                    node.set_position(100, 80);
                    node.set_group(Some(&g));
                    *group = Some(g);
                }
                group.as_ref().unwrap().set_direct_position(dx, 0.0);
            }
        }
    }));
    c.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    c.wait_for_windows_shown(&["red", "blue"]);
    c.settle();
    let red_id = c.window_id("red");
    let blue_id = c.window_id("blue");

    // Checks one frame: the second output shows no red; the first is red
    // up to its edge where red reaches past it.
    let check = |c: &Compositor, what: &str| {
        let second = c.output_frame("HEADLESS-2");
        for y in (0..360).step_by(7) {
            for x in (0..640).step_by(7) {
                let p = second.pixel(x, y);
                assert!(
                    !(p[0] > 200 && p[2] < 60),
                    "{what}: red on the second output at {x},{y}: {p:?}"
                );
            }
        }
        let rect = c
            .state
            .frame_log
            .as_ref()
            .unwrap()
            .iter()
            .rev()
            .find(|f| f.output == "HEADLESS-1")
            .and_then(|f| f.nodes.iter().find(|n| n.id == red_id).map(|n| n.rect));
        if let Some([x, _, w, _]) = rect
            && x < 600.0
            && x + w > 645.0
        {
            assert_pixel(&c.output_frame("HEADLESS-1"), 639, 150, RED, 1);
        }
    };
    check(&c, "at rest");

    // A spring across the seam, frame by frame.
    let run = |c: &mut Compositor, s: ConfineStep, what: &str| {
        step.set(s);
        let updates = c.wm(wm).state.updates;
        c.wm(wm).request_update();
        c.run_until("the update", |c| {
            c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
        });
        for _ in 0..24 {
            c.step(Duration::from_millis(16));
            check(c, what);
        }
    };
    run(&mut c, ConfineStep::Move(560), "spring");
    let x = c.window_geometry("red").loc.x;
    assert!(x > 500, "red moved: {x}");
    // Hit testing past the seam goes to blue, inside to red.
    assert_eq!(
        c.state
            .scene
            .surface_under((700.0, 150.0).into())
            .map(|(s, _)| s.owner),
        Some(limen::scene::Owner::Window(blue_id))
    );
    assert_eq!(
        c.state
            .scene
            .surface_under((600.0, 150.0).into())
            .map(|(s, _)| s.owner),
        Some(limen::scene::Owner::Window(red_id))
    );

    // Entirely past the seam: drawn nowhere, hidden for frame callbacks.
    run(&mut c, ConfineStep::Move(700), "spring out");
    let occluded = limen::scene::occlusion::occluded_windows(&c.state.scene.visible_surfaces());
    assert!(occluded.contains(&red_id));

    // A confined group in direct mode, scrolled across the seam.
    for dx in [0.0, 200.0, 380.0, 500.0] {
        run(&mut c, ConfineStep::Group(dx), "group");
    }
    assert_eq!(c.window_geometry("red").loc.x, 600);
    assert_eq!(
        c.state
            .scene
            .surface_under((700.0, 150.0).into())
            .map(|(s, _)| s.owner),
        Some(limen::scene::Owner::Window(blue_id))
    );
}
