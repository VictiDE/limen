//! Effect shaders (a look's, a plugin's or the person's): checked and
//! wrapped into a whole WGSL module (see `docs/animation-shaders.md`, "The
//! interface", and limen-protocols' `effects`).
//!
//! The shader declares one function for its hook (`open_color`,
//! `close_color`, `workspace_color`…) and, for the hooks that move a
//! window, may declare a deformation (`open_deform`…). limen puts its own
//! declarations after the shader's code (WGSL lets module-scope
//! declarations come in any order), so a message's line and column are
//! those of the shader's file. The check is limen-protocols'
//! `check::check_effect`, the one `victi-look` runs at install.

use limen_protocols::{check, effects};

use super::EffectKind;

/// The largest source accepted, in bytes (as victi-config's
/// `ShadersConfig::MAX_SOURCE`).
pub const MAX_SOURCE: usize = effects::MAX_SOURCE;

/// The rest of the real module: the effect's values, the two layers, the
/// picture functions, and the entry points: a quad over the canvas, or a
/// grid of the window (a deformation, the compositor's springs). The
/// fragment ones call the shader's function, named by `{FUNCTION}`;
/// `{DEFORM}` is the deformation called by the grid's vertex entry.
const PRELUDE: &str = r#"
struct LimenEffect {
    // The rectangle drawn, in pixels of the working image: x, y, w, h.
    canvas: vec4<f32>,
    // The window geometry now, in the same pixels.
    geometry: vec4<f32>,
    // xy: the layers' size in pixels; z: 1 when there is an old picture.
    image: vec4<f32>,
    // progress, progress_raw, time, seed.
    timing: vec4<f32>,
    // size.xy, size_from.xy.
    sizes: vec4<f32>,
    // size_to.xy, scale, focused.
    sizes_to: vec4<f32>,
    // The window and the output, logical pixels.
    window: vec4<f32>,
    output: vec4<f32>,
    // origin.xy, direction.xy.
    points: vec4<f32>,
    // The grid: cells per side, its margin around the window.
    grid: vec4<f32>,
    // Where a deformed point may go, in window coordinates: the output.
    reach: vec4<f32>,
    params: array<vec4<f32>, 4>,
    palette: array<vec4<f32>, 8>,
}

@group(0) @binding(0) var<uniform> limen_effect: LimenEffect;
@group(0) @binding(1) var limen_sampler: sampler;
@group(0) @binding(2) var limen_next: texture_2d<f32>;
@group(0) @binding(3) var limen_prev: texture_2d<f32>;
// The grid's points' lag behind the pointer (the compositor's springs),
// window coordinates, two points a vec4.
@group(0) @binding(4) var<uniform> limen_lags: array<vec4<f32>, 545>;

fn limen_sample(layer: texture_2d<f32>, coords: vec2<f32>) -> vec4<f32> {
    let p = limen_effect.geometry.xy + coords * limen_effect.geometry.zw;
    let size = limen_effect.image.xy;
    // Outside the image, or not a number: nothing.
    if !(all(p >= vec2<f32>(0.0)) && all(p <= size)) {
        return vec4<f32>(0.0);
    }
    return textureSampleLevel(layer, limen_sampler, p / size, 0.0);
}

fn window_picture(coords: vec2<f32>) -> vec4<f32> {
    return limen_sample(limen_next, coords);
}

fn window_prev_picture(coords: vec2<f32>) -> vec4<f32> {
    if limen_effect.image.z < 0.5 {
        return vec4<f32>(0.0);
    }
    return limen_sample(limen_prev, coords);
}

fn limen_anim() -> WindowAnim {
    let e = limen_effect;
    let p = e.palette;
    return WindowAnim(
        e.timing.x,
        e.timing.y,
        e.timing.z,
        e.timing.w,
        e.sizes.xy,
        e.sizes.zw,
        e.sizes_to.xy,
        e.sizes_to.z,
        e.sizes_to.w,
        e.window,
        e.output,
        e.points.xy,
        e.points.zw,
        e.params,
        EffectPalette(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]),
    );
}

// Not a number anywhere: transparent. Otherwise alpha within 0..1 and
// colour not below 0 (nor beyond what a half float holds).
fn limen_out(c: vec4<f32>) -> vec4<f32> {
    if !(all(c == c)) {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(60000.0)), clamp(c.a, 0.0, 1.0));
}

fn limen_ndc(pixel: vec2<f32>) -> vec4<f32> {
    let size = limen_effect.image.xy;
    return vec4<f32>(pixel.x / size.x * 2.0 - 1.0, 1.0 - pixel.y / size.y * 2.0, 0.0, 1.0);
}

@vertex
fn limen_vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // Triangle strip: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    return limen_ndc(limen_effect.canvas.xy + corner * limen_effect.canvas.zw);
}

