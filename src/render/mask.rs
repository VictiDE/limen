//! Masks (`limen_materials_v1` version 7): a client's picture of coverage
//! made into the signed distance field the material pass draws a region's
//! outline, bevel and rim from (`passes::material`, `limen_fs_glass_mask`).
//!
//! The outline is where the coverage is one half. Each texel on the edge (a
//! coverage between 0 and 1, or, on a hard edge, a full texel beside an
//! empty one) is a seed: the point of the outline nearest to it, estimated
//! from the coverage (for an antialiased edge the coverage at a texel's
//! centre is one half less its distance to the edge) along the outline's
//! normal (the coverage's Sobel gradient, averaged along the edge), and a
//! texel's length of the outline's tangent through it. Every other texel
//! takes the nearest of its neighbours' seeds, in two sweeps over the
//! picture (8SSEDT, carrying the seeds rather than their distances), and is
//! measured to that seed's piece of tangent: the distance is Euclidean and
//! sub-texel, and its gradient, the normal the bevel and the light are
//! drawn with, turns smoothly along the outline rather than in steps of the
//! grid. The distance is measured up to [`REACH`] texels; it is negative
//! inside.
//!
//! What lies outside the picture is outside the shape, so a shape that
//! touches the picture's border is cut there, as the region's rectangle
//! cuts it anyway.
//!
//! A soft mask (`create_mask`'s softness above 0) also has a height: its
//! coverage blurred by a Gaussian of that standard deviation (three box
//! blurs, each way), the glass's height as if cast from the shape: one half
//! at a long straight edge, rising to 1 inside a stroke wider than the
//! blur, less in a thinner one. It goes beside the distance (`RG16Float`).

/// The most texels a side of a mask.
pub const MAX_SIDE: u32 = 2048;
/// The most texels of one mask.
pub const MAX_TEXELS: u64 = 1 << 20;
/// How far from the outline the distance is measured, in texels; it is
/// this beyond.
pub const REACH: f32 = 64.0;
/// The softest mask: the standard deviation of its height's blur, in
/// texels, at most.
pub const MAX_SOFTNESS: f32 = 32.0;

/// A mask's signed distance field.
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub width: u32,
    pub height: u32,
    /// The signed distance to the outline in texels, negative inside, row
    /// by row, as half floats (the texture's `R16Float`).
    pub texels: Vec<u16>,
    /// How deep the shape is: the largest distance inside, in texels (at
    /// most [`REACH`]).
    pub depth: f32,
    /// The standard deviation of its height's blur, in texels; 0 for a
    /// mask without a height.
    pub softness: f32,
    /// Its height, the coverage blurred (0 to 1), row by row as half
    /// floats; empty for a mask without one.
    pub heights: Vec<u16>,
}

impl Field {
    /// Its texture's texels: the distance, and the height beside it for a
    /// soft mask.
    pub fn texture_texels(&self) -> std::borrow::Cow<'_, [u16]> {
        if self.heights.is_empty() {
            return std::borrow::Cow::Borrowed(&self.texels);
        }
        std::borrow::Cow::Owned(
            self.texels
                .iter()
                .zip(&self.heights)
                .flat_map(|(&d, &h)| [d, h])
                .collect(),
        )
    }
}

/// Reads the coverage of a `width` × `height` picture whose rows are
/// `stride` bytes apart out of `bytes`, and works out its field, with a
/// height blurred by `softness` texels (0: none; at most
/// [`MAX_SOFTNESS`]). `None` if the bytes do not hold the picture.
pub fn field_of(
    bytes: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    softness: f32,
) -> Option<Field> {
    let (w, h, s) = (width as usize, height as usize, stride as usize);
    if w == 0 || h == 0 || s < w || bytes.len() < s * (h - 1) + w {
        return None;
    }
    let mut coverage = Vec::with_capacity(w * h);
    for y in 0..h {
        coverage.extend_from_slice(&bytes[y * s..y * s + w]);
    }
    let mut f = field(&coverage, width, height);
    let softness = if softness.is_finite() {
        softness.clamp(0.0, MAX_SOFTNESS)
    } else {
        0.0
    };
    if softness > 0.0 {
        f.softness = softness;
        f.heights = heights(&coverage, w, h, softness)
            .into_iter()
            .map(half_bits)
            .collect();
    }
    Some(f)
}

