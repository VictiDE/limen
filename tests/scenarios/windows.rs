//! Windows without a window manager, placed by `--fallback-placement`:
//! placement, pictures, blending, subsurfaces, popups.

use limen::{
    render::color::{linear_to_srgb, srgb_to_linear},
    scene::placement,
    state::DEFAULT_BACKGROUND,
};
use smithay::utils::{Logical, Rectangle};

use crate::{
    harness::{Compositor, assert_pixel},
    reference::{Tolerance, check_reference},
};

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];
const GREEN: [u8; 3] = [0, 255, 0];
const YELLOW: [u8; 3] = [255, 255, 0];

fn centre(r: Rectangle<i32, Logical>) -> (u32, u32) {
    (
        (r.loc.x + r.size.w / 2) as u32,
        (r.loc.y + r.size.h / 2) as u32,
    )
}

/// Two windows split the output into two columns; the picture shows them
/// where the scene says they are.
#[test]
fn two_windows_side_by_side() {
    let mut compositor = Compositor::start_fallback("two-windows");
    let client = compositor.spawn_client(&["--window", "red=ff0000", "--window", "blue=0000ff"]);
    compositor.wait_for_windows(&["red", "blue"]);

    let output = Rectangle::new((0, 0).into(), (1280, 720).into());
    let columns = placement::columns(output, 2);
    let red = compositor.window_geometry("red");
    let blue = compositor.window_geometry("blue");
    assert_eq!(red, columns[0]);
    assert_eq!(blue, columns[1]);

    let frame = compositor.frame();
    let path = compositor.save(&frame, "frame");
    eprintln!("frame saved to {}", path.display());

    let (x, y) = centre(red);
    assert_pixel(&frame, x, y, RED, 1);
    let (x, y) = centre(blue);
    assert_pixel(&frame, x, y, BLUE, 1);
    // Corners of the windows, just inside.
    assert_pixel(&frame, red.loc.x as u32, red.loc.y as u32, RED, 1);
    let (bx, by) = (blue.loc.x + blue.size.w - 1, blue.loc.y + blue.size.h - 1);
    assert_pixel(&frame, bx as u32, by as u32, BLUE, 1);
    // Background: the margin, and the gap between the columns.
    let bg = DEFAULT_BACKGROUND.to_array();
    assert_pixel(&frame, 8, 8, bg, 1);
    assert_pixel(
        &frame,
        ((red.loc.x + red.size.w + blue.loc.x) / 2) as u32,
        360,
        bg,
        1,
    );
    assert_pixel(&frame, 1279, 719, bg, 1);

    check_reference("two_windows", &frame, Tolerance::default());

    // Frame callbacks went out after the frame, and decorations are server-side.
    let client = compositor.client(client);
    wait_for_lines(client, &["frame red", "frame blue"]);
    assert!(
        client.has_line("decoration red server-side"),
        "{:?}",
        client.lines()
    );
}