@fragment
fn limen_fs(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let geometry = limen_effect.geometry;
    let coords = (position.xy - geometry.xy) / max(geometry.zw, vec2<f32>(1e-3));
    return limen_out({FUNCTION}(coords, limen_anim()));
}

struct limen_Varying {
    @builtin(position) position: vec4<f32>,
    @location(0) coords: vec2<f32>,
}

fn limen_deform(grid: vec2<f32>, lag: vec2<f32>, anim: WindowAnim) -> vec2<f32> {
    return {DEFORM};
}

@vertex
fn limen_vs_grid(@builtin(vertex_index) index: u32) -> limen_Varying {
    // Two triangles a cell: (0,0) (1,0) (0,1), (1,0) (1,1) (0,1).
    let n = max(u32(limen_effect.grid.x), 1u);
    let cell = index / 6u;
    let k = index % 6u;
    let x = select(0u, 1u, k == 1u || k == 3u || k == 4u);
    let y = select(0u, 1u, k == 2u || k == 4u || k == 5u);
    let gx = min(cell % n + x, n);
    let gy = min(cell / n + y, n);
    let m = limen_effect.grid.y;
    let at = vec2<f32>(f32(gx), f32(gy)) / f32(n);
    let grid = mix(vec2<f32>(-m), vec2<f32>(1.0 + m), at);
    let point = gy * (n + 1u) + gx;
    let pair = limen_lags[min(point / 2u, 544u)];
    let lag = select(pair.xy, pair.zw, (point & 1u) == 1u);
    var p = limen_deform(grid, lag, limen_anim());
    // Not a number: where it would be undeformed; never off its output.
    p = select(grid, p, p == p);
    p = clamp(p, limen_effect.reach.xy, limen_effect.reach.zw);
    let geometry = limen_effect.geometry;
    var out: limen_Varying;
    out.position = limen_ndc(geometry.xy + p * geometry.zw);
    out.coords = grid;
    return out;
}

@fragment
fn limen_fs_grid(in: limen_Varying) -> @location(0) vec4<f32> {
    return limen_out({FUNCTION}(in.coords, limen_anim()));
}
"#;

/// The entry points of every wrapped module.
pub const VERTEX_ENTRY: &str = "limen_vs";
pub const FRAGMENT_ENTRY: &str = "limen_fs";
/// The grid's (a deformation).
pub const GRID_VERTEX_ENTRY: &str = "limen_vs_grid";
pub const GRID_FRAGMENT_ENTRY: &str = "limen_fs_grid";

/// A checked effect shader, wrapped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wrapped {
    /// The whole module to compile.
    pub module: String,
    /// Drawn as a grid (it deforms the window, or its hook lags behind
    /// the pointer).
    pub grid: bool,
    /// What its colour function costs, as counted.
    pub reads: u64,
}

/// Checks the shader `source` for `kind` (a hook) and returns the whole
/// module to compile, or one message saying what is wrong (with the line
/// and column in `source` where there is one).
pub fn wrap(kind: EffectKind, source: &str) -> Result<String, String> {
    wrap_effect(kind, source).map(|w| w.module)
}

/// [`wrap`], with what the module needs to be drawn.
pub fn wrap_effect(kind: EffectKind, source: &str) -> Result<Wrapped, String> {
    let Some(hook) = kind.hook() else {
        return Err("not an effect's kind".into());
    };
    let cost = check::check_effect(hook, source)?;
    let deform = match hook.deform() {
        Some(name) if cost.deform => format!("{name}(grid, lag, anim)"),
        // The springs alone: each point lags as far as its spring.
        _ => "grid + lag".to_owned(),
    };
    let grid = cost.deform || hook == effects::Hook::Move;
    let whole = format!(
        "{source}\n{}{}",
        effects::INTERFACE,
        PRELUDE
            .replace("{FUNCTION}", hook.function())
            .replace("{DEFORM}", &deform)
    );
    check::validate(&whole, source.len())?;
    Ok(Wrapped {
        module: whole,
        grid,
        reads: cost.color.reads,
    })
}

/// The user's function for `kind`.
pub fn function_name(kind: EffectKind) -> &'static str {
    match kind.hook() {
        Some(hook) => hook.function(),
        None => "window_effect",
    }
}

/// A window shader's interface (`docs/window-effects.md`).
const WINDOW_INTERFACE: &str = r#"
struct WindowEffect {
    size: vec2<f32>,
    time: f32,
    scale: f32,
}
"#;

const WINDOW_STUBS: &str = r#"
fn window_picture(coords: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(coords, 0.0, 0.0);
}
"#;

