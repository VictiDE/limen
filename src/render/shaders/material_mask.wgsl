// Masks (limen_materials_v1 version 7): a region drawn in the shape of a
// client's picture. Appended to material.wgsl for the material pass's mask
// pipelines (not to client shaders, whose second bind group is their own).
//
// The mask is the picture's signed distance field in texels, negative
// inside (render/mask.rs), stretched over the region's rectangle: what the
// rounded rectangle's distance and normal are everywhere else, so the
// coverage, the bevel's bend and the rim light follow the picture's edges.
// For a mask, the instance's `group` is (texels wide, texels high,
// softness, 0): a soft mask's texture has its height beside the distance.
//
// A mask's glass is a lens of its own (`limen_mask_glass`), not a pane's:
// a mask is mostly a thin shape (letters, an icon), narrower than a pane's
// bevel, where a pane's inward bend folds what is under the stroke over
// itself. Its height rises from the edge over the bevel's width as a
// rounded profile, the backdrop is bent outwards, by the depth at the edge
// and by nothing where the profile is flat (so the stroke's middle is what
// is right under it), and the rim light comes from that same profile and
// normal against the light. It mixes as glass drawn on a picture does, in
// sRGB values: the luminance floor added as a brightness, the tint mixed
// over, the edge light added, so where the profile is flat the backdrop
// keeps its own brightness and colour, lifted by the floor.
//
// A soft mask's profile is its height instead, the coverage blurred
// (`limen_mask_soft`): a dome over each stroke, as glass cast from the
// shape is, rounded and lit along its edges and still a little bent through
// its middle.

@group(1) @binding(0) var limen_mask: texture_2d<f32>;
@group(1) @binding(1) var limen_mask_sampler: sampler;

fn limen_mask_at(uv: vec2<f32>) -> f32 {
    return textureSampleLevel(limen_mask, limen_mask_sampler, uv, 0.0).r;
}

// The outline at `p` (output pixels): the mask's distance and normal in
// output pixels, cut to the region's rectangle.
fn limen_mask_outline(p: vec2<f32>, rect: vec4<f32>, size: vec2<f32>) -> limen_Outline {
    var o: limen_Outline;
    o.fillet = 0.0;
    o.width = 0.0;
    let span = max(rect.zw, vec2<f32>(1e-3));
    let uv = (p - rect.xy) / span;
    // Output pixels per texel, each way.
    let texel = span / max(size, vec2<f32>(1.0));
    let step = 1.0 / max(size, vec2<f32>(1.0));
    let d = limen_mask_at(uv);
    let gx = limen_mask_at(uv + vec2<f32>(step.x, 0.0)) - limen_mask_at(uv - vec2<f32>(step.x, 0.0));
    let gy = limen_mask_at(uv + vec2<f32>(0.0, step.y)) - limen_mask_at(uv - vec2<f32>(0.0, step.y));
    // Texels of distance per output pixel, each way: the normal, and how
    // many output pixels a texel of distance is across the edge (the
    // texel's size for a mask drawn at its own size; between its width and
    // its height for a stretched one).
    let g = vec2<f32>(gx / texel.x, gy / texel.y) * 0.5;
    let l = length(g);
    var shape = vec3<f32>(d * 0.5 * (texel.x + texel.y), 0.0, 0.0);
    if l > 1e-5 {
        let across = clamp(1.0 / l, min(texel.x, texel.y), max(texel.x, texel.y));
        shape = vec3<f32>(d * across, g / l);
    }
    // Cut to the rectangle: outside it the box's own distance.
    let rect_field = limen_rounded_rect(p, rect, vec4<f32>(0.0));
    if rect_field.x > shape.x {
        shape = rect_field;
    }
    o.shape = shape;
    o.bevel = shape;
    return o;
}

