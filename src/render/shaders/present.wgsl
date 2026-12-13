// Present pass: the linear working image into the output's format.
//
// SDR only for now: values are clamped to [0, 1]. If the target format is an
// `*Srgb` format the hardware encodes on write; otherwise ENCODE_SRGB is set
// and the shader encodes.

override ENCODE_SRGB: bool = false;
// The target's channel order is BGR although its format says RGB (see
// `OutputEncoding::swap_rb`).
override SWAP_RB: bool = false;
// Keep alpha, premultiplied (the cursor plane's image); else alpha is 1.
override KEEP_ALPHA: bool = false;

@group(0) @binding(0) var working: texture_2d<f32>;

// Where the output's frame is in the working image and how it is turned
// (`PresentParams`): the target is in the mode's orientation, the working
// image upright.
struct Params {
    // wl_output.transform: 0 normal, 1 90, 2 180, 3 270, 4 flipped,
    // 5 flipped-90, 6 flipped-180, 7 flipped-270.
    transform: u32,
    offset: vec2<u32>,
    size: vec2<u32>,
}
@group(0) @binding(1) var<uniform> params: Params;

// The cursor, laid over the working image as this pass reads it
// (`PresentCursor`): its texture (a client buffer or a theme image,
// sRGB-encoded, premultiplied), where it is in the working image and which
// texture coordinates its corners show. Nothing where `enabled` is 0.
// Under it, for a capture, the plates: rectangles of the working image
// shown as a plain plate (a secret window's place, `crate::capture`).
@group(1) @binding(0) var cursor_texture: texture_2d<f32>;
@group(1) @binding(1) var cursor_sampler: sampler;
struct Cursor {
    // x0, y0, x1, y1 in working-image pixels.
    rect: vec4<f32>,
    origin: vec2<f32>,
    across: vec2<f32>,
    down: vec2<f32>,
    enabled: u32,
    plate_count: u32,
    // x0, y0, x1, y1 in working-image pixels; the first `plate_count`.
    plates: array<vec4<f32>, 16>,
}
@group(2) @binding(0) var<uniform> cursor: Cursor;

// A plate's colour, in linear light: a dark neutral grey (sRGB 46).
const PLATE: vec3<f32> = vec3<f32>(0.0273);

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // One triangle that covers the whole target.
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
}

fn linear_to_srgb(c: vec3<f32>) -> vec3<f32> {
    let low = c * 12.92;
    let high = 1.055 * pow(c, vec3<f32>(1.0 / 2.4)) - vec3<f32>(0.055);
    return select(high, low, c <= vec3<f32>(0.0031308));
}

// The upright pixel shown at `p` (a pixel centre of the target, whose
// size is `t`): the inverse of the transform. The same as
// `crate::output::upright_pixel`, which is tested.
fn upright(p: vec2<f32>, t: vec2<f32>) -> vec2<f32> {
    switch params.transform {
        // The inverse of 90 is 270 and the other way round; the flips are
        // their own inverses.
        case 1u: { return vec2<f32>(p.y, t.x - p.x); }
        case 2u: { return vec2<f32>(t.x - p.x, t.y - p.y); }
        case 3u: { return vec2<f32>(t.y - p.y, p.x); }
        case 4u: { return vec2<f32>(t.x - p.x, p.y); }
        case 5u: { return vec2<f32>(p.y, p.x); }
        case 6u: { return vec2<f32>(p.x, t.y - p.y); }
        case 7u: { return vec2<f32>(t.y - p.y, t.x - p.x); }
        default: { return p; }
    }
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let rotated = params.transform == 1u || params.transform == 3u
        || params.transform == 5u || params.transform == 7u;
    let size = vec2<f32>(params.size);
    let target_size = select(size, size.yx, rotated);
    let at = upright(position.xy, target_size);
    let pixel = vec2<i32>(floor(at)) + vec2<i32>(params.offset);
    var texel = textureLoad(working, pixel, 0);
    let at_centre = vec2<f32>(pixel) + vec2<f32>(0.5);
    for (var i = 0u; i < min(cursor.plate_count, 16u); i++) {
        let r = cursor.plates[i];
        if all(at_centre >= r.xy) && all(at_centre < r.zw) {
            texel = vec4<f32>(PLATE, 1.0);
        }
    }
    // The cursor over everything, in linear light, as the compose pass
    // would blend one more quad (sampled the same way at the pixel's
    // centre, decoded the same way).
    let centre = vec2<f32>(pixel) + vec2<f32>(0.5);
    let sample_uv = cursor.origin
        + (centre.x - cursor.rect.x) / (cursor.rect.z - cursor.rect.x) * cursor.across
        + (centre.y - cursor.rect.y) / (cursor.rect.w - cursor.rect.y) * cursor.down;
    // Sampled outside any branch (uniform control flow), used inside it.
    let s = textureSampleLevel(cursor_texture, cursor_sampler, sample_uv, 0.0);
    if cursor.enabled != 0u && all(centre >= cursor.rect.xy) && all(centre < cursor.rect.zw) {
        var rgb = vec3<f32>(0.0);
        if s.a > 0.0 {
            rgb = srgb_to_linear(clamp(s.rgb / s.a, vec3<f32>(0.0), vec3<f32>(1.0))) * s.a;
        }
        texel = vec4<f32>(rgb, s.a) + texel * (1.0 - s.a);
    }
    var rgb = clamp(texel.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    var alpha = 1.0;
    if KEEP_ALPHA {
        alpha = clamp(texel.a, 0.0, 1.0);
        if alpha > 0.0 {
            rgb = clamp(texel.rgb / alpha, vec3<f32>(0.0), vec3<f32>(1.0));
        }
    }
    if ENCODE_SRGB {
        rgb = linear_to_srgb(rgb);
    }
    if KEEP_ALPHA {
        // The hardware encodes sRGB formats before this is stored, so
        // there premultiplying the encoded value is not possible here:
        // the cursor image is a UNORM format (ENCODE_SRGB set).
        rgb = rgb * alpha;
    }
    if SWAP_RB {
        rgb = rgb.bgr;
    }
    return vec4<f32>(rgb, alpha);
}
