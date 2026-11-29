//! xdg-shell (toplevels, popups) and xdg-decoration. Popup placement and
//! grabs are in `protocol::popup`.

use smithay::{
    delegate_xdg_decoration, delegate_xdg_shell,
    desktop::{PopupKind, Window},
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::{
                xdg_toplevel,
                xdg_wm_base::{self, XdgWmBase},
            },
        },
        wayland_server::{
            DisplayHandle, Resource,
            protocol::{wl_output, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::Serial,
    wayland::{
        compositor::{add_pre_commit_hook, get_role, with_states},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XDG_POPUP_ROLE, XDG_TOPLEVEL_ROLE,
            XdgPopupSurfaceData, XdgShellHandler, XdgShellState, decoration::XdgDecorationHandler,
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
        let at = self.drag_start();
        self.toplevel_request(&surface, WindowRequest::Move(at));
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
        let at = self.drag_start();
        self.toplevel_request(&surface, WindowRequest::Resize(bits, at));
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
        output: Option<wl_output::WlOutput>,
    ) {
        // The window manager hears which output the client chose, when it
        // is one of the layout's.
        let output = output
            .as_ref()
            .and_then(smithay::output::Output::from_resource)
            .filter(|o| self.scene.has_output(o));
        self.toplevel_request(&surface, WindowRequest::Fullscreen(output));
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
        // smithay takes any xdg_surface as the parent, also the popup's own
        // or one without a role yet (which may become a popup of this one):
        // walking up such a chain to the root never ends.
        if let Err(why) = popup_parent_problem(&surface) {
            post_on_wm_base(
                &self.display_handle,
                surface.wl_surface(),
                xdg_wm_base::Error::InvalidPopupParent,
                why,
            );
            return;
        }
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

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        // See `protocol::popup`.
        self.popup_grab(surface, seat, serial);
    }
}

impl Limen {
    fn toplevel_request(&mut self, surface: &ToplevelSurface, request: WindowRequest) {
        if let Some(id) = self.scene.node_for_surface(surface.wl_surface()) {
            self.wm_window_request(id, request);
        }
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

/// The deepest chain of popups: far more than any menu has.
pub const MAX_POPUP_DEPTH: usize = 64;

/// Why a popup's parent cannot be one: the popup itself, a surface that is
/// no toplevel or popup (yet), or a chain of parents that loops or does not
/// end within [`MAX_POPUP_DEPTH`]. A parent's role is fixed once it has
/// one, so with this rule the parents of popups always lead to a root.
fn popup_parent_problem(popup: &PopupSurface) -> Result<(), &'static str> {
    let Some(parent) = popup.get_parent_surface() else {
        return Ok(());
    };
    if &parent == popup.wl_surface() {
        return Err("a popup cannot be its own parent");
    }
    let mut at = parent;
    for _ in 0..MAX_POPUP_DEPTH {
        match get_role(&at) {
            Some(XDG_TOPLEVEL_ROLE) => return Ok(()),
            Some(XDG_POPUP_ROLE) => {}
            _ => return Err("the parent of a popup must be a toplevel or a popup"),
        }
        let next = with_states(&at, |states| {
            states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .and_then(|d| d.lock().unwrap().parent.clone())
        });
        match next {
            None => return Ok(()),
            Some(next) if &next == popup.wl_surface() => {
                return Err("the parents of the popup form a loop");
            }
            Some(next) => at = next,
        }
    }
    Err("popups nested too deep")
}

/// Posts an `xdg_wm_base` error for the client of `surface` (smithay keeps
/// which xdg_wm_base an xdg_surface came from to itself; any of the
/// client's will do: the error ends the client).
fn post_on_wm_base(
    dh: &DisplayHandle,
    surface: &WlSurface,
    error: xdg_wm_base::Error,
    message: &str,
) {
    let Some(client) = surface.client() else {
        return;
    };
    let mut found = None;
    let _ = dh.backend_handle().with_all_objects_for(client.id(), |id| {
        if found.is_none() && id.interface().name == "xdg_wm_base" {
            found = Some(id);
        }
    });
    match found.and_then(|id| XdgWmBase::from_id(dh, id).ok()) {
        Some(wm_base) => wm_base.post_error(error, message.to_string()),
        None => client.kill(
            dh,
            smithay::reexports::wayland_server::backend::protocol::ProtocolError {
                code: error as u32,
                object_id: 1,
                object_interface: "wl_display".into(),
                message: message.into(),
            },
        ),
    }
}

delegate_xdg_shell!(Limen);
delegate_xdg_decoration!(Limen);
