// Material pass: glass regions into the linear working image, under the
// surface that declared them.
//
// Each instance is one rounded rectangle. The fragment shader works out the
// signed distance to its edge (per-corner radii; negative inside) for the
// antialiased coverage, then:
//
// 1. refraction: near the edge the glass is a rounded bevel, a circular arc
//    over the refraction band whose tilt grows from 0 at the band's inner
//    side to θ_max at the edge (sin θ = sin θ_max · u, u = 0..1 across the
//    band). A vertical view ray through the bevel bends by Snell's law
//    (index 1.5) and reaches the backdrop further inside, displaced in
//    proportion to tan(θ − asin(sin θ / n)), normalized to `depth` at the
//    edge. θ_max is chosen per region (on the CPU) so that the displacement
//    never grows faster than 0.8 px per pixel: the edge magnifies what is
//    behind it, strongly, but never folds it into a mirrored copy. Red,
//    green and blue use slightly different indices (dispersion). The
//    direction is the distance field's gradient, which is continuous around
//    corners. Where the backdrop would still be squeezed (a depth larger
//    than the band allows), the blur is widened so the edge does not alias;
// 2. the blurred backdrop at the requested σ (see backdrop.rs): the two
//    neighbouring ladder steps, mixed to the requested variance, each read
//    with a cubic B-spline;
// 3. frost: more blur plus a wide, soft scattering halo, both noise-free;
// 4. tone (limen_materials_v1 version 3, `backdrop_tone`): the backdrop's
//    saturation and vibrance, then its luminance brought between a floor
//    and a ceiling, per pixel;
// 5. tint: mixed over in linear light;
// 6. rim light: a thin highlight along the inside of the edge, brighter
//    where the edge faces the light (from above, slightly left);
// 7. a static dither of under one 8-bit step (in the output's sRGB
//    encoding), so smooth dark gradients do not band.
//
// A group (limen_material_group_v1) is one instance whose outline is its
// members' rounded rectangles folded with the protocol's smooth minimum
// (`melt`); the distance and its gradient then stand for the one rectangle
// everywhere above, so the bevel, the bend and the rim follow the united
// outline. Where a fillet turns concave, the bend is held back: there the
// view fans out along the edge, and a full bend would stretch the backdrop
// into streaks.
//
// Everything is premultiplied: the glass is opaque inside the shape and its
// coverage fades the edge over what is below. The coverage is also
// multiplied by the node's opacity and cut by the node's rounded clip, as
// the compose pass does for the surface the glass belongs to.

struct limen_Globals {
    output_size: vec2<f32>,
    // The sharp copy has the output's size; the ladder is padded.
    base_size: vec2<f32>,
    pyramid_size: vec2<f32>,
    // The chains' first level: their mip 0 is this level (1 when the
    // pyramid has no full-resolution levels, which nothing then reads).
    chain_first: f32,
    _pad: f32,
}

@group(0) @binding(0) var<uniform> limen_globals: limen_Globals;
@group(0) @binding(1) var limen_backdrop_sampler: sampler;
@group(0) @binding(2) var limen_base: texture_2d<f32>;
@group(0) @binding(3) var limen_chain_a: texture_2d<f32>;
@group(0) @binding(4) var limen_chain_b: texture_2d<f32>;

// A group's member, in output pixels (see material.rs, `GroupMember`).
struct limen_Member {
    rect: vec4<f32>,
    radii: vec4<f32>,
    bevel_radii: vec4<f32>,
    // x: the fillet (the smooth minimum's width) with the members before it.
    extra: vec4<f32>,
}

@group(0) @binding(5) var<storage, read> limen_members: array<limen_Member>;

