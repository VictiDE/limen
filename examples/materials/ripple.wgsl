// Liquid ripple following the pointer: rings run out from where the
// pointer is over the glass (from the middle while it is elsewhere) and
// bend what is behind as a wave on water would, fading with distance.
// Made with the flags animated and pointer; with reduced motion the time
// stands, and the rings stand with it.
//
// Parameters:
//   params[0]: x amplitude (logical px of displacement), y wavelength (px),
//              z speed (px per second), w how far the rings reach (px)
//   params[1]: the tint, as a colour (its alpha is how much it covers)
// The region's set_blur blurs what is seen through it.

const TAU: f32 = 6.2831853;

fn material(m: MaterialIn) -> vec4<f32> {
    let wave = m.params[0];
    var centre = m.size * 0.5;
    if m.has_pointer > 0.5 {
        centre = m.pointer;
    }
    let d = m.position - centre;
    let r = length(d);
    let away = select(vec2<f32>(0.0), d / r, r > 1e-3);
    let phase = (r - m.time * wave.z) / max(wave.y, 1.0) * TAU;
    let fade = exp(-r / max(wave.w, 1.0));
    let offset = away * sin(phase) * wave.x * fade;
    let seen = backdrop_blur(m.position + offset, m.blur).rgb;
    // The crests catch a little light.
    let crest = 0.5 + 0.5 * cos(phase);
    let tint = m.params[1];
    let colour = seen * (1.0 - tint.a) + tint.rgb + vec3<f32>(0.06 * crest * fade);
    return vec4<f32>(colour, 1.0);
}
