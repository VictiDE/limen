//! Groups (`limen_material_group_v1`, version 4): regions of one surface
//! drawn as one piece of glass. Picture checks against the stripes backdrop
//! of the stub client, and an animated drop driven by a client inside the
//! test, every frame checked for a seam and against a full repaint.

use limen::render::capture::RgbaImage;
use limen_protocols::materials::client::limen_material_manager_v1::LimenMaterialManagerV1;
use smithay::utils::Point;
use wayland_client::protocol::{wl_compositor::WlCompositor, wl_region::WlRegion};

use crate::{
    SceneWindow, glass_scene,
    harness::Compositor,
    place,
    protocol::{TestClient, toplevel, transparent_buffer},
    rect,
};

const SIZE: (u32, u32) = (1200, 800);

/// One material for every piece: a little blur, a bevel that bends, a rim
/// and a faint white tint, so that an edge drawn where it should not be
/// shows in the bend or in the light.
const GLASS: &str = "blur=3;refraction=6,14;rim=0.9,3;tint=ffffff,0.08";

fn spec(shape: &str, group: Option<(u32, f64)>) -> String {
    match group {
        Some((g, fillet)) => format!("{shape};{GLASS};group={g},{fillet}"),
        None => format!("{shape};{GLASS}"),
    }
}

/// The largest difference of any channel between the rectangle at `a` and
/// the one at `b` (top left corners), `size` big.
fn largest_difference(
    frame: &RgbaImage,
    a: (u32, u32),
    b: (u32, u32),
    size: (u32, u32),
) -> (u8, (u32, u32)) {
    let mut worst = (0, (0, 0));
    for y in 0..size.1 {
        for x in 0..size.0 {
            let p = frame.pixel(a.0 + x, a.1 + y);
            let q = frame.pixel(b.0 + x, b.1 + y);
            let d = (0..3).map(|i| p[i].abs_diff(q[i])).max().unwrap();
            if d > worst.0 {
                worst = (d, (a.0 + x, a.1 + y));
            }
        }
    }
    worst
}

/// The stripes behind (`stripes` pattern): (x, y) in the stripes, or the
/// colour blocks below them, as 8-bit sRGB.
fn backdrop_at(x: u32, y: u32) -> [u8; 3] {
    if y < SIZE.1 / 2 {
        if x % 16 < 8 {
            [0, 0, 0]
        } else {
            [255, 255, 255]
        }
    } else {
        [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]][(x / (SIZE.0 / 4)).min(3) as usize]
    }
}

fn untouched(frame: &RgbaImage, x: u32, y: u32) -> bool {
    let p = frame.pixel(x, y);
    p[..3]
        .iter()
        .zip(backdrop_at(x, y))
        .all(|(a, e)| a.abs_diff(e) <= 1)
}

/// Every static case on one surface over the stripes:
///
/// - a rounded box (40, 40) and the same box as two halves that only touch,
///   grouped with fillet 0 (440, 40, 400 px = 25 stripe periods further);
/// - an island, a neck and a sheet that only touch (40, 200), and the same
///   outline from pieces that overlap instead (520, 200);
/// - a box with a smaller box inside it, grouped with fillet 0 (20, 420),
///   and the box alone (20, 580), both over the red block;
/// - an L of two pieces with fillet 16 (620, 420) and with fillet 0
///   (620, 600), over the blue block.
fn group_scene(name: &str) -> Compositor {
    let materials = [
        spec("rect=40,40,320,140;radius=24", None),
        spec("rect=440,40,160,140;radius=24,0,0,24", Some((1, 0.0))),
        spec("rect=600,40,160,140;radius=0,24,24,0", Some((1, 0.0))),
        spec("rect=40,200,200,40", Some((2, 0.0))),
        spec("rect=40,240,80,30", Some((2, 0.0))),
        spec("rect=40,270,300,110", Some((2, 0.0))),
        spec("rect=520,200,200,40", Some((3, 0.0))),
        spec("rect=520,200,80,180", Some((3, 0.0))),
        spec("rect=520,270,300,110", Some((3, 0.0))),
        spec("rect=20,420,200,120;radius=16", Some((4, 0.0))),
        spec("rect=60,450,60,60", Some((4, 0.0))),
        spec("rect=20,580,200,120;radius=16", None),
        spec("rect=620,420,40,160", Some((5, 0.0))),
        spec("rect=660,540,160,40", Some((5, 16.0))),
        spec("rect=620,600,40,160", Some((6, 0.0))),
        spec("rect=660,720,160,40", Some((6, 0.0))),
    ];
    let materials: Vec<&str> = materials.iter().map(String::as_str).collect();
    glass_scene(
        name,
        SIZE,
        |_| {},
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass(
                "glass",
                rect(0, 0, SIZE.0 as i32, SIZE.1 as i32),
                &materials,
            ),
        ],
    )
}