struct limen_Region {
    // x, y, width, height in output pixels.
    @location(0) rect: vec4<f32>,
    // The quad drawn: x0, y0, x1, y1, already clipped to the surface.
    @location(1) bounds: vec4<f32>,
    // Corner radii: top left, top right, bottom right, bottom left.
    @location(2) radii: vec4<f32>,
    // Radii of the bevel's distance field (at least the band width).
    @location(3) bevel_radii: vec4<f32>,
    // x: blur σ, y: frost σ, z: refraction depth, w: refraction band.
    @location(4) optics: vec4<f32>,
    // Linear rgb and the mix factor; in high contrast, the fill colour.
    @location(5) tint: vec4<f32>,
    // x: rim intensity, y: rim width, z: opacity, w: highest ladder step.
    @location(6) light: vec4<f32>,
    // x: halo σ, y: halo mix, z: sin θ_max of the bevel.
    @location(7) frost: vec4<f32>,
    // The node's clip: x, y, width, height (width 0: no clip)...
    @location(8) clip_rect: vec4<f32>,
    // ...and its radii, top left, top right, bottom right, bottom left.
    @location(9) clip_radii: vec4<f32>,
    // The backdrop's tone: saturation, vibrance, luminance floor and
    // ceiling sRGB-encoded; (1, 0, 0, 1) leaves it as it is.
    @location(10) tone: vec4<f32>,
    // x: the group's first member, y: how many (0: a plain region).
    @location(11) group: vec4<f32>,
}

struct limen_VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) @interpolate(flat) rect: vec4<f32>,
    @location(1) @interpolate(flat) radii: vec4<f32>,
    @location(2) @interpolate(flat) bevel_radii: vec4<f32>,
    @location(3) @interpolate(flat) optics: vec4<f32>,
    @location(4) @interpolate(flat) tint: vec4<f32>,
    @location(5) @interpolate(flat) light: vec4<f32>,
    @location(6) @interpolate(flat) frost: vec4<f32>,
    @location(7) @interpolate(flat) clip_rect: vec4<f32>,
    @location(8) @interpolate(flat) clip_radii: vec4<f32>,
    @location(9) @interpolate(flat) tone: vec4<f32>,
    @location(10) @interpolate(flat) group: vec4<f32>,
}

@vertex
fn limen_vs_main(@builtin(vertex_index) index: u32, region: limen_Region) -> limen_VertexOutput {
    // Triangle strip: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    let pixel = mix(region.bounds.xy, region.bounds.zw, corner);
    let ndc = vec2<f32>(
        pixel.x / limen_globals.output_size.x * 2.0 - 1.0,
        1.0 - pixel.y / limen_globals.output_size.y * 2.0,
    );
    var out: limen_VertexOutput;
    out.position = vec4<f32>(ndc, 0.0, 1.0);
    out.rect = region.rect;
    out.radii = region.radii;
    out.bevel_radii = region.bevel_radii;
    out.optics = region.optics;
    out.tint = region.tint;
    out.light = region.light;
    out.frost = region.frost;
    out.clip_rect = region.clip_rect;
    out.clip_radii = region.clip_radii;
    out.tone = region.tone;
    out.group = region.group;
    return out;
}

// ---- Shape ---------------------------------------------------------------

fn limen_corner_distance(p: vec2<f32>, centre: vec2<f32>, radius: f32, fallback: vec2<f32>) -> vec3<f32> {
    let v = p - centre;
    let l = length(v);
    if l < 1e-4 {
        return vec3<f32>(-radius, fallback);
    }
    return vec3<f32>(l - radius, v / l);
}

// Signed distance to a rectangle with per-corner radii (negative inside) and
// its gradient (the outward normal of the nearest edge). The radii must fit
// their sides, so the corner areas do not overlap.
fn limen_rounded_rect(p: vec2<f32>, rect: vec4<f32>, r: vec4<f32>) -> vec3<f32> {
    let lo = rect.xy;
    let hi = rect.xy + rect.zw;
    let tl = lo + vec2<f32>(r.x, r.x);
    let tr = vec2<f32>(hi.x - r.y, lo.y + r.y);
    let br = hi - vec2<f32>(r.z, r.z);
    let bl = vec2<f32>(lo.x + r.w, hi.y - r.w);
    if p.x < tl.x && p.y < tl.y {
        return limen_corner_distance(p, tl, r.x, vec2<f32>(-0.7071, -0.7071));
    }
    if p.x > tr.x && p.y < tr.y {
        return limen_corner_distance(p, tr, r.y, vec2<f32>(0.7071, -0.7071));
    }
    if p.x > br.x && p.y > br.y {
        return limen_corner_distance(p, br, r.z, vec2<f32>(0.7071, 0.7071));
    }
    if p.x < bl.x && p.y > bl.y {
        return limen_corner_distance(p, bl, r.w, vec2<f32>(-0.7071, 0.7071));
    }
    var d = lo.x - p.x;
    var g = vec2<f32>(-1.0, 0.0);
    if p.x - hi.x > d {
        d = p.x - hi.x;
        g = vec2<f32>(1.0, 0.0);
    }
    if lo.y - p.y > d {
        d = lo.y - p.y;
        g = vec2<f32>(0.0, -1.0);
    }
    if p.y - hi.y > d {
        d = p.y - hi.y;
        g = vec2<f32>(0.0, 1.0);
    }
    return vec3<f32>(d, g);
}

