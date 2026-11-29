//! Picture tests of the glass over a high-contrast test backdrop: black and
//! white stripes 8 px wide over the top half of a 1000x700 output, and red,
//! green, blue and yellow blocks 250 px wide over the bottom half.
//!
//! One transparent window covers the output and carries every region, so
//! region coordinates are output coordinates.

use std::time::Duration;

use limen::render::{capture::RgbaImage, color::linear_to_srgb};

use crate::{
    SceneWindow, glass_scene, glass_scene_with_client_args, grey,
    harness::Compositor,
    linear, mean, place, rect,
    reference::{Tolerance, check_reference},
    row_contrast,
};

pub(crate) const SIZE: (u32, u32) = (1000, 700);
/// The stripes cover y < 350.
const STRIPES_END: u32 = 350;

/// σ = 12 over the stripes.
const STRONG: &str = "rect=40,40,200,140;blur=12";
/// σ = 4 (a ladder step) over the stripes.
const LIGHT: &str = "rect=280,40,200,140;blur=4";
/// σ = 12 with 40 px corners.
const ROUNDED: &str = "rect=520,40,200,140;radius=40;blur=12";
/// Refraction only, over the stripes.
const LENS: &str = "rect=760,40,200,260;refraction=12,32";
/// Red tint over the green block (x 250..500, y >= 350).
const TINTED: &str = "rect=300,420,150,150;blur=8;tint=ff0000,0.5";
/// σ = 12 over the sharp edge between the green and the blue block.
const EDGE: &str = "rect=460,440,90,120;blur=12";

fn stripes_scene(name: &str, high_contrast: bool) -> Compositor {
    stripes_scene_with_client_args(name, high_contrast, &[])
}

/// The stripes scene, with `client_args` for the stub client (`--dmabuf`).
pub(crate) fn stripes_scene_with_client_args(
    name: &str,
    high_contrast: bool,
    client_args: &[&str],
) -> Compositor {
    glass_scene_with_client_args(
        name,
        SIZE,
        |o| o.high_contrast = high_contrast,
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass(
                "glass",
                rect(0, 0, SIZE.0 as i32, SIZE.1 as i32),
                &[STRONG, LIGHT, ROUNDED, LENS, TINTED, EDGE],
            ),
        ],
        client_args,
    )
}

/// The backdrop's colour at (x, y), as 8-bit sRGB.
fn stripes_at(x: u32, y: u32) -> [u8; 3] {
    if y < STRIPES_END {
        if x % 16 < 8 {
            [0, 0, 0]
        } else {
            [255, 255, 255]
        }
    } else {
        [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]][(x / 250).min(3) as usize]
    }
}

#[track_caller]
fn assert_untouched(frame: &RgbaImage, x: u32, y: u32) {
    let actual = frame.pixel(x, y);
    let expected = stripes_at(x, y);
    assert!(
        actual[..3]
            .iter()
            .zip(expected)
            .all(|(a, e)| a.abs_diff(e) <= 1),
        "pixel ({x}, {y}) is {:?}, the backdrop there is {expected:?}",
        &actual[..3]
    );
}

/// Peak-to-peak value (linear light) of stripes 8 px wide blurred by a
/// true Gaussian of `sigma`, worked out numerically.
fn gaussian_stripes_contrast(sigma: f64) -> f64 {
    let value = |x: f64| -> f64 {
        let radius = (sigma * 6.0).ceil() as i64;
        let (mut sum, mut weights) = (0.0, 0.0);
        // Integrate the Gaussian over each pixel of the pattern.
        for i in -radius * 8..=radius * 8 {
            let t = i as f64 / 8.0;
            let w = (-t * t / (2.0 * sigma * sigma)).exp();
            let p = (x + t).floor().rem_euclid(16.0);
            sum += w * if p < 8.0 { 0.0 } else { 1.0 };
            weights += w;
        }
        sum / weights
    };
    let values: Vec<f64> = (0..16).map(|x| value(x as f64 + 0.5)).collect();
    values.iter().copied().fold(f64::MIN, f64::max)
        - values.iter().copied().fold(f64::MAX, f64::min)
}

