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
//!   keyboard, and smithay's popup grab ignores later focus changes). A
//!   look's or a plugin's popup grabs only as `input::rights` allows: with
//!   a button or touch press on its own parent at most a second old (never
//!   a key), or nested in a grab of its client's that holds; and Escape
//!   dismisses its grab.
//! - **Layer surfaces.** `zwlr_layer_surface_v1.get_popup` gives an xdg
//!   popup a layer surface as parent; it is placed and drawn with the layer.
//! - **Chains.** A popup's parents lead to its root: a toplevel, a layer
//!   surface, or a decoration or shell surface of the window manager
//!   (`popup_chain`). A popup of a popup of a layer surface (a panel's
//!   submenu) is as good as one of a toplevel. The popup made for a layer
//!   surface or for the window manager has no parent until their
//!   `get_popup` gives it one, and a child may be made on it before that:
//!   such a chain is judged at the child's first commit, when it must have
//!   reached a root (`xdg_wm_base.invalid_popup_parent` otherwise). A chain
//!   that leads to the popup itself, to a surface without a role or deeper
//!   than [`MAX_POPUP_DEPTH`] is refused when the popup is made (smithay
//!   would walk it for ever).
//! - **X11 windows that place themselves.** xwayland-satellite makes an
//!   override-redirect X window a popup of the X window under the pointer
//!   or with focus, anchored at that window's top-left corner as it is in
//!   X, which is its output's top-left corner (the satellite puts every
//!   toplevel there; xdg-shell tells a client nothing of where its windows
//!   are). A menu or a tooltip is placed relative to its window, and that
//!   is right; a notification placed by the screen's corner (an
//!   override-redirect toast) then landed shifted by wherever its "parent"
//!   really is, and slid back onto that parent's output. So a popup of the
//!   satellite's whose rectangle keeps more than [`X11_NEAR`] pixels away
//!   from its parent's X rectangle (the anchor rectangle) is placed where
//!   it asked in X: the parent's output's corner plus the offset, kept on
//!   the output under it (never slid onto the parent's), followed when it
//!   moves (`reposition`). Which output the satellite counts the parent on
//!   is the last one it entered; limen takes the one showing most of it,
//!   which is the same unless the parent spans two outputs.
//! - **Tracking.** smithay's popup manager keeps a tree of popups per root,
//!   from which they are drawn, hit and dismissed, children first. A popup
//!   of a popup goes into it under its parent once that parent is in the
//!   tree and mapped (xdg-shell maps parents first); until then it is held
//!   back (`deferred_popups`) and gets its initial configure when it goes
//!   in, placed against its root then. A popup destroyed while a popup of
//!   its own lives is `xdg_wm_base.not_the_topmost_popup` (`protocol::xdg`).

use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    desktop::{
        PopupKeyboardGrab, PopupKind, PopupManager, PopupPointerGrab, PopupUngrabStrategy,
        get_popup_toplevel_coords,
    },
    input::{Seat, pointer::Focus},
    reexports::wayland_server::{
        Resource,
        protocol::{wl_seat::WlSeat, wl_surface::WlSurface},
    },
    utils::{Logical, Rectangle, SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{get_role, with_states},
        shell::{
            wlr_layer::LAYER_SURFACE_ROLE,
            xdg::{PopupSurface, XDG_POPUP_ROLE, XDG_TOPLEVEL_ROLE, XdgPopupSurfaceData},
        },
    },
};

use crate::Limen;

/// The deepest chain of popups: far more than any menu has.
pub const MAX_POPUP_DEPTH: usize = 64;

/// How near its X parent's rectangle a popup of xwayland-satellite must be
/// to be placed from its parent (a menu, a tooltip): farther, it is placed
/// where it asked in X (see the module documentation).
pub const X11_NEAR: i32 = 32;

/// The roles of surfaces popups belong to: toplevels, layer surfaces
/// (`get_popup`), the window manager's decorations and shell surfaces (its
/// `get_popup`). A surface's role never changes once it has one.
const ROOT_ROLES: [&str; 4] = [
    XDG_TOPLEVEL_ROLE,
    LAYER_SURFACE_ROLE,
    super::wm::DECORATION_ROLE,
    super::wm::SHELL_SURFACE_ROLE,
];

/// Where the parents of a popup lead.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum PopupChain {
    /// The surface the popups belong to.
    Root(WlSurface),
    /// A popup on the way has no parent yet: one made for a layer surface
    /// or the window manager, before their `get_popup`.
    Unresolved,
    /// Never anywhere: the popup itself, a surface that can have no popups,
    /// a loop, too deep.
    Invalid(&'static str),
}

