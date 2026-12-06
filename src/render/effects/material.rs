//! A client's material shader (`limen_materials_v1` versions 5 and 6): checked and
//! wrapped into a whole WGSL module that draws a region with it
//! (limen-protocols `docs/material-shaders.md`, limen's
//! `docs/material-shaders.md`).
//!
//! The same machinery as the window animation shaders ([`super::shader`]):
//! the client's code first, limen's declarations after it (so a message's
//! line and column are the client's), no entry points, resources or
//! overrides of its own, naga's validation of the whole module. On top of
//! that, because a client's shader runs in every frame that shows its
//! region, two static limits on naga's IR:
//!
//! - **loops** must be `for` loops limen can count: a counter set to a
//!   constant, compared with a constant, stepped by a constant in the
//!   loop's update and not written in its body; at most
//!   [`MAX_LOOP_STEPS`] steps each and [`MAX_NESTED_STEPS`] nested (calls
//!   included). `loop`, `while` and other `for` loops are refused.
//!   Recursion never gets this far: WGSL has none, and naga's front end
//!   refuses a function that calls itself;
//! - **backdrop reads**: `backdrop` and `backdrop_blur` called at most
//!   [`MAX_BACKDROP_READS`] times per invocation, counted statically
//!   (a call in a loop as many times as the loop runs, through helpers).

use std::collections::HashMap;

use limen_protocols::materials::shader as interface;

use super::shader::{parse_user, place, refuse_foreign, validate};

pub use interface::MAX_SOURCE;

/// The most steps one loop may take.
pub const MAX_LOOP_STEPS: u64 = 64;
/// The most steps loops inside each other may take together.
pub const MAX_NESTED_STEPS: u64 = 256;
/// The most `backdrop`/`backdrop_blur` calls one invocation may make.
pub const MAX_BACKDROP_READS: u64 = 16;

/// The built-in glass, whose outline, backdrop and vertex code a material
/// shader's module shares (every name in it starts with `limen_`).
const GLASS: &str = include_str!("../shaders/material.wgsl");

/// After the client's code, the interface and the glass: a region's values
/// (`MaterialRegion` in `passes::material`), the functions the shader
/// reads the backdrop with, and the fragment entry point that calls it.
const PRELUDE: &str = r#"
struct limen_Custom {
    // xy: the box's top-left corner in output pixels; z: output pixels per
    // logical pixel; w: the largest blur σ, output pixels.
    origin: vec4<f32>,
    // x: time; y: 1 with a pointer; zw: the pointer, logical, box-local.
    values: vec4<f32>,
    // Where reads are clamped to: x0, y0, x1, y1 in output pixels.
    reach: vec4<f32>,
    // x: flags; y: the highest ladder step read.
    bits: vec4<u32>,
    params: array<vec4<f32>, MATERIAL_PARAMETERS>,
}

@group(1) @binding(0) var<uniform> limen_custom: limen_Custom;

fn limen_custom_point(at: vec2<f32>) -> vec2<f32> {
    var p = limen_custom.origin.xy + at * limen_custom.origin.z;
    if !all(p == p) {
        p = limen_custom.origin.xy;
    }
    return clamp(p, limen_custom.reach.xy, limen_custom.reach.zw);
}

fn material_param(i: u32) -> vec4<f32> {
    if i >= MATERIAL_PARAMETERS {
        return vec4<f32>(0.0);
    }
    return limen_custom.params[i];
}

// The time `MaterialIn` has (version 6), where there is none: in
// `material_outline` too.
fn material_time() -> f32 {
    return limen_custom.values.x;
}

fn limen_in_params() -> array<vec4<f32>, 8> {
    let p = limen_custom.params;
    return array<vec4<f32>, 8>(p[0], p[1], p[2], p[3], p[4], p[5], p[6], p[7]);
}

fn backdrop(at: vec2<f32>) -> vec4<f32> {
    return vec4<f32>(limen_ladder_step(limen_custom_point(at), 0u), 1.0);
}

fn backdrop_blur(at: vec2<f32>, sigma: f32) -> vec4<f32> {
    var s = sigma * limen_custom.origin.z;
    if !(s == s) {
        s = 0.0;
    }
    s = clamp(s, 0.0, limen_custom.origin.w);
    return vec4<f32>(limen_backdrop(limen_custom_point(at), s, limen_custom.bits.y), 1.0);
}

