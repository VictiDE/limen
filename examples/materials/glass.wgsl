// limen's built-in glass, written as a material shader: what the
// built-in region draws, with the interface alone. It shows that a client
// can make its own variant of the built-in look (limen-protocols
// docs/material-shaders.md, "The built-in glass as a shader").
//
// Parameters (set_parameter, set_parameter_colour):
//   params[0]: x refraction depth, y refraction band (logical px),
//              z frost (0..1), w rim light intensity (0..1)
//   params[1]: the tint, as a colour: its alpha is the tint's amount
//   params[2]: x saturation (1 as it is), y vibrance,
//              z luminance floor, w ceiling (sRGB-encoded grey levels);
//              all 0 (a region's parameters at first) leaves it as it is
//   params[3]: x rim light width (logical px)
// The region's set_blur is the blur, and the most the frost's halo can
// widen to: give it the largest σ wanted.

const IOR: f32 = 1.5;
const IOR_RED: f32 = 1.485;
const IOR_BLUE: f32 = 1.52;
const LUMA: vec3<f32> = vec3<f32>(0.2126, 0.7152, 0.0722);
const LIGHT: vec2<f32> = vec2<f32>(-0.371391, -0.928477);

// tan of the deviation of a vertical ray entering a surface tilted by θ
// (s = sin θ).
fn deviation(s: f32, ior: f32) -> f32 {
    return tan(asin(s) - asin(s / ior));
}

fn encode(x: f32) -> f32 {
    let c = clamp(x, 0.0, 1.0);
    return select(1.055 * pow(c, 1.0 / 2.4) - 0.055, c * 12.92, c <= 0.0031308);
}

fn decode(x: f32) -> f32 {
    let c = clamp(x, 0.0, 1.0);
    return select(pow((c + 0.055) / 1.055, 2.4), c / 12.92, c <= 0.04045);
}

// set_saturation and set_luminance_range, as the protocol words them.
fn tone(c: vec3<f32>, t: vec4<f32>) -> vec3<f32> {
    var colour = c;
    if t.x != 1.0 || t.y != 0.0 {
        let y = dot(colour, LUMA);
        let chroma = encode(max(colour.r, max(colour.g, colour.b)))
            - encode(min(colour.r, min(colour.g, colour.b)));
        let factor = t.x * (1.0 + t.y * (1.0 - chroma));
        colour = max(vec3<f32>(y) + (colour - vec3<f32>(y)) * factor, vec3<f32>(0.0));
    }
    let floor_e = t.z;
    let ceiling_e = t.w;
    if ceiling_e < 1.0 || floor_e > 0.0 {
        let y = dot(colour, LUMA);
        let l = encode(y);
        let c_e = max(ceiling_e, 1e-3);
        var l2 = l;
        if ceiling_e < 1.0 {
            let k = 1.0 / (c_e * c_e * c_e) - 1.0;
            l2 = l * pow(1.0 + k * l * l * l, -1.0 / 3.0);
        }
        if floor_e > 0.0 {
            let r = floor_e / c_e;
            l2 = pow(floor_e * floor_e * floor_e + l2 * l2 * l2 * (1.0 - r * r * r), 1.0 / 3.0);
        }
        let y2 = decode(l2);
        if y2 <= y {
            colour = colour * select(0.0, y2 / y, y > 0.0);
        } else {
            colour = colour + (vec3<f32>(1.0) - colour) * ((y2 - y) / max(1.0 - y, 1e-6));
        }
    }
    return colour;
}

fn material(m: MaterialIn) -> vec4<f32> {
    let depth = m.params[0].x;
    let band = m.params[0].y;
    let frost = clamp(m.params[0].z, 0.0, 1.0);

    // The bevel: 0 at the band's inner side, 1 at the edge; red, green and
    // blue bend by their own index.
    var shift = vec3<f32>(0.0);
    if depth > 0.0 && band > 0.0 {
        let u = clamp(1.0 + m.distance / band, 0.0, 1.0);
        let tilt = 0.9;
        let norm = deviation(tilt, IOR);
        shift = depth / norm * vec3<f32>(
            deviation(tilt * u, IOR_RED),
            deviation(tilt * u, IOR),
            deviation(tilt * u, IOR_BLUE),
        );
    }

    let frost_sigma = 14.0 * frost;
    let sigma = sqrt(m.blur * m.blur + frost_sigma * frost_sigma);
    var colour: vec3<f32>;
    if shift.g > 0.01 {
        colour = vec3<f32>(
            backdrop_blur(m.position - m.normal * shift.r, sigma).r,
            backdrop_blur(m.position - m.normal * shift.g, sigma).g,
            backdrop_blur(m.position - m.normal * shift.b, sigma).b,
        );
    } else {
        colour = backdrop_blur(m.position, sigma).rgb;
    }
    // Frost: a share of the light scatters widely.
    if frost > 0.0 {
        let halo = backdrop_blur(m.position - m.normal * shift.g, max(3.0 * sigma, 28.0)).rgb;
        colour = mix(colour, halo, frost * 0.45);
    }

    var t = m.params[2];
    if all(t == vec4<f32>(0.0)) {
        t = vec4<f32>(1.0, 0.0, 0.0, 1.0);
    }
    colour = tone(colour, t);

    // The tint, premultiplied: its alpha is how much of it covers.
    let tint = m.params[1];
    colour = colour * (1.0 - tint.a) + tint.rgb;

    let rim = m.params[0].w;
    let width = m.params[3].x;
    if rim > 0.0 && width > 0.0 {
        let falloff = 1.0 - clamp(max(-m.distance, 0.0) / width, 0.0, 1.0);
        let facing = dot(m.normal, LIGHT);
        let lit = 0.25 + 0.75 * max(facing, 0.0) + 0.4 * max(-facing, 0.0);
        colour += vec3<f32>(rim * 0.55 * lit * falloff * falloff);
    }
    return vec4<f32>(colour, 1.0);
}
