//! What each output is set to, and the layout, whatever changes them.
//!
//! An output's settings (mode, scale, transform, position, enabled, VRR)
//! come from, first to last:
//!
//! 1. `wlr-output-management` (a tool such as `wlr-randr`, `kanshi` or
//!    `wdisplays` changed it while limen runs): kept until `limen.toml`'s
//!    `[[output]]` entries change;
//! 2. the command line: a headless spec's scale, transform and position,
//!    `--scale` (every headless output), `--drm-mode` (the driven
//!    connectors);
//! 3. `limen.toml`: the first `[[output]]` whose name, make, model and
//!    serial match;
//! 4. the defaults: the preferred mode, scale 1, upright, placed after the
//!    others, enabled, no VRR.
//!
//! [`Limen::outputs_changed`] applies them to every output the backend has
//! and lays the outputs out again (`layout::arrange`): a backend calls it
//! when outputs come or go (hotplug, a new mode), the settings code when
//! `limen.toml` changes, the output-management protocol when a client
//! applies a configuration. What then follows from an output joining,
//! leaving or changing is [`Limen::output_joined`], [`Limen::output_left`]
//! and the per-frame work that tells surfaces where they are
//! (`protocol::surface`).

use std::collections::HashMap;

use smithay::{
    output::Output,
    utils::{Point, Transform},
};
use victi_config::OutputConfig;

use super::layout::{self, LayoutItem};
use crate::{Limen, backend::ModeRequest};

/// A setting changed from outside limen's files (`wlr-output-management`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OutputOverride {
    pub enabled: Option<bool>,
    pub mode: Option<ModeRequest>,
    pub scale: Option<f64>,
    pub transform: Option<Transform>,
    pub position: Option<(i32, i32)>,
    pub vrr: Option<bool>,
}

/// Everything an output is set to.
#[derive(Debug, Clone, PartialEq)]
pub struct OutputSettings {
    pub enabled: bool,
    pub mode: ModeRequest,
    pub scale: f64,
    pub transform: Transform,
    pub position: Option<(i32, i32)>,
    pub vrr: bool,
}

/// The compositor's state of outputs beyond the scene's list.
#[derive(Debug, Default)]
pub struct OutputsState {
    /// The `[[output]]` entries of the last `limen.toml` applied.
    pub config: Vec<OutputConfig>,
    /// `wlr-output-management` changes, by output name.
    pub overrides: HashMap<String, OutputOverride>,
    /// The `[[output]]` entry marked `primary = true`, by index into
    /// `config` (`config::Extras`).
    pub primary_entry: Option<usize>,
    /// The generation of changes each output's last frame looked at, by
    /// output (see `Limen::frame_done`).
    pub(crate) evaluated: Vec<(Output, u64)>,
    /// Bumped whenever an output's settings or the layout change; the
    /// output-management protocol sends a new state for it.
    pub serial: u64,
    /// Each output of the layout as last laid out: area, scale and
    /// transform, to notice what a backend changed by itself (a nested
    /// window resized by its host, a new mode after hotplug).
    pub(crate) laid_out: Vec<(
        Output,
        smithay::utils::Rectangle<i32, smithay::utils::Logical>,
        f64,
        Transform,
    )>,
}

impl OutputsState {
    pub(crate) fn evaluated(&self, output: &Output) -> u64 {
        self.evaluated
            .iter()
            .find(|(o, _)| o == output)
            .map_or(0, |(_, g)| *g)
    }

    pub(crate) fn set_evaluated(&mut self, output: &Output, generation: u64) {
        match self.evaluated.iter_mut().find(|(o, _)| o == output) {
            Some(entry) => entry.1 = generation,
            None => self.evaluated.push((output.clone(), generation)),
        }
    }
}

/// The `[[output]]` entry for an output with this name and identity.
pub fn config_for<'a>(
    entries: &'a [OutputConfig],
    name: &str,
    identity: &[Option<String>; 3],
) -> Option<&'a OutputConfig> {
    let [make, model, serial] = identity;
    entries.iter().find(|o| {
        o.matches(
            name,
            make.as_deref().unwrap_or(""),
            model.as_deref().unwrap_or(""),
            serial.as_deref().unwrap_or(""),
        )
    })
}

/// The mode a `[[output]] mode` asks for.
pub fn mode_from_config(mode: &victi_config::OutputMode) -> ModeRequest {
    ModeRequest::Size {
        width: mode.width,
        height: mode.height,
        refresh_mhz: mode.refresh.map(|hz| (hz * 1000.0).round() as u32),
    }
}

