//! Effect shaders on limen's side (`docs/animation-shaders.md`): where
//! each hook's shader comes from (the person's `[motion.shaders]`, else the
//! look's effect when `[motion.effects]` chooses it, from the plan the
//! shell wrote, `[motion] look_effects`), read and checked (here, at once:
//! the message is known), made into pipelines on another thread (the
//! render thread never waits for a driver's compiler: until the pipeline
//! is there the hook is limen's own), whether an effect starts, and what
//! is said when a shader is broken or over its time budget.
//!
//! A shader that cannot be used never breaks a frame: that hook is limen's
//! own (none for most, the stretched new picture for a resize, the fade
//! for the unlock), one error goes to the log per change of the shader,
//! and the status file (`<socket>.shaders`, next to the lock state file)
//! says it for the settings window and `victi-shell msg look status`.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, SystemTime},
};

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::compositor::{BufferAssignment, SurfaceAttributes, with_states},
};
use victi_config::{MotionConfig, ShaderSource, ShadersConfig, fx};

use crate::{
    Limen,
    motion::{CubicBezier, Spring},
    render::effects::{EffectKind, Program, shader},
    scene::{
        NodeId,
        effects::{Curve, Timing},
    },
};

/// What became of a kind's shader.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ShaderStatus {
    /// None configured.
    #[default]
    None,
    /// Checked; its pipeline is being made.
    Compiling,
    Ok,
    /// Not usable: the message (file, line and column where there are
    /// some). The built-in animation is used.
    Error(String),
}

/// Where a hook's shader comes from.
#[derive(Debug, Clone, PartialEq, Default)]
enum Origin {
    #[default]
    None,
    /// `[motion.shaders]`: a file or the WGSL itself.
    Person(String),
    /// The look's effect.
    Plan(fx::Planned),
}

#[derive(Debug, Default)]
struct KindState {
    origin: Origin,
    /// The file it names, and its modification time and size when read.
    file: Option<PathBuf>,
    stamp: Option<(Option<SystemTime>, u64)>,
    status: ShaderStatus,
    /// The module checked, waiting for its pipeline (its generation).
    compiling: Option<u64>,
    /// Over its time budget: limen's own for the rest of the session.
    over_budget: bool,
}

/// A pipeline made on another thread: (kind, generation, the module, the
/// program or why not).
type Compiled = (EffectKind, u64, Arc<str>, Result<Program, String>);

/// The effect shaders as configured.
#[derive(Debug)]
pub struct EffectShaders {
    kinds: [KindState; EffectKind::COUNT],
    /// Each hook's timing.
    pub timings: [Timing; EffectKind::COUNT],
    /// How long opening and closing take, and along which curve.
    pub open: Timing,
    pub close: Timing,
    /// Where the status is written (`None`: nowhere).
    pub status_path: Option<PathBuf>,
    /// Errors said in the log so far (one per change of a shader).
    pub errors_reported: u64,
    /// The latest error of a client's material shader
    /// (`protocol::materials`), said in the same file.
    material: Option<String>,
    /// The latest error of a window shader (`protocol::wm::effects`).
    window: Option<String>,
    /// The plan of the look's effects, as read, and what was wrong with it.
    plan: Option<fx::Plan>,
    plan_error: Option<String>,
    plan_stamp: Option<(Option<SystemTime>, u64)>,
    /// Pipelines made on other threads.
    compiled_tx: mpsc::Sender<Compiled>,
    compiled_rx: mpsc::Receiver<Compiled>,
    generation: u64,
    /// The hooks ready last told to the window manager.
    pub hooks_told: Option<u32>,
    /// Wakes the event loop when a pipeline is made.
    pub wake: Option<calloop::ping::Ping>,
    /// A wait before each pipeline is made (tests: a slow driver's first
    /// use); `LIMEN_EFFECT_COMPILE_DELAY_MS` at start.
    pub compile_delay: Option<Duration>,
}

