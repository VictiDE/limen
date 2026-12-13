//! `wlr-foreign-toplevel-management-unstable-v1`: the windows for taskbars
//! and docks (waybar's taskbar, `wlrctl`, `lswt`, scaena's `window`
//! service), with what they may ask of a window.
//!
//! - The windows are the mapped toplevels, the same set and the same title
//!   and app id as `ext-foreign-toplevel-list-v1` (`capture::source`), both
//!   brought in step with the scene after every dispatch.
//! - A window the window manager marked secret (`limen_window_v1.set_secret`:
//!   a password manager's, a private browsing window, a password prompt) is
//!   told with an empty title, in both protocols, to every client: what it
//!   shows is nobody's business but the window manager's, which has its
//!   own protocol. Its app id is kept: it says which program it is, not
//!   what it shows, and docks need it for the icon. A window is marked in
//!   the update that first places it, so while a window manager is bound,
//!   a window it has not placed yet is told with an empty title too (it is
//!   not shown either). A window that becomes secret later, by a title it
//!   takes then (a rule on the title), was told that title until the
//!   window manager's next update.
//! - States: `activated` is the window shown as activated (keyboard focus,
//!   `InputState::activated`); `maximized`, `fullscreen` and `minimized`
//!   are the window manager's (`limen_window_v1.set_states`, the minimized
//!   bit of capability `toplevel_management`).
//! - Outputs: the output a window is confined to (`limen_node_v1.set_output`),
//!   else the outputs its target box meets, else the nearest one; none
//!   before it is placed. Entered and left per `wl_output` the client bound.
//! - Requests reach the window manager as `limen_window_v1.taskbar_request`
//!   once it enabled `toplevel_management` (what the person asked: metator
//!   runs the actions its bindings run, by its own rules); before that, as
//!   the window's own would (`WindowRequest`): maximize, unmaximize,
//!   fullscreen (on an output of the layout, if named), exit fullscreen,
//!   minimize, and activation, which also brings back a minimized window
//!   (`unset_minimized`), with `close` passed to the window as the window
//!   manager's close is. `set_rectangle` is accepted and unused.
//! - Who may bind: not sandboxed clients (`security::may_see`): the list
//!   says what every window is and lets the client act on all of them.
//!
//! Nothing is done per dispatch while no client holds a manager.

use smithay::{
    output::Output,
    reexports::{
        wayland_protocols_wlr::foreign_toplevel::v1::server::{
            zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
            zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientId, GlobalId},
            protocol::wl_output::WlOutput,
        },
    },
};

use crate::{
    Limen,
    protocol::wm::WindowRequest,
    scene::{NodeId, Placement},
};

/// The version limen serves: `parent` (3) and the fullscreen requests (2).
const VERSION: u32 = 3;

/// The window manager's state bits limen passes on (`limen_window_v1.states`).
const MAXIMIZED: u32 = 1;
const FULLSCREEN: u32 = 2;
const MINIMIZED: u32 = 128;

/// The global and the managers clients hold.
#[derive(Debug)]
pub struct ToplevelManagementState {
    _global: GlobalId,
    managers: Vec<Manager>,
}

#[derive(Debug)]
struct Manager {
    object: ZwlrForeignToplevelManagerV1,
    client: Client,
    /// `stop` was asked: `finished` was sent, no more toplevels.
    stopped: bool,
    handles: Vec<Handle>,
}

#[derive(Debug)]
struct Handle {
    node: NodeId,
    object: ZwlrForeignToplevelHandleV1,
    sent: Option<Facts>,
}

/// What a client was told about a window.
#[derive(Debug, Clone, PartialEq, Default)]
struct Facts {
    title: String,
    app_id: String,
    /// `zwlr_foreign_toplevel_handle_v1.state` values.
    states: Vec<u32>,
    /// The client's `wl_output`s the window is on.
    outputs: Vec<WlOutput>,
    parent: Option<NodeId>,
}