@fragment
fn limen_fs_material(in: limen_VertexOutput) -> @location(0) vec4<f32> {
    let p = in.position.xy;
    let o = limen_outline(p, in.rect, in.radii, in.bevel_radii, in.group, false);
    let coverage = clamp(0.5 - o.shape.x, 0.0, 1.0) * in.light.z
        * limen_clip_coverage(p, in.clip_rect, in.clip_radii);
    let scale = limen_custom.origin.z;
    var m: MaterialIn;
    m.position = (p - in.rect.xy) / scale;
    m.size = in.rect.zw / scale;
    m.uv = m.position / max(m.size, vec2<f32>(1e-3));
    m.distance = o.shape.x / scale;
    m.normal = o.shape.yz;
    m.scale = scale;
    m.time = limen_custom.values.x;
    m.has_pointer = limen_custom.values.y;
    m.pointer = limen_custom.values.zw;
    m.blur = limen_custom.origin.w / scale;
    m.flags = limen_custom.bits.x;
    m.params = limen_in_params();
    // Outside the outline nothing is run. (A discarded invocation goes on
    // as a helper, so the shader's derivatives still hold.)
    if coverage <= 0.0 {
        discard;
    }
    let c = material(m);
    // Not a number anywhere: transparent. Otherwise alpha within 0..1 and
    // colour not below 0 (nor beyond what a half float holds).
    if !all(c == c) {
        return vec4<f32>(0.0);
    }
    let rgb = clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(60000.0));
    return vec4<f32>(rgb, clamp(c.a, 0.0, 1.0)) * coverage;
}
"#;

/// The fragment entry point of a shader with its own outline
/// (`material_outline`): the region is cut, antialiased and lit along it,
/// its gradient from the pixel's neighbours (the outline evaluated once).
const OUTLINE_PRELUDE: &str = r#"
@fragment
fn limen_fs_material_outline(in: limen_VertexOutput) -> @location(0) vec4<f32> {
    let p = in.position.xy;
    let scale = limen_custom.origin.z;
    let local = (p - in.rect.xy) / scale;
    let d = material_outline(local);
    // Logical pixels of distance per output pixel.
    let slope = vec2<f32>(dpdx(d), dpdy(d));
    let steep = length(slope);
    var normal = vec2<f32>(0.0);
    var edge = d * scale;
    if steep > 1e-6 {
        normal = slope / steep;
        edge = d / steep;
    }
    let inside = limen_rounded_rect(p, in.rect, vec4<f32>(0.0)).x;
    var coverage = clamp(0.5 - edge, 0.0, 1.0) * clamp(0.5 - inside, 0.0, 1.0) * in.light.z
        * limen_clip_coverage(p, in.clip_rect, in.clip_radii);
    if !(coverage == coverage) {
        coverage = 0.0;
    }
    var m: MaterialIn;
    m.position = local;
    m.size = in.rect.zw / scale;
    m.uv = m.position / max(m.size, vec2<f32>(1e-3));
    m.distance = d;
    m.normal = normal;
    m.scale = scale;
    m.time = limen_custom.values.x;
    m.has_pointer = limen_custom.values.y;
    m.pointer = limen_custom.values.zw;
    m.blur = limen_custom.origin.w / scale;
    m.flags = limen_custom.bits.x;
    m.params = limen_in_params();
    // Outside the outline nothing is run: a body's box is mostly empty.
    // (A discarded invocation goes on as a helper, so the shader's
    // derivatives still hold.)
    if coverage <= 0.0 {
        discard;
    }
    let c = material(m);
    if !all(c == c) {
        return vec4<f32>(0.0);
    }
    let rgb = clamp(c.rgb, vec3<f32>(0.0), vec3<f32>(60000.0));
    return vec4<f32>(rgb, clamp(c.a, 0.0, 1.0)) * coverage;
}
"#;

/// The entry points of a wrapped module.
pub const VERTEX_ENTRY: &str = "limen_vs_main";
pub const FRAGMENT_ENTRY: &str = "limen_fs_material";
pub const OUTLINE_FRAGMENT_ENTRY: &str = "limen_fs_material_outline";

/// What a shader that passed costs at most, as counted.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Cost {
    /// `backdrop`/`backdrop_blur` calls per invocation.
    pub reads: u64,
    /// Loop steps nested, the most on any path.
    pub steps: u64,
    /// It supplies its own outline (`material_outline`).
    pub outline: bool,
    /// What it declares as `MATERIAL_FPS` (version 6, `paced`): its value
    /// (not a number when it is not a plain number), `None` when it
    /// declares none.
    pub fps: Option<f32>,
}

