//! Outputs: where they are in the global logical space, what they show
//! there, and how they are described on the command line and in
//! `limen.toml`.
//!
//! - [`layout`]: where outputs go (configured positions, the rest left to
//!   right), pure;
//! - [`spec`]: `--outputs` / `--output` for the headless backend, and the
//!   test helpers that add, remove and change outputs at run time;
//! - [`management`]: what the layout and the outputs' modes, scales and
//!   transforms are, wherever they are changed from (`limen.toml`, a
//!   backend, `wlr-output-management`);
//! - [`gamma`]: gamma ramps, as the display applies them after the frame
//!   (night light).
//! - [`power`]: outputs powered off and on (DPMS), woken by input, and the
//!   laptop lid.
//!
//! An output's area in the global space is its mode in logical pixels
//! (mode size divided by the scale, rounded, then rotated by the
//! transform: smithay's layer map computes it the same way) at its
//! position (`Output::current_location`). The scene keeps the list of
//! outputs that are part of the layout ([`crate::scene::Scene::outputs`]);
//! every other module asks it.

pub mod gamma;
pub mod layout;
pub mod management;
pub mod power;
pub mod spec;

use smithay::{
    output::Output,
    utils::{Logical, Point, Rectangle, Size, Transform},
};

pub use spec::OutputSpec;

/// An output that is in no layout: what a confinement to an output the
/// window manager no longer has confines to (nothing).
pub fn detached_output() -> Output {
    Output::new(
        "detached".into(),
        smithay::output::PhysicalProperties {
            size: (0, 0).into(),
            subpixel: smithay::output::Subpixel::Unknown,
            make: String::new(),
            model: String::new(),
        },
    )
}

/// The denominator of every output scale: limen keeps scales multiples of
/// 1/120, the unit of `wp_fractional_scale_v1` (what clients are told to
/// draw at), so the scale limen draws an output at is the one clients draw
/// at and the one the window manager is told exactly
/// (`limen_output_v1.scale`, in 120ths).
pub const SCALE_DENOMINATOR: f64 = 120.0;

/// `scale` rounded to the nearest multiple of 1/120 (at least 1/120): a
/// configured 1.33 becomes 160/120, and 1.1015625 (1.1 as `wl_fixed`, from
/// wlr-output-management) becomes 1.1.
pub fn snap_scale(scale: f64) -> f64 {
    f64::from(scale_120(scale)) / SCALE_DENOMINATOR
}

/// `scale` in 120ths, rounded to the nearest (at least 1).
pub fn scale_120(scale: f64) -> u32 {
    (scale * SCALE_DENOMINATOR).round().max(1.0) as u32
}

/// The output's area in the global logical space.
pub fn logical_area(output: &Output) -> Rectangle<i32, Logical> {
    Rectangle::new(output.current_location(), logical_size(output))
}

/// The output's logical size: its mode divided by its scale, rotated by
/// its transform. Zero without a mode.
pub fn logical_size(output: &Output) -> Size<i32, Logical> {
    output
        .current_mode()
        .map(|mode| {
            logical_size_of(
                (mode.size.w, mode.size.h),
                output.current_scale().fractional_scale(),
                output.current_transform(),
            )
        })
        .unwrap_or_default()
}

/// The logical size of a mode of `size` pixels at `scale`, rotated by
/// `transform`.
pub fn logical_size_of(size: (i32, i32), scale: f64, transform: Transform) -> Size<i32, Logical> {
    let logical: Size<i32, Logical> = smithay::utils::Size::<f64, smithay::utils::Physical>::from(
        (f64::from(size.0), f64::from(size.1)),
    )
    .to_logical(scale)
    .to_i32_round();
    transform.transform_size(logical)
}

/// The size of the frame an output's working image has: its mode in
/// pixels, rotated by its transform (the frame is composed upright and
/// turned into the mode's orientation by the present pass).
pub fn upright_pixel_size(output: &Output) -> (u32, u32) {
    let Some(mode) = output.current_mode() else {
        return (0, 0);
    };
    let size = output.current_transform().transform_size(mode.size);
    (size.w.max(0) as u32, size.h.max(0) as u32)
}

