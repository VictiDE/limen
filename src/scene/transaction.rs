//! Changes that apply together with one frame.
//!
//! The window manager's requests inside an update are recorded here, not
//! applied. `update_finish` applies the whole transaction at once, between
//! two frames, so no frame ever shows part of an update. Motion parameters
//! apply first (a new node object's default motion, then the motion
//! requests in order), so that they govern the target changes of the same
//! update whatever the order of the requests; everything else applies in
//! request order (which matters only for stacking and for repeated
//! requests).

use smithay::{
    reexports::wayland_protocols::xdg::{
        decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode as DecorationMode,
        shell::server::xdg_toplevel,
    },
    utils::{Logical, Point},
};

use super::{NodeId, Placement, node::ClipValue};
use crate::{Limen, input::FocusTarget, motion::Motion};

/// One change requested by the window manager.
#[derive(Debug, Clone)]
pub enum Op {
    /// The window manager made a node for a window, shell surface or view.
    NodeCreated(NodeId),
    Position(NodeId, [f64; 2]),
    Size(NodeId, [i32; 2]),
    Scale(NodeId, f64),
    Opacity(NodeId, f64),
    Clip(NodeId, Option<ClipValue>),
    /// `limen_window_effects_v1`: everything set for the window so far.
    WindowFx(NodeId, Box<super::fx::WindowFx>),
    /// `limen_window_v1.set_effect_hooks`: the hooks whose effects apply.
    EffectHooks(NodeId, u32),
    Show(NodeId),
    Hide(NodeId),
    PlaceTop(NodeId),
    PlaceBottom(NodeId),
    PlaceAbove(NodeId, NodeId),
    PlaceBelow(NodeId, NodeId),
    Motion(NodeId, u32, Motion),
    BeginDirect(NodeId),
    DirectPosition(NodeId, [f64; 2]),
    EndDirect(NodeId, [f64; 2]),
    /// `limen_node_v1.set_group`: into a group, or out of it.
    Group(NodeId, Option<NodeId>),
    /// `limen_node_v1.set_output`: confined to an output, or not.
    Confine(NodeId, Option<super::node::Confine>),
    /// A proposed size and the window manager's serial for it.
    ProposeSize(NodeId, [i32; 2], u32),
    States(NodeId, u32),
    DecorationMode(NodeId, u32),
    Close(NodeId),
    DecorationOffset(u64, Point<i32, Logical>),
    LayerPosition(NodeId, Option<Point<i32, Logical>>),
    LayerHidden(NodeId, bool),
    Focus(FocusTarget),
    KeyBindingEnabled(u64, bool),
    /// `limen_key_binding_v1.set_switches` (revision 5).
    KeyBindingSwitches(u64, u32),
    /// `limen_seat_v1.toggle_shortcuts_inhibitor` (revision 5).
    ToggleShortcutsInhibitor,
    PointerBindingEnabled(u64, bool),
    GestureBindingEnabled(u64, bool),
    /// `limen_seat_v1.set_keyboard_layout`.
    KeyboardLayout(u32),
    StartPointerOp,
    EndPointerOp,
    /// `limen_seat_v1.set_pointer_tracking`: whether the window under the
    /// pointer is reported.
    PointerTracking(bool),
    /// `limen_seat_v1.set_pointer_regions`: the regions whose entry and exit
    /// are reported (x, y, width, height).
    PointerRegions(Vec<[i32; 4]>),
    /// `limen_seat_v1.set_key_remaps`: the table (`input::remap`).
    KeyRemaps(Vec<crate::input::remap::Rule>),
    /// `limen_seat_v1.warp_pointer`: the point the pointer goes to.
    WarpPointer([f64; 2]),
}

/// The requests of one update, in order.
#[derive(Debug, Default)]
pub struct Transaction {
    pub ops: Vec<Op>,
}

impl Transaction {
    pub fn push(&mut self, op: Op) {
        self.ops.push(op);
    }

    pub fn is_empty(&self) -> bool {
        self.ops.is_empty()
    }
}