/// Checks the client's `source` and returns the whole module to compile
/// and what it costs, or one message saying what is wrong (with the line
/// and column in `source` where there is one).
pub fn wrap(source: &str) -> Result<(String, Cost), String> {
    if source.len() > MAX_SOURCE {
        return Err(format!(
            "the shader is {} bytes; at most {MAX_SOURCE}",
            source.len()
        ));
    }
    let declarations = format!("{}{}", interface::INTERFACE, interface::CHECK_STUBS);
    let (module, checked) = parse_user(source, &declarations)?;
    refuse_foreign(
        &module,
        &checked,
        source.len(),
        "it reads what is behind it through `backdrop` and `backdrop_blur`",
    )?;
    let material = signature(&module, &checked, source.len())?;
    let mut analysis = Analysis::new(&module, &checked, source.len());
    let mut cost = analysis.function(material)?;
    // Its own outline, if it has one: no backdrop reads, the same loops.
    if let Some(o) = outline(&module, &checked, source.len())? {
        let c = analysis.function(o)?;
        if c.reads > 0 {
            return Err(format!(
                "{}`material_outline` reads the backdrop; an outline is a shape only",
                place(&checked, source.len(), module.functions.get_span(o))
            ));
        }
        cost.outline = true;
    }
    cost.fps = declared_fps(&module);
    if cost.reads > MAX_BACKDROP_READS {
        return Err(format!(
            "`material` reads the backdrop {} times per pixel (a call in a loop counts once per step); at most {MAX_BACKDROP_READS}",
            cost.reads
        ));
    }
    let whole = format!(
        "{source}\n{}{GLASS}{PRELUDE}{}",
        interface::INTERFACE,
        if cost.outline { OUTLINE_PRELUDE } else { "" }
    );
    validate(&whole, source.len())?;
    Ok((whole, cost))
}

/// The value of the shader's `const MATERIAL_FPS` (version 6, `paced`),
/// if it declares one: a number, or what it is instead.
fn declared_fps(module: &naga::Module) -> Option<f32> {
    let (_, c) = module
        .constants
        .iter()
        .find(|(_, c)| c.name.as_deref() == Some(interface::FPS))?;
    let value = match &module.global_expressions[c.init] {
        naga::Expression::Literal(l) => literal(l),
        _ => None,
    };
    Some(value.map_or(f32::NAN, |v| v as f32))
}

/// How many steps a second a `paced` shader moves in (version 6): its
/// `MATERIAL_FPS`, which must be there and within
/// [`interface::MIN_FPS`] to [`interface::MAX_FPS`].
pub fn pace(cost: &Cost) -> Result<f32, String> {
    let (min, max) = (interface::MIN_FPS, interface::MAX_FPS);
    match cost.fps {
        None => Err(format!(
            "a paced shader declares `const {}: f32 = N;` with N from {min} to {max} steps a second; this one has none",
            interface::FPS
        )),
        Some(n) if (min..=max).contains(&n) => Ok(n),
        Some(n) if n.is_nan() => Err(format!(
            "`{}` is not a plain number; a paced shader moves {min} to {max} steps a second",
            interface::FPS
        )),
        Some(n) => Err(format!(
            "`{}` is {n}; a paced shader moves {min} to {max} steps a second",
            interface::FPS
        )),
    }
}

/// `fn material(m: MaterialIn) -> vec4<f32>`, or what is wrong.
fn signature(
    module: &naga::Module,
    text: &str,
    user_len: usize,
) -> Result<naga::Handle<naga::Function>, String> {
    let wanted = interface::FUNCTION;
    let Some((handle, function)) = module
        .functions
        .iter()
        .find(|(_, f)| f.name.as_deref() == Some("material"))
    else {
        return Err(format!("the shader has no `{wanted}`"));
    };
    let fits = function.arguments.len() == 1
        && module.types[function.arguments[0].ty].name.as_deref() == Some("MaterialIn")
        && function.result.as_ref().is_some_and(|r| {
            matches!(module.types[r.ty].inner, naga::TypeInner::Vector { size: naga::VectorSize::Quad, scalar } if scalar == naga::Scalar::F32)
        });
    if !fits {
        return Err(format!(
            "{}`material` must be `{wanted}`",
            place(text, user_len, module.functions.get_span(handle))
        ));
    }
    Ok(handle)
}

/// `fn material_outline(p: vec2<f32>) -> f32`, if the shader declares it.
fn outline(
    module: &naga::Module,
    text: &str,
    user_len: usize,
) -> Result<Option<naga::Handle<naga::Function>>, String> {
    let Some((handle, function)) = module
        .functions
        .iter()
        .find(|(_, f)| f.name.as_deref() == Some("material_outline"))
    else {
        return Ok(None);
    };
    let fits = function.arguments.len() == 1
        && matches!(module.types[function.arguments[0].ty].inner, naga::TypeInner::Vector { size: naga::VectorSize::Bi, scalar } if scalar == naga::Scalar::F32)
        && function.result.as_ref().is_some_and(|r| {
            matches!(
                module.types[r.ty].inner,
                naga::TypeInner::Scalar(naga::Scalar::F32)
            )
        });
    if !fits {
        return Err(format!(
            "{}`material_outline` must be `{}`",
            place(text, user_len, module.functions.get_span(handle)),
            interface::OUTLINE
        ));
    }
    Ok(Some(handle))
}

