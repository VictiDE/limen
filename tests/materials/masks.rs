//! Masks (`limen_materials_v1` version 7): a region in the shape of a
//! client's picture of coverage, over the stripes backdrop of `pictures.rs`
//! (black and white stripes 8 px wide over the top half of a 1000x700
//! output; red, green, blue and yellow blocks 250 px wide over the bottom
//! half). The stub client makes the masks (`--material "…;mask=W,H,PATH"`).

use limen::render::capture::RgbaImage;

use crate::{SceneWindow, glass_scene_with_client_args, grey, harness::Compositor, linear, rect};

const SIZE: (u32, u32) = (1000, 700);

/// The mask of the tests: a ring 120 × 100 texels round (60, 50), from
/// radius 20 to 40, antialiased; a stroke 20 texels wide, 10 deep.
const RING: (u32, u32) = (120, 100);

fn ring_coverage() -> Vec<u8> {
    let mut out = Vec::with_capacity((RING.0 * RING.1) as usize);
    for y in 0..RING.1 {
        for x in 0..RING.0 {
            let (dx, dy) = (x as f32 + 0.5 - 60.0, y as f32 + 0.5 - 50.0);
            let r = (dx * dx + dy * dy).sqrt();
            let d = (r - 40.0).max(20.0 - r);
            out.push(((0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    out
}

/// Writes a file of this test and returns its path.
fn file(test: &str, name: &str, bytes: &[u8]) -> String {
    let dir = std::env::temp_dir().join(format!("limen-masks-{}-{test}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, bytes).unwrap();
    path.display().to_string()
}

/// The stripes, and over them one transparent window covering the output
/// with `materials` (region coordinates are output coordinates); waits
/// until each mask named in them was answered.
fn scene(
    name: &str,
    configure: impl FnOnce(&mut limen::Options),
    materials: &[&str],
    client_args: &[&str],
) -> Compositor {
    let mut c = glass_scene_with_client_args(
        name,
        SIZE,
        configure,
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass("glass", rect(0, 0, SIZE.0 as i32, SIZE.1 as i32), materials),
        ],
        client_args,
    );
    let masks = if client_args.contains(&"6") {
        0
    } else {
        materials.iter().filter(|m| m.contains("mask=")).count()
    };
    c.run_until("the masks' answers", |c| {
        c.client(0)
            .lines()
            .iter()
            .filter(|l| l.starts_with("mask "))
            .count()
            >= masks
    });
    c.state.mark_changed();
    c.settle();
    c
}

/// The answers to the masks.
fn answers(c: &mut Compositor) -> Vec<String> {
    c.client(0)
        .lines()
        .into_iter()
        .filter(|l| l.starts_with("mask "))
        .collect()
}

/// The stripes behind (x, y), or the colour blocks below them, linear.
fn backdrop_at(x: u32, y: u32) -> [f32; 3] {
    if y < SIZE.1 / 2 {
        if x % 16 < 8 { [0.0; 3] } else { [1.0; 3] }
    } else {
        [
            [1.0, 0.0, 0.0],
            [0.0, 1.0, 0.0],
            [0.0, 0.0, 1.0],
            [1.0, 1.0, 0.0],
        ][(x / (SIZE.0 / 4)).min(3) as usize]
    }
}

fn close(a: [f32; 3], b: [f32; 3], tolerance: f32) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tolerance)
}

fn untouched(frame: &RgbaImage, x: u32, y: u32) -> bool {
    close(linear(frame, x, y), backdrop_at(x, y), 0.01)
}

/// Where the ring of a region at (x, y) has its texel (tx, ty), at a
/// texel a pixel.
fn at(x: u32, y: u32, tx: f32, ty: f32) -> (u32, u32) {
    (x + tx as u32, y + ty as u32)
}

/// The glass is the ring: inside its stroke the backdrop bent near the
/// edges (and as it is at the stroke's middle, where the bevel ends), in
/// the hole and round it, inside the region's rectangle, the backdrop
/// untouched. A ring filled with an opaque tint is that colour exactly in
/// its shape, antialiased along it. Every pixel of the region's rectangle
/// is the one or the other.
#[test]
fn a_mask_shapes_the_glass() {
    let ring = file("shape", "ring", &ring_coverage());
    let mut c = scene(
        "mask-shape",
        |_| {},
        &[
            &format!("rect=100,60,120,100;refraction=6,14;mask=120,100,{ring}"),
            &format!("rect=800,450,120,100;tint=0000ff,1;mask=120,100,{ring}"),
        ],
        &[],
    );
    let a = answers(&mut c);
    assert!(
        a.len() == 2 && a.iter().all(|l| l.ends_with("ready")),
        "{a:?}"
    );
    assert_eq!(c.state.renderer.material_masks(), 2);
    let frame = c.frame();
    c.save(&frame, "frame");

    // The bent ring over the stripes: the hole, the corners of the
    // rectangle and just outside the ring are the stripes.
    for (tx, ty) in [
        (60.0, 50.0),
        (60.0, 35.0),
        (3.0, 3.0),
        (116.0, 96.0),
        (60.0, 7.0),
    ] {
        let (x, y) = at(100, 60, tx, ty);
        assert!(untouched(&frame, x, y), "outside the ring at ({x}, {y})");
    }
    // Near the ring's outer and inner edges, left and right (where the
    // edge runs across the stripes), the stripes are bent: most of those
    // pixels differ from what is behind them.
    let mut bent = 0;
    let mut seen = 0;
    for dy in -6..=6i32 {
        for r in [21.5f32, 22.5, 37.5, 38.5] {
            for side in [-1.0f32, 1.0] {
                let (x, y) = at(100, 60, 60.0 + side * r, 50.0 + dy as f32);
                seen += 1;
                if !untouched(&frame, x, y) {
                    bent += 1;
                }
            }
        }
    }
    // A shift of 3 to 5 px over stripes 8 px wide moves about half of
    // them onto the other colour.
    assert!(
        bent * 4 > seen,
        "only {bent} of {seen} pixels near the edges are bent"
    );

    // The tinted ring over the yellow block: blue in the stroke, yellow in
    // the hole and outside, and only those two in the rectangle but along
    // the edge.
    let blue = [0.0, 0.0, 1.0];
    let yellow = [1.0, 1.0, 0.0];
    let (x, y) = at(800, 450, 60.0 + 30.0, 50.0);
    assert!(close(linear(&frame, x, y), blue, 0.01), "the stroke");
    let (x, y) = at(800, 450, 60.0, 50.0);
    assert!(close(linear(&frame, x, y), yellow, 0.01), "the hole");
    let mut stray = Vec::new();
    for ty in 0..RING.1 {
        for tx in 0..RING.0 {
            let (dx, dy) = (tx as f32 + 0.5 - 60.0, ty as f32 + 0.5 - 50.0);
            let r = (dx * dx + dy * dy).sqrt();
            let d = (r - 40.0).max(20.0 - r);
            if d.abs() < 1.5 {
                continue;
            }
            let want = if d < 0.0 { blue } else { yellow };
            let got = linear(&frame, 800 + tx, 450 + ty);
            if !close(got, want, 0.02) {
                stray.push((tx, ty, got));
            }
        }
    }
    assert!(
        stray.is_empty(),
        "{} pixels off the ring's shape: {:?}",
        stray.len(),
        &stray[..stray.len().min(5)]
    );
}

/// A bar 180 × 39.4 texels in a picture of 200 × 60, its long edges at
/// y 10.3 and 49.7, antialiased: a straight stroke 19.7 deep.
fn bar_coverage() -> Vec<u8> {
    let mut out = Vec::with_capacity(200 * 60);
    for y in 0..60 {
        for x in 0..200 {
            let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
            let d = (10.3 - py).max(py - 49.7).max(10.0 - px).max(px - 190.0);
            out.push(((0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8);
        }
    }
    out
}

/// A mask's glass is a lens with a rounded profile and the light from it:
/// across a straight stroke over a flat colour (the red block, whose green
/// is 0, so the green is the light alone) the edge light falls from each
/// edge to the stroke's middle without a ring (no rise on the way), the
/// lit top edge brighter than the bottom one, and it is the same all
/// along the stroke (the normal does not turn along a straight edge). Over
/// the stripes the bend is outwards: the glass just inside a vertical edge
/// shows what lies beyond it.
#[test]
fn a_mask_is_a_rounded_lens_lit_from_its_edge() {
    let bar = file("lens", "bar", &bar_coverage());
    let mut c = scene(
        "mask-lens",
        |_| {},
        &[
            &format!("rect=20,500,200,60;refraction=8,16;rim=0.9,3;mask=200,60,{bar}"),
            &format!("rect=300,100,200,60;refraction=8,16;mask=200,60,{bar}"),
        ],
        &[],
    );
    let a = answers(&mut c);
    assert!(
        a.len() == 2 && a.iter().all(|l| l.ends_with("ready")),
        "{a:?}"
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    let green = |x: u32, y: u32| linear(&frame, x, y)[1];
    // One step of 8 bits and the dither's.
    let tolerance = 0.004;
    let mut columns = Vec::new();
    for x in (40..200).step_by(16) {
        // From the top edge's first full row down to the middle, and from
        // the bottom edge's up to it.
        let down: Vec<f32> = (511..=530).map(|y| green(x, y)).collect();
        let up: Vec<f32> = (531..=548).rev().map(|y| green(x, y)).collect();
        for (side, values) in [("top", &down), ("bottom", &up)] {
            for pair in values.windows(2) {
                assert!(
                    pair[1] <= pair[0] + tolerance,
                    "column {x}, from the {side} edge: the light rises again ({values:?})"
                );
            }
        }
        assert!(
            down[0] > up[0] + 0.01 && down[0] > 0.02,
            "column {x}: the lit edge {} against the far one {}",
            down[0],
            up[0]
        );
        assert!(
            down[19] < 0.01,
            "column {x}: the middle is lit ({})",
            down[19]
        );
        columns.push(down);
    }
    for c in &columns[1..] {
        for (a, b) in c.iter().zip(&columns[0]) {
            assert!(
                (a - b).abs() <= tolerance,
                "the light changes along the stroke: {c:?} against {:?}",
                columns[0]
            );
        }
    }
    // The bar over the stripes (x 300 to 500, y 100 to 160): its left end
    // (x 310) is a vertical edge across them. At x 312 the stripe behind
    // is white (x 312 to 319) and the one beyond the edge black (x 304 to
    // 311): 2 px inside the edge the glass bends by about 7 px, outwards,
    // so it shows the black one (inwards it would show white, x 319). In
    // the stroke's middle, where the profile is flat, the stripes are as
    // they are.
    for y in 120..140 {
        let got = grey(&frame, 312, y);
        assert!(got < 0.3, "(312, {y}) is {got}: not bent outwards");
    }
    for x in 380..420 {
        assert!(
            untouched(&frame, x, 130),
            "the stroke's middle is bent at ({x}, 130)"
        );
    }
}

/// The bar of `bar_coverage` stood on its end: 60 × 200 texels, its long
/// edges at x 10.3 and 49.7.
fn upright_bar_coverage() -> Vec<u8> {
    let bar = bar_coverage();
    let mut out = Vec::with_capacity(bar.len());
    for y in 0..200 {
        for x in 0..60 {
            out.push(bar[x * 200 + y]);
        }
    }
    out
}

/// A soft mask (a softness of 10 texels) is a dome over its stroke: the
/// edge light reaches into the stroke, falling from each edge without a
/// ring, where a mask without one is flat past its bevel (4 px here), and
/// the backdrop is still bent outwards half way to the ridge, where the
/// flat one shows it as it is.
#[test]
fn a_soft_mask_is_a_dome_lit_and_bent_through_its_stroke() {
    let bar = file("soft", "bar", &bar_coverage());
    let upright = file("soft", "upright", &upright_bar_coverage());
    let mut c = scene(
        "mask-soft",
        |_| {},
        &[
            // Over the red block and the blue one, whose green is 0.
            &format!("rect=20,500,200,60;refraction=16,4;rim=0.9,3;mask=200,60,{bar}"),
            &format!("rect=520,500,200,60;refraction=16,4;rim=0.9,3;soft=10;mask=200,60,{bar}"),
            // Upright over the stripes, the same way into them.
            &format!("rect=300,60,60,200;refraction=16,4;mask=60,200,{upright}"),
            &format!("rect=428,60,60,200;refraction=16,4;soft=10;mask=60,200,{upright}"),
        ],
        &[],
    );
    let a = answers(&mut c);
    assert!(
        a.len() == 4 && a.iter().all(|l| l.ends_with("ready")),
        "{a:?}"
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    // The light in sRGB steps (the green of a block without any).
    let green = |x: u32, y: u32| i32::from(frame.pixel(x, y)[1]);
    for x in [100u32, 140] {
        let flat_down: Vec<i32> = (511..=529).map(|y| green(x, y)).collect();
        let down: Vec<i32> = (511..=529).map(|y| green(x + 500, y)).collect();
        let up: Vec<i32> = (531..=548).rev().map(|y| green(x + 500, y)).collect();
        for values in [&down, &up] {
            for pair in values.windows(2) {
                assert!(
                    pair[1] <= pair[0] + 2,
                    "column {x}: the light rises again ({values:?})"
                );
            }
        }
        assert!(
            down[8] >= 6 && flat_down[8] <= 2,
            "column {x}: 8 px in, soft {down:?}, flat {flat_down:?}"
        );
        for i in 0..8 {
            assert!(
                down[i] > up[i],
                "column {x}: the lit edge {down:?} against the far one {up:?}"
            );
        }
    }
    // 5 px inside the left edge (x 315 and 443, a white stripe; the one
    // beyond the edge, black): the soft glass shows black, bent by about
    // 6 px; and 10 px in (x 320 and 448, the first pixel of a black
    // stripe) still by about 1.5, showing white. The flat glass shows both
    // as they are.
    for y in (100..220).step_by(10) {
        assert!(
            untouched(&frame, 315, y) && untouched(&frame, 320, y),
            "flat, bent at {y}"
        );
        let near = grey(&frame, 443, y);
        let far = grey(&frame, 448, y);
        assert!(
            near < 0.3 && far > 0.3,
            "soft at {y}: {near} 5 px in, {far} 10 px in"
        );
    }
}

/// A picture over the limits, a stride smaller than the width, a file too
/// short, and masks made faster than limen takes them are each answered
/// `failed` (never a protocol error), and their regions draw nothing; the
/// others are drawn.
#[test]
fn masks_over_the_limits_are_refused() {
    let small = file("limits", "small", &[255u8; 16]);
    let big = file("limits", "big", &[255u8; 16]);
    let mut materials = vec![
        format!("rect=40,40,40,40;tint=0000ff,1;mask=3000,2,{big}"),
        format!("rect=100,40,40,40;tint=0000ff,1;mask=8,8,{small}"),
    ];
    // 16 at once, then 8 a second: 20 at once are not all made.
    for i in 0..18 {
        materials.push(format!(
            "rect={},120,20,20;tint=0000ff,1;mask=4,4,{small}",
            40 + 30 * i
        ));
    }
    let refs: Vec<&str> = materials.iter().map(String::as_str).collect();
    let mut c = scene("mask-limits", |_| {}, &refs, &[]);
    let a = answers(&mut c);
    assert_eq!(a.len(), 20, "{a:?}");
    assert!(
        a[0].contains("failed") && a[0].contains("too large"),
        "{}",
        a[0]
    );
    assert!(
        a[1].contains("failed") && a[1].contains("fewer than"),
        "{}",
        a[1]
    );
    // The one too large is refused before the allowance; the one whose
    // file is short takes its place in it: 15 of the 18 are made at once,
    // and one more for each eighth of a second they took.
    let ready = a.iter().filter(|l| l.ends_with("ready")).count();
    let fast = a.iter().filter(|l| l.contains("a second")).count();
    assert!(ready >= 15 && fast >= 1 && ready + fast == 18, "{a:?}");
    assert!(
        c.client(0).try_wait().is_none(),
        "the client was not disconnected"
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    // The refused ones draw nothing; the made ones are their 4 × 4 square
    // of coverage stretched over their box, blue.
    assert!(untouched(&frame, 60, 60));
    assert!(untouched(&frame, 120, 60));
    assert!(close(linear(&frame, 50, 130), [0.0, 0.0, 1.0], 0.01));
    let last = 40 + 30 * 17 + 10;
    assert!(untouched(&frame, last, 130), "the last one was refused");
}

/// A client bound at version 6 never sends a mask: its region is drawn as
/// before, the whole rounded rectangle.
#[test]
fn a_client_of_version_6_draws_as_before() {
    let ring = file("older", "ring", &ring_coverage());
    let mut c = scene(
        "mask-older",
        |_| {},
        &[&format!(
            "rect=800,450,120,100;tint=0000ff,1;mask=120,100,{ring}"
        )],
        &["--materials-version", "6"],
    );
    assert!(answers(&mut c).is_empty());
    assert_eq!(c.state.renderer.material_masks(), 0);
    let frame = c.frame();
    // The hole and the rectangle's corner are glass too.
    for (x, y) in [(860, 500), (802, 452)] {
        assert!(
            close(linear(&frame, x, y), [0.0, 0.0, 1.0], 0.01),
            "({x}, {y})"
        );
    }
}

/// High contrast fills the mask's shape; the hole stays what is behind.
#[test]
fn high_contrast_fills_the_mask_s_shape() {
    let ring = file("contrast", "ring", &ring_coverage());
    let c = scene(
        "mask-contrast",
        |o| o.high_contrast = true,
        &[&format!(
            "rect=800,450,120,100;refraction=6,14;mask=120,100,{ring}"
        )],
        &[],
    );
    let fill = limen::protocol::materials::HIGH_CONTRAST_FILL
        .map(|v| limen::render::color::srgb_to_linear(f32::from(v) / 255.0));
    let frame = c.frame();
    assert!(close(linear(&frame, 890, 500), fill, 0.01));
    assert!(untouched(&frame, 860, 500));
}

/// A device lost: the masks' textures are made again from what limen kept
/// of them, and the glass is drawn as before.
#[test]
fn a_mask_survives_a_device_loss() {
    let ring = file("loss", "ring", &ring_coverage());
    let mut c = scene(
        "mask-loss",
        |o| o.gpu = None,
        &[&format!(
            "rect=800,450,120,100;tint=0000ff,1;mask=120,100,{ring}"
        )],
        &[],
    );
    c.state.renderer.gpu.lose_for_test();
    c.state.mark_changed();
    c.run_until("the device replaced", |c| {
        c.state.gpu_recovery.recoveries >= 1
    });
    c.state.mark_changed();
    c.settle();
    assert_eq!(c.state.renderer.material_masks(), 1);
    let frame = c.frame();
    assert!(close(linear(&frame, 890, 500), [0.0, 0.0, 1.0], 0.01));
    assert!(close(linear(&frame, 860, 500), [1.0, 1.0, 0.0], 0.01));
    assert!(answers(&mut c).iter().all(|l| l.ends_with("ready")));
}
