//! Effects on windows of any client (`limen_window_effects_v1`), and window
//! shaders (`limen_window_shader_v1`), behind the capability
//! `window_effects` (`docs/window-effects.md`).
//!
//! Only the window manager has these objects, so only the person's rules
//! decide effects: no client can ask for any on its own windows.
//!
//! Each request of an effects object changes the object's pending values
//! and queues them whole into the update's transaction
//! (`Op::WindowFx`), so they apply together with the rest of the update at
//! `update_finish`. A window shader is checked and made into a pipeline at
//! once (`create_window_shader` answers `ready` or `failed` before
//! returning); one switched off later (the GPU time watchdog, the GPU
//! refusing it) gets `failed`, every window using it is drawn without it,
//! and it is not tried again.

use std::{collections::HashMap, sync::Mutex};

use limen_protocols::window_management::server::{
    limen_window_effects_v1::{self, LimenWindowEffectsV1},
    limen_window_shader_v1::{self, LimenWindowShaderV1},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, Resource, backend::ClientId,
};

use crate::{
    Limen,
    scene::{
        NodeId,
        fx::{
            BlurFx, ColorFx, DimFx, MAX_BLUR, MAX_FACTOR, MAX_RADIUS, MAX_SHADOW, ShadowFx,
            WindowFx,
        },
        transaction::Op,
    },
};

/// User data of an effects object.
#[derive(Debug)]
pub struct EffectsData {
    pub session: u64,
    pub window: NodeId,
    /// What its requests set so far.
    pending: Mutex<WindowFx>,
}

impl EffectsData {
    pub fn new(session: u64, window: NodeId) -> Self {
        Self {
            session,
            window,
            pending: Mutex::new(WindowFx::default()),
        }
    }
}

/// User data of a window shader.
#[derive(Debug)]
pub struct WindowShaderData {
    pub id: u64,
}

/// A window shader that was made.
#[derive(Debug)]
pub struct WindowShaderRecord {
    pub resource: LimenWindowShaderV1,
    pub animated: bool,
    /// `failed` was sent after `ready` (switched off).
    pub off: bool,
}

/// The window shaders, by id.
#[derive(Debug, Default)]
pub struct WindowShaders {
    next: u64,
    pub records: HashMap<u64, WindowShaderRecord>,
    /// Outputs whose last drawn frame showed an animated window shader.
    pub animated_on: std::collections::HashSet<String>,
}

impl WindowShaders {
    /// Whether an animated window shader is on an output: the clock's
    /// steps make frames.
    pub fn animated_shown(&self) -> bool {
        !self.animated_on.is_empty()
    }
}

/// An `0xAARRGGBB` value as sRGB-encoded rgb and straight alpha, 0 to 1.
pub fn argb(value: u32) -> [f64; 4] {
    let c = |shift: u32| f64::from((value >> shift) & 0xff) / 255.0;
    [c(16), c(8), c(0), c(24)]
}

fn finite(v: f64) -> f64 {
    if v.is_finite() { v } else { 0.0 }
}

impl Limen {
    /// `limen_window_v1.get_effects`: false if the window has an effects
    /// object already.
    pub(crate) fn wm_get_effects(&mut self, session: u64, window: NodeId) -> bool {
        let Some(w) = self
            .wm
            .current_mut(session)
            .and_then(|s| s.window_mut(window))
        else {
            return false;
        };
        if w.effects {
            return false;
        }
        w.effects = true;
        true
    }

    /// `limen_window_manager_v1.create_window_shader`: checks and compiles
    /// the source and answers before returning.
    pub(crate) fn create_window_shader(
        &mut self,
        resource: LimenWindowShaderV1,
        id: u64,
        source: std::os::fd::OwnedFd,
        size: u32,
        animated: bool,
    ) {
        let made = crate::protocol::materials::read_source(source, size)
            .and_then(|text| crate::render::effects::shader::wrap_window(&text))
            .and_then(|module| {
                self.renderer
                    .effects
                    .set_window_program(&self.renderer.gpu, id, std::sync::Arc::from(module))
                    .map_err(|e| format!("the GPU refused it: {e}"))
            });
        match made {
            Ok(()) => {
                resource.ready();
                if animated {
                    self.scene.window_shader_time.insert(id, self.backend.now());
                }
                self.window_shaders.records.insert(
                    id,
                    WindowShaderRecord {
                        resource,
                        animated,
                        off: false,
                    },
                );
            }
            Err(message) => {
                tracing::warn!("a window shader was refused: {message}");
                self.effect_shaders.set_window_error(Some(message.clone()));
                resource.failed(message);
            }
        }
    }

    /// A new id for a window shader.
    pub(crate) fn next_window_shader_id(&mut self) -> u64 {
        self.window_shaders.next += 1;
        self.window_shaders.next
    }