// The protocol's smooth union of two fields (distance, gradient):
// min(a, b) − h²k'/4 with h = max(k' − |a − b|, 0)/k', and its gradient,
// the two gradients mixed with h/2 for the farther one. The fillet keeps to
// corners: k' = k · clamp(1 − ĝa · ĝb, 0, 1), so two sides that face the
// same way (flush: the gradients agree) get none and do not bulge, while a
// concave corner (at right angles) and two sides facing each other across
// a gap keep the whole k. x is the field, y and z its gradient, w is h (1
// where the two are equally far, 0 where the fillet does not reach) and
// the fillet's width k' is `limen_melt_width` of the same arguments. k 0 is
// the plain union.
fn limen_melt_width(a: vec3<f32>, b: vec3<f32>, k: f32) -> f32 {
    return k * clamp(1.0 - dot(a.yz, b.yz), 0.0, 1.0);
}

fn limen_melt(a: vec3<f32>, b: vec3<f32>, k: f32) -> vec4<f32> {
    let near = select(b, a, a.x <= b.x);
    let far = select(a, b, a.x <= b.x);
    if k <= 0.0 {
        return vec4<f32>(near, 0.0);
    }
    let width = limen_melt_width(a, b, k);
    if width <= 1e-3 {
        return vec4<f32>(near, 0.0);
    }
    let h = max(width - abs(a.x - b.x), 0.0) / width;
    if h <= 0.0 {
        return vec4<f32>(near, 0.0);
    }
    var g = mix(near.yz, far.yz, 0.5 * h);
    let l = length(g);
    if l > 1e-4 {
        g = g / l;
    } else {
        g = near.yz;
    }
    return vec4<f32>(near.x - h * h * width * 0.25, g, h);
}

// The outline at `p`: the region's rounded rectangle, or a group's members
// folded in drawing order. `shape` and `bevel` are distance and gradient of
// the outline and of the bevel's rounder outline; `fillet` is how strongly
// a fillet shapes the pixel (0 to 1) and `width` that fillet's width.
struct limen_Outline {
    shape: vec3<f32>,
    bevel: vec3<f32>,
    fillet: f32,
    width: f32,
}

fn limen_outline(p: vec2<f32>, rect: vec4<f32>, radii: vec4<f32>, bevel_radii: vec4<f32>, group: vec4<f32>, bevel: bool) -> limen_Outline {
    var o: limen_Outline;
    o.fillet = 0.0;
    o.width = 0.0;
    let count = u32(group.y);
    if count == 0u {
        o.shape = limen_rounded_rect(p, rect, radii);
        if bevel {
            o.bevel = limen_rounded_rect(p, rect, bevel_radii);
        }
        return o;
    }
    let first = u32(group.x);
    let m0 = limen_members[first];
    o.shape = limen_rounded_rect(p, m0.rect, m0.radii);
    if bevel {
        o.bevel = limen_rounded_rect(p, m0.rect, m0.bevel_radii);
    }
    for (var i = 1u; i < count; i++) {
        let m = limen_members[first + i];
        let k = m.extra.x;
        let d = limen_rounded_rect(p, m.rect, m.radii);
        let s = limen_melt(o.shape, d, k);
        if s.w > o.fillet {
            o.fillet = s.w;
            o.width = limen_melt_width(o.shape, d, k);
        }
        o.shape = s.xyz;
        if bevel {
            o.bevel = limen_melt(o.bevel, limen_rounded_rect(p, m.rect, m.bevel_radii), k).xyz;
        }
    }
    return o;
}

