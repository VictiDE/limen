// Grainy frost: a frosted glass whose roughness has grain, the way sand-
// blasted glass looks up close. Each grain reads what is behind from a
// little way off (scatter) and is a little lighter or darker; the grains
// stand still, so the glass costs nothing at rest.
//
// Parameters:
//   params[0]: x grain size (logical px), y scatter (px),
//              z grain strength (0..1), w a seed
//   params[1]: the tint, as a colour (its alpha is how much it covers)
// The region's set_blur is how frosted it is under the grain.

// A hash of a grain's cell, two numbers in 0..1, the same on every GPU.
fn grain_hash(cell: vec2<f32>) -> vec2<f32> {
    var v = vec2<u32>(vec2<i32>(cell));
    v = v * vec2<u32>(1664525u, 22695477u) + vec2<u32>(1013904223u, 2891336453u);
    v.x += v.y * 747796405u;
    v.y += v.x * 2891336453u;
    v = v ^ (v >> vec2<u32>(16u));
    return vec2<f32>(v & vec2<u32>(0xffffu)) / 65535.0;
}

fn material(m: MaterialIn) -> vec4<f32> {
    let g = m.params[0];
    let size = max(g.x, 0.5);
    let cell = floor(m.position / size) + vec2<f32>(g.w * 17.0, g.w * 31.0);
    let h = grain_hash(cell);
    let scatter = (h - vec2<f32>(0.5)) * 2.0 * g.y;
    var colour = backdrop_blur(m.position + scatter, m.blur).rgb;
    colour = max(colour * (1.0 + (h.x - 0.5) * 2.0 * g.z), vec3<f32>(0.0));
    let tint = m.params[1];
    return vec4<f32>(colour * (1.0 - tint.a) + tint.rgb, 1.0);
}
