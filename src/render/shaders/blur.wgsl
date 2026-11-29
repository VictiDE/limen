// Backdrop pyramid: one separable Gaussian pass, optionally halving the
// resolution along its axis.
//
// The kernel comes from the CPU as bilinear taps: each tap sits between two
// texels so that one filtered fetch gives both their weighted sum. Taps are
// placed along `axis`; the other coordinate is always a texel centre.
//
// The input's valid area may be smaller than its texture (the scratch image
// is shared by levels of every size). Positions past its edge are mirrored
// back into it and kept half a texel inside, so that a fetch never blends in
// texels from outside the valid area.

struct Params {
    // Valid texels of the input, and the size of the whole input texture.
    in_valid: vec2<f32>,
    in_texture: vec2<f32>,
    // (1, 0) for a horizontal pass, (0, 1) for a vertical one.
    axis: vec2<f32>,
    // x: 1 when the output has half the input's resolution along the axis;
    // y: number of taps.
    mode: vec2<f32>,
    // x: offset from the output texel's centre in input texels; y: weight.
    taps: array<vec4<f32>, 16>,
}

@group(0) @binding(0) var input: texture_2d<f32>;
@group(0) @binding(1) var input_sampler: sampler;
@group(0) @binding(2) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // One triangle that covers the viewport.
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
}

// Mirrors p into [0, n] (edge-inclusive reflection, repeated), then keeps it
// half a texel inside so the bilinear fetch stays in the valid area.
fn mirror(p: f32, n: f32) -> f32 {
    let period = 2.0 * n;
    var t = p - period * floor(p / period);
    if t > n {
        t = period - t;
    }
    return clamp(t, 0.5, n - 0.5);
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let along = dot(position.xy, params.axis);
    let across = dot(position.xy, params.axis.yx);
    // The output texel's centre in input texels: with halving, output texel
    // i covers input texels 2i and 2i+1 and its centre lies between them.
    var centre = along;
    if params.mode.x > 0.5 {
        centre = along * 2.0;
    }
    let n = dot(params.in_valid, params.axis);
    let count = u32(params.mode.y);
    var sum = vec4<f32>(0.0);
    for (var i = 0u; i < count; i += 1u) {
        let tap = params.taps[i];
        let a = mirror(centre + tap.x, n);
        let texel = params.axis * a + params.axis.yx * across;
        sum += textureSampleLevel(input, input_sampler, texel / params.in_texture, 0.0) * tap.y;
    }
    return sum;
}