/// The material shaders' static limits on another kind of shader (a window
/// shader, `effects::shader::wrap_window`): what one call of `function`
/// costs, `reads` being limen's functions that each count as one read.
pub(crate) fn limits(
    module: &naga::Module,
    text: &str,
    user_len: usize,
    function: naga::Handle<naga::Function>,
    reads: &'static [&'static str],
) -> Result<Cost, String> {
    let mut analysis = Analysis::new(module, text, user_len);
    analysis.reads = reads;
    analysis.function(function)
}

/// The static limits, function by function (each once; WGSL has no
/// recursion, so the calls form no cycle).
struct Analysis<'m> {
    module: &'m naga::Module,
    text: &'m str,
    user_len: usize,
    done: HashMap<naga::Handle<naga::Function>, Cost>,
    /// limen's functions that count as one read each.
    reads: &'static [&'static str],
}

/// A number a constant expression of the shader evaluates to.
fn literal(l: &naga::Literal) -> Option<f64> {
    Some(match *l {
        naga::Literal::F32(v) => f64::from(v),
        naga::Literal::F64(v) => v,
        naga::Literal::U32(v) => f64::from(v),
        naga::Literal::I32(v) => f64::from(v),
        naga::Literal::U64(v) => v as f64,
        naga::Literal::I64(v) => v as f64,
        naga::Literal::AbstractInt(v) => v as f64,
        naga::Literal::AbstractFloat(v) => v,
        _ => return None,
    })
}

/// How a loop's counter is compared with its bound: it goes on while
/// `counter OP bound`.
#[derive(Debug, Clone, Copy)]
enum Compare {
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    NotEqual,
}

impl Compare {
    fn of(op: naga::BinaryOperator) -> Option<Self> {
        Some(match op {
            naga::BinaryOperator::Less => Compare::Less,
            naga::BinaryOperator::LessEqual => Compare::LessEqual,
            naga::BinaryOperator::Greater => Compare::Greater,
            naga::BinaryOperator::GreaterEqual => Compare::GreaterEqual,
            naga::BinaryOperator::NotEqual => Compare::NotEqual,
            _ => return None,
        })
    }

    /// The same with its sides swapped (`bound OP counter`).
    fn swapped(self) -> Self {
        match self {
            Compare::Less => Compare::Greater,
            Compare::LessEqual => Compare::GreaterEqual,
            Compare::Greater => Compare::Less,
            Compare::GreaterEqual => Compare::LessEqual,
            Compare::NotEqual => Compare::NotEqual,
        }
    }

    /// The opposite (`!(a OP b)`).
    fn negated(self) -> Option<Self> {
        Some(match self {
            Compare::Less => Compare::GreaterEqual,
            Compare::LessEqual => Compare::Greater,
            Compare::Greater => Compare::LessEqual,
            Compare::GreaterEqual => Compare::Less,
            Compare::NotEqual => return None,
        })
    }

    fn holds(self, a: f64, b: f64) -> bool {
        match self {
            Compare::Less => a < b,
            Compare::LessEqual => a <= b,
            Compare::Greater => a > b,
            Compare::GreaterEqual => a >= b,
            Compare::NotEqual => a != b,
        }
    }
}

/// The scalar kind a counter steps in, for its overflow.
#[derive(Debug, Clone, Copy)]
enum Counter {
    U32,
    I32,
    F32,
}

impl Counter {
    fn of(module: &naga::Module, ty: naga::Handle<naga::Type>) -> Option<Self> {
        match module.types[ty].inner {
            naga::TypeInner::Scalar(naga::Scalar::U32) => Some(Counter::U32),
            naga::TypeInner::Scalar(naga::Scalar::I32) => Some(Counter::I32),
            naga::TypeInner::Scalar(naga::Scalar::F32) => Some(Counter::F32),
            _ => None,
        }
    }

    /// `v + by`, as the GPU computes it (integers wrap).
    fn add(self, v: f64, by: f64) -> f64 {
        match self {
            Counter::U32 => f64::from((v as i64 + by as i64).rem_euclid(1 << 32) as u32),
            Counter::I32 => f64::from((v as i64 + by as i64) as i32),
            Counter::F32 => f64::from((v as f32) + (by as f32)),
        }
    }
}

impl<'m> Analysis<'m> {
    fn new(module: &'m naga::Module, text: &'m str, user_len: usize) -> Self {
        Self {
            module,
            text,
            user_len,
            done: HashMap::new(),
            reads: &["backdrop", "backdrop_blur"],
        }
    }

    fn at(&self, span: naga::Span) -> String {
        place(self.text, self.user_len, span)
    }

    /// What one call of `f` costs.
    fn function(&mut self, f: naga::Handle<naga::Function>) -> Result<Cost, String> {
        if let Some(cost) = self.done.get(&f) {
            return Ok(*cost);
        }
        let function = &self.module.functions[f];
        let name = function.name.as_deref().unwrap_or("");
        // limen's stand-ins: each is one read.
        if self.reads.contains(&name) && self.at(self.module.functions.get_span(f)).is_empty() {
            return Ok(Cost {
                reads: 1,
                steps: 1,
                outline: false,
                fps: None,
            });
        }
        let cost = self.block(function, &function.body, 1)?;
        self.done.insert(f, cost);
        Ok(cost)
    }

