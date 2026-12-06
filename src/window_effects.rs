//! Window animations drawn through the user's shaders, on limen's side
//! (`docs/animation-shaders.md`): the shaders of `[motion.shaders]` (read,
//! checked, made into pipelines, read again when their file changed),
//! whether an animation starts, and what is said when a shader is broken.
//!
//! A shader that cannot be used never breaks a frame: that animation is
//! limen's own (none for open and close, the stretched new picture for a
//! resize), one error goes to the log per change of the shader, and the
//! status file (`<socket>.shaders`, next to the lock state file) says it
//! for the settings window.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime},
};

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::compositor::{BufferAssignment, SurfaceAttributes, with_states},
};
use victi_config::{MotionConfig, ShaderSource, ShadersConfig};

use crate::{
    Limen,
    motion::{CubicBezier, Spring},
    render::effects::{EffectKind, shader},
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
    Ok,
    /// Not usable: the message (file, line and column where there are
    /// some). The built-in animation is used.
    Error(String),
}

#[derive(Debug, Default)]
struct KindState {
    /// What `[motion.shaders]` says for it.
    value: Option<String>,
    /// The file it names, and its modification time and size when read.
    file: Option<PathBuf>,
    stamp: Option<(Option<SystemTime>, u64)>,
    status: ShaderStatus,
}

/// The animation shaders as configured.
#[derive(Debug)]
pub struct EffectShaders {
    kinds: [KindState; 3],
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
}

impl Default for EffectShaders {
    fn default() -> Self {
        let defaults = ShadersConfig::default();
        let motion = MotionConfig::default();
        Self {
            kinds: Default::default(),
            open: timing(defaults.open_duration, defaults.open_curve, &motion),
            close: timing(defaults.close_duration, defaults.close_curve, &motion),
            status_path: None,
            errors_reported: 0,
            material: None,
            window: None,
        }
    }
}

impl EffectShaders {
    pub fn status(&self, kind: EffectKind) -> &ShaderStatus {
        &self.kinds[kind.index()].status
    }

    /// The status file's text: one line per kind, `KIND ok`, `KIND none`
    /// or `KIND error MESSAGE` (the message on one line).
    pub fn status_text(&self) -> String {
        let mut out = String::new();
        for kind in EffectKind::ALL {
            let line = match self.status(kind) {
                ShaderStatus::None => "none".to_owned(),
                ShaderStatus::Ok => "ok".to_owned(),
                ShaderStatus::Error(m) => format!("error {}", m.replace(['\n', '\r'], " ")),
            };
            out.push_str(&format!("{} {line}\n", kind.name()));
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

/// The modification time and size of `path`.
fn stamp(path: &Path) -> Option<(Option<SystemTime>, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok(), meta.len()))
}

/// Reads and checks the shader `value` names for `kind`: the module to
/// compile, or what is wrong.
fn load(kind: EffectKind, value: &str, dir: &Path) -> (Option<PathBuf>, Result<String, String>) {
    match ShadersConfig::source(value, dir) {
        ShaderSource::Inline(source) => (
            None,
            shader::wrap(kind, &source).map_err(|e| format!("limen.toml (inline): {e}")),
        ),
        ShaderSource::File(path) => {
            let shown = path.display().to_string();
            let read = match std::fs::metadata(&path) {
                Ok(meta) if meta.len() > shader::MAX_SOURCE as u64 => Err(format!(
                    "{shown}: {} bytes; at most {}",
                    meta.len(),
                    shader::MAX_SOURCE
                )),
                _ => std::fs::read_to_string(&path).map_err(|e| format!("{shown}: {e}")),
            };
            let result = read.and_then(|source| {
                shader::wrap(kind, &source).map_err(|e| {
                    if e.starts_with(|c: char| c.is_ascii_digit()) {
                        format!("{shown}:{e}")
                    } else {
                        format!("{shown}: {e}")
                    }
                })
            });
            (Some(path), result)
        }
    }
}

impl Limen {
    /// `[motion.shaders]` changed (at start, and with every change of
    /// `limen.toml`): every shader is read and checked again.
    pub fn apply_effect_config(&mut self, motion: &MotionConfig) {
        let shaders = &motion.shaders;
        self.effect_shaders.open = timing(shaders.open_duration, shaders.open_curve, motion);
        self.effect_shaders.close = timing(shaders.close_duration, shaders.close_curve, motion);
        for kind in EffectKind::ALL {
            let value = match kind {
                EffectKind::Open => &shaders.open,
                EffectKind::Close => &shaders.close,
                EffectKind::Resize => &shaders.resize,
                EffectKind::Window => continue,
            };
            let state = &mut self.effect_shaders.kinds[kind.index()];
            state.value = value.clone();
            state.stamp = None;
            self.effect_reload(kind, true);
        }
        self.effect_shaders.write_status();
    }

