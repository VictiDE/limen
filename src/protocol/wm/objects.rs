//! Requests on the objects of `limen_window_management_v1` other than the
//! manager: windows, nodes, decorations, shell surfaces, outputs, layers,
//! seats and bindings.
//!
//! Every valid request is accepted. Requests on objects of a window manager
//! that is gone, and on closed windows and layers, are ignored.

use std::sync::Mutex;

use limen_protocols::window_management::server::{
    limen_decoration_v1::{self, LimenDecorationV1},
    limen_gesture_binding_v1::{self, LimenGestureBindingV1},
    limen_key_binding_v1::{self, LimenKeyBindingV1},
    limen_layer_v1::{self, LimenLayerV1},
    limen_node_v1::{self, LimenNodeV1},
    limen_output_v1::{self, LimenOutputV1},
    limen_pointer_binding_v1::{self, LimenPointerBindingV1},
    limen_seat_v1::{self, LimenSeatV1},
    limen_shell_surface_v1::{self, LimenShellSurfaceV1},
    limen_view_v1::{self, LimenViewV1},
    limen_window_manager_v1::{self, LimenWindowManagerV1},
    limen_window_v1::{self, LimenWindowV1},
};
use smithay::{
    backend::renderer::utils::with_renderer_surface_state,
    reexports::wayland_protocols::xdg::shell::server::xdg_popup::XdgPopup,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, New, Resource, WEnum, backend::ClientId,
        protocol::wl_surface::WlSurface,
    },
    wayland::{
        compositor::{SurfaceAttributes, add_pre_commit_hook, get_role, give_role, with_states},
        shell::xdg::XdgPopupSurfaceData,
    },
};

use super::{
    GestureBinding, KeyBinding, PointerBinding, ShellEntry, SyncObject, SyncRequest, ViewEntry,
};
use crate::{
    Limen,
    input::FocusTarget,
    motion::{CubicBezier, Motion, Spring, Timed, property},
    scene::{NodeId, transaction::Op},
};

/// User data of most objects: the window manager session they belong to and
/// the scene node they stand for.
#[derive(Debug)]
pub struct ObjectData {
    pub session: u64,
    pub id: NodeId,
    /// For nodes: whether the requests so far put the position in direct
    /// mode (requests are checked against this, the scene follows at
    /// `update_finish`).
    direct: Mutex<bool>,
}

impl ObjectData {
    pub fn new(session: u64, id: NodeId) -> Self {
        Self {
            session,
            id,
            direct: Mutex::new(false),
        }
    }
}

#[derive(Debug)]
pub struct DecorationData {
    session: u64,
    window: NodeId,
    decoration: u64,
    surface: WlSurface,
}

#[derive(Debug)]
pub struct BindingData {
    session: u64,
    id: u64,
}

pub(crate) const DECORATION_ROLE: &str = "limen_decoration_v1";
pub(crate) const SHELL_SURFACE_ROLE: &str = "limen_shell_surface_v1";

/// A surface may get a window-manager role only if it has no role and no
/// buffer yet.
fn surface_is_fresh(surface: &WlSurface) -> bool {
    if get_role(surface).is_some() {
        return false;
    }
    let pending = with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceAttributes>()
            .pending()
            .buffer
            .is_some()
    });
    let current = with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false);
    !pending && !current
}

fn bits<T>(value: WEnum<T>, all: u32) -> u32
where
    T: Copy,
    u32: From<T>,
{
    match value {
        WEnum::Value(v) => u32::from(v) & all,
        WEnum::Unknown(v) => v & all,
    }
}

impl Limen {
    /// `get_popup` of a decoration or shell surface: `parent` becomes the
    /// parent of the xdg_popup, which was made without one. False if it has
    /// a parent already (a protocol error); an unknown popup is ignored.
    fn wm_parent_popup(&mut self, popup: &XdgPopup, parent: &WlSurface) -> bool {
        let Some(surface) = self.xdg_shell_state.get_popup(popup) else {
            return true;
        };
        let had_parent = with_states(surface.wl_surface(), |states| {
            let mut attributes = states
                .data_map
                .get::<XdgPopupSurfaceData>()
                .expect("an xdg_popup's surface has popup data")
                .lock()
                .unwrap();
            if attributes.parent.is_some() {
                return true;
            }
            attributes.parent = Some(parent.clone());
            false
        });
        if had_parent {
            return false;
        }
        // Placed again now that its parent is known; the popup manager
        // tracks it from its first commit.
        self.unconstrain_popup(&surface);
        true
    }

    fn wm_manager(&self, session: u64) -> Option<LimenWindowManagerV1> {
        self.wm.current(session).map(|s| s.manager.clone())
    }

