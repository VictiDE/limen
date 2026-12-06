// Compose pass: textured quads into the linear working image.
//
// Client pixels are sRGB-encoded with premultiplied alpha. They are
// un-premultiplied, decoded to linear light and premultiplied again before
// blending (blend state: One, OneMinusSrcAlpha). Opacity and the clip
// coverage scale the premultiplied result.

struct Globals {
    // Output size in physical pixels.
    output_size: vec2<f32>,
    _pad: vec2<f32>,
    // The background, written by the fill (linear, premultiplied).
    fill: vec4<f32>,
}

@group(0) @binding(0) var<uniform> globals: Globals;
@group(1) @binding(0) var surface_texture: texture_2d<f32>;
@group(1) @binding(1) var surface_sampler: sampler;

struct Quad {
    // x, y, width, height in output pixels.
    @location(0) dst: vec4<f32>,
    // Texture coordinates: the top-left corner's (xy), and what moving
    // across the width adds (zw)...
    @location(1) src: vec4<f32>,
    // x: opacity; y: 1 when the buffer has no alpha channel; z: 1 when
    // clipped.
    @location(2) params: vec4<f32>,
    // The clip: x, y, width, height in output pixels...
    @location(3) clip_rect: vec4<f32>,
    // ...and the radii top-left, top-right, bottom-right, bottom-left.
    @location(4) clip_radii: vec4<f32>,
    // ...and what moving down the height adds (xy). Rotated and flipped
    // buffers have both.
    @location(5) src_y: vec4<f32>,
    // A window's effects (`scene::fx`), by params.w: 1 colour (fx_a:
    // saturation, brightness; fx_b: tint rgb, amount; fx_c: dim rgb,
    // amount); 2 a shadow, no texture read (fx_a: sigma, spread, dx, dy;
    // fx_b: its colour, premultiplied; the clip is the shape that casts
    // it, also cut out of it).
    @location(6) fx_a: vec4<f32>,
    @location(7) fx_b: vec4<f32>,
    @location(8) fx_c: vec4<f32>,
}

struct VertexOutput {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) @interpolate(flat) params: vec4<f32>,
    @location(2) @interpolate(flat) clip_rect: vec4<f32>,
    @location(3) @interpolate(flat) clip_radii: vec4<f32>,
    @location(4) @interpolate(flat) fx_a: vec4<f32>,
    @location(5) @interpolate(flat) fx_b: vec4<f32>,
    @location(6) @interpolate(flat) fx_c: vec4<f32>,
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
    out.uv = quad.src.xy + corner.x * quad.src.zw + corner.y * quad.src_y.xy;
    out.params = quad.params;
    out.clip_rect = quad.clip_rect;
    out.clip_radii = quad.clip_radii;
    out.fx_a = quad.fx_a;
    out.fx_b = quad.fx_b;
    out.fx_c = quad.fx_c;
    return out;
}

fn srgb_to_linear(c: vec3<f32>) -> vec3<f32> {
    let low = c / 12.92;
    let high = pow((c + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
    return select(high, low, c <= vec3<f32>(0.04045));
}

// How much of the pixel centred at `p` lies inside the rounded rectangle:
// a signed distance with one pixel of anti-aliasing.
fn rounded_rect_coverage(p: vec2<f32>, rect: vec4<f32>, radii: vec4<f32>) -> f32 {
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

// The signed distance to a rounded rectangle (negative inside).
fn rounded_rect_distance(p: vec2<f32>, rect: vec4<f32>, radii: vec4<f32>) -> f32 {
    let half = rect.zw * 0.5;
    let d = p - (rect.xy + half);
    var r = select(radii.x, radii.y, d.x > 0.0);
    if d.y > 0.0 {
        r = select(radii.w, radii.z, d.x > 0.0);
    }
    let q = abs(d) - half + vec2<f32>(r);
    return min(max(q.x, q.y), 0.0) + length(max(q, vec2<f32>(0.0))) - r;
}

// erf, to within 1.5e-7 (Abramowitz and Stegun 7.1.26).
fn erf_approx(x: f32) -> f32 {
    let s = sign(x);
    let a = abs(x);
    let t = 1.0 / (1.0 + 0.3275911 * a);
    let y = 1.0 - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t + 0.254829592) * t * exp(-a * a);
    return s * y;
}

// A window's shadow: the shape (the clip) moved and grown, blurred by a
// Gaussian (the distance to its edge through the Gaussian's integral:
// exact along straight edges, close at the corners), cut out under the
// shape itself.
fn shadow(in: VertexOutput) -> vec4<f32> {
    let sigma = max(in.fx_a.x, 1e-3);
    let spread = in.fx_a.y;
    let rect = vec4<f32>(
        in.clip_rect.xy + in.fx_a.zw - vec2<f32>(spread),
        in.clip_rect.zw + vec2<f32>(2.0 * spread),
    );
    let radii = select(in.clip_radii + vec4<f32>(spread), vec4<f32>(0.0), in.clip_radii <= vec4<f32>(0.0));
    let d = rounded_rect_distance(in.position.xy, rect, radii);
    let coverage = 0.5 - 0.5 * erf_approx(d / (sigma * 1.41421356));
    let inside = rounded_rect_coverage(in.position.xy, in.clip_rect, in.clip_radii);
    return in.fx_b * (coverage * (1.0 - inside) * in.params.x);
}

// A window's colour (`scene::fx::ColorOps`) on a premultiplied linear
// colour of alpha `a`.
fn colour_ops(rgb_in: vec3<f32>, a: f32, in: VertexOutput) -> vec3<f32> {
    var rgb = rgb_in;
    let y = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    rgb = max(vec3<f32>(y) + (rgb - vec3<f32>(y)) * in.fx_a.x, vec3<f32>(0.0));
    rgb = rgb * in.fx_a.y;
    rgb = mix(rgb, in.fx_b.rgb * a, in.fx_b.w);
    rgb = mix(rgb, in.fx_c.rgb * a, in.fx_c.w);
    return rgb;
}

@fragment
fn fs_main(in: VertexOutput) -> @location(0) vec4<f32> {
    // Sampled before any branch (uniform control flow).
    var texel = textureSample(surface_texture, surface_sampler, in.uv);
    if in.params.w > 1.5 {
        return shadow(in);
    }
    if in.params.y > 0.5 {
        texel.a = 1.0;
    }
    var rgb = vec3<f32>(0.0);
    if texel.a > 0.0 {
        rgb = srgb_to_linear(clamp(texel.rgb / texel.a, vec3<f32>(0.0), vec3<f32>(1.0))) * texel.a;
    }
    if in.params.w > 0.5 {
        rgb = colour_ops(rgb, texel.a, in);
    }
    var weight = in.params.x;
    if in.params.z > 0.5 {
        weight *= rounded_rect_coverage(in.position.xy, in.clip_rect, in.clip_radii);
    }
    return vec4<f32>(rgb, texel.a) * weight;
}

// The fill: one triangle over the whole target, cut by the scissor, that
// writes the background (no blending).
@vertex
fn vs_fill(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
}

@fragment
fn fs_fill() -> @location(0) vec4<f32> {
    return globals.fill;
}