/// Two halves that only touch, grouped, are the whole box: the same
/// outline, rounded corners, bend and rim, and nothing along the side they
/// share. And a group with fillet 0 is the plain union: a box with another
/// inside it is the box.
#[test]
fn touching_halves_are_the_whole() {
    let compositor = group_scene("group-halves");
    let frame = compositor.frame();
    compositor.save(&frame, "frame");

    // Halves against the whole, with a margin of backdrop round them.
    let (d, at) = largest_difference(&frame, (30, 30), (430, 30), (340, 160));
    assert!(d <= 3, "the halves differ from the whole by {d} at {at:?}");
    // The glass is there at all: the stripes are bent and blurred.
    assert!(!untouched(&frame, 200, 110) && !untouched(&frame, 600, 110));

    let (d, at) = largest_difference(&frame, (10, 410), (10, 570), (220, 140));
    assert!(
        d <= 3,
        "fillet 0: the union differs from the box by {d} at {at:?}"
    );
}

/// An island, a neck and a sheet that only touch draw what the same pieces
/// draw when they overlap: across the sides they share, the same glass to
/// the pixel (no edge, no bend, no rim there), and nearly the same
/// everywhere else. Near a concave corner, inside, the union of distances
/// is an estimate in both (a pixel's depth under the corner is
/// underestimated by up to about a pixel differently), so the bend may
/// differ by a little there.
#[test]
fn touching_pieces_draw_one_outline() {
    let compositor = group_scene("group-drop");
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    // The sides they share: y 240 (island and neck) and y 270 (neck and
    // sheet), along the neck (x 40 to 120) but for a band's width (14) at
    // its inner end, where the concave corners are.
    for y in [237, 238, 239, 240, 241, 242, 267, 268, 269, 270, 271, 272] {
        let (d, at) = largest_difference(&frame, (41, y), (521, y), (64, 1));
        assert!(d <= 3, "a seam: touching pieces differ by {d} at {at:?}");
    }
    let (d, at) = largest_difference(&frame, (30, 190), (510, 190), (320, 200));
    assert!(
        d <= 20,
        "touching pieces differ from overlapping ones by {d} at {at:?}"
    );
    // Outside the outline, in the corner between the neck and the sheet
    // (fillet 0), the backdrop.
    assert!(untouched(&frame, 124, 266));
    assert!(untouched(&frame, 604, 266));
}

/// A fillet fills the concave corner: on the diagonal 2 px out of the
/// corner, glass with fillet 16 (−2 px deep by the smooth union) and the
/// backdrop with fillet 0; further out, the backdrop with both.
#[test]
fn a_fillet_rounds_the_concave_corner() {
    let compositor = group_scene("group-fillet");
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    // The corner is at (660, 540) and (660, 720).
    assert!(!untouched(&frame, 661, 538), "no fillet");
    assert!(untouched(&frame, 661, 718), "fillet 0 filled the corner");
    // 12 px out on both axes: 12 − 16/4 = 8 px outside.
    assert!(untouched(&frame, 672, 528));
    // The fillet reaches 16 px along each side: 6 px up the vertical
    // piece's side it is glass, 17 px up it is not.
    assert!(!untouched(&frame, 660, 540 - 6));
    assert!(untouched(&frame, 661, 540 - 17));
}