    /// Reads `kind`'s shader again if `force`, or if its file changed since
    /// it was read; makes its pipeline. Reports a change of its status.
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
        let (file, result) = match &state.value {
            None => (None, Ok(None)),
            Some(value) => {
                let (file, result) = load(kind, value, &dir);
                (file, result.map(|m| Some(Arc::<str>::from(m))))
            }
        };
        let stamp = file.as_deref().and_then(stamp);
        let status = match result {
            Ok(module) => {
                let configured = module.is_some();
                match self
                    .renderer
                    .effects
                    .set_program(&self.renderer.gpu, kind, module)
                {
                    Ok(()) if configured => ShaderStatus::Ok,
                    Ok(()) => ShaderStatus::None,
                    Err(e) => ShaderStatus::Error(format!("the GPU refused the shader: {e}")),
                }
            }
            Err(message) => {
                let _ = self
                    .renderer
                    .effects
                    .set_program(&self.renderer.gpu, kind, None);
                ShaderStatus::Error(message)
            }
        };
        let state = &mut self.effect_shaders.kinds[kind.index()];
        state.file = file;
        state.stamp = stamp;
        self.effect_status(kind, status);
    }

    /// Records `kind`'s status: said once in the log when it changes, and
    /// written to the status file.
    fn effect_status(&mut self, kind: EffectKind, status: ShaderStatus) {
        let state = &mut self.effect_shaders.kinds[kind.index()];
        if state.status == status {
            return;
        }
        match &status {
            ShaderStatus::Error(message) => {
                self.effect_shaders.errors_reported += 1;
                tracing::error!(
                    "[motion.shaders] {}: {message}; the built-in animation is used",
                    kind.name()
                )
            }
            ShaderStatus::Ok => tracing::info!("[motion.shaders] {}: shader in use", kind.name()),
            ShaderStatus::None => {}
        }
        state.status = status;
        self.effect_shaders.write_status();
    }

    /// Whether an animation of `kind` drawn through its shader starts now:
    /// motion on (`[motion] enabled`, no `reduced_motion`), a shader
    /// configured, read again if its file changed, and usable.
    pub(crate) fn effect_ready(&mut self, kind: EffectKind) -> bool {
        if !self
            .clients
            .motion
            .resolve(&self.clients.appearance)
            .enabled
            || self.effect_shaders.kinds[kind.index()].value.is_none()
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

    /// Windows drawn for the first time (since they mapped) start opening.
    /// Called by every output's frame before motion advances.
    pub(crate) fn start_open_effects(&mut self, now: Duration) {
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
        if self.scene.lock.is_locked() || !self.effect_ready(EffectKind::Open) {
            return;
        }
        let timing = self.effect_shaders.open;
        for id in new {
            self.scene.start_open(id, now, timing);
        }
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
        if !node.is_visible() || !self.effect_ready(EffectKind::Close) {
            self.scene.effects.forget(id);
            return;
        }
        let now = self.backend.now();
        let timing = self.effect_shaders.close;
        let device = self.renderer.gpu.id;
        if self.scene.start_close(id, now, timing, device) {
            self.mark_changed();
        } else {
            tracing::debug!(?id, "a closing window left nothing to animate");
        }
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
        // Not while the pointer resizes it: every commit would start one.
        if !node.opened
            || !node.is_visible()
            || node.committed_size() == size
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
    pub(crate) fn effects_device_replaced(&mut self, sources: [Option<Arc<str>>; 3]) {
        self.scene.effects.finish();
        for kind in EffectKind::ALL {
            if let Err(e) = self.renderer.effects.set_program(
                &self.renderer.gpu,
                kind,
                sources[kind.index()].clone(),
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
        assert_eq!(file, None);
        assert!(result.is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_status_is_one_line_per_kind() {
        let mut shaders = EffectShaders::default();
        shaders.kinds[0].status = ShaderStatus::Ok;
        shaders.kinds[1].status = ShaderStatus::Error("a.wgsl:3:1: no\nway".into());
        assert_eq!(
            shaders.status_text(),
            "open ok\nclose error a.wgsl:3:1: no way\nresize none\n"
        );
    }
}