/// Whether `point` lies inside `rect` (the right and bottom edges
/// excluded).
pub fn contains(rect: Rectangle<i32, Logical>, point: Point<f64, Logical>) -> bool {
    let (x, y) = (f64::from(rect.loc.x), f64::from(rect.loc.y));
    point.x >= x
        && point.y >= y
        && point.x < x + f64::from(rect.size.w)
        && point.y < y + f64::from(rect.size.h)
}

/// The point of `rect` nearest to `point` (inside it: within the last
/// pixel of each edge).
pub fn nearest_in(
    rect: Rectangle<i32, Logical>,
    point: Point<f64, Logical>,
) -> Point<f64, Logical> {
    let clamp = |v: f64, lo: i32, len: i32| {
        v.clamp(
            f64::from(lo),
            f64::from(lo) + (f64::from(len) - 1.0).max(0.0),
        )
    };
    (
        clamp(point.x, rect.loc.x, rect.size.w),
        clamp(point.y, rect.loc.y, rect.size.h),
    )
        .into()
}

/// The area two rectangles have in common, as a number of logical pixels.
pub fn overlap(a: [f64; 4], b: Rectangle<i32, Logical>) -> f64 {
    let (bx, by) = (f64::from(b.loc.x), f64::from(b.loc.y));
    let (bw, bh) = (f64::from(b.size.w), f64::from(b.size.h));
    let w = (a[0] + a[2]).min(bx + bw) - a[0].max(bx);
    let h = (a[1] + a[3]).min(by + bh) - a[1].max(by);
    if w > 0.0 && h > 0.0 { w * h } else { 0.0 }
}

/// `victi-config`'s transform as smithay's.
pub fn transform_from_config(t: victi_config::Transform) -> Transform {
    use victi_config::Transform as T;
    match t {
        T::Normal => Transform::Normal,
        T::Rotate90 => Transform::_90,
        T::Rotate180 => Transform::_180,
        T::Rotate270 => Transform::_270,
        T::Flipped => Transform::Flipped,
        T::Flipped90 => Transform::Flipped90,
        T::Flipped180 => Transform::Flipped180,
        T::Flipped270 => Transform::Flipped270,
    }
}

/// The name a transform has in `limen.toml`, in specs and the debug state.
pub fn transform_name(t: Transform) -> &'static str {
    match t {
        Transform::Normal => "normal",
        Transform::_90 => "90",
        Transform::_180 => "180",
        Transform::_270 => "270",
        Transform::Flipped => "flipped",
        Transform::Flipped90 => "flipped-90",
        Transform::Flipped180 => "flipped-180",
        Transform::Flipped270 => "flipped-270",
    }
}

/// Parses a transform name ([`transform_name`]).
pub fn parse_transform(s: &str) -> Result<Transform, String> {
    ALL_TRANSFORMS
        .into_iter()
        .find(|t| transform_name(*t) == s)
        .ok_or_else(|| {
            format!(
                "unknown transform {s:?} (normal, 90, 180, 270, flipped, flipped-90, \
                 flipped-180, flipped-270)"
            )
        })
}

/// Every transform, in `wl_output.transform` order.
pub const ALL_TRANSFORMS: [Transform; 8] = [
    Transform::Normal,
    Transform::_90,
    Transform::_180,
    Transform::_270,
    Transform::Flipped,
    Transform::Flipped90,
    Transform::Flipped180,
    Transform::Flipped270,
];

/// The index of a transform in `wl_output.transform` order (what the
/// present shader takes).
pub fn transform_index(t: Transform) -> u32 {
    ALL_TRANSFORMS.iter().position(|x| *x == t).unwrap_or(0) as u32
}