impl Limen {
    /// What `output` is set to (see the module documentation).
    pub fn output_settings(&self, output: &Output) -> OutputSettings {
        let name = output.name();
        let identity = self.backend.output_identity(output);
        let config = config_for(&self.outputs.config, &name, &identity);
        let pins = self.backend.output_pins(output);
        let over = self
            .outputs
            .overrides
            .get(&name)
            .cloned()
            .unwrap_or_default();
        let scale_pinned = self.clients.config_pinned.scale;
        OutputSettings {
            // A laptop's panel with the lid closed while another monitor
            // is enabled is off whatever the settings say
            // (`output::power`).
            enabled: over
                .enabled
                .unwrap_or_else(|| config.is_none_or(|c| c.enabled))
                && !self.lid_disables(output),
            mode: over
                .mode
                .or(pins.mode)
                .or_else(|| config.and_then(|c| c.mode.as_ref()).map(mode_from_config))
                .unwrap_or(ModeRequest::Preferred),
            scale: over
                .scale
                .or(pins.scale)
                .or_else(|| {
                    // `--scale` without a backend pin (DRM, nested): every
                    // output.
                    scale_pinned.then_some(self.clients.default_scale)
                })
                .or_else(|| config.map(|c| c.scale))
                .map(super::snap_scale)
                .unwrap_or(1.0),
            transform: over
                .transform
                .or(pins.transform)
                .or_else(|| config.map(|c| super::transform_from_config(c.transform)))
                .unwrap_or(Transform::Normal),
            position: over
                .position
                .or(pins.position)
                .or_else(|| config.and_then(|c| c.position.map(|p| (p.x, p.y)))),
            vrr: over.vrr.unwrap_or_else(|| match config.map(|c| c.vrr) {
                Some(victi_config::Vrr::On) => true,
                Some(victi_config::Vrr::Fullscreen) => self.shows_fullscreen(output),
                _ => false,
            }),
        }
    }

    /// Whether `output` shows a full-screen window: a visible toplevel in
    /// the `fullscreen` state (as its client last committed it) that is
    /// mostly on this output. What `[[output]] vrr = "fullscreen"` turns
    /// variable refresh on for: a game or a video, not the desktop, whose
    /// refreshes at every pointer move and frame rate changes make some
    /// panels flicker (on-demand VRR; niri does it per window rule).
    pub fn shows_fullscreen(&self, output: &Output) -> bool {
        use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
        self.scene.toplevels().any(|n| {
            n.is_visible()
                && n.window
                    .toplevel()
                    .is_some_and(|t| t.current_state().states.contains(State::Fullscreen))
                && self
                    .scene
                    .output_for_rect(crate::state::node_rect(&self.scene, n))
                    == Some(output)
        })
    }

    /// Before a frame of `output`: with `vrr = "fullscreen"` (and no tool's
    /// override) variable refresh follows whether a full-screen window is
    /// on it ([`Self::shows_fullscreen`]); a no-op where nothing changes.
    pub(crate) fn vrr_follow_fullscreen(&mut self, output: &Output) {
        let name = output.name();
        if self
            .outputs
            .overrides
            .get(&name)
            .is_some_and(|o| o.vrr.is_some())
        {
            return;
        }
        let identity = self.backend.output_identity(output);
        let fullscreen_mode = config_for(&self.outputs.config, &name, &identity)
            .is_some_and(|c| c.vrr == victi_config::Vrr::Fullscreen);
        if fullscreen_mode {
            let on = self.shows_fullscreen(output);
            self.backend.set_output_vrr(output, on);
        }
    }

    /// Whether `output`'s settings enable it, before the lid rule: a tool's
    /// override, else its `[[output]]` entry, else enabled.
    pub(crate) fn configured_enabled(&self, output: &Output) -> bool {
        let name = output.name();
        let identity = self.backend.output_identity(output);
        let config = config_for(&self.outputs.config, &name, &identity);
        self.outputs
            .overrides
            .get(&name)
            .and_then(|o| o.enabled)
            .unwrap_or_else(|| config.is_none_or(|c| c.enabled))
    }