/// A drop: an island, a neck that grows out of it and a sheet that widens
/// and swells out of the neck, all one group, animated frame by frame by a
/// client inside the test over a plain backdrop. In every frame the glass
/// is one colour across both joins (no rim, no edge where the pieces
/// meet), and every frame equals a full repaint (`verify_damage`). Last,
/// hit testing: the glass does not take the pointer; the input region does.
#[test]
fn a_drop_melts_without_a_seam_in_any_frame() {
    const BACK: (u32, u32) = (800, 500);
    let mut compositor = glass_scene(
        "group-animated",
        BACK,
        |_| {},
        &[SceneWindow {
            app_id: "backdrop",
            colour: "305070",
            args: Vec::new(),
            geometry: rect(0, 0, BACK.0 as i32, BACK.1 as i32),
            regions: 0,
        }],
    );
    compositor.state.renderer.verify_damage = true;

    let mut client = TestClient::connect(&mut compositor);
    let (window, server_surface) = toplevel(&mut client, &mut compositor, "drop");
    // A new window arranges the others again: both are put back over the
    // whole output, and the drop's client acknowledges its size.
    let whole = rect(0, 0, BACK.0 as i32, BACK.1 as i32);
    place(&mut compositor, "backdrop", whole);
    place(&mut compositor, "drop", whole);
    client.roundtrip(&mut compositor).unwrap();
    let manager: LimenMaterialManagerV1 = client.bind(4);
    let materials = manager.get_surface_materials(&window.surface, &client.qh, ());
    let group = materials.get_group(&client.qh, ());
    let island = materials.get_region(&client.qh, ());
    let neck = materials.get_region(&client.qh, ());
    let sheet = materials.get_region(&client.qh, ());
    island.set_blur(4.0);
    island.set_refraction(5.0, 12.0);
    island.set_rim_light(0.9, 2.0);
    island.set_tint(0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0xffff_ffff, 0.15);
    island.set_rounded_rect(280.0, 20.0, 240.0, 36.0, 12.0, 12.0, 12.0, 12.0);
    island.set_group(Some(&group), 0.0);
    // The other members' own material is not used: a loud tint shows if it
    // were.
    for r in [&neck, &sheet] {
        r.set_tint(0xffff_ffff, 0, 0, 0xffff_ffff, 1.0);
        r.set_group(Some(&group), 10.0);
    }
    let buffer = transparent_buffer(&client, BACK.0 as i32, BACK.1 as i32);
    window.surface.attach(Some(&buffer), 0, 0);
    window
        .surface
        .damage_buffer(0, 0, BACK.0 as i32, BACK.1 as i32);
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    compositor.wait_for_windows(&["backdrop", "drop"]);
    compositor.settle();

    // The island alone: its middle is the glass's colour.
    let frame = compositor.frame();
    let inside = frame.pixel(400, 38);
    assert_ne!(&inside[..3], &[0x30, 0x50, 0x70], "the island is not drawn");

    let smooth = |a: f64, b: f64, x: f64| {
        let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
        t * t * (3.0 - 2.0 * t)
    };
    let (ix, iy, iw, ih) = (280.0, 20.0, 240.0, 36.0);
    let (neck_inset, neck_len, sheet_w, sheet_h) = (40.0, 14.0, 360.0, 220.0);
    let steps = 16;
    for step in 1..=steps {
        let t = f64::from(step) / f64::from(steps);
        let n = neck_len * smooth(0.0, 0.35, t);
        let w = iw + (sheet_w - iw) * smooth(0.05, 0.75, t);
        let h = sheet_h * t;
        let (nx, ny) = (ix + neck_inset, iy + ih);
        let (sx, sy) = (ix + iw / 2.0 - w / 2.0, iy + ih + n);
        neck.set_rounded_rect(nx, ny, iw - 2.0 * neck_inset, n, 0.0, 0.0, 0.0, 0.0);
        sheet.set_rounded_rect(sx, sy, w, h, 16.0, 16.0, 16.0, 16.0);
        window.surface.commit();
        client.roundtrip(&mut compositor).unwrap();
        compositor.settle();
        let frame = compositor.frame();
        if step % 4 == 0 {
            compositor.save(&frame, &format!("step-{step:02}"));
        }

        // Across each join, inside the neck and clear of its sides and of
        // the fillets there (10 px), the glass is the island's colour.
        let rows = [iy + ih, iy + ih + n.floor()];
        for y in rows {
            let y = y as u32;
            for x in (nx + 14.0) as u32..(ix + iw - neck_inset - 14.0) as u32 {
                let p = frame.pixel(x, y);
                let d = (0..3).map(|i| p[i].abs_diff(inside[i])).max().unwrap();
                assert!(
                    d <= 2,
                    "step {step}: a seam at ({x}, {y}): {:?}, the glass is {:?}",
                    &p[..3],
                    &inside[..3]
                );
            }
        }
        // The concave corner between the neck and the sheet is filled once
        // the sheet is wider than the neck by more than the fillet.
        if n >= 4.0 && h > 20.0 {
            let (cx, cy) = (nx as u32 - 2, (iy + ih + n) as u32 - 2);
            assert_ne!(
                &frame.pixel(cx, cy)[..3],
                &[0x30, 0x50, 0x70],
                "step {step}: the fillet at ({cx}, {cy}) is missing"
            );
        }
    }

    // Input: the glass reaches over the whole drop, but with the input
    // region set to the island, a point in the sheet goes to the backdrop
    // window, and one in the island to the drop's surface.
    let wl_compositor: WlCompositor = client.bind(6);
    let region: WlRegion = wl_compositor.create_region(&client.qh, ());
    region.add(ix as i32, iy as i32, iw as i32, ih as i32);
    window.surface.set_input_region(Some(&region));
    window.surface.commit();
    client.roundtrip(&mut compositor).unwrap();
    compositor.settle();
    let under = |c: &Compositor, x: f64, y: f64| {
        c.state
            .scene
            .surface_under(Point::from((x, y)))
            .map(|(s, _)| s.surface)
    };
    assert_eq!(
        under(&compositor, 400.0, 38.0),
        Some(server_surface.clone())
    );
    let in_sheet = under(&compositor, 400.0, 200.0).expect("something is under the sheet");
    assert_ne!(in_sheet, server_surface, "the glass took the pointer");
}