// How much of the pixel centred at `p` the node's clip lets through: the
// same signed distance and anti-aliasing as the compose pass uses for the
// surface, so glass and surface are cut along the same edge.
fn limen_clip_coverage(p: vec2<f32>, rect: vec4<f32>, radii: vec4<f32>) -> f32 {
    if rect.z <= 0.0 {
        return 1.0;
    }
    let half = rect.zw * 0.5;
    let d = p - (rect.xy + half);
    // y grows downwards: top corners have d.y < 0.
    var r = select(radii.x, radii.y, d.x > 0.0);
    if d.y > 0.0 {
        r = select(radii.w, radii.z, d.x > 0.0);
    }
    let q = abs(d) - half + vec2<f32>(r);
    let distance = min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - r;
    return clamp(0.5 - distance, 0.0, 1.0);
}

// ---- Backdrop ------------------------------------------------------------

fn limen_ladder_sigma(k: u32) -> f32 {
    if k == 0u {
        return 0.0;
    }
    return exp2(f32(k) * 0.5);
}

// Cubic B-spline reconstruction of mip `level` from four bilinear fetches
// (Sigg and Hadwiger, GPU Gems 2, chapter 20). `p` is in output pixels.
fn limen_bspline(t: texture_2d<f32>, p: vec2<f32>, level: u32) -> vec3<f32> {
    let scale = exp2(f32(level));
    let size = limen_globals.pyramid_size / scale;
    let tc = p / scale - 0.5;
    let i = floor(tc);
    let f = tc - i;
    let f2 = f * f;
    let f3 = f2 * f;
    let w0 = (1.0 - 3.0 * f + 3.0 * f2 - f3) / 6.0;
    let w1 = (4.0 - 6.0 * f2 + 3.0 * f3) / 6.0;
    let w2 = (1.0 + 3.0 * f + 3.0 * f2 - 3.0 * f3) / 6.0;
    let w3 = f3 / 6.0;
    let g0 = w0 + w1;
    let g1 = w2 + w3;
    let h0 = (i - 0.5 + w1 / g0) / size;
    let h1 = (i + 1.5 + w3 / g1) / size;
    let lod = f32(level) - limen_globals.chain_first;
    let s00 = textureSampleLevel(t, limen_backdrop_sampler, vec2<f32>(h0.x, h0.y), lod).rgb;
    let s10 = textureSampleLevel(t, limen_backdrop_sampler, vec2<f32>(h1.x, h0.y), lod).rgb;
    let s01 = textureSampleLevel(t, limen_backdrop_sampler, vec2<f32>(h0.x, h1.y), lod).rgb;
    let s11 = textureSampleLevel(t, limen_backdrop_sampler, vec2<f32>(h1.x, h1.y), lod).rgb;
    return g0.y * (g0.x * s00 + g1.x * s10) + g1.y * (g0.x * s01 + g1.x * s11);
}

fn limen_ladder_step(p: vec2<f32>, k: u32) -> vec3<f32> {
    if k == 0u {
        return textureSampleLevel(limen_base, limen_backdrop_sampler, p / limen_globals.base_size, 0.0).rgb;
    }
    if (k & 1u) == 1u {
        return limen_bspline(limen_chain_a, p, (k - 1u) / 2u);
    }
    return limen_bspline(limen_chain_b, p, (k - 2u) / 2u);
}

// The backdrop at `p` blurred with σ = `sigma` output pixels: the two
// ladder steps around σ, mixed so that the variance is σ².
fn limen_backdrop(p: vec2<f32>, sigma: f32, top: u32) -> vec3<f32> {
    if sigma <= 0.001 || top == 0u {
        return limen_ladder_step(p, 0u);
    }
    var lo = 0u;
    let kf = 2.0 * log2(sigma);
    if kf >= 1.0 {
        lo = u32(floor(kf));
    }
    if lo >= top {
        return limen_ladder_step(p, top);
    }
    let hi = lo + 1u;
    let s_lo = limen_ladder_sigma(lo);
    let s_hi = limen_ladder_sigma(hi);
    let w = clamp((sigma * sigma - s_lo * s_lo) / (s_hi * s_hi - s_lo * s_lo), 0.0, 1.0);
    // On a step (within rounding), read that step alone: the ladder only
    // computes the steps the CPU expects to be read.
    if w < 0.001 {
        return limen_ladder_step(p, lo);
    }
    if w > 0.999 {
        return limen_ladder_step(p, hi);
    }
    return mix(limen_ladder_step(p, lo), limen_ladder_step(p, hi), w);
}