    /// Whether a window's objects still take requests: the session is
    /// current and the window is not closed.
    pub(crate) fn wm_window_live(&self, session: u64, id: NodeId) -> bool {
        self.wm
            .current(session)
            .and_then(|s| s.window(id))
            .is_some_and(|w| !w.closed)
    }

    fn wm_node_live(&self, session: u64, id: NodeId) -> bool {
        let Some(s) = self.wm.current(session) else {
            return false;
        };
        s.window(id).is_some_and(|w| !w.closed)
            || s.shells.iter().any(|e| e.id == id)
            || s.groups.iter().any(|g| g.id == id)
            || s.views
                .iter()
                .any(|v| v.id == id && s.window(v.window).is_some_and(|w| !w.closed))
    }

    pub(super) fn wm_get_shell_surface(
        &mut self,
        session: u64,
        manager: &LimenWindowManagerV1,
        id: New<LimenShellSurfaceV1>,
        surface: WlSurface,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if !surface_is_fresh(&surface) || give_role(&surface, SHELL_SURFACE_ROLE).is_err() {
            let object = data_init.init(id, ObjectData::new(0, NodeId(0)));
            drop(object);
            manager.post_error(
                limen_window_manager_v1::Error::Role,
                "the surface already has a role or a buffer",
            );
            return;
        }
        if self.wm.current(session).is_none() {
            data_init.init(id, ObjectData::new(0, NodeId(0)));
            return;
        }
        let node = self.scene.add_shell(surface.clone());
        add_pre_commit_hook::<Limen, _>(&surface, |state, _, surface| {
            state.sync_pre_commit(surface)
        });
        let object = data_init.init(id, ObjectData::new(session, node));
        if let Some(s) = self.wm.current_mut(session) {
            s.shells.push(ShellEntry {
                id: node,
                object,
                node: None,
            });
        }
    }
}

