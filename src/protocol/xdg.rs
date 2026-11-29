//! xdg-shell (toplevels, minimal popups) and xdg-decoration.

use smithay::{
    delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{PopupKind, Window, find_popup_root_surface, get_popup_toplevel_coords},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::xdg_toplevel,
        },
        wayland_server::protocol::{wl_output, wl_seat},
    },
    utils::Serial,
    wayland::{
        compositor::add_pre_commit_hook,
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgShellHandler, XdgShellState,
            decoration::XdgDecorationHandler,
        },
    },
};

use crate::{Limen, protocol::wm::WindowRequest, state::initial_toplevel_states};

impl XdgShellHandler for Limen {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        if self.fallback_placement && !self.wm.is_bound() {
            surface.with_pending_state(initial_toplevel_states);
        }
        // A commit with a new size waits for the window manager.
        add_pre_commit_hook::<Limen, _>(surface.wl_surface(), |state, _, surface| {
            state.window_pre_commit(surface)
        });
        self.scene.add_toplevel(Window::new_wayland_window(surface));
        self.windows_changed();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.scene.node_for_surface(surface.wl_surface()) {
            self.scene.remove(id);
            if self.input.wm_focus == crate::input::FocusTarget::Window(id) {
                self.input.wm_focus = crate::input::FocusTarget::None;
            }
            self.refresh_keyboard_focus();
            self.windows_changed();
            self.mark_changed();
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        self.toplevel_request(&surface, WindowRequest::Move);
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        _serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        // xdg edges to limen_window_v1.edges (top 1, bottom 2, left 4, right 8).
        use xdg_toplevel::ResizeEdge as E;
        let bits = match edges {
            E::Top => 1,
            E::Bottom => 2,
            E::Left => 4,
            E::Right => 8,
            E::TopLeft => 1 | 4,
            E::TopRight => 1 | 8,
            E::BottomLeft => 2 | 4,
            E::BottomRight => 2 | 8,
            _ => return,
        };
        self.toplevel_request(&surface, WindowRequest::Resize(bits));
    }

    fn maximize_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::Maximize);
        // The configure the protocol requires in reply; the window manager
        // decides the states.
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::Unmaximize);
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn fullscreen_request(
        &mut self,
        surface: ToplevelSurface,
        _output: Option<wl_output::WlOutput>,
    ) {
        self.toplevel_request(&surface, WindowRequest::Fullscreen);
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::ExitFullscreen);
        if surface.is_initial_configure_sent() {
            surface.send_configure();
        }
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::Minimize);
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        if let Err(err) = self.popups.track_popup(PopupKind::Xdg(surface)) {
            tracing::warn!("cannot track popup: {err}");
        }
    }

    fn reposition_request(
        &mut self,
        surface: PopupSurface,
        positioner: PositionerState,
        token: u32,
    ) {
        surface.with_pending_state(|state| {
            state.geometry = positioner.get_geometry();
            state.positioner = positioner;
        });
        self.unconstrain_popup(&surface);
        surface.send_repositioned(token);
    }

    fn popup_destroyed(&mut self, _surface: PopupSurface) {
        self.mark_changed();
    }

    fn grab(&mut self, _surface: PopupSurface, _seat: wl_seat::WlSeat, _serial: Serial) {
        // Popup grabs need input devices; there are none yet.
    }
}

impl Limen {
    fn toplevel_request(&mut self, surface: &ToplevelSurface, request: WindowRequest) {
        if let Some(id) = self.scene.node_for_surface(surface.wl_surface()) {
            self.wm_window_request(id, request);
        }
    }

    /// Keeps a popup inside the output, relative to its root: a window's
    /// geometry, or the origin of a decoration or shell surface of the
    /// window manager (`get_popup`). A popup without a parent yet is placed
    /// when it gets one.
    pub(crate) fn unconstrain_popup(&self, popup: &PopupSurface) {
        let kind = PopupKind::Xdg(popup.clone());
        let Ok(root) = find_popup_root_surface(&kind) else {
            return;
        };
        let origin = if let Some(node) = self
            .scene
            .node_for_surface(&root)
            .and_then(|id| self.scene.node(id))
        {
            node.geometry().loc
        } else if let Some((window, decoration)) = self.scene.decoration_for_surface(&root) {
            let Some(node) = self.scene.node(window) else {
                return;
            };
            let offset = node
                .decorations
                .iter()
                .find(|d| d.id == decoration)
                .map_or_else(Default::default, |d| d.offset);
            node.geometry().loc + offset
        } else if let Some(shell) = self
            .scene
            .shell_for_surface(&root)
            .and_then(|id| self.scene.shell(id))
        {
            let [x, y] = shell.props.position.value();
            (x.round() as i32, y.round() as i32).into()
        } else {
            return;
        };
        let mut target = self.scene.output_area;
        target.loc -= get_popup_toplevel_coords(&kind);
        target.loc -= origin;
        popup.with_pending_state(|state| {
            state.geometry = state.positioner.get_unconstrained_geometry(target);
        });
    }
}

/// xdg-decoration: what the client prefers goes to the window manager as a
/// hint; the window manager decides the mode (`set_decoration_mode`).
/// Without a window manager, limen asks for server-side decorations.
impl XdgDecorationHandler for Limen {
    fn new_decoration(&mut self, toplevel: ToplevelSurface) {
        self.decoration_hint(&toplevel, 3);
    }

    fn request_mode(&mut self, toplevel: ToplevelSurface, mode: DecorationMode) {
        let hint = match mode {
            DecorationMode::ClientSide => 1,
            DecorationMode::ServerSide => 2,
            _ => 3,
        };
        self.decoration_hint(&toplevel, hint);
    }

    fn unset_mode(&mut self, toplevel: ToplevelSurface) {
        self.decoration_hint(&toplevel, 3);
    }
}

impl Limen {
    fn decoration_hint(&mut self, toplevel: &ToplevelSurface, hint: u32) {
        let Some(id) = self.scene.node_for_surface(toplevel.wl_surface()) else {
            return;
        };
        self.scene.node_mut(id).unwrap().decoration_hint = hint;
        self.apply_decoration_mode(id);
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
    }
}

delegate_xdg_shell!(Limen);
delegate_xdg_decoration!(Limen);