    /// Applies every output's settings and lays the outputs out again:
    /// outputs that came or went, new modes, scales, transforms, positions.
    pub fn outputs_changed(&mut self) {
        let gpu = std::sync::Arc::clone(&self.renderer.gpu);
        let outputs = self.backend.outputs();
        let mut changed = false;
        for output in &outputs {
            let settings = self.output_settings(output);
            if settings.enabled {
                match self.backend.set_output_mode(&gpu, output, settings.mode) {
                    Ok(c) => changed |= c,
                    Err(err) => tracing::warn!(output = output.name(), "mode: {err:#}"),
                }
                let scale = output.current_scale().fractional_scale();
                if (scale - settings.scale).abs() > 1e-9 {
                    crate::protocol::clients::set_output_scale(output, settings.scale);
                    changed = true;
                }
                if output.current_transform() != settings.transform {
                    output.change_current_state(None, Some(settings.transform), None, None);
                    changed = true;
                }
                // A no-op where the output cannot do it.
                self.backend.set_output_vrr(output, settings.vrr);
            }
            changed |= self.backend.set_output_enabled(
                &self.display_handle,
                &self.loop_handle,
                output,
                settings.enabled,
            );
        }

        // The scene's list: the enabled outputs, in the backend's order.
        let wanted: Vec<Output> = outputs
            .iter()
            .filter(|o| self.backend.output_enabled(o))
            .cloned()
            .collect();
        let gone: Vec<Output> = self
            .scene
            .outputs()
            .iter()
            .filter(|o| !wanted.contains(o))
            .cloned()
            .collect();
        for output in &gone {
            self.output_left(output);
            changed = true;
        }
        let mut joined = Vec::new();
        for (index, output) in wanted.iter().enumerate() {
            if !self.scene.has_output(output) {
                self.scene.add_output(output.clone(), index);
                joined.push(output.clone());
                changed = true;
            }
        }
        changed |= self.relayout();
        for output in &joined {
            self.output_joined(output);
        }
        changed |= self.choose_primary();
        let laid_out: Vec<_> = self
            .scene
            .outputs()
            .iter()
            .map(|o| {
                (
                    o.clone(),
                    super::logical_area(o),
                    o.current_scale().fractional_scale(),
                    o.current_transform(),
                )
            })
            .collect();
        if laid_out != self.outputs.laid_out {
            // One line per output, so that a log shows a new position
            // (or mode, scale) took effect.
            for (output, area, scale, transform) in &laid_out {
                let before = self.outputs.laid_out.iter().find(|(o, ..)| o == output);
                if before.is_none_or(|(_, a, s, t)| (a, s, t) != (area, scale, transform)) {
                    tracing::info!(
                        output = output.name(),
                        x = area.loc.x,
                        y = area.loc.y,
                        width = area.size.w,
                        height = area.size.h,
                        scale,
                        transform = super::transform_name(*transform),
                        primary = self.scene.primary_output() == Some(output),
                        "output laid out"
                    );
                }
            }
            self.outputs.laid_out = laid_out;
            changed = true;
        }
        if changed {
            self.outputs.serial += 1;
            self.output_geometry_changed();
        }
    }

    /// Chooses the primary output (`scene::outputs::choose_primary`): the
    /// one `limen.toml` marks, else the one at the layout's origin, else
    /// the first in the backend's order. Returns whether it changed.
    /// Nothing moves: it only decides where what belongs to no output goes
    /// from now on.
    pub(crate) fn choose_primary(&mut self) -> bool {
        let marked = self
            .outputs
            .primary_entry
            .and_then(|i| self.outputs.config.get(i));
        let candidates: Vec<crate::scene::outputs::PrimaryCandidate> = self
            .scene
            .outputs()
            .iter()
            .map(|o| {
                let identity = self.backend.output_identity(o);
                let entry = config_for(&self.outputs.config, &o.name(), &identity);
                crate::scene::outputs::PrimaryCandidate {
                    marked: marked.is_some_and(|m| entry.is_some_and(|e| std::ptr::eq(e, m))),
                    at_origin: super::logical_area(o).loc == (0, 0).into(),
                }
            })
            .collect();
        let chosen = crate::scene::outputs::choose_primary(&candidates)
            .map(|i| self.scene.outputs()[i].clone());
        if chosen.as_ref() == self.scene.primary_output() && self.scene.primary_is_set() {
            return false;
        }
        if let Some(output) = &chosen {
            tracing::info!(output = output.name(), "primary output");
        }
        self.scene.set_primary(chosen);
        true
    }