impl Dispatch<LimenWindowV1, ObjectData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        window: &LimenWindowV1,
        request: limen_window_v1::Request,
        data: &ObjectData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_window_v1::Request;
        let (session, id) = (data.session, data.id);
        if matches!(request, Request::Destroy) {
            return;
        }
        if !state.wm_window_live(session, id) {
            // Closed or inert: ignored. New objects still need data.
            match request {
                Request::GetNode { id } => {
                    data_init.init(id, ObjectData::new(0, NodeId(0)));
                }
                Request::GetDecoration { id, surface, .. } => {
                    data_init.init(
                        id,
                        DecorationData {
                            session: 0,
                            window: NodeId(0),
                            decoration: 0,
                            surface,
                        },
                    );
                }
                Request::GetView { id } => {
                    data_init.init(id, ObjectData::new(0, NodeId(0)));
                }
                Request::GetEffects { id } => {
                    data_init.init(id, super::effects::EffectsData::new(0, NodeId(0)));
                }
                _ => {}
            }
            return;
        }
        match request {
            Request::SetDecorationMode { mode } => {
                if state.wm_check_update(session) {
                    let mode = match mode {
                        WEnum::Value(limen_window_v1::DecorationMode::Server) => 1,
                        _ => 0,
                    };
                    state.wm_push(session, Op::DecorationMode(id, mode));
                }
            }
            Request::Close => {
                if state.wm_check_update(session) {
                    state.wm_push(session, Op::Close(id));
                }
            }
            Request::ProposeSize {
                width,
                height,
                serial,
            } => {
                if width < 0 || height < 0 {
                    window.post_error(limen_window_v1::Error::InvalidSize, "negative size");
                } else if state.wm_check_update(session) {
                    state.wm_push(session, Op::ProposeSize(id, [width, height], serial));
                }
            }
            Request::SetStates { states } => {
                if state.wm_check_update(session) {
                    // 128, minimized: told to taskbars, never to the window
                    // (`xdg_states` leaves it out).
                    state.wm_push(session, Op::States(id, bits(states, 0xff)));
                }
            }
            Request::GetNode { id: new } => {
                let exists = state
                    .wm
                    .current(session)
                    .and_then(|s| s.window(id))
                    .is_some_and(|w| w.node.is_some());
                let node = data_init.init(new, ObjectData::new(session, id));
                if exists {
                    window.post_error(limen_window_v1::Error::NodeExists, "the window has a node");
                    return;
                }
                if let Some(entry) = state.wm.current_mut(session).and_then(|s| s.window_mut(id)) {
                    entry.node = Some(node);
                }
                state.wm_push(session, Op::NodeCreated(id));
            }
            Request::GetDecoration {
                id: new,
                surface,
                placement,
            } => {
                if !surface_is_fresh(&surface) || give_role(&surface, DECORATION_ROLE).is_err() {
                    data_init.init(
                        new,
                        DecorationData {
                            session: 0,
                            window: id,
                            decoration: 0,
                            surface,
                        },
                    );
                    if let Some(manager) = state.wm_manager(session) {
                        manager.post_error(
                            limen_window_manager_v1::Error::Role,
                            "the surface already has a role or a buffer",
                        );
                    }
                    return;
                }
                let above = matches!(
                    placement,
                    WEnum::Value(limen_decoration_v1::Placement::Above)
                );
                let decoration = state.scene.add_decoration(id, surface.clone(), above);
                add_pre_commit_hook::<Limen, _>(&surface, |state, _, surface| {
                    state.sync_pre_commit(surface)
                });
                data_init.init(
                    new,
                    DecorationData {
                        session,
                        window: id,
                        decoration,
                        surface,
                    },
                );
            }
            Request::SetSecret { secret } => {
                // At once, not with the update: a window made secret in the
                // update that first shows it is never sampled unmarked.
                if let Some(node) = state.scene.node_mut(id) {
                    node.secret = secret != 0;
                }
            }
            Request::SetTag { tag } => {
                if tag.len() > 1024 {
                    window.post_error(
                        limen_window_v1::Error::InvalidTag,
                        "a tag of more than 1024 bytes",
                    );
                } else if let Some(node) = state.scene.node_mut(id) {
                    node.tag = (!tag.is_empty()).then_some(tag);
                }
            }
            Request::GetView { id: new } => {
                let view = state.scene.add_view(id);
                data_init.init(new, ObjectData::new(session, view));
                if let Some(s) = state.wm.current_mut(session) {
                    s.views.push(ViewEntry {
                        id: view,
                        window: id,
                        node: None,
                    });
                }
            }
            Request::SetEffectHooks { hooks } => {
                if state.wm_check_update(session) {
                    state.wm_push(session, Op::EffectHooks(id, hooks));
                }
            }
            Request::EffectTransition { hook, dx, dy } => {
                let kind = match hook {
                    3 => crate::render::effects::EffectKind::Minimize,
                    4 => crate::render::effects::EffectKind::Restore,
                    5 => crate::render::effects::EffectKind::ToWorkspace,
                    _ => return,
                };
                state.effect_transition(id, kind, [dx.signum() as f32, dy.signum() as f32]);
            }
            Request::GetEffects { id: new } => {
                if !state.wm_get_effects(session, id) {
                    window.post_error(
                        limen_window_v1::Error::EffectsExist,
                        "the window has an effects object",
                    );
                    data_init.init(new, super::effects::EffectsData::new(0, NodeId(0)));
                    return;
                }
                data_init.init(new, super::effects::EffectsData::new(session, id));
            }
            Request::Destroy => {}
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenWindowV1,
        data: &ObjectData,
    ) {
        let alive = state
            .scene
            .node(data.id)
            .is_some_and(|n| n.toplevel().alive());
        let Some(s) = state.wm.current_mut(data.session) else {
            return;
        };
        if alive {
            // Destroyed before `closed`: the window stays, its node and
            // decorations are inert, and it is not announced again to this
            // window manager.
            if let Some(entry) = s.window_mut(data.id) {
                entry.closed = true;
            }
        } else {
            s.windows.retain(|w| w.id != data.id);
        }
    }
}

