//! `limen_window_management_v1`: the one window manager.
//!
//! # Trust
//!
//! The global is shown only to the window manager: in the session the
//! client the launcher hands in over its channel (`protocol::launcher`,
//! `--launcher-fd`; then there is no window-manager socket at all), else
//! (development, tests) clients that connected through the window manager's
//! own socket (`--wm-socket NAME`, by default the main socket's name with
//! `-wm` appended). limen marks those clients privileged when it accepts
//! them, and [`GlobalDispatch::can_view`] hides the global from every
//! other client, so they can neither see nor bind it. Whoever may connect to
//! that socket (file permissions of the runtime directory, or the session
//! starting the window manager with the socket in its environment) is the
//! window manager. Only one may be bound at a time; a second bind, by the
//! same or another privileged client, gets `already_bound`.
//!
//! The socket serves one process at a time: a connection from another
//! process than the one whose clients are connected (the window manager,
//! which may open several connections, as its scene runtime does) is not
//! served (it waits, unread) until all of that process's clients are gone.
//! So a program that got hold of the socket's name learns nothing there
//! while the window manager runs, but it is the next window manager once
//! the current one has gone, in the order of connection: a program that
//! connects early wins a restart. That is why the
//! session hands the window manager in over the launcher channel instead,
//! and the socket is for development only. The window
//! manager itself must not pass the socket on to the programs it starts
//! (metator gives them the client socket).
//!
//! # The update sequence
//!
//! limen keeps, per announced object, what it last told the window manager.
//! When the window manager is not inside an update and something differs
//! from that (or a one-shot event such as a triggered binding is queued, or
//! the window manager asked with `update_dirty`), limen sends the
//! differences as events, then `update_start`, and numbers the update. State
//! events are therefore only ever sent outside an update. Requests marked
//! "update state" are recorded into a [`Transaction`] and applied together at
//! `update_finish`, between two frames, followed by the configures they
//! need and the release of everything held for that update.
//!
//! # Holds
//!
//! limen never waits for the window manager in its frame loop. It holds back
//! three things, each until the update that reported it is finished, or a
//! timeout ([`HoldTimeouts`]):
//!
//! - the initial configure of a new window (sent at the end of the update
//!   that announced the window, with the size and states chosen in it);
//! - a window commit whose content size differs from the last one seen: a
//!   smithay commit blocker keeps the commit (and the old buffer on screen)
//!   until the update that reported the new `dimensions` is finished, so a
//!   decoration redrawn in that update with `sync_next_commit` appears in the
//!   same frame;
//! - the seat's input after a triggered binding (see `input`).
//!
//! # A slow window manager and a stuck one
//!
//! A window manager that has died closes its connection, and the session's
//! launcher starts it again. One that is alive but does not finish an update
//! gets the `unresponsive` error, which disconnects it (and the launcher then
//! restarts it), but only once it has shown no sign of life for the
//! unresponsive timeout ([`HoldTimeouts::unresponsive`], 10 s): a request
//! of the update, or CPU time its process used since the last look. A
//! window manager that is merely slow (drawing on a software renderer, a
//! loaded machine) keeps its connection, up to [`UNRESPONSIVE_CAP`] times
//! the timeout for one update; a restart costs the user more than a wait
//! (the window manager rebuilds its state from what limen tells it). Holds
//! have their own short timeouts and do not wait for this.
//!
//! The CPU time is its process's: for a window manager the launcher handed
//! in, the process holding the other end of its socket pair, whose
//! credentials are the launcher's (`process`; reading the launcher's CPU
//! time made every busy window manager of a session look stuck, found in
//! a soak run). The first look comes halfway through the timeout, and when the
//! update is still open it warns, with what the update did (its requests,
//! the last one, the CPU time used), so a window manager that is ended has
//! said why before.
//!
//! Events are never dropped for a window manager that reads late: its
//! connections queue up to [`WM_BUFFER_SIZE`] (wayland-backend's default of
//! 4 KiB per client disconnected it when an output plug sent a burst while
//! it was busy, found in a soak run), and what its socket did not take is
//! written as soon as it does ([`Limen::wm_flush`]), not only when
//! something else wakes limen.
//!
//! # Without a window manager
//!
//! New windows that appear while no window manager is bound are handled by
//! limen's fallback policy, which is not to show them until a window
//! manager places them (or, with `--fallback-placement`, to put them into
//! columns). When the window manager goes away, windows keep their place,
//! stacking and focus, everything held is released, and a window manager
//! that binds later is told the whole state in its first update: windows in
//! stacking order, what is kept of each placed window's node
//! (`current_node`, `current_clip`) and the focused window
//! (`focused_window`).
//!
//! # Objects the window manager destroys early
//!
//! A window, output, seat or layer object the window manager destroys
//! before limen said it is gone is not announced again to that window
//! manager: its entry stays, marked closed, until the thing itself is gone.

pub(crate) mod effects;
pub(crate) mod objects;
mod process;
pub(crate) mod proposals;

pub(crate) use process::socket_inode;

pub(crate) use objects::{DECORATION_ROLE, SHELL_SURFACE_ROLE};

use std::{
    os::fd::AsFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use limen_protocols::window_management::server::{
    limen_decoration_v1::LimenDecorationV1,
    limen_gesture_binding_v1::LimenGestureBindingV1,
    limen_key_binding_v1::LimenKeyBindingV1,
    limen_layer_v1::{self, LimenLayerV1},
    limen_node_v1::LimenNodeV1,
    limen_output_v1::LimenOutputV1,
    limen_pointer_binding_v1::LimenPointerBindingV1,
    limen_seat_v1::{self, LimenSeatV1},
    limen_shell_surface_v1::LimenShellSurfaceV1,
    limen_window_manager_v1::{self, LimenWindowManagerV1},
    limen_window_v1::{self, LimenWindowV1},
};
use smithay::{
    backend::renderer::buffer_dimensions,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, WEnum,
        backend::{ClientId, GlobalId},
        protocol::wl_surface::WlSurface,
    },
    utils::{Logical, Rectangle, Size},
    wayland::{
        compositor::{Barrier, BufferAssignment, SurfaceAttributes, add_blocker, with_states},
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer},
            xdg::SurfaceCachedState,
        },
    },
};

use crate::{
    Limen,
    input::{
        FocusTarget,
        gesture::{GestureBindingSpec, GestureKind, GestureTotals},
        keyboard::KeyBindingSpec,
        pointer::PointerBindingSpec,
    },
    scene::{
        NodeId, Placement,
        transaction::{Applied, Op, Transaction},
    },
    state::ClientState,
};

/// How much a connection of the window manager's process may have queued
/// for it before it is disconnected (see the module documentation).
pub const WM_BUFFER_SIZE: usize = 4 << 20;

/// An update of a window manager that keeps showing signs of life ends in
/// `unresponsive` only after this many times the unresponsive timeout.
pub const UNRESPONSIVE_CAP: u32 = 6;

/// How often what a window manager's socket did not take is tried again.
const FLUSH_RETRY: Duration = Duration::from_millis(4);

/// How long limen holds things back for the window manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HoldTimeouts {
    /// A new window's initial configure.
    pub configure: Duration,
    /// A window commit with a new size.
    pub buffer: Duration,
    /// Input after a triggered binding.
    pub input: Duration,
    /// An update in progress without a sign of life from the window
    /// manager, before it is disconnected with `unresponsive` (see the
    /// module documentation).
    pub unresponsive: Duration,
}

impl Default for HoldTimeouts {
    fn default() -> Self {
        Self {
            configure: Duration::from_millis(300),
            buffer: Duration::from_millis(300),
            input: Duration::from_millis(300),
            unresponsive: Duration::from_secs(10),
        }
    }
}

/// The global's version: the protocol's revision (from the sixth on, the
/// interfaces' version is the revision; the five before all had 1). A
/// window manager that binds another is refused with `revision`.
const VERSION: u32 = limen_protocols::window_management::REVISION;

/// What a window manager that bound version `bound` of the global is told
/// (the `revision` error) and what limen logs.
fn revision_message(bound: u32) -> String {
    let which = if bound < VERSION {
        format!("version {bound} (revision 5 or earlier)")
    } else {
        format!("version {bound} (a later revision)")
    };
    format!(
        "limen speaks revision {VERSION} of limen_window_management_v1; this window manager \
         bound {which}: limen and the window manager must come from the same release; \
         restart the session after upgrading"
    )
}

/// The optional features limen has (`limen_window_manager_v1.capabilities`,
/// and the same bits through `limen_material_manager_v1.capabilities`):
/// popups of popups whatever the chain's root (`popup::popup_chain`), hot
/// corners' regions, the window manager's workspaces served as
/// `ext-workspace-v1` (`protocol::workspaces`), windows served to taskbars
/// with the minimized state (`protocol::toplevel_management`), each
/// output's transform and modes, windows marked secret
/// (`protocol::screen_colour`), the pointer moved by the window manager
/// (`limen_seat_v1.warp_pointer`), its bindings of the wheel's and the
/// touchpad's steps (`limen_seat_v1.get_wheel_binding`, `input::wheel`) and
/// the live captures counted for it (`screen_capture`, `capture`).
pub(crate) const CAPABILITIES: limen_window_manager_v1::Capabilities =
    limen_window_manager_v1::Capabilities::NestedPopups
        .union(limen_window_manager_v1::Capabilities::PointerRegions)
        .union(limen_window_manager_v1::Capabilities::Workspaces)
        .union(limen_window_manager_v1::Capabilities::ToplevelManagement)
        .union(limen_window_manager_v1::Capabilities::OutputDetails)
        .union(limen_window_manager_v1::Capabilities::WindowEffects)
        .union(limen_window_manager_v1::Capabilities::EffectHooks)
        .union(limen_window_manager_v1::Capabilities::KeyRemaps)
        .union(limen_window_manager_v1::Capabilities::CaptureIdentifiers)
        .union(limen_window_manager_v1::Capabilities::SecretWindows)
        .union(limen_window_manager_v1::Capabilities::CaptureMarks)
        .union(limen_window_manager_v1::Capabilities::PointerWarp)
        .union(limen_window_manager_v1::Capabilities::WheelBindings)
        .union(limen_window_manager_v1::Capabilities::CaptureState);

/// The features whose events a window manager must ask for
/// (`enable_features`).
const ENABLEABLE: u32 = limen_window_manager_v1::Capabilities::OutputDetails
    .union(limen_window_manager_v1::Capabilities::ToplevelManagement)
    .union(limen_window_manager_v1::Capabilities::EffectHooks)
    .union(limen_window_manager_v1::Capabilities::KeyRemaps)
    .union(limen_window_manager_v1::Capabilities::CaptureIdentifiers)
    .union(limen_window_manager_v1::Capabilities::CaptureMarks)
    .union(limen_window_manager_v1::Capabilities::CaptureState)
    .bits();

/// The most regions `limen_seat_v1.set_pointer_regions` takes.
pub(crate) const MAX_POINTER_REGIONS: usize = 64;

/// The regions of `limen_seat_v1.set_pointer_regions`: four native-endian
/// int32 each, those of no size left out, at most [`MAX_POINTER_REGIONS`].
/// `None` (the request is ignored) for an array whose length is not a
/// multiple of 16 bytes.
pub(crate) fn pointer_regions(bytes: &[u8]) -> Option<Vec<[i32; 4]>> {
    if !bytes.len().is_multiple_of(16) {
        return None;
    }
    let int = |b: &[u8]| i32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
    let (regions, _) = bytes.as_chunks::<16>();
    Some(
        regions
            .iter()
            .map(|r| {
                [
                    int(&r[0..4]),
                    int(&r[4..8]),
                    int(&r[8..12]),
                    int(&r[12..16]),
                ]
            })
            .filter(|r| r[2] > 0 && r[3] > 0)
            .take(MAX_POINTER_REGIONS)
            .collect(),
    )
}

/// The region (from 1; 0 for none) of `regions` that holds `point`: the
/// first one, where they overlap.
pub(crate) fn region_at(regions: &[[i32; 4]], point: [f64; 2]) -> u32 {
    regions
        .iter()
        .position(|&[x, y, w, h]| {
            let (x, y) = (f64::from(x), f64::from(y));
            point[0] >= x
                && point[1] >= y
                && point[0] < x + f64::from(w)
                && point[1] < y + f64::from(h)
        })
        .map_or(0, |i| i as u32 + 1)
}