impl Default for EffectShaders {
    fn default() -> Self {
        let defaults = ShadersConfig::default();
        let motion = MotionConfig::default();
        let (compiled_tx, compiled_rx) = mpsc::channel();
        Self {
            kinds: Default::default(),
            timings: std::array::from_fn(|i| default_timing(EffectKind::HOOKS[i], &motion)),
            open: timing(defaults.open_duration, defaults.open_curve, &motion),
            close: timing(defaults.close_duration, defaults.close_curve, &motion),
            status_path: None,
            errors_reported: 0,
            material: None,
            window: None,
            plan: None,
            plan_error: None,
            plan_stamp: None,
            compiled_tx,
            compiled_rx,
            generation: 0,
            hooks_told: None,
            wake: None,
            compile_delay: compile_delay(),
        }
    }
}

impl EffectShaders {
    pub fn status(&self, kind: EffectKind) -> &ShaderStatus {
        &self.kinds[kind.index()].status
    }

    /// The status file's text: one line per hook, `KIND ok`, `KIND none`,
    /// `KIND compiling` or `KIND error MESSAGE` (the message on one line).
    pub fn status_text(&self) -> String {
        let mut out = String::new();
        for kind in EffectKind::HOOKS {
            let line = match self.status(kind) {
                ShaderStatus::None => "none".to_owned(),
                ShaderStatus::Compiling => "compiling".to_owned(),
                ShaderStatus::Ok => "ok".to_owned(),
                ShaderStatus::Error(m) => format!("error {}", m.replace(['\n', '\r'], " ")),
            };
            out.push_str(&format!("{} {line}\n", kind.name()));
        }
        if let Some(m) = &self.plan_error {
            out.push_str(&format!("effects error {}\n", m.replace(['\n', '\r'], " ")));
        }
        // A client's material shader that could not be used or was
        // switched off: the latest (victi-settings shows every `error`).
        if let Some(m) = &self.material {
            out.push_str(&format!(
                "material error {}\n",
                m.replace(['\n', '\r'], " ")
            ));
        }
        // A window shader the window manager gave that was refused or
        // switched off: the latest.
        if let Some(m) = &self.window {
            out.push_str(&format!("window error {}\n", m.replace(['\n', '\r'], " ")));
        }
        out
    }

    /// Records the latest window shader error and rewrites the file.
    pub fn set_window_error(&mut self, message: Option<String>) {
        self.window = message;
        self.write_status();
    }

    /// Records the latest material shader error and rewrites the file.
    pub fn set_material_error(&mut self, message: Option<String>) {
        self.material = message;
        self.write_status();
    }

    fn write_status(&self) {
        let Some(path) = &self.status_path else {
            return;
        };
        let tmp = path.with_extension("shaders.tmp");
        let written =
            std::fs::write(&tmp, self.status_text()).and_then(|()| std::fs::rename(&tmp, path));
        if let Err(err) = written {
            tracing::debug!(path = %path.display(), "cannot write the shader status: {err}");
        }
    }

    /// The look's numbers for `kind` (0 where it gave none).
    fn params(&self, kind: EffectKind) -> [f32; 16] {
        let mut out = [0.0; 16];
        if let Origin::Plan(p) = &self.kinds[kind.index()].origin {
            for (o, v) in out.iter_mut().zip(&p.params) {
                *o = *v as f32;
            }
        }
        out
    }
}

/// A timed animation's timing from `[motion.shaders]`.
fn timing(ms: u32, curve: victi_config::Curve, motion: &MotionConfig) -> Timing {
    Timing {
        duration: Duration::from_millis(u64::from(ms)),
        curve: match curve.bezier() {
            Some([x1, y1, x2, y2]) => Curve::Bezier(CubicBezier { x1, y1, x2, y2 }),
            None => Curve::Spring(Spring {
                stiffness: motion.spring_stiffness,
                damping_ratio: motion.damping_ratio,
            }),
        },
    }
}

/// A hook's timing when its effect gives none: the switch follows
/// `[motion]`'s spring (as the window manager's slide does), the others a
/// duration along ease-out.
fn default_timing(kind: EffectKind, motion: &MotionConfig) -> Timing {
    use victi_config::Curve as C;
    let ms = match kind {
        EffectKind::Open | EffectKind::Restore => 250,
        EffectKind::Close => 200,
        EffectKind::Minimize | EffectKind::ToWorkspace => 300,
        EffectKind::Focus => 300,
        EffectKind::Lock => 400,
        EffectKind::Unlock => 300,
        _ => 250,
    };
    let curve = if kind == EffectKind::Switch {
        C::Spring
    } else {
        C::EaseOut
    };
    timing(ms, curve, motion)
}