impl Dispatch<LimenNodeV1, ObjectData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        node: &LimenNodeV1,
        request: limen_node_v1::Request,
        data: &ObjectData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_node_v1::{Error, Request};
        let (session, id) = (data.session, data.id);
        if matches!(request, Request::Destroy) || !state.wm_node_live(session, id) {
            return;
        }
        if !state.wm_check_update(session) {
            return;
        }
        // Of a group only the position counts; the rest is accepted and
        // changes nothing.
        let group = state.scene.is_group(id);
        if group
            && !matches!(
                request,
                Request::SetPosition { .. }
                    | Request::SetMotionSpring { .. }
                    | Request::SetMotionTimed { .. }
                    | Request::SetMotionInstant { .. }
                    | Request::BeginDirect
                    | Request::SetDirectPosition { .. }
                    | Request::EndDirect { .. }
                    | Request::SetGroup { .. }
                    | Request::SetOutput { .. }
            )
        {
            return;
        }
        let op = match request {
            Request::SetPosition { x, y } => Op::Position(id, [f64::from(x), f64::from(y)]),
            Request::SetOutput { output, area } => {
                let confine = match output {
                    None => None,
                    Some(output) => {
                        let Some(d) = output.data::<ObjectData>() else {
                            return;
                        };
                        // The output this window manager's object stands
                        // for; one it no longer has confines to nothing.
                        let found = state
                            .wm
                            .current(session)
                            .and_then(|s| s.output_by_id(d.id.0));
                        let usable =
                            matches!(area, WEnum::Value(limen_node_v1::ConfineArea::UsableArea));
                        match found {
                            Some(output) => Some(crate::scene::node::Confine { output, usable }),
                            None => Some(crate::scene::node::Confine {
                                output: crate::output::detached_output(),
                                usable,
                            }),
                        }
                    }
                };
                Op::Confine(id, confine)
            }
            Request::SetGroup { group: target } => {
                let target = match target.as_ref().map(|t| t.data::<ObjectData>()) {
                    None => None,
                    Some(Some(d)) if d.session == session && state.scene.is_group(d.id) => {
                        Some(d.id)
                    }
                    Some(Some(d)) if d.session != session => return,
                    _ => {
                        node.post_error(Error::InvalidGroup, "the node is not a group");
                        return;
                    }
                };
                if group {
                    node.post_error(Error::InvalidGroup, "a group cannot be in a group");
                    return;
                }
                Op::Group(id, target)
            }
            Request::SetSize { width, height } => {
                if width < 0 || height < 0 {
                    node.post_error(Error::InvalidSize, "negative size");
                    return;
                }
                Op::Size(id, [width, height])
            }
            Request::SetScale { scale } => {
                if scale.is_nan() || scale <= 0.0 {
                    node.post_error(Error::InvalidScale, "the scale must be greater than 0");
                    return;
                }
                Op::Scale(id, scale)
            }
            Request::SetOpacity { opacity } => {
                if !(0.0..=1.0).contains(&opacity) {
                    node.post_error(Error::InvalidOpacity, "the opacity must be within 0 to 1");
                    return;
                }
                Op::Opacity(id, opacity)
            }
            Request::SetClip {
                x,
                y,
                width,
                height,
                radius_top_left,
                radius_top_right,
                radius_bottom_right,
                radius_bottom_left,
            } => {
                let radii = [
                    radius_top_left,
                    radius_top_right,
                    radius_bottom_right,
                    radius_bottom_left,
                ];
                if width < 0 || height < 0 || radii.iter().any(|r| r.is_nan() || *r < 0.0) {
                    node.post_error(Error::InvalidClip, "negative clip size or radius");
                    return;
                }
                let clip = (width > 0 && height > 0).then_some([
                    f64::from(x),
                    f64::from(y),
                    f64::from(width),
                    f64::from(height),
                    radii[0],
                    radii[1],
                    radii[2],
                    radii[3],
                ]);
                Op::Clip(id, clip)
            }
            Request::Show => Op::Show(id),
            Request::Hide => Op::Hide(id),
            Request::PlaceTop => Op::PlaceTop(id),
            Request::PlaceBottom => Op::PlaceBottom(id),
            Request::PlaceAbove { other } => match other.data::<ObjectData>() {
                Some(other) => Op::PlaceAbove(id, other.id),
                None => return,
            },
            Request::PlaceBelow { other } => match other.data::<ObjectData>() {
                Some(other) => Op::PlaceBelow(id, other.id),
                None => return,
            },
            Request::SetMotionSpring {
                properties,
                stiffness,
                damping_ratio,
            } => {
                if stiffness.is_nan()
                    || stiffness <= 0.0
                    || damping_ratio.is_nan()
                    || damping_ratio <= 0.0
                {
                    node.post_error(
                        Error::InvalidMotion,
                        "stiffness and damping must be greater than 0",
                    );
                    return;
                }
                Op::Motion(
                    id,
                    bits(properties, property::ALL),
                    Motion::Spring(Spring {
                        stiffness,
                        damping_ratio,
                    }),
                )
            }
            Request::SetMotionTimed {
                properties,
                duration,
                x1,
                y1,
                x2,
                y2,
            } => {
                if !(0.0..=1.0).contains(&x1)
                    || !(0.0..=1.0).contains(&x2)
                    || y1.is_nan()
                    || y2.is_nan()
                {
                    node.post_error(Error::InvalidMotion, "x1 and x2 must be within 0 to 1");
                    return;
                }
                let motion = if duration == 0 {
                    Motion::Instant
                } else {
                    Motion::Timed(Timed {
                        duration: std::time::Duration::from_millis(u64::from(duration)),
                        curve: CubicBezier { x1, y1, x2, y2 },
                    })
                };
                Op::Motion(id, bits(properties, property::ALL), motion)
            }
            Request::SetMotionInstant { properties } => {
                Op::Motion(id, bits(properties, property::ALL), Motion::Instant)
            }
            Request::BeginDirect => {
                let mut direct = data.direct.lock().unwrap();
                if *direct {
                    node.post_error(Error::DirectState, "the node is in direct mode already");
                    return;
                }
                *direct = true;
                Op::BeginDirect(id)
            }
            Request::SetDirectPosition { x, y } => {
                if !*data.direct.lock().unwrap() {
                    node.post_error(Error::DirectState, "the node is not in direct mode");
                    return;
                }
                Op::DirectPosition(id, [x, y])
            }
            Request::EndDirect {
                velocity_x,
                velocity_y,
            } => {
                let mut direct = data.direct.lock().unwrap();
                if !*direct {
                    node.post_error(Error::DirectState, "the node is not in direct mode");
                    return;
                }
                *direct = false;
                Op::EndDirect(id, [velocity_x, velocity_y])
            }
            _ => return,
        };
        state.wm_push(session, op);
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &LimenNodeV1, data: &ObjectData) {
        // The node stays where it is; a new node object may be made.
        // Requests made on it earlier in this update still apply. A direct
        // mode ends as with `end_direct` and no velocity: with the update in
        // progress, or at once.
        if *data.direct.lock().unwrap() && state.wm.current(data.session).is_some() {
            if state.wm.in_update() {
                state.wm_push(data.session, Op::EndDirect(data.id, [0.0, 0.0]));
            } else {
                let now = state.backend.now();
                if let Some(props) = state.scene.props_mut(data.id)
                    && props.direct
                {
                    props.direct = false;
                    props.position.release([0.0, 0.0], now);
                    state.mark_changed();
                }
            }
        }
        if let Some(s) = state.wm.current_mut(data.session) {
            if let Some(entry) = s.window_mut(data.id)
                && entry.node.as_ref() == Some(resource)
            {
                entry.node = None;
            }
            if let Some(entry) = s.shells.iter_mut().find(|e| e.id == data.id)
                && entry.node.as_ref() == Some(resource)
            {
                entry.node = None;
            }
            if let Some(entry) = s.views.iter_mut().find(|e| e.id == data.id)
                && entry.node.as_ref() == Some(resource)
            {
                entry.node = None;
            }
            // A group goes with its object; its members stay where they
            // are drawn.
            let group = s.groups.iter().any(|g| &g.node == resource);
            s.groups.retain(|g| &g.node != resource);
            if group {
                let now = state.backend.now();
                state.scene.remove_group(data.id, now);
                state.mark_changed();
            }
        }
    }
}