/// The signed distance field of a `width` × `height` picture of 8-bit
/// coverage, row by row.
pub fn field(coverage: &[u8], width: u32, height: u32) -> Field {
    let distances = distances(coverage, width as usize, height as usize);
    let depth = distances.iter().fold(0.0f32, |d, &v| d.max(-v)).min(REACH);
    Field {
        width,
        height,
        texels: distances.into_iter().map(half_bits).collect(),
        depth,
        softness: 0.0,
        heights: Vec::new(),
    }
}

/// The coverage (0 to 1) blurred by a Gaussian of standard deviation
/// `sigma` texels, what lies outside the picture empty: three box blurs
/// each way, whose widths give that deviation (each pass a running sum, so
/// the cost does not grow with the blur), over the picture with a border
/// as wide as the three reach together, so what one pass spreads past the
/// picture's edge is there for the next to bring back.
pub fn heights(coverage: &[u8], w: usize, h: usize, sigma: f32) -> Vec<f32> {
    let radii = box_radii(sigma);
    let pad: usize = radii.iter().sum();
    let (pw, ph) = (w + 2 * pad, h + 2 * pad);
    let mut a = vec![0.0f32; pw * ph];
    for y in 0..h {
        for x in 0..w {
            a[(y + pad) * pw + x + pad] = f32::from(coverage[y * w + x]) / 255.0;
        }
    }
    let mut b = vec![0.0; a.len()];
    for radius in radii {
        box_blur(&a, &mut b, pw, ph, radius, 1, pw);
        box_blur(&b, &mut a, ph, pw, radius, pw, 1);
    }
    let mut out = Vec::with_capacity(w * h);
    for y in 0..h {
        out.extend_from_slice(&a[(y + pad) * pw + pad..(y + pad) * pw + pad + w]);
    }
    out
}

/// The radii of three boxes in a row that blur as a Gaussian of standard
/// deviation `sigma` does: widths 2r + 1 of the ideal width's two odd
/// neighbours, as many of each as make the variance right.
fn box_radii(sigma: f32) -> [usize; 3] {
    let n = 3.0;
    let ideal = (12.0 * sigma * sigma / n + 1.0).sqrt();
    let mut lower = ideal.floor() as i64;
    if lower % 2 == 0 {
        lower -= 1;
    }
    let lower = lower.max(1);
    let upper = lower + 2;
    let l = lower as f32;
    let m = ((12.0 * sigma * sigma - n * l * l - 4.0 * n * l - 3.0 * n) / (-4.0 * l - 4.0))
        .round()
        .clamp(0.0, n) as usize;
    std::array::from_fn(|i| {
        let width = if i < m { lower } else { upper };
        (width as usize - 1) / 2
    })
}

/// A box blur of radius `r` along lines of `len` values `along` apart, the
/// lines `across` apart (`count` of them): what lies past a line's ends is
/// empty.
fn box_blur(
    from: &[f32],
    to: &mut [f32],
    len: usize,
    count: usize,
    r: usize,
    along: usize,
    across: usize,
) {
    let scale = 1.0 / (2 * r + 1) as f32;
    for line in 0..count {
        let at = |i: usize| line * across + i * along;
        let mut sum = 0.0f64;
        for i in 0..r.min(len) {
            sum += f64::from(from[at(i)]);
        }
        for i in 0..len {
            if i + r < len {
                sum += f64::from(from[at(i + r)]);
            }
            if i > r {
                sum -= f64::from(from[at(i - r - 1)]);
            }
            to[at(i)] = (sum as f32 * scale).max(0.0);
        }
    }
}