/// The modification time and size of `path`.
fn stamp(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

/// Reads the file at `path` for a shader (at most its size).
fn read_shader(path: &Path) -> Result<String, String> {
    let shown = path.display().to_string();
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > shader::MAX_SOURCE as u64 => Err(format!(
            "{shown}: {} bytes; at most {}",
            meta.len(),
            shader::MAX_SOURCE
        )),
        _ => std::fs::read_to_string(path).map_err(|e| format!("{shown}: {e}")),
    }
}

/// `file:` before a message with a line and column, `file: ` before others.
fn named(shown: &str, e: String) -> String {
    if e.starts_with(|c: char| c.is_ascii_digit()) {
        format!("{shown}:{e}")
    } else {
        format!("{shown}: {e}")
    }
}

/// Reads and checks the shader `value` names for `kind`: the module to
/// compile, or what is wrong.
fn load(
    kind: EffectKind,
    value: &str,
    dir: &Path,
) -> (Option<PathBuf>, Result<shader::Wrapped, String>) {
    match ShadersConfig::source(value, dir) {
        ShaderSource::Inline(source) => (
            None,
            shader::wrap_effect(kind, &source).map_err(|e| format!("limen.toml (inline): {e}")),
        ),
        ShaderSource::File(path) => {
            let shown = path.display().to_string();
            let result = read_shader(&path).and_then(|source| {
                shader::wrap_effect(kind, &source).map_err(|e| named(&shown, e))
            });
            (Some(path), result)
        }
    }
}

/// Reads and checks the look's effect for `kind`.
fn load_planned(
    kind: EffectKind,
    planned: &fx::Planned,
) -> (Option<PathBuf>, Result<shader::Wrapped, String>) {
    if let Some(name) = planned.builtin() {
        let hook = kind.hook().expect("a hook");
        let result = match limen_protocols::effects::library(name, hook) {
            Some(source) => {
                shader::wrap_effect(kind, source).map_err(|e| format!("builtin:{name}: {e}"))
            }
            None => Err(format!("no built-in effect {name} for {}", kind.name())),
        };
        return (None, result);
    }
    let path = planned.shader.clone();
    let shown = path.display().to_string();
    let result = read_shader(&path)
        .and_then(|source| shader::wrap_effect(kind, &source).map_err(|e| named(&shown, e)));
    (Some(path), result)
}

/// The test hook that holds each pipeline back this long on its thread
/// (`LIMEN_EFFECT_COMPILE_DELAY_MS`): a first use while the driver is
/// still compiling.
fn compile_delay() -> Option<Duration> {
    std::env::var("LIMEN_EFFECT_COMPILE_DELAY_MS")
        .ok()?
        .parse()
        .ok()
        .map(Duration::from_millis)
}