/// (a) Inside the region the stripes are blurred: the contrast falls by a
/// large factor, and the mean is the linear-light mean of black and white
/// (0.5), not the mean of the encoded values (0.5 encoded is 0.21 linear).
/// (b) Outside the regions the pixels are the backdrop's.
#[test]
fn blur_is_gaussian_in_linear_light() {
    let compositor = stripes_scene("glass-blur", false);
    let frame = compositor.frame();
    compositor.save(&frame, "frame");

    // Original contrast is 1.0 (black to white).
    let contrast = row_contrast(&frame, 110, 80, 200);
    assert!(contrast < 0.04, "σ 12 left a contrast of {contrast}");
    let m = mean(&frame, rect(80, 80, 120, 60));
    for c in m {
        assert!((c - 0.5).abs() < 0.01, "mean {m:?} is not 0.5 (linear)");
    }
    // The pixel value says the same: 0.5 linear is 188 in sRGB.
    let expected = (linear_to_srgb(0.5) * 255.0).round() as u8;
    let p = frame.pixel(140, 110);
    assert!(p[..3].iter().all(|c| c.abs_diff(expected) <= 2), "{p:?}");

    // σ 4 is one step of the ladder: its contrast matches a true Gaussian.
    let measured = f64::from(row_contrast(&frame, 110, 320, 440));
    let true_gaussian = gaussian_stripes_contrast(4.0);
    assert!(
        (measured - true_gaussian).abs() < 0.12 * true_gaussian,
        "σ 4: contrast {measured}, a true Gaussian gives {true_gaussian}"
    );

    // Outside every region: the backdrop, unchanged, right up to the edge.
    for (x, y) in [
        (20, 100),
        (38, 100),
        (241, 100),
        (260, 60),
        (500, 300),
        (990, 690),
        (10, 400),
    ] {
        assert_untouched(&frame, x, y);
    }
    // Just inside the edge the glass starts.
    assert!(row_contrast(&frame, 110, 41, 60) < 0.2);
}

/// (g) Two regions with different blur strengths differ measurably.
#[test]
fn regions_have_their_own_blur() {
    let compositor = stripes_scene("glass-strengths", false);
    let frame = compositor.frame();
    let strong = row_contrast(&frame, 110, 80, 200);
    let light = row_contrast(&frame, 110, 320, 440);
    assert!(
        light > 5.0 * strong && light > 0.2,
        "σ 4 contrast {light}, σ 12 contrast {strong}"
    );
    // Both from one capture: the blur is paid once per frame.
    let stats = compositor.state.renderer.material_stats();
    assert_eq!(stats.captures, stats.frames);
}

/// (c) Rounded corners: just outside the corner's arc the backdrop shows,
/// just inside it the glass does.
#[test]
fn corners_are_rounded() {
    let compositor = stripes_scene("glass-corners", false);
    let frame = compositor.frame();
    // The top-left corner of ROUNDED is at (520, 40); the arc's centre is
    // at (560, 80), radius 40.
    // (530.5, 50.5) is 41.7 px from the centre: outside.
    assert_untouched(&frame, 530, 50);
    // In the rectangle but outside the arc, along the diagonal.
    assert_untouched(&frame, 524, 44);
    // (534.5, 54.5) is 36 px from the centre: inside, blurred to grey.
    let g = grey(&frame, 534, 54);
    assert!((g - 0.5).abs() < 0.05, "inside the corner: {g}");
    // The square corner of STRONG has no rounding.
    let g = grey(&frame, 41, 41);
    assert!((g - 0.5).abs() < 0.1, "square corner: {g}");
}

/// (d) The tint mixes its colour over the blurred backdrop in linear light.
#[test]
fn tint_mixes_in_linear_light() {
    let compositor = stripes_scene("glass-tint", false);
    let frame = compositor.frame();
    // Behind: pure green. Tint: red, amount 0.5 → (0.5, 0.5, 0) linear.
    let [r, g, b] = linear(&frame, 375, 495);
    assert!(
        (r - 0.5).abs() < 0.01 && (g - 0.5).abs() < 0.01 && b < 0.002,
        "{:?}",
        [r, g, b]
    );
    let expected = (linear_to_srgb(0.5) * 255.0).round() as u8;
    let p = frame.pixel(375, 495);
    assert!(
        p[0].abs_diff(expected) <= 2 && p[1].abs_diff(expected) <= 2 && p[2] <= 1,
        "{p:?}"
    );
}