/// The signed distances in texels (negative inside), as `f32`.
pub fn distances(coverage: &[u8], w: usize, h: usize) -> Vec<f32> {
    let a = |x: isize, y: isize| -> f32 {
        if x < 0 || y < 0 || x >= w as isize || y >= h as isize {
            0.0
        } else {
            f32::from(coverage[y as usize * w + x as usize]) / 255.0
        }
    };
    let inside = |x: isize, y: isize| a(x, y) >= 0.5;
    let saturated = |x: isize, y: isize| {
        let c = a(x, y);
        c <= 0.0 || c >= 1.0
    };
    // The edge's texels, each with the direction up the coverage (inwards),
    // from the Sobel operator: a texel the edge crosses (its coverage
    // between), or one of a hard edge (a texel all in beside one all out).
    // A full or empty texel beside one the edge crosses is not: its own
    // coverage says only that the edge is half a texel or more away, and
    // the crossed one beside it says where.
    let mut normals: Vec<Option<[f32; 2]>> = vec![None; w * h];
    for y in 0..h as isize {
        for x in 0..w as isize {
            let v = a(x, y);
            let here = v >= 0.5;
            let edge = (v > 0.0 && v < 1.0)
                || [(1, 0), (-1, 0), (0, 1), (0, -1)]
                    .iter()
                    .any(|(dx, dy)| inside(x + dx, y + dy) != here && saturated(x + dx, y + dy));
            if !edge {
                continue;
            }
            let gx = (a(x + 1, y - 1) + 2.0 * a(x + 1, y) + a(x + 1, y + 1))
                - (a(x - 1, y - 1) + 2.0 * a(x - 1, y) + a(x - 1, y + 1));
            let gy = (a(x - 1, y + 1) + 2.0 * a(x, y + 1) + a(x + 1, y + 1))
                - (a(x - 1, y - 1) + 2.0 * a(x, y - 1) + a(x + 1, y - 1));
            let l = gx.hypot(gy);
            normals[y as usize * w + x as usize] = Some(if l > 1e-6 {
                [gx / l, gy / l]
            } else {
                [0.0, 0.0]
            });
        }
    }
    // Each edge texel's seed: the point of the outline nearest its centre
    // (for an antialiased edge the coverage at a centre is one half less
    // its distance to the edge) and the outline's normal there, the
    // texel's own averaged with its neighbours' along the edge (those
    // facing about the same way), which takes out most of the steps of the
    // grid a single texel's estimate has.
    struct Seed {
        at: [f32; 2],
        normal: [f32; 2],
    }
    let mut seeds = Vec::new();
    let mut nearest = vec![u32::MAX; w * h];
    for y in 0..h {
        for x in 0..w {
            let Some(n) = normals[y * w + x] else {
                continue;
            };
            let mut sum = [0.0f32; 2];
            for dy in -1..=1isize {
                for dx in -1..=1isize {
                    let (nx, ny) = (x as isize + dx, y as isize + dy);
                    if nx < 0 || ny < 0 || nx >= w as isize || ny >= h as isize {
                        continue;
                    }
                    let Some(m) = normals[ny as usize * w + nx as usize] else {
                        continue;
                    };
                    if m[0] * n[0] + m[1] * n[1] > 0.7 {
                        let weight = if dx == 0 && dy == 0 { 2.0 } else { 1.0 };
                        sum = [sum[0] + weight * m[0], sum[1] + weight * m[1]];
                    }
                }
            }
            let l = sum[0].hypot(sum[1]);
            let normal = if l > 1e-6 {
                [sum[0] / l, sum[1] / l]
            } else {
                n
            };
            let off = 0.5 - f32::from(coverage[y * w + x]) / 255.0;
            let c = [x as f32 + 0.5, y as f32 + 0.5];
            nearest[y * w + x] = seeds.len() as u32;
            seeds.push(Seed {
                at: [c[0] + normal[0] * off, c[1] + normal[1] * off],
                normal,
            });
        }
    }
    // The squared distance from texel (x, y) to a seed's piece of the
    // outline: the stretch of its tangent a texel long, centred on it. Its
    // tangent, not its point, so the distance and its gradient are the
    // edge's and not a fan round each seed.
    let distance2 = |s: &Seed, x: usize, y: usize| -> f32 {
        let d = [x as f32 + 0.5 - s.at[0], y as f32 + 0.5 - s.at[1]];
        let across = d[0] * s.normal[0] + d[1] * s.normal[1];
        let along = (d[1] * s.normal[0] - d[0] * s.normal[1]).abs() - 0.5;
        across * across + along.max(0.0).powi(2)
    };
    let mut d2 = vec![f32::INFINITY; w * h];
    for (i, &k) in nearest.iter().enumerate() {
        if k != u32::MAX {
            d2[i] = distance2(&seeds[k as usize], i % w, i / w);
        }
    }
    // Every other texel takes the nearest of its neighbours' seeds, in two
    // sweeps over the picture (8SSEDT, carrying the seeds rather than their
    // distances, so the distance stays Euclidean and sub-texel).
    let mut take = |x: usize, y: usize, from: Option<usize>| {
        let Some(j) = from else { return };
        let k = nearest[j];
        if k == u32::MAX {
            return;
        }
        let i = y * w + x;
        if nearest[i] == k {
            return;
        }
        let d = distance2(&seeds[k as usize], x, y);
        if d < d2[i] {
            d2[i] = d;
            nearest[i] = k;
        }
    };
    let at = |x: isize, y: isize| -> Option<usize> {
        (x >= 0 && y >= 0 && x < w as isize && y < h as isize).then(|| y as usize * w + x as usize)
    };
    // Down: from the row above and the texel to the left; then from the
    // right.
    for y in 0..h {
        let yi = y as isize;
        for x in 0..w {
            let xi = x as isize;
            for (dx, dy) in [(-1, 0), (-1, -1), (0, -1), (1, -1)] {
                take(x, y, at(xi + dx, yi + dy));
            }
        }
        for x in (0..w).rev() {
            take(x, y, at(x as isize + 1, yi));
        }
    }
    // Up: from the row below and the texel to the right; then from the
    // left.
    for y in (0..h).rev() {
        let yi = y as isize;
        for x in (0..w).rev() {
            let xi = x as isize;
            for (dx, dy) in [(1, 0), (1, 1), (0, 1), (-1, 1)] {
                take(x, y, at(xi + dx, yi + dy));
            }
        }
        for x in 0..w {
            take(x, y, at(x as isize - 1, yi));
        }
    }
    (0..w * h)
        .map(|i| {
            let d = d2[i].sqrt().min(REACH);
            if coverage[i] >= 128 { -d } else { d }
        })
        .collect()
}