impl Limen {
    /// `[motion]` changed (at start, and with every change of
    /// `limen.toml`): the plan is read again and every shader is read and
    /// checked again.
    pub fn apply_effect_config(&mut self, motion: &MotionConfig) {
        let shaders = &motion.shaders;
        let fxs = &mut self.effect_shaders;
        fxs.open = timing(shaders.open_duration, shaders.open_curve, motion);
        let mut origins = Vec::new();
        fxs.close = timing(shaders.close_duration, shaders.close_curve, motion);
        // The plan of the look's effects.
        let plan_path = motion.look_effects.as_deref().map(PathBuf::from);
        fxs.plan_stamp = plan_path.as_deref().and_then(stamp);
        (fxs.plan, fxs.plan_error) = match &plan_path {
            None => (None, None),
            Some(path) => match std::fs::read_to_string(path)
                .map_err(|e| e.to_string())
                .and_then(|t| fx::Plan::parse(&t))
            {
                Ok(plan) => (Some(plan), None),
                Err(e) => {
                    let message = format!("{}: {e}", path.display());
                    tracing::error!(
                        "[motion] look_effects: {message}; the look's effects are not used"
                    );
                    (None, Some(message))
                }
            },
        };
        for kind in EffectKind::HOOKS {
            let person = match kind {
                EffectKind::Open => shaders.open.clone(),
                EffectKind::Close => shaders.close.clone(),
                EffectKind::Resize => shaders.resize.clone(),
                _ => None,
            };
            let hook = kind.name();
            let chosen = if kind == EffectKind::Switch {
                motion.workspace == victi_config::WorkspaceMotion::Look
            } else {
                motion.effects.get(hook) == fx::Choice::Look
            };
            let planned = fxs
                .plan
                .as_ref()
                .filter(|_| chosen)
                .and_then(|p| p.hooks.get(hook))
                .cloned();
            let origin = match (person, planned) {
                (Some(v), _) => Origin::Person(v),
                (None, Some(p)) => Origin::Plan(p),
                (None, None) => Origin::None,
            };
            fxs.timings[kind.index()] = match &origin {
                Origin::Person(_) if kind == EffectKind::Open => fxs.open,
                Origin::Person(_) if kind == EffectKind::Close => fxs.close,
                Origin::Plan(p) => {
                    let base = default_timing(kind, motion);
                    Timing {
                        duration: p
                            .duration
                            .map_or(base.duration, |ms| Duration::from_millis(u64::from(ms))),
                        curve: p.curve.map_or(base.curve, |c| timing(0, c, motion).curve),
                    }
                }
                _ => default_timing(kind, motion),
            };
            origins.push((kind, origin));
        }
        for (kind, origin) in origins {
            let state = &mut self.effect_shaders.kinds[kind.index()];
            state.origin = origin;
            state.stamp = None;
            self.effect_reload(kind, true);
        }
        self.effect_setup(motion);
        self.effect_shaders.write_status();
    }

    /// What the scene gives every hook: the numbers, grids, springs and
    /// palette of the look's effects.
    fn effect_setup(&mut self, motion: &MotionConfig) {
        let _ = motion;
        let fxs = &self.effect_shaders;
        let setup = &mut self.scene.effects.setup;
        for kind in EffectKind::HOOKS {
            setup.params[kind.index()] = fxs.params(kind);
            let planned = match &fxs.kinds[kind.index()].origin {
                Origin::Plan(p) => Some(p),
                _ => None,
            };
            setup.grids[kind.index()] =
                if self.renderer.effects.has_grid(kind) || kind == EffectKind::Move {
                    Some(
                        planned
                            .and_then(|p| p.grid)
                            .unwrap_or(if kind == EffectKind::Move { 12 } else { 16 }),
                    )
                } else {
                    None
                };
            if kind == EffectKind::Move {
                setup.stiffness = planned.and_then(|p| p.stiffness).unwrap_or(300.0);
                setup.damping = planned.and_then(|p| p.damping).unwrap_or(0.5);
            }
            if kind == EffectKind::Post {
                setup.post = fxs.kinds[kind.index()].origin != Origin::None;
                setup.post_animated = planned.is_some_and(|p| p.animated);
            }
        }
        let light = self.clients.appearance.scheme == victi_config::Scheme::Light;
        let palette = fxs
            .plan
            .as_ref()
            .map(|p| if light { &p.light } else { &p.dark });
        for (i, role) in fx::PALETTE_ROLES.iter().enumerate() {
            setup.palette[i] = palette
                .and_then(|p| p.get(*role))
                .and_then(|c| fx::Plan::linear(c))
                .unwrap_or([0.0; 4]);
        }
        if self.scene.effects.post_start == Duration::ZERO {
            self.scene.effects.post_start = self.backend.now();
        }
    }

