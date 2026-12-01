// Glass melt: the window dissolves into (and condenses out of) frosted
// glass. Each spot of the window goes at its own moment, from a smooth
// noise; around the moving edge the picture is blurred, as if seen through
// frosted glass, and a thin rim of light runs along it.
//
//   [motion.shaders]
//   open = "shaders/glass-melt.wgsl"
//   close = "shaders/glass-melt.wgsl"

// A hash and a value noise (no texture: a shader has no resources of its
// own).
fn hash(p: vec2<f32>) -> f32 {
    let q = fract(p * vec2<f32>(123.34, 456.21));
    let r = q + dot(q, q + 45.32);
    return fract(r.x * r.y);
}

fn noise(p: vec2<f32>) -> f32 {
    let i = floor(p);
    let f = fract(p);
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash(i);
    let b = hash(i + vec2<f32>(1.0, 0.0));
    let c = hash(i + vec2<f32>(0.0, 1.0));
    let d = hash(i + vec2<f32>(1.0, 1.0));
    return mix(mix(a, b, u.x), mix(c, d, u.x), u.y);
}

// Two octaves, in logical pixels, so the grain does not depend on the
// window's size; the seed moves it for every animation.
fn field(coords: vec2<f32>, anim: WindowAnim) -> f32 {
    let p = coords * anim.size / 90.0 + vec2<f32>(anim.seed * 37.0);
    return 0.65 * noise(p) + 0.35 * noise(p * 2.7);
}

// The picture blurred over about `radius` logical pixels: eight taps on a
// ring and the centre.
fn frosted(coords: vec2<f32>, anim: WindowAnim, radius: f32) -> vec4<f32> {
    let reach = vec2<f32>(radius) / max(anim.size, vec2<f32>(1.0));
    var sum = window_picture(coords);
    for (var i = 0; i < 8; i++) {
        let angle = f32(i) * 0.785398;
        sum += window_picture(coords + vec2<f32>(cos(angle), sin(angle)) * reach);
    }
    return sum / 9.0;
}

// `shown` goes from 0 (gone) to 1 (whole).
fn melt(coords: vec2<f32>, anim: WindowAnim, shown: f32) -> vec4<f32> {
    let edge = 0.12;
    // A spot is shown while its value of the field is below `t`: 1 kept,
    // 0 gone, in between on the melting edge.
    let t = shown * (1.0 + edge);
    let k = 1.0 - smoothstep(t - edge, t, field(coords, anim));
    let near_edge = 1.0 - abs(k * 2.0 - 1.0);
    let colour = mix(window_picture(coords), frosted(coords, anim, 10.0), near_edge);
    // A rim of light on the edge, where the picture is.
    let rim = vec3<f32>(0.9, 0.95, 1.0) * 0.35 * near_edge * colour.a;
    return vec4<f32>(colour.rgb + rim, colour.a) * k;
}

fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    return melt(coords, anim, anim.progress);
}

fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    return melt(coords, anim, 1.0 - anim.progress);
}
