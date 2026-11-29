//! The cursor as captures see it.
//!
//! limen draws no client cursor surfaces yet: the DRM backend draws its own
//! arrow over every frame (`backend::drm::cursor`), and the headless backend
//! draws none. Captures follow the DRM backend: with `paint_cursors` the
//! same arrow is drawn into the captured frame by the same pass, and a
//! cursor session hands out the arrow as an image of its own, rasterized
//! here on the CPU with the shader's outline, so that it needs no GPU and
//! no dmabuf. When client cursor surfaces are drawn, both take them from
//! the same place.

/// The arrow's quad in arrow units (one unit is one pixel at scale 1), as
/// in `backend/drm/cursor.rs`.
pub const ARROW: (f32, f32) = (14.0, 20.0);

/// The arrow's tip is its hotspot: the image's top-left corner.
pub const HOTSPOT: (i32, i32) = (0, 0);

/// The size of the cursor image at `scale`, in buffer pixels.
pub fn image_size(scale: f64) -> (u32, u32) {
    (
        (f64::from(ARROW.0) * scale).ceil().max(1.0) as u32,
        (f64::from(ARROW.1) * scale).ceil().max(1.0) as u32,
    )
}

/// The arrow at `scale` as ARGB8888 (bytes B, G, R, A; premultiplied,
/// sRGB-encoded), `size` from [`image_size`], rows without padding.
pub fn arrow_argb(size: (u32, u32), scale: f64) -> Vec<u8> {
    let mut pixels = Vec::with_capacity((size.0 * size.1 * 4) as usize);
    for y in 0..size.1 {
        for x in 0..size.0 {
            // The pixel's centre in arrow units.
            let p = [
                ((f64::from(x) + 0.5) / scale) as f32,
                ((f64::from(y) + 0.5) / scale) as f32,
            ];
            let d = arrow_distance(p) * scale as f32;
            let outer = (0.5 - (d - 1.2)).clamp(0.0, 1.0);
            let inner = (0.5 - d).clamp(0.0, 1.0);
            // White fill over a black outline: the linear colour is
            // inner / outer, premultiplied after encoding.
            let colour = if outer > 0.0 {
                crate::render::color::linear_to_srgb(inner / outer) * outer
            } else {
                0.0
            };
            let c = (colour * 255.0).round() as u8;
            let a = (outer * 255.0).round() as u8;
            pixels.extend_from_slice(&[c, c, c, a]);
        }
    }
    pixels
}

/// Signed distance to the arrow polygon, negative inside (the shader's).
fn arrow_distance(p: [f32; 2]) -> f32 {
    const V: [[f32; 2]; 7] = [
        [0.5, 0.5],
        [0.5, 16.0],
        [4.5, 12.5],
        [7.5, 18.5],
        [10.0, 17.5],
        [7.0, 11.5],
        [12.0, 11.5],
    ];
    let sub = |a: [f32; 2], b: [f32; 2]| [a[0] - b[0], a[1] - b[1]];
    let dot = |a: [f32; 2], b: [f32; 2]| a[0] * b[0] + a[1] * b[1];
    let mut d = dot(sub(p, V[0]), sub(p, V[0]));
    let mut s = 1.0;
    let mut j = 6;
    for (i, vi) in V.iter().enumerate() {
        let vi = *vi;
        let e = sub(V[j], vi);
        let w = sub(p, vi);
        let t = (dot(w, e) / dot(e, e)).clamp(0.0, 1.0);
        let b = [w[0] - e[0] * t, w[1] - e[1] * t];
        d = d.min(dot(b, b));
        let c = [p[1] >= vi[1], p[1] < V[j][1], e[0] * w[1] > e[1] * w[0]];
        if c.iter().all(|c| *c) || c.iter().all(|c| !*c) {
            s = -s;
        }
        j = i;
    }
    s * d.sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_arrow_is_white_inside_black_at_the_edge_and_clear_outside() {
        let size = image_size(1.0);
        assert_eq!(size, (14, 20));
        let pixels = arrow_argb(size, 1.0);
        let at = |x: u32, y: u32| {
            let i = ((y * size.0 + x) * 4) as usize;
            [pixels[i], pixels[i + 1], pixels[i + 2], pixels[i + 3]]
        };
        // Inside the shaft.
        assert_eq!(at(3, 8), [255, 255, 255, 255]);
        // Outside, to the right of the shaft.
        assert_eq!(at(12, 3), [0, 0, 0, 0]);
        // On the left edge: half white fill, half black outline, opaque
        // (as the GPU pass draws it: the quad starts at the edge).
        let edge = at(0, 8);
        assert!(edge[3] == 255 && (150..220).contains(&edge[0]), "{edge:?}");
        // Just right of the arrow's right edge at that row: outline only.
        let outline = at(9, 8);
        assert!(outline[3] > 0 && outline[0] < outline[3] / 2, "{outline:?}");
        // Premultiplied: no colour above alpha.
        for p in pixels.as_chunks::<4>().0 {
            assert!(p[0] <= p[3]);
        }
    }

    #[test]
    fn the_image_grows_with_the_scale() {
        assert_eq!(image_size(2.0), (28, 40));
        assert_eq!(image_size(1.5), (21, 30));
    }
}