/// Where the grey profile along row `y` crosses 0.5, between x0 and x1,
/// with sub-pixel interpolation.
fn crossings(frame: &RgbaImage, y: u32, x0: u32, x1: u32) -> Vec<f32> {
    let mut out = Vec::new();
    for x in x0..x1 {
        let (a, b) = (grey(frame, x, y) - 0.5, grey(frame, x + 1, y) - 0.5);
        if a == 0.0 || a.signum() != b.signum() {
            // Pixel centres at x + 0.5.
            out.push(x as f32 + 0.5 + a / (a - b));
        }
    }
    out
}

/// (e) Refraction displaces the backdrop near the edge, towards the inside
/// (what is behind is magnified outwards), and not in the centre.
#[test]
fn refraction_bends_the_edge_only() {
    let compositor = stripes_scene("glass-refraction", false);
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    let y = 170; // Middle of LENS: the left edge's normal is horizontal.

    // In the centre (beyond the 32 px band) stripe edges stay put, at
    // multiples of 8.
    for c in crossings(&frame, y, 830, 890) {
        let off = (c - (c / 8.0).round() * 8.0).abs();
        assert!(off < 0.3, "centre edge at {c} moved by {off}");
    }

    // Near the left edge (x = 760): the backdrop is sampled up to 12 px
    // further in. The first stripe edge after x = 760 + 12 is 776 (black to
    // white); it shows up further out, at x + shift(x) = 776.
    let first = crossings(&frame, y, 761, 800)[0];
    let shift = 776.0 - first;
    assert!(
        (2.0..=12.0).contains(&shift),
        "the edge at 776 shows at {first} (shift {shift})"
    );
    // The edges in the band are spread out (magnified) compared with 8 px.
    let band = crossings(&frame, y, 761, 792);
    let spacing = band
        .windows(2)
        .map(|w| w[1] - w[0])
        .fold(f32::MAX, f32::min);
    assert!(
        band.len() >= 2 && spacing > 8.5,
        "edges in the band: {band:?}"
    );

    // Without refraction the region would be the backdrop itself: outside
    // the band the pixels match the stripes exactly.
    assert_untouched(&frame, 860, 170);
    assert_untouched(&frame, 868, 170);
}

/// (f) High contrast: every region is an opaque fill of the one
/// high-contrast colour (sRGB #202020, what the `contrast` event says),
/// whatever its tint, and no backdrop is captured at all.
#[test]
fn high_contrast_draws_opaque_fills() {
    let mut compositor = stripes_scene("glass-high-contrast", true);
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    let stats = compositor.state.renderer.material_stats();
    assert_eq!(
        stats.captures, 0,
        "a backdrop was captured in high contrast"
    );
    assert_eq!(stats.blur_passes, 0);
    assert!(stats.fills >= 6);

    // TINTED: not its red tint but the fill.
    crate::harness::assert_pixel(&frame, 375, 495, [0x20, 0x20, 0x20], 1);
    // STRONG has no tint: the same fill, everywhere inside, no stripes.
    crate::harness::assert_pixel(&frame, 140, 110, [0x20, 0x20, 0x20], 1);
    assert!(row_contrast(&frame, 110, 41, 239) < 0.001);
    // Outside: the backdrop.
    assert_untouched(&frame, 20, 100);

    // Switching back on the fly brings the glass back.
    compositor.state.set_high_contrast(false);
    compositor.settle();
    let frame = compositor.frame();
    let g = grey(&frame, 140, 110);
    assert!((g - 0.5).abs() < 0.02, "glass after high contrast: {g}");
    assert!(compositor.state.renderer.material_stats().captures > 0);
}

/// Region shapes are fixed point: an edge at x = 300.5 covers half of pixel
/// 300 (antialiased coverage 0.5), and a region with opacity 0.5 is half
/// its material over the backdrop. Both over the green block, with an
/// opaque red tint, so the expected values are exact mixes in linear
/// light.
#[test]
fn fractional_regions_and_region_opacity() {
    check_fractional_regions_and_region_opacity("glass-fixed-opacity", &[]);
}

