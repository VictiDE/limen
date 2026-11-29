// The DRM backend's software cursor: an arrow drawn over the finished
// frame, white with a black outline, antialiased.

struct Cursor {
    // Top-left corner (the hot spot) and size of the quad, in output pixels.
    rect: vec4<f32>,
    // Output size in pixels; x: scale of the arrow.
    viewport: vec4<f32>,
}

@group(0) @binding(0) var<uniform> cursor: Cursor;

struct VertexOut {
    @builtin(position) position: vec4<f32>,
    // Position in arrow units (one unit = one pixel at scale 1).
    @location(0) local: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) index: u32) -> VertexOut {
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    let pixel = cursor.rect.xy + corner * cursor.rect.zw;
    let ndc = vec2<f32>(pixel.x / cursor.viewport.x * 2.0 - 1.0, 1.0 - pixel.y / cursor.viewport.y * 2.0);
    var out: VertexOut;
    out.position = vec4<f32>(ndc, 0.0, 1.0);
    out.local = corner * cursor.rect.zw / cursor.viewport.z;
    return out;
}

// Signed distance to a polygon (Inigo Quilez), negative inside.
fn arrow_distance(p: vec2<f32>) -> f32 {
    var v = array<vec2<f32>, 7>(
        vec2<f32>(0.5, 0.5),
        vec2<f32>(0.5, 16.0),
        vec2<f32>(4.5, 12.5),
        vec2<f32>(7.5, 18.5),
        vec2<f32>(10.0, 17.5),
        vec2<f32>(7.0, 11.5),
        vec2<f32>(12.0, 11.5),
    );
    var d = dot(p - v[0], p - v[0]);
    var s = 1.0;
    var j = 6u;
    for (var i = 0u; i < 7u; i = i + 1u) {
        let e = v[j] - v[i];
        let w = p - v[i];
        let b = w - e * clamp(dot(w, e) / dot(e, e), 0.0, 1.0);
        d = min(d, dot(b, b));
        let c = vec3<bool>((p.y >= v[i].y), (p.y < v[j].y), (e.x * w.y > e.y * w.x));
        if all(c) || all(!c) {
            s = -s;
        }
        j = i;
    }
    return s * sqrt(d);
}

@fragment
fn fs_main(in: VertexOut) -> @location(0) vec4<f32> {
    let d = arrow_distance(in.local) * cursor.viewport.z;
    // Outline 1.2 px wide outside the white fill, antialiased.
    let outer = clamp(0.5 - (d - 1.2), 0.0, 1.0);
    let inner = clamp(0.5 - d, 0.0, 1.0);
    // White and black are the same in every transfer function; the
    // premultiplied colour is the fill's coverage.
    return vec4<f32>(vec3<f32>(inner), outer);
}