/// The name of a global as the registry advertises it.
///
/// wayland-server does not expose it; the pure-Rust backend's `GlobalId`
/// prints it as `id` in its debug form, which is what this reads.
pub fn global_name(global: &GlobalId) -> Option<u32> {
    let debug = format!("{global:?}");
    let start = debug.find("id: ")? + 4;
    let digits: String = debug[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// What the window manager was last told about a window.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct WindowReport {
    app_id: Option<String>,
    title: Option<String>,
    parent: Option<NodeId>,
    size_hints: [i32; 4],
    /// Width, height and the serial of the proposal they answer.
    dimensions: Option<(i32, i32, u32)>,
    decoration_hint: u32,
    urgent: bool,
    modal: bool,
    icon: Option<super::shell_ext::ToplevelIcon>,
    /// The capture sessions sharing it alone (`cast`), once the window
    /// manager enabled `capture_marks`; 0 before.
    cast: u32,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct OutputReport {
    geometry: Rectangle<i32, Logical>,
    /// In 120ths, as `limen_output_v1.scale` says it (exact: output scales
    /// are multiples of 1/120, `output::snap_scale`).
    scale: u32,
    usable_area: Rectangle<i32, Logical>,
    primary: bool,
    /// Transform, modes and the current mode, once the window manager
    /// enabled `output_details`.
    details: Option<OutputDetails>,
}

/// `limen_output_v1.transform`, `modes` and `mode`.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct OutputDetails {
    transform: i32,
    /// Width, height, refresh (mHz) and flags (1: preferred) of each mode.
    modes: Vec<[i32; 4]>,
    /// Width, height and refresh (mHz) of the current mode.
    mode: [i32; 3],
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct LayerReport {
    /// The output it is on, by name.
    output: String,
    layer: u32,
    keyboard_interactivity: u32,
    geometry: Rectangle<i32, Logical>,
}

pub(crate) struct WindowEntry {
    id: NodeId,
    object: LimenWindowV1,
    reported: Option<WindowReport>,
    /// `closed` was sent, or the window manager destroyed the object first;
    /// either way nothing more is sent and requests are ignored.
    closed: bool,
    node: Option<LimenNodeV1>,
    /// It has an effects object (`limen_window_effects_v1`).
    effects: bool,
    /// `capture_identifier` was sent.
    capture_sent: bool,
}

/// What a previous window manager (or the fallback placement) left of a
/// placed window's node: told to a new window manager with the window.
#[derive(Debug, Clone, Copy, PartialEq)]
struct CurrentNode {
    position: [i32; 2],
    size: [i32; 2],
    scale: f64,
    opacity: f64,
    shown: bool,
    clip: Option<[f64; 8]>,
}

/// A `limen_output_v1` of the window manager.
pub(crate) struct OutputEntry {
    /// Numbers the object (its `ObjectData` id), never reused.
    id: u64,
    /// Weakly: an entry stays while the window manager holds its object,
    /// which it need not destroy after `removed`, and must not keep an
    /// unplugged output alive.
    output: smithay::output::WeakOutput,
    object: LimenOutputV1,
    reported: Option<OutputReport>,
    /// `removed` was sent (the output left the layout), or the window
    /// manager destroyed the object first: nothing more is sent, and the
    /// output is not announced again to this window manager until it has
    /// left the layout.
    closed: bool,
}

pub(crate) struct LayerEntry {
    id: NodeId,
    object: LimenLayerV1,
    reported: Option<LayerReport>,
    closed: bool,
}

pub(crate) struct ShellEntry {
    id: NodeId,
    object: LimenShellSurfaceV1,
    node: Option<LimenNodeV1>,
}

/// A view of a window (`limen_view_v1`).
pub(crate) struct ViewEntry {
    id: NodeId,
    window: NodeId,
    node: Option<LimenNodeV1>,
}

/// `limen_key_binding_v1.switches`: may trigger while locked (within the
/// lock rule, `input::keyboard`).
pub(crate) const SWITCH_WHEN_LOCKED: u32 = 1;
/// `limen_key_binding_v1.switches`: triggers past an active shortcuts
/// inhibitor.
pub(crate) const SWITCH_NOT_INHIBITABLE: u32 = 2;

pub(crate) struct KeyBinding {
    id: u64,
    object: LimenKeyBindingV1,
    keysym: u32,
    modifiers: u32,
    enabled: bool,
    /// `set_switches`' `when_locked`: may trigger while the session is
    /// locked, within `input::keyboard`'s lock rule. False until set.
    when_locked: bool,
    /// An active shortcuts inhibitor takes its key: true unless
    /// `set_switches` gave it `not_inhibitable`.
    inhibitable: bool,
}

pub(crate) struct PointerBinding {
    id: u64,
    object: LimenPointerBindingV1,
    button: u32,
    modifiers: u32,
    enabled: bool,
    /// A wheel binding's step (`get_wheel_binding`); `None` for a button.
    wheel: Option<crate::input::wheel::WheelStep>,
}

pub(crate) struct GestureBinding {
    id: u64,
    object: LimenGestureBindingV1,
    kind: Option<GestureKind>,
    fingers: u32,
    modifiers: u32,
    enabled: bool,
}

/// A group of nodes (`get_group`).
pub(crate) struct GroupEntry {
    id: NodeId,
    node: LimenNodeV1,
}

/// An event that is not state: sent once, before the next `update_start`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum OneShot {
    KeyPressed(u64),
    KeyReleased(u64),
    /// A pointer binding, the window under the pointer and where it was.
    PointerPressed(u64, Option<NodeId>, [f64; 2]),
    PointerReleased(u64),
    DirectStarted(NodeId, [f64; 2]),
    WindowRequest(NodeId, WindowRequest),
    /// A client's request of a workspace (`protocol::workspaces`), by its
    /// key.
    WorkspaceRequest(u64, super::workspaces::Ask),
    WindowInteraction(NodeId),
    ShellInteraction(NodeId),
    /// The system bell, for a window or none.
    Bell(Option<NodeId>),
    /// A pointer operation started, from this point.
    PointerOpStarted([f64; 2]),
    PointerOpRelease([f64; 2]),
    /// A gesture binding took a gesture: the window under the pointer and
    /// where the pointer was.
    GestureBegin(u64, Option<NodeId>, [f64; 2]),
    /// The gesture's totals since begin (merged: a newer one replaces one
    /// not sent yet).
    GestureUpdate(u64, GestureTotals),
    /// Cancelled or not, and the velocity at the end.
    GestureEnd(u64, bool, [f64; 2]),
    /// The panic combination (`input::remap`): `limen_seat_v1.key_panic`.
    KeyPanic,
}

/// What a client asked about its window; passed on to the window manager.
#[derive(Debug, Clone, PartialEq)]
pub enum WindowRequest {
    /// With where the drag starts.
    Move([f64; 2]),
    Resize(u32, [f64; 2]),
    Maximize,
    Unmaximize,
    /// On the output the client named, if any (and it is in the layout).
    Fullscreen(Option<smithay::output::Output>),
    ExitFullscreen,
    Minimize,
    /// With a token limen accepted (xdg-activation).
    Activate,
    /// A taskbar's request (`limen_window_v1.taskbar_request`), with the
    /// output a fullscreen request named (`protocol::toplevel_management`).
    Taskbar(u32, Option<smithay::output::Output>),
}

/// A surface whose next commit is applied with the current update.
pub(crate) struct SyncRequest {
    surface: WlSurface,
    update: u64,
    committed: bool,
    /// The object to post `no_commit` on.
    object: SyncObject,
}

pub(crate) enum SyncObject {
    Decoration(LimenDecorationV1),
    Shell(LimenShellSurfaceV1),
}

/// The bound window manager.
pub struct WmSession {
    pub id: u64,
    manager: LimenWindowManagerV1,
    client: Client,
    /// The update in progress.
    update: Option<u64>,
    last_update: u64,
    update_started: Option<Instant>,
    /// The last sign of life in the update in progress: when it was seen,
    /// and the CPU time of the window manager's process then.
    alive_at: Option<(Instant, Option<u64>)>,
    /// The window manager's process, whose CPU time is a sign of life
    /// (`process`); `None` if it could not be found.
    process: Option<i32>,
    /// What the update in progress did, for the warning before the end:
    /// its process's CPU time when it started, its last request, whether
    /// it was warned about.
    cpu_at_start: Option<u64>,
    last_request: Option<Instant>,
    warned: bool,
    /// The window manager asked for an update.
    dirty: bool,
    transaction: Transaction,
    windows: Vec<WindowEntry>,
    shells: Vec<ShellEntry>,
    views: Vec<ViewEntry>,
    outputs: Vec<OutputEntry>,
    next_output: u64,
    seat: Option<LimenSeatV1>,
    /// The window manager destroyed it; it is not announced again.
    seat_destroyed: bool,
    layers: Vec<LayerEntry>,
    key_bindings: Vec<KeyBinding>,
    pointer_bindings: Vec<PointerBinding>,
    gesture_bindings: Vec<GestureBinding>,
    groups: Vec<GroupEntry>,
    /// The keyboard layouts and the active one, as last told.
    reported_layouts: Option<(Vec<String>, u32)>,
    /// `keyboard_locks` as last told.
    reported_locks: Option<u32>,
    /// The switches' states were told (in the seat's first update).
    switches_told: bool,
    /// Switch changes since, in order, to be told with the next update.
    switch_changes: Vec<(crate::input::switches::SwitchKind, bool)>,
    /// The last state told per switch kind.
    told_switches: Vec<(crate::input::switches::SwitchKind, bool)>,
    one_shots: Vec<OneShot>,
    syncs: Vec<SyncRequest>,
    unresponsive_timer: Option<RegistrationToken>,
    /// Retries writing what the window manager's socket did not take.
    flush_timer: Option<RegistrationToken>,
    next_binding: u64,
    /// `set_pointer_tracking(windows)` is in effect.
    pointer_tracking: bool,
    /// The window last reported with `pointer_window` (`None`: nothing
    /// reported since tracking was switched on).
    reported_pointer_window: Option<Option<NodeId>>,
    /// The regions of `set_pointer_regions` (none: nothing is checked).
    pointer_regions: Vec<[i32; 4]>,
    /// The region and block last reported with `pointer_region` (or
    /// counted as such: none once regions are declared).
    reported_pointer_region: (u32, u32),
    /// The features whose events it asked for (`enable_features`).
    features: u32,
    /// The live captures of outputs and of windows last told
    /// (`screen_capture`, capability `capture_state`).
    reported_capture: Option<[u32; 2]>,
}

impl Limen {
    /// The hooks that have an effect changed: told to a window manager that
    /// enabled `effect_hooks`.
    pub(crate) fn wm_effect_hooks_changed(&mut self, mask: u32) {
        let hooks = limen_window_manager_v1::Capabilities::EffectHooks.bits();
        if let Some(s) = self.wm.session.as_ref()
            && s.features & hooks != 0
        {
            s.manager.effect_hooks(mask);
        }
    }
}

impl WmSession {
    /// The live object of `output`, if the window manager has one.
    pub(crate) fn output_object(&self, output: &smithay::output::Output) -> Option<&LimenOutputV1> {
        self.outputs
            .iter()
            .find(|e| &e.output == output && !e.closed)
            .map(|e| &e.object)
    }

    /// The output an output object stands for, by the object's id.
    pub(crate) fn output_by_id(&self, id: u64) -> Option<smithay::output::Output> {
        self.outputs
            .iter()
            .find(|e| e.id == id)
            .and_then(|e| e.output.upgrade())
    }

    /// The window manager destroyed output object `id`.
    pub(crate) fn output_destroyed(&mut self, id: u64) {
        if let Some(entry) = self.outputs.iter_mut().find(|e| e.id == id) {
            entry.closed = true;
        }
    }

    fn window(&self, id: NodeId) -> Option<&WindowEntry> {
        self.windows.iter().find(|w| w.id == id)
    }

    fn window_mut(&mut self, id: NodeId) -> Option<&mut WindowEntry> {
        self.windows.iter_mut().find(|w| w.id == id)
    }
}

/// Something held back for the window manager.
#[derive(Debug)]
enum HoldKind {
    /// A window commit with a new size.
    Buffer,
    /// A commit synced with an update (`sync_next_commit`).
    Sync,
}

#[derive(Debug)]
struct Hold {
    id: u64,
    kind: HoldKind,
    barrier: Barrier,
    client: Client,
    /// The update that reported it (buffer holds) or that it belongs to
    /// (sync holds).
    update: Option<u64>,
    timer: Option<RegistrationToken>,
    /// The window it is of: the window's own commit, or a commit of one of
    /// its decorations.
    window: Option<NodeId>,
    /// Set once the held commit's buffer is ready to be read (its acquire
    /// point or fences signalled); `None` if it never had to wait.
    ready: Option<Arc<AtomicBool>>,
    /// Its update finished, but a commit of the same window (its own, or a
    /// synced decoration's) still waits for its buffer: released together
    /// with it, so both appear in the same frame.
    deferred: bool,
    /// When it was added (the commit).
    added: Instant,
    /// The window's first picture: held until the update that reports it
    /// finishes, at most [`HOLD_CAP`] buffer hold times from the commit, not
    /// the buffer hold time from that update's start. The window is not on
    /// screen yet, and keeping it back costs nothing on screen; shown in the
    /// middle of an update that is still drawing its frame (a frame wait on
    /// a loaded machine), it was shown without it.
    first: bool,
}

/// A window's new buffer is held for the buffer hold time from the update
/// that reports it, and at most this many buffer hold times from its
/// commit (for a window manager stuck in an earlier update).
const HOLD_CAP: u32 = 4;

impl Hold {
    fn is_ready(&self) -> bool {
        self.ready
            .as_ref()
            .is_none_or(|r| r.load(Ordering::Acquire))
    }
}

#[derive(Debug)]
struct ConfigureHold {
    window: NodeId,
    update: Option<u64>,
    timer: Option<RegistrationToken>,
    /// When the window's initial commit was held.
    added: Instant,
}

/// The protocol's state in limen.
pub struct WmState {
    pub global: GlobalId,
    /// The client of the window manager's socket being served, and the
    /// connections waiting for it to go.
    socket_clients: Vec<Client>,
    /// The process those clients belong to (the window manager; it may
    /// open more than one connection, as its scene runtime does).
    socket_pid: Option<i32>,
    socket_waiting: std::collections::VecDeque<std::os::unix::net::UnixStream>,
    pub session: Option<WmSession>,
    pub timeouts: HoldTimeouts,
    next_session: u64,
    holds: Vec<Hold>,
    configure_holds: Vec<ConfigureHold>,
    next_hold: u64,
    /// Changes of finished updates to windows whose held commits still
    /// wait for their buffers (`Hold::deferred`): applied with those
    /// commits, so no frame shows the new place with the old buffer.
    /// In request order.
    deferred_ops: Vec<(NodeId, Op)>,
}

impl std::fmt::Debug for WmState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WmState")
            .field("bound", &self.session.is_some())
            .field("holds", &self.holds.len())
            .finish_non_exhaustive()
    }
}

/// User data of the manager object: the session it belongs to (0 for a
/// rejected second bind).
#[derive(Debug)]
pub struct ManagerData {
    session: u64,
}

