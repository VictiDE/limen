// Fade and scale: a window grows from 92 % of its size while it fades in,
// and shrinks the same way while it fades out.
//
//   [motion.shaders]
//   open = "shaders/fade-scale.wgsl"
//   close = "shaders/fade-scale.wgsl"
//
// Colours are linear light with premultiplied alpha: multiplying the
// picture by a number fades it.

const SMALLEST: f32 = 0.92;

// The picture scaled by `s` around the window's centre.
fn scaled(coords: vec2<f32>, s: f32) -> vec4<f32> {
    return window_picture((coords - vec2<f32>(0.5)) / s + vec2<f32>(0.5));
}

fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    // progress_raw may pass 1 on a curve that overshoots: the window then
    // grows a little past its size and comes back.
    let s = mix(SMALLEST, 1.0, anim.progress_raw);
    return scaled(coords, s) * anim.progress;
}

fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    let s = mix(1.0, SMALLEST, anim.progress);
    return scaled(coords, s) * (1.0 - anim.progress);
}
