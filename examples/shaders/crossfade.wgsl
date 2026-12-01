// Resize as a crossfade: the old picture and the new one, both stretched to
// the window's size as it moves, the new one taking over as the size
// arrives. Without a resize shader, limen draws the new picture alone,
// stretched the same way.
//
//   [motion.shaders]
//   resize = "shaders/crossfade.wgsl"

fn resize_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    let before = window_prev_picture(coords);
    let after = window_picture(coords);
    return mix(before, after, anim.progress);
}