impl Dispatch<LimenViewV1, ObjectData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        view: &LimenViewV1,
        request: limen_view_v1::Request,
        data: &ObjectData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_view_v1::Request;
        let (session, id) = (data.session, data.id);
        let live = state.wm_node_live(session, id);
        if let Request::GetNode { id: new } = request {
            let node = data_init.init(new, ObjectData::new(if live { session } else { 0 }, id));
            if !live {
                return;
            }
            let entry = state
                .wm
                .current_mut(session)
                .and_then(|s| s.views.iter_mut().find(|e| e.id == id))
                .unwrap();
            if entry.node.is_some() {
                view.post_error(limen_view_v1::Error::NodeExists, "the view has a node");
                return;
            }
            entry.node = Some(node);
            state.wm_push(session, Op::NodeCreated(id));
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, _resource: &LimenViewV1, data: &ObjectData) {
        if data.session == 0 {
            return;
        }
        state.scene.remove_view(data.id);
        if let Some(s) = state.wm.current_mut(data.session) {
            s.views.retain(|e| e.id != data.id);
        }
        state.mark_changed();
    }
}

impl Dispatch<LimenDecorationV1, DecorationData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        decoration: &LimenDecorationV1,
        request: limen_decoration_v1::Request,
        data: &DecorationData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_decoration_v1::Request;
        if matches!(request, Request::Destroy) || !state.wm_window_live(data.session, data.window) {
            return;
        }
        // Any time, not update state.
        if let Request::GetPopup { popup } = &request {
            if !state.wm_parent_popup(popup, &data.surface) {
                decoration.post_error(
                    limen_decoration_v1::Error::InvalidPopup,
                    "the xdg_popup already has a parent",
                );
            }
            return;
        }
        if !state.wm_check_update(data.session) {
            return;
        }
        match request {
            Request::SetOffset { x, y } => {
                state.wm_push(
                    data.session,
                    Op::DecorationOffset(data.decoration, (x, y).into()),
                );
            }
            Request::SyncNextCommit => {
                if let Some(s) = state.wm.current_mut(data.session)
                    && let Some(update) = s.update
                {
                    s.syncs.push(SyncRequest {
                        surface: data.surface.clone(),
                        update,
                        committed: false,
                        object: SyncObject::Decoration(decoration.clone()),
                    });
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenDecorationV1,
        data: &DecorationData,
    ) {
        if data.decoration != 0 {
            state.scene.remove_decoration(data.decoration);
            state.mark_changed();
        }
    }
}

impl Dispatch<LimenShellSurfaceV1, ObjectData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        shell: &LimenShellSurfaceV1,
        request: limen_shell_surface_v1::Request,
        data: &ObjectData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_shell_surface_v1::Request;
        let (session, id) = (data.session, data.id);
        let live = state
            .wm
            .current(session)
            .is_some_and(|s| s.shells.iter().any(|e| e.id == id));
        match request {
            Request::GetNode { id: new } => {
                let node = data_init.init(new, ObjectData::new(if live { session } else { 0 }, id));
                if !live {
                    return;
                }
                let entry = state
                    .wm
                    .current_mut(session)
                    .and_then(|s| s.shells.iter_mut().find(|e| e.id == id))
                    .unwrap();
                if entry.node.is_some() {
                    shell.post_error(
                        limen_shell_surface_v1::Error::NodeExists,
                        "the shell surface has a node",
                    );
                    return;
                }
                entry.node = Some(node);
                state.wm_push(session, Op::NodeCreated(id));
            }
            Request::GetPopup { popup } => {
                let Some(surface) = state
                    .scene
                    .shell(id)
                    .filter(|_| live)
                    .map(|s| s.surface.clone())
                else {
                    return;
                };
                if !state.wm_parent_popup(&popup, &surface) {
                    shell.post_error(
                        limen_shell_surface_v1::Error::InvalidPopup,
                        "the xdg_popup already has a parent",
                    );
                }
            }
            Request::SyncNextCommit => {
                if !live || !state.wm_check_update(session) {
                    return;
                }
                let Some(surface) = state.scene.shell(id).map(|s| s.surface.clone()) else {
                    return;
                };
                if let Some(s) = state.wm.current_mut(session)
                    && let Some(update) = s.update
                {
                    s.syncs.push(SyncRequest {
                        surface,
                        update,
                        committed: false,
                        object: SyncObject::Shell(shell.clone()),
                    });
                }
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenShellSurfaceV1,
        data: &ObjectData,
    ) {
        if data.session == 0 {
            return;
        }
        state.scene.remove_shell(data.id);
        if let Some(s) = state.wm.current_mut(data.session) {
            s.shells.retain(|e| e.id != data.id);
        }
        state.mark_changed();
    }
}

impl Dispatch<LimenOutputV1, ObjectData> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _output: &LimenOutputV1,
        _request: limen_output_v1::Request,
        _data: &ObjectData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // Only destroy.
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenOutputV1,
        data: &ObjectData,
    ) {
        // Not announced again to this window manager while the output is
        // in the layout.
        if let Some(s) = state.wm.current_mut(data.session) {
            s.output_destroyed(data.id.0);
        }
    }
}

