//! A user's animation shader: checked and wrapped into a whole WGSL
//! module (see `docs/animation-shaders.md`, "The interface").
//!
//! The user writes one function, `open_color`, `close_color` or
//! `resize_color`. limen puts its own declarations after the user's code
//! (WGSL lets module-scope declarations come in any order), so a message's
//! line and column are those of the user's file.

use super::EffectKind;

/// The largest source accepted, in bytes (as victi-config's
/// `ShadersConfig::MAX_SOURCE`).
pub const MAX_SOURCE: usize = 64 * 1024;

/// What the user's code sees: the animation's values and the pictures.
/// Shared by the check and the real module.
const INTERFACE: &str = r#"
struct WindowAnim {
    progress: f32,
    progress_raw: f32,
    time: f32,
    seed: f32,
    size: vec2<f32>,
    size_from: vec2<f32>,
    size_to: vec2<f32>,
    scale: f32,
}
"#;

/// Stand-ins for the picture functions while the user's code is checked
/// alone: no resources, so whatever resource the module then has is the
/// user's.
const STUBS: &str = r#"
fn window_picture(coords: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(coords, 0.0, 0.0);
}
fn window_prev_picture(coords: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(coords, 0.0, 0.0);
}
"#;

/// The rest of the real module: the effect's values, the two layers, the
/// picture functions, and the entry points that draw the canvas (the
/// fragment one calls the user's function, named by `{KIND}`).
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
    // size_to.xy, scale.
    sizes_to: vec4<f32>,
}

@group(0) @binding(0) var<uniform> limen_effect: LimenEffect;
@group(0) @binding(1) var limen_sampler: sampler;
@group(0) @binding(2) var limen_next: texture_2d<f32>;
@group(0) @binding(3) var limen_prev: texture_2d<f32>;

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
    return WindowAnim(
        limen_effect.timing.x,
        limen_effect.timing.y,
        limen_effect.timing.z,
        limen_effect.timing.w,
        limen_effect.sizes.xy,
        limen_effect.sizes.zw,
        limen_effect.sizes_to.xy,
        limen_effect.sizes_to.z,
    );
}

@vertex
fn limen_vs(@builtin(vertex_index) index: u32) -> @builtin(position) vec4<f32> {
    // Triangle strip: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(index & 1u), f32((index >> 1u) & 1u));
    let pixel = limen_effect.canvas.xy + corner * limen_effect.canvas.zw;
    let size = limen_effect.image.xy;
    return vec4<f32>(pixel.x / size.x * 2.0 - 1.0, 1.0 - pixel.y / size.y * 2.0, 0.0, 1.0);
}

@fragment
fn limen_fs(@builtin(position) position: vec4<f32>) -> @location(0) vec4<f32> {
    let geometry = limen_effect.geometry;
    let coords = (position.xy - geometry.xy) / max(geometry.zw, vec2<f32>(1e-3));
    let c = {KIND}_color(coords, limen_anim());
    // Not a number anywhere: transparent. Otherwise alpha within 0..1 and
    // colour not below 0 (nor beyond what a half float holds).
    if !(all(c == c)) {
        return vec4<f32>(0.0);
    }
    return vec4<f32>(clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(60000.0)), clamp(c.a, 0.0, 1.0));
}
"#;

/// The user's function for `kind`.
pub fn function_name(kind: EffectKind) -> &'static str {
    match kind {
        EffectKind::Open => "open_color",
        EffectKind::Close => "close_color",
        EffectKind::Resize => "resize_color",
    }
}

/// The entry points of every wrapped module.
pub const VERTEX_ENTRY: &str = "limen_vs";
pub const FRAGMENT_ENTRY: &str = "limen_fs";

/// Checks the user's `source` for `kind` and returns the whole module to
/// compile, or one message saying what is wrong (with the line and column
/// in `source` where there is one).
pub fn wrap(kind: EffectKind, source: &str) -> Result<String, String> {
    if source.len() > MAX_SOURCE {
        return Err(format!(
            "the shader is {} bytes; at most {MAX_SOURCE}",
            source.len()
        ));
    }
    let name = function_name(kind);

    // 1. The user's code with the interface and stand-ins.
    let (module, checked) = parse_user(source, &format!("{INTERFACE}{STUBS}"))?;
    refuse_foreign(
        &module,
        &checked,
        source.len(),
        "it reads the window through `window_picture`",
    )?;
    check_signature(&module, &checked, source.len(), name)?;

    // 2. The whole module, validated as wgpu will.
    let whole = format!(
        "{source}\n{INTERFACE}{}",
        PRELUDE.replace("{KIND}", name.trim_end_matches("_color"))
    );
    validate(&whole, source.len())?;
    Ok(whole)
}

/// `line:column: ` of `span` in `text` when it lies in the user's part
/// (its first `user_len` bytes), else nothing.
pub(crate) fn place(text: &str, user_len: usize, span: naga::Span) -> String {
    let l = span.location(text);
    if (l.offset as usize) < user_len && l.line_number > 0 {
        format!("{}:{}: ", l.line_number, l.line_position)
    } else {
        String::new()
    }
}