/// The bits of `v` as an IEEE 754 binary16 (half float), rounded to
/// nearest; values too small for a normal half are 0, too large an
/// infinity (neither occurs within [`REACH`]).
pub fn half_bits(v: f32) -> u16 {
    let bits = v.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32 - 127 + 15;
    let mantissa = bits & 0x7f_ffff;
    if exponent <= 0 {
        return sign;
    }
    if exponent >= 31 {
        return sign | 0x7c00;
    }
    // The carry of the rounding may reach the exponent, which is right.
    let half = ((exponent as u32) << 10) | (mantissa >> 13);
    sign | (half + ((mantissa >> 12) & 1)) as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn from_half(h: u16) -> f32 {
        let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
        let e = i32::from((h >> 10) & 0x1f);
        let m = f32::from(h & 0x3ff);
        if e == 0 {
            return sign * m * 2f32.powi(-24);
        }
        sign * (1.0 + m / 1024.0) * 2f32.powi(e - 15)
    }

    #[test]
    fn half_floats_round_trip_within_their_precision() {
        for v in [0.0f32, 0.5, -0.5, 1.0, 1.25, -3.75, 17.3, -63.9, 64.0] {
            let back = from_half(half_bits(v));
            assert!(
                (back - v).abs() <= v.abs() / 1024.0 + 1e-6,
                "{v} came back {back}"
            );
        }
        assert_eq!(half_bits(1.0), 0x3c00);
        assert_eq!(half_bits(-2.0), 0xc000);
    }

    /// A disc of radius `r` about `c`, antialiased as a rasterizer would:
    /// the coverage of each texel by its centre's distance.
    fn disc(w: usize, h: usize, c: [f32; 2], r: f32) -> Vec<u8> {
        let mut out = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let d = (x as f32 + 0.5 - c[0]).hypot(y as f32 + 0.5 - c[1]) - r;
                out[y * w + x] = ((0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
        out
    }

    #[test]
    fn a_disc_is_measured_from_its_edge_within_a_tenth_of_a_texel() {
        let (w, h, c, r) = (96, 80, [47.3, 39.6], 21.4);
        let d = distances(&disc(w, h, c, r), w, h);
        let mut worst = 0.0f32;
        for y in 0..h {
            for x in 0..w {
                let truth = (x as f32 + 0.5 - c[0]).hypot(y as f32 + 0.5 - c[1]) - r;
                if truth.abs() < REACH - 2.0 {
                    worst = worst.max((d[y * w + x] - truth).abs());
                }
            }
        }
        assert!(worst < 0.1, "off by {worst} texels");
        // Its depth is its radius, about.
        let f = field(&disc(w, h, c, r), w as u32, h as u32);
        assert!((f.depth - r).abs() < 0.75, "depth {}", f.depth);
    }

    /// Along a straight antialiased edge at a slant, the field's gradient
    /// (as the shader takes it: central differences a texel apart) points
    /// the same way everywhere within the bevel: no steps of the texel grid
    /// or of the seeds along the edge show in the normal, so the light and
    /// the bend follow the edge smoothly; and the distance grows evenly
    /// inwards, with no ripple across the stroke.
    #[test]
    fn a_slanted_edge_has_one_normal_and_an_even_distance() {
        let (w, h) = (160usize, 120usize);
        // The edge: the line through (20, 30.37) at 9.5° from the x axis,
        // inside below it.
        let angle = 9.5f32.to_radians();
        let n = [-angle.sin(), angle.cos()];
        let o = [20.0f32, 30.37];
        let signed = |x: f32, y: f32| -((x - o[0]) * n[0] + (y - o[1]) * n[1]);
        let mut a = vec![0u8; w * h];
        for y in 0..h {
            for x in 0..w {
                let d = signed(x as f32 + 0.5, y as f32 + 0.5);
                a[y * w + x] = ((0.5 - d).clamp(0.0, 1.0) * 255.0).round() as u8;
            }
        }
        let d = distances(&a, w, h);
        let at = |x: usize, y: usize| d[y * w + x];
        let mut worst_angle = 0.0f32;
        let mut worst_distance = 0.0f32;
        for x in 30..130 {
            for y in 2..h - 2 {
                let truth = signed(x as f32 + 0.5, y as f32 + 0.5);
                // Within the bevel of a thick stroke: up to 24 texels in.
                if !(-24.0..=4.0).contains(&truth) {
                    continue;
                }
                worst_distance = worst_distance.max((at(x, y) - truth).abs());
                let g = [at(x + 1, y) - at(x - 1, y), at(x, y + 1) - at(x, y - 1)];
                let l = g[0].hypot(g[1]);
                // Outwards: against n.
                let cos = (-(g[0] * n[0] + g[1] * n[1]) / l).clamp(-1.0, 1.0);
                worst_angle = worst_angle.max(cos.acos().to_degrees());
            }
        }
        assert!(worst_angle < 1.0, "the normal turns by {worst_angle}°");
        assert!(worst_distance < 0.05, "off by {worst_distance} texels");
    }

    #[test]
    fn a_hard_edged_bar_is_cut_half_way_between_texels() {
        // Columns 10..20 inside, no antialiasing.
        let (w, h) = (32, 16);
        let mut a = vec![0u8; w * h];
        for y in 0..h {
            for x in 10..20 {
                a[y * w + x] = 255;
            }
        }
        let d = distances(&a, w, h);
        let row = &d[8 * w..9 * w];
        // Texel 9's centre is 0.5 from the edge at 10, texel 10's −0.5.
        assert!(
            (row[9] - 0.5).abs() < 1e-4 && (row[10] + 0.5).abs() < 1e-4,
            "{row:?}"
        );
        assert!(
            (row[5] - 4.5).abs() < 1e-4 && (row[14] + 4.5).abs() < 1e-4,
            "{row:?}"
        );
        assert!((row[25] - 5.5).abs() < 1e-4, "{row:?}");
    }

    #[test]
    fn empty_and_full_pictures_are_as_far_as_measured() {
        let f = field(&[0u8; 16], 4, 4);
        assert!(f.texels.iter().all(|&t| t == half_bits(REACH)));
        assert_eq!(f.depth, 0.0);
        // Full: its border is the outline (outside the picture is outside).
        let d = distances(&[255u8; 25], 5, 5);
        assert!((d[12] + 2.5).abs() < 1e-4, "{d:?}");
    }

    #[test]
    fn rows_are_read_a_stride_apart() {
        let bytes = [0u8, 255, 7, 7, 255, 0, 7, 7, 0, 255];
        let f = field_of(&bytes, 2, 3, 4, 0.0).expect("it fits");
        let g = field(&[0, 255, 255, 0, 0, 255], 2, 3);
        assert_eq!(f, g);
        assert!(field_of(&bytes, 2, 3, 1, 0.0).is_none());
        assert!(field_of(&bytes[..9], 2, 3, 4, 0.0).is_none());
        assert!(field_of(&bytes, 0, 3, 4, 0.0).is_none());
        // Soft: a height beside each distance, the softness at most the
        // softest; none for 0 or less, or for no number.
        let soft = field_of(&bytes, 2, 3, 4, 100.0).expect("it fits");
        assert_eq!((soft.softness, soft.heights.len()), (MAX_SOFTNESS, 6));
        assert_eq!(soft.texture_texels().len(), 12);
        for s in [0.0, -1.0, f32::NAN] {
            assert_eq!(field_of(&bytes, 2, 3, 4, s), Some(g.clone()));
        }
        assert_eq!(g.texture_texels().len(), 6);
    }

    /// The Gaussian's integral up to `x` standard deviations.
    fn phi(x: f32) -> f32 {
        // Abramowitz and Stegun 7.1.26, within 1.5e-7.
        let z = x.abs() / std::f32::consts::SQRT_2;
        let t = 1.0 / (1.0 + 0.327_591_1 * z);
        let poly = t
            * (0.254_829_6
                + t * (-0.284_496_7 + t * (1.421_413_7 + t * (-1.453_152 + t * 1.061_405_4))));
        let erf = 1.0 - poly * (-z * z).exp();
        0.5 * (1.0 + erf.copysign(x))
    }

    #[test]
    fn a_soft_mask_is_its_coverage_blurred_as_by_a_gaussian() {
        // A bar 40 texels wide, its edges half way between texels, across
        // a picture 160 wide and 240 high, read along its middle row (far
        // from its ends): a straight edge's height is one half at the edge
        // and the Gaussian's integral away from it; the middle of a stroke
        // narrower than the blur stays under 1.
        let (w, h) = (160usize, 240usize);
        let (left, right) = (60.0f32, 100.0f32);
        let coverage: Vec<u8> = (0..w * h)
            .map(|i| {
                let x = (i % w) as f32;
                if x >= left && x < right { 255 } else { 0 }
            })
            .collect();
        let row = 120 * w;
        for sigma in [2.0f32, 6.0, 12.0] {
            let heights = heights(&coverage, w, h, sigma);
            let mut worst = 0.0f32;
            for x in 0..w {
                let c = x as f32 + 0.5;
                let want = phi((c - left) / sigma) - phi((c - right) / sigma);
                worst = worst.max((heights[row + x] - want).abs());
            }
            assert!(worst < 0.025, "sigma {sigma}: off by {worst}");
        }
        let wide = heights(&coverage, w, h, 6.0);
        assert!(wide[row + 80] > 0.99, "{}", wide[row + 80]);
        let thin = heights(&coverage, w, h, 24.0);
        assert!(
            thin[row + 80] > 0.5 && thin[row + 80] < 0.65,
            "{}",
            thin[row + 80]
        );
        // Nothing outside the picture: a full one is a straight edge at
        // each side, at a corner one in each direction.
        let full = heights(&[255u8; 64 * 64], 64, 64, 4.0);
        let side = phi(0.5 / 4.0);
        assert!((full[32 * 64] - side).abs() < 0.025, "{}", full[32 * 64]);
        assert!((full[0] - side * side).abs() < 0.025, "{}", full[0]);
        assert!(full[32 * 64 + 32] > 0.999);
    }
}