    /// The cost of `block`, inside loops whose steps multiply to `outer`.
    fn block(
        &mut self,
        function: &naga::Function,
        block: &naga::Block,
        outer: u64,
    ) -> Result<Cost, String> {
        let mut cost = Cost {
            reads: 0,
            steps: 1,
            outline: false,
            fps: None,
        };
        let statements: Vec<(&naga::Statement, &naga::Span)> = block.span_iter().collect();
        for (k, &(statement, span)) in statements.iter().enumerate() {
            let inner = match statement {
                naga::Statement::Block(b) => self.block(function, b, outer)?,
                naga::Statement::If { accept, reject, .. } => {
                    let a = self.block(function, accept, outer)?;
                    let r = self.block(function, reject, outer)?;
                    Cost {
                        reads: a.reads + r.reads,
                        steps: a.steps.max(r.steps),
                        outline: false,
                        fps: None,
                    }
                }
                naga::Statement::Switch { cases, .. } => {
                    let mut all = Cost {
                        reads: 0,
                        steps: 1,
                        outline: false,
                        fps: None,
                    };
                    for case in cases {
                        let c = self.block(function, &case.body, outer)?;
                        all.reads += c.reads;
                        all.steps = all.steps.max(c.steps);
                    }
                    all
                }
                naga::Statement::Loop {
                    body, continuing, ..
                } => {
                    let n = self.loop_steps(function, &statements[..k], body, continuing, *span)?;
                    let nested = outer.saturating_mul(n);
                    if nested > MAX_NESTED_STEPS {
                        return Err(format!(
                            "{}loops inside each other take {nested} steps together; at most {MAX_NESTED_STEPS}",
                            self.at(*span)
                        ));
                    }
                    let b = self.block(function, body, nested)?;
                    let c = self.block(function, continuing, nested)?;
                    Cost {
                        reads: (b.reads + c.reads).saturating_mul(n),
                        steps: n.saturating_mul(b.steps.max(c.steps)),
                        outline: false,
                        fps: None,
                    }
                }
                naga::Statement::Call { function: f, .. } => {
                    let callee = self.function(*f)?;
                    let nested = outer.saturating_mul(callee.steps);
                    if nested > MAX_NESTED_STEPS {
                        return Err(format!(
                            "{}this call runs loops of {} steps inside loops of {outer}; at most {MAX_NESTED_STEPS} together",
                            self.at(*span),
                            callee.steps
                        ));
                    }
                    callee
                }
                _ => continue,
            };
            cost.reads = cost.reads.saturating_add(inner.reads);
            cost.steps = cost.steps.max(inner.steps);
        }
        Ok(cost)
    }