/// Parses the user's `source` followed by limen's `declarations` (the
/// interface and stand-ins of what limen supplies): the module and the
/// text it was read from, or the parse error with its line and column.
pub(crate) fn parse_user(
    source: &str,
    declarations: &str,
) -> Result<(naga::Module, String), String> {
    let checked = format!("{source}\n{declarations}");
    let module = naga::front::wgsl::parse_str(&checked).map_err(|e| {
        let at = e
            .location(&checked)
            .filter(|l| (l.offset as usize) < source.len())
            .map(|l| format!("{}:{}: ", l.line_number, l.line_position))
            .unwrap_or_default();
        format!("{at}{}", e.message())
    })?;
    Ok((module, checked))
}

/// What the user's code may not have: entry points, resources, overrides
/// and names starting with `limen_`. (A name of the interface it is given
/// does not parse twice.) `reads` says how it reads what it needs instead.
pub(crate) fn refuse_foreign(
    module: &naga::Module,
    text: &str,
    user_len: usize,
    reads: &str,
) -> Result<(), String> {
    let at = |span: naga::Span| place(text, user_len, span);
    if let Some(entry) = module.entry_points.first() {
        return Err(format!(
            "the shader declares an entry point ({:?} `{}`); limen makes its own",
            entry.stage, entry.name
        ));
    }
    for (handle, global) in module.global_variables.iter() {
        let allowed = matches!(global.space, naga::AddressSpace::Private);
        if !allowed || global.binding.is_some() {
            return Err(format!(
                "{}the shader declares `{}` ({:?}); a shader has no resources of its own: {reads}",
                at(module.global_variables.get_span(handle)),
                global.name.as_deref().unwrap_or("a variable"),
                global.space
            ));
        }
    }
    if let Some((handle, o)) = module.overrides.iter().next() {
        return Err(format!(
            "{}the shader declares the override `{}`; use a `const`",
            at(module.overrides.get_span(handle)),
            o.name.as_deref().unwrap_or("?")
        ));
    }
    let limens = |n: &str| n.starts_with("limen_");
    let refused = |n: Option<&str>, span: naga::Span| match n {
        Some(n) if limens(n) => Err(format!(
            "{}names starting with `limen_` are limen's",
            at(span)
        )),
        _ => Ok(()),
    };
    for (handle, f) in module.functions.iter() {
        refused(f.name.as_deref(), module.functions.get_span(handle))?;
    }
    for (handle, ty) in module.types.iter() {
        refused(ty.name.as_deref(), module.types.get_span(handle))?;
    }
    for (handle, c) in module.constants.iter() {
        refused(c.name.as_deref(), module.constants.get_span(handle))?;
    }
    for (handle, g) in module.global_variables.iter() {
        refused(g.name.as_deref(), module.global_variables.get_span(handle))?;
    }
    Ok(())
}

/// Validates the whole module (`whole`, whose first `user_len` bytes are
/// the user's) with every check naga has, as wgpu will.
pub(crate) fn validate(whole: &str, user_len: usize) -> Result<naga::Module, String> {
    let module = naga::front::wgsl::parse_str(whole).map_err(|e| {
        format!(
            "{} (in limen's declarations: a name of the shader clashes with them?)",
            e.message()
        )
    })?;
    let mut validator = naga::valid::Validator::new(
        naga::valid::ValidationFlags::all(),
        naga::valid::Capabilities::default(),
    );
    validator.validate(&module).map_err(|e| {
        let at = e
            .location(whole)
            .filter(|l| (l.offset as usize) < user_len)
            .map(|l| format!("{}:{}: ", l.line_number, l.line_position))
            .unwrap_or_default();
        let mut message = e.as_inner().to_string();
        let mut inner: Option<&dyn std::error::Error> = std::error::Error::source(e.as_inner());
        while let Some(cause) = inner {
            message.push_str(": ");
            message.push_str(&cause.to_string());
            inner = cause.source();
        }
        format!("{at}{message}")
    })?;
    Ok(module)
}

/// The function an animation shader must have, for `kind`.
fn check_signature(
    module: &naga::Module,
    text: &str,
    user_len: usize,
    name: &str,
) -> Result<(), String> {
    let wanted = format!("fn {name}(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32>");
    let Some((handle, function)) = module
        .functions
        .iter()
        .find(|(_, f)| f.name.as_deref() == Some(name))
    else {
        return Err(format!("the shader has no `{wanted}`"));
    };
    let is =
        |ty: naga::Handle<naga::Type>, what: &dyn Fn(&naga::Type) -> bool| what(&module.types[ty]);
    let vector = |n: naga::VectorSize| move |t: &naga::Type| matches!(t.inner, naga::TypeInner::Vector { size, scalar } if size == n && scalar == naga::Scalar::F32);
    let anim = |t: &naga::Type| t.name.as_deref() == Some("WindowAnim");
    let fits = function.arguments.len() == 2
        && is(function.arguments[0].ty, &vector(naga::VectorSize::Bi))
        && is(function.arguments[1].ty, &anim)
        && function
            .result
            .as_ref()
            .is_some_and(|r| is(r.ty, &vector(naga::VectorSize::Quad)));
    if !fits {
        return Err(format!(
            "{}`{name}` must be `{wanted}`",
            place(text, user_len, module.functions.get_span(handle))
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FADE: &str = "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * anim.progress;\n}\n";

    #[test]
    fn a_good_shader_is_wrapped() {
        let whole = wrap(EffectKind::Open, FADE).unwrap();
        assert!(whole.starts_with(FADE), "the user's code comes first");
        assert!(whole.contains("let c = open_color(coords, limen_anim());"));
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
