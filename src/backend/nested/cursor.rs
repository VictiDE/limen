//! The cursor limen shows over its window on the host: the DRM backend's
//! arrow (`drm/cursor.wgsl`: white, a black outline, antialiased), drawn on
//! the CPU into an `Argb8888` image for a host cursor surface. Hosts with
//! `wp_cursor_shape_v1` get the shape `default` instead, from their theme.

/// The arrow's polygon in arrow units (one unit = one pixel at scale 1),
/// the same as the DRM cursor's.
const ARROW: [(f32, f32); 7] = [
    (0.5, 0.5),
    (0.5, 16.0),
    (4.5, 12.5),
    (7.5, 18.5),
    (10.0, 17.5),
    (7.0, 11.5),
    (12.0, 11.5),
];

/// Size of the arrow's image in arrow units.
pub const SIZE: (u32, u32) = (14, 20);

/// Signed distance to the polygon, negative inside (Inigo Quilez).
fn distance(p: (f32, f32)) -> f32 {
    let sub = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0, a.1 - b.1);
    let dot = |a: (f32, f32), b: (f32, f32)| a.0 * b.0 + a.1 * b.1;
    let w0 = sub(p, ARROW[0]);
    let mut d = dot(w0, w0);
    let mut s = 1.0;
    let mut j = ARROW.len() - 1;
    for (i, &vi) in ARROW.iter().enumerate() {
        let e = sub(ARROW[j], vi);
        let w = sub(p, vi);
        let t = (dot(w, e) / dot(e, e)).clamp(0.0, 1.0);
        let b = (w.0 - e.0 * t, w.1 - e.1 * t);
        d = d.min(dot(b, b));
        let c = [p.1 >= vi.1, p.1 < ARROW[j].1, e.0 * w.1 > e.1 * w.0];
        if c.iter().all(|x| *x) || c.iter().all(|x| !*x) {
            s = -s;
        }
        j = i;
    }
    s * d.sqrt()
}

/// The arrow at an integer `scale`: `(width, height, pixels)`, pixels as
/// premultiplied `Argb8888` (little-endian B, G, R, A), rows top to bottom.
/// The hot spot is the top-left corner.
pub fn arrow(scale: u32) -> (u32, u32, Vec<u8>) {
    let scale = scale.max(1);
    let (w, h) = (SIZE.0 * scale, SIZE.1 * scale);
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let local = (
                (x as f32 + 0.5) / scale as f32,
                (y as f32 + 0.5) / scale as f32,
            );
            let d = distance(local) * scale as f32;
            let outer = (0.5 - (d - 1.2)).clamp(0.0, 1.0);
            let inner = (0.5 - d).clamp(0.0, 1.0);
            let a = (outer * 255.0).round() as u8;
            let c = (inner * 255.0).round().min(f32::from(a)) as u8;
            pixels.extend_from_slice(&[c, c, c, a]);
        }
    }
    (w, h, pixels)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arrow_is_white_inside_black_at_the_edge_and_clear_outside() {
        let (w, h, px) = arrow(1);
        assert_eq!((w, h), SIZE);
        let at = |x: u32, y: u32| {
            let i = ((y * w + x) * 4) as usize;
            [px[i], px[i + 1], px[i + 2], px[i + 3]]
        };
        assert_eq!(at(3, 8), [255, 255, 255, 255]);
        assert_eq!(at(13, 2), [0, 0, 0, 0]);
        // On the left edge: half the fill, the outline opaque.
        let edge = at(0, 8);
        assert!(edge[3] == 255 && edge[0] <= 128, "{edge:?}");
        // Below the tail, outside the outline.
        assert_eq!(at(1, 19)[3], 0);
        let (w2, h2, _) = arrow(2);
        assert_eq!((w2, h2), (28, 40));
    }
}
