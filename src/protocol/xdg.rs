//! xdg-shell (toplevels, popups) and xdg-decoration. Popup placement and
//! grabs are in `protocol::popup`.

use smithay::{
    delegate_xdg_decoration,
    desktop::Window,
    reexports::{
        wayland_protocols::xdg::{
            decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
            shell::server::{
                xdg_popup::{self, XdgPopup},
                xdg_positioner::{self, XdgPositioner},
                xdg_surface::{self, XdgSurface},
                xdg_toplevel::{self, XdgToplevel},
                xdg_wm_base::{self, XdgWmBase},
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource, delegate_dispatch,
            delegate_global_dispatch,
            protocol::{wl_output, wl_seat, wl_surface::WlSurface},
        },
    },
    utils::Serial,
    wayland::{
        compositor::{add_pre_commit_hook, with_states},
        shell::xdg::{
            PopupSurface, PositionerState, ToplevelSurface, XdgPositionerUserData, XdgShellHandler,
            XdgShellState, XdgShellSurfaceUserData, XdgSurfaceUserData, XdgWmBaseUserData,
            decoration::XdgDecorationHandler,
        },
    },
};

use super::compositor::COORDINATE_LIMIT;
use crate::{Limen, protocol::wm::WindowRequest, state::initial_toplevel_states};

/// The configure the protocol asks for in reply to a state request, unless
/// the client has left [`MAX_PENDING_CONFIGURES`](super::limits::MAX_PENDING_CONFIGURES)
/// unacked (smithay keeps each one until it is acked).
fn reply_configure(surface: &ToplevelSurface) {
    if !surface.is_initial_configure_sent() {
        return;
    }
    let pending = with_states(surface.wl_surface(), |states| {
        states
            .data_map
            .get::<smithay::wayland::shell::xdg::XdgToplevelSurfaceData>()
            .map_or(0, |d| d.lock().unwrap().pending_configures().len())
    });
    if pending < super::limits::MAX_PENDING_CONFIGURES {
        super::wm::proposals::send_configure(surface);
    }
}

/// Marks a surface that has the window's pre-commit hook.
struct WindowPreCommitHook;

impl XdgShellHandler for Limen {
    fn xdg_shell_state(&mut self) -> &mut XdgShellState {
        &mut self.xdg_shell_state
    }

    fn new_toplevel(&mut self, surface: ToplevelSurface) {
        if self.fallback_placement && !self.kiosk && !self.wm.is_bound() {
            surface.with_pending_state(initial_toplevel_states);
        }
        // A commit with a new size waits for the window manager. Once per
        // surface: a surface whose toplevel is destroyed may get a new one,
        // and hooks are never removed.
        let first = with_states(surface.wl_surface(), |states| {
            states
                .data_map
                .insert_if_missing_threadsafe(|| WindowPreCommitHook)
        });
        if first {
            add_pre_commit_hook::<Limen, _>(surface.wl_surface(), |state, _, surface| {
                // Window animations first: the surface still shows what it
                // showed (`crate::window_effects`).
                state.effects_pre_commit(surface);
                state.window_pre_commit(surface)
            });
        }
        self.scene.add_toplevel(Window::new_wayland_window(surface));
        // Placed before its initial configure, or at the end of the
        // dispatch.
        self.windows_changed_later();
    }

    fn toplevel_destroyed(&mut self, surface: ToplevelSurface) {
        if let Some(id) = self.scene.node_for_surface(surface.wl_surface()) {
            // Its picture for the close animation, if there is one.
            self.start_close_effect(id, None);
            self.scene.remove(id);
            if self.input.wm_focus == crate::input::FocusTarget::Window(id) {
                self.input.wm_focus = crate::input::FocusTarget::None;
            }
            self.refresh_keyboard_focus();
            self.windows_changed_later();
            self.mark_changed();
        }
    }

    fn move_request(&mut self, surface: ToplevelSurface, _seat: wl_seat::WlSeat, serial: Serial) {
        if !self.interactive_request_allowed(&surface, serial) {
            return;
        }
        let at = self.drag_start();
        self.toplevel_request(&surface, WindowRequest::Move(at));
    }

    fn resize_request(
        &mut self,
        surface: ToplevelSurface,
        _seat: wl_seat::WlSeat,
        serial: Serial,
        edges: xdg_toplevel::ResizeEdge,
    ) {
        if !self.interactive_request_allowed(&surface, serial) {
            return;
        }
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
        reply_configure(&surface);
    }

    fn unmaximize_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::Unmaximize);
        reply_configure(&surface);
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
        reply_configure(&surface);
    }

    fn unfullscreen_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::ExitFullscreen);
        reply_configure(&surface);
    }

    fn minimize_request(&mut self, surface: ToplevelSurface) {
        self.toplevel_request(&surface, WindowRequest::Minimize);
    }

    fn new_popup(&mut self, surface: PopupSurface, positioner: PositionerState) {
        // smithay takes any xdg_surface as the parent, also the popup's own
        // or one without a role yet (which may become a popup of this one):
        // walking up such a chain to the root never ends. A chain that
        // reaches a popup without a parent yet is judged at the first
        // commit (`get_popup` of a layer surface or of the window manager
        // gives that popup its parent later).
        if let super::popup::PopupChain::Invalid(why) =
            super::popup::popup_chain(surface.wl_surface())
        {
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
        self.track_xdg_popup(surface);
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
        // A grab ends with its last popup, in this request's handling, not
        // after the dispatch (found in a soak run).
        self.popup_gone();
    }

    fn grab(&mut self, surface: PopupSurface, seat: wl_seat::WlSeat, serial: Serial) {
        // See `protocol::popup`.
        self.popup_grab(surface, seat, serial);
    }
}