    /// Reads `kind`'s shader again if `force`, or if its file changed since
    /// it was read; checks it at once and has its pipeline made on another
    /// thread. Reports a change of its status.
    fn effect_reload(&mut self, kind: EffectKind, force: bool) {
        let state = &self.effect_shaders.kinds[kind.index()];
        if !force {
            match &state.file {
                Some(path) if stamp(path) != state.stamp => {}
                _ => return,
            }
        }
        let dir = self
            .clients
            .config_dir
            .clone()
            .unwrap_or_else(|| PathBuf::from("."));
        let (file, result) = match &state.origin {
            Origin::None => (None, Ok(None)),
            Origin::Person(value) => {
                let (file, result) = load(kind, value, &dir);
                (file, result.map(Some))
            }
            Origin::Plan(planned) => {
                let (file, result) = load_planned(kind, planned);
                (file, result.map(Some))
            }
        };
        let stamp = file.as_deref().and_then(stamp);
        let state = &mut self.effect_shaders.kinds[kind.index()];
        state.file = file;
        state.stamp = stamp;
        state.compiling = None;
        let status = match result {
            Ok(None) => {
                self.renderer.effects.put_program(kind, None);
                ShaderStatus::None
            }
            Ok(Some(wrapped)) => {
                let module: Arc<str> = Arc::from(wrapped.module);
                if self.renderer.effects.program_is(kind, &module) && !state.over_budget {
                    ShaderStatus::Ok
                } else {
                    self.renderer.effects.put_program(kind, None);
                    self.effect_shaders.generation += 1;
                    let generation = self.effect_shaders.generation;
                    self.effect_shaders.kinds[kind.index()].compiling = Some(generation);
                    let maker = self.renderer.effects.maker();
                    let tx = self.effect_shaders.compiled_tx.clone();
                    let grid = wrapped.grid;
                    let wake = self.effect_shaders.wake.clone();
                    let delay = self.effect_shaders.compile_delay;
                    let spawned = std::thread::Builder::new()
                        .name("limen-effect-compile".into())
                        .spawn(move || {
                            if let Some(d) = delay {
                                std::thread::sleep(d);
                            }
                            let result = maker.make(kind.name(), module.clone(), grid);
                            let _ = tx.send((kind, generation, module, result));
                            if let Some(wake) = wake {
                                wake.ping();
                            }
                        });
                    match spawned {
                        Ok(_) => ShaderStatus::Compiling,
                        Err(e) => ShaderStatus::Error(format!("cannot start its compile: {e}")),
                    }
                }
            }
            Err(message) => {
                self.renderer.effects.put_program(kind, None);
                ShaderStatus::Error(message)
            }
        };
        self.effect_status(kind, status);
    }

    /// Pipelines made since the last call are put in place (those of a
    /// shader that changed meanwhile are dropped).
    pub fn effects_poll_compiled(&mut self) {
        let mut any = false;
        while let Ok((kind, generation, _module, result)) =
            self.effect_shaders.compiled_rx.try_recv()
        {
            if self.effect_shaders.kinds[kind.index()].compiling != Some(generation) {
                continue;
            }
            self.effect_shaders.kinds[kind.index()].compiling = None;
            any = true;
            let status = match result {
                Ok(program) => {
                    self.renderer.effects.put_program(kind, Some(program));
                    ShaderStatus::Ok
                }
                Err(e) => ShaderStatus::Error(format!("the GPU refused the shader: {e}")),
            };
            self.effect_status(kind, status);
        }
        if any {
            self.effect_setup(&self.clients.motion.clone());
        }
        self.effects_mark_ready();
    }

    /// Records `kind`'s status: said once in the log when it changes, and
    /// written to the status file.
    fn effect_status(&mut self, kind: EffectKind, status: ShaderStatus) {
        let state = &mut self.effect_shaders.kinds[kind.index()];
        if state.status == status {
            return;
        }
        let what = match &state.origin {
            Origin::Plan(_) => "the look's effect",
            _ => "[motion.shaders]",
        };
        match &status {
            ShaderStatus::Error(message) => {
                self.effect_shaders.errors_reported += 1;
                tracing::error!(
                    "{what} {}: {message}; the built-in animation is used",
                    kind.name()
                )
            }
            ShaderStatus::Ok => tracing::info!("{what} {}: shader in use", kind.name()),
            ShaderStatus::None | ShaderStatus::Compiling => {}
        }
        state.status = status;
        self.effect_shaders.write_status();
    }

    /// Whether `kind`'s effect is drawn now: motion on (`[motion] enabled`,
    /// no `reduced_motion`; the post-process is drawn without motion too,
    /// its time stopped), a shader configured, read again if its file
    /// changed, its pipeline made, not over its budget.
    pub(crate) fn effect_ready(&mut self, kind: EffectKind) -> bool {
        self.effects_poll_compiled();
        let motion = self
            .clients
            .motion
            .resolve(&self.clients.appearance)
            .enabled;
        if (!motion && kind != EffectKind::Post)
            || self.effect_shaders.kinds[kind.index()].origin == Origin::None
            || self.effect_shaders.kinds[kind.index()].over_budget
        {
            return false;
        }
        self.effect_reload(kind, false);
        if self.renderer.effects.rejected[kind.index()]
            && self.effect_shaders.status(kind) == &ShaderStatus::Ok
        {
            self.effect_status(
                kind,
                ShaderStatus::Error(
                    "the GPU rejected a frame drawn with this shader; it is used again once it changes"
                        .to_owned(),
                ),
            );
        }
        self.renderer.effects.has(kind)
    }