// ---- Refraction ----------------------------------------------------------

const limen_IOR: f32 = 1.5;
// Red bends a little less and blue a little more than green.
const limen_IOR_RED: f32 = 1.485;
const limen_IOR_BLUE: f32 = 1.52;

// tan of the deviation of a vertical ray entering a surface tilted by θ
// (s = sin θ).
fn limen_deviation(s: f32, ior: f32) -> f32 {
    return tan(asin(s) - asin(s / ior));
}

// The displacement profile across the band, 0 at its inner side (u = 0) and
// 1 at the edge (u = 1) for IOR.
fn limen_bevel(u: f32, ior: f32, tilt: f32) -> f32 {
    return limen_deviation(tilt * u, ior) / limen_deviation(tilt, limen_IOR);
}

// d bevel / d u for IOR.
fn limen_bevel_slope(u: f32, tilt: f32) -> f32 {
    let s = min(tilt * u, 0.999);
    let t = limen_deviation(s, limen_IOR);
    let d = 1.0 / sqrt(1.0 - s * s) - 1.0 / (limen_IOR * sqrt(1.0 - s * s / (limen_IOR * limen_IOR)));
    return (1.0 + t * t) * tilt * d / limen_deviation(tilt, limen_IOR);
}

// ---- Colour --------------------------------------------------------------

fn limen_srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

fn limen_linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let low = c * 12.92;
    let high = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(high, low, c <= vec3<f32>(0.0031308));
}

// A 32-bit hash of a pixel (PCG-style), the same on every GPU.
fn limen_hash(p: vec2<u32>, salt: u32) -> f32 {
    var v = p.x * 1664525u + p.y * 22695477u + salt * 2891336453u;
    v = v * 747796405u + 2891336453u;
    v = ((v >> ((v >> 28u) + 4u)) ^ v) * 277803737u;
    v = (v >> 22u) ^ v;
    return f32(v) / 4294967295.0;
}

// Triangular noise in (−1, 1), static per output pixel, scaled to under one
// step of the 8-bit sRGB encoding at the colour's own level.
fn limen_dither(c: vec3<f32>, pixel: vec2<f32>) -> vec3<f32> {
    let p = vec2<u32>(pixel);
    let n = limen_hash(p, 1u) + limen_hash(p, 2u) - 1.0;
    let e = limen_linear_to_srgb(clamp(c, vec3<f32>(0.0), vec3<f32>(1.0)));
    let step = 1.0 / 255.0;
    let up = limen_srgb_to_linear(min(e + vec3<f32>(step), vec3<f32>(1.0)));
    let down = limen_srgb_to_linear(max(e - vec3<f32>(step), vec3<f32>(0.0)));
    let lsb = (up - down) * 0.5;
    return max(c + n * lsb * 0.75, vec3<f32>(0.0));
}

// ---- Tone (limen_materials_v1 version 3) ---------------------------------
//
// set_saturation and set_luminance_range, on the backdrop as blurred, bent
// and frosted, before the tint. `tone` is saturation, vibrance, and the
// luminance floor and ceiling sRGB-encoded. Each part is skipped when its
// values leave the backdrop as it is, so a region without them is drawn
// bit for bit as before version 3. The curve is the protocol's, word for
// word (limen-protocols docs/materials.md, "Backdrop tone").

// Relative luminance of linear BT.709/sRGB.
const limen_LUMA: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);

fn limen_srgb_encode1(x: f32) -> f32 {
    return limen_linear_to_srgb(vec3<f32>(clamp(x, 0.0, 1.0))).x;
}

fn limen_srgb_decode1(x: f32) -> f32 {
    return limen_srgb_to_linear(vec3<f32>(clamp(x, 0.0, 1.0))).x;
}