/// Where the pixel at `target` of an output's frame (in the mode's
/// orientation, of `target_size`) comes from in the upright working image:
/// the inverse of the output transform. This is what the present shader
/// computes (`present.wgsl`), kept here to be tested.
pub fn upright_pixel(
    transform: Transform,
    target: (u32, u32),
    target_size: (u32, u32),
) -> (u32, u32) {
    // Pixel centres, so that the integer result is exact.
    let p: Point<f64, Logical> = (f64::from(target.0) + 0.5, f64::from(target.1) + 0.5).into();
    let area: Size<f64, Logical> = (f64::from(target_size.0), f64::from(target_size.1)).into();
    let q = inverse(transform).transform_point_in(p, &area);
    (q.x.floor() as u32, q.y.floor() as u32)
}

/// The rectangle of the frame in the mode's orientation that shows the
/// upright rectangle `rect` (of an upright frame of `upright_size`).
pub fn frame_rect(
    transform: Transform,
    rect: crate::render::damage::Rect,
    upright_size: (u32, u32),
) -> crate::render::damage::Rect {
    let area: Size<f64, Logical> = (f64::from(upright_size.0), f64::from(upright_size.1)).into();
    let a = transform.transform_point_in(
        Point::<f64, Logical>::from((f64::from(rect.x0), f64::from(rect.y0))),
        &area,
    );
    let b = transform.transform_point_in(
        Point::<f64, Logical>::from((f64::from(rect.x1), f64::from(rect.y1))),
        &area,
    );
    crate::render::damage::Rect::new(
        a.x.min(b.x).round() as i32,
        a.y.min(b.y).round() as i32,
        a.x.max(b.x).round() as i32,
        a.y.max(b.y).round() as i32,
    )
}

/// Where the upright pixel `upright` (of an upright frame of
/// `upright_size`) is in the frame in the mode's orientation: the output
/// transform applied, as the present pass applies it.
pub fn frame_pixel(
    transform: Transform,
    upright: (u32, u32),
    upright_size: (u32, u32),
) -> (u32, u32) {
    let p: Point<f64, Logical> = (f64::from(upright.0) + 0.5, f64::from(upright.1) + 0.5).into();
    let area: Size<f64, Logical> = (f64::from(upright_size.0), f64::from(upright_size.1)).into();
    let q = transform.transform_point_in(p, &area);
    (q.x.floor() as u32, q.y.floor() as u32)
}