    /// How many steps a loop takes, if limen can count them: a `for` loop
    /// whose counter starts at a constant (set by the statements `before`
    /// it in its block, or where it is declared), goes on while it compares
    /// with a constant, is stepped by a constant in the loop's update and
    /// is not written anywhere else.
    fn loop_steps(
        &self,
        function: &naga::Function,
        before: &[(&naga::Statement, &naga::Span)],
        body: &naga::Block,
        continuing: &naga::Block,
        span: naga::Span,
    ) -> Result<u64, String> {
        let refuse = |why: &str| {
            Err(format!(
                "{}a loop limen cannot count ({why}): a material shader's loops are `for (var i = A; i < B; i += C)` with constants A, B and C, at most {MAX_LOOP_STEPS} steps",
                self.at(span)
            ))
        };
        let exprs = &function.expressions;
        // The value of a constant expression.
        let constant = |h: naga::Handle<naga::Expression>| -> Option<f64> {
            match &exprs[h] {
                naga::Expression::Literal(l) => literal(l),
                naga::Expression::Constant(c) => {
                    match &self.module.global_expressions[self.module.constants[*c].init] {
                        naga::Expression::Literal(l) => literal(l),
                        naga::Expression::ZeroValue(_) => Some(0.0),
                        _ => None,
                    }
                }
                naga::Expression::ZeroValue(_) => Some(0.0),
                _ => None,
            }
        };
        let variable = |h: naga::Handle<naga::Expression>| match exprs[h] {
            naga::Expression::LocalVariable(v) => Some(v),
            _ => None,
        };
        let loaded = |h: naga::Handle<naga::Expression>| match exprs[h] {
            naga::Expression::Load { pointer } => variable(pointer),
            _ => None,
        };

        // The condition: the first statement that is not an `Emit`, an
        // `if` that breaks.
        let first = body.iter().find(|s| !matches!(s, naga::Statement::Emit(_)));
        let Some(naga::Statement::If {
            condition,
            accept,
            reject,
        }) = first
        else {
            return refuse("it has no condition");
        };
        let breaks = |b: &naga::Block| {
            let mut left = b.iter().filter(|s| !matches!(s, naga::Statement::Emit(_)));
            matches!(left.next(), Some(naga::Statement::Break)) && left.next().is_none()
        };
        let goes_on_while_true = if accept.is_empty() && breaks(reject) {
            true
        } else if reject.is_empty() && breaks(accept) {
            false
        } else {
            return refuse("its condition is not a plain comparison");
        };
        let naga::Expression::Binary { op, left, right } = exprs[*condition] else {
            return refuse("its condition is not a comparison");
        };
        let Some(compare) = Compare::of(op) else {
            return refuse("its condition is not a comparison");
        };
        let (counter, compare, bound) = match (loaded(left), loaded(right)) {
            (Some(v), None) => (v, compare, constant(right)),
            (None, Some(v)) => (v, compare.swapped(), constant(left)),
            _ => return refuse("its condition does not compare a counter with a constant"),
        };
        let Some(bound) = bound else {
            return refuse("its bound is not a constant");
        };
        let compare = if goes_on_while_true {
            compare
        } else {
            match compare.negated() {
                Some(c) => c,
                None => return refuse("its condition is not a plain comparison"),
            }
        };
        let local = &function.local_variables[counter];
        let Some(kind) = Counter::of(self.module, local.ty) else {
            return refuse("its counter is not a u32, an i32 or an f32");
        };

        // The step: the update stores counter ± constant, and nothing else.
        let stores: Vec<&naga::Statement> = continuing
            .iter()
            .filter(|s| !matches!(s, naga::Statement::Emit(_)))
            .collect();
        let step = match stores.as_slice() {
            [naga::Statement::Store { pointer, value }] if variable(*pointer) == Some(counter) => {
                match exprs[*value] {
                    naga::Expression::Binary {
                        op: naga::BinaryOperator::Add,
                        left,
                        right,
                    } => match (loaded(left), loaded(right)) {
                        (Some(v), None) if v == counter => constant(right),
                        (None, Some(v)) if v == counter => constant(left),
                        _ => None,
                    },
                    naga::Expression::Binary {
                        op: naga::BinaryOperator::Subtract,
                        left,
                        right,
                    } if loaded(left) == Some(counter) => constant(right).map(|c| -c),
                    _ => None,
                }
            }
            _ => None,
        };
        let Some(step) = step else {
            return refuse("its update does not step its counter by a constant");
        };
        if writes(function, body, counter) {
            return refuse("its counter is written inside the loop");
        }

        // The start: the counter's last store before the loop, or its
        // initial value.
        let mut start = None;
        let mut stored = false;
        for (s, _) in before.iter().rev() {
            if let naga::Statement::Store { pointer, value } = s
                && variable(*pointer) == Some(counter)
            {
                start = constant(*value);
                stored = true;
                break;
            }
        }
        if !stored {
            start = match local.init {
                Some(init) => constant(init),
                None => Some(0.0),
            };
        }
        let Some(mut value) = start else {
            return refuse("its counter does not start at a constant");
        };

        let mut steps = 0;
        while compare.holds(value, bound) {
            steps += 1;
            if steps > MAX_LOOP_STEPS {
                return refuse(&format!("more than {MAX_LOOP_STEPS} steps"));
            }
            value = kind.add(value, step);
        }
        Ok(steps)
    }
}