/// The window shader's prelude: the animation layers' bindings and
/// sampling, and its entry points. `sizes.xy` is the window's size in
/// pixels, `timing.z` the time, `sizes_to.z` the output's scale.
const WINDOW_PRELUDE: &str = r#"
struct LimenEffect {
    canvas: vec4<f32>,
    geometry: vec4<f32>,
    image: vec4<f32>,
    timing: vec4<f32>,
    sizes: vec4<f32>,
    sizes_to: vec4<f32>,
}

@group(0) @binding(0) var<uniform> limen_effect: LimenEffect;
@group(0) @binding(1) var limen_sampler: sampler;
@group(0) @binding(2) var limen_next: texture_2d<f32>;
@group(0) @binding(3) var limen_prev: texture_2d<f32>;

fn window_picture(coords: vec2<f32>) -> vec4<f32> {
    let p = limen_effect.geometry.xy + coords * limen_effect.geometry.zw;
    let size = limen_effect.image.xy;
    if !(all(p >= vec2<f32>(0.0)) && all(p <= size)) {
        return vec4<f32>(0.0);
    }
    return textureSampleLevel(limen_next, limen_sampler, p / size, 0.0);
}

@vertex
fn limen_vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    let pixel = limen_effect.canvas.xy + corner * limen_effect.canvas.zw;
    let size = limen_effect.image.xy;
    return vec4<f32>(pixel.x / size.x * 2.0 - 1.0, 1.0 - pixel.y / size.y * 2.0, 0.0, 1.0);
}

@fragment
fn limen_fs(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let geometry = limen_effect.geometry;
    let coords = (position.xy - geometry.xy) / max(geometry.zw, vec2<f32>(1e-3));
    let w = WindowEffect(limen_effect.sizes.xy, limen_effect.timing.z, limen_effect.sizes_to.z);
    let c = window_effect(coords, w);
    if !(all(c == c)) {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(60000.0)), clamp(c.a, 0.0, 1.0));
}
"#;

/// The most `window_picture` reads a window shader makes per pixel.
pub const MAX_WINDOW_READS: u64 = 16;

/// Checks a window shader (`fn window_effect(coords: vec2<f32>, w:
/// WindowEffect) -> vec4<f32>`) as material shaders are checked: the
/// subset, the loops, at most [`MAX_WINDOW_READS`] reads of the picture.
/// Returns the whole module, or what is wrong.
pub fn wrap_window(source: &str) -> Result<String, String> {
    if source.len() > MAX_SOURCE {
        return Err(format!(
            "the shader is {} bytes; at most {MAX_SOURCE}",
            source.len()
        ));
    }
    let (module, checked) = parse_user(source, &format!("{WINDOW_INTERFACE}{WINDOW_STUBS}"))?;
    refuse_foreign(
        &module,
        &checked,
        source.len(),
        "it reads the window through `window_picture`",
    )?;
    let wanted = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32>";
    let Some((handle, function)) = module
        .functions
        .iter()
        .find(|(_, f)| f.name.as_deref() == Some("window_effect"))
    else {
        return Err(format!("the shader has no `{wanted}`"));
    };
    let vector = |ty: naga::Handle<naga::Type>, n: naga::VectorSize| matches!(module.types[ty].inner, naga::TypeInner::Vector { size, scalar } if size == n && scalar == naga::Scalar::F32);
    let fits = function.arguments.len() == 2
        && vector(function.arguments[0].ty, naga::VectorSize::Bi)
        && module.types[function.arguments[1].ty].name.as_deref() == Some("WindowEffect")
        && function
            .result
            .as_ref()
            .is_some_and(|r| vector(r.ty, naga::VectorSize::Quad));
    if !fits {
        return Err(format!(
            "{}`window_effect` must be `{wanted}`",
            place(&checked, source.len(), module.functions.get_span(handle))
        ));
    }
    let cost =
        super::material::limits(&module, &checked, source.len(), handle, &["window_picture"])?;
    if cost.reads > MAX_WINDOW_READS {
        return Err(format!(
            "`window_effect` reads the picture {} times per pixel (a call in a loop counts once per step); at most {MAX_WINDOW_READS}",
            cost.reads
        ));
    }
    let whole = format!("{source}\n{WINDOW_INTERFACE}{WINDOW_PRELUDE}");
    validate(&whole, source.len())?;
    Ok(whole)
}

pub(crate) use limen_protocols::check::{parse_user, place, refuse_foreign, validate};

#[cfg(test)]
mod tests {
    use super::*;

    const FADE: &str = "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * anim.progress;\n}\n";

