//! wlr-layer-shell: bars, wallpapers, overlays.
//!
//! A layer surface is on the output its client asks for, else on the
//! primary output; when that output leaves the layout the surface is closed
//! (`closed`), so the client can make a new one for an output there is
//! (`output::management`). Layer surfaces are arranged on their output by
//! the layer-shell rules
//! (anchors, margins, exclusive zones) through smithay's `LayerMap`, which
//! also gives the usable area left for windows. The window manager is told
//! about each one through `limen_layer_v1` and may override its position or
//! hide it (`scene::LayerNode`). Background and bottom layers are drawn
//! below every node, top and overlay layers above.

use smithay::{
    delegate_layer_shell,
    desktop::{LayerSurface, layer_map_for_output},
    reexports::wayland_server::protocol::{wl_output::WlOutput, wl_surface::WlSurface},
    wayland::shell::wlr_layer::{
        Layer, LayerSurface as WlrLayerSurface, WlrLayerShellHandler, WlrLayerShellState,
    },
};

use crate::Limen;

impl WlrLayerShellHandler for Limen {
    fn shell_state(&mut self) -> &mut WlrLayerShellState {
        &mut self.layer_shell_state
    }

    fn new_layer_surface(
        &mut self,
        surface: WlrLayerSurface,
        wl_output: Option<WlOutput>,
        _layer: Layer,
        namespace: String,
    ) {
        let asked = wl_output
            .as_ref()
            .and_then(smithay::output::Output::from_resource)
            .filter(|o| self.scene.has_output(o));
        let Some(output) = asked.or_else(|| self.scene.primary_output().cloned()) else {
            tracing::debug!(namespace, "a layer surface with no output to go on: closed");
            surface.send_close();
            return;
        };
        let layer = LayerSurface::new(surface, namespace);
        if let Err(err) = layer_map_for_output(&output).map_layer(&layer) {
            tracing::warn!("cannot map a layer surface: {err}");
            return;
        }
        self.scene.add_layer(layer, output);
    }

    /// `get_popup`: the popup was tracked when it was created; now that it
    /// has a parent it can be placed (`protocol::popup`).
    fn new_popup(
        &mut self,
        _parent: WlrLayerSurface,
        popup: smithay::wayland::shell::xdg::PopupSurface,
    ) {
        self.unconstrain_popup(&popup);
    }

    fn layer_destroyed(&mut self, surface: WlrLayerSurface) {
        let Some(id) = self.scene.layer_for_surface(surface.wl_surface()) else {
            return;
        };
        if let Some(layer) = self.scene.remove_layer(id) {
            layer_map_for_output(&layer.output).unmap_layer(&layer.surface);
        }
        self.refresh_keyboard_focus();
        self.mark_changed();
    }
}

impl Limen {
    /// A layer surface committed: arrange the output again, send the
    /// initial configure in reply to the initial commit.
    pub(crate) fn layer_committed(&mut self, surface: &WlSurface) -> bool {
        let Some(id) = self.scene.layer_for_surface(surface) else {
            return false;
        };
        let output = self.scene.layer(id).map(|l| l.output.clone());
        if let Some(output) = output {
            layer_map_for_output(&output).arrange();
        }
        let has_buffer = crate::scene::tree::surface_size(surface).w > 0;
        let layer = self.scene.layer_mut(id).unwrap();
        layer.mapped = has_buffer;
        if !layer.configured {
            layer.surface.layer_surface().send_configure();
            layer.configured = true;
        }
        self.refresh_keyboard_focus();
        true
    }
}

delegate_layer_shell!(Limen);
