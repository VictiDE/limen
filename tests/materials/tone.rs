//! The backdrop's tone (`limen_materials_v1` version 3): saturation and
//! vibrance (`set_saturation`), and the luminance range (`set_luminance_range`),
//! measured on the pixels limen draws.
//!
//! The scene, 900x400: the stub's `stripes` pattern (stripes over the top
//! half, red, green, blue and yellow blocks 225 px wide over the bottom
//! half), with a white window over the top left (0..450), a black one next
//! to it (450..700) and a muted brown one (#8a7a70) over the top right
//! (700..900). One transparent window over everything carries the regions,
//! so region coordinates are output coordinates; a second one above it
//! carries glass over glass.

use limen::render::{
    capture::RgbaImage,
    color::{linear_to_srgb, srgb_to_linear},
    memory::AllocClass,
};

use crate::{SceneWindow, glass_scene, harness::Compositor, linear, mean, rect};

const SIZE: (u32, u32) = (900, 400);

/// White text reads at 4.5:1 over this: (1 + 0.05) / (0.183 + 0.05).
const CEILING: f32 = 0.183;
/// Over the white window: the ceiling.
const DIMMED: &str = "rect=20,20,180,160;blur=8;luminance=0,0.183";
/// Over the black window: a floor.
const LIFTED: &str = "rect=470,20,180,160;blur=8;luminance=0.1,1";
/// Over the muted window: vibrance.
const VIBRANT: &str = "rect=720,20,160,160;blur=4;saturation=1,1";
/// Over the red block: no saturation.
const GREY: &str = "rect=20,230,180,140;blur=4;saturation=0";
/// Over the green block: vibrance, which a saturated colour does not take.
const GREEN: &str = "rect=245,230,180,140;blur=4;saturation=1,1";
/// Over the blue block: the ceiling, on a dark colour.
const BLUE: &str = "rect=470,230,180,140;blur=4;luminance=0,0.183";
/// Over the yellow block: a low ceiling, which keeps the hue.
const YELLOW: &str = "rect=700,230,180,140;blur=4;luminance=0,0.05";
/// Glass over glass: over the right part of DIMMED and the white beyond it.
const UPPER: &str = "rect=140,40,280,120;blur=4;luminance=0,0.5";

fn window<'a>(app_id: &'a str, colour: &'a str, x: i32, w: i32) -> SceneWindow<'a> {
    SceneWindow {
        app_id,
        colour,
        args: Vec::new(),
        geometry: rect(x, 0, w, 200),
        regions: 0,
    }
}

fn tone_scene(name: &str, configure: impl FnOnce(&mut limen::Options)) -> Compositor {
    let all = rect(0, 0, SIZE.0 as i32, SIZE.1 as i32);
    glass_scene(
        name,
        SIZE,
        configure,
        &[
            SceneWindow::backdrop("stripes", SIZE),
            window("white", "ffffff", 0, 450),
            window("black", "000000", 450, 250),
            window("muted", "8a7a70", 700, 200),
            SceneWindow::glass(
                "glass",
                all,
                &[DIMMED, LIFTED, VIBRANT, GREY, GREEN, BLUE, YELLOW],
            ),
            SceneWindow::glass("upper", all, &[UPPER]),
        ],
    )
}