/// Lines a client prints arrive asynchronously; give them a moment.
fn wait_for_lines(client: &mut crate::harness::ChildProcess, lines: &[&str]) {
    let deadline = std::time::Instant::now() + crate::harness::TIMEOUT;
    while !lines.iter().all(|l| client.has_line(l)) {
        assert!(
            std::time::Instant::now() < deadline,
            "client never printed {lines:?}: {:?}",
            client.lines()
        );
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

/// A translucent window is blended with the background in linear light.
#[test]
fn translucent_window_blends_in_linear_light() {
    let mut compositor = Compositor::start_fallback("translucent");
    // White at alpha 0x80, through an Argb8888 buffer.
    compositor.spawn_client(&["--window", "glass=80ffffff"]);
    compositor.wait_for_windows(&["glass"]);
    let frame = compositor.frame();
    compositor.save(&frame, "frame");

    let alpha = 128.0 / 255.0;
    let expected = DEFAULT_BACKGROUND.to_array().map(|bg| {
        let bg = srgb_to_linear(f32::from(bg) / 255.0);
        let out = alpha + bg * (1.0 - alpha);
        (linear_to_srgb(out) * 255.0).round() as u8
    });
    // What blending the encoded values would give; it must be far off, or
    // the test would not tell the two apart.
    let naive = DEFAULT_BACKGROUND
        .to_array()
        .map(|bg| (alpha * 255.0 + f32::from(bg) * (1.0 - alpha)).round() as u8);
    assert!(expected.iter().zip(naive).all(|(e, n)| e.abs_diff(n) > 20));

    let (x, y) = centre(compositor.window_geometry("glass"));
    assert_pixel(&frame, x, y, expected, 2);
}

/// A subsurface lands at its position plus its committed offset; a popup at
/// its positioner's place relative to the parent's window geometry.
#[test]
fn subsurface_and_popup() {
    let mut compositor = Compositor::start_fallback("subsurface-popup");
    let client = compositor.spawn_client(&[
        "--window",
        "main=ff0000",
        "--subsurface",
        "00ff00",
        "--subsurface-offset",
        "8,8",
        "--popup",
        "ffff00",
    ]);
    compositor.wait_for_windows(&["main"]);
    compositor.run_until("the popup", |c| {
        c.client(client).has_line("popup-configure 40 200 120 80")
    });
    compositor.run_until("popup buffer", |c| {
        c.state.scene.visible_surfaces().len() == 3 && c.state.frame_is_current()
    });
    let frame = compositor.frame();
    compositor.save(&frame, "frame");

    let window = compositor.window_geometry("main");
    let (wx, wy) = (window.loc.x as u32, window.loc.y as u32);
    // Subsurface: position (16, 16) + offset (8, 8), 64x64.
    assert_pixel(&frame, wx + 24, wy + 24, GREEN, 1);
    assert_pixel(&frame, wx + 24 + 63, wy + 24 + 63, GREEN, 1);
    assert_pixel(&frame, wx + 23, wy + 24, RED, 1);
    assert_pixel(&frame, wx + 24 + 64, wy + 24, RED, 1);
    // Popup: anchored at (40, 200) of the window geometry, 120x80.
    assert_pixel(&frame, wx + 40, wy + 200, YELLOW, 1);
    assert_pixel(&frame, wx + 40 + 119, wy + 200 + 79, YELLOW, 1);
    assert_pixel(&frame, wx + 40 + 120, wy + 200 + 40, RED, 1);
}

/// When a window closes, the placement gives its column to the others.
#[test]
fn closing_a_window_gives_its_column_back() {
    let mut compositor = Compositor::start_fallback("close");
    compositor.spawn_client(&["--window", "left=ff0000", "--window", "right=0000ff"]);
    compositor.wait_for_windows(&["left", "right"]);

    let right = compositor
        .state
        .scene
        .toplevels()
        .find(|n| n.app_id().as_deref() == Some("right"))
        .unwrap()
        .id;
    compositor.state.close_toplevel(right);
    compositor.run_until("the window to go", |c| {
        c.state.scene.toplevels().count() == 1
    });
    compositor.wait_for_windows(&["left"]);

    let left = compositor.window_geometry("left");
    let output = Rectangle::new((0, 0).into(), (1280, 720).into());
    assert_eq!(left, placement::columns(output, 1)[0]);
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    assert_pixel(&frame, 1000, 360, RED, 1);
}

/// A layer surface unmapped with a null buffer can be mapped again: its
/// next commit without a buffer is an initial commit, answered with a
/// configure, and the buffer it then attaches shows (the stub client's
/// `--layer-remap`). The unmapped surface reserves nothing meanwhile.
#[test]
fn a_layer_surface_maps_again_after_unmapping() {
    let mut c = Compositor::start_fallback("layer-remap");
    let client = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x32",
        "--layer-exclusive",
        "32",
        "--layer-remap",
        "0.3",
    ]);
    c.run_until("the bar mapped", |c| {
        c.client(client).has_line("layer-configure bar 1280 32")
            && c.state.scene.layers().any(|l| l.mapped)
    });
    c.settle();
    assert_eq!(
        c.state.scene.usable_area(),
        Rectangle::new((0, 32).into(), (1280, 688).into())
    );
    assert_pixel(&c.frame(), 640, 16, GREEN, 1);

    c.run_until("the bar unmapped by its client", |c| {
        c.client(client).has_line("layer-remap bar")
    });
    // The configure answering the new initial commit, then the buffer.
    c.run_until("the bar configured again and mapped", |c| {
        let configures = c
            .client(client)
            .lines()
            .iter()
            .filter(|l| l.as_str() == "layer-configure bar 1280 32")
            .count();
        configures == 2 && c.state.scene.layers().any(|l| l.mapped)
    });
    c.settle();
    assert_eq!(
        c.state.scene.usable_area(),
        Rectangle::new((0, 32).into(), (1280, 688).into())
    );
    assert_pixel(&c.frame(), 640, 16, GREEN, 1);
    let lines = c.client(client).lines();
    let unmapped = lines
        .iter()
        .position(|l| l == "layer-unmapped bar")
        .unwrap();
    let second = lines
        .iter()
        .rposition(|l| l == "layer-configure bar 1280 32")
        .unwrap();
    assert!(second > unmapped, "{lines:?}");
}