    /// Window shader `id` is switched off: drawn no more, `failed` to the
    /// window manager, logged once, said in the status file; the windows
    /// using it are drawn without it.
    pub(crate) fn switch_off_window_shader(&mut self, id: u64, why: &str) {
        self.switch_off_window_shader_as(id, why, false);
    }

    /// [`Self::switch_off_window_shader`], `slow`: by the watchdog's time
    /// budget, logged as a warning (a software renderer under load meets it
    /// with any shader).
    fn switch_off_window_shader_as(&mut self, id: u64, why: &str, slow: bool) {
        self.renderer.effects.remove_window_program(id);
        self.scene.window_shader_time.remove(&id);
        let Some(record) = self.window_shaders.records.get_mut(&id) else {
            return;
        };
        if record.off {
            return;
        }
        record.off = true;
        if slow {
            tracing::warn!("a window shader was switched off: {why}");
        } else {
            tracing::error!("a window shader was switched off: {why}");
        }
        record.resource.failed(why.to_owned());
        self.effect_shaders.set_window_error(Some(why.to_owned()));
        for node in self.scene.toplevels_mut() {
            if node.fx.shader == Some(id) {
                node.fx.shader = None;
            }
        }
        self.mark_changed();
    }

    /// After an output's frame: window shaders the GPU rejected and those
    /// the watchdog found too slow are switched off. Returns whether the
    /// output shows an animated window shader (frames keep coming): what
    /// its last drawn frame showed.
    pub(crate) fn window_shaders_frame_done(
        &mut self,
        output: &str,
        rendered: bool,
        slow: &[u64],
    ) -> bool {
        for id in std::mem::take(&mut self.renderer.effects.window_refused) {
            self.switch_off_window_shader(
                id,
                "the GPU rejected a frame drawn with it; switched off",
            );
        }
        let budget = self.renderer.material.watch.budget;
        for id in slow {
            self.switch_off_window_shader_as(
                *id,
                &format!(
                    "frames drawing it took more than {:.1} ms of the GPU, {} times in its last {} frames; switched off",
                    budget.as_secs_f64() * 1000.0,
                    crate::render::passes::material::WATCH_STRIKES,
                    crate::render::passes::material::WATCH_WINDOW,
                ),
                true,
            );
        }
        let drawn = self.renderer.effects.take_window_drawn();
        let outputs: Vec<String> = self.scene.outputs().iter().map(|o| o.name()).collect();
        self.window_shaders
            .animated_on
            .retain(|name| outputs.iter().any(|o| o == name));
        if rendered {
            let animated = !self.clients.appearance.reduced_motion
                && drawn.iter().any(|id| {
                    self.window_shaders
                        .records
                        .get(id)
                        .is_some_and(|r| r.animated && !r.off)
                });
            if animated {
                self.window_shaders.animated_on.insert(output.to_owned());
            } else {
                self.window_shaders.animated_on.remove(output);
            }
        }
        self.window_shaders.animated_on.contains(output)
    }

    /// A new device: the window shaders' pipelines are made again; one the
    /// new device refuses is switched off.
    pub(crate) fn window_shaders_device_replaced(
        &mut self,
        sources: Vec<(u64, std::sync::Arc<str>)>,
    ) {
        for (id, source) in sources {
            if let Err(e) = self
                .renderer
                .effects
                .set_window_program(&self.renderer.gpu, id, source)
            {
                self.switch_off_window_shader(id, &format!("the new GPU device refused it: {e}"));
            }
        }
    }
}