impl Limen {
    /// `move` and `resize` name the press that starts them: one of the
    /// latest presses delivered to this client, not while locked.
    /// Others are ignored, as the protocol allows.
    fn interactive_request_allowed(&self, surface: &ToplevelSurface, serial: Serial) -> bool {
        use smithay::reexports::wayland_server::Resource;
        let own = surface
            .wl_surface()
            .client()
            .is_some_and(|c| self.clients.is_press_for(serial, &c.id()));
        if !own || self.scene.lock.is_locked() {
            tracing::debug!(
                ?serial,
                "an interactive move or resize without a press of its client: ignored"
            );
            return false;
        }
        true
    }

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
            super::wm::proposals::send_pending_configure(toplevel);
        }
    }
}

/// Posts an `xdg_wm_base` error for the client of `surface` (smithay keeps
/// which xdg_wm_base an xdg_surface came from to itself; any of the
/// client's will do: the error ends the client).
pub(crate) fn post_on_wm_base(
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

/// Positions and sizes of the positioner, the window geometry and the
/// size limits pass through here before smithay sees them: smithay makes
/// `Size`s of them as they come (a negative one is a debug assertion) and
/// adds them up when it places a popup (edges near `i32::MAX` overflow).
/// Sizes the protocol forbids get its error; the others are clamped to
/// [`COORDINATE_LIMIT`].
fn clamp(v: i32) -> i32 {
    v.clamp(-COORDINATE_LIMIT, COORDINATE_LIMIT)
}

impl Dispatch<XdgPositioner, XdgPositionerUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &XdgPositioner,
        request: xdg_positioner::Request,
        data: &XdgPositionerUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use xdg_positioner::Request;
        let request = match request {
            Request::SetSize { width, height } if width > 0 && height > 0 => Request::SetSize {
                width: clamp(width),
                height: clamp(height),
            },
            Request::SetAnchorRect {
                x,
                y,
                width,
                height,
            } if width >= 0 && height >= 0 => Request::SetAnchorRect {
                x: clamp(x),
                y: clamp(y),
                // A zero size is allowed (smithay refuses it).
                width: clamp(width).max(1),
                height: clamp(height).max(1),
            },
            Request::SetOffset { x, y } => Request::SetOffset {
                x: clamp(x),
                y: clamp(y),
            },
            Request::SetParentSize {
                parent_width,
                parent_height,
            } => Request::SetParentSize {
                parent_width: clamp(parent_width).max(0),
                parent_height: clamp(parent_height).max(0),
            },
            other => other,
        };
        <XdgShellState as Dispatch<XdgPositioner, XdgPositionerUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }
}