impl Dispatch<LimenLayerV1, ObjectData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _layer: &LimenLayerV1,
        request: limen_layer_v1::Request,
        data: &ObjectData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_layer_v1::Request;
        let (session, id) = (data.session, data.id);
        let live = state
            .wm
            .current(session)
            .is_some_and(|s| s.layers.iter().any(|l| l.id == id && !l.closed));
        if matches!(request, Request::Destroy) || !live || !state.wm_check_update(session) {
            return;
        }
        let op = match request {
            Request::SetPosition { x, y } => Op::LayerPosition(id, Some((x, y).into())),
            Request::ClearPosition => Op::LayerPosition(id, None),
            Request::Show => Op::LayerHidden(id, false),
            Request::Hide => Op::LayerHidden(id, true),
            _ => return,
        };
        state.wm_push(session, op);
    }

    fn destroyed(state: &mut Self, _client: ClientId, _resource: &LimenLayerV1, data: &ObjectData) {
        let exists = state.scene.layer(data.id).is_some();
        let Some(s) = state.wm.current_mut(data.session) else {
            return;
        };
        if exists {
            // Destroyed before `closed`: not announced again.
            if let Some(entry) = s.layers.iter_mut().find(|l| l.id == data.id) {
                entry.closed = true;
            }
        } else {
            s.layers.retain(|l| l.id != data.id);
        }
        // The override and the hidden state go with the object.
        if let Some(layer) = state.scene.layer_mut(data.id) {
            layer.position_override = None;
            layer.hidden = false;
        }
        state.mark_changed();
    }
}