impl Dispatch<LimenWindowEffectsV1, EffectsData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &LimenWindowEffectsV1,
        request: limen_window_effects_v1::Request,
        data: &EffectsData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_window_effects_v1::{Error, Request};
        let (session, window) = (data.session, data.window);
        if matches!(request, Request::Destroy) {
            if session == 0 || !state.wm_window_live(session, window) {
                return;
            }
            if let Some(w) = state
                .wm
                .current_mut(session)
                .and_then(|s| s.window_mut(window))
            {
                w.effects = false;
            }
            let in_update = state
                .wm
                .current(session)
                .is_some_and(|s| s.update.is_some());
            if in_update {
                state.wm_push(session, Op::WindowFx(window, Box::default()));
            } else if let Some(node) = state.scene.node_mut(window) {
                node.fx = WindowFx::default();
                state.mark_changed();
            }
            return;
        }
        if session == 0 || !state.wm_window_live(session, window) {
            return;
        }
        if !state.wm_check_update(session) {
            return;
        }
        let bad = |what: &str| {
            resource.post_error(Error::InvalidValue, what.to_owned());
        };
        let mut fx = *data.pending.lock().unwrap();
        match request {
            Request::SetCornerRadius {
                top_left,
                top_right,
                bottom_right,
                bottom_left,
            } => {
                let radii = [top_left, top_right, bottom_right, bottom_left].map(finite);
                if radii.iter().any(|r| *r < 0.0) {
                    return bad("a negative corner radius");
                }
                fx.radii = radii.map(|r| r.min(MAX_RADIUS));
            }
            Request::SetShapeOutset {
                left,
                top,
                right,
                bottom,
            } => {
                let outset = [left, top, right, bottom].map(finite);
                if outset.iter().any(|r| *r < 0.0) {
                    return bad("a negative outset");
                }
                fx.outset = outset.map(|o| o.min(MAX_SHADOW));
            }
            Request::SetShadow {
                color,
                radius,
                dx,
                dy,
                spread,
            } => {
                let (radius, spread) = (finite(radius), finite(spread));
                if radius < 0.0 || spread < 0.0 {
                    return bad("a negative shadow radius or spread");
                }
                let shadow = ShadowFx {
                    color: argb(color),
                    radius: radius.min(MAX_SHADOW),
                    offset: [
                        finite(dx).clamp(-MAX_SHADOW, MAX_SHADOW),
                        finite(dy).clamp(-MAX_SHADOW, MAX_SHADOW),
                    ],
                    spread: spread.min(MAX_SHADOW),
                };
                fx.shadow = (shadow.color[3] > 0.0 && (shadow.radius > 0.0 || shadow.spread > 0.0))
                    .then_some(shadow);
            }
            Request::SetBlur {
                sigma,
                tint,
                saturation,
            } => {
                let (sigma, saturation) = (finite(sigma), finite(saturation));
                if sigma < 0.0 || saturation < 0.0 {
                    return bad("a negative sigma or saturation");
                }
                let tint = argb(tint);
                fx.blur = (sigma > 0.0).then_some(BlurFx {
                    sigma: sigma.min(MAX_BLUR),
                    tint: [tint[0], tint[1], tint[2], tint[3]],
                    saturation: saturation.min(MAX_FACTOR),
                });
            }
            Request::SetDim { amount, color } => {
                let amount = finite(amount);
                if !(0.0..=1.0).contains(&amount) {
                    return bad("a dim amount outside 0 to 1");
                }
                let c = argb(color);
                fx.dim = (amount > 0.0).then_some(DimFx {
                    amount,
                    color: [c[0], c[1], c[2]],
                });
            }
            Request::SetColor {
                saturation,
                brightness,
                tint,
            } => {
                let (saturation, brightness) = (finite(saturation), finite(brightness));
                if saturation < 0.0 || brightness < 0.0 {
                    return bad("a negative saturation or brightness");
                }
                let color = ColorFx {
                    saturation: saturation.min(MAX_FACTOR),
                    brightness: brightness.min(MAX_FACTOR),
                    tint: argb(tint),
                };
                let neutral = (color.saturation - 1.0).abs() < 1e-6
                    && (color.brightness - 1.0).abs() < 1e-6
                    && color.tint[3] <= 0.0;
                fx.color = (!neutral).then_some(color);
            }
            Request::SetShader { shader } => {
                fx.shader = shader
                    .as_ref()
                    .and_then(|s| s.data::<WindowShaderData>())
                    .map(|d| d.id)
                    .filter(|id| state.window_shaders.records.get(id).is_some_and(|r| !r.off));
            }
            Request::Destroy => unreachable!(),
            _ => return,
        }
        *data.pending.lock().unwrap() = fx;
        state.wm_push(session, Op::WindowFx(window, Box::new(fx)));
    }
}

impl Dispatch<LimenWindowShaderV1, WindowShaderData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &LimenWindowShaderV1,
        request: limen_window_shader_v1::Request,
        data: &WindowShaderData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        if matches!(request, limen_window_shader_v1::Request::Destroy) {
            state.forget_window_shader(data.id);
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenWindowShaderV1,
        data: &WindowShaderData,
    ) {
        state.forget_window_shader(data.id);
    }
}

impl Limen {
    /// A window shader's object went: the windows using it are drawn
    /// without it.
    fn forget_window_shader(&mut self, id: u64) {
        if self.window_shaders.records.remove(&id).is_none() {
            return;
        }
        self.renderer.effects.remove_window_program(id);
        self.scene.window_shader_time.remove(&id);
        let mut changed = false;
        for node in self.scene.toplevels_mut() {
            if node.fx.shader == Some(id) {
                node.fx.shader = None;
                changed = true;
            }
        }
        if changed {
            self.mark_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_are_argb() {
        assert_eq!(argb(0x80ff0000), [1.0, 0.0, 0.0, 128.0 / 255.0]);
        assert_eq!(argb(0xff00ff00), [0.0, 1.0, 0.0, 1.0]);
    }
}