impl Dispatch<XdgSurface, XdgSurfaceUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &XdgSurface,
        request: xdg_surface::Request,
        data: &XdgSurfaceUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use xdg_surface::Request;
        let request = match request {
            Request::SetWindowGeometry { width, height, .. } if width <= 0 || height <= 0 => {
                resource.post_error(
                    xdg_surface::Error::InvalidSize,
                    "the window geometry must have a size",
                );
                return;
            }
            Request::SetWindowGeometry {
                x,
                y,
                width,
                height,
            } => Request::SetWindowGeometry {
                x: clamp(x),
                y: clamp(y),
                width: clamp(width),
                height: clamp(height),
            },
            other => other,
        };
        <XdgShellState as Dispatch<XdgSurface, XdgSurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &XdgSurface,
        data: &XdgSurfaceUserData,
    ) {
        <XdgShellState as Dispatch<XdgSurface, XdgSurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

impl Dispatch<XdgToplevel, XdgShellSurfaceUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &XdgToplevel,
        request: xdg_toplevel::Request,
        data: &XdgShellSurfaceUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use xdg_toplevel::Request;
        let request = match request {
            Request::SetMaxSize { width, height } | Request::SetMinSize { width, height }
                if width < 0 || height < 0 =>
            {
                resource.post_error(
                    xdg_toplevel::Error::InvalidSize,
                    "a size limit cannot be negative",
                );
                return;
            }
            Request::SetMaxSize { width, height } => Request::SetMaxSize {
                width: clamp(width),
                height: clamp(height),
            },
            Request::SetMinSize { width, height } => Request::SetMinSize {
                width: clamp(width),
                height: clamp(height),
            },
            other => other,
        };
        <XdgShellState as Dispatch<XdgToplevel, XdgShellSurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &XdgToplevel,
        data: &XdgShellSurfaceUserData,
    ) {
        <XdgShellState as Dispatch<XdgToplevel, XdgShellSurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

/// `xdg_popup.destroy` of a popup that still has popups of its own is
/// `xdg_wm_base.not_the_topmost_popup`: children go first (smithay drops
/// them from its tree with their parent and leaves their grab in place).
impl Dispatch<XdgPopup, XdgShellSurfaceUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &XdgPopup,
        request: xdg_popup::Request,
        data: &XdgShellSurfaceUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let xdg_popup::Request::Destroy = request
            && let Some(popup) = state.xdg_shell_state.get_popup(resource)
            && state.has_live_child_popup(popup.wl_surface())
        {
            post_on_wm_base(
                dh,
                popup.wl_surface(),
                xdg_wm_base::Error::NotTheTopmostPopup,
                "xdg_popup was destroyed while it was not the topmost popup",
            );
        }
        <XdgShellState as Dispatch<XdgPopup, XdgShellSurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &XdgPopup,
        data: &XdgShellSurfaceUserData,
    ) {
        <XdgShellState as Dispatch<XdgPopup, XdgShellSurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

// smithay's `delegate_xdg_shell!`, without the positioner, xdg_surface,
// xdg_toplevel and xdg_popup (above).
delegate_global_dispatch!(Limen: [XdgWmBase: ()] => XdgShellState);
delegate_dispatch!(Limen: [XdgWmBase: XdgWmBaseUserData] => XdgShellState);
delegate_xdg_decoration!(Limen);
