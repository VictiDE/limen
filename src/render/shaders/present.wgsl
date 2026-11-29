// Present pass: the linear working image into the output's format.
//
// SDR only for now: values are clamped to [0, 1]. If the target format is an
// `*Srgb` format the hardware encodes on write; otherwise ENCODE_SRGB is set
// and the shader encodes.

override ENCODE_SRGB: bool = false;
// The target's channel order is BGR although its format says RGB (see
// `OutputEncoding::swap_rb`).
override SWAP_RB: bool = false;

@group(0) @binding(0) var working: texture_2d<f32>;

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

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let texel = textureLoad(working, vec2<i32>(position.xy), 0);
    var rgb = clamp(texel.rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if ENCODE_SRGB {
        rgb = linear_to_srgb(rgb);
    }
    if SWAP_RB {
        rgb = rgb.bgr;
    }
    return vec4<f32>(rgb, 1.0);
}
