//! wlr-layer-shell: bars, wallpapers, overlays.
//!
//! A layer surface is on the output its client asks for, else on the
//! primary output; when that output leaves the layout the surface is closed
//! (`closed`), so the client can make a new one for an output there is
//! (`output::management`).
//!
//! Layer surfaces are arranged on their output by the layer-shell rules
//! (anchors, margins, exclusive zones), which also give the usable area left
//! for windows (`arrange`), each output on its own. The window manager is told about each one
//! through `limen_layer_v1` and may override its position or hide it
//! (`scene::LayerNode`). Background and bottom layers are drawn below every
//! node, top and overlay layers above.
//!
//! smithay's `LayerMap` is not used: it arranges in one pass in the order
//! surfaces were mapped to it and counts the zones of surfaces without a
//! buffer, so a bar created after a notification popup would not push the
//! popup down.

use smithay::{
    desktop::LayerSurface,
    reexports::{
        wayland_protocols_wlr::layer_shell::v1::server::{
            zwlr_layer_shell_v1::ZwlrLayerShellV1,
            zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, delegate_dispatch, delegate_global_dispatch,
            protocol::{wl_output::WlOutput, wl_surface::WlSurface},
        },
    },
    utils::{Logical, Rectangle, Size},
    wayland::shell::wlr_layer::{
        Anchor, ExclusiveZone, Layer, LayerSurface as WlrLayerSurface, LayerSurfaceCachedState,
        Margins, WlrLayerShellGlobalData, WlrLayerShellHandler, WlrLayerShellState,
        WlrLayerSurfaceUserData,
    },
};

use super::compositor::COORDINATE_LIMIT;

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
        self.scene
            .add_layer(LayerSurface::new(surface, namespace), output);
        self.arrange_layers();
    }

    /// `get_popup`: the popup was tracked when it was created; now that it
    /// has a parent it can be placed (`protocol::popup`). Popups made on it
    /// before are placed at their first commit.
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
        // Its popups are done, children first, as when it unmaps.
        self.popups_parent_unmapped(surface.wl_surface());
        self.scene.remove_layer(id);
        self.arrange_layers();
        self.refresh_keyboard_focus();
        self.mark_changed();
    }
}

impl Limen {
    /// A layer surface committed: arrange the output again (it may have
    /// mapped, unmapped or changed its anchors, size, margins or zone),
    /// send the initial configure in reply to the initial commit.
    ///
    /// A null buffer unmaps the surface, and the layer-shell protocol puts
    /// it back where it was right after `get_layer_surface`: its next
    /// commit (without a buffer) is an initial commit again and gets a
    /// configure, after which the client may map it again with a buffer.
    pub(crate) fn layer_committed(&mut self, surface: &WlSurface) -> bool {
        let Some(id) = self.scene.layer_for_surface(surface) else {
            return false;
        };
        let has_buffer = crate::scene::tree::surface_size(surface).w > 0;
        let layer = self.scene.layer_mut(id).unwrap();
        let unmapped = layer.mapped && !has_buffer;
        layer.mapped = has_buffer;
        if unmapped {
            // Not configured until its next (initial) commit; the
            // unmapping commit itself is not answered.
            layer.configured = false;
            self.popups_parent_unmapped(surface);
        }
        self.arrange_layers();
        let layer = self.scene.layer_mut(id).unwrap();
        if !layer.configured && !unmapped {
            layer.surface.layer_surface().send_configure();
            layer.configured = true;
        }
        self.refresh_keyboard_focus();
        true
    }