fn luminance(frame: &RgbaImage, x: u32, y: u32) -> f32 {
    let [r, g, b] = linear(frame, x, y);
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

/// The highest luminance an 8-bit pixel may have for a limit of `limit`:
/// two and a half steps of the encoding above it (the dither, under one
/// step, and the output's encoding, which other picture tests allow two).
fn above(limit: f32) -> f32 {
    srgb_to_linear((linear_to_srgb(limit) + 2.5 / 255.0).min(1.0))
}

/// The lowest, likewise.
fn below(limit: f32) -> f32 {
    srgb_to_linear((linear_to_srgb(limit) - 2.5 / 255.0).max(0.0))
}

/// The ceiling's curve, as the protocol gives it, for a backdrop of
/// luminance `y`.
fn under_ceiling(y: f32, ceiling: f32) -> f32 {
    let l = linear_to_srgb(y.min(1.0));
    let c = linear_to_srgb(ceiling);
    let k = 1.0 / (c * c * c) - 1.0;
    srgb_to_linear(l / (1.0 + k * l * l * l).cbrt())
}

/// Every pixel of `area` (x0, y0, x1, y1, inclusive start, exclusive end).
fn pixels(area: (u32, u32, u32, u32)) -> impl Iterator<Item = (u32, u32)> {
    let (x0, y0, x1, y1) = area;
    (y0..y1).flat_map(move |y| (x0..x1).map(move |x| (x, y)))
}

/// Light text over a white window under a glass with a ceiling and no
/// tint: every pixel of the glass, edge to edge, is at most the ceiling,
/// and away from the edges the white comes to exactly the ceiling.
/// Glass over glass: a region above it sees it dimmed and stays under it;
/// over plain white it keeps its own, higher, ceiling.
#[test]
fn a_ceiling_holds_over_a_white_window() {
    let compositor = tone_scene("tone-ceiling", |_| {});
    let frame = compositor.frame();
    compositor.save(&frame, "frame");

    // DIMMED, all of it but the antialiased edge pixel, left of UPPER.
    let limit = above(CEILING);
    for (x, y) in pixels((21, 21, 139, 179)) {
        let l = luminance(&frame, x, y);
        assert!(
            l <= limit,
            "({x}, {y}): luminance {l} over the ceiling {CEILING}"
        );
    }
    let [r, g, b] = mean(&frame, rect(44, 44, 90, 112));
    let m = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    assert!(
        (m - CEILING).abs() < 0.004,
        "white under the ceiling is {m}, not {CEILING}"
    );
    // White text on it: at least 4.5:1.
    let contrast = 1.05 / (m + 0.05);
    assert!(contrast >= 4.45, "contrast {contrast}");

    // UPPER over DIMMED (x 140..200): under DIMMED's ceiling, and further
    // dimmed by its own (0.183 under a ceiling of 0.5 is about 0.166).
    for (x, y) in pixels((146, 46, 188, 154)) {
        let l = luminance(&frame, x, y);
        assert!(l <= limit, "glass on glass at ({x}, {y}): {l}");
    }
    let [r, g, b] = mean(&frame, rect(150, 60, 30, 80));
    let m = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let expected = under_ceiling(CEILING, 0.5);
    assert!(
        (m - expected).abs() < 0.006,
        "glass on glass: {m}, expected {expected}"
    );
    // UPPER over plain white: its own ceiling.
    let [r, g, b] = mean(&frame, rect(250, 60, 150, 80));
    let m = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    assert!((m - 0.5).abs() < 0.01, "UPPER over white: {m}");
    for (x, y) in pixels((212, 41, 419, 159)) {
        assert!(luminance(&frame, x, y) <= above(0.5));
    }

    // Outside every region the white window is white.
    assert_eq!(&frame.pixel(10, 10)[..3], &[255, 255, 255]);
    assert_eq!(&frame.pixel(430, 190)[..3], &[255, 255, 255]);
}

/// The ceiling leaves dark colours nearly as they were, keeps their hue,
/// and brings a bright colour down without turning it grey.
#[test]
fn a_ceiling_keeps_dark_colours_and_hues() {
    let compositor = tone_scene("tone-hues", |_| {});
    let frame = compositor.frame();

    // Blue (Y 0.0722) under 0.183: the curve's own value, still pure blue.
    let [r, g, b] = mean(&frame, rect(500, 260, 120, 80));
    let expected = under_ceiling(0.0722, CEILING);
    assert!(
        (b * 0.0722 - expected).abs() < 0.004 && r < 0.002 && g < 0.002,
        "blue under the ceiling: {:?}, expected luminance {expected}",
        [r, g, b]
    );
    assert!(
        expected > 0.8 * 0.0722,
        "the curve dims a dark colour by {expected}"
    );

    // Yellow (Y 0.93) under 0.05: dimmed to the ceiling, still yellow.
    let [r, g, b] = mean(&frame, rect(730, 260, 120, 80));
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    assert!((y - 0.05).abs() < 0.003, "yellow under 0.05: {y}");
    assert!(
        (r - g).abs() < 0.01 * r.max(g) + 0.002 && b < 0.002,
        "{:?}",
        [r, g, b]
    );
}

/// A floor lifts black to the floor with white light, and nothing below.
#[test]
fn a_floor_lifts_black() {
    let compositor = tone_scene("tone-floor", |_| {});
    let frame = compositor.frame();
    let limit = below(0.1);
    for (x, y) in pixels((494, 44, 626, 156)) {
        let l = luminance(&frame, x, y);
        assert!(l >= limit, "({x}, {y}): {l} under the floor 0.1");
    }
    let [r, g, b] = mean(&frame, rect(500, 50, 120, 100));
    for c in [r, g, b] {
        assert!(
            (c - 0.1).abs() < 0.004,
            "black over a floor of 0.1: {:?}",
            [r, g, b]
        );
    }
}

/// Saturation 0 turns red into the grey of its own luminance (0.2126).
/// Vibrance lifts a muted colour, keeping its luminance, and leaves a fully
/// saturated one as it was.
#[test]
fn saturation_and_vibrance() {
    let compositor = tone_scene("tone-saturation", |_| {});
    let frame = compositor.frame();

    for (x, y) in pixels((40, 250, 180, 350)) {
        let p = frame.pixel(x, y);
        let (lo, hi) = (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
        assert!(hi - lo <= 1, "({x}, {y}) is not grey: {p:?}");
    }
    let [r, g, b] = mean(&frame, rect(40, 250, 140, 100));
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    assert!((y - 0.2126).abs() < 0.003, "grey of red: {y}");

    // The muted window: #8a7a70, chroma 26 of 255 in the encoding.
    let p = frame.pixel(800, 100);
    let chroma = i32::from(p[0]) - i32::from(p[2]);
    assert!(chroma > 40, "vibrance left the muted colour at {p:?}");
    let [r, g, b] = mean(&frame, rect(740, 40, 120, 120));
    let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
    let muted = 0.2126 * srgb_to_linear(138.0 / 255.0)
        + 0.7152 * srgb_to_linear(122.0 / 255.0)
        + 0.0722 * srgb_to_linear(112.0 / 255.0);
    assert!(
        (y - muted).abs() < 0.004,
        "vibrance changed the luminance: {y}, was {muted}"
    );

    // Pure green, chroma 1: as it was.
    for (x, y) in pixels((265, 250, 405, 350)) {
        let p = frame.pixel(x, y);
        assert!(p[0] <= 1 && p[1] >= 254 && p[2] <= 1, "({x}, {y}): {p:?}");
    }
}

/// High contrast overrides the tone: every region is the opaque fill.
#[test]
fn high_contrast_overrides_the_tone() {
    let compositor = tone_scene("tone-contrast", |o| o.high_contrast = true);
    let frame = compositor.frame();
    for (x, y) in [(100, 100), (560, 100), (800, 100), (100, 300), (560, 300)] {
        assert_eq!(&frame.pixel(x, y)[..3], &[0x20, 0x20, 0x20], "({x}, {y})");
    }
}

/// A glass whose tone is given at its defaults (saturation 1, vibrance 0,
/// floor 0, ceiling 1) is drawn bit for bit as one that never said it,
/// which is the glass of version 2: blur, refraction, frost, tint and rim
/// light all as before.
#[test]
fn the_default_tone_changes_nothing() {
    const LOOK: &str = "rect=40,40,300,200;radius=20;blur=6;refraction=10,24;frost=0.3;\
                        tint=3050a0,0.2;rim=0.8,2";
    let frame_of = |name: &str, spec: &str| {
        let compositor = glass_scene(
            name,
            SIZE,
            |_| {},
            &[
                SceneWindow::backdrop("stripes", SIZE),
                SceneWindow::glass("glass", rect(0, 0, SIZE.0 as i32, SIZE.1 as i32), &[spec]),
            ],
        );
        compositor.frame()
    };
    let before = frame_of("tone-none", LOOK);
    let explicit = frame_of(
        "tone-explicit",
        &format!("{LOOK};saturation=1,0;luminance=0,1"),
    );
    assert_eq!(before.width, explicit.width);
    let differing = before
        .pixels
        .iter()
        .zip(&explicit.pixels)
        .filter(|(a, b)| a != b)
        .count();
    assert_eq!(differing, 0, "{differing} bytes differ");
}

/// Lean (the card has no memory for the blur): the glass is its tint over
/// the sharp backdrop, and a ceiling still holds, as a hard limit.
#[test]
fn a_ceiling_holds_on_lean_glass() {
    let mut compositor = glass_scene(
        "tone-lean",
        SIZE,
        |_| {},
        &[
            SceneWindow::backdrop("stripes", SIZE),
            window("white", "ffffff", 0, 450),
            SceneWindow::glass(
                "glass",
                rect(0, 0, SIZE.0 as i32, SIZE.1 as i32),
                &[DIMMED, "rect=240,20,180,160;blur=8"],
            ),
        ],
    );
    compositor
        .state
        .renderer
        .memory
        .fail_next(AllocClass::Blur, 1);
    compositor.state.backend.forget_frames();
    compositor.state.mark_changed();
    compositor.settle();
    assert!(compositor.state.renderer.memory.lean());
    let frame = compositor.frame();
    assert!(compositor.state.renderer.material_stats().lean_regions >= 1);
    let l = luminance(&frame, 100, 100);
    assert!(
        (l - CEILING).abs() < 0.005,
        "lean glass with a ceiling: {l}"
    );
    // Without one, white stays white.
    assert_eq!(&frame.pixel(330, 100)[..3], &[255, 255, 255]);
    compositor.state.renderer.memory.end_lean_for_test();
}