impl WmState {
    pub fn new(display: &DisplayHandle, timeouts: HoldTimeouts) -> Self {
        let global = display.create_global::<Limen, LimenWindowManagerV1, ()>(VERSION, ());
        Self {
            global,
            socket_clients: Vec::new(),
            socket_pid: None,
            socket_waiting: std::collections::VecDeque::new(),
            session: None,
            timeouts,
            next_session: 1,
            holds: Vec::new(),
            configure_holds: Vec::new(),
            deferred_ops: Vec::new(),
            next_hold: 1,
        }
    }

    /// Whether a window manager is bound.
    pub fn is_bound(&self) -> bool {
        self.session.is_some()
    }

    /// Whether the window manager is inside an update.
    pub fn in_update(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.update.is_some())
    }

    /// Whether `session` is the bound window manager's.
    pub(crate) fn current(&self, session: u64) -> Option<&WmSession> {
        self.session.as_ref().filter(|s| s.id == session)
    }

    pub(crate) fn current_mut(&mut self, session: u64) -> Option<&mut WmSession> {
        self.session.as_mut().filter(|s| s.id == session)
    }

    /// Number of things held back now (tests look at it).
    pub fn held(&self) -> usize {
        self.holds.len() + self.configure_holds.len()
    }
}

impl GlobalDispatch<LimenWindowManagerV1, ()> for Limen {
    fn bind(
        state: &mut Self,
        _handle: &DisplayHandle,
        client: &Client,
        resource: New<LimenWindowManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        // An id of its own even for a bind refused below, so a refused
        // manager's requests never match a later session.
        let id = state.wm.next_session;
        state.wm.next_session += 1;
        let already = state.wm.session.is_some();
        let manager = data_init.init(
            resource,
            ManagerData {
                session: if already { 0 } else { id },
            },
        );
        let bound = manager.version();
        if bound != VERSION {
            // Another revision: it would read our messages as its own. Told
            // before anything else is sent, and it does not become the WM.
            let message = revision_message(bound);
            tracing::warn!("{message}");
            manager.post_error(limen_window_manager_v1::Error::Revision, message);
            return;
        }
        if already {
            manager.post_error(
                limen_window_manager_v1::Error::AlreadyBound,
                "a window manager is already bound",
            );
            return;
        }
        let process = wm_process(_handle, client);
        tracing::info!(
            session = id,
            process = process.map_or_else(|| "unknown".to_owned(), |p| p.to_string()),
            "a window manager bound"
        );
        // The first event: what limen has beyond the revision's text.
        manager.capabilities(CAPABILITIES);
        // Serials are this window manager's: what an earlier one proposed
        // counts as none.
        for node in state.scene.toplevels_mut() {
            node.dimensions_serial = 0;
            proposals::forget(node.toplevel().wl_surface());
        }
        _handle
            .backend_handle()
            .set_client_max_buffer_size(client.id(), WM_BUFFER_SIZE);
        // Kiosk placement hands over: its views of the newest window go.
        state.kiosk_release_views();
        state.wm.session = Some(WmSession {
            id,
            manager,
            client: client.clone(),
            update: None,
            last_update: 0,
            update_started: None,
            alive_at: None,
            process,
            cpu_at_start: None,
            last_request: None,
            warned: false,
            dirty: true,
            transaction: Transaction::default(),
            windows: Vec::new(),
            shells: Vec::new(),
            views: Vec::new(),
            outputs: Vec::new(),
            next_output: 1,
            seat: None,
            seat_destroyed: false,
            layers: Vec::new(),
            key_bindings: Vec::new(),
            pointer_bindings: Vec::new(),
            gesture_bindings: Vec::new(),
            groups: Vec::new(),
            reported_layouts: None,
            reported_locks: None,
            switches_told: false,
            switch_changes: Vec::new(),
            told_switches: Vec::new(),
            one_shots: Vec::new(),
            syncs: Vec::new(),
            unresponsive_timer: None,
            flush_timer: None,
            next_binding: 1,
            pointer_tracking: false,
            reported_pointer_window: None,
            pointer_regions: Vec::new(),
            reported_pointer_region: (0, 0),
            features: 0,
            reported_capture: None,
        });
    }

    fn can_view(client: Client, _global_data: &()) -> bool {
        client
            .get_data::<ClientState>()
            .is_some_and(|data| data.privileged)
    }
}

impl Dispatch<LimenWindowManagerV1, ManagerData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        manager: &LimenWindowManagerV1,
        request: limen_window_manager_v1::Request,
        data: &ManagerData,
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use limen_window_manager_v1::Request;
        let session = data.session;
        match request {
            Request::Stop => {
                if state.wm.current(session).is_some() {
                    manager.finished();
                    state.wm_end_session();
                }
            }
            Request::Destroy => {}
            Request::UpdateFinish => {
                let in_update = state.wm.current(session).and_then(|s| s.update);
                match in_update {
                    Some(update) => state.wm_finish_update(update),
                    None if state.wm.current(session).is_some() => {
                        manager.post_error(
                            limen_window_manager_v1::Error::SequenceOrder,
                            "update_finish without an update in progress",
                        );
                    }
                    None => {}
                }
            }
            Request::UpdateDirty => {
                if let Some(s) = state.wm.current_mut(session) {
                    s.dirty = true;
                }
            }
            Request::GetShellSurface { id, surface } => {
                state.wm_get_shell_surface(session, manager, id, surface, data_init);
            }
            Request::EnableFeatures { features } => {
                let bits = match features {
                    WEnum::Value(v) => v.bits(),
                    WEnum::Unknown(v) => v,
                };
                let hooks = limen_window_manager_v1::Capabilities::EffectHooks.bits();
                let ids = limen_window_manager_v1::Capabilities::CaptureIdentifiers.bits();
                let marks = limen_window_manager_v1::Capabilities::CaptureMarks.bits();
                let shared = limen_window_manager_v1::Capabilities::CaptureState.bits();
                if let Some(s) = state.wm.current_mut(session) {
                    let new = bits & ENABLEABLE & !s.features;
                    s.features |= bits & ENABLEABLE;
                    // The windows there are get theirs, and the live
                    // captures are told, with an update.
                    if new & (ids | marks | shared) != 0 {
                        s.dirty = true;
                    }
                    if new & hooks != 0 {
                        // At once: the hooks that have an effect now.
                        let mask = state.effect_shaders.hooks_told.unwrap_or(0);
                        s.manager.effect_hooks(mask);
                    }
                }
            }
            Request::SwitchEffect { output, dx, dy } => {
                let Some(d) = output.data::<objects::ObjectData>() else {
                    return;
                };
                let found = state
                    .wm
                    .current(session)
                    .and_then(|s| s.output_by_id(d.id.0));
                if let Some(output) = found {
                    state.effect_switch(&output, [dx.signum() as f32, dy.signum() as f32]);
                }
            }
            Request::GetWorkspace { id, workspace_id } => {
                state.wm_get_workspace(session, id, workspace_id, data_init);
            }
            Request::CreateWindowShader {
                id,
                source,
                size,
                flags,
            } => {
                let shader_id = state.next_window_shader_id();
                let resource = data_init.init(id, effects::WindowShaderData { id: shader_id });
                if state.wm.current(session).is_none() {
                    resource.failed("not the current window manager".to_owned());
                    return;
                }
                let bits = match flags {
                    WEnum::Value(v) => v.bits(),
                    WEnum::Unknown(v) => v,
                };
                state.create_window_shader(resource, shader_id, source, size, bits & 1 != 0);
            }
            Request::GetGroup { id } => {
                if state.wm.current(session).is_none() {
                    data_init.init(id, objects::ObjectData::new(0, NodeId(0)));
                    return;
                }
                let group = state.scene.add_group();
                let node = data_init.init(id, objects::ObjectData::new(session, group));
                if let Some(s) = state.wm.current_mut(session) {
                    s.groups.push(GroupEntry { id: group, node });
                }
                state.wm_push(session, crate::scene::transaction::Op::NodeCreated(group));
            }
            // Not while locked: ending the session
            // under the lock may hand the VT to the shell it was started
            // from; nothing the user did at the lock asks for it.
            Request::ExitSession
                if state.wm.current(session).is_some() && state.scene.lock.is_locked() =>
            {
                tracing::warn!("the window manager asked to end the session while locked: ignored");
            }
            Request::ExitSession if state.wm.current(session).is_some() => {
                tracing::info!("the window manager ended the session");
                state.exit_requested = true;
                state.loop_signal.stop();
            }
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: ClientId,
        _resource: &LimenWindowManagerV1,
        data: &ManagerData,
    ) {
        if state.wm.current(data.session).is_some() {
            tracing::info!(session = data.session, "the window manager went away");
            state.wm_end_session();
        }
    }
}

/// The process at the other end of a connection.
fn peer_pid(stream: &std::os::unix::net::UnixStream) -> Option<i32> {
    rustix::net::sockopt::socket_peercred(stream)
        .ok()
        .map(|c| c.pid.as_raw_nonzero().get())
}

/// The CPU time (user and system, in clock ticks) the process of `client`
/// has used, from `/proc/PID/stat`. `None` when it cannot be read, and for
/// a client in limen's own process (the tests' window manager), whose
/// process time is limen's.
/// The window manager's process (see `process`): for a client of the
/// window manager's socket, the one its credentials name; for one the
/// launcher handed in, the one holding the other end of its socket pair
/// (the credentials name the launcher). `None` for limen itself (a test's
/// client) or a process not found.
fn wm_process(dh: &DisplayHandle, client: &Client) -> Option<i32> {
    let pid = client.get_credentials(dh).ok()?.pid;
    let me = std::process::id() as i32;
    if pid <= 0 || pid == me {
        return None;
    }
    let Some(ours) = client.get_data::<ClientState>().and_then(|d| d.socket) else {
        return Some(pid);
    };
    let found = process::peer_inode(ours).and_then(|theirs| process::holding(theirs, pid));
    if found.is_none() {
        tracing::warn!(
            launcher = pid,
            "the window manager's process was not found: a slow update cannot be told from a stuck one by its CPU time"
        );
    }
    found
}

/// The content size a pending commit would give a toplevel: its window
/// geometry, or its surface's size as the commit leaves it: the viewport's
/// destination (or source) if it has one, else the buffer's size in logical
/// pixels (by its scale and transform), as smithay's surface view computes
/// it once the commit applies. `None` if the commit attaches no new buffer.
///
/// The viewport used to be left out, so a client that draws at a
/// fractional scale through a viewport (xwayland-satellite does for X11
/// windows) was reported at its buffer's size, the scale times too large;
/// a window manager that takes the client's size proposed that back, and
/// the window grew by the scale with every configure (found in a soak run).
pub(crate) fn pending_content_size(surface: &WlSurface) -> Option<Size<i32, Logical>> {
    use smithay::wayland::viewporter::ViewportCachedState;
    with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        let attributes = attributes.pending();
        let buffer = match &attributes.buffer {
            Some(BufferAssignment::NewBuffer(buffer)) => buffer.clone(),
            _ => return None,
        };
        let scale = attributes.buffer_scale.max(1);
        let transform = attributes.buffer_transform.into();
        let dimensions = buffer_dimensions(&buffer)?;
        let size = states
            .cached_state
            .get::<ViewportCachedState>()
            .pending()
            .size()
            .unwrap_or_else(|| dimensions.to_logical(scale, transform));
        let geometry = states
            .cached_state
            .get::<SurfaceCachedState>()
            .pending()
            .geometry;
        Some(geometry.map(|g| g.size).unwrap_or(size))
    })
}

impl Limen {
    /// The outputs the window manager's session keeps entries for, by
    /// name; see `Limen::output_residue`.
    pub(crate) fn wm_output_entries(&self) -> Vec<(&'static str, String)> {
        self.wm
            .session
            .iter()
            .flat_map(|s| s.outputs.iter())
            .filter_map(|e| Some(("window manager outputs", e.output.upgrade()?.name())))
            .collect()
    }

    /// A connection to the window manager's socket: served if no other
    /// process has clients there (the window manager may open several), else
    /// kept waiting.
    pub(crate) fn wm_socket_accepted(&mut self, stream: std::os::unix::net::UnixStream) {
        self.wm.socket_waiting.push_back(stream);
        self.wm_socket_admit();
        if !self.wm.socket_waiting.is_empty() {
            tracing::warn!(
                waiting = self.wm.socket_waiting.len(),
                "a connection to the window manager's socket from another process waits until the window manager is gone"
            );
        }
    }

    /// Serves the waiting connections of the window manager's process, and
    /// once none of its clients is left, the next process in line. Called
    /// when one connects and after every dispatch.
    pub(crate) fn wm_socket_admit(&mut self) {
        let dh = self.display_handle.clone();
        self.wm
            .socket_clients
            .retain(|c| dh.backend_handle().get_client_data(c.id()).is_ok());
        if self.wm.socket_clients.is_empty() {
            self.wm.socket_pid = None;
        }
        let mut waiting = std::mem::take(&mut self.wm.socket_waiting);
        let mut kept = std::collections::VecDeque::new();
        while let Some(stream) = waiting.pop_front() {
            let pid = peer_pid(&stream);
            let admit = match self.wm.socket_pid {
                None => true,
                Some(p) => pid == Some(p),
            };
            if !admit {
                kept.push_back(stream);
                continue;
            }
            let data = ClientState {
                privileged: true,
                gone: Some(Arc::clone(&self.clients.selection.client_gone)),
                withheld: Arc::clone(&self.withheld_globals),
                material_shaders: Some(self.material_shaders_allowed()),
                ..ClientState::default()
            };
            match self.display_handle.insert_client(stream, Arc::new(data)) {
                Ok(client) => {
                    dh.backend_handle()
                        .set_client_max_buffer_size(client.id(), WM_BUFFER_SIZE);
                    self.wm.socket_clients.push(client);
                    if self.wm.socket_pid.is_none() {
                        self.wm.socket_pid = pid.or(Some(-1));
                    }
                }
                Err(err) => tracing::warn!("cannot add a client: {err}"),
            }
        }
        self.wm.socket_waiting = kept;
    }