    /// The scene's record of which hooks draw now, and the window
    /// manager's (`effect_hooks`) when it changed.
    pub(crate) fn effects_mark_ready(&mut self) {
        let motion = self
            .clients
            .motion
            .resolve(&self.clients.appearance)
            .enabled;
        let mut mask = 0u32;
        for kind in EffectKind::HOOKS {
            let state = &self.effect_shaders.kinds[kind.index()];
            let ready = (motion || kind == EffectKind::Post)
                && state.origin != Origin::None
                && !state.over_budget
                && self.renderer.effects.has(kind);
            self.scene.effects.ready[kind.index()] = ready;
            if ready && let Some(h) = kind.hook() {
                mask |= h.bit();
            }
        }
        // Reduced motion stops the post-process's time.
        self.scene.effects.setup.post_animated &= motion;
        if self.effect_shaders.hooks_told != Some(mask) {
            self.effect_shaders.hooks_told = Some(mask);
            self.wm_effect_hooks_changed(mask);
        }
    }

    /// `kind`'s effect went over its time budget: limen's own for the rest
    /// of the session, said once.
    pub(crate) fn effect_over_budget(&mut self, kind: EffectKind, message: &str) {
        let state = &mut self.effect_shaders.kinds[kind.index()];
        if state.over_budget {
            return;
        }
        state.over_budget = true;
        self.renderer.effects.put_program(kind, None);
        self.effect_status(kind, ShaderStatus::Error(message.to_owned()));
        self.effects_mark_ready();
        // A frame without it (in full: the last one drew it).
        self.mark_changed();
    }

    /// Windows drawn for the first time (since they mapped) start opening;
    /// windows restored and shown again start their restore; the lock's
    /// entrance starts with its first frame. Called by every output's
    /// frame before motion advances.
    pub(crate) fn start_open_effects(&mut self, now: Duration) {
        self.effects_poll_compiled();
        self.scene.pointer_hint = Some(self.input.pointer);
        if self.scene.lock.is_locked() {
            if !self.scene.effects.lock_entered && self.effect_ready(EffectKind::Lock) {
                let timing = self.effect_shaders.timings[EffectKind::Lock.index()];
                self.scene.start_lock_entry(now, timing);
            }
            return;
        }
        let restored: Vec<NodeId> = self
            .scene
            .toplevels()
            .filter(|n| n.is_visible() && n.restoring.is_some())
            .map(|n| n.id)
            .collect();
        for id in restored {
            let Some(node) = self.scene.node_mut(id) else {
                continue;
            };
            let until = node.restoring.take();
            let bit = limen_protocols::effects::Hook::Restore.bit();
            if until.is_some_and(|u| now <= u)
                && node.effect_hooks & bit != 0
                && self.effect_ready(EffectKind::Restore)
            {
                let timing = self.effect_shaders.timings[EffectKind::Restore.index()];
                let origin = self.minimize_target(id);
                self.scene
                    .start_live(id, EffectKind::Restore, now, timing, origin);
            }
        }
        let new: Vec<NodeId> = self
            .scene
            .toplevels()
            .filter(|n| n.is_visible() && !n.opened)
            .map(|n| n.id)
            .collect();
        if new.is_empty() {
            return;
        }
        for id in &new {
            if let Some(node) = self.scene.node_mut(*id) {
                node.opened = true;
            }
        }
        if !self.effect_ready(EffectKind::Open) {
            return;
        }
        let timing = self.effect_shaders.timings[EffectKind::Open.index()];
        let bit = limen_protocols::effects::Hook::Open.bit();
        for id in new {
            if self
                .scene
                .node(id)
                .is_some_and(|n| n.effect_hooks & bit != 0)
            {
                self.scene.start_open(id, now, timing);
            }
        }
    }