impl Dispatch<LimenSeatV1, ObjectData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _seat: &LimenSeatV1,
        request: limen_seat_v1::Request,
        data: &ObjectData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_seat_v1::Request;
        let session = data.session;
        let live = state.wm.current(session).is_some();
        match request {
            Request::GetKeyBinding {
                id,
                keysym,
                modifiers,
            } => {
                let binding = state
                    .wm
                    .current_mut(session)
                    .map(|s| {
                        let id = s.next_binding;
                        s.next_binding += 1;
                        id
                    })
                    .unwrap_or(0);
                let object = data_init.init(
                    id,
                    BindingData {
                        session: if live { session } else { 0 },
                        id: binding,
                    },
                );
                if let Some(s) = state.wm.current_mut(session) {
                    s.key_bindings.push(KeyBinding {
                        id: binding,
                        object,
                        keysym,
                        modifiers: bits(modifiers, crate::input::keyboard::BINDING_MODIFIERS),
                        enabled: false,
                        when_locked: false,
                        inhibitable: true,
                    });
                }
            }
            Request::GetPointerBinding {
                id,
                button,
                modifiers,
            } => {
                let binding = state
                    .wm
                    .current_mut(session)
                    .map(|s| {
                        let id = s.next_binding;
                        s.next_binding += 1;
                        id
                    })
                    .unwrap_or(0);
                let object = data_init.init(
                    id,
                    BindingData {
                        session: if live { session } else { 0 },
                        id: binding,
                    },
                );
                if let Some(s) = state.wm.current_mut(session) {
                    s.pointer_bindings.push(PointerBinding {
                        id: binding,
                        object,
                        button,
                        modifiers: bits(modifiers, crate::input::keyboard::BINDING_MODIFIERS),
                        enabled: false,
                        wheel: None,
                    });
                }
            }
            Request::GetWheelBinding {
                id,
                step,
                modifiers,
            } => {
                let binding = state
                    .wm
                    .current_mut(session)
                    .map(|s| {
                        let id = s.next_binding;
                        s.next_binding += 1;
                        id
                    })
                    .unwrap_or(0);
                let object = data_init.init(
                    id,
                    BindingData {
                        session: if live { session } else { 0 },
                        id: binding,
                    },
                );
                let step = match step {
                    WEnum::Value(s) => u32::from(s),
                    WEnum::Unknown(s) => s,
                };
                // A step limen does not know never matches.
                let Some(wheel) = crate::input::wheel::WheelStep::from_wire(step) else {
                    tracing::debug!("get_wheel_binding: unknown step {step}");
                    return;
                };
                if let Some(s) = state.wm.current_mut(session) {
                    s.pointer_bindings.push(PointerBinding {
                        id: binding,
                        object,
                        button: 0,
                        modifiers: bits(modifiers, crate::input::keyboard::BINDING_MODIFIERS),
                        enabled: false,
                        wheel: Some(wheel),
                    });
                }
            }
            Request::GetGestureBinding {
                id,
                kind,
                fingers,
                modifiers,
            } => {
                let binding = state
                    .wm
                    .current_mut(session)
                    .map(|s| {
                        let id = s.next_binding;
                        s.next_binding += 1;
                        id
                    })
                    .unwrap_or(0);
                let object = data_init.init(
                    id,
                    BindingData {
                        session: if live { session } else { 0 },
                        id: binding,
                    },
                );
                let kind = match kind {
                    WEnum::Value(k) => u32::from(k),
                    WEnum::Unknown(k) => k,
                };
                if let Some(s) = state.wm.current_mut(session) {
                    s.gesture_bindings.push(GestureBinding {
                        id: binding,
                        object,
                        kind: crate::input::gesture::GestureKind::from_wire(kind),
                        fingers,
                        modifiers: bits(modifiers, crate::input::keyboard::BINDING_MODIFIERS),
                        enabled: false,
                    });
                }
            }
            Request::Destroy => {}
            request => {
                if !live || !state.wm_check_update(session) {
                    return;
                }
                let op = match request {
                    Request::FocusWindow { window } => match window.data::<ObjectData>() {
                        Some(d) if state.wm_window_live(session, d.id) => {
                            Op::Focus(FocusTarget::Window(d.id))
                        }
                        _ => return,
                    },
                    Request::FocusShellSurface { shell_surface } => {
                        match shell_surface.data::<ObjectData>() {
                            Some(d) if d.session == session => Op::Focus(FocusTarget::Shell(d.id)),
                            _ => return,
                        }
                    }
                    Request::FocusLayer { layer } => match layer.data::<ObjectData>() {
                        Some(d) if d.session == session => Op::Focus(FocusTarget::Layer(d.id)),
                        _ => return,
                    },
                    Request::ClearFocus => Op::Focus(FocusTarget::None),
                    Request::StartPointerOp => Op::StartPointerOp,
                    Request::SetPointerTracking { mode } => Op::PointerTracking(matches!(
                        mode,
                        WEnum::Value(limen_seat_v1::PointerTracking::Windows)
                    )),
                    Request::EndPointerOp => Op::EndPointerOp,
                    Request::SetPointerRegions { regions } => {
                        match crate::protocol::wm::pointer_regions(&regions) {
                            Some(regions) => Op::PointerRegions(regions),
                            None => return,
                        }
                    }
                    Request::SetKeyRemaps { rules } => {
                        match crate::input::remap::parse_rules(&rules) {
                            Some(rules) => Op::KeyRemaps(rules),
                            None => {
                                tracing::warn!("set_key_remaps: a table that is not one: ignored");
                                return;
                            }
                        }
                    }
                    Request::SetKeyboardLayout { index } => Op::KeyboardLayout(index),
                    Request::ToggleShortcutsInhibitor => Op::ToggleShortcutsInhibitor,
                    Request::WarpPointer { x, y } if x.is_finite() && y.is_finite() => {
                        Op::WarpPointer([x, y])
                    }
                    _ => return,
                };
                state.wm_push(session, op);
            }
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, _resource: &LimenSeatV1, data: &ObjectData) {
        // Not announced again to this window manager.
        if let Some(s) = state.wm.current_mut(data.session) {
            s.seat_destroyed = true;
        }
    }
}