/// What applying a transaction produced for the window manager.
#[derive(Debug, Default)]
pub struct Applied {
    /// Nodes that entered direct mode, with the position they stopped at.
    pub direct_started: Vec<(NodeId, [f64; 2])>,
    pub key_bindings: Vec<(u64, bool)>,
    pub key_binding_switches: Vec<(u64, u32)>,
    /// How many times the update toggles the focused surface's shortcuts
    /// inhibitor (after its focus requests).
    pub toggle_inhibitor: u32,
    pub pointer_bindings: Vec<(u64, bool)>,
    pub gesture_bindings: Vec<(u64, bool)>,
    pub keyboard_layout: Option<u32>,
    pub pointer_op: Option<bool>,
    pub pointer_tracking: Option<bool>,
    /// The regions declared last in the update, if any were.
    pub pointer_regions: Option<Vec<[i32; 4]>>,
    pub key_remaps: Option<Vec<crate::input::remap::Rule>>,
    /// Where `limen_seat_v1.warp_pointer` put the pointer last in the
    /// update, if it did.
    pub warp_pointer: Option<[f64; 2]>,
}

/// xdg_toplevel states from `limen_window_v1.states`.
fn xdg_states(states: u32) -> Vec<xdg_toplevel::State> {
    use xdg_toplevel::State;
    [
        (1, State::Maximized),
        (2, State::Fullscreen),
        (4, State::Resizing),
        (8, State::TiledLeft),
        (16, State::TiledRight),
        (32, State::TiledTop),
        (64, State::TiledBottom),
    ]
    .into_iter()
    .filter(|(bit, _)| states & bit != 0)
    .map(|(_, state)| state)
    .collect()
}