    /// Where window `id` goes when minimised (a taskbar's rectangle for it,
    /// its middle), if a taskbar said.
    fn minimize_target(&self, id: NodeId) -> Option<[f64; 2]> {
        self.scene
            .effects
            .setup
            .targets
            .iter()
            .find(|(n, _)| *n == id)
            .map(|(_, r)| [r[0] + r[2] / 2.0, r[1] + r[3] / 2.0])
    }

    /// Window `id` goes (destroyed, its surface destroyed, or unmapped): if
    /// it was shown, it closes through the close shader. Once per showing.
    pub(crate) fn start_close_effect(&mut self, id: NodeId) {
        let Some(node) = self.scene.node_mut(id) else {
            return;
        };
        if !std::mem::replace(&mut node.opened, false) {
            return;
        }
        let bit = limen_protocols::effects::Hook::Close.bit();
        if !node.is_visible()
            || node.effect_hooks & bit == 0
            || !self.effect_ready(EffectKind::Close)
        {
            self.scene.effects.forget(id);
            return;
        }
        let now = self.backend.now();
        let timing = self.effect_shaders.timings[EffectKind::Close.index()];
        let device = self.renderer.gpu.id;
        if self.scene.start_close(id, now, timing, device) {
            self.mark_changed();
        } else {
            tracing::debug!(?id, "a closing window left nothing to animate");
        }
    }

    /// The window manager says window `id` is about to be hidden (minimised,
    /// sent to another workspace) or shown (restored):
    /// `limen_window_v1.effect_transition`.
    pub(crate) fn effect_transition(&mut self, id: NodeId, kind: EffectKind, direction: [f32; 2]) {
        let Some(node) = self.scene.node(id) else {
            return;
        };
        let Some(hook) = kind.hook() else {
            return;
        };
        if node.effect_hooks & hook.bit() == 0 || self.scene.lock.is_locked() {
            return;
        }
        let now = self.backend.now();
        match kind {
            EffectKind::Restore => {
                if let Some(node) = self.scene.node_mut(id) {
                    node.restoring = Some(now + Duration::from_secs(1));
                }
            }
            EffectKind::Minimize | EffectKind::ToWorkspace => {
                if !node.is_visible() || !self.effect_ready(kind) {
                    return;
                }
                let timing = self.effect_shaders.timings[kind.index()];
                let device = self.renderer.gpu.id;
                let origin = if kind == EffectKind::Minimize {
                    self.minimize_target(id)
                } else {
                    None
                };
                if self
                    .scene
                    .start_leave(id, kind, now, timing, device, origin, direction)
                {
                    self.mark_changed();
                }
            }
            _ => {}
        }
    }

    /// The window manager asks the switch of workspace on `output` to be
    /// drawn by the workspace effect (`switch_effect`).
    pub(crate) fn effect_switch(&mut self, output: &smithay::output::Output, direction: [f32; 2]) {
        if !self.effect_ready(EffectKind::Switch) {
            return;
        }
        let area = crate::output::logical_area(output);
        let rect = [
            f64::from(area.loc.x),
            f64::from(area.loc.y),
            f64::from(area.size.w),
            f64::from(area.size.h),
        ];
        let now = self.backend.now();
        let timing = self.effect_shaders.timings[EffectKind::Switch.index()];
        let device = self.renderer.gpu.id;
        self.scene
            .start_switch(rect, direction, now, timing, device);
        self.mark_changed();
    }

    /// The keyboard went to window `id` (or none): `anim.focused`, and the
    /// focus hook's highlight on a window that takes it.
    pub(crate) fn effect_focus(&mut self, id: Option<NodeId>) {
        if self.scene.keyboard_window == id {
            return;
        }
        self.scene.keyboard_window = id;
        let Some(id) = id else {
            return;
        };
        let bit = limen_protocols::effects::Hook::Focus.bit();
        if self
            .scene
            .node(id)
            .is_none_or(|n| n.effect_hooks & bit == 0 || !n.is_visible())
            || self.scene.lock.is_locked()
            || !self.effect_ready(EffectKind::Focus)
        {
            return;
        }
        let now = self.backend.now();
        let timing = self.effect_shaders.timings[EffectKind::Focus.index()];
        self.scene
            .start_live(id, EffectKind::Focus, now, timing, None);
        self.mark_changed();
    }