/// A handle's window.
#[derive(Debug)]
pub struct HandleData(NodeId);

impl ToplevelManagementState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            _global: dh.create_global::<Limen, ZwlrForeignToplevelManagerV1, ()>(VERSION, ()),
            managers: Vec::new(),
        }
    }

    /// Live managers (debug state).
    pub fn managers(&self) -> usize {
        self.managers.iter().filter(|m| !m.stopped).count()
    }
}

/// What a window is, before it is put per client.
struct Window {
    id: NodeId,
    title: String,
    app_id: String,
    states: Vec<u32>,
    outputs: Vec<Output>,
    parent: Option<NodeId>,
}

impl Limen {
    /// The title taskbars are told of a window (both toplevel protocols; see
    /// the module documentation): empty for a secret one, and for one a
    /// bound window manager has not placed yet.
    pub(crate) fn taskbar_title(&self, n: &crate::scene::ToplevelNode) -> String {
        if n.secret || (self.wm.is_bound() && n.placement == Placement::None) {
            return String::new();
        }
        n.title().unwrap_or_default()
    }

    /// The outputs a window is on, for taskbars (see the module documentation).
    pub(crate) fn window_outputs(&self, id: NodeId) -> Vec<Output> {
        let Some(node) = self.scene.node(id) else {
            return Vec::new();
        };
        if node.placement == Placement::None {
            return Vec::new();
        }
        let outputs = self.scene.outputs();
        if let Some(confine) = &node.props.confine
            && outputs.contains(&confine.output)
        {
            return vec![confine.output.clone()];
        }
        let [x, y] = node.props.position.target();
        let [w, h] = node.props.box_target(node.committed_size());
        let meets: Vec<Output> = outputs
            .iter()
            .filter(|o| {
                let a = crate::output::logical_area(o);
                let (ax, ay) = (f64::from(a.loc.x), f64::from(a.loc.y));
                let (aw, ah) = (f64::from(a.size.w), f64::from(a.size.h));
                x < ax + aw && x + w.max(1.0) > ax && y < ay + ah && y + h.max(1.0) > ay
            })
            .cloned()
            .collect();
        if !meets.is_empty() {
            return meets;
        }
        let (cx, cy) = (x + w / 2.0, y + h / 2.0);
        outputs
            .iter()
            .min_by(|a, b| {
                let d = |o: &Output| {
                    let r = crate::output::logical_area(o);
                    let px = cx.clamp(f64::from(r.loc.x), f64::from(r.loc.x + r.size.w));
                    let py = cy.clamp(f64::from(r.loc.y), f64::from(r.loc.y + r.size.h));
                    (px - cx).powi(2) + (py - cy).powi(2)
                };
                d(a).total_cmp(&d(b))
            })
            .cloned()
            .into_iter()
            .collect()
    }

    /// Brings every manager in step with the scene: new windows announced,
    /// gone ones closed, changes sent with `done`. Called after every
    /// dispatch; returns at once while no client holds a manager.
    pub(crate) fn toplevel_management_sync(&mut self) {
        let dh = self.display_handle.clone();
        let state = &mut self.toplevel_management;
        state.managers.retain(|m| !m.stopped && m.object.is_alive());
        if state.managers.is_empty() {
            return;
        }
        let windows: Vec<Window> = self
            .scene
            .toplevels()
            .filter(|n| n.mapped && n.toplevel().alive())
            .map(|n| {
                let wm = n.wm_states;
                let mut states = Vec::new();
                use zwlr_foreign_toplevel_handle_v1::State;
                if wm & MAXIMIZED != 0 {
                    states.push(State::Maximized as u32);
                }
                if wm & MINIMIZED != 0 {
                    states.push(State::Minimized as u32);
                }
                if self.input.activated == Some(n.id) {
                    states.push(State::Activated as u32);
                }
                if wm & FULLSCREEN != 0 {
                    states.push(State::Fullscreen as u32);
                }
                Window {
                    id: n.id,
                    title: self.taskbar_title(n),
                    app_id: n.app_id().unwrap_or_default(),
                    states,
                    outputs: Vec::new(),
                    parent: n
                        .toplevel()
                        .parent()
                        .and_then(|surface| self.scene.node_for_surface(&surface)),
                }
            })
            .collect();
        let windows: Vec<Window> = windows
            .into_iter()
            .map(|mut w| {
                w.outputs = self.window_outputs(w.id);
                w
            })
            .collect();
        for manager in &mut self.toplevel_management.managers {
            sync_manager(&dh, manager, &windows);
        }
    }
}