    /// Sequence check for an "update state" request: posts `sequence_order`
    /// and returns false outside an update.
    pub(crate) fn wm_check_update(&self, session: u64) -> bool {
        match self.wm.current(session) {
            Some(s) if s.update.is_some() => true,
            Some(s) => {
                s.manager.post_error(
                    limen_window_manager_v1::Error::SequenceOrder,
                    "update state request outside an update",
                );
                false
            }
            // Inert object of a gone window manager: ignored.
            None => false,
        }
    }

    /// Records an update-state request of the current session.
    pub(crate) fn wm_push(&mut self, session: u64, op: crate::scene::transaction::Op) {
        if let Some(s) = self.wm.current_mut(session) {
            s.transaction.push(op);
            let now = Instant::now();
            s.last_request = Some(now);
            if let Some((at, _)) = &mut s.alive_at {
                *at = now;
            }
        }
    }

    /// The window manager went away (disconnected, stopped or destroyed its
    /// manager object): release everything held, keep windows where they are.
    pub(crate) fn wm_end_session(&mut self) {
        let Some(session) = self.wm.session.take() else {
            return;
        };
        self.workspaces_session_ended(session.id);
        if let Some(timer) = session.unresponsive_timer {
            crate::state::remove_source_later(&self.loop_handle, timer);
        }
        if let Some(timer) = session.flush_timer {
            crate::state::remove_source_later(&self.loop_handle, timer);
        }
        let holds: Vec<u64> = self.wm.holds.iter().map(|h| h.id).collect();
        for id in holds {
            self.release_hold(id);
        }
        // What it asked for still applies, with the commits it waited for.
        self.apply_deferred_ops(None);
        let windows: Vec<NodeId> = self.wm.configure_holds.iter().map(|h| h.window).collect();
        for window in windows {
            self.release_configure(window);
        }
        self.release_input();
        let now = self.backend.now();
        for node in self.scene.toplevels_mut() {
            if node.props.direct {
                node.props.direct = false;
                node.props.position.release([0.0, 0.0], now);
            }
        }
        // Members of groups keep where they are drawn.
        self.scene.remove_groups(now);
        // A gesture a binding holds stays withheld until it ends.
        if let Some(held) = &mut self.input.gesture {
            held.binding = None;
        }
        let layers: Vec<NodeId> = self.scene.layers().map(|l| l.id).collect();
        for id in layers {
            if let Some(layer) = self.scene.layer_mut(id) {
                layer.position_override = None;
                layer.hidden = false;
            }
        }
        self.input.pointer_op = None;
        // Its key remaps went with it: no window manager, no table.
        if self.input.remap.has_table() {
            self.set_key_remaps(Vec::new());
        }
        self.input
            .swallowed_keys
            .values_mut()
            .for_each(|b| *b = None);
        self.input
            .swallowed_buttons
            .values_mut()
            .for_each(|b| *b = None);
        drop(session);
        self.windows_changed();
        self.mark_changed();
    }

    // Holds.

    fn add_hold(
        &mut self,
        kind: HoldKind,
        barrier: Barrier,
        client: Client,
        timeout: Option<Duration>,
        surface: &WlSurface,
        window: Option<NodeId>,
    ) {
        let id = self.wm.next_hold;
        self.wm.next_hold += 1;
        let timer = timeout.and_then(|timeout| self.hold_timer(id, timeout));
        self.wm.holds.push(Hold {
            id,
            kind,
            barrier,
            client,
            update: None,
            timer,
            window,
            ready: super::dmabuf::commit_readiness(surface),
            deferred: false,
            added: Instant::now(),
            first: false,
        });
    }

    fn hold_timer(&mut self, id: u64, timeout: Duration) -> Option<RegistrationToken> {
        self.loop_handle
            .insert_source(Timer::from_duration(timeout), move |_, _, state| {
                crate::wakes::woke("wm-hold-timeout");
                tracing::debug!(hold = id, "hold timed out");
                let window = state
                    .wm
                    .holds
                    .iter_mut()
                    .find(|h| h.id == id)
                    .and_then(|h| {
                        h.timer = None;
                        h.deferred.then_some(h.window).flatten()
                    });
                state.release_hold(id);
                // The holds deferred with it (its window's synced
                // decoration, say) waited for the same moment: they go too,
                // or one whose buffer never becomes ready stays held for
                // good.
                if let Some(window) = window {
                    let group: Vec<u64> = state
                        .wm
                        .holds
                        .iter()
                        .filter(|h| h.deferred && h.window == Some(window))
                        .map(|h| h.id)
                        .collect();
                    for id in group {
                        state.release_hold(id);
                    }
                    state.apply_deferred_ops(Some(window));
                }
                TimeoutAction::Drop
            })
            .ok()
    }

    /// A buffer hold reached the window manager in the update that starts
    /// now: from here it has the buffer hold time to answer, however long
    /// the commit waited for this update (the window manager was busy with
    /// the one before, a redraw of its own maybe), but no longer than
    /// [`HOLD_CAP`] buffer hold times since the commit.
    fn hold_reported(&mut self, id: u64) {
        let buffer = self.wm.timeouts.buffer;
        let Some(hold) = self.wm.holds.iter_mut().find(|h| h.id == id) else {
            return;
        };
        let Some(old) = hold.timer.take() else {
            return;
        };
        let left = (buffer * HOLD_CAP).saturating_sub(hold.added.elapsed());
        let timeout = if hold.first { left } else { buffer.min(left) };
        self.loop_handle.remove(old);
        let timer = self.hold_timer(id, timeout);
        if let Some(hold) = self.wm.holds.iter_mut().find(|h| h.id == id) {
            hold.timer = timer;
        }
    }

    fn release_hold(&mut self, id: u64) {
        let Some(index) = self.wm.holds.iter().position(|h| h.id == id) else {
            return;
        };
        let hold = self.wm.holds.remove(index);
        if let Some(timer) = hold.timer {
            crate::state::remove_source_later(&self.loop_handle, timer);
        }
        hold.barrier.signal();
        let dh = self.display_handle.clone();
        // A client that went gets nothing applied: its surfaces were
        // cleaned up, and a commit applied now would put its buffer back
        // into the state of a surface something may still hold.
        let alive = dh
            .backend_handle()
            .get_client_data(hold.client.id())
            .is_ok();
        if alive && let Some(data) = hold.client.get_data::<ClientState>() {
            data.compositor_state.blocker_cleared(self, &dh);
        }
        self.mark_changed();
    }

    /// A commit that waited for its buffer became ready: the holds kept
    /// back for it are released together, for every window none of whose
    /// deferred holds still waits.
    pub(crate) fn wm_commit_ready(&mut self) {
        let windows: Vec<NodeId> = self
            .wm
            .holds
            .iter()
            .filter(|h| h.deferred)
            .filter_map(|h| h.window)
            .collect();
        for window in windows {
            let group: Vec<&Hold> = self
                .wm
                .holds
                .iter()
                .filter(|h| h.deferred && h.window == Some(window))
                .collect();
            if group.is_empty() || !group.iter().all(|h| h.is_ready()) {
                continue;
            }
            let ids: Vec<u64> = group.iter().map(|h| h.id).collect();
            for id in ids {
                self.release_hold(id);
            }
            self.apply_deferred_ops(Some(window));
        }
    }

    /// Called before a toplevel commit is applied: a commit with a new
    /// content size is held until the window manager has seen the size.
    pub(crate) fn window_pre_commit(&mut self, surface: &WlSurface) {
        let Some(id) = self.scene.node_for_surface(surface) else {
            return;
        };
        let Some(size) = pending_content_size(surface) else {
            return;
        };
        // Which proposal this commit answers (0: none, a size of its own).
        let serial = proposals::answered(surface);
        let node = self.scene.node_mut(id).unwrap();
        let first = node.latest_size.is_none();
        if node.latest_size == Some(size) {
            // The same size: reported (without holding the buffer) when it
            // answers a proposal newer than the one reported, so a proposal
            // the window could not take is answered too.
            if serial != 0 && serial != node.dimensions_serial {
                node.dimensions_serial = serial;
                self.mark_changed();
            }
            return;
        }
        node.latest_size = Some(size);
        node.dimensions_serial = serial;
        if self.wm.session.is_none() {
            return;
        }
        let Some(client) = surface.client() else {
            return;
        };
        let barrier = Barrier::new(false);
        add_blocker(surface, barrier.clone());
        // Until the update that reports it starts, the cap; then the hold
        // time from there (`hold_reported`).
        let timeout = self.wm.timeouts.buffer * HOLD_CAP;
        self.add_hold(
            HoldKind::Buffer,
            barrier,
            client,
            Some(timeout),
            surface,
            Some(id),
        );
        if let Some(hold) = self.wm.holds.last_mut() {
            hold.first = first;
        }
    }

    /// Called before a decoration or shell surface commit is applied: the
    /// first commit after `sync_next_commit` waits for the update.
    pub(crate) fn sync_pre_commit(&mut self, surface: &WlSurface) {
        let Some(session) = &mut self.wm.session else {
            return;
        };
        let Some(sync) = session
            .syncs
            .iter_mut()
            .find(|s| &s.surface == surface && !s.committed)
        else {
            return;
        };
        sync.committed = true;
        let update = sync.update;
        let Some(client) = surface.client() else {
            return;
        };
        let barrier = Barrier::new(false);
        add_blocker(surface, barrier.clone());
        let window = self.scene.decoration_for_surface(surface).map(|(w, _)| w);
        self.add_hold(HoldKind::Sync, barrier, client, None, surface, window);
        if let Some(hold) = self.wm.holds.last_mut() {
            hold.update = Some(update);
        }
    }

    /// The initial configure of a new window waits for the update that
    /// announces it. Returns false (send it now) when no window manager is
    /// bound.
    pub(crate) fn hold_initial_configure(&mut self, window: NodeId) -> bool {
        if self.wm.session.is_none() {
            return false;
        }
        if self.wm.configure_holds.iter().any(|h| h.window == window) {
            return true;
        }
        let timer = self.configure_hold_timer(window, self.wm.timeouts.configure);
        self.wm.configure_holds.push(ConfigureHold {
            window,
            update: None,
            timer,
            added: Instant::now(),
        });
        true
    }

    fn configure_hold_timer(
        &mut self,
        window: NodeId,
        timeout: Duration,
    ) -> Option<RegistrationToken> {
        self.loop_handle
            .insert_source(Timer::from_duration(timeout), move |_, _, state| {
                crate::wakes::woke("wm-configure-hold-timeout");
                tracing::debug!(?window, "initial configure hold timed out");
                if let Some(hold) = state
                    .wm
                    .configure_holds
                    .iter_mut()
                    .find(|h| h.window == window)
                {
                    hold.timer = None;
                }
                state.release_configure(window);
                TimeoutAction::Drop
            })
            .ok()
    }

    /// An initial configure hold reached the window manager in the update
    /// that starts now: as for a buffer hold ([`Self::hold_reported`]),
    /// the window manager has the configure hold time from here, but no
    /// longer than [`HOLD_CAP`] of them since the initial commit
    /// (the time ran from the commit, and a window manager busy with an
    /// earlier update had less than it was told).
    fn configure_hold_reported(&mut self, window: NodeId) {
        let configure = self.wm.timeouts.configure;
        let Some(hold) = self
            .wm
            .configure_holds
            .iter_mut()
            .find(|h| h.window == window)
        else {
            return;
        };
        let Some(old) = hold.timer.take() else {
            return;
        };
        let left = (configure * HOLD_CAP).saturating_sub(hold.added.elapsed());
        self.loop_handle.remove(old);
        let timer = self.configure_hold_timer(window, configure.min(left));
        if let Some(hold) = self
            .wm
            .configure_holds
            .iter_mut()
            .find(|h| h.window == window)
        {
            hold.timer = timer;
        }
    }

    fn release_configure(&mut self, window: NodeId) {
        let Some(index) = self
            .wm
            .configure_holds
            .iter()
            .position(|h| h.window == window)
        else {
            return;
        };
        let hold = self.wm.configure_holds.remove(index);
        if let Some(timer) = hold.timer {
            crate::state::remove_source_later(&self.loop_handle, timer);
        }
        if let Some(node) = self.scene.node(window) {
            let toplevel = node.toplevel();
            if toplevel.alive() && !toplevel.is_initial_configure_sent() {
                self.apply_decoration_mode(window);
                proposals::send_configure(self.scene.node(window).unwrap().toplevel());
            }
        }
    }

    /// Puts the decoration mode for a window into its pending state.
    pub(crate) fn apply_decoration_mode(&self, window: NodeId) {
        use smithay::reexports::wayland_protocols::xdg::decoration::zv1::server::zxdg_toplevel_decoration_v1::Mode;
        let Some(node) = self.scene.node(window) else {
            return;
        };
        if node.decoration_hint == 0 {
            return;
        }
        // Without a window manager limen asks for server-side decorations
        // (nobody draws them, but neither does the client); with one, the
        // window manager decides, client-side by default.
        let mode = match node.decoration_mode {
            Some(1) => Mode::ServerSide,
            Some(_) => Mode::ClientSide,
            None if self.wm.session.is_some() => Mode::ClientSide,
            None => Mode::ServerSide,
        };
        node.toplevel()
            .with_pending_state(|state| state.decoration_mode = Some(mode));
    }

    // One-shot events from input and clients.

    fn wm_queue(&mut self, event: OneShot) {
        if let Some(session) = &mut self.wm.session {
            // Clients' requests (a bell, maximize, move) queue here while
            // an update is open: a bounded number (`protocol::limits`).
            if session.one_shots.len() >= crate::protocol::limits::MAX_WM_EVENTS {
                tracing::debug!("the window manager's event queue is full: an event dropped");
                return;
            }
            session.one_shots.push(event);
        }
    }