fn limen_backdrop_tone(c: vec3<f32>, tone: vec4<f32>) -> vec3<f32> {
    var colour = c;
    let saturation = tone.x;
    let vibrance = tone.y;
    if saturation != 1.0 || vibrance != 0.0 {
        // Around the colour's own grey, so the luminance stays; vibrance
        // lifts muted colours (low chroma in the encoded values) more.
        let y = dot(colour, limen_LUMA);
        let hi = max(colour.r, max(colour.g, colour.b));
        let lo = min(colour.r, min(colour.g, colour.b));
        let chroma = limen_srgb_encode1(hi) - limen_srgb_encode1(lo);
        let factor = saturation * (1.0 + vibrance * (1.0 - chroma));
        colour = max(vec3<f32>(y) + (colour - vec3<f32>(y)) * factor, vec3<f32>(0.0));
    }

    let floor_e = tone.z;
    let ceiling_e = tone.w;
    if ceiling_e < 1.0 || floor_e > 0.0 {
        let y = dot(colour, limen_LUMA);
        let l = limen_srgb_encode1(y);
        // The ceiling: a soft minimum of the lightness and the ceiling,
        // white to exactly the ceiling. A ceiling of 0 is black.
        let c_e = max(ceiling_e, 1e-3);
        var l2 = l;
        if ceiling_e < 1.0 {
            let k = 1.0 / (c_e * c_e * c_e) - 1.0;
            l2 = l * pow(1.0 + k * l * l * l, -1.0 / 3.0);
        }
        // The floor: black to exactly the floor, the ceiling kept.
        if floor_e > 0.0 {
            let r = floor_e / c_e;
            l2 = pow(floor_e * floor_e * floor_e + l2 * l2 * l2 * (1.0 - r * r * r), 1.0 / 3.0);
        }
        var y2 = limen_srgb_decode1(l2);
        if ceiling_e <= 0.0 {
            y2 = 0.0;
        }
        if y2 <= y {
            // Darker: the colour kept.
            colour = colour * select(0.0, y2 / y, y > 0.0);
        } else {
            // Lighter: a veil of white light.
            colour = colour + (vec3<f32>(1.0) - colour) * ((y2 - y) / max(1.0 - y, 1e-6));
        }
    }
    return colour;
}

// ---- Fragment ------------------------------------------------------------

const limen_LIGHT: vec2<f32> = vec2<f32>(-0.371391, -0.928477);
const limen_RIM_GAIN: f32 = 0.55;

@fragment
fn limen_fs_glass(in: limen_VertexOutput) -> @location(0) vec4<f32> {
    let p = in.position.xy;
    let o = limen_outline(p, in.rect, in.radii, in.bevel_radii, in.group, in.optics.z > 0.0 && in.optics.w > 0.0);
    let c = limen_glass(in, p, o);
    if c.a <= 0.0 {
        discard;
    }
    return c;
}