    /// Before a commit of a window's surface applies: a null buffer closes
    /// it; a buffer of another size keeps its picture for the resize.
    pub(crate) fn effects_pre_commit(&mut self, surface: &WlSurface) {
        let Some(id) = self.scene.node_for_surface(surface) else {
            return;
        };
        let (removed, new_buffer) = with_states(surface, |states| {
            let mut attributes = states.cached_state.get::<SurfaceAttributes>();
            let pending = attributes.pending();
            (
                matches!(pending.buffer, Some(BufferAssignment::Removed)),
                matches!(pending.buffer, Some(BufferAssignment::NewBuffer(_))),
            )
        });
        if removed {
            self.start_close_effect(id);
            return;
        }
        if !new_buffer {
            return;
        }
        let Some(size) = crate::protocol::wm::pending_content_size(surface) else {
            return;
        };
        let Some(node) = self.scene.node(id) else {
            return;
        };
        let bit = limen_protocols::effects::Hook::Resize.bit();
        // Not while the pointer resizes it: every commit would start one.
        if !node.opened
            || !node.is_visible()
            || node.committed_size() == size
            || node.effect_hooks & bit == 0
            || self.input.pointer_op.is_some()
            || self.scene.lock.is_locked()
            || !self.effect_ready(EffectKind::Resize)
        {
            return;
        }
        self.scene.take_resize_snapshot(id, self.renderer.gpu.id);
    }

    /// After a device loss: the pipelines on the new device, from the
    /// sources the old one had; snapshots of the old device go.
    pub(crate) fn effects_device_replaced(
        &mut self,
        sources: [Option<Arc<str>>; EffectKind::COUNT],
    ) {
        self.scene.effects.finish();
        for kind in EffectKind::HOOKS {
            // One being made on the lost device is made again on the new one.
            if self.effect_shaders.kinds[kind.index()]
                .compiling
                .take()
                .is_some()
            {
                self.effect_reload(kind, true);
                continue;
            }
            let grid = self.scene.effects.setup.grids[kind.index()].is_some();
            if let Err(e) = self.renderer.effects.set_program_grid(
                &self.renderer.gpu,
                kind,
                sources[kind.index()].clone(),
                grid,
            ) {
                self.effect_status(
                    kind,
                    ShaderStatus::Error(format!("the GPU refused the shader: {e}")),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_and_inline_shaders_are_checked_with_their_name() {
        let dir = std::env::temp_dir().join(format!("limen-effects-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("bad.wgsl"),
            "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return oops;\n}\n",
        )
        .unwrap();
        let (file, result) = load(EffectKind::Open, "bad.wgsl", &dir);
        assert_eq!(file, Some(dir.join("bad.wgsl")));
        let e = result.unwrap_err();
        assert!(
            e.starts_with(&format!("{}:2:", dir.join("bad.wgsl").display())),
            "{e}"
        );
        let (_, result) = load(EffectKind::Open, "missing.wgsl", &dir);
        assert!(result.unwrap_err().contains("missing.wgsl"));
        let (file, result) = load(
            EffectKind::Close,
            "fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> { return window_picture(coords); }",
            &dir,
        );
        let planned = fx::Planned {
            shader: PathBuf::from("builtin:glide"),
            ..Default::default()
        };
        assert!(load_planned(EffectKind::Switch, &planned).1.is_ok());
        assert!(
            load_planned(EffectKind::Open, &planned)
                .1
                .unwrap_err()
                .contains("no built-in")
        );
        assert_eq!(file, None);
        assert!(result.is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_status_is_one_line_per_kind() {
        let mut shaders = EffectShaders::default();
        shaders.kinds[0].status = ShaderStatus::Ok;
        shaders.kinds[1].status = ShaderStatus::Error("a.wgsl:3:1: no\nway".into());
        assert!(
            shaders.status_text().starts_with(
                "open ok\nclose error a.wgsl:3:1: no way\nresize none\nminimize none\n"
            ),
            "{}",
            shaders.status_text()
        );
        assert_eq!(shaders.status_text().lines().count(), EffectKind::COUNT);
    }
}