/// One material per group, the version-3 tone included: a luminance
/// ceiling on the first member dims the whole group alike over a white
/// window (the island, the neck, the sheet and the concave fillets
/// between them), although the other members say nothing of it.
#[test]
fn a_ceiling_dims_the_whole_group_alike() {
    const BACK: (u32, u32) = (600, 400);
    let compositor = glass_scene(
        "group-dimmed",
        BACK,
        |_| {},
        &[
            SceneWindow {
                app_id: "backdrop",
                colour: "ffffff",
                args: Vec::new(),
                geometry: rect(0, 0, BACK.0 as i32, BACK.1 as i32),
                regions: 0,
            },
            SceneWindow::glass(
                "glass",
                rect(0, 0, BACK.0 as i32, BACK.1 as i32),
                &[
                    "rect=200,20,200,36;radius=12;blur=4;refraction=4,12;luminance=0,0.2;group=1,0",
                    "rect=240,56,120,14;group=1,10",
                    "rect=160,70,280,200;radius=16;group=1,10",
                    "rect=20,300,100,60;blur=4;refraction=4,12",
                ],
            ),
        ],
    );
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    let grey_at = |x: u32, y: u32| crate::grey(&frame, x, y);
    // The undimmed region shows the white window.
    assert!(grey_at(70, 330) > 0.95, "undimmed: {}", grey_at(70, 330));
    // Island, neck, sheet, and both concave fillets (1.5 px out of each
    // corner on the diagonal, 2.5 px inside the smooth union).
    let points = [
        (300, 38),
        (300, 63),
        (300, 170),
        (238, 68),
        (361, 68),
        (238, 57),
        (361, 57),
    ];
    for (x, y) in points {
        let g = grey_at(x, y);
        assert!(
            (g - 0.2).abs() < 0.02,
            "({x}, {y}) is {g} in linear light, the ceiling is 0.2"
        );
    }
}