fn sync_manager(dh: &DisplayHandle, manager: &mut Manager, windows: &[Window]) {
    let client = manager.client.clone();
    // Gone windows first.
    manager.handles.retain(|h| {
        let alive = windows.iter().any(|w| w.id == h.node);
        if !alive && h.object.is_alive() {
            h.object.closed();
        }
        alive && h.object.is_alive()
    });
    // New ones, all made before any event, so a parent's handle exists.
    let version = manager.object.version();
    for window in windows {
        if manager.handles.iter().any(|h| h.node == window.id) {
            continue;
        }
        let Ok(object) = client.create_resource::<ZwlrForeignToplevelHandleV1, HandleData, Limen>(
            dh,
            version,
            HandleData(window.id),
        ) else {
            continue;
        };
        manager.object.toplevel(&object);
        manager.handles.push(Handle {
            node: window.id,
            object,
            sent: None,
        });
    }
    let parents: Vec<(NodeId, ZwlrForeignToplevelHandleV1)> = manager
        .handles
        .iter()
        .map(|h| (h.node, h.object.clone()))
        .collect();
    for window in windows {
        let Some(handle) = manager.handles.iter_mut().find(|h| h.node == window.id) else {
            continue;
        };
        let outputs: Vec<WlOutput> = window
            .outputs
            .iter()
            .flat_map(|o| o.client_outputs(&client).collect::<Vec<_>>())
            .collect();
        let now = Facts {
            title: window.title.clone(),
            app_id: window.app_id.clone(),
            states: window.states.clone(),
            outputs: outputs.clone(),
            parent: window.parent,
        };
        let first = handle.sent.is_none();
        let old = handle.sent.clone().unwrap_or_default();
        if old == now && !first {
            continue;
        }
        let object = &handle.object;
        if first || old.title != now.title {
            object.title(now.title.clone());
        }
        if first || old.app_id != now.app_id {
            object.app_id(now.app_id.clone());
        }
        for output in &outputs {
            if !old.outputs.contains(output) {
                object.output_enter(output);
            }
        }
        for gone in old.outputs.iter().filter(|o| !now.outputs.contains(o)) {
            if gone.is_alive() {
                object.output_leave(gone);
            }
        }
        if first || old.states != now.states {
            let states: Vec<u32> = now
                .states
                .iter()
                .copied()
                // `fullscreen` is a state from version 2.
                .filter(|s| {
                    version >= 2 || *s != zwlr_foreign_toplevel_handle_v1::State::Fullscreen as u32
                })
                .collect();
            let bytes: Vec<u8> = states.iter().flat_map(|s| s.to_ne_bytes()).collect();
            object.state(bytes);
        }
        if version >= 3 && (first || old.parent != now.parent) {
            let parent = now
                .parent
                .and_then(|p| parents.iter().find(|(id, _)| *id == p))
                .map(|(_, o)| o);
            object.parent(parent);
        }
        object.done();
        handle.sent = Some(now);
    }
}

