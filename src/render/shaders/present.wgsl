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
    let texel = textureLoad(working, pixel, 0);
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
