//! xdg popups: placement against the positioner's constraints, explicit
//! grabs, popups of layer surfaces.
//!
//! - **Placement.** A popup's positioner is resolved by smithay
//!   (`PositionerState::get_unconstrained_geometry`: flip, slide and resize
//!   as the client allows) against a constraint rectangle: the usable area
//!   (the output without the exclusive zones of layer surfaces) for popups
//!   of windows, the whole output for popups of layer surfaces and of the
//!   window manager's decorations and shell surfaces (a bar's menu may
//!   cover other bars, but not leave the screen). The output is the one
//!   that shows most of the popup's window, decoration or shell surface (a
//!   layer surface's own output), so a popup never spills onto another
//!   monitor. Nested popups are
//!   placed relative to their parent popup. This happens when the popup is
//!   created and on `reposition`.
//! - **Grabs.** `xdg_popup.grab` in reply to a press or key takes smithay's
//!   popup grab: keyboard input goes to the topmost grabbing popup, the
//!   pointer stays with the popup's client, and a press on another client's
//!   surface (or on nothing) dismisses the whole chain with `popup_done`.
//!   A grab whose serial is not one of the latest button or key presses
//!   delivered to the popup's own client (`ClientProtocols::is_press_for`),
//!   or that does not match the seat's current grab, dismisses the popup
//!   at once, as the protocol asks. While the session is locked no popup
//!   grab is granted at all (a grab takes the
//!   keyboard, and smithay's popup grab ignores later focus changes).
//! - **Layer surfaces.** `zwlr_layer_surface_v1.get_popup` gives an xdg
//!   popup a layer surface as parent; it is placed and drawn with the layer.

use smithay::{
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupPointerGrab, PopupUngrabStrategy,
        find_popup_root_surface, get_popup_toplevel_coords,
    },
    input::{Seat, pointer::Focus},
    reexports::wayland_server::protocol::wl_seat::WlSeat,
    utils::{Logical, Rectangle, Serial},
    wayland::shell::xdg::PopupSurface,
};

use crate::Limen;

impl Limen {
    /// Where a window's content is drawn now, rounded as
    /// [`crate::scene::ToplevelNode::geometry`] rounds it, its group
    /// counted.
    fn drawn_origin(
        &self,
        node: &crate::scene::ToplevelNode,
    ) -> smithay::utils::Point<i32, smithay::utils::Logical> {
        let ([x, y], _) = self.scene.drawn_box(&node.props, node.committed_size());
        (x.round() as i32, y.round() as i32).into()
    }

    /// Places a popup inside its constraint rectangle; see the module
    /// documentation.
    pub(crate) fn unconstrain_popup(&self, popup: &PopupSurface) {
        let Some(target) = self.popup_constraint(popup) else {
            return;
        };
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    /// The constraint rectangle of a popup, relative to its parent's window
    /// geometry.
    fn popup_constraint(&self, popup: &PopupSurface) -> Option<Rectangle<i32, Logical>> {
        let kind = PopupKind::Xdg(popup.clone());
        let root = find_popup_root_surface(&kind).ok()?;
        // The output a popup is kept on: the one that shows most of what
        // it belongs to (a window, a decoration's window, a shell surface),
        // a layer surface's own; the primary one for what is on none.
        let primary = self.scene.primary_output()?.clone();
        let of_rect = |rect: [f64; 4]| {
            self.scene
                .output_for_rect(rect)
                .cloned()
                .unwrap_or_else(|| primary.clone())
        };
        let area = crate::output::logical_area;
        let (mut target, root_origin) = if let Some(node) = self
            .scene
            .node_for_surface(&root)
            .and_then(|id| self.scene.node(id))
        {
            let output = of_rect(crate::state::node_rect(&self.scene, node));
            (self.scene.usable_area_of(&output), self.drawn_origin(node))
        } else if let Some((window, decoration)) = self.scene.decoration_for_surface(&root) {
            // A decoration of the window manager (`get_popup`): the whole
            // output, from the decoration's origin.
            let node = self.scene.node(window)?;
            let offset = node
                .decorations
                .iter()
                .find(|d| d.id == decoration)
                .map_or_else(Default::default, |d| d.offset);
            let output = of_rect(crate::state::node_rect(&self.scene, node));
            (area(&output), self.drawn_origin(node) + offset)
        } else if let Some(shell) = self
            .scene
            .shell_for_surface(&root)
            .and_then(|id| self.scene.shell(id))
        {
            let ([x, y], _) = self.scene.drawn_box(
                &shell.props,
                crate::scene::tree::surface_size(&shell.surface),
            );
            let output = of_rect(crate::state::shell_rect(&self.scene, shell));
            (area(&output), (x.round() as i32, y.round() as i32).into())
        } else {
            let layer = self
                .scene
                .layer_for_surface(&root)
                .and_then(|id| self.scene.layer(id))?;
            (area(&layer.output), self.scene.layer_geometry(layer).loc)
        };
        target.loc -= root_origin;
        target.loc -= get_popup_toplevel_coords(&kind);
        Some(target)
    }

    /// `xdg_popup.grab`.
    pub(crate) fn popup_grab(&mut self, surface: PopupSurface, seat: WlSeat, serial: Serial) {
        let Some(seat) = Seat::<Limen>::from_resource(&seat) else {
            return;
        };
        if self.scene.lock.is_locked() {
            tracing::warn!(
                ?serial,
                "a popup grab while the session is locked: dismissed"
            );
            surface.send_popup_done();
            return;
        }
        // A layer surface that has the keyboard exclusively (the session
        // menu) keeps it: a grab of any other surface's popup is refused
        // (it took every key from the menu).
        if let Some(layer) = self.exclusive_keyboard_layer()
            && find_popup_root_surface(&PopupKind::Xdg(surface.clone())).ok() != Some(layer)
        {
            tracing::debug!(
                ?serial,
                "a popup grab while a layer surface has the keyboard exclusively: dismissed"
            );
            surface.send_popup_done();
            return;
        }
        let own_press = smithay::reexports::wayland_server::Resource::client(surface.wl_surface())
            .is_some_and(|client| self.clients.is_press_for(serial, &client.id()));
        if !own_press {
            tracing::debug!(
                ?serial,
                "popup grab without a press of its client: dismissed"
            );
            surface.send_popup_done();
            return;
        }
        let kind = PopupKind::Xdg(surface.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let mut grab = match self.popups.grab_popup(root.into(), kind, &seat, serial) {
            Ok(grab) => grab,
            Err(err) => {
                tracing::debug!("popup grab denied: {err:?}");
                surface.send_popup_done();
                return;
            }
        };
        if let Some(keyboard) = seat.get_keyboard() {
            if keyboard.is_grabbed()
                && !(keyboard.has_grab(serial)
                    || keyboard.has_grab(grab.previous_serial().unwrap_or(serial)))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
        if let Some(pointer) = seat.get_pointer() {
            if pointer.is_grabbed()
                && !(pointer.has_grab(serial)
                    || pointer.has_grab(grab.previous_serial().unwrap_or_else(|| grab.serial())))
            {
                grab.ungrab(PopupUngrabStrategy::All);
                return;
            }
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
    }
}
