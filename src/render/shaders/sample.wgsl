// Screen colour: the first step of averaging an output's frame into cells
// (`render::passes::sample`, `protocol::screen_colour`).
//
// The target has one texel per block of the frame (BLOCKS x BLOCKS of them).
// Each texel is the mean, in linear light, of its block's pixels, read two
// by two: one filtered tap at the corner shared by four pixels averages
// them. Every pixel inside a rectangle of `rects` (a secret window, a
// protected prompt, an exclusive layer surface, glass that read one of
// them) counts as NEUTRAL before anything is averaged. Alpha holds how many
// pixels the mean is of, so the cells are weighted exactly on the CPU.

// sRGB 128 / 255, in linear light.
const NEUTRAL: vec3<f32> = vec3<f32>(0.21586050);
const MAX_RECTS: u32 = 32u;

struct Params {
    // The output's frame in the working image: its top-left corner and its
    // size, in pixels.
    origin: vec2<f32>,
    size: vec2<f32>,
    // One over the working image's size.
    texel: vec2<f32>,
    // Blocks across and down.
    blocks: vec2<f32>,
    count: u32,
    pad0: u32,
    pad1: u32,
    pad2: u32,
    // x0, y0, x1, y1 in the frame's pixels, on even pixels.
    rects: array<vec4<f32>, 32>,
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var frame_sampler: sampler;
@group(0) @binding(2) var<uniform> params: Params;

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return vec4<f32>(uv * vec2<f32>(2.0, -2.0) + vec2<f32>(-1.0, 1.0), 0.0, 1.0);
}

// A block's first and last-plus-one pixel along one axis, on even pixels.
fn edge(i: f32, size: f32, blocks: f32) -> f32 {
    return 2.0 * floor(i * size / (2.0 * blocks));
}

fn inside(p: vec2<f32>, r: vec4<f32>) -> bool {
    return p.x >= r.x && p.y >= r.y && p.x < r.z && p.y < r.w;
}

@fragment
fn fs_main(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let b = floor(position.xy);
    let lo = vec2<f32>(
        edge(b.x, params.size.x, params.blocks.x),
        edge(b.y, params.size.y, params.blocks.y),
    );
    let hi = vec2<f32>(
        edge(b.x + 1.0, params.size.x, params.blocks.x),
        edge(b.y + 1.0, params.size.y, params.blocks.y),
    );
    let pixels = (hi.x - lo.x) * (hi.y - lo.y);
    if pixels <= 0.0 {
        return vec4<f32>(0.0);
    }
    // The rectangles that meet this block; a block wholly inside one is
    // neutral without reading anything.
    var meets = false;
    let n = min(params.count, MAX_RECTS);
    for (var i = 0u; i < n; i++) {
        let r = params.rects[i];
        if r.x <= lo.x && r.y <= lo.y && r.z >= hi.x && r.w >= hi.y {
            return vec4<f32>(NEUTRAL, pixels);
        }
        if r.x < hi.x && r.y < hi.y && r.z > lo.x && r.w > lo.y {
            meets = true;
        }
    }
    var sum = vec3<f32>(0.0);
    var taps = 0.0;
    for (var y = lo.y; y < hi.y; y += 2.0) {
        for (var x = lo.x; x < hi.x; x += 2.0) {
            // The corner shared by pixels (x, y) to (x + 1, y + 1).
            let corner = vec2<f32>(x + 1.0, y + 1.0);
            var c = clamp(
                textureSampleLevel(frame, frame_sampler, (params.origin + corner) * params.texel, 0.0).rgb,
                vec3<f32>(0.0),
                vec3<f32>(1.0),
            );
            if meets {
                for (var i = 0u; i < n; i++) {
                    if inside(vec2<f32>(x, y), params.rects[i]) {
                        c = NEUTRAL;
                        break;
                    }
                }
            }
            sum += c;
            taps += 1.0;
        }
    }
    return vec4<f32>(sum / max(taps, 1.0), pixels);
}