// A soft mask's profile at `p`: `.x` 4 (1 − h)², h the height (one half
// at a straight edge, so 1 there, as the profile of the distance is);
// `.y` its slope outwards per output pixel; `.zw` the outward normal, the
// height's gradient one and a half texels each way, as long as the slope
// is against half a straight edge's (at most 1): it fades to nothing on a
// stroke's ridge, so the bend and the light pass through it smoothly
// rather than flip.
fn limen_mask_soft(p: vec2<f32>, rect: vec4<f32>, size: vec2<f32>, softness: f32) -> vec4<f32> {
    let span = max(rect.zw, vec2<f32>(1e-3));
    let uv = (p - rect.xy) / span;
    let texels = max(size, vec2<f32>(1.0));
    let step = 1.5 / texels;
    let height = clamp(textureSampleLevel(limen_mask, limen_mask_sampler, uv, 0.0).g, 0.0, 1.0);
    let hx = textureSampleLevel(limen_mask, limen_mask_sampler, uv + vec2<f32>(step.x, 0.0), 0.0).g
        - textureSampleLevel(limen_mask, limen_mask_sampler, uv - vec2<f32>(step.x, 0.0), 0.0).g;
    let hy = textureSampleLevel(limen_mask, limen_mask_sampler, uv + vec2<f32>(0.0, step.y), 0.0).g
        - textureSampleLevel(limen_mask, limen_mask_sampler, uv - vec2<f32>(0.0, step.y), 0.0).g;
    // Uphill (inwards), per texel.
    let g = vec2<f32>(hx, hy) / 3.0;
    let l = length(g);
    // A straight edge's slope: the Gaussian's peak, 1 / (σ √(2π)).
    let edge = 1.0 / (max(softness, 1e-3) * 2.5066283);
    let k = min(l / (0.5 * edge), 1.0);
    var n = vec2<f32>(0.0);
    if l > 1e-6 {
        n = -g / l * k;
    }
    let rim = 1.0 - height;
    // Output pixels per texel, across.
    let texel = 0.5 * (span.x / texels.x + span.y / texels.y);
    return vec4<f32>(4.0 * rim * rim, 8.0 * rim * l / max(texel, 1e-3), n);
}

// The lens's profile at distance `d` (negative inside) over a bevel of
// `band`: 1 at the edge and beyond, falling to 0 at `band` inside with no
// slope at either end, `(1 − smoothstep(−d / band))²`. Its slope with `d`
// in `.y`.
fn limen_mask_profile(d: f32, band: f32) -> vec2<f32> {
    if band <= 0.0 {
        return vec2<f32>(0.0);
    }
    let s = clamp(-d / band, 0.0, 1.0);
    let k = s * s * (3.0 - 2.0 * s);
    let dk = 6.0 * s * (1.0 - s);
    let r = (1.0 - k) * (1.0 - k);
    // dr/dd = dr/ds · ds/dd, ds/dd = −1/band where s is not clamped.
    let slope = select(0.0, 2.0 * (1.0 - k) * dk / band, s > 0.0 && s < 1.0);
    return vec2<f32>(r, slope);
}

// The edge light the profile `r` and the outward normal `n` give, in sRGB
// values, and the shade on the side away from the light (a factor):
// light from the top left, the far rim catching a little of it and sitting
// in a touch of shade. `strength` is twice the region's rim intensity.
fn limen_mask_light(r: f32, n: vec2<f32>, strength: f32) -> vec2<f32> {
    let facing = dot(n, limen_LIGHT);
    let lit = max(facing, 0.0) + 0.3 * max(-facing, 0.0);
    let h = 0.25 * r;
    let add = strength * lit * (0.5 * h + 0.9 * h * h * h * h);
    let shade = 1.0 - 0.18 * h * max(-facing, 0.0);
    return vec2<f32>(add, shade);
}