/// The parent of a popup's surface, if it has one yet.
pub(crate) fn popup_parent(surface: &WlSurface) -> Option<WlSurface> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<XdgPopupSurfaceData>()
            .and_then(|d| d.lock().unwrap().parent.clone())
    })
}

/// Walks up from the popup on `popup` (a surface with the popup role) to
/// the surface its popups belong to, at most [`MAX_POPUP_DEPTH`] steps.
pub(crate) fn popup_chain(popup: &WlSurface) -> PopupChain {
    let Some(mut at) = popup_parent(popup) else {
        return PopupChain::Unresolved;
    };
    if &at == popup {
        return PopupChain::Invalid("a popup cannot be its own parent");
    }
    for _ in 0..MAX_POPUP_DEPTH {
        match get_role(&at) {
            Some(XDG_POPUP_ROLE) => {}
            Some(role) if ROOT_ROLES.contains(&role) => return PopupChain::Root(at),
            _ => {
                return PopupChain::Invalid(
                    "the parent of a popup must be a toplevel or a popup \
                     leading to a toplevel, a layer surface or a window manager's surface",
                );
            }
        }
        match popup_parent(&at) {
            None => return PopupChain::Unresolved,
            Some(next) if &next == popup => {
                return PopupChain::Invalid("the parents of the popup form a loop");
            }
            Some(next) => at = next,
        }
    }
    PopupChain::Invalid("popups nested too deep")
}

/// The root of the popup on `surface`, if its chain reaches one.
pub(crate) fn popup_root(surface: &WlSurface) -> Option<WlSurface> {
    match popup_chain(surface) {
        PopupChain::Root(root) => Some(root),
        _ => None,
    }
}

/// How many popups lead from the popup on `surface` to its root (1 for a
/// popup of the root itself).
fn popup_depth(surface: &WlSurface) -> usize {
    let mut depth = 1;
    let mut at = popup_parent(surface);
    while let Some(parent) = at {
        if get_role(&parent) != Some(XDG_POPUP_ROLE) || depth > MAX_POPUP_DEPTH {
            break;
        }
        depth += 1;
        at = popup_parent(&parent);
    }
    depth
}