// The glass at `p` with the outline `o` (the region's rounded rectangle, a
// group's members, or a mask's picture: material_mask.wgsl); nothing where
// it does not cover the pixel.
fn limen_glass(in: limen_VertexOutput, p: vec2<f32>, o: limen_Outline) -> vec4<f32> {
    let shape = o.shape;
    let coverage = clamp(0.5 - shape.x, 0.0, 1.0) * in.light.z
        * limen_clip_coverage(p, in.clip_rect, in.clip_radii);
    if coverage <= 0.0 {
        return vec4<f32>(0.0);
    }

    let sigma = in.optics.x;
    let frost_sigma = in.optics.y;
    let depth = in.optics.z;
    let band = in.optics.w;
    let top = u32(in.light.w);

    var direction = vec2<f32>(0.0);
    var shift = vec3<f32>(0.0);
    var squeeze = 0.0;
    if depth > 0.0 && band > 0.0 {
        let bevel_field = o.bevel;
        // 1 at the edge (and in the corners beyond the bevel's own shape),
        // 0 at the inner side of the band and further in.
        let u = clamp(1.0 + bevel_field.x / band, 0.0, 1.0);
        let tilt = in.frost.z;
        direction = bevel_field.yz;
        shift = depth * vec3<f32>(limen_bevel(u, limen_IOR_RED, tilt), limen_bevel(u, limen_IOR, tilt), limen_bevel(u, limen_IOR_BLUE, tilt));
        if u > 0.0 && u < 1.0 {
            // How much faster the sample moves than the pixel, across the
            // edge: past 1, neighbouring pixels skip backdrop texels.
            let stretch = abs(1.0 - depth * limen_bevel_slope(u, tilt) / band);
            squeeze = min(0.5 * sqrt(max(stretch * stretch - 1.0, 0.0)), depth);
        }
        // In a concave fillet of width k the inward directions fan out: a
        // sample s further in than a pixel at depth t is stretched along the
        // edge by about 1 + s / (k + t). It is kept under 1.8 there.
        if o.fillet > 0.0 && shift.g > 0.0 {
            let room = 0.8 * (o.width + max(-shape.x, 0.0));
            shift *= mix(1.0, min(1.0, room / shift.g), o.fillet);
        }
    }

    let blur = sqrt(sigma * sigma + frost_sigma * frost_sigma + squeeze * squeeze);
    var colour: vec3<f32>;
    if shift.g > 0.01 {
        colour = vec3<f32>(
            limen_backdrop(p - direction * shift.r, blur, top).r,
            limen_backdrop(p - direction * shift.g, blur, top).g,
            limen_backdrop(p - direction * shift.b, blur, top).b,
        );
    } else {
        colour = limen_backdrop(p, blur, top);
    }

    // Frost: a share of the light scatters widely.
    let halo_mix = in.frost.y;
    if halo_mix > 0.0 {
        let halo = limen_backdrop(p - direction * shift.g, in.frost.x, top);
        colour = mix(colour, halo, halo_mix);
    }

    colour = limen_backdrop_tone(colour, in.tone);

    colour = mix(colour, in.tint.rgb, in.tint.a);

    let rim_intensity = in.light.x;
    let rim_width = in.light.y;
    if rim_intensity > 0.0 && rim_width > 0.0 {
        let inside = max(-shape.x, 0.0);
        let falloff = 1.0 - clamp(inside / rim_width, 0.0, 1.0);
        let facing = dot(shape.yz, limen_LIGHT);
        let lit = 0.25 + 0.75 * max(facing, 0.0) + 0.4 * max(-facing, 0.0);
        colour += vec3<f32>(rim_intensity * limen_RIM_GAIN * lit * falloff * falloff);
    }

    colour = limen_dither(colour, p);
    return vec4<f32>(colour * coverage, coverage);
}

// High contrast: the region as an opaque fill of the high-contrast colour
// (its tint's alpha is 1). Lean (the card short of memory, no capture to
// read): the region's tint over what is behind, at the tint's own amount,
// in the region's shape: glass without blur. A luminance ceiling still
// holds there, as a hard one: what is behind shows at `ceiling` of its
// strength (linear), so white comes to the ceiling as on real glass and
// everything darker comes down in proportion. Saturation and the floor
// need the backdrop and are left out.
@fragment
fn limen_fs_fill(in: limen_VertexOutput) -> @location(0) vec4<f32> {
    let shape = limen_outline(in.position.xy, in.rect, in.radii, in.bevel_radii, in.group, false).shape;
    let c = limen_fill(in, shape.x);
    if c.a <= 0.0 {
        discard;
    }
    return c;
}

// The fill where the outline's distance is `d`; nothing where it does not
// cover the pixel.
fn limen_fill(in: limen_VertexOutput, d: f32) -> vec4<f32> {
    let cover = clamp(0.5 - d, 0.0, 1.0) * in.light.z
        * limen_clip_coverage(in.position.xy, in.clip_rect, in.clip_radii);
    if in.tone.w < 1.0 {
        let behind = limen_srgb_decode1(in.tone.w) * (1.0 - in.tint.a);
        let alpha = cover * (1.0 - behind);
        if alpha <= 0.0 {
            return vec4<f32>(0.0);
        }
        return vec4<f32>(in.tint.rgb * cover * in.tint.a, alpha);
    }
    let coverage = cover * in.tint.a;
    if coverage <= 0.0 {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(in.tint.rgb * coverage, coverage);
}