/// The transform that undoes `t`, for smithay's `transform_point_in`.
/// Rotations by 90 and 270 undo each other; 180 and every flipped
/// transform (a reflection) undo themselves. (smithay's
/// `Transform::invert` swaps flipped-90 and flipped-270, which does not
/// undo its own `transform_point_in`.)
pub fn inverse(t: Transform) -> Transform {
    match t {
        Transform::_90 => Transform::_270,
        Transform::_270 => Transform::_90,
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_snap_to_120ths() {
        assert_eq!(scale_120(1.25), 150);
        assert_eq!(scale_120(1.1), 132);
        assert_eq!(scale_120(1.33), 160);
        // 1.1 as wl_fixed (wlr-output-management), 282/256.
        assert_eq!(scale_120(1.1015625), 132);
        assert_eq!(scale_120(2.0), 240);
        assert_eq!(scale_120(0.001), 1);
        assert_eq!(snap_scale(1.1015625), 1.1);
        assert_eq!(snap_scale(1.33), 160.0 / 120.0);
        assert_eq!(snap_scale(1.5), 1.5);
        // Snapping is idempotent.
        for n in 1..=960 {
            let s = f64::from(n) / 120.0;
            assert_eq!(scale_120(snap_scale(s)), n);
        }
    }

    #[test]
    fn logical_size_divides_rounds_and_rotates() {
        assert_eq!(
            logical_size_of((1920, 1080), 1.5, Transform::Normal),
            (1280, 720).into()
        );
        assert_eq!(
            logical_size_of((1920, 1080), 1.0, Transform::_90),
            (1080, 1920).into()
        );
        assert_eq!(
            logical_size_of((2560, 1440), 1.25, Transform::Flipped270),
            (1152, 2048).into()
        );
    }

    /// The present pass turns the upright frame into the mode's
    /// orientation the way a client turns its surface into a buffer with
    /// the same `wl_surface.set_buffer_transform` (so a client drawing a
    /// pre-rotated buffer for a rotated output could be scanned out
    /// directly): for 90, the frame's top-left corner lands at the top-right
    /// of the mode, its top-right at the bottom-right.
    #[test]
    fn rotated_frames_follow_the_buffer_transform_rule() {
        // Upright 4x2, mode 2x4.
        let at = |t, x, y| upright_pixel(t, (x, y), (2, 4));
        assert_eq!(at(Transform::_90, 1, 0), (0, 0));
        assert_eq!(at(Transform::_90, 1, 3), (3, 0));
        assert_eq!(at(Transform::_90, 0, 0), (0, 1));
        assert_eq!(at(Transform::_270, 0, 3), (0, 0));
        // 180 and the flips keep the size.
        let at = |t, x, y| upright_pixel(t, (x, y), (4, 2));
        assert_eq!(at(Transform::_180, 3, 1), (0, 0));
        assert_eq!(at(Transform::Flipped, 3, 0), (0, 0));
        assert_eq!(at(Transform::Flipped180, 0, 1), (0, 0));
        // The same rule as the buffer transform of surfaces: the upright
        // pixel's centre, mapped through `surface_to_buffer_uv`, lands in
        // the target pixel.
        for t in ALL_TRANSFORMS {
            let upright = (5u32, 3u32);
            let target_size = {
                let s = t.transform_size(Size::<u32, Logical>::from(upright));
                (s.w, s.h)
            };
            for ty in 0..target_size.1 {
                for tx in 0..target_size.0 {
                    let (ux, uy) = upright_pixel(t, (tx, ty), target_size);
                    assert!(ux < upright.0 && uy < upright.1, "{t:?}");
                    let uv = [
                        (f64::from(ux) + 0.5) / f64::from(upright.0),
                        (f64::from(uy) + 0.5) / f64::from(upright.1),
                    ];
                    let [s, v] = crate::protocol::surface::surface_to_buffer_uv(t, uv);
                    let back = (
                        (s * f64::from(target_size.0)).floor() as u32,
                        (v * f64::from(target_size.1)).floor() as u32,
                    );
                    assert_eq!(back, (tx, ty), "{t:?}");
                }
            }
        }
    }

    /// A rectangle of the upright frame lands where the present pass puts
    /// its pixels.
    #[test]
    fn frame_rectangles_follow_the_present_pass() {
        use crate::render::damage::Rect;
        let upright = (5u32, 3u32);
        for t in ALL_TRANSFORMS {
            let target_size = {
                let s = t.transform_size(Size::<u32, Logical>::from(upright));
                (s.w, s.h)
            };
            for y in 0..upright.1 {
                for x in 0..upright.0 {
                    let (tx, ty) = frame_pixel(t, (x, y), upright);
                    assert_eq!(upright_pixel(t, (tx, ty), target_size), (x, y), "{t:?}");
                    let r = frame_rect(
                        t,
                        Rect::new(x as i32, y as i32, x as i32 + 1, y as i32 + 1),
                        upright,
                    );
                    assert_eq!(
                        r,
                        Rect::new(tx as i32, ty as i32, tx as i32 + 1, ty as i32 + 1),
                        "{t:?}"
                    );
                }
            }
            let whole = frame_rect(t, Rect::of_size(upright), upright);
            assert_eq!(whole, Rect::of_size(target_size), "{t:?}");
        }
    }

    #[test]
    fn transforms_have_names() {
        for t in ALL_TRANSFORMS {
            assert_eq!(parse_transform(transform_name(t)), Ok(t));
        }
        assert!(parse_transform("45").is_err());
    }

    #[test]
    fn nearest_points_stay_inside() {
        let r = Rectangle::new((100, 0).into(), (50, 20).into());
        assert_eq!(nearest_in(r, (0.0, 30.0).into()), (100.0, 19.0).into());
        assert_eq!(nearest_in(r, (120.5, 3.0).into()), (120.5, 3.0).into());
        assert!(contains(r, (149.9, 19.9).into()));
        assert!(!contains(r, (150.0, 0.0).into()));
    }
}