    pub(crate) fn wm_enabled_key_bindings(&self) -> Vec<KeyBindingSpec> {
        self.wm
            .session
            .as_ref()
            .map(|s| {
                s.key_bindings
                    .iter()
                    .filter(|b| b.enabled)
                    .map(|b| KeyBindingSpec {
                        id: b.id,
                        keysym: b.keysym,
                        modifiers: b.modifiers,
                        when_locked: b.when_locked,
                        inhibitable: b.inhibitable,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn wm_enabled_pointer_bindings(&self) -> Vec<PointerBindingSpec> {
        self.wm
            .session
            .as_ref()
            .map(|s| {
                s.pointer_bindings
                    .iter()
                    .filter(|b| b.enabled)
                    .map(|b| PointerBindingSpec {
                        id: b.id,
                        button: b.button,
                        modifiers: b.modifiers,
                        wheel: b.wheel,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn wm_enabled_gesture_bindings(&self) -> Vec<GestureBindingSpec> {
        self.wm
            .session
            .as_ref()
            .map(|s| {
                s.gesture_bindings
                    .iter()
                    .filter(|b| b.enabled)
                    .filter_map(|b| {
                        Some(GestureBindingSpec {
                            id: b.id,
                            kind: b.kind?,
                            fingers: b.fingers,
                            modifiers: b.modifiers,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(crate) fn wm_gesture_begin(&mut self, id: u64, window: Option<NodeId>, at: [f64; 2]) {
        self.wm_queue(OneShot::GestureBegin(id, window, at));
    }

    /// Queues the gesture's totals, replacing totals of the same binding
    /// that were not sent yet (nothing of it queued after them).
    pub(crate) fn wm_gesture_update(&mut self, id: u64, totals: GestureTotals) {
        let Some(session) = &mut self.wm.session else {
            return;
        };
        let last = session.one_shots.iter_mut().rev().find(|e| {
            matches!(e, OneShot::GestureBegin(b, ..) | OneShot::GestureUpdate(b, _) | OneShot::GestureEnd(b, ..) if *b == id)
        });
        if let Some(OneShot::GestureUpdate(_, queued)) = last {
            *queued = totals;
        } else {
            session.one_shots.push(OneShot::GestureUpdate(id, totals));
        }
    }

    pub(crate) fn wm_gesture_end(&mut self, id: u64, cancelled: bool, velocity: [f64; 2]) {
        self.wm_queue(OneShot::GestureEnd(id, cancelled, velocity));
    }

    pub(crate) fn wm_key_binding_pressed(&mut self, id: u64) {
        self.wm_queue(OneShot::KeyPressed(id));
    }

    pub(crate) fn wm_key_binding_released(&mut self, id: u64) {
        self.wm_queue(OneShot::KeyReleased(id));
    }

    /// The panic combination was pressed (`input::remap`): told to a window
    /// manager that enabled `key_remaps`.
    pub(crate) fn wm_key_panic(&mut self) {
        if self.wm_enabled(limen_window_manager_v1::Capabilities::KeyRemaps) {
            self.wm_queue(OneShot::KeyPanic);
        }
    }

    pub(crate) fn wm_pointer_binding_pressed(
        &mut self,
        id: u64,
        window: Option<NodeId>,
        at: [f64; 2],
    ) {
        self.wm_queue(OneShot::PointerPressed(id, window, at));
    }

    pub(crate) fn wm_pointer_binding_released(&mut self, id: u64) {
        self.wm_queue(OneShot::PointerReleased(id));
    }

    pub(crate) fn wm_pointer_op_started(&mut self, start: [f64; 2]) {
        self.wm_queue(OneShot::PointerOpStarted(start));
    }

    pub(crate) fn wm_pointer_op_released(&mut self, velocity: [f64; 2]) {
        self.wm_queue(OneShot::PointerOpRelease(velocity));
    }

    pub(crate) fn wm_window_interaction(&mut self, id: NodeId) {
        self.wm_queue(OneShot::WindowInteraction(id));
    }

    pub(crate) fn wm_shell_interaction(&mut self, id: NodeId) {
        self.wm_queue(OneShot::ShellInteraction(id));
    }

    pub(crate) fn wm_bell(&mut self, window: Option<NodeId>) {
        self.wm_queue(OneShot::Bell(window));
    }

    pub(crate) fn wm_window_request(&mut self, id: NodeId, request: WindowRequest) {
        self.wm_queue(OneShot::WindowRequest(id, request));
    }

    /// A client asked something of workspace `key` (`protocol::workspaces`).
    pub(crate) fn wm_workspace_request(&mut self, key: u64, ask: super::workspaces::Ask) {
        self.wm_queue(OneShot::WorkspaceRequest(key, ask));
    }

    /// Whether the window manager enabled the events of `feature`
    /// (`enable_features`).
    pub(crate) fn wm_enabled(&self, feature: limen_window_manager_v1::Capabilities) -> bool {
        self.wm
            .session
            .as_ref()
            .is_some_and(|s| s.features & feature.bits() != 0)
    }

    /// A request of the current update was made (a sign of life, as
    /// `wm_push` notes).
    pub(crate) fn wm_note_request(&mut self, session: u64) {
        if let Some(s) = self.wm.current_mut(session) {
            let now = Instant::now();
            s.last_request = Some(now);
            if let Some((at, _)) = &mut s.alive_at {
                *at = now;
            }
        }
    }

    // The update sequence.

    /// Starts an update if the window manager is idle and something changed.
    /// Called after every dispatch.
    pub(crate) fn wm_maybe_start_update(&mut self) {
        if !self.wm.socket_waiting.is_empty() {
            self.wm_socket_admit();
        }
        self.gesture_after_unlock();
        let Some(session) = &self.wm.session else {
            return;
        };
        if session.update.is_some() {
            return;
        }
        let pointer_moved = self.input.pointer_op.is_some_and(|op| op.moved);
        let changed = session.dirty
            || !session.one_shots.is_empty()
            || pointer_moved
            || self.wm_has_state_changes();
        if !changed {
            return;
        }
        crate::wakes::count("wm-updates", 1);
        self.wm_send_changes();
        let session = self.wm.session.as_mut().unwrap();
        session.dirty = false;
        session.last_update += 1;
        let update = session.last_update;
        session.update = Some(update);
        session.update_started = Some(Instant::now());
        let cpu = session.process.and_then(process::cpu_time);
        session.alive_at = Some((Instant::now(), cpu));
        session.cpu_at_start = cpu;
        session.last_request = None;
        session.warned = false;
        session.manager.update_start();
        let session_id = session.id;

        let mut reported = Vec::new();
        for hold in &mut self.wm.holds {
            if matches!(hold.kind, HoldKind::Buffer) && hold.update.is_none() {
                hold.update = Some(update);
                reported.push(hold.id);
            }
        }
        for id in reported {
            self.hold_reported(id);
        }
        let mut reported = Vec::new();
        for hold in &mut self.wm.configure_holds {
            if hold.update.is_none() {
                hold.update = Some(update);
                reported.push(hold.window);
            }
        }
        for window in reported {
            self.configure_hold_reported(window);
        }
        if let Some(hold) = &mut self.input.hold
            && hold.reported_in.is_none()
        {
            hold.reported_in = Some(update);
        }

        // The first look halfway: a warning while there is time.
        let timeout = self.wm.timeouts.unresponsive / 2;
        let timer = self
            .loop_handle
            .insert_source(Timer::from_duration(timeout), move |_, _, state| {
                crate::wakes::woke("wm-unresponsive-check");
                state.wm_unresponsive_check(session_id, update)
            })
            .ok();
        self.wm.session.as_mut().unwrap().unresponsive_timer = timer;
    }

    /// A look at an update still open, halfway through the unresponsive
    /// timeout and then at each timeout after the last sign of life: the
    /// window manager is disconnected unless it showed a sign of life (a
    /// request of the update, or CPU time of its process) within the
    /// timeout, or once the update has been open [`UNRESPONSIVE_CAP`] times
    /// the timeout (see the module documentation). The first look that
    /// finds the update still open warns, saying what the update has done,
    /// so that a window manager ended later has a line saying why before
    /// the one that ends it.
    fn wm_unresponsive_check(&mut self, session_id: u64, update: u64) -> TimeoutAction {
        let timeout = self.wm.timeouts.unresponsive;
        let Some(session) = self.wm.current_mut(session_id) else {
            return TimeoutAction::Drop;
        };
        if session.update != Some(update) {
            return TimeoutAction::Drop;
        }
        let now = Instant::now();
        let started = session.update_started.unwrap_or(now);
        let cpu = session.process.and_then(process::cpu_time);
        let (seen, cpu_then) = session.alive_at.unwrap_or((started, None));
        let busy = cpu.zip(cpu_then).is_some_and(|(cpu, then)| cpu > then);
        let seen = if busy { now } else { seen };
        session.alive_at = Some((seen, cpu));
        let next = (seen + timeout).saturating_duration_since(now);
        let cap = (started + timeout * UNRESPONSIVE_CAP).saturating_duration_since(now);
        let open = started.elapsed();
        let requests = session.transaction.ops.len();
        let last_request = session.last_request.map_or_else(
            || "none".to_owned(),
            |at| format!("{:.1} s ago", at.elapsed().as_secs_f64()),
        );
        let cpu_used = match (cpu, session.cpu_at_start) {
            (Some(cpu), Some(start)) => {
                format!("{} ms", process::ticks_ms(cpu.saturating_sub(start)))
            }
            _ => "unknown (its process was not found)".to_owned(),
        };
        let process = session
            .process
            .map_or_else(|| "unknown".to_owned(), |p| p.to_string());
        if !next.is_zero() && !cap.is_zero() {
            let ends_in = next.min(cap);
            if !std::mem::replace(&mut session.warned, true) {
                tracing::warn!(
                    update,
                    open = ?open,
                    requests,
                    last_request,
                    cpu_used,
                    process,
                    "the window manager has not finished an update; it is ended if it shows no sign of life \
                     (a request of the update, or CPU time) within {:.1} s",
                    ends_in.as_secs_f64()
                );
            } else {
                tracing::debug!(
                    update,
                    open = ?open,
                    cpu_used,
                    "the window manager is slow with an update; it is alive, so it keeps its connection"
                );
            }
            return TimeoutAction::ToDuration(ends_in);
        }
        session.unresponsive_timer = None;
        tracing::warn!(
            update,
            waited = ?open,
            requests,
            last_request,
            cpu_used,
            process,
            "the window manager did not finish an update in time"
        );
        session.manager.post_error(
            limen_window_manager_v1::Error::Unresponsive,
            "the update was not finished in time",
        );
        self.wm_end_session();
        TimeoutAction::Drop
    }

    /// Writes what the window manager's connection has queued, and while
    /// its socket does not take all of it, tries again shortly (a window
    /// manager catching up does not wake limen by reading). Called after
    /// every dispatch, once the clients were flushed.
    pub(crate) fn wm_flush(&mut self) {
        let Some(session) = self.wm.session.as_mut() else {
            return;
        };
        if session.flush_timer.is_some() {
            return;
        }
        let client = session.client.id();
        let pending = matches!(
            self.display_handle.backend_handle().flush(Some(client)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock
        );
        if !pending {
            return;
        }
        let id = session.id;
        let timer = self
            .loop_handle
            .insert_source(Timer::from_duration(FLUSH_RETRY), move |_, _, state| {
                crate::wakes::woke("wm-flush-retry");
                let Some(session) = state.wm.current_mut(id) else {
                    return TimeoutAction::Drop;
                };
                let client = session.client.id();
                match state.display_handle.backend_handle().flush(Some(client)) {
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        TimeoutAction::ToDuration(FLUSH_RETRY)
                    }
                    _ => {
                        session.flush_timer = None;
                        TimeoutAction::Drop
                    }
                }
            })
            .ok();
        self.wm.session.as_mut().unwrap().flush_timer = timer;
    }

    /// `update_finish`: applies the update, sends configures, releases what
    /// was held for it.
    fn wm_finish_update(&mut self, update: u64) {
        let session = self.wm.session.as_mut().unwrap();
        session.update = None;
        session.update_started = None;
        session.alive_at = None;
        if let Some(timer) = session.unresponsive_timer.take() {
            crate::state::remove_source_later(&self.loop_handle, timer);
        }
        let transaction = std::mem::take(&mut session.transaction);

        // A synced surface must have committed.
        let mut missing = Vec::new();
        for sync in std::mem::take(&mut session.syncs) {
            if sync.update != update {
                session.syncs.push(sync);
            } else if !sync.committed {
                missing.push(sync.object);
            }
        }
        if !missing.is_empty() {
            use limen_protocols::window_management::server::{
                limen_decoration_v1, limen_shell_surface_v1,
            };
            let message = "no commit between sync_next_commit and update_finish";
            for object in missing {
                match object {
                    SyncObject::Decoration(d) => {
                        d.post_error(limen_decoration_v1::Error::NoCommit, message)
                    }
                    SyncObject::Shell(s) => {
                        s.post_error(limen_shell_surface_v1::Error::NoCommit, message)
                    }
                }
            }
            // The window manager is disconnected; its session ends then.
            return;
        }

        // Windows whose held commits of this update (or of an earlier one)
        // still wait for their buffers: their place, size, clip and
        // decorations' offsets change when those commits apply, not now
        // (a left-edge resize drew the new position with the
        // old buffer).
        let waiting = self.wm_windows_waiting(update);
        let mut now = Transaction::default();
        for op in transaction.ops {
            match self.deferrable(&op) {
                Some(window) if waiting.contains(&window) => {
                    self.wm.deferred_ops.push((window, op));
                }
                _ => now.push(op),
            }
        }
        let applied = self.apply_transaction(now);
        self.wm_after_apply(applied);
        let session_id = self.wm.session.as_ref().map_or(0, |s| s.id);
        self.workspaces_apply(session_id);

        // New windows get their initial configure now, with what this
        // update chose.
        let windows: Vec<NodeId> = self
            .wm
            .configure_holds
            .iter()
            .filter(|h| h.update.is_some_and(|u| u <= update))
            .map(|h| h.window)
            .collect();
        for window in windows {
            self.release_configure(window);
        }
        // Held buffers and synced commits appear in the same frame. A
        // window whose new buffer or synced decoration still waits for its
        // buffer to be ready keeps all of them held until it is (bounded by
        // the buffer hold's timeout): released by `wm_commit_ready`.
        let due: Vec<(u64, Option<NodeId>)> = self
            .wm
            .holds
            .iter()
            .filter(|h| h.update.is_some_and(|u| u <= update) && !h.deferred)
            .map(|h| (h.id, h.window))
            .collect();
        let waiting: Vec<NodeId> = due
            .iter()
            .filter_map(|(id, window)| {
                let hold = self.wm.holds.iter().find(|h| h.id == *id)?;
                (!hold.is_ready()).then_some(*window)?
            })
            .collect();
        for (id, window) in due {
            if window.is_some_and(|w| waiting.contains(&w)) {
                let Some(hold) = self.wm.holds.iter_mut().find(|h| h.id == id) else {
                    continue;
                };
                hold.deferred = true;
                // A hold without a timer (a synced decoration's) is bounded
                // by the buffer hold time from here.
                if hold.timer.is_none() {
                    let timeout = self.wm.timeouts.buffer;
                    let timer = self.hold_timer(id, timeout);
                    if let Some(hold) = self.wm.holds.iter_mut().find(|h| h.id == id) {
                        hold.timer = timer;
                    }
                }
            } else {
                self.release_hold(id);
            }
        }
        if self
            .input
            .hold
            .as_ref()
            .is_some_and(|h| h.reported_in.is_some_and(|u| u <= update))
        {
            self.release_input();
        }
        self.mark_changed();
    }

    /// The windows whose holds are kept back at the end of `update`: a
    /// held commit due with it (or deferred already) of the window still
    /// waits for its buffer.
    fn wm_windows_waiting(&self, update: u64) -> Vec<NodeId> {
        let mut windows: Vec<NodeId> = self
            .wm
            .holds
            .iter()
            .filter(|h| h.deferred || (h.update.is_some_and(|u| u <= update) && !h.is_ready()))
            .filter_map(|h| h.window)
            .collect();
        windows.sort_unstable();
        windows.dedup();
        windows
    }

    /// The window a change of the window manager draws differently, if it
    /// is one that waits with a held commit: where the window is, how big,
    /// clipped, shown, and its decorations' offsets. Stacking, focus,
    /// states and configures are not held back (they are not part of the
    /// picture of one window, or the client must hear of them).
    fn deferrable(&self, op: &Op) -> Option<NodeId> {
        match op {
            Op::Position(id, _)
            | Op::Size(id, _)
            | Op::Scale(id, _)
            | Op::Opacity(id, _)
            | Op::Clip(id, _)
            | Op::Show(id)
            | Op::Hide(id)
            | Op::BeginDirect(id)
            | Op::DirectPosition(id, _)
            | Op::EndDirect(id, _) => self.scene.node(*id).map(|n| n.id),
            Op::DecorationOffset(decoration, _) => self
                .scene
                .toplevels()
                .find(|w| w.decorations.iter().any(|d| d.id == *decoration))
                .map(|w| w.id),
            _ => None,
        }
    }

    /// Applies the changes held back with `window`'s commits (all of them
    /// with `None`), now that those commits apply.
    fn apply_deferred_ops(&mut self, window: Option<NodeId>) {
        let (ops, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.wm.deferred_ops)
            .into_iter()
            .partition(|(w, _)| window.is_none_or(|window| *w == window));
        self.wm.deferred_ops = kept;
        if ops.is_empty() {
            return;
        }
        let transaction = Transaction {
            ops: ops.into_iter().map(|(_, op)| op).collect(),
        };
        let applied = self.apply_transaction(transaction);
        self.wm_after_apply(applied);
    }

    /// A switch's combined state changed (`input::switches`): told with
    /// the next update, in order; a change alone starts one (after the
    /// dispatch, `wm_has_state_changes`). Before the seat's first update
    /// its states are told then.
    pub(crate) fn wm_switch_changed(&mut self, kind: crate::input::switches::SwitchKind, on: bool) {
        if let Some(session) = &mut self.wm.session
            && session.switches_told
            && !session.seat_destroyed
        {
            session.switch_changes.push((kind, on));
        }
    }

    fn wm_after_apply(&mut self, applied: Applied) {
        if let Some(session) = &mut self.wm.session {
            for (id, enabled) in applied.key_bindings {
                if let Some(b) = session.key_bindings.iter_mut().find(|b| b.id == id) {
                    b.enabled = enabled;
                }
            }
            for (id, flags) in applied.key_binding_switches {
                if let Some(b) = session.key_bindings.iter_mut().find(|b| b.id == id) {
                    b.when_locked = flags & SWITCH_WHEN_LOCKED != 0;
                    b.inhibitable = flags & SWITCH_NOT_INHIBITABLE == 0;
                }
            }
            for (id, enabled) in applied.pointer_bindings {
                if let Some(b) = session.pointer_bindings.iter_mut().find(|b| b.id == id) {
                    b.enabled = enabled;
                }
            }
            for (id, enabled) in applied.gesture_bindings {
                if let Some(b) = session.gesture_bindings.iter_mut().find(|b| b.id == id) {
                    b.enabled = enabled;
                }
            }
            for (id, position) in applied.direct_started {
                session.one_shots.push(OneShot::DirectStarted(id, position));
            }
        }
        if let Some(active) = applied.pointer_op {
            self.set_pointer_op(active);
        }
        if let Some(index) = applied.keyboard_layout {
            self.set_keyboard_layout(index);
        }
        // After the update's focus requests and targets.
        if let Some([x, y]) = applied.warp_pointer {
            self.warp_pointer(x, y);
        }
        // After the update's focus requests (`apply_transaction` moved the
        // focus already); ignored while locked.
        for _ in 0..applied.toggle_inhibitor {
            self.toggle_shortcuts_inhibitor();
        }
        if let Some(on) = applied.pointer_tracking
            && let Some(session) = &mut self.wm.session
            && session.pointer_tracking != on
        {
            session.pointer_tracking = on;
            // Switched on: the window under the pointer is reported anew.
            session.reported_pointer_window = None;
        }
        if let Some(rules) = applied.key_remaps {
            self.set_key_remaps(rules);
        }
        if let Some(regions) = applied.pointer_regions
            && let Some(session) = &mut self.wm.session
        {
            session.pointer_regions = regions;
            // The pointer counts as in none of the new regions until the
            // next update says otherwise.
            session.reported_pointer_region = (0, 0);
        }
    }

    /// The declared region the pointer is in (from 1; 0 for none) and what
    /// holds it there (`pointer_region_block`; none outside every region).
    /// `None` while no region is declared: nothing is checked then.
    fn pointer_region_now(&self) -> Option<(u32, u32)> {
        use limen_seat_v1::PointerRegionBlock as Block;
        let session = self.wm.session.as_ref()?;
        if session.pointer_regions.is_empty() || session.seat_destroyed {
            return None;
        }
        let region = region_at(&session.pointer_regions, self.input.pointer);
        if region == 0 {
            return Some((0, 0));
        }
        let mut block = Block::None;
        if !self.input.pressed_buttons.is_empty() || self.input.pointer_op.is_some() {
            block |= Block::Buttons;
        }
        // The surface with pointer focus is one of the overlay layer (a
        // launcher, a menu of the shell's over everything).
        let overlay = || {
            self.input.pointer_focus.as_ref().is_some_and(|focus| {
                self.scene
                    .layers()
                    .any(|l| l.surface.layer() == Layer::Overlay && l.surface.wl_surface() == focus)
            })
        };
        let grabbed = self.seat.get_pointer().is_some_and(|p| p.is_grabbed());
        if grabbed || overlay() {
            block |= Block::Grab;
        }
        if self
            .input
            .pointer_focus
            .as_ref()
            .is_some_and(|surface| self.pointer_constrained(surface))
        {
            block |= Block::Constraint;
        }
        if self.scene.lock.is_locked() {
            block |= Block::Locked;
        }
        Some((region, block.bits()))
    }

    /// The window under the pointer as the window manager may be told it:
    /// one it has a live object for. `None` while tracking is off or a
    /// pointer operation runs (nothing to report then).
    /// The pointer entered or left a declared region (a hot corner) since
    /// the window manager was told.
    pub(crate) fn wm_pointer_region_changed(&self) -> bool {
        let Some(session) = &self.wm.session else {
            return false;
        };
        self.pointer_region_now()
            .is_some_and(|now| now != session.reported_pointer_region)
    }

    fn trackable_pointer_window(&self) -> Option<Option<NodeId>> {
        let session = self.wm.session.as_ref()?;
        // While locked the pointer is the lock's: nothing is reported.
        if !session.pointer_tracking
            || self.input.pointer_op.is_some()
            || self.scene.lock.is_locked()
        {
            return None;
        }
        // As picked with the motion told to clients, or when the scene
        // changed under a still pointer (`input::pointer`): no hit test of
        // its own after every dispatch.
        let window = self
            .input
            .pointer_window
            .filter(|id| session.window(*id).is_some_and(|w| !w.closed));
        Some(window)
    }

    // Reporting.

    fn window_report(&self, id: NodeId) -> Option<WindowReport> {
        let node = self.scene.node(id)?;
        let toplevel = node.toplevel();
        let parent = toplevel
            .parent()
            .and_then(|surface| self.scene.node_for_surface(&surface));
        let (min, max) = with_states(toplevel.wl_surface(), |states| {
            let mut cached = states.cached_state.get::<SurfaceCachedState>();
            let current = cached.current();
            (current.min_size, current.max_size)
        });
        Some(WindowReport {
            app_id: node.app_id(),
            title: node.title(),
            parent,
            size_hints: [min.w, min.h, max.w, max.h],
            dimensions: node.latest_size.map(|s| (s.w, s.h, node.dimensions_serial)),
            decoration_hint: node.decoration_hint,
            urgent: node.urgent,
            modal: super::shell_ext::window_extras(toplevel.wl_surface()).modal,
            icon: super::shell_ext::window_icon(toplevel.wl_surface()),
            cast: if self.wm_enabled(limen_window_manager_v1::Capabilities::CaptureMarks) {
                self.capture.casts(id)
            } else {
                0
            },
        })
    }

    fn output_report(&self, output: &smithay::output::Output) -> OutputReport {
        let details_enabled = self.wm.session.as_ref().is_some_and(|s| {
            s.features & limen_window_manager_v1::Capabilities::OutputDetails.bits() != 0
        });
        OutputReport {
            geometry: crate::output::logical_area(output),
            scale: crate::output::scale_120(output.current_scale().fractional_scale()),
            usable_area: self.scene.usable_area_of(output),
            primary: self.scene.primary_output() == Some(output),
            details: details_enabled.then(|| self.output_details(output)),
        }
    }

    /// An output's transform and modes, as `limen_output_v1` tells them.
    fn output_details(&self, output: &smithay::output::Output) -> OutputDetails {
        let current = output.current_mode();
        let preferred = output.preferred_mode();
        let mut modes = self.backend.output_modes(output);
        if let Some(current) = current
            && !modes.contains(&current)
        {
            modes.push(current);
        }
        let mode = |m: &smithay::output::Mode| [m.size.w, m.size.h, m.refresh];
        OutputDetails {
            transform: u32::from(
                smithay::reexports::wayland_server::protocol::wl_output::Transform::from(
                    output.current_transform(),
                ),
            ) as i32,
            modes: modes
                .iter()
                .map(|m| {
                    let [w, h, r] = mode(m);
                    [w, h, r, i32::from(Some(*m) == preferred)]
                })
                .collect(),
            mode: current.as_ref().map_or([0, 0, 0], mode),
        }
    }

    fn layer_report(&self, id: NodeId) -> Option<LayerReport> {
        let layer = self.scene.layer(id)?;
        let cached = layer.surface.cached_state();
        Some(LayerReport {
            output: layer.output.name(),
            layer: match layer.surface.layer() {
                Layer::Background => 0,
                Layer::Bottom => 1,
                Layer::Top => 2,
                Layer::Overlay => 3,
            },
            keyboard_interactivity: match cached.keyboard_interactivity {
                KeyboardInteractivity::None => 0,
                KeyboardInteractivity::Exclusive => 1,
                KeyboardInteractivity::OnDemand => 2,
            },
            geometry: self.scene.layer_geometry(layer),
        })
    }

    /// Windows the window manager may be told about, in the order they are
    /// announced: placed windows in stacking order, bottom to top, then the
    /// windows never placed, in the order they appeared.
    fn announceable_windows(&self) -> Vec<NodeId> {
        let stacking = self.scene.stacking();
        let mut windows: Vec<(bool, usize, NodeId)> = self
            .scene
            .toplevels()
            .enumerate()
            .filter(|(_, n)| n.initial_commit && n.toplevel().alive())
            .map(|(created, n)| {
                let placed = n.placement != Placement::None;
                let order = if placed {
                    stacking
                        .iter()
                        .position(|s| *s == n.id)
                        .unwrap_or(usize::MAX)
                } else {
                    created
                };
                (!placed, order, n.id)
            })
            .collect();
        windows.sort();
        windows.into_iter().map(|(_, _, id)| id).collect()
    }

    /// What is kept of a placed window's node, for a window manager that
    /// takes it over; `None` for a window never placed.
    fn current_node(&self, id: NodeId) -> Option<CurrentNode> {
        let node = self.scene.node(id)?;
        if node.placement == Placement::None {
            return None;
        }
        let props = &node.props;
        let [x, y] = props.position.target();
        Some(CurrentNode {
            position: [x.round() as i32, y.round() as i32],
            size: props.explicit_size,
            scale: props.scale.target()[0],
            opacity: props.opacity.target()[0],
            shown: !props.hidden,
            clip: props.clip_enabled.then(|| props.clip.target()),
        })
    }

    fn announceable_layers(&self) -> Vec<NodeId> {
        self.scene
            .layers()
            .filter(|l| l.configured)
            .map(|l| l.id)
            .collect()
    }

    /// Whether any state differs from what the window manager was told.
    fn wm_has_state_changes(&self) -> bool {
        let Some(session) = &self.wm.session else {
            return false;
        };
        if let Some(window) = self.trackable_pointer_window()
            && session.reported_pointer_window != Some(window)
        {
            return true;
        }
        if self
            .pointer_region_now()
            .is_some_and(|now| now != session.reported_pointer_region)
        {
            return true;
        }
        // Outputs that came, went or changed.
        let outputs = self.scene.outputs();
        let output_changed =
            outputs
                .iter()
                .any(|o| match session.outputs.iter().find(|e| &e.output == o) {
                    None => true,
                    Some(e) => !e.closed && e.reported.as_ref() != Some(&self.output_report(o)),
                })
                || session
                    .outputs
                    .iter()
                    .any(|e| !e.closed && !outputs.iter().any(|o| o == &e.output));
        if output_changed
            || (session.seat.is_none() && !session.seat_destroyed)
            || self.wm_lock_report_due()
        {
            return true;
        }
        if !session.seat_destroyed
            && (session.reported_layouts.as_ref() != Some(&self.keyboard_layouts())
                || session.reported_locks != Some(self.input.keyboard_locks)
                || !session.switch_changes.is_empty())
        {
            return true;
        }
        // The live captures, once asked for (`capture_state`).
        if session.features & limen_window_manager_v1::Capabilities::CaptureState.bits() != 0
            && session.reported_capture != Some(self.capture_shared())
        {
            return true;
        }
        let windows = self.announceable_windows();
        for entry in session.windows.iter().filter(|w| !w.closed) {
            if !windows.contains(&entry.id) {
                return true;
            }
            if entry.reported != self.window_report(entry.id) {
                return true;
            }
        }
        // Windows the window manager has no object for (closed entries
        // count: a window whose object the window manager destroyed is not
        // announced again).
        if windows.iter().any(|id| session.window(*id).is_none()) {
            return true;
        }
        let layers = self.announceable_layers();
        for entry in session.layers.iter().filter(|l| !l.closed) {
            if !layers.contains(&entry.id) || entry.reported != self.layer_report(entry.id) {
                return true;
            }
        }
        layers
            .iter()
            .any(|id| !session.layers.iter().any(|l| l.id == *id))
    }

    /// Sends every difference between the state and what the window manager
    /// was told, and the queued one-shot events.
    fn wm_send_changes(&mut self) {
        let dh = self.display_handle.clone();
        // Each output of the layout: its report, global, name and identity.
        type OutputFacts = (
            smithay::output::Output,
            OutputReport,
            Option<u32>,
            String,
            [Option<String>; 3],
        );
        let output_facts: Vec<OutputFacts> = self
            .scene
            .outputs()
            .iter()
            .map(|o| {
                (
                    o.clone(),
                    self.output_report(o),
                    self.backend.output_global(o).as_ref().and_then(global_name),
                    o.name(),
                    self.backend.output_identity(o),
                )
            })
            .collect();
        let seat_global = self.seat.global().as_ref().and_then(global_name);
        let windows = self.announceable_windows();
        type Announced = (
            NodeId,
            Option<WindowReport>,
            String,
            Option<CurrentNode>,
            Option<String>,
            Option<(i32, u32, u32)>,
            Option<String>,
        );
        let window_reports: Vec<Announced> = windows
            .iter()
            .map(|id| {
                let node = self.scene.node(*id).unwrap();
                (
                    *id,
                    self.window_report(*id),
                    node.identifier.clone(),
                    self.current_node(*id),
                    node.tag.clone(),
                    window_credentials(&dh, node.wl_surface()),
                    self.capture.toplevel_identifier(*id),
                )
            })
            .collect();
        let layouts = self.keyboard_layouts();
        let locks = self.input.keyboard_locks;
        let switch_states = self.input.switches.states();
        let focused = match self.input.wm_focus {
            FocusTarget::Window(id) => Some(id),
            _ => None,
        };
        let under_pointer = self.input.pointer_window;
        // The declared region under the pointer (hot corners).
        let pointer_region = self.pointer_region_now();
        // Paused during a pointer operation, and while locked (the pointer
        // is the lock's).
        let tracking_paused = self.input.pointer_op.is_some() || self.scene.lock.is_locked();
        let layers = self.announceable_layers();
        let layer_reports: Vec<(NodeId, Option<LayerReport>, String)> = layers
            .iter()
            .map(|id| {
                (
                    *id,
                    self.layer_report(*id),
                    self.scene
                        .layer(*id)
                        .map(|l| l.surface.namespace().to_string())
                        .unwrap_or_default(),
                )
            })
            .collect();
        if let Some(session) = &self.wm.session {
            let (manager, id) = (session.manager.clone(), session.id);
            self.wm_report_lock(&manager, id);
        }
        // The live captures, once asked for (`capture_state`): with the
        // first update after enabling, then with every change.
        let shared = self.capture_shared();
        if let Some(session) = self.wm.session.as_mut()
            && session.features & limen_window_manager_v1::Capabilities::CaptureState.bits() != 0
            && session.reported_capture != Some(shared)
        {
            session.manager.screen_capture(shared[0], shared[1]);
            session.reported_capture = Some(shared);
        }
        // While locked the pointer is the lock's: its position is not told.
        let pointer = self.input.pointer;
        let pointer_changed =
            !self.scene.lock.is_locked() && self.input.reported_pointer != Some(pointer);
        if pointer_changed {
            self.input.reported_pointer = Some(pointer);
        }
        let pointer_op = self
            .input
            .pointer_op
            .as_mut()
            .and_then(|op| std::mem::take(&mut op.moved).then_some(op.delta));

        let session = self.wm.session.as_mut().unwrap();
        let client = session.client.clone();
        let manager = session.manager.clone();
        let version = manager.version();
        let session_id = session.id;

        // Outputs: removed ones first, then new ones and changes. An entry
        // stays (closed) while its object lives or its output is in the
        // layout, so a destroyed one is not announced again.
        let in_layout = |o: &smithay::output::WeakOutput| output_facts.iter().any(|f| &f.0 == o);
        for entry in session.outputs.iter_mut().filter(|e| !e.closed) {
            if !in_layout(&entry.output) {
                entry.object.removed();
                entry.closed = true;
            }
        }
        session
            .outputs
            .retain(|e| !e.closed || e.object.is_alive() || in_layout(&e.output));
        for (output, report, global, name, identity) in &output_facts {
            if session.outputs.iter().any(|e| &e.output == output) {
                continue;
            }
            let id = session.next_output;
            session.next_output += 1;
            let Ok(object) = client.create_resource::<LimenOutputV1, objects::ObjectData, Limen>(
                &dh,
                version,
                objects::ObjectData::new(session_id, NodeId(id)),
            ) else {
                continue;
            };
            manager.output(&object);
            if let Some(name) = global {
                object.wl_output(*name);
            }
            object.name(name.clone());
            let [make, model, serial] = identity.clone();
            object.identity(make, model, serial);
            let _ = report;
            session.outputs.push(OutputEntry {
                id,
                output: output.downgrade(),
                object,
                reported: None,
                closed: false,
            });
        }
        for (output, report, ..) in &output_facts {
            let Some(entry) = session
                .outputs
                .iter_mut()
                .find(|e| &e.output == output && !e.closed)
            else {
                continue;
            };
            let first = entry.reported.is_none();
            let old = entry.reported.clone().unwrap_or(OutputReport {
                scale: 0,
                ..OutputReport::default()
            });
            let object = &entry.object;
            if old.geometry != report.geometry {
                let g = report.geometry;
                object.geometry(g.loc.x, g.loc.y, g.size.w, g.size.h);
            }
            if old.scale != report.scale {
                object.scale(report.scale);
            }
            if old.usable_area != report.usable_area {
                let u = report.usable_area;
                object.usable_area(u.loc.x, u.loc.y, u.size.w, u.size.h);
            }
            if first || old.primary != report.primary {
                object.primary(u32::from(report.primary));
            }
            if let Some(details) = &report.details {
                let old = old.details.as_ref();
                if old.is_none_or(|o| o.transform != details.transform) {
                    object.transform(details.transform);
                }
                if old.is_none_or(|o| o.modes != details.modes) {
                    let bytes: Vec<u8> = details
                        .modes
                        .iter()
                        .flatten()
                        .flat_map(|v| v.to_ne_bytes())
                        .collect();
                    object.modes(bytes);
                }
                if old.is_none_or(|o| o.mode != details.mode) {
                    let [w, h, r] = details.mode;
                    object.mode(w, h, r);
                }
            }
            entry.reported = Some(report.clone());
        }
        let seat_destroyed = session.seat_destroyed;

        // Seat. A new one is told the focused window after the windows.
        let mut new_seat = None;
        if session.seat.is_none()
            && !session.seat_destroyed
            && let Ok(object) = client.create_resource::<LimenSeatV1, objects::ObjectData, Limen>(
                &dh,
                version,
                objects::ObjectData::new(session_id, NodeId(0)),
            )
        {
            manager.seat(&object);
            if let Some(name) = seat_global {
                object.wl_seat(name);
            }
            new_seat = Some(object.clone());
            session.seat = Some(object);
        }
        // The start of a pointer operation comes before its motion.
        let started: Vec<[f64; 2]> = session
            .one_shots
            .iter()
            .filter_map(|e| match e {
                OneShot::PointerOpStarted(at) => Some(*at),
                _ => None,
            })
            .collect();
        session
            .one_shots
            .retain(|e| !matches!(e, OneShot::PointerOpStarted(_)));
        let panics = session
            .one_shots
            .iter()
            .filter(|e| matches!(e, OneShot::KeyPanic))
            .count();
        session
            .one_shots
            .retain(|e| !matches!(e, OneShot::KeyPanic));
        if let Some(seat) = session.seat.as_ref().filter(|_| !seat_destroyed) {
            for _ in 0..panics {
                seat.key_panic();
            }
            if session.reported_layouts.as_ref() != Some(&layouts) {
                let (names, active) = &layouts;
                let names_changed = session
                    .reported_layouts
                    .as_ref()
                    .is_none_or(|(old, _)| old != names);
                if names_changed {
                    seat.keyboard_layouts(names.len() as u32);
                    for (index, name) in names.iter().enumerate() {
                        seat.keyboard_layout_name(index as u32, name.clone());
                    }
                }
                seat.keyboard_layout(*active);
                session.reported_layouts = Some(layouts.clone());
            }
            if session.reported_locks != Some(locks) {
                seat.keyboard_locks(limen_seat_v1::KeyboardLocks::from_bits_truncate(locks));
                session.reported_locks = Some(locks);
            }
            // The switches: their states in the seat's first update, then
            // every change in order (none merged), each only if it differs
            // from what was told for its kind.
            let changes = if session.switches_told {
                std::mem::take(&mut session.switch_changes)
            } else {
                session.switches_told = true;
                session.switch_changes.clear();
                switch_states
            };
            for (kind, on) in changes {
                let told = session.told_switches.iter_mut().find(|(k, _)| *k == kind);
                if told.as_ref().is_some_and(|(_, t)| *t == on) {
                    continue;
                }
                match told {
                    Some(entry) => entry.1 = on,
                    None => session.told_switches.push((kind, on)),
                }
                seat.switch_toggled(
                    match kind {
                        crate::input::switches::SwitchKind::Lid => limen_seat_v1::SwitchKind::Lid,
                        crate::input::switches::SwitchKind::TabletMode => {
                            limen_seat_v1::SwitchKind::TabletMode
                        }
                    },
                    if on {
                        limen_seat_v1::SwitchState::On
                    } else {
                        limen_seat_v1::SwitchState::Off
                    },
                );
            }
            if pointer_changed {
                crate::wakes::count("wm-pointer-position", 1);
                seat.pointer_position(pointer[0], pointer[1]);
            }
            if let Some(now) = pointer_region
                && now != session.reported_pointer_region
            {
                seat.pointer_region(
                    now.0,
                    limen_seat_v1::PointerRegionBlock::from_bits_truncate(now.1),
                );
                session.reported_pointer_region = now;
            }
            for [x, y] in started {
                seat.pointer_op_started(x, y);
            }
            if let Some([dx, dy]) = pointer_op {
                seat.pointer_op_motion(dx, dy);
            }
        }

        // Windows: closed ones, then new ones and changes. Entries of
        // windows the window manager destroyed early are dropped once the
        // window is gone too.
        for entry in session.windows.iter_mut().filter(|w| !w.closed) {
            if !windows.contains(&entry.id) {
                entry.object.closed();
                entry.closed = true;
            }
        }
        session
            .windows
            .retain(|w| !w.closed || w.object.is_alive() || windows.contains(&w.id));
        for (id, report, identifier, current, tag, credentials, _) in &window_reports {
            if report.is_none() {
                continue;
            }
            if session.window(*id).is_none() {
                let Ok(object) = client
                    .create_resource::<LimenWindowV1, objects::ObjectData, Limen>(
                        &dh,
                        version,
                        objects::ObjectData::new(session_id, *id),
                    )
                else {
                    continue;
                };
                manager.window(&object);
                object.identifier(identifier.clone());
                if let Some((pid, uid, gid)) = credentials {
                    object.pid(*pid, *uid, *gid);
                }
                if let Some(c) = current {
                    let [x, y] = c.position;
                    let [w, h] = c.size;
                    object.current_node(x, y, w, h, c.scale, c.opacity, u32::from(c.shown));
                    if let Some([cx, cy, cw, ch, r0, r1, r2, r3]) = c.clip {
                        object.current_clip(
                            cx.round() as i32,
                            cy.round() as i32,
                            cw.round() as i32,
                            ch.round() as i32,
                            r0,
                            r1,
                            r2,
                            r3,
                        );
                    }
                }
                if let Some(tag) = tag {
                    object.tag(tag.clone());
                }
                session.windows.push(WindowEntry {
                    id: *id,
                    object,
                    reported: None,
                    closed: false,
                    node: None,
                    effects: false,
                    capture_sent: false,
                });
            }
        }
        // Parents refer to window objects, so they go after all windows
        // exist.
        let objects: Vec<(NodeId, LimenWindowV1)> = session
            .windows
            .iter()
            .filter(|w| !w.closed)
            .map(|w| (w.id, w.object.clone()))
            .collect();
        let capture_ids = session.features
            & limen_window_manager_v1::Capabilities::CaptureIdentifiers.bits()
            != 0;
        for (id, report, .., capture_id) in &window_reports {
            let Some(report) = report else { continue };
            let Some(entry) = session.window_mut(*id).filter(|w| !w.closed) else {
                continue;
            };
            // Once, as soon as the window is in the toplevel list
            // (`capture_identifiers`).
            if capture_ids
                && !entry.capture_sent
                && let Some(cid) = capture_id
            {
                entry.object.capture_identifier(cid.clone());
                entry.capture_sent = true;
            }
            let first = entry.reported.is_none();
            let old = entry.reported.clone().unwrap_or_default();
            let object = &entry.object;
            if first || old.app_id != report.app_id {
                object.app_id(report.app_id.clone());
            }
            if first || old.title != report.title {
                object.title(report.title.clone());
            }
            if old.parent != report.parent {
                let parent = report
                    .parent
                    .and_then(|p| objects.iter().find(|(id, _)| *id == p))
                    .map(|(_, o)| o);
                object.parent(parent);
            }
            if first || old.size_hints != report.size_hints {
                let [a, b, c, d] = report.size_hints;
                object.size_hints(a, b, c, d);
            }
            if let Some((w, h, serial)) = report.dimensions
                && old.dimensions != report.dimensions
            {
                object.dimensions(w, h, serial);
            }
            if first || old.decoration_hint != report.decoration_hint {
                use limen_window_v1::DecorationHint;
                object.decoration_hint(match report.decoration_hint {
                    1 => DecorationHint::PrefersClient,
                    2 => DecorationHint::PrefersServer,
                    3 => DecorationHint::NoPreference,
                    _ => DecorationHint::OnlyClient,
                });
            }
            if old.urgent != report.urgent {
                object.urgent(u32::from(report.urgent));
            }
            if old.modal != report.modal {
                object.modal(u32::from(report.modal));
            }
            // Only once enabled (`capture_marks`): before, it is 0.
            if old.cast != report.cast {
                object.cast(report.cast);
            }
            if old.icon != report.icon {
                let icon = report.icon.clone().unwrap_or_default();
                object.icon(icon.name.clone());
                for image in &icon.images {
                    match super::shell_ext::icon_image_fd(image) {
                        Ok(fd) => object.icon_image(fd.as_fd(), image.size, image.scale),
                        Err(err) => tracing::warn!("cannot hand over an icon image: {err}"),
                    }
                }
            }
            entry.reported = Some(report.clone());
        }

        // A new seat learns the focused window, now that windows exist.
        if let Some(seat) = new_seat {
            let window = focused
                .and_then(|id| session.window(id))
                .filter(|w| !w.closed)
                .map(|w| w.object.clone());
            seat.focused_window(window.as_ref());
        }

        // The window under the pointer, while it is tracked: after the
        // windows, so a new one has its object.
        if session.pointer_tracking && !tracking_paused {
            let window = under_pointer
                .and_then(|id| session.window(id))
                .filter(|w| !w.closed)
                .map(|w| (w.id, w.object.clone()));
            let id = window.as_ref().map(|(id, _)| *id);
            if session.reported_pointer_window != Some(id) {
                if let Some(seat) = session.seat.as_ref().filter(|_| !seat_destroyed) {
                    seat.pointer_window(window.as_ref().map(|(_, o)| o));
                }
                session.reported_pointer_window = Some(id);
            }
        }

        // Layers.
        for entry in session.layers.iter_mut().filter(|l| !l.closed) {
            if !layers.contains(&entry.id) {
                entry.object.closed();
                entry.closed = true;
            }
        }
        let output_objects: Vec<(String, LimenOutputV1)> = session
            .outputs
            .iter()
            .filter(|e| !e.closed)
            .filter_map(|e| Some((e.output.upgrade()?.name(), e.object.clone())))
            .collect();
        let output_object_named = |name: &str| {
            output_objects
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, o)| o.clone())
        };
        for (id, report, namespace) in &layer_reports {
            let Some(report) = report else { continue };
            if !session.layers.iter().any(|l| l.id == *id) {
                let Ok(object) = client
                    .create_resource::<LimenLayerV1, objects::ObjectData, Limen>(
                        &dh,
                        version,
                        objects::ObjectData::new(session_id, *id),
                    )
                else {
                    continue;
                };
                manager.layer(&object);
                object.namespace(namespace.clone());
                session.layers.push(LayerEntry {
                    id: *id,
                    object,
                    reported: None,
                    closed: false,
                });
            }
            let Some(entry) = session.layers.iter_mut().find(|l| l.id == *id && !l.closed) else {
                continue;
            };
            let old = entry.reported.clone();
            let object = &entry.object;
            if old.as_ref().is_none_or(|o| o.output != report.output)
                && let Some(output) = output_object_named(&report.output)
            {
                object.output(&output);
            }
            if old.as_ref().is_none_or(|o| o.layer != report.layer) {
                use limen_layer_v1::Layer as L;
                object.layer(match report.layer {
                    0 => L::Background,
                    1 => L::Bottom,
                    2 => L::Top,
                    _ => L::Overlay,
                });
            }
            if old
                .as_ref()
                .is_none_or(|o| o.keyboard_interactivity != report.keyboard_interactivity)
            {
                use limen_layer_v1::KeyboardInteractivity as K;
                object.keyboard_interactivity(match report.keyboard_interactivity {
                    1 => K::Exclusive,
                    2 => K::OnDemand,
                    _ => K::None,
                });
            }
            if old.as_ref().is_none_or(|o| o.geometry != report.geometry) {
                let g = report.geometry;
                object.geometry(g.loc.x, g.loc.y, g.size.w, g.size.h);
            }
            entry.reported = Some(report.clone());
        }

        // One-shot events.
        for event in std::mem::take(&mut session.one_shots) {
            match event {
                // Sent with the seat's events, above.
                OneShot::KeyPanic => {}
                OneShot::KeyPressed(id) => {
                    if let Some(b) = session.key_bindings.iter().find(|b| b.id == id) {
                        b.object.pressed();
                    }
                }
                OneShot::KeyReleased(id) => {
                    if let Some(b) = session.key_bindings.iter().find(|b| b.id == id) {
                        b.object.released();
                    }
                }
                OneShot::PointerPressed(id, window, [x, y]) => {
                    let window = window
                        .and_then(|w| session.window(w))
                        .filter(|w| !w.closed)
                        .map(|w| w.object.clone());
                    if let Some(b) = session.pointer_bindings.iter().find(|b| b.id == id) {
                        b.object.pressed(window.as_ref(), x, y);
                    }
                }
                OneShot::PointerReleased(id) => {
                    if let Some(b) = session.pointer_bindings.iter().find(|b| b.id == id) {
                        b.object.released();
                    }
                }
                OneShot::DirectStarted(id, [x, y]) => {
                    let node = session
                        .window(id)
                        .and_then(|w| w.node.clone())
                        .or_else(|| {
                            session
                                .shells
                                .iter()
                                .find(|s| s.id == id)
                                .and_then(|s| s.node.clone())
                        })
                        .or_else(|| {
                            session
                                .views
                                .iter()
                                .find(|v| v.id == id)
                                .and_then(|v| v.node.clone())
                        })
                        .or_else(|| {
                            session
                                .groups
                                .iter()
                                .find(|g| g.id == id)
                                .map(|g| g.node.clone())
                        });
                    if let Some(node) = node {
                        node.direct_started(x, y);
                    }
                }
                OneShot::GestureBegin(id, window, [x, y]) => {
                    let window = window
                        .and_then(|w| session.window(w))
                        .filter(|w| !w.closed)
                        .map(|w| w.object.clone());
                    if let Some(b) = session.gesture_bindings.iter().find(|b| b.id == id) {
                        b.object.begin(window.as_ref(), x, y);
                    }
                }
                OneShot::GestureUpdate(id, t) => {
                    if let Some(b) = session.gesture_bindings.iter().find(|b| b.id == id) {
                        b.object.update(
                            t.delta[0],
                            t.delta[1],
                            t.delta_unaccelerated[0],
                            t.delta_unaccelerated[1],
                            t.scale,
                            t.rotation,
                        );
                    }
                }
                OneShot::GestureEnd(id, cancelled, [vx, vy]) => {
                    if let Some(b) = session.gesture_bindings.iter().find(|b| b.id == id) {
                        b.object.end(u32::from(cancelled), vx, vy);
                    }
                }
                OneShot::WindowRequest(id, request) => {
                    let Some(entry) = session.window(id).filter(|w| !w.closed) else {
                        continue;
                    };
                    let object = &entry.object;
                    match request {
                        WindowRequest::Move([x, y]) => {
                            if let Some(seat) = &session.seat {
                                object.move_requested(seat, x, y);
                            }
                        }
                        WindowRequest::Resize(edges, [x, y]) => {
                            if let Some(seat) = &session.seat {
                                object.resize_requested(
                                    seat,
                                    limen_window_v1::Edges::from_bits_truncate(edges),
                                    x,
                                    y,
                                );
                            }
                        }
                        WindowRequest::Maximize => object.maximize_requested(),
                        WindowRequest::Unmaximize => object.unmaximize_requested(),
                        WindowRequest::Fullscreen(output) => {
                            let output = output.and_then(|o| session.output_object(&o).cloned());
                            object.fullscreen_requested(output.as_ref())
                        }
                        WindowRequest::ExitFullscreen => object.exit_fullscreen_requested(),
                        WindowRequest::Minimize => object.minimize_requested(),
                        WindowRequest::Activate => object.activation_requested(
                            session.seat.as_ref().filter(|_| !session.seat_destroyed),
                        ),
                        WindowRequest::Taskbar(request, output) => {
                            let output = output.and_then(|o| session.output_object(&o).cloned());
                            if let Ok(request) = limen_window_v1::TaskbarRequest::try_from(request)
                            {
                                object.taskbar_request(request, output.as_ref());
                            }
                        }
                    }
                }
                OneShot::WorkspaceRequest(key, ask) => {
                    let Some(object) = self.workspaces.object(key) else {
                        continue;
                    };
                    use super::workspaces::Ask;
                    match ask {
                        Ask::Activate => object.activate_requested(),
                        Ask::Deactivate => object.deactivate_requested(),
                        Ask::Remove => object.remove_requested(),
                        Ask::Assign(output) => {
                            if let Some(output) = session.output_object(&output) {
                                object.assign_requested(output);
                            }
                        }
                    }
                }
                OneShot::WindowInteraction(id) => {
                    if let (Some(seat), Some(entry)) =
                        (&session.seat, session.window(id).filter(|w| !w.closed))
                    {
                        seat.window_interaction(&entry.object);
                    }
                }
                OneShot::ShellInteraction(id) => {
                    if let (Some(seat), Some(entry)) =
                        (&session.seat, session.shells.iter().find(|s| s.id == id))
                    {
                        seat.shell_surface_interaction(&entry.object);
                    }
                }
                OneShot::PointerOpStarted(_) => {}
                OneShot::Bell(window) => {
                    let window = window
                        .and_then(|w| session.window(w))
                        .filter(|w| !w.closed)
                        .map(|w| w.object.clone());
                    manager.bell(window.as_ref());
                }
                OneShot::PointerOpRelease([vx, vy]) => {
                    if let Some(seat) = &session.seat {
                        seat.pointer_op_release(vx, vy);
                    }
                }
            }
        }
    }
}

/// The credentials of the client that made a window, for
/// `limen_window_v1.pid`: none for a client behind a security context (its
/// peer is the sandbox's proxy) or one whose credentials cannot be read.
fn window_credentials(dh: &DisplayHandle, surface: &WlSurface) -> Option<(i32, u32, u32)> {
    let client = surface.client()?;
    if crate::protocol::security::is_restricted(&client) {
        return None;
    }
    let credentials = client.get_credentials(dh).ok()?;
    (credentials.pid > 0).then_some((credentials.pid, credentials.uid, credentials.gid))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_revision_message_names_both_revisions() {
        let earlier = revision_message(1);
        assert!(
            earlier.contains("revision 6 of limen_window_management_v1"),
            "{earlier}"
        );
        assert!(
            earlier.contains("bound version 1 (revision 5 or earlier)"),
            "{earlier}"
        );
        assert!(revision_message(7).contains("bound version 7 (a later revision)"));
    }

    #[test]
    fn reads_global_names_from_the_debug_form() {
        let display = smithay::reexports::wayland_server::Display::<Limen>::new().unwrap();
        let dh = display.handle();
        let first = dh.create_global::<Limen, LimenWindowManagerV1, ()>(1, ());
        let second = dh.create_global::<Limen, LimenWindowManagerV1, ()>(1, ());
        assert_eq!(global_name(&first), Some(1));
        assert_eq!(global_name(&second), Some(2));
        drop(display);
    }
}