/// The scene and the checks of [`fractional_regions_and_region_opacity`],
/// with `client_args` for the stub client (`--dmabuf`).
pub(crate) fn check_fractional_regions_and_region_opacity(name: &str, client_args: &[&str]) {
    let compositor = glass_scene_with_client_args(
        name,
        SIZE,
        |_| {},
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass(
                "glass",
                rect(0, 0, SIZE.0 as i32, SIZE.1 as i32),
                &[
                    "rect=300.5,380,100,40;tint=ff0000,1",
                    "rect=300,440,100,40;opacity=0.5;tint=ff0000,1",
                    "rect=300,500.25,100,40;opacity=0;tint=ff0000,1",
                ],
            ),
        ],
        client_args,
    );
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    let close = |p: [f32; 3], e: [f32; 3]| p.iter().zip(e).all(|(a, b)| (a - b).abs() < 0.015);

    // The fractional left edge: half of pixel 300, all of 301, none of 299.
    let half = linear(&frame, 300, 400);
    assert!(close(half, [0.5, 0.5, 0.0]), "edge pixel {half:?}");
    assert!(close(linear(&frame, 301, 400), [1.0, 0.0, 0.0]));
    assert_untouched(&frame, 299, 400);
    // The right edge is at 400.5 too.
    assert!(close(linear(&frame, 400, 400), [0.5, 0.5, 0.0]));
    assert_untouched(&frame, 401, 400);

    // Opacity 0.5: half red over green, everywhere inside.
    let faded = linear(&frame, 350, 460);
    assert!(close(faded, [0.5, 0.5, 0.0]), "faded region {faded:?}");
    // Opacity 0: nothing at all.
    assert_untouched(&frame, 350, 520);
}

/// (h) Moving what is behind the glass re-renders the glass, and the blur
/// moves with it: shifted by 4 px, the blurred stripes are the old ones
/// shifted by 4 px (no shimmer from the coarse levels).
#[test]
fn moving_the_backdrop_changes_the_glass() {
    let mut compositor = stripes_scene("glass-moving", false);
    let before = compositor.frame();
    let rendered = compositor.state.stats.rendered;

    place(
        &mut compositor,
        "backdrop",
        rect(4, 0, SIZE.0 as i32, SIZE.1 as i32),
    );
    compositor.wait_for_windows(&["backdrop", "glass"]);
    compositor.settle();
    let after = compositor.frame();
    assert!(compositor.state.stats.rendered > rendered, "no new frame");

    // σ 4: the stripes behind moved by a quarter period: the glass changed.
    let changed = (320..440)
        .filter(|&x| before.pixel(x, 110)[0].abs_diff(after.pixel(x, 110)[0]) > 20)
        .count();
    assert!(changed > 30, "only {changed} pixels of the glass changed");

    // And it equals the old glass shifted by 4 px: the stripes under σ 4,
    // and the green-blue edge under σ 12, which comes from the coarser
    // levels of the ladder (4 px is half a texel there).
    for (x0, x1, y) in [(320, 440, 110), (470, 540, 500)] {
        for x in x0..x1 {
            let (a, b) = (before.pixel(x, y), after.pixel(x + 4, y));
            assert!(
                a[..3].iter().zip(&b[..3]).all(|(a, b)| a.abs_diff(*b) <= 3),
                "at x = {x}: {a:?} before, {b:?} after a 4 px move"
            );
        }
    }
}

/// Moving the glass itself over a still backdrop: the pixels it leaves are
/// the backdrop again, the ones it covers are glass.
#[test]
fn moving_the_glass_re_renders_it() {
    let mut compositor = glass_scene(
        "glass-move-window",
        SIZE,
        |_| {},
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass(
                "panel",
                rect(100, 100, 200, 150),
                &["rect=0,0,200,150;blur=10"],
            ),
        ],
    );
    let before = compositor.frame();
    assert!(row_contrast(&before, 175, 130, 270) < 0.05);
    place(&mut compositor, "panel", rect(400, 100, 200, 150));
    compositor.wait_for_windows(&["backdrop", "panel"]);
    compositor.settle();
    let after = compositor.frame();
    assert_untouched(&after, 200, 175);
    assert!(row_contrast(&after, 175, 430, 570) < 0.05);
}