    /// Arranges the layer surfaces of every output (`arrange`, one output
    /// at a time): stores where each goes and each output's usable area,
    /// and sends a configure to each one already configured whose size
    /// changed. Called when a layer surface is made, destroyed or commits,
    /// and when outputs change (size, scale, transform, place).
    pub(crate) fn arrange_layers(&mut self) {
        let outputs = self.scene.outputs().to_vec();
        let mut zones = Vec::with_capacity(outputs.len());
        for output in outputs {
            let layers: Vec<_> = self
                .scene
                .layers()
                .filter(|l| l.output == output)
                .map(|l| (l.id, l.surface.cached_state(), l.mapped))
                .collect();
            let states: Vec<_> = layers.iter().map(|(_, s, m)| (*s, *m)).collect();
            let (placed, zone) = arrange(crate::output::logical_size(&output), &states);
            zones.push((output, zone));
            for ((id, _, _), rect) in layers.into_iter().zip(placed) {
                let layer = self.scene.layer_mut(id).unwrap();
                layer.arranged = rect.loc;
                let surface = layer.surface.layer_surface();
                surface.with_pending_state(|state| state.size = Some(rect.size));
                if layer.configured {
                    surface.send_pending_configure();
                }
            }
        }
        self.scene.layer_zones = zones;
    }
}

/// Where each layer surface goes on an output of `output` size, in output
/// coordinates, and the area left by the exclusive zones. `layers` are the
/// surfaces' current states and whether they have a buffer, in creation
/// order.
///
/// Placement does not depend on the creation order, but between exclusive
/// surfaces of one layer (as in wlroots):
/// 1. the surfaces whose exclusive zone applies (> 0 and anchored to one
///    edge, or to one edge and both perpendicular ones), layer by layer
///    from overlay to background and within a layer in creation order: each
///    is placed in the area the ones before it left and, if it has a buffer,
///    takes its zone (plus its margin on that edge) from that area. On one
///    edge the earlier one is nearer the edge;
/// 2. all others: zone 0 (or one that does not apply) in the area left
///    after step 1, zone -1 in the whole output.
pub(crate) fn arrange(
    output: Size<i32, Logical>,
    layers: &[(LayerSurfaceCachedState, bool)],
) -> (Vec<Rectangle<i32, Logical>>, Rectangle<i32, Logical>) {
    let full = Rectangle::from_size(output);
    let mut zone = full;
    let mut placed = vec![None; layers.len()];
    for layer in [Layer::Overlay, Layer::Top, Layer::Bottom, Layer::Background] {
        for (i, (state, mapped)) in layers.iter().enumerate() {
            let Some((edge, amount)) = exclusive_edge(state).filter(|_| state.layer == layer)
            else {
                continue;
            };
            placed[i] = Some(place(state, zone));
            if *mapped {
                reserve(&mut zone, edge, amount, &state.margin);
            }
        }
    }
    let placed = placed
        .into_iter()
        .zip(layers)
        .map(|(rect, (state, _))| {
            rect.unwrap_or_else(|| match state.exclusive_zone {
                ExclusiveZone::DontCare => place(state, full),
                _ => place(state, zone),
            })
        })
        .collect();
    (placed, zone)
}

/// The edge a surface's exclusive zone is on and how wide it is, if it has
/// one that applies.
fn exclusive_edge(state: &LayerSurfaceCachedState) -> Option<(Anchor, i32)> {
    let ExclusiveZone::Exclusive(amount) = state.exclusive_zone else {
        return None;
    };
    let edge = [Anchor::TOP, Anchor::BOTTOM, Anchor::LEFT, Anchor::RIGHT]
        .into_iter()
        .find(|&edge| {
            let across = if edge.intersects(Anchor::TOP | Anchor::BOTTOM) {
                Anchor::LEFT | Anchor::RIGHT
            } else {
                Anchor::TOP | Anchor::BOTTOM
            };
            state.anchor == edge || state.anchor == edge | across
        })?;
    Some((edge, i32::try_from(amount).unwrap_or(i32::MAX)))
}

/// Takes an exclusive zone of `amount` (and the margin on that edge) from
/// `zone`.
/// A negative margin takes nothing: the zone never grows beyond the output.
fn reserve(zone: &mut Rectangle<i32, Logical>, edge: Anchor, amount: i32, margin: &Margins) {
    if edge == Anchor::TOP {
        let d = amount.saturating_add(margin.top).clamp(0, zone.size.h);
        zone.loc.y += d;
        zone.size.h -= d;
    } else if edge == Anchor::BOTTOM {
        zone.size.h -= amount.saturating_add(margin.bottom).clamp(0, zone.size.h);
    } else if edge == Anchor::LEFT {
        let d = amount.saturating_add(margin.left).clamp(0, zone.size.w);
        zone.loc.x += d;
        zone.size.w -= d;
    } else {
        zone.size.w -= amount.saturating_add(margin.right).clamp(0, zone.size.w);
    }
}