impl Limen {
    /// A new xdg popup: tracked by the popup manager now, or held back
    /// until its parent popup is placed and mapped (see the module
    /// documentation).
    pub(crate) fn track_xdg_popup(&mut self, popup: PopupSurface) {
        if !self.popup_trackable(&popup) {
            self.deferred_popups.push(popup);
            return;
        }
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(popup)) {
            tracing::warn!("cannot track popup: {err}");
        }
    }

    /// Whether the popup manager can take `popup` now: its parent is not a
    /// popup (a root, or none yet: the manager waits for its commit), or it
    /// is a mapped popup in its root's tree.
    fn popup_trackable(&self, popup: &PopupSurface) -> bool {
        let Some(parent) = popup.get_parent_surface() else {
            return true;
        };
        if get_role(&parent) != Some(XDG_POPUP_ROLE) {
            return true;
        }
        let Some(root) = popup_root(popup.wl_surface()) else {
            return false;
        };
        let mapped =
            with_renderer_surface_state(&parent, |s| s.buffer().is_some()).unwrap_or(false);
        mapped && PopupManager::popups_for_surface(&root).any(|(p, _)| p.wl_surface() == &parent)
    }

    /// Tracks the held-back popups whose parents are placed and mapped now;
    /// each that made its first commit already gets its initial configure.
    /// Called after every commit.
    pub(crate) fn track_deferred_popups(&mut self) {
        self.deferred_popups.retain(|p| p.alive());
        while let Some(i) = self
            .deferred_popups
            .iter()
            .position(|p| self.popup_trackable(p))
        {
            let popup = self.deferred_popups.remove(i);
            if let Err(err) = self.popups.track_popup(PopupKind::Xdg(popup.clone())) {
                tracing::warn!("cannot track popup: {err}");
                continue;
            }
            let committed = with_states(popup.wl_surface(), |states| {
                states
                    .data_map
                    .get::<XdgPopupSurfaceData>()
                    .is_some_and(|d| d.lock().unwrap().committed)
            });
            if committed {
                self.initial_popup_configure(&popup);
            }
        }
    }

    /// A popup's initial configure, placed against its root as it is now
    /// (a popup adopted by a layer surface, or made on a popup that was
    /// adopted after it, learns its root late).
    pub(crate) fn initial_popup_configure(&self, popup: &PopupSurface) {
        if popup.is_initial_configure_sent() {
            return;
        }
        self.unconstrain_popup(popup);
        // The initial configure is always allowed.
        if let Err(err) = popup.send_configure() {
            tracing::warn!("cannot configure popup: {err}");
        }
    }

    /// A popup surface committed: its parents must lead to a root by now
    /// (`get_popup` of a layer surface or the window manager comes before
    /// the popup's first commit). A popup without a parent of its own is
    /// smithay's error (`not_constructed`).
    pub(crate) fn popup_committed(&mut self, surface: &WlSurface) {
        if get_role(surface) != Some(XDG_POPUP_ROLE) || popup_parent(surface).is_none() {
            return;
        }
        if popup_chain(surface) == PopupChain::Unresolved {
            super::xdg::post_on_wm_base(
                &self.display_handle,
                surface,
                smithay::reexports::wayland_protocols::xdg::shell::server::xdg_wm_base::Error::InvalidPopupParent,
                "a popup's parents lead to no toplevel, layer surface or window manager's \
                 surface at its first commit",
            );
        }
    }

    /// Whether limen knows the popup on `surface`: tracked, or held back.
    pub(crate) fn popup_known(&self, surface: &WlSurface) -> bool {
        self.popups.find_popup(surface).is_some()
            || self
                .deferred_popups
                .iter()
                .any(|p| p.alive() && p.wl_surface() == surface)
    }

    /// Whether a live popup has the popup on `surface` as its parent.
    pub(crate) fn has_live_child_popup(&self, surface: &WlSurface) -> bool {
        self.xdg_shell_state.popup_surfaces().iter().any(|p| {
            p.alive()
                && p.wl_surface() != surface
                && p.get_parent_surface().as_ref() == Some(surface)
        })
    }

    /// Ends the popup grab once its popups are gone, by whatever path (the
    /// client destroyed them or went, their parent unmapped, limen
    /// dismissed them), and gives the keyboard back to what should have it
    /// (`input.keyboard_focus`: the exclusive layer surface if any, else
    /// the window manager's focus). smithay's grabs notice an ended grab
    /// only at the next key or pointer event, so until then the keyboard
    /// stayed grabbed by nothing, with its focus on a dead popup. While
    /// popups of the grab remain, the keyboard follows the topmost live one.
    /// Called when a popup goes or input dismisses one ([`Self::popup_gone`]),
    /// after every dispatch and before every key.
    pub(crate) fn popup_grab_check(&mut self) {
        let Some(grab) = self.input.popup_grab.clone() else {
            return;
        };
        let serial = grab.serial();
        let previous = grab.previous_serial().unwrap_or(serial);
        let keyboard = self.seat.get_keyboard();
        let holds = keyboard
            .as_ref()
            .is_some_and(|k| k.is_grabbed() && (k.has_grab(serial) || k.has_grab(previous)));
        if !holds {
            // Ended elsewhere (the lock, an exclusive layer surface, a
            // newer grab); nothing to hand back here.
            self.input.popup_grab = None;
            return;
        }
        let keyboard = keyboard.unwrap();
        // The topmost popup of the grab still open (smithay's current grab
        // falls back to the root once none is).
        let live = grab
            .current_grab()
            .filter(|f| f.0.is_alive() && self.popup_known(&f.0));
        if !grab.has_ended() && live.is_some() {
            if keyboard.current_focus() != live {
                // A nested popup went: its parent popup has the keyboard.
                keyboard.set_focus(self, live, SERIAL_COUNTER.next_serial());
            }
            return;
        }
        tracing::debug!("the popups of a grab are gone: the grab ends");
        self.end_popup_grab(grab);
    }

    /// A popup went or was dismissed (its role or surface destroyed, a
    /// press outside the grab): the grab is checked at once, so that it
    /// never outlives its last popup by a moment (found in a soak run: the
    /// state read between a client's destruction of its menu and the end of
    /// that dispatch, which a slow frame made last 150 ms, had the keyboard
    /// grabbed by nothing). Cheap when no grab is held.
    pub(crate) fn popup_gone(&mut self) {
        if self.input.popup_grab.is_none() {
            return;
        }
        self.popups.cleanup();
        self.popup_grab_check();
    }

    /// Ends the popup grab `grab` holds now: the keyboard's and the
    /// pointer's grabs go, and the keyboard goes back to what should have
    /// it.
    fn end_popup_grab(&mut self, grab: smithay::desktop::PopupGrab<Limen>) {
        let serial = grab.serial();
        let previous = grab.previous_serial().unwrap_or(serial);
        self.input.popup_grab = None;
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        if keyboard.is_grabbed() && (keyboard.has_grab(serial) || keyboard.has_grab(previous)) {
            keyboard.unset_grab(self);
        }
        if let Some(pointer) = self.seat.get_pointer()
            && pointer.is_grabbed()
            && (pointer.has_grab(serial) || pointer.has_grab(previous))
        {
            let time = self.input.time_ms();
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
        let wanted = self.input.keyboard_focus.clone().filter(|s| s.is_alive());
        if keyboard.current_focus().map(|f| f.0) != wanted {
            keyboard.set_focus(self, wanted.map(Into::into), SERIAL_COUNTER.next_serial());
        }
        self.update_pointer_focus();
    }

    /// `surface` (a window or a layer surface) was unmapped: its popups are
    /// dismissed (`popup_done`; xdg-shell has no popup of an unmapped
    /// parent), and a grab of them ends now, not when the client gets round
    /// to destroying them. Children are told before their parents: the popups still held back
    /// (the deepest first), then smithay's tree, which dismisses each
    /// popup's children before it.
    pub(crate) fn popups_parent_unmapped(&mut self, surface: &WlSurface) {
        let mut held: Vec<PopupSurface> = self
            .deferred_popups
            .iter()
            .filter(|p| p.alive() && popup_root(p.wl_surface()).as_ref() == Some(surface))
            .cloned()
            .collect();
        held.sort_by_key(|p| std::cmp::Reverse(popup_depth(p.wl_surface())));
        for popup in &held {
            popup.send_popup_done();
        }
        self.deferred_popups.retain(|p| !held.contains(p));
        if let Some(mut grab) = self.input.popup_grab.clone()
            && grab.keyboard_grab_start_data().focus.as_ref().map(|f| &f.0) == Some(surface)
        {
            grab.ungrab(PopupUngrabStrategy::All);
            self.end_popup_grab(grab);
        }
        let popups: Vec<PopupKind> = smithay::desktop::PopupManager::popups_for_surface(surface)
            .map(|(popup, _)| popup)
            .collect();
        for popup in popups {
            let _ = smithay::desktop::PopupManager::dismiss_popup(surface, &popup);
        }
    }

    /// The debug state's invariant: a popup grab that holds the keyboard
    /// has a live popup, and the keyboard is on it.
    pub(crate) fn popup_grab_consistent(&self) -> bool {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return true;
        };
        match &self.input.popup_grab {
            Some(grab) => {
                !grab.has_ended()
                    && grab
                        .current_grab()
                        .is_some_and(|f| f.0.is_alive() && self.popup_known(&f.0))
            }
            // A keyboard grabbed with no popup grab is an input method's.
            None => {
                use smithay::wayland::input_method::InputMethodSeat;
                !keyboard.is_grabbed() || self.seat.input_method().keyboard_grabbed()
            }
        }
    }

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
        if let Some(geometry) = self.x11_detached_popup(popup) {
            popup.with_pending_state(|state| state.geometry = geometry);
            return;
        }
        let Some(target) = self.popup_constraint(popup) else {
            return;
        };
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }

    /// Where an X11 window that places itself goes, when xwayland-satellite
    /// made it a popup (see the module documentation): the geometry of the
    /// popup relative to its parent, or `None` for every other popup.
    fn x11_detached_popup(&self, popup: &PopupSurface) -> Option<Rectangle<i32, Logical>> {
        let satellite = self.clients.xwayland.as_ref()?.pid()?;
        let client = popup.wl_surface().client()?;
        if client.get_credentials(&self.display_handle).ok()?.pid != satellite as i32 {
            return None;
        }
        let parent = popup.get_parent_surface()?;
        if get_role(&parent) != Some(XDG_TOPLEVEL_ROLE) {
            return None;
        }
        let node = self
            .scene
            .node_for_surface(&parent)
            .and_then(|id| self.scene.node(id))?;
        let positioner = popup.with_pending_state(|state| state.positioner);
        // The satellite anchors at its parent's top-left corner in X, with
        // the parent's X size as the anchor rectangle: an offset that keeps
        // the popup near that rectangle is a menu, a tooltip, a list.
        let wanted = Rectangle::new(positioner.offset, positioner.rect_size);
        let mut near = positioner.anchor_rect;
        near.loc -= (X11_NEAR, X11_NEAR).into();
        near.size += (2 * X11_NEAR, 2 * X11_NEAR).into();
        if wanted.overlaps(near) {
            return None;
        }
        // In X the parent is at the corner of its output.
        let parent_output = self
            .scene
            .output_for_rect(crate::state::node_rect(&self.scene, node))
            .or_else(|| self.scene.primary_output())?;
        let at = crate::output::logical_area(parent_output).loc + positioner.offset;
        let size = positioner.rect_size;
        let rect = [
            f64::from(at.x),
            f64::from(at.y),
            f64::from(size.w),
            f64::from(size.h),
        ];
        let output = self.scene.output_for_rect(rect).unwrap_or(parent_output);
        let area = crate::output::logical_area(output);
        let x = at.x.clamp(
            area.loc.x,
            (area.loc.x + area.size.w - size.w).max(area.loc.x),
        );
        let y = at.y.clamp(
            area.loc.y,
            (area.loc.y + area.size.h - size.h).max(area.loc.y),
        );
        let mut loc = smithay::utils::Point::<i32, Logical>::from((x, y));
        loc -= self.drawn_origin(node);
        loc -= get_popup_toplevel_coords(&PopupKind::Xdg(popup.clone()));
        tracing::debug!(
            "an X11 popup away from its parent: at {x},{y} as it asked, not from its parent"
        );
        Some(Rectangle::new(loc, size))
    }

    /// The constraint rectangle of a popup, relative to its parent's window
    /// geometry.
    fn popup_constraint(&self, popup: &PopupSurface) -> Option<Rectangle<i32, Logical>> {
        let kind = PopupKind::Xdg(popup.clone());
        let root = popup_root(popup.wl_surface())?;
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
        // Its parents must lead somewhere by now.
        let Some(root) = popup_root(surface.wl_surface()) else {
            tracing::debug!(
                ?serial,
                "a popup grab before the popup has a root: dismissed"
            );
            surface.send_popup_done();
            return;
        };
        if let Some(layer) = self.exclusive_keyboard_layer()
            && root != layer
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
        // A look's or a plugin's popup: only as `input::rights` allows.
        let held = crate::input::rights::held(surface.wl_surface());
        if held {
            let parent = popup_parent(surface.wl_surface()).unwrap_or_else(|| root.clone());
            if let Err(why) = self.held_popup_grab(&parent, &root, serial) {
                tracing::debug!(
                    ?serial,
                    "a look's or plugin's popup grab: dismissed ({why})"
                );
                surface.send_popup_done();
                return;
            }
        }
        let kind = PopupKind::Xdg(surface.clone());
        let held_root = root.clone();
        let mut grab = match self.popups.grab_popup(root.into(), kind, &seat, serial) {
            Ok(grab) => grab,
            Err(err) => {
                tracing::debug!("popup grab denied: {err:?}");
                surface.send_popup_done();
                return;
            }
        };
        // The seat's current grabs must be this chain's (or the press's).
        let previous = grab.previous_serial().unwrap_or(serial);
        let keyboard = seat.get_keyboard();
        let pointer = seat.get_pointer();
        let foreign_keyboard = keyboard
            .as_ref()
            .is_some_and(|k| k.is_grabbed() && !(k.has_grab(serial) || k.has_grab(previous)));
        let foreign_pointer = pointer
            .as_ref()
            .is_some_and(|p| p.is_grabbed() && !(p.has_grab(serial) || p.has_grab(previous)));
        if foreign_keyboard || foreign_pointer {
            grab.ungrab(PopupUngrabStrategy::All);
            return;
        }
        // The pointer's grab first: the popup pointer grab it replaces (the
        // parent's, for a nested grab) lets go of the keyboard grab of its
        // serial when it is unset (smithay's `PopupPointerGrab::unset`). A
        // nested grab asked with the same serial as its parent's (a submenu
        // opened by a hover, asked with the press that opened the menu) then
        // lost the keyboard grab just set: the whole chain was left without
        // a grab while its popups stayed open.
        if let Some(pointer) = pointer {
            pointer.set_grab(self, PopupPointerGrab::new(&grab), serial, Focus::Keep);
        }
        if let Some(keyboard) = keyboard {
            // Known before the popup is entered: a look's or a plugin's
            // popup hears keys only within the grab limen let begin
            // (`input::rights`).
            self.input.popup_grab = Some(grab.clone());
            self.grab_began(held.then_some(&held_root));
            keyboard.set_focus(self, grab.current_grab(), serial);
            keyboard.set_grab(self, PopupKeyboardGrab::new(&grab), serial);
        }
    }
}