/// Whether anything in `block` writes `counter`: a store to it (or a part
/// of it), or a pointer to it passed to a function.
fn writes(
    function: &naga::Function,
    block: &naga::Block,
    counter: naga::Handle<naga::LocalVariable>,
) -> bool {
    let exprs = &function.expressions;
    // Whether the pointer `h` points into the counter.
    let into = |mut h: naga::Handle<naga::Expression>| loop {
        match exprs[h] {
            naga::Expression::LocalVariable(v) => return v == counter,
            naga::Expression::Access { base, .. } | naga::Expression::AccessIndex { base, .. } => {
                h = base
            }
            _ => return false,
        }
    };
    block.iter().any(|s| match s {
        naga::Statement::Store { pointer, .. } => into(*pointer),
        naga::Statement::Call { arguments, .. } => arguments.iter().any(|a| into(*a)),
        naga::Statement::Atomic { pointer, .. } => into(*pointer),
        naga::Statement::Block(b) => writes(function, b, counter),
        naga::Statement::If { accept, reject, .. } => {
            writes(function, accept, counter) || writes(function, reject, counter)
        }
        naga::Statement::Switch { cases, .. } => {
            cases.iter().any(|c| writes(function, &c.body, counter))
        }
        naga::Statement::Loop {
            body, continuing, ..
        } => writes(function, body, counter) || writes(function, continuing, counter),
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INVERT: &str = "fn material(m: MaterialIn) -> vec4<f32> {\n    let b = backdrop(m.position);\n    return vec4<f32>(vec3<f32>(1.0) - b.rgb, 1.0);\n}\n";

    fn err(source: &str) -> String {
        wrap(source).unwrap_err()
    }

    #[test]
    fn a_good_shader_is_wrapped() {
        let (whole, cost) = wrap(INVERT).unwrap();
        assert!(whole.starts_with(INVERT), "the client's code comes first");
        assert!(whole.contains("let c = material(m);"));
        assert_eq!(cost.reads, 1);
    }

    #[test]
    fn a_syntax_error_names_its_line() {
        let source = "// a comment\nfn material(m: MaterialIn) -> vec4<f32> {\n    return backdrop(m.position) * ;\n}\n";
        assert!(err(source).starts_with("3:"), "{}", err(source));
    }

    #[test]
    fn the_signature_must_fit() {
        for source in [
            "fn material(p: vec2<f32>) -> vec4<f32> { return vec4<f32>(0.0); }",
            "fn material(m: MaterialIn) -> vec3<f32> { return vec3<f32>(0.0); }",
            "fn materials(m: MaterialIn) -> vec4<f32> { return vec4<f32>(0.0); }",
        ] {
            let e = err(source);
            assert!(
                e.contains("fn material(m: MaterialIn) -> vec4<f32>"),
                "{source}: {e}"
            );
        }
    }

    #[test]
    fn resources_entry_points_overrides_and_limen_names_are_refused() {
        let base = "fn material(m: MaterialIn) -> vec4<f32> { return vec4<f32>(0.0); }\n";
        for (extra, what) in [
            (
                "@fragment fn main() -> @location(0) vec4<f32> { return vec4<f32>(1.0); }",
                "entry point",
            ),
            (
                "@group(1) @binding(0) var<uniform> mine: vec4<f32>;",
                "no resources of its own",
            ),
            (
                "var<workgroup> shared_data: array<f32, 4>;",
                "no resources of its own",
            ),
            ("override speed: f32 = 1.0;", "override"),
            ("fn limen_helper() -> f32 { return 1.0; }", "limen_"),
        ] {
            let e = err(&format!("{base}{extra}"));
            assert!(e.contains(what), "{extra}: {e}");
        }
        // Its own `backdrop` clashes with limen's.
        assert!(
            wrap(&format!(
                "{base}fn backdrop(at: vec2<f32>) -> vec4<f32> {{ return vec4<f32>(0.0); }}"
            ))
            .is_err()
        );
        wrap(&format!("{base}var<private> scratch: f32;")).unwrap();
    }

    #[test]
    fn counted_loops_pass_and_cost_their_steps() {
        let source = "fn material(m: MaterialIn) -> vec4<f32> {
    var sum = vec4<f32>(0.0);
    for (var i = 0; i < 4; i++) {
        sum += backdrop(m.position + vec2<f32>(f32(i), 0.0));
    }
    for (var k = 10u; k > 0u; k -= 2u) {
        for (var j = 0.0; j <= 1.0; j += 0.25) {
            sum += vec4<f32>(j);
        }
    }
    return sum * 0.25;
}
";
        let (_, cost) = wrap(source).unwrap();
        assert_eq!(cost.reads, 4);
        assert_eq!(cost.steps, 25);
    }

    #[test]
    fn loops_that_cannot_be_counted_are_refused() {
        for body in [
            "loop { x += 1.0; if x > 3.0 { break; } }",
            "while x < 3.0 { x += 1.0; }",
            "for (var i = 0; i < 4;) { x += 1.0; i++; }",
            "for (var i = 0; i < 4; i++) { i = 0; }",
            "for (var i = 0; i < i32(m.size.x); i++) { x += 1.0; }",
            "for (var i = 0u; i >= 0u; i--) { x += 1.0; }",
            "for (var i = 0; i < 100; i++) { x += 1.0; }",
            "for (var i = 0; i != 5; i += 2) { x += 1.0; }",
        ] {
            let source = format!(
                "fn material(m: MaterialIn) -> vec4<f32> {{\n    var x = 0.0;\n    {body}\n    return vec4<f32>(x);\n}}\n"
            );
            let e = err(&source);
            assert!(e.contains("loop limen cannot count"), "{body}: {e}");
            assert!(e.starts_with("3:"), "{body}: {e}");
        }
    }

    #[test]
    fn nested_steps_and_reads_through_helpers_are_counted() {
        let deep = "fn inner() -> f32 {
    var x = 0.0;
    for (var i = 0; i < 32; i++) { x += 1.0; }
    return x;
}
fn material(m: MaterialIn) -> vec4<f32> {
    var x = 0.0;
    for (var i = 0; i < 16; i++) { x += inner(); }
    return vec4<f32>(x);
}
";
        assert!(err(deep).contains("at most 256"), "{}", err(deep));
        let reads = "fn two(p: vec2<f32>) -> vec4<f32> {
    return backdrop(p) + backdrop_blur(p, 4.0);
}
fn material(m: MaterialIn) -> vec4<f32> {
    var c = vec4<f32>(0.0);
    for (var i = 0; i < 9; i++) { c += two(m.position); }
    return c;
}
";
        let e = err(reads);
        assert!(e.contains("18 times"), "{e}");
    }

    #[test]
    fn an_outline_of_its_own_is_taken_and_kept_to_shapes() {
        let ring = "fn material_outline(p: vec2<f32>) -> f32 {
    return length(p - vec2<f32>(50.0)) - 40.0;
}
fn material(m: MaterialIn) -> vec4<f32> {
    return backdrop(m.position) + material_param(100u);
}
";
        let (whole, cost) = wrap(ring).unwrap();
        assert!(cost.outline);
        assert!(whole.contains(OUTLINE_FRAGMENT_ENTRY));
        let (_, plain) = wrap(INVERT).unwrap();
        assert!(!plain.outline);
        let reads = "fn material_outline(p: vec2<f32>) -> f32 {
    return backdrop(p).r;
}
fn material(m: MaterialIn) -> vec4<f32> { return vec4<f32>(0.0); }
";
        assert!(
            err(reads).contains("an outline is a shape only"),
            "{}",
            err(reads)
        );
        let wrong = "fn material_outline(p: vec2<f32>) -> vec2<f32> { return p; }