/// Where a surface goes in `area` and the size it is given: stretched
/// between opposite anchors, against an anchored edge (past its margin) or
/// centred, its requested size clamped to the area.
fn place(
    state: &LayerSurfaceCachedState,
    area: Rectangle<i32, Logical>,
) -> Rectangle<i32, Logical> {
    let (anchor, margin) = (state.anchor, &state.margin);
    let mut source = area;
    if anchor.contains(Anchor::LEFT) {
        source.size.w -= margin.left;
    }
    if anchor.contains(Anchor::RIGHT) {
        source.size.w -= margin.right;
    }
    if anchor.contains(Anchor::TOP) {
        source.size.h -= margin.top;
    }
    if anchor.contains(Anchor::BOTTOM) {
        source.size.h -= margin.bottom;
    }
    source.size.w = source.size.w.max(0);
    source.size.h = source.size.h.max(0);

    let mut size = state.size;
    size.w = size.w.min(source.size.w);
    size.h = size.h.min(source.size.h);
    if size.w == 0 {
        size.w = source.size.w / 2;
    }
    if size.h == 0 {
        size.h = source.size.h / 2;
    }
    if anchor.anchored_horizontally() {
        size.w = source.size.w;
    }
    if anchor.anchored_vertically() {
        size.h = source.size.h;
    }

    let x = if anchor.contains(Anchor::LEFT) {
        source.loc.x + margin.left
    } else if anchor.contains(Anchor::RIGHT) {
        source.loc.x + (source.size.w - size.w)
    } else {
        source.loc.x + (source.size.w / 2 - size.w / 2)
    };
    let y = if anchor.contains(Anchor::TOP) {
        source.loc.y + margin.top
    } else if anchor.contains(Anchor::BOTTOM) {
        source.loc.y + (source.size.h - size.h)
    } else {
        source.loc.y + (source.size.h / 2 - size.h / 2)
    };
    Rectangle::new((x, y).into(), size)
}

