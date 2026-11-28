// Compose pass: textured quads into the linear working image.
//
// Client pixels are sRGB-encoded with premultiplied alpha. They are
// un-premultiplied, decoded to linear light and premultiplied again before
// blending (blend state: One, OneMinusSrcAlpha).

struct Globals {
    // Output size in physical pixels.
    output_size: vec2<f32>,
    _pad: vec2<f32>,
}

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var surface_texture: texture_2d<f32>;
@group(1) @binding(1) var surface_sampler: sampler;

struct Quad {
    // x, y, width, height in output pixels.
    @location(0) dst: vec4<f32>,
    // u, v, width, height in texture coordinates.
    @location(1) src: vec4<f32>,
    // x: opacity; y: 1 when the buffer has no alpha channel.
    @location(2) params: vec4<f32>,
}

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) params: vec4<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32, quad: Quad) -> VertexOutput {
    // Triangle strip: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    let pixel = quad.dst.xy + corner * quad.dst.zw;
    let ndc = vec2<f32>(
        pixel.x / globals.output_size.x * 2.0 - 1.0,
        1.0 - pixel.y / globals.output_size.y * 2.0,
    );
    var out: VertexOutput;
    out.position = vec4<f32>(ndc, 0.0, 1.0);
    out.uv = quad.src.xy + corner * quad.src.zw;
    out.params = quad.params;
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    var texel = textureSample(surface_texture, surface_sampler, in.uv);
    if in.params.y > 0.5 {
        texel.a = 1.0;
    }
    var rgb = vec3<f32>(0.0);
    if texel.a > 0.0 {
        rgb = srgb_to_linear(clamp(texel.rgb / texel.a, vec3<f32>(0.0), vec3<f32>(1.0))) * texel.a;
    }
    return vec4<f32>(rgb, texel.a) * in.params.x;
}