impl Limen {
    /// Applies a transaction at the current motion time. Configures that the
    /// changes need are sent, unless the window's initial configure is still
    /// held (the hold sends it).
    pub(crate) fn apply_transaction(&mut self, transaction: Transaction) -> Applied {
        let now = self.backend.now();
        // Everything moves from where it is now.
        self.scene.advance(now);
        let mut applied = Applied::default();
        let mut configure = Vec::new();
        let mut focus = None;

        // Motion parameters first. A new node object starts with the default
        // motion, also for a window a previous window manager moved with
        // its own; its motion requests come after its `get_node`.
        for op in &transaction.ops {
            match op {
                Op::Motion(id, properties, motion) => {
                    if let Some(props) = self.scene.props_mut(*id) {
                        props.set_motion(*properties, *motion);
                    }
                }
                Op::NodeCreated(id) => {
                    if let Some(props) = self.scene.props_mut(*id) {
                        props.set_motion(crate::motion::property::ALL, Motion::default());
                    }
                }
                _ => {}
            }
        }

        for op in transaction.ops {
            match op {
                Op::Motion(..) => {}
                Op::NodeCreated(id) => {
                    // A new node starts shown; of an existing window it
                    // keeps only position, size, scale, opacity, clip and
                    // stacking (`limen_window_v1.get_node`), so a window
                    // the previous window manager hid comes back.
                    if let Some(props) = self.scene.props_mut(id) {
                        props.hidden = false;
                    }
                    if let Some(node) = self.scene.node_mut(id) {
                        let was = node.placement;
                        node.placement = Placement::Wm;
                        if was == Placement::None {
                            self.scene.place_top(id);
                        }
                    } else if let Some(shell) = self.scene.shell_mut(id)
                        && !shell.placed
                    {
                        shell.placed = true;
                        self.scene.place_top(id);
                    } else if let Some(view) = self.scene.view_mut(id)
                        && !view.placed
                    {
                        view.placed = true;
                        self.scene.place_top(id);
                    }
                }
                Op::Position(id, target) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        if props.direct {
                            props.position.store_target(target);
                        } else {
                            props.position.set_target(target, now);
                        }
                    }
                }
                Op::Size(id, size) => {
                    let content = self.scene.content_size(id);
                    if let Some(props) = self.scene.props_mut(id) {
                        props.explicit_size = size;
                        props.retarget_size(content, now);
                    }
                }
                Op::Scale(id, scale) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.scale.set_target([scale], now);
                    }
                }
                Op::Opacity(id, opacity) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.opacity.set_target([opacity], now);
                    }
                }
                Op::Clip(id, clip) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.set_clip(clip, now);
                    }
                }
                Op::WindowFx(id, fx) => {
                    if let Some(node) = self.scene.node_mut(id) {
                        node.fx = *fx;
                    }
                }
                Op::EffectHooks(id, hooks) => {
                    if let Some(node) = self.scene.node_mut(id) {
                        node.effect_hooks = hooks;
                    }
                }
                Op::Show(id) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.hidden = false;
                    }
                }
                Op::Hide(id) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.hide();
                    }
                }
                Op::PlaceTop(id) => self.scene.place_top(id),
                Op::PlaceBottom(id) => self.scene.place_bottom(id),
                Op::PlaceAbove(id, other) => self.scene.place_next_to(id, other, true),
                Op::PlaceBelow(id, other) => self.scene.place_next_to(id, other, false),
                Op::BeginDirect(id) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.position.freeze(now);
                        props.direct = true;
                        applied.direct_started.push((id, props.position.value()));
                    }
                }
                Op::DirectPosition(id, position) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.position.set_value(position, now);
                    }
                }
                Op::EndDirect(id, velocity) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.direct = false;
                        props.position.release(velocity, now);
                    }
                }
                Op::Group(id, group) => self.scene.set_group(id, group),
                Op::Confine(id, confine) => {
                    if let Some(props) = self.scene.props_mut(id) {
                        props.confine = confine;
                    }
                }
                Op::ProposeSize(id, [w, h], serial) => {
                    if let Some(node) = self.scene.node_mut(id) {
                        let size = (w > 0 || h > 0).then(|| (w, h).into());
                        node.proposed_size = size;
                        node.toplevel()
                            .with_pending_state(|state| state.size = size);
                        crate::protocol::wm::proposals::proposed(
                            node.toplevel().wl_surface(),
                            serial,
                        );
                        configure.push(id);
                    }
                }
                Op::States(id, states) => {
                    if let Some(node) = self.scene.node_mut(id) {
                        node.wm_states = states;
                        node.toplevel().with_pending_state(|state| {
                            for s in xdg_states(u32::MAX) {
                                state.states.unset(s);
                            }
                            for s in xdg_states(states) {
                                state.states.set(s);
                            }
                        });
                        configure.push(id);
                    }
                }
                Op::DecorationMode(id, mode) => {
                    if let Some(node) = self.scene.node_mut(id) {
                        node.decoration_mode = Some(mode);
                        if node.decoration_hint != 0 {
                            let mode = if mode == 1 {
                                DecorationMode::ServerSide
                            } else {
                                DecorationMode::ClientSide
                            };
                            node.toplevel()
                                .with_pending_state(|state| state.decoration_mode = Some(mode));
                            configure.push(id);
                        }
                    }
                }
                Op::Close(id) => {
                    if let Some(node) = self.scene.node(id) {
                        node.toplevel().send_close();
                    }
                }
                Op::DecorationOffset(decoration, offset) => {
                    if let Some(d) = self.scene.decoration_mut(decoration) {
                        d.offset = offset;
                    }
                }
                Op::LayerPosition(id, position) => {
                    if let Some(layer) = self.scene.layer_mut(id) {
                        layer.position_override = position;
                    }
                }
                Op::LayerHidden(id, hidden) => {
                    if let Some(layer) = self.scene.layer_mut(id) {
                        layer.hidden = hidden;
                    }
                }
                Op::Focus(target) => focus = Some(target),
                Op::KeyBindingEnabled(id, enabled) => applied.key_bindings.push((id, enabled)),
                Op::KeyBindingSwitches(id, flags) => applied.key_binding_switches.push((id, flags)),
                Op::ToggleShortcutsInhibitor => applied.toggle_inhibitor += 1,
                Op::PointerBindingEnabled(id, enabled) => {
                    applied.pointer_bindings.push((id, enabled))
                }
                Op::GestureBindingEnabled(id, enabled) => {
                    applied.gesture_bindings.push((id, enabled))
                }
                Op::KeyboardLayout(index) => applied.keyboard_layout = Some(index),
                Op::StartPointerOp => applied.pointer_op = Some(true),
                Op::EndPointerOp => applied.pointer_op = Some(false),
                Op::PointerTracking(on) => applied.pointer_tracking = Some(on),
                Op::PointerRegions(regions) => applied.pointer_regions = Some(regions),
                Op::KeyRemaps(rules) => applied.key_remaps = Some(rules),
                Op::WarpPointer(point) => applied.warp_pointer = Some(point),
            }
        }

        if let Some(target) = focus {
            self.input.wm_focus = target;
        }
        // Focus also decides the activated state, which needs a configure.
        configure.extend(self.update_keyboard_focus());

        configure.sort();
        configure.dedup();
        for id in configure {
            if let Some(node) = self.scene.node(id) {
                let toplevel = node.toplevel();
                if toplevel.is_initial_configure_sent() && toplevel.alive() {
                    crate::protocol::wm::proposals::send_pending_configure(toplevel);
                }
            }
        }
        self.mark_changed();
        applied
    }
}