    /// Puts the scene's outputs where the layout says. Returns whether any
    /// moved.
    pub fn relayout(&mut self) -> bool {
        let outputs = self.scene.outputs().to_vec();
        let items: Vec<LayoutItem> = outputs
            .iter()
            .map(|o| LayoutItem {
                name: o.name(),
                size: super::logical_size(o),
                position: self.output_settings(o).position.map(Point::from),
            })
            .collect();
        let positions = layout::arrange(&items);
        let mut moved = false;
        for (output, position) in outputs.iter().zip(positions) {
            if output.current_location() != position {
                output.change_current_state(None, None, None, Some(position));
                moved = true;
            }
        }
        moved
    }

    /// An output joined the layout (plugged in, enabled).
    fn output_joined(&mut self, output: &Output) {
        tracing::info!(
            output = output.name(),
            area = ?super::logical_area(output),
            scale = output.current_scale().fractional_scale(),
            transform = super::transform_name(output.current_transform()),
            "output added"
        );
        self.lock_output_added(output);
        self.power_output_joined(output);
        self.mark_changed();
    }

    /// An output left the layout (unplugged, disabled): its layer surfaces
    /// are closed (as wlr-layer-shell says: the shell makes new ones for
    /// the outputs there are), its surfaces leave it, its captures stop,
    /// and the pointer stays inside the layout. The window manager hears
    /// `removed` and moves the windows that were on it; without one, the
    /// fallback placement lays them out again.
    /// Every entry limen keeps for an output, as (where it is kept, the
    /// output's name). For tests, which check that an unplugged output
    /// leaves none behind (`tests/robust/outputs.rs`). Settings a tool gave
    /// an output by name (`OutputsState::overrides`) are not listed: they
    /// are meant to outlive it, for when the monitor comes back; nor are
    /// objects of clients that refer to an output (they hold it weakly, or
    /// stop referring to it when it goes, see `protocol::output_management`
    /// and `capture`).
    pub fn output_residue(&self) -> Vec<(&'static str, String)> {
        let mut out: Vec<(&'static str, String)> = Vec::new();
        out.extend(self.scene.outputs().iter().map(|o| ("scene", o.name())));
        out.extend(
            self.scene
                .layer_zones
                .iter()
                .map(|(o, _)| ("layer zones", o.name())),
        );
        out.extend(
            self.scene
                .layers()
                .map(|l| ("layer surfaces", l.output.name())),
        );
        out.extend(
            self.scene
                .lock
                .entries()
                .iter()
                .map(|e| ("lock surfaces", e.output.name())),
        );
        out.extend(
            self.outputs
                .evaluated
                .iter()
                .map(|(o, _)| ("frame generations", o.name())),
        );
        out.extend(
            self.outputs
                .laid_out
                .iter()
                .map(|(o, ..)| ("layout", o.name())),
        );
        out.extend(
            self.unseen_motion
                .outputs()
                .map(|o| ("unseen motion", o.name())),
        );
        out.extend(self.capture_output_entries());
        out.extend(self.wm_output_entries());
        out.extend(self.output_management_entries());
        out.extend(self.lock_output_entries());
        out.extend(
            self.clients
                .cursor
                .plane
                .output_names()
                .map(|name| ("cursor plane", name.clone())),
        );
        out
    }

    fn output_left(&mut self, output: &Output) {
        tracing::info!(output = output.name(), "output removed");
        self.scene.remove_output(output);
        self.outputs.evaluated.retain(|(o, _)| o != output);
        self.lock_output_removed(output);
        self.power_output_left(output);
        let layers: Vec<_> = self
            .scene
            .layers()
            .filter(|l| &l.output == output)
            .map(|l| l.id)
            .collect();
        for id in layers {
            if let Some(layer) = self.scene.remove_layer(id) {
                layer.surface.layer_surface().send_close();
            }
        }
        for root in self.scene_roots() {
            crate::protocol::surface::leave_output_tree(&root, output);
        }
        self.capture_output_removed(output);
        // Its cursor plane's state goes too (one entry per output that
        // ever was, before).
        self.clients.cursor.plane.forget_output(&output.name());
        self.screen_colour_output_removed(output);
        self.refresh_keyboard_focus();
    }

    /// After outputs moved, came, went or changed size: the layer maps,
    /// what surfaces are told, the fallback placement, the pointer.
    fn output_geometry_changed(&mut self) {
        self.arrange_layers();
        self.send_output_state_to_surfaces();
        let pointer = self.input.pointer;
        let inside = self
            .scene
            .nearest_in_layout((pointer[0], pointer[1]).into());
        if [inside.x, inside.y] != pointer {
            self.input.pointer = [inside.x, inside.y];
            self.update_pointer_focus();
        }
        self.windows_changed();
        self.mark_changed();
    }
}