impl GlobalDispatch<ZwlrForeignToplevelManagerV1, ()> for Limen {
    fn bind(
        state: &mut Self,
        _: &DisplayHandle,
        client: &Client,
        resource: New<ZwlrForeignToplevelManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        let object = data_init.init(resource, ());
        state.toplevel_management.managers.push(Manager {
            object,
            client: client.clone(),
            stopped: false,
            handles: Vec::new(),
        });
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "zwlr_foreign_toplevel_manager_v1")
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ZwlrForeignToplevelManagerV1,
        request: zwlr_foreign_toplevel_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Request::Stop = request
            && let Some(manager) = state
                .toplevel_management
                .managers
                .iter_mut()
                .find(|m| &m.object == resource)
            && !manager.stopped
        {
            manager.stopped = true;
            resource.finished();
        }
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &ZwlrForeignToplevelManagerV1, _: &()) {
        state
            .toplevel_management
            .managers
            .retain(|m| &m.object != resource);
    }
}

impl Dispatch<ZwlrForeignToplevelHandleV1, HandleData> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        resource: &ZwlrForeignToplevelHandleV1,
        request: zwlr_foreign_toplevel_handle_v1::Request,
        data: &HandleData,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Request;
        let id = data.0;
        // A window that went (or is not mapped) is asked nothing.
        let Some(node) = state.scene.node(id).filter(|n| n.mapped) else {
            return;
        };
        let minimized = node.wm_states & MINIMIZED != 0;
        use limen_protocols::window_management::server::{
            limen_window_manager_v1::Capabilities, limen_window_v1::TaskbarRequest as T,
        };
        // A window manager that enabled toplevel_management hears what
        // the person asked of the window, as such.
        if state.wm_enabled(Capabilities::ToplevelManagement) {
            let (asked, output) = match request {
                Request::Activate { .. } => (T::Activate, None),
                Request::Close => (T::Close, None),
                Request::SetMinimized => (T::Minimize, None),
                Request::UnsetMinimized => (T::Unminimize, None),
                Request::SetMaximized => (T::Maximize, None),
                Request::UnsetMaximized => (T::Unmaximize, None),
                Request::SetFullscreen { output } => (
                    T::Fullscreen,
                    output
                        .as_ref()
                        .and_then(Output::from_resource)
                        .filter(|o| state.scene.has_output(o)),
                ),
                Request::UnsetFullscreen => (T::Unfullscreen, None),
                Request::SetRectangle { width, height, .. } => {
                    if width < 0 || height < 0 {
                        resource.post_error(
                            zwlr_foreign_toplevel_handle_v1::Error::InvalidRectangle,
                            "negative width or height",
                        );
                    }
                    return;
                }
                _ => return,
            };
            state.wm_window_request(id, WindowRequest::Taskbar(asked.into(), output));
            return;
        }
        // Else as the window's own requests.
        match request {
            Request::SetMaximized => state.wm_window_request(id, WindowRequest::Maximize),
            Request::UnsetMaximized => state.wm_window_request(id, WindowRequest::Unmaximize),
            Request::SetMinimized => state.wm_window_request(id, WindowRequest::Minimize),
            // Brought back as an activation brings it back; a window that is
            // not minimized has nothing to come back from.
            Request::UnsetMinimized if minimized => {
                state.wm_window_request(id, WindowRequest::Activate)
            }
            Request::UnsetMinimized => {}
            Request::Activate { .. } => state.wm_window_request(id, WindowRequest::Activate),
            Request::Close => node.toplevel().send_close(),
            Request::SetRectangle { width, height, .. } => {
                if width < 0 || height < 0 {
                    resource.post_error(
                        zwlr_foreign_toplevel_handle_v1::Error::InvalidRectangle,
                        "negative width or height",
                    );
                }
            }
            Request::SetFullscreen { output } => {
                let output = output
                    .as_ref()
                    .and_then(Output::from_resource)
                    .filter(|o| state.scene.has_output(o));
                state.wm_window_request(id, WindowRequest::Fullscreen(output));
            }
            Request::UnsetFullscreen => state.wm_window_request(id, WindowRequest::ExitFullscreen),
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _: ClientId,
        resource: &ZwlrForeignToplevelHandleV1,
        _: &HandleData,
    ) {
        for manager in &mut state.toplevel_management.managers {
            manager.handles.retain(|h| &h.object != resource);
        }
    }
}