/// A scene with glass that does not change renders no new frame, even when
/// a frame is asked for.
#[test]
fn unchanged_glass_renders_no_new_frame() {
    let mut compositor = stripes_scene("glass-unchanged", false);
    let before = compositor.state.stats;
    let captures = compositor.state.renderer.material_stats().captures;
    compositor.run_for(Duration::from_millis(300));
    compositor.state.schedule_frame();
    compositor.run_until("the forced frame to be looked at", |c| {
        c.state.frame_is_current()
    });
    compositor.run_for(Duration::from_millis(50));
    let after = compositor.state.stats;
    assert_eq!(
        after.rendered, before.rendered,
        "an unchanged glass scene was rendered again"
    );
    assert!(after.unchanged > before.unchanged);
    assert_eq!(
        compositor.state.renderer.material_stats().captures,
        captures
    );
}

/// ext-background-effect: the blur region of a third-party window blurs
/// what is behind it with the default strength.
#[test]
fn background_effect_blurs_behind() {
    let size = (400, 300);
    let mut window = SceneWindow::glass("effect", rect(50, 20, 300, 120), &[]);
    window.args = vec!["--background-effect".into(), "0,0,200,120".into()];
    let compositor = glass_scene(
        "glass-background-effect",
        size,
        |_| {},
        &[SceneWindow::backdrop("stripes", size), window],
    );
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    // Inside the effect region (x 50..250): blurred; beside it: stripes.
    assert!(row_contrast(&frame, 80, 100, 200) < 0.05);
    assert!(row_contrast(&frame, 80, 260, 340) > 0.9);
}

/// The stripes scene as a reference picture.
#[test]
fn stripes_reference() {
    let compositor = stripes_scene("glass-stripes-reference", false);
    check_reference("glass_stripes", &compositor.frame(), glass_tolerance());
}

/// A small showcase (refraction, frost, rim light, tint, glass on glass) as
/// a reference picture.
#[test]
fn panels_reference() {
    let compositor = panels_scene("glass-panels-reference", &[]);
    assert!(compositor.state.renderer.material_stats().captures >= 2);
    check_reference("glass_panels", &compositor.frame(), glass_tolerance());
}

/// The panels of [`panels_reference`], with `client_args` for the stub
/// client (`--dmabuf`).
pub(crate) fn panels_scene(name: &str, client_args: &[&str]) -> Compositor {
    let size = (800, 500);
    glass_scene_with_client_args(
        name,
        size,
        |_| {},
        &[
            SceneWindow::backdrop("showcase", size),
            SceneWindow::glass(
                "panels",
                rect(0, 0, 800, 500),
                &[
                    "rect=0,0,800,30;radius=0,0,12,12;blur=16;tint=ffffff,0.1;rim=0.45,1.5",
                    "rect=40,60,320,200;radius=24;blur=18;refraction=12,24;rim=0.6,1.5",
                    "rect=330,60,150,150;radius=75;refraction=20,50;rim=0.8,1.5",
                    "rect=520,70,240,160;radius=20;blur=8;frost=0.8;tint=ffffff,0.15;rim=0.4,1",
                    "rect=60,320,300,150;radius=30;blur=24;tint=000000,0.4;rim=0.3,1",
                    "rect=500,280,260,180;radius=26;blur=10;tint=4a6cff,0.3;refraction=8,18;rim=0.5,1.5",
                ],
            ),
            SceneWindow::glass(
                "popup",
                rect(220, 180, 220, 120),
                &[
                    "rect=0,0,220,120;radius=18;blur=10;refraction=10,20;tint=ffffff,0.1;rim=0.6,1.5",
                ],
            ),
        ],
        client_args,
    )
}

/// Glass is filtered and refracted, so software and hardware rendering
/// round a little differently; allow a little more than for flat surfaces.
pub(crate) fn glass_tolerance() -> Tolerance {
    Tolerance {
        per_channel: 3,
        mismatched: 0.002,
    }
}