/// A sheet hanging from an island flush with it on one side (as a panel
/// under an island at the screen's edge): that side is one straight line
/// down the island, the neck and the sheet, no bulge where they join (the
/// fillet keeps to corners: two sides facing the same way get none). On
/// the other side the neck is narrower than both, and its concave corners
/// keep the whole fillet, as the protocol's smooth union draws it.
#[test]
fn a_sheet_flush_with_its_island_has_a_straight_side() {
    const BACK: (u32, u32) = (800, 500);
    const FILLET: f32 = 8.0;
    let compositor = glass_scene(
        "group-flush",
        BACK,
        |_| {},
        &[
            SceneWindow {
                app_id: "backdrop",
                colour: "305070",
                args: Vec::new(),
                geometry: rect(0, 0, BACK.0 as i32, BACK.1 as i32),
                regions: 0,
            },
            SceneWindow::glass(
                "glass",
                rect(0, 0, BACK.0 as i32, BACK.1 as i32),
                &[
                    // The island, its right side at x 700.
                    "rect=300,40,400,36;radius=12;tint=ffffff,0.5;group=1,0",
                    // The neck: 40 in from the island's left side, flush
                    // with its right.
                    "rect=340,76,360,14;group=1,8",
                    // The sheet: wider than the island to the left, flush
                    // on the right.
                    "rect=260,90,440,300;radius=12,12,16,16;group=1,8",
                ],
            ),
        ],
    );
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    // How much of a pixel the glass covers, from its colour: the glass is
    // the backdrop half mixed with white in linear light, and its edge
    // mixes the two by its coverage.
    let back = crate::linear(&frame, 100, 450)[1];
    let glass = crate::linear(&frame, 480, 240)[1];
    assert!(glass - back > 0.2, "the glass is not drawn: {glass} {back}");
    let cover =
        |x: u32, y: u32| ((crate::linear(&frame, x, y)[1] - back) / (glass - back)).clamp(0.0, 1.0);

    // The flush side: from below the island's top corner to above the
    // sheet's bottom one, the edge (the sum of the coverage across it)
    // stays within half a pixel. The smooth union with the same fillet in
    // every direction put it 2 px (k/4) further out along the joins.
    let edge = |y: u32| 690.0 + (690..710).map(|x| cover(x, y)).sum::<f32>();
    let edges: Vec<f32> = (54..372).map(edge).collect();
    let (lo, hi) = edges
        .iter()
        .fold((f32::MAX, f32::MIN), |(lo, hi), &e| (lo.min(e), hi.max(e)));
    assert!(
        hi - lo <= 0.5 && (lo - 700.0).abs() <= 0.5,
        "the flush side runs from x {lo} to {hi} (rows 54 to 371: {edges:?})"
    );

    // The neck's concave corner with the island, at (340, 76): around it,
    // the coverage the smooth union with the whole fillet gives (the two
    // sides at right angles), a pixel's centre at distances a below the
    // island and b left of the neck.
    let smin = |a: f32, b: f32| {
        let h = (FILLET - (a - b).abs()).max(0.0) / FILLET;
        a.min(b) - h * h * FILLET * 0.25
    };
    let mut filled = 0;
    for dy in 0..6u32 {
        for dx in 0..6u32 {
            let (x, y) = (339 - dx, 76 + dy);
            let (a, b) = (dy as f32 + 0.5, dx as f32 + 0.5);
            let want = (0.5 - smin(a, b)).clamp(0.0, 1.0);
            let got = cover(x, y);
            assert!(
                (got - want).abs() <= 0.12,
                "the neck's fillet at ({x}, {y}): coverage {got}, the smooth union {want}"
            );
            if got > 0.5 {
                filled += 1;
            }
        }
    }
    // A fillet of 8 fills the corner's pixels within about 2 px of it.
    assert!(filled >= 3, "the corner is not filled: {filled} pixels");
}