fn material(m: MaterialIn) -> vec4<f32> { return vec4<f32>(0.0); }
";
        assert!(
            err(wrong).contains("must be `fn material_outline"),
            "{}",
            err(wrong)
        );
    }

    /// A shader's derivatives are taken where the region is drawn, also
    /// with its own outline (whose fragment discards before calling it).
    #[test]
    fn derivatives_are_allowed() {
        let source = "fn material_outline(p: vec2<f32>) -> f32 { return length(p) - 10.0; }
fn material(m: MaterialIn) -> vec4<f32> {
    return vec4<f32>(vec3<f32>(abs(dpdx(m.position.x))), 1.0);
}
";
        wrap(source).unwrap();
    }

    /// Version 6: `material_time()` is callable in the outline, and a
    /// paced shader's `MATERIAL_FPS` is read and held to 1 to 30.
    #[test]
    fn the_time_in_an_outline_and_a_pace() {
        let source = "const MATERIAL_FPS: f32 = 20.0;
fn material_outline(p: vec2<f32>) -> f32 {
    return length(p - vec2<f32>(50.0)) - 40.0 - sin(material_time() * 2.0);
}
fn material(m: MaterialIn) -> vec4<f32> { return vec4<f32>(fract(material_time())); }
";
        let (whole, cost) = wrap(source).unwrap();
        assert!(whole.contains("fn material_time() -> f32"));
        assert_eq!(pace(&cost), Ok(20.0));
        let (_, none) = wrap(INVERT).unwrap();
        assert!(pace(&none).unwrap_err().contains("has none"));
        for (fps, why) in [("0.5", "0.5"), ("31.0", "31"), ("1e9", "1000000000")] {
            let (_, c) = wrap(&format!("const MATERIAL_FPS: f32 = {fps};\n{INVERT}")).unwrap();
            let e = pace(&c).unwrap_err();
            assert!(e.contains(why) && e.contains("1 to 30"), "{fps}: {e}");
        }
        // The shader may not declare the compositor's `material_time`.
        assert!(
            wrap(&format!(
                "fn material_time() -> f32 {{ return 1.0; }}\n{INVERT}"
            ))
            .is_err()
        );
        // Parameters past 127 are read (a region of version 6 has 256).
        wrap("fn material(m: MaterialIn) -> vec4<f32> { return material_param(255u); }").unwrap();
    }

    #[test]
    fn recursion_is_refused() {
        let source = "fn again(x: f32) -> f32 { return again(x); }\nfn material(m: MaterialIn) -> vec4<f32> { return vec4<f32>(again(1.0)); }\n";
        assert!(wrap(source).is_err());
    }

    #[test]
    fn too_large_a_shader_is_refused() {
        let source = format!("{INVERT}{}", "//\n".repeat(MAX_SOURCE));
        assert!(err(&source).contains("at most"));
    }

    /// The shipped examples (`examples/materials/`) compile.
    #[test]
    fn the_examples_compile() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/materials");
        let mut seen = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "wgsl") {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            if let Err(e) = wrap(&source) {
                panic!("{}: {e}", path.display());
            }
            seen.push(path.file_name().unwrap().to_string_lossy().into_owned());
        }
        seen.sort();
        for wanted in ["glass.wgsl", "grain.wgsl", "halftone.wgsl", "ripple.wgsl"] {
            assert!(
                seen.iter().any(|s| s == wanted),
                "{wanted} missing: {seen:?}"
            );
        }
    }
}
