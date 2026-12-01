// A directional wipe: the window is uncovered from left to right as it
// opens, and covered from left to right as it closes, with a soft edge of
// 40 logical pixels.
//
//   [motion.shaders]
//   open = "shaders/wipe.wgsl"
//   close = "shaders/wipe.wgsl"

fn wiped(coords: vec2<f32>, anim: WindowAnim, edge_at: f32) -> f32 {
    // The soft edge's width in the window's coordinates.
    let soft = 40.0 / max(anim.size.x, 1.0);
    // From fully left of the window to fully right of it.
    let x = mix(-soft, 1.0 + soft, edge_at);
    return smoothstep(x - soft, x, coords.x);
}

fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    // Shown left of the edge.
    return window_picture(coords) * (1.0 - wiped(coords, anim, anim.progress));
}

fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    // Gone left of the edge.
    return window_picture(coords) * wiped(coords, anim, anim.progress);
}