// The glass of a mask at `p` (see above); nothing where it does not cover
// the pixel.
fn limen_mask_glass(in: limen_VertexOutput, p: vec2<f32>, o: limen_Outline) -> vec4<f32> {
    let shape = o.shape;
    let coverage = clamp(0.5 - shape.x, 0.0, 1.0) * in.light.z
        * limen_clip_coverage(p, in.clip_rect, in.clip_radii);
    if coverage <= 0.0 {
        return vec4<f32>(0.0);
    }
    let sigma = in.optics.x;
    let frost_sigma = in.optics.y;
    let depth = in.optics.z;
    let band = in.optics.w;
    let top = u32(in.light.w);
    var n = shape.yz;
    // The light's profile: over the bevel, or the rim's width without one.
    let light_band = select(in.light.y, band, band > 0.0);
    var lens = limen_mask_profile(shape.x, select(0.0, band, depth > 0.0));
    let softness = in.group.z;
    var light_profile = limen_mask_profile(shape.x, light_band).x;
    if softness > 0.0 {
        let soft = limen_mask_soft(p, in.rect, in.group.xy, softness);
        // The normal as long as the slope is (above): the bend, its
        // squeeze and the light fade with it on a stroke's ridge.
        n = soft.zw;
        lens = vec2<f32>(soft.x, soft.y * length(n));
        light_profile = soft.x;
    }
    let shift = depth * lens.x;
    // The sample moves outwards faster than the pixel across the bevel:
    // past a stretch of 1 neighbouring pixels skip backdrop texels.
    let stretch = 1.0 + depth * lens.y;
    let squeeze = min(0.5 * sqrt(max(stretch * stretch - 1.0, 0.0)), depth);
    let blur = sqrt(sigma * sigma + frost_sigma * frost_sigma + squeeze * squeeze);
    let at = p + n * shift;
    var colour = limen_backdrop(at, blur, top);
    let halo_mix = in.frost.y;
    if halo_mix > 0.0 {
        colour = mix(colour, limen_backdrop(at, in.frost.x, top), halo_mix);
    }
    // Saturation and the ceiling as for any glass; then, in sRGB values,
    // the floor added as a brightness (black comes to it, white stays,
    // what is between is lifted by as much), the tint mixed over, and the
    // edge light: glass on a picture, which leaves the picture's own
    // brightness and colour where it is flat.
    var tone = in.tone;
    let brightness = tone.z;
    tone.z = 0.0;
    colour = limen_backdrop_tone(colour, tone);
    var e = limen_linear_to_srgb(clamp(colour, vec3<f32>(0.0), vec3<f32>(1.0)));
    e = min(e + vec3<f32>(brightness), vec3<f32>(1.0));
    let tint = limen_linear_to_srgb(clamp(in.tint.rgb, vec3<f32>(0.0), vec3<f32>(1.0)));
    e = mix(e, tint, in.tint.a);
    let rim = in.light.x;
    if rim > 0.0 && (light_band > 0.0 || softness > 0.0) {
        let l = limen_mask_light(light_profile, n, 2.0 * rim);
        e = e * l.y + vec3<f32>(l.x);
    }
    colour = limen_srgb_to_linear(clamp(e, vec3<f32>(0.0), vec3<f32>(1.0)));
    colour = limen_dither(colour, p);
    return vec4<f32>(colour * coverage, coverage);
}

@fragment
fn limen_fs_glass_mask(in: limen_VertexOutput) -> @location(0) vec4<f32> {
    let p = in.position.xy;
    let o = limen_mask_outline(p, in.rect, in.group.xy);
    let c = limen_mask_glass(in, p, o);
    if c.a <= 0.0 {
        discard;
    }
    return c;
}

// High contrast: the mask's shape filled (its rim is 0). Lean (no capture
// to read): its tint over what is behind, and its edge light added, as
// over black, so the shape still reads where the tint is faint.
@fragment
fn limen_fs_fill_mask(in: limen_VertexOutput) -> @location(0) vec4<f32> {
    let p = in.position.xy;
    let o = limen_mask_outline(p, in.rect, in.group.xy);
    var c = limen_fill(in, o.shape.x);
    let band = select(in.light.y, in.optics.w, in.optics.w > 0.0);
    let softness = in.group.z;
    if in.light.x > 0.0 && (band > 0.0 || softness > 0.0) {
        let cover = clamp(0.5 - o.shape.x, 0.0, 1.0) * in.light.z
            * limen_clip_coverage(p, in.clip_rect, in.clip_radii);
        var profile = limen_mask_profile(o.shape.x, band).x;
        var n = o.shape.yz;
        if softness > 0.0 {
            let soft = limen_mask_soft(p, in.rect, in.group.xy, softness);
            profile = soft.x;
            n = soft.zw;
        }
        let l = limen_mask_light(profile, n, 2.0 * in.light.x);
        c = vec4<f32>(c.rgb + vec3<f32>(limen_srgb_decode1(l.x) * cover), c.a);
    }
    if c.a <= 0.0 && max(c.r, max(c.g, c.b)) <= 0.0 {
        discard;
    }
    return c;
}