/// `set_size` and `set_margin` pass through here before smithay sees them:
/// smithay casts the size (a `u32`) to `i32` and makes a `Size` of it (a
/// width from 2^31 on is negative: a debug assertion), and the arrangement
/// adds margins to positions (`i32::MIN` overflows). Both are clamped to
/// [`COORDINATE_LIMIT`], far beyond any output.
impl Dispatch<ZwlrLayerSurfaceV1, WlrLayerSurfaceUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZwlrLayerSurfaceV1,
        request: zwlr_layer_surface_v1::Request,
        data: &WlrLayerSurfaceUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use zwlr_layer_surface_v1::Request;
        let limit = COORDINATE_LIMIT as u32;
        let clamp = |v: i32| v.clamp(-COORDINATE_LIMIT, COORDINATE_LIMIT);
        let request = match request {
            Request::SetSize { width, height } => Request::SetSize {
                width: width.min(limit),
                height: height.min(limit),
            },
            Request::SetMargin {
                top,
                right,
                bottom,
                left,
            } => Request::SetMargin {
                top: clamp(top),
                right: clamp(right),
                bottom: clamp(bottom),
                left: clamp(left),
            },
            // The popup must have been made without a parent (smithay would
            // replace one, leaving it in its old parent's tree, placed
            // against another surface).
            Request::GetPopup { popup } => {
                let has_parent = state
                    .xdg_shell_state
                    .get_popup(&popup)
                    .is_none_or(|p| p.get_parent_surface().is_some());
                if has_parent {
                    if let Some(p) = state.xdg_shell_state.get_popup(&popup) {
                        super::xdg::post_on_wm_base(
                            dh,
                            p.wl_surface(),
                            smithay::reexports::wayland_protocols::xdg::shell::server::xdg_wm_base::Error::InvalidPopupParent,
                            "get_popup of a popup that has a parent already",
                        );
                    }
                    return;
                }
                Request::GetPopup { popup }
            }
            other => other,
        };
        <WlrLayerShellState as Dispatch<ZwlrLayerSurfaceV1, WlrLayerSurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &ZwlrLayerSurfaceV1,
        data: &WlrLayerSurfaceUserData,
    ) {
        <WlrLayerShellState as Dispatch<ZwlrLayerSurfaceV1, WlrLayerSurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

// smithay's `delegate_layer_shell!`, with the layer surface above.
delegate_dispatch!(Limen: [ZwlrLayerShellV1: ()] => WlrLayerShellState);
delegate_global_dispatch!(Limen: [ZwlrLayerShellV1: WlrLayerShellGlobalData] => WlrLayerShellState);

#[cfg(test)]
mod tests {
    use super::*;

    const OUTPUT: (i32, i32) = (1280, 720);

    fn surface(
        layer: Layer,
        anchor: Anchor,
        size: (i32, i32),
        zone: i32,
    ) -> LayerSurfaceCachedState {
        LayerSurfaceCachedState {
            size: size.into(),
            anchor,
            exclusive_zone: zone.into(),
            layer,
            ..Default::default()
        }
    }

    fn bar(height: i32) -> LayerSurfaceCachedState {
        surface(
            Layer::Top,
            Anchor::TOP | Anchor::LEFT | Anchor::RIGHT,
            (0, height),
            height,
        )
    }

    fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
        Rectangle::new((x, y).into(), (w, h).into())
    }

    #[test]
    fn exclusive_zones_come_first_whatever_the_creation_order() {
        let dock = surface(
            Layer::Top,
            Anchor::TOP | Anchor::BOTTOM | Anchor::LEFT,
            (60, 0),
            0,
        );
        let (placed, zone) = arrange(OUTPUT.into(), &[(dock, true), (bar(40), true)]);
        assert_eq!(placed, vec![rect(0, 40, 60, 680), rect(0, 0, 1280, 40)]);
        assert_eq!(zone, rect(0, 40, 1280, 680));
    }

    #[test]
    fn layers_reserve_from_overlay_to_background() {
        let mut bottom = surface(Layer::Bottom, Anchor::LEFT, (50, 100), 50);
        bottom.margin.left = 5;
        let left_overlay = surface(
            Layer::Overlay,
            Anchor::LEFT | Anchor::TOP | Anchor::BOTTOM,
            (20, 0),
            20,
        );
        let (placed, zone) = arrange(
            OUTPUT.into(),
            &[(bottom, true), (bar(40), true), (left_overlay, true)],
        );
        assert_eq!(
            placed,
            vec![
                rect(25, 330, 50, 100),
                rect(20, 0, 1260, 40),
                rect(0, 0, 20, 720),
            ]
        );
        assert_eq!(zone, rect(75, 40, 1205, 680));
    }

    #[test]
    fn zones_that_do_not_apply_reserve_nothing() {
        let corner = surface(Layer::Top, Anchor::TOP | Anchor::LEFT, (100, 100), 100);
        let unmapped = bar(40);
        let (placed, zone) = arrange(OUTPUT.into(), &[(corner, true), (unmapped, false)]);
        assert_eq!(placed, vec![rect(0, 0, 100, 100), rect(0, 0, 1280, 40)]);
        assert_eq!(zone, rect(0, 0, 1280, 720));
    }

    #[test]
    fn a_zone_larger_than_the_output_leaves_nothing() {
        let all = surface(Layer::Top, Anchor::all(), (0, 0), -1);
        let (placed, zone) = arrange(
            OUTPUT.into(),
            &[(bar(500), true), (bar(500), true), (all, true)],
        );
        assert_eq!(zone.size, (1280, 0).into());
        assert_eq!(placed[1], rect(0, 500, 1280, 220));
        assert_eq!(placed[2], rect(0, 0, 1280, 720));
    }
}