impl Dispatch<LimenKeyBindingV1, BindingData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _binding: &LimenKeyBindingV1,
        request: limen_key_binding_v1::Request,
        data: &BindingData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_key_binding_v1::Request;
        let op = match request {
            Request::Enable => Op::KeyBindingEnabled(data.id, true),
            Request::Disable => Op::KeyBindingEnabled(data.id, false),
            // Bits the enum does not define are ignored.
            Request::SetSwitches { flags } => Op::KeyBindingSwitches(
                data.id,
                bits(
                    flags,
                    super::SWITCH_WHEN_LOCKED | super::SWITCH_NOT_INHIBITABLE,
                ),
            ),
            _ => return,
        };
        if state.wm.current(data.session).is_some() && state.wm_check_update(data.session) {
            state.wm_push(data.session, op);
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenKeyBindingV1,
        data: &BindingData,
    ) {
        if let Some(s) = state.wm.current_mut(data.session) {
            s.key_bindings.retain(|b| b.id != data.id);
        }
        // A held key stays swallowed, without a released event.
        for binding in state.input.swallowed_keys.values_mut() {
            if *binding == Some(data.id) {
                *binding = None;
            }
        }
    }
}

impl Dispatch<LimenPointerBindingV1, BindingData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _binding: &LimenPointerBindingV1,
        request: limen_pointer_binding_v1::Request,
        data: &BindingData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_pointer_binding_v1::Request;
        let enabled = match request {
            Request::Enable => true,
            Request::Disable => false,
            _ => return,
        };
        if state.wm.current(data.session).is_some() && state.wm_check_update(data.session) {
            state.wm_push(data.session, Op::PointerBindingEnabled(data.id, enabled));
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenPointerBindingV1,
        data: &BindingData,
    ) {
        if let Some(s) = state.wm.current_mut(data.session) {
            s.pointer_bindings.retain(|b| b.id != data.id);
        }
        for binding in state.input.swallowed_buttons.values_mut() {
            if *binding == Some(data.id) {
                *binding = None;
            }
        }
    }
}

impl Dispatch<LimenGestureBindingV1, BindingData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _binding: &LimenGestureBindingV1,
        request: limen_gesture_binding_v1::Request,
        data: &BindingData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_gesture_binding_v1::Request;
        let enabled = match request {
            Request::Enable => true,
            Request::Disable => false,
            _ => return,
        };
        if state.wm.current(data.session).is_some() && state.wm_check_update(data.session) {
            state.wm_push(data.session, Op::GestureBindingEnabled(data.id, enabled));
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenGestureBindingV1,
        data: &BindingData,
    ) {
        if let Some(s) = state.wm.current_mut(data.session) {
            s.gesture_bindings.retain(|b| b.id != data.id);
        }
        // A gesture it holds stays withheld until it ends, without events.
        if let Some(held) = &mut state.input.gesture
            && held.binding == Some(data.id)
        {
            held.binding = None;
        }
    }
}