    #[test]
    fn window_shaders_are_checked_like_material_shaders() {
        let good = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {\n    let c = window_picture(coords);\n    return vec4<f32>(c.rgb * (0.5 + 0.5 * sin(w.time)), c.a);\n}\n";
        let whole = wrap_window(good).unwrap();
        assert!(whole.starts_with(good));
        assert!(whole.contains("let c = window_effect(coords, w);"));
        let wrong =
            "fn window_effect(coords: vec2<f32>) -> vec4<f32> { return window_picture(coords); }";
        assert!(wrap_window(wrong).unwrap_err().contains("must be"));
        let looping = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {\n    var c = vec4<f32>(0.0);\n    loop { c += window_picture(coords); if c.a > 1.0 { break; } }\n    return c;\n}\n";
        assert!(wrap_window(looping).is_err());
        let greedy = "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {\n    var c = vec4<f32>(0.0);\n    for (var i = 0; i < 32; i++) { c += window_picture(coords + vec2<f32>(f32(i) * 0.01, 0.0)); }\n    return c / 32.0;\n}\n";
        let err = wrap_window(greedy).unwrap_err();
        assert!(err.contains("32 times"), "{err}");
        let resource = "@group(0) @binding(0) var t: texture_2d<f32>;\nfn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> { return window_picture(coords); }";
        assert!(wrap_window(resource).is_err());
        assert!(naga::front::wgsl::parse_str(&whole).is_ok());
    }

    #[test]
    fn a_good_shader_is_wrapped() {
        let whole = wrap(EffectKind::Open, FADE).unwrap();
        assert!(whole.starts_with(FADE), "the user's code comes first");
        assert!(whole.contains("limen_out(open_color(coords, limen_anim()))"));
        // The same function under another kind's name is missing there.
        let err = wrap(EffectKind::Close, FADE).unwrap_err();
        assert!(err.contains("no `fn close_color("), "{err}");
    }

    #[test]
    fn a_syntax_error_names_its_line() {
        let source = "// a comment\nfn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * ;\n}\n";
        let err = wrap(EffectKind::Open, source).unwrap_err();
        assert!(err.starts_with("3:"), "{err}");
    }

    #[test]
    fn an_unknown_name_is_an_error() {
        let source = "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * anim.speed;\n}\n";
        let err = wrap(EffectKind::Open, source).unwrap_err();
        assert!(err.starts_with("2:"), "{err}");
    }

    #[test]
    fn the_signature_must_fit() {
        for source in [
            "fn open_color(coords: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            "fn open_color(coords: vec3<f32>, anim: WindowAnim) -> vec4<f32> { return vec4<f32>(0.0); }",
            "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec3<f32> { return vec3<f32>(0.0); }",
            "fn open_color(coords: vec2<f32>, anim: WindowAnim) { }",
        ] {
            let err = wrap(EffectKind::Open, source).unwrap_err();
            assert!(err.contains("must be `fn open_color("), "{source}: {err}");
        }
    }

    #[test]
    fn entry_points_resources_and_overrides_are_refused() {
        let base = "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> { return vec4<f32>(0.0); }\n";
        for (extra, what) in [
            (
                "@fragment fn main() -> @location(0) vec4<f32> { return vec4<f32>(1.0); }",
                "entry point",
            ),
            (
                "@group(0) @binding(9) var<uniform> mine: vec4<f32>;",
                "no resources of its own",
            ),
            (
                "var<workgroup> shared_data: array<f32, 4>;",
                "no resources of its own",
            ),
            ("override speed: f32 = 1.0;", "override"),
            ("fn limen_helper() -> f32 { return 1.0; }", "limen_"),
        ] {
            let err = wrap(EffectKind::Open, &format!("{base}{extra}")).unwrap_err();
            assert!(err.contains(what), "{extra}: {err}");
        }
        // A private variable is the shader's own business.
        wrap(
            EffectKind::Open,
            &format!("{base}var<private> scratch: f32;"),
        )
        .unwrap();
    }

    #[test]
    fn a_name_of_limen_s_clashes() {
        let source = format!(
            "{FADE}fn window_picture(c: vec2<f32>) -> vec4<f32> {{ return vec4<f32>(0.0); }}"
        );
        assert!(wrap(EffectKind::Open, &source).is_err());
    }

    #[test]
    fn too_large_a_shader_is_refused() {
        let source = format!("{FADE}{}", "//\n".repeat(MAX_SOURCE));
        assert!(
            wrap(EffectKind::Open, &source)
                .unwrap_err()
                .contains("at most")
        );
    }

    /// The shipped examples (`examples/shaders/`) compile for their kind.
    #[test]
    fn the_examples_compile() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/shaders");
        let mut seen = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "wgsl") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            let mut kinds = 0;
            for kind in [EffectKind::Open, EffectKind::Close, EffectKind::Resize] {
                if source.contains(&format!("fn {}(", function_name(kind))) {
                    kinds += 1;
                    if let Err(e) = wrap(kind, &source) {
                        panic!("{}: {kind:?}: {e}", path.display());
                    }
                }
            }
            assert!(kinds > 0, "{}: no function", path.display());
            seen += 1;
        }
        assert!(seen >= 3, "only {seen} examples");
    }
}
