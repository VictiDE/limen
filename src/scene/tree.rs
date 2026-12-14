//! Stacking order and what is drawn where.
//!
//! The scene keeps windows and shell surfaces in one stacking order and
//! layer surfaces by layer. [`Scene::visible_surfaces`] turns it into the
//! list of surfaces of one frame, back to front: background and bottom
//! layers, the nodes, top and overlay layers. Each surface comes with the
//! rectangle it covers on screen (position, box fitting and scale applied),
//! its opacity and its clip.

use std::time::Duration;

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    desktop::{LayerSurface, PopupManager, Window},
    output::Output,
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle, Size},
    wayland::{
        compositor::{
            Cacheable, SurfaceAttributes, SurfaceData, TraversalAction, add_pre_commit_hook,
            with_states, with_surface_tree_upward,
        },
        shell::wlr_layer::Layer,
    },
};

use super::node::{
    ClipValue, Decoration, GroupNode, LayerNode, NodeId, NodeProps, Placement, ShellNode,
    ToplevelNode, ViewNode,
};
use crate::Limen;

/// What a drawn surface belongs to, for input routing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner {
    /// A window's content, its subsurfaces and popups.
    Window(NodeId),
    /// A decoration of the window.
    Decoration(NodeId),
    Shell(NodeId),
    /// A view of a window (`limen_view_v1`, never hit): the view's node.
    View(NodeId),
    Layer(NodeId),
    /// The pointer's own surface (never hit).
    Cursor,
    /// A lock surface (see `scene::lock`).
    Lock,
}

/// A rounded rectangle in global logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SceneClip {
    /// x, y, width, height.
    pub rect: [f64; 4],
    /// top-left, top-right, bottom-right, bottom-left.
    pub radii: [f64; 4],
}

/// One surface to draw.
#[derive(Debug, Clone)]
pub struct SceneSurface {
    pub surface: WlSurface,
    /// The rectangle the surface covers, global logical coordinates: x, y,
    /// width, height.
    pub dst: [f64; 4],
    /// The surface's own size in logical pixels (before fitting and scale).
    pub logical_size: [f64; 2],
    pub opacity: f32,
    pub clip: Option<SceneClip>,
    pub owner: Owner,
    /// The node's confinement (`limen_node_v1.set_output`), global logical
    /// coordinates: the surface is drawn and hit only inside it. Popups
    /// are never confined.
    pub bounds: Option<[f64; 4]>,
    /// What it gets of its window's effects (`scene::fx`); never looked at
    /// by hit testing.
    pub fx: Option<std::sync::Arc<super::fx::SurfaceFx>>,
}

impl SceneSurface {
    /// The part of `dst` that is drawn: all of it, or what the bounds
    /// leave (zero-sized when they leave nothing).
    pub fn drawn(&self) -> [f64; 4] {
        let [x, y, w, h] = self.dst;
        match self.bounds {
            None => self.dst,
            Some([bx, by, bw, bh]) => {
                let x0 = x.max(bx);
                let y0 = y.max(by);
                let x1 = (x + w).min(bx + bw);
                let y1 = (y + h).min(by + bh);
                [x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)]
            }
        }
    }
}

/// A node's box as drawn, for tests and logs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeBox {
    pub id: NodeId,
    /// x, y, width, height on screen (scale applied).
    pub rect: [f64; 4],
    pub opacity: f64,
}

/// The sum of the `wl_surface.offset` (or `attach` dx/dy) a surface has
/// committed, double-buffered like the rest of the surface state, so that a
/// synchronized subsurface's offset takes effect with its parent's commit.
///
/// Applied to subsurfaces. For toplevel and popup roots the compositor
/// (later: the window manager) owns the position, so their offset is
/// recorded but not applied.
#[derive(Debug, Default, Clone, Copy)]
pub struct SurfaceOffset {
    /// In the pending state: the offset since the last commit. In the
    /// current state: the sum of all committed offsets.
    pub total: Point<i32, Logical>,
}

impl Cacheable for SurfaceOffset {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        std::mem::take(self)
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        into.total += self.total;
    }
}

/// Moves each committed buffer offset of `surface` into [`SurfaceOffset`].
///
/// smithay keeps the offset in `SurfaceAttributes::buffer_delta`, but its
/// merge overwrites the value with every later commit (a synchronized
/// subsurface is committed again, empty, when its parent commits), so the
/// offset would be lost before it is seen. A pre-commit hook takes it out of
/// the pending state first.
pub fn track_surface_offset(surface: &WlSurface) {
    add_pre_commit_hook::<Limen, _>(surface, |_, _, surface| {
        with_states(surface, |states| {
            let delta = states
                .cached_state
                .get::<SurfaceAttributes>()
                .pending()
                .buffer_delta
                .take();
            if let Some(delta) = delta {
                states.cached_state.get::<SurfaceOffset>().pending().total += delta;
            }
        });
    });
}

/// Maps a node's local coordinates (relative to its content's top-left
/// corner, unscaled) to the screen.
#[derive(Debug, Clone, Copy)]
pub(crate) struct NodeTransform {
    origin: [f64; 2],
    /// Box fitting times scale, per axis.
    factor: [f64; 2],
    opacity: f32,
}

impl NodeTransform {
    pub(super) fn identity(origin: Point<i32, Logical>) -> Self {
        Self {
            origin: [f64::from(origin.x), f64::from(origin.y)],
            factor: [1.0, 1.0],
            opacity: 1.0,
        }
    }

    /// Origin, factor and opacity.
    pub(crate) fn parts(&self) -> ([f64; 2], [f64; 2], f32) {
        (self.origin, self.factor, self.opacity)
    }

    fn rect(&self, location: Point<i32, Logical>, size: Size<i32, Logical>) -> [f64; 4] {
        [
            self.origin[0] + f64::from(location.x) * self.factor[0],
            self.origin[1] + f64::from(location.y) * self.factor[1],
            f64::from(size.w) * self.factor[0],
            f64::from(size.h) * self.factor[1],
        ]
    }
}

/// Clamps the radii of a clip so that adjacent radii fit the side between
/// them (as CSS does: all radii shrink by one factor).
pub fn clamp_radii(width: f64, height: f64, radii: [f64; 4]) -> [f64; 4] {
    let [tl, tr, br, bl] = radii;
    let mut factor: f64 = 1.0;
    for (sum, side) in [
        (tl + tr, width),
        (bl + br, width),
        (tl + bl, height),
        (tr + br, height),
    ] {
        if sum > side && sum > 0.0 {
            factor = factor.min(side / sum);
        }
    }
    radii.map(|r| (r * factor).max(0.0))
}

/// Windows, shell surfaces and layer surfaces, in one global logical space
/// that the outputs show parts of.
#[derive(Debug)]
pub struct Scene {
    pub(super) windows: Vec<ToplevelNode>,
    shells: Vec<ShellNode>,
    views: Vec<ViewNode>,
    /// Groups of nodes (`limen_window_manager_v1.get_group`).
    groups: Vec<GroupNode>,
    layers: Vec<LayerNode>,
    /// Windows, shell surfaces and views, bottom to top.
    pub(super) stacking: Vec<NodeId>,
    next_id: u64,
    next_decoration: u64,
    /// The outputs of the layout, in the backend's order; the first is the
    /// primary one (see `scene::outputs`).
    pub(super) outputs: Vec<Output>,
    /// The primary output, once chosen (`scene::outputs`).
    pub(super) primary: Option<Output>,
    /// When set, nodes are drawn as their motion has them at this time
    /// instead of as they are now: an output's frame samples motion at its
    /// own presentation time (`Limen::output_due`). Hit testing and
    /// everything else use the current values.
    pub sample_time: Option<Duration>,
    /// The part of each output the layer surfaces' exclusive zones leave,
    /// in output coordinates, as last arranged (`protocol::layer`).
    pub(crate) layer_zones: Vec<(Output, Rectangle<i32, Logical>)>,
    /// The session lock: while locked, only lock surfaces are drawn.
    pub lock: super::lock::SceneLock,
    /// Window animations drawn through shaders (`scene::effects`).
    pub effects: super::effects::SceneEffects,
    /// When each animated window shader began (`scene::fx`), on the motion
    /// clock: its time is the seconds since. Shaders that are not animated
    /// are not here (their time is 0).
    pub window_shader_time: std::collections::HashMap<u64, Duration>,
    /// The pointer, global logical coordinates, as the last frame saw it
    /// (where a dragged window was grabbed: `effects::Wobble`).
    pub pointer_hint: Option<[f64; 2]>,
    /// The window that has the keyboard (`anim.focused` of effects).
    pub keyboard_window: Option<NodeId>,
    /// Hit tests so far ([`Self::surface_under`]; tests bound them).
    pub hit_tests: std::sync::atomic::AtomicU64,
}

impl Default for Scene {
    fn default() -> Self {
        Self::new()
    }
}

impl Scene {
    pub fn new() -> Self {
        Self {
            windows: Vec::new(),
            shells: Vec::new(),
            views: Vec::new(),
            groups: Vec::new(),
            layers: Vec::new(),
            stacking: Vec::new(),
            next_id: 1,
            next_decoration: 1,
            outputs: Vec::new(),
            primary: None,
            sample_time: None,
            layer_zones: Vec::new(),
            lock: super::lock::SceneLock::default(),
            effects: Default::default(),
            window_shader_time: Default::default(),
            pointer_hint: None,
            keyboard_window: None,
            hit_tests: Default::default(),
        }
    }

    fn take_id(&mut self) -> NodeId {
        let id = NodeId(self.next_id);
        self.next_id += 1;
        id
    }

    /// Adds a toplevel on top of the stack, unmapped and without a place yet.
    pub fn add_toplevel(&mut self, window: Window) -> NodeId {
        let id = self.take_id();
        self.windows.push(ToplevelNode {
            id,
            identifier: format!("limen-window-{}", id.0),
            window,
            props: NodeProps::new(),
            placement: Placement::None,
            initial_commit: false,
            mapped: false,
            opened: false,
            effect_hooks: u32::MAX,
            restoring: None,
            latest_size: None,
            dimensions_serial: 0,
            proposed_size: None,
            decoration_hint: 0,
            urgent: false,
            decoration_mode: None,
            decorations: Vec::new(),
            tag: None,
            wm_states: 0,
            fx: Default::default(),
            secret: false,
        });
        self.stacking.push(id);
        id
    }

    /// Removes a window and its views (their objects become inert).
    pub fn remove(&mut self, id: NodeId) -> Option<ToplevelNode> {
        let index = self.windows.iter().position(|n| n.id == id)?;
        let views: Vec<NodeId> = self
            .views
            .iter()
            .filter(|v| v.window == id)
            .map(|v| v.id)
            .collect();
        for view in views {
            self.remove_view(view);
        }
        self.stacking.retain(|s| *s != id);
        self.effects.forget(id);
        Some(self.windows.remove(index))
    }

    /// Toplevels in creation order.
    pub fn toplevels(&self) -> impl Iterator<Item = &ToplevelNode> {
        self.windows.iter()
    }

    pub fn toplevels_mut(&mut self) -> impl Iterator<Item = &mut ToplevelNode> {
        self.windows.iter_mut()
    }

    pub fn node(&self, id: NodeId) -> Option<&ToplevelNode> {
        self.windows.iter().find(|n| n.id == id)
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut ToplevelNode> {
        self.windows.iter_mut().find(|n| n.id == id)
    }

    /// The node whose toplevel surface is `surface`.
    pub fn node_for_surface(&self, surface: &WlSurface) -> Option<NodeId> {
        self.windows
            .iter()
            .find(|n| n.wl_surface() == surface)
            .map(|n| n.id)
    }

    /// Adds a shell surface on top of the stack, not shown until it has a
    /// node.
    pub fn add_shell(&mut self, surface: WlSurface) -> NodeId {
        let id = self.take_id();
        self.shells.push(ShellNode {
            id,
            surface,
            props: NodeProps::new(),
            placed: false,
            mapped: false,
        });
        self.stacking.push(id);
        id
    }

    pub fn remove_shell(&mut self, id: NodeId) {
        self.shells.retain(|s| s.id != id);
        self.stacking.retain(|s| *s != id);
    }

    pub fn shells(&self) -> impl Iterator<Item = &ShellNode> {
        self.shells.iter()
    }

    pub fn shell(&self, id: NodeId) -> Option<&ShellNode> {
        self.shells.iter().find(|n| n.id == id)
    }

    pub fn shell_mut(&mut self, id: NodeId) -> Option<&mut ShellNode> {
        self.shells.iter_mut().find(|n| n.id == id)
    }

    pub fn shell_for_surface(&self, surface: &WlSurface) -> Option<NodeId> {
        self.shells
            .iter()
            .find(|n| &n.surface == surface)
            .map(|n| n.id)
    }

    /// Adds a view of `window` on top of the stack, not shown until it has
    /// a node.
    pub fn add_view(&mut self, window: NodeId) -> NodeId {
        let id = self.take_id();
        self.views.push(ViewNode {
            id,
            window,
            props: NodeProps::new(),
            placed: false,
        });
        self.stacking.push(id);
        id
    }

    pub fn remove_view(&mut self, id: NodeId) {
        self.views.retain(|v| v.id != id);
        self.stacking.retain(|s| *s != id);
    }

    pub fn views(&self) -> impl Iterator<Item = &ViewNode> {
        self.views.iter()
    }

    pub fn view(&self, id: NodeId) -> Option<&ViewNode> {
        self.views.iter().find(|v| v.id == id)
    }

    pub fn view_mut(&mut self, id: NodeId) -> Option<&mut ViewNode> {
        self.views.iter_mut().find(|v| v.id == id)
    }

    /// Whether a view of `window` is drawn now (so the window needs frame
    /// callbacks even if its own node is hidden).
    pub fn has_visible_view(&self, window: NodeId) -> bool {
        !self.lock.is_locked()
            && self
                .views
                .iter()
                .any(|v| v.window == window && self.view_is_visible(v))
    }

    fn view_is_visible(&self, view: &ViewNode) -> bool {
        view.placed && !view.props.hidden && self.node(view.window).is_some_and(|w| w.mapped)
    }

    /// The placement properties of a window, shell surface, view or group.
    pub fn props_mut(&mut self, id: NodeId) -> Option<&mut NodeProps> {
        if let Some(window) = self.windows.iter_mut().find(|n| n.id == id) {
            return Some(&mut window.props);
        }
        if let Some(view) = self.views.iter_mut().find(|v| v.id == id) {
            return Some(&mut view.props);
        }
        if let Some(group) = self.groups.iter_mut().find(|g| g.id == id) {
            return Some(&mut group.props);
        }
        self.shells
            .iter_mut()
            .find(|n| n.id == id)
            .map(|n| &mut n.props)
    }

    pub fn props(&self, id: NodeId) -> Option<&NodeProps> {
        if let Some(window) = self.node(id) {
            return Some(&window.props);
        }
        if let Some(view) = self.view(id) {
            return Some(&view.props);
        }
        if let Some(group) = self.group(id) {
            return Some(&group.props);
        }
        self.shell(id).map(|n| &n.props)
    }

    // Groups.

    /// Adds a group at 0, 0 with no members.
    pub fn add_group(&mut self) -> NodeId {
        let id = self.take_id();
        let mut props = NodeProps::new();
        props.position =
            crate::motion::Animated::with_value([0.0, 0.0], crate::motion::Tolerance::PIXELS);
        self.groups.push(GroupNode { id, props });
        id
    }

    pub fn group(&self, id: NodeId) -> Option<&GroupNode> {
        self.groups.iter().find(|g| g.id == id)
    }

    pub fn is_group(&self, id: NodeId) -> bool {
        self.group(id).is_some()
    }

    /// Puts node `id` into `group` (or takes it out with `None`); its own
    /// position stays.
    pub fn set_group(&mut self, id: NodeId, group: Option<NodeId>) {
        if self.is_group(id) || group.is_some_and(|g| !self.is_group(g)) {
            return;
        }
        if let Some(props) = self.props_mut(id) {
            props.group = group;
        }
    }

    /// Removes a group; its members take up its offset (value, target and
    /// velocity), so they stay where they are drawn and go where they were
    /// going.
    pub fn remove_group(&mut self, id: NodeId, now: Duration) {
        let Some(index) = self.groups.iter().position(|g| g.id == id) else {
            return;
        };
        let mut group = self.groups.remove(index);
        group.props.advance(now);
        let p = &group.props.position;
        let (value, target, velocity) = (p.value(), p.target(), p.velocity());
        let members = self
            .windows
            .iter_mut()
            .map(|w| &mut w.props)
            .chain(self.shells.iter_mut().map(|s| &mut s.props))
            .chain(self.views.iter_mut().map(|v| &mut v.props))
            .filter(|props| props.group == Some(id));
        let confine = group.props.confine.clone();
        for props in members {
            props.group = None;
            // A member keeps the group's confinement unless it has its own.
            if props.confine.is_none() {
                props.confine = confine.clone();
            }
            let frozen = props.direct;
            props.position.rebase(value, target, velocity, now, frozen);
        }
    }

    /// The groups of nodes (the window manager's).
    pub fn groups(&self) -> impl Iterator<Item = &GroupNode> {
        self.groups.iter()
    }

    /// Removes every group (the window manager went away).
    pub fn remove_groups(&mut self, now: Duration) {
        let ids: Vec<NodeId> = self.groups.iter().map(|g| g.id).collect();
        for id in ids {
            self.remove_group(id, now);
        }
    }

    /// The offset a node's group adds, as this frame draws it (see
    /// [`Scene::sample_time`]); zero outside a group.
    pub fn group_offset(&self, group: Option<NodeId>) -> [f64; 2] {
        group
            .and_then(|g| self.group(g))
            .map(|g| self.sampled(&g.props).position.value())
            .unwrap_or_default()
    }

    /// The rectangle a node is confined to (its own and its group's
    /// confinement intersected), global logical coordinates; `None` when it
    /// is not confined. An output that left the layout confines to
    /// nothing.
    pub fn confinement(&self, props: &NodeProps) -> Option<[f64; 4]> {
        let rect = |c: &super::node::Confine| -> [f64; 4] {
            if !self.outputs.contains(&c.output) {
                return [0.0; 4];
            }
            let a = if c.usable {
                self.usable_area_of(&c.output)
            } else {
                crate::output::logical_area(&c.output)
            };
            [
                f64::from(a.loc.x),
                f64::from(a.loc.y),
                f64::from(a.size.w),
                f64::from(a.size.h),
            ]
        };
        let own = props.confine.as_ref().map(rect);
        let group = props
            .group
            .and_then(|g| self.group(g))
            .and_then(|g| g.props.confine.as_ref())
            .map(rect);
        match (own, group) {
            (Some(a), Some(b)) => {
                let x0 = a[0].max(b[0]);
                let y0 = a[1].max(b[1]);
                let x1 = (a[0] + a[2]).min(b[0] + b[2]);
                let y1 = (a[1] + a[3]).min(b[1] + b[3]);
                Some([x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)])
            }
            (a, b) => a.or(b),
        }
    }

    /// Where a window's content is drawn now (its group counted), before
    /// scaling, rounded to whole logical pixels.
    pub fn drawn_geometry(&self, node: &ToplevelNode) -> Rectangle<i32, Logical> {
        let (position, size) = self.drawn_box(&node.props, node.committed_size());
        Rectangle::new(
            (position[0].round() as i32, position[1].round() as i32).into(),
            (size[0].round() as i32, size[1].round() as i32).into(),
        )
    }

    /// Where a node's box is drawn now (its group counted), and its size
    /// before scaling.
    pub fn drawn_box(
        &self,
        props: &NodeProps,
        content: Size<i32, Logical>,
    ) -> ([f64; 2], [f64; 2]) {
        let (position, size) = props.current_box(content);
        let offset = group_now(self, props.group);
        ([position[0] + offset[0], position[1] + offset[1]], size)
    }

    /// The content size of a window, shell surface or view (its window's).
    pub fn content_size(&self, id: NodeId) -> Size<i32, Logical> {
        if let Some(window) = self.node(id) {
            return window.committed_size();
        }
        if let Some(view) = self.view(id) {
            return self
                .node(view.window)
                .map(|w| w.committed_size())
                .unwrap_or_default();
        }
        self.shell(id)
            .map(|s| surface_size(&s.surface))
            .unwrap_or_default()
    }

    /// Attaches a decoration surface to a window; returns its id.
    pub fn add_decoration(&mut self, window: NodeId, surface: WlSurface, above: bool) -> u64 {
        let id = self.next_decoration;
        self.next_decoration += 1;
        if let Some(node) = self.node_mut(window) {
            node.decorations.push(Decoration {
                id,
                surface,
                above,
                offset: Point::default(),
            });
        }
        id
    }

    pub fn remove_decoration(&mut self, id: u64) {
        for window in &mut self.windows {
            window.decorations.retain(|d| d.id != id);
        }
    }

    pub fn decoration_mut(&mut self, id: u64) -> Option<&mut Decoration> {
        self.windows
            .iter_mut()
            .flat_map(|w| w.decorations.iter_mut())
            .find(|d| d.id == id)
    }

    /// The window a decoration surface belongs to.
    pub fn decoration_for_surface(&self, surface: &WlSurface) -> Option<(NodeId, u64)> {
        self.windows.iter().find_map(|w| {
            w.decorations
                .iter()
                .find(|d| &d.surface == surface)
                .map(|d| (w.id, d.id))
        })
    }

    // Stacking.

    /// Windows and shell surfaces, bottom to top.
    pub fn stacking(&self) -> &[NodeId] {
        &self.stacking
    }

    pub fn place_top(&mut self, id: NodeId) {
        if self.stacking.contains(&id) {
            self.stacking.retain(|s| *s != id);
            self.stacking.push(id);
        }
    }

    pub fn place_bottom(&mut self, id: NodeId) {
        if self.stacking.contains(&id) {
            self.stacking.retain(|s| *s != id);
            self.stacking.insert(0, id);
        }
    }

    /// Places `id` directly above (`above`) or below `other`.
    pub fn place_next_to(&mut self, id: NodeId, other: NodeId, above: bool) {
        if id == other || !self.stacking.contains(&id) || !self.stacking.contains(&other) {
            return;
        }
        self.stacking.retain(|s| *s != id);
        let index = self.stacking.iter().position(|s| *s == other).unwrap();
        self.stacking
            .insert(if above { index + 1 } else { index }, id);
    }

    // Layers.

    /// Adds a layer surface on `output` (whose layer map it must be in).
    pub fn add_layer(&mut self, surface: LayerSurface, output: Output) -> NodeId {
        let id = self.take_id();
        self.layers.push(LayerNode {
            id,
            surface,
            output,
            arranged: Point::default(),
            position_override: None,
            hidden: false,
            configured: false,
            mapped: false,
        });
        id
    }

    pub fn remove_layer(&mut self, id: NodeId) -> Option<LayerNode> {
        let index = self.layers.iter().position(|l| l.id == id)?;
        Some(self.layers.remove(index))
    }

    pub fn layers(&self) -> impl DoubleEndedIterator<Item = &LayerNode> {
        self.layers.iter()
    }

    pub fn layer(&self, id: NodeId) -> Option<&LayerNode> {
        self.layers.iter().find(|l| l.id == id)
    }

    pub fn layer_mut(&mut self, id: NodeId) -> Option<&mut LayerNode> {
        self.layers.iter_mut().find(|l| l.id == id)
    }

    pub fn layer_for_surface(&self, surface: &WlSurface) -> Option<NodeId> {
        self.layers
            .iter()
            .find(|l| l.surface.wl_surface() == surface)
            .map(|l| l.id)
    }

    /// Where a layer surface is, in global coordinates: the arrangement or
    /// the window manager's override, and the size it was given (or its
    /// buffer's, once it has one).
    pub fn layer_geometry(&self, layer: &LayerNode) -> Rectangle<i32, Logical> {
        let location = layer
            .position_override
            .unwrap_or(crate::output::logical_area(&layer.output).loc + layer.arranged);
        let mut size = layer
            .surface
            .layer_surface()
            .with_pending_state(|state| state.size)
            .unwrap_or_default();
        if layer.mapped {
            let committed = surface_size(layer.surface.wl_surface());
            if committed.w > 0 && committed.h > 0 {
                size = committed;
            }
        }
        Rectangle::new(location, size)
    }

    /// The part of the primary output not reserved by exclusive zones (see
    /// [`Scene::usable_area_of`]).
    pub fn usable_area(&self) -> Rectangle<i32, Logical> {
        self.primary_output()
            .map(|o| self.usable_area_of(o))
            .unwrap_or_default()
    }

    /// The part of `output` not reserved by exclusive zones of its layer
    /// surfaces, in global coordinates (the whole output before its layers
    /// were arranged).
    pub fn usable_area_of(&self, output: &Output) -> Rectangle<i32, Logical> {
        let mut zone = self
            .layer_zones
            .iter()
            .find(|(o, _)| o == output)
            .map(|(_, z)| *z)
            .unwrap_or_else(|| Rectangle::from_size(crate::output::logical_size(output)));
        zone.loc += output.current_location();
        zone
    }

    // Motion.

    /// Advances every node's motion to `now`; returns whether anything still
    /// moves.
    pub fn advance(&mut self, now: Duration) -> bool {
        let mut moving = self.advance_effects(now);
        for window in &mut self.windows {
            moving |= window.props.advance(now);
        }
        for shell in &mut self.shells {
            moving |= shell.props.advance(now);
        }
        for view in &mut self.views {
            moving |= view.props.advance(now);
        }
        for group in &mut self.groups {
            moving |= group.props.advance(now);
        }
        moving
    }

    /// Ends every motion under way, on its target.
    pub fn finish_motions(&mut self) {
        self.effects.finish();
        for window in &mut self.windows {
            window.props.finish_motions();
        }
        for shell in &mut self.shells {
            shell.props.finish_motions();
        }
        for view in &mut self.views {
            view.props.finish_motions();
        }
        for group in &mut self.groups {
            group.props.finish_motions();
        }
    }

    /// Whether any visible node is moving.
    pub fn is_moving(&self) -> bool {
        !self.effects.is_empty()
            || (self.effects.post_running() && self.windows.iter().any(|w| w.is_visible()))
            || self.windows.iter().any(|w| w.props.is_moving())
            || self.shells.iter().any(|s| s.props.is_moving())
            || self.views.iter().any(|v| v.props.is_moving())
            || self.groups.iter().any(|g| g.props.is_moving())
    }

    // Drawing.

    /// A node's properties as this frame draws them (see
    /// [`Scene::sample_time`]).
    pub(crate) fn sampled<'a>(&self, props: &'a NodeProps) -> std::borrow::Cow<'a, NodeProps> {
        props.at(self.sample_time)
    }

    pub(crate) fn transform(
        &self,
        props: &NodeProps,
        content: Size<i32, Logical>,
    ) -> NodeTransform {
        let (position, size) = props.current_box(content);
        let offset = self.group_offset(props.group);
        let position = [position[0] + offset[0], position[1] + offset[1]];
        let scale = props.scale.value()[0];
        let fit = |b: f64, c: i32| if c > 0 { b / f64::from(c) } else { 1.0 };
        NodeTransform {
            origin: [position[0].round(), position[1].round()],
            factor: [
                fit(size[0], content.w) * scale,
                fit(size[1], content.h) * scale,
            ],
            opacity: props.opacity.value()[0].clamp(0.0, 1.0) as f32,
        }
    }

    pub(crate) fn clip(props: &NodeProps, transform: &NodeTransform) -> Option<SceneClip> {
        if !props.clip_enabled {
            return None;
        }
        let [x, y, w, h, tl, tr, br, bl]: ClipValue = props.clip.value();
        if w <= 0.0 || h <= 0.0 {
            return None;
        }
        let scale = props.scale.value()[0];
        let radii = clamp_radii(w, h, [tl, tr, br, bl]).map(|r| r * scale);
        Some(SceneClip {
            rect: [
                transform.origin[0] + x * scale,
                transform.origin[1] + y * scale,
                w * scale,
                h * scale,
            ],
            radii,
        })
    }

    fn push_window(&self, out: &mut Vec<SceneSurface>, node: &ToplevelNode) {
        let content = node.committed_size();
        let props = self.sampled(&node.props);
        let transform = self.transform(&props, content);
        let clip = Self::clip(&props, &transform);
        let bounds = self.confinement(&node.props);
        push_window_with(out, node, &transform, clip, bounds);
    }

    /// A window's surfaces as [`Self::visible_surfaces`] lists them, drawn
    /// from its content corner at (0, 0) without its placement, and the
    /// content size: what a snapshot keeps (`render::effects`). The
    /// surfaces the node's clip applies to have a (meaningless) `clip`, the
    /// ones its confinement applies to (meaningless) `bounds`.
    pub fn window_local_surfaces(&self, id: NodeId) -> Option<(Vec<SceneSurface>, [f64; 2])> {
        let node = self.node(id)?;
        let mut out = Vec::new();
        let mark = SceneClip {
            rect: [0.0; 4],
            radii: [0.0; 4],
        };
        push_window_with(
            &mut out,
            node,
            &NodeTransform::identity(Point::default()),
            Some(mark),
            Some([0.0; 4]),
        );
        let content = node.committed_size();
        Some((out, [f64::from(content.w), f64::from(content.h)]))
    }
}

/// [`Scene::push_window`] with the node's placement given.
fn push_window_with(
    out: &mut Vec<SceneSurface>,
    node: &ToplevelNode,
    transform: &NodeTransform,
    clip: Option<SceneClip>,
    bounds: Option<[f64; 4]>,
) {
    let transform = *transform;
    let owner = Owner::Window(node.id);
    let decoration = Owner::Decoration(node.id);
    let start = out.len();
    for d in node.decorations.iter().filter(|d| !d.above) {
        push_surface_tree(out, &d.surface, d.offset, &transform, None, decoration);
    }
    // The window geometry's corner is the content's corner; the surface
    // origin is that far up and left of it.
    let window_geometry = node.window.geometry();
    let origin = Point::default() - window_geometry.loc;
    let content_start = out.len();
    push_surface_tree(out, node.wl_surface(), origin, &transform, clip, owner);
    let content = content_start..out.len();
    for d in node.decorations.iter().filter(|d| d.above) {
        push_surface_tree(out, &d.surface, d.offset, &transform, None, decoration);
    }
    // Confined: content, subsurfaces and decorations; not the popups,
    // which may reach past the output's edge (a menu near it).
    for s in &mut out[start..] {
        s.bounds = bounds;
    }
    for (popup, popup_offset) in popups_back_to_front(node.wl_surface()) {
        let popup_origin = popup_offset - popup.geometry().loc;
        push_surface_tree(
            out,
            popup.wl_surface(),
            popup_origin,
            &transform,
            None,
            owner,
        );
    }
    // Popups of the window manager's decorations (`get_popup`), above
    // everything of the window, relative to their decoration.
    for d in &node.decorations {
        for (popup, popup_offset) in popups_back_to_front(&d.surface) {
            let popup_origin = d.offset + popup_offset - popup.geometry().loc;
            push_surface_tree(
                out,
                popup.wl_surface(),
                popup_origin,
                &transform,
                None,
                decoration,
            );
        }
    }
    if !node.fx.is_none() {
        let (origin, factor, _) = transform.parts();
        let size = node.committed_size();
        let geometry = [
            origin[0],
            origin[1],
            f64::from(size.w) * factor[0],
            f64::from(size.h) * factor[1],
        ];
        let all = start..out.len();
        super::fx::apply(
            out,
            &super::fx::WindowRanges { all, content },
            &node.fx,
            geometry,
            factor,
        );
    }
}

impl Scene {
    /// A view: the window's surface tree, placed by the view's node.
    fn push_view(&self, out: &mut Vec<SceneSurface>, view: &ViewNode) {
        let Some(window) = self.node(view.window) else {
            return;
        };
        let content = window.committed_size();
        let props = self.sampled(&view.props);
        let transform = self.transform(&props, content);
        let clip = Self::clip(&props, &transform);
        let origin = Point::default() - window.window.geometry().loc;
        let start = out.len();
        push_surface_tree(
            out,
            window.wl_surface(),
            origin,
            &transform,
            clip,
            Owner::View(view.id),
        );
        let bounds = self.confinement(&view.props);
        for s in &mut out[start..] {
            s.bounds = bounds;
        }
    }

    /// The layer surfaces of `layer` that are VictiDE's dialogs, or those
    /// that are not, as `dialogs` says (`input::exclusive::dialog_layer`).
    fn push_layers(&self, out: &mut Vec<SceneSurface>, layer: Layer, dialogs: bool) {
        // In creation order, but the shell's capture indicator above every
        // other surface of the overlay layer (`ABOVE_OVERLAY`); VictiDE's
        // dialogs come after all of them, in a pass of their own.
        let above =
            |l: &&LayerNode| layer == Layer::Overlay && above_overlay(l.surface.namespace());
        let shown = self.layers.iter().filter(|l| {
            l.mapped
                && !l.hidden
                && l.surface.layer() == layer
                && crate::input::exclusive::dialog_layer(l) == dialogs
        });
        for node in shown
            .clone()
            .filter(|l| !above(l))
            .chain(shown.filter(|l| above(l)))
        {
            let geometry = self.layer_geometry(node);
            let transform = NodeTransform::identity(geometry.loc);
            let owner = Owner::Layer(node.id);
            let surface = node.surface.wl_surface();
            push_surface_tree(out, surface, Point::default(), &transform, None, owner);
            for (popup, popup_offset) in popups_back_to_front(surface) {
                let popup_origin = popup_offset - popup.geometry().loc;
                push_surface_tree(
                    out,
                    popup.wl_surface(),
                    popup_origin,
                    &transform,
                    None,
                    owner,
                );
            }
        }
    }

    /// Every surface to draw, back to front, in global coordinates (an
    /// output draws those that meet its area). While the session is locked,
    /// only the lock surfaces (see `scene::lock`).
    pub fn visible_surfaces(&self) -> Vec<SceneSurface> {
        let mut out = Vec::new();
        if self.lock.is_locked() {
            for output in &self.outputs {
                self.push_lock(&mut out, output);
            }
            return out;
        }
        self.push_layers(&mut out, Layer::Background, false);
        self.push_layers(&mut out, Layer::Bottom, false);
        for id in &self.stacking {
            if let Some(node) = self.node(*id) {
                if node.is_visible() {
                    self.push_window(&mut out, node);
                }
            } else if let Some(view) = self.view(*id) {
                if self.view_is_visible(view) {
                    self.push_view(&mut out, view);
                }
            } else if let Some(shell) = self.shell(*id)
                && shell.is_visible()
            {
                let content = surface_size(&shell.surface);
                let props = self.sampled(&shell.props);
                let transform = self.transform(&props, content);
                let clip = Self::clip(&props, &transform);
                let owner = Owner::Shell(shell.id);
                let start = out.len();
                push_surface_tree(
                    &mut out,
                    &shell.surface,
                    Point::default(),
                    &transform,
                    clip,
                    owner,
                );
                let bounds = self.confinement(&shell.props);
                for s in &mut out[start..] {
                    s.bounds = bounds;
                }
                // Its popups (`get_popup`), above it, not clipped.
                for (popup, popup_offset) in popups_back_to_front(&shell.surface) {
                    let popup_origin = popup_offset - popup.geometry().loc;
                    push_surface_tree(
                        &mut out,
                        popup.wl_surface(),
                        popup_origin,
                        &transform,
                        None,
                        owner,
                    );
                }
            }
        }
        self.push_layers(&mut out, Layer::Top, false);
        self.push_layers(&mut out, Layer::Overlay, false);
        // VictiDE's password and consent dialogs over every other layer
        // surface, whoever made one after them: a full-screen overlay of
        // another program neither hides them nor takes the presses meant
        // for them (what is pressed is what is drawn on top). Whatever
        // layer one asked for, it is drawn here.
        self.push_layers(&mut out, Layer::Background, true);
        self.push_layers(&mut out, Layer::Bottom, true);
        self.push_layers(&mut out, Layer::Top, true);
        self.push_layers(&mut out, Layer::Overlay, true);
        out
    }

    /// An output's lock surface and its subsurfaces, at the output's
    /// origin, clipped to the output.
    fn push_lock(&self, out: &mut Vec<SceneSurface>, output: &Output) {
        let Some(lock) = self.lock.surface_for(output) else {
            return;
        };
        let area = crate::output::logical_area(output);
        let clip = SceneClip {
            rect: [
                f64::from(area.loc.x),
                f64::from(area.loc.y),
                f64::from(area.size.w),
                f64::from(area.size.h),
            ],
            radii: [0.0; 4],
        };
        let transform = NodeTransform::identity(area.loc);
        push_surface_tree(
            out,
            lock.wl_surface(),
            Point::default(),
            &transform,
            Some(clip),
            Owner::Lock,
        );
    }

    /// The boxes of the visible nodes, bottom to top, as drawn now.
    pub fn node_boxes(&self) -> Vec<NodeBox> {
        let mut out = Vec::new();
        for id in &self.stacking {
            let (props, content) = if let Some(node) = self.node(*id) {
                if !node.is_visible() {
                    continue;
                }
                (self.sampled(&node.props), node.committed_size())
            } else if let Some(view) = self.view(*id) {
                if !self.view_is_visible(view) {
                    continue;
                }
                (self.sampled(&view.props), self.content_size(*id))
            } else if let Some(shell) = self.shell(*id) {
                if !shell.is_visible() {
                    continue;
                }
                (self.sampled(&shell.props), surface_size(&shell.surface))
            } else {
                continue;
            };
            let (position, size) = props.current_box(content);
            let offset = self.group_offset(props.group);
            let position = [position[0] + offset[0], position[1] + offset[1]];
            let scale = props.scale.value()[0];
            out.push(NodeBox {
                id: *id,
                rect: [
                    position[0].round(),
                    position[1].round(),
                    size[0] * scale,
                    size[1] * scale,
                ],
                opacity: props.opacity.value()[0],
            });
        }
        out
    }

    /// The topmost surface at `point` (global coordinates) and the point in
    /// that surface's local coordinates. A surface takes input where it is
    /// drawn (inside its clip) and its input region (`wl_surface.set_input_region`,
    /// all of it by default) contains the point; elsewhere the point goes
    /// to what is below.
    pub fn surface_under(
        &self,
        point: Point<f64, Logical>,
    ) -> Option<(SceneSurface, Point<f64, Logical>)> {
        crate::wakes::count("hit-tests", 1);
        self.hit_tests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let surfaces = self.visible_surfaces();
        // Views and the cursor never take input.
        surfaces
            .into_iter()
            .rev()
            .filter(|s| !matches!(s.owner, Owner::View(_)))
            .find_map(|s| {
                let [x, y, w, h] = s.dst;
                let inside = point.x >= x && point.y >= y && point.x < x + w && point.y < y + h;
                let in_clip = s.clip.is_none_or(|c| {
                    let [cx, cy, cw, ch] = c.rect;
                    point.x >= cx && point.y >= cy && point.x < cx + cw && point.y < cy + ch
                });
                let in_bounds = s.bounds.is_none_or(|[bx, by, bw, bh]| {
                    point.x >= bx && point.y >= by && point.x < bx + bw && point.y < by + bh
                });
                if !inside || !in_clip || !in_bounds || w <= 0.0 || h <= 0.0 {
                    return None;
                }
                let local = Point::from((
                    (point.x - x) * s.logical_size[0] / w,
                    (point.y - y) * s.logical_size[1] / h,
                ));
                accepts_input(&s.surface, local).then_some((s, local))
            })
    }
}

/// The popups of `root` with their offsets (as smithay's
/// `PopupManager::popups_for_surface` gives them), back to front: each
/// popup before its own popups, siblings in the order they were made.
/// smithay lists them front to back for its renderer (children first, the
/// newer sibling's tree after the older), so a submenu drawn in that order
/// went under its menu where they overlap.
pub fn popups_back_to_front(
    root: &WlSurface,
) -> Vec<(smithay::desktop::PopupKind, Point<i32, Logical>)> {
    let all: Vec<_> = PopupManager::popups_for_surface(root).collect();
    let mut out = Vec::with_capacity(all.len());
    fn emit(
        parent: &WlSurface,
        all: &[(smithay::desktop::PopupKind, Point<i32, Logical>)],
        out: &mut Vec<(smithay::desktop::PopupKind, Point<i32, Logical>)>,
        depth: usize,
    ) {
        if depth > crate::protocol::popup::MAX_POPUP_DEPTH {
            return;
        }
        for (popup, offset) in all {
            let of = match popup {
                smithay::desktop::PopupKind::Xdg(p) => p.get_parent_surface(),
                smithay::desktop::PopupKind::InputMethod(p) => {
                    p.get_parent().map(|parent| parent.surface.clone())
                }
            };
            if of.as_ref() == Some(parent) {
                out.push((popup.clone(), *offset));
                emit(popup.wl_surface(), all, out, depth + 1);
            }
        }
    }
    emit(root, &all, &mut out, 0);
    out
}

/// A group's offset now (not sampled ahead).
fn group_now(scene: &Scene, group: Option<NodeId>) -> [f64; 2] {
    group
        .and_then(|g| scene.group(g))
        .map(|g| g.props.position.value())
        .unwrap_or_default()
}

/// Whether the input region of `surface` contains `local` (surface-local
/// logical coordinates). Without an input region a surface takes input
/// everywhere.
pub fn accepts_input(surface: &WlSurface, local: Point<f64, Logical>) -> bool {
    with_states(surface, |states| {
        let mut attributes = states.cached_state.get::<SurfaceAttributes>();
        match &attributes.current().input_region {
            None => true,
            Some(region) => region.contains(Point::from((
                local.x.floor() as i32,
                local.y.floor() as i32,
            ))),
        }
    })
}

/// The opaque parts of a surface (`wl_surface.set_opaque_region`, or all of
/// it for a buffer without alpha), in surface-local logical coordinates, as
/// smithay keeps them with the current buffer. Empty when nothing is known
/// to be opaque. Kept for culling what is hidden behind them.
pub fn opaque_regions(surface: &WlSurface) -> Vec<Rectangle<i32, Logical>> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|s| s.lock().unwrap().opaque_regions().map(<[_]>::to_vec))
            .unwrap_or_default()
    })
}

/// The logical size of a surface's current buffer (zero without one).
pub fn surface_size(surface: &WlSurface) -> Size<i32, Logical> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|s| s.lock().unwrap().view().map(|v| v.dst))
            .unwrap_or_default()
    })
}

/// The surfaces of the tree of `root`, unscaled, with the root's origin at
/// `origin` (global logical coordinates): for surfaces outside any node,
/// such as the cursor and a drag icon.
pub fn plain_surface_tree(
    root: &WlSurface,
    origin: Point<i32, Logical>,
    owner: Owner,
) -> Vec<SceneSurface> {
    let mut out = Vec::new();
    push_surface_tree(
        &mut out,
        root,
        Point::default(),
        &NodeTransform::identity(origin),
        None,
        owner,
    );
    out
}

/// Appends `root` and its subsurfaces in drawing order. Surfaces without a
/// buffer are skipped together with their children.
pub(super) fn push_surface_tree(
    out: &mut Vec<SceneSurface>,
    root: &WlSurface,
    origin: Point<i32, Logical>,
    transform: &NodeTransform,
    clip: Option<SceneClip>,
    owner: Owner,
) {
    with_surface_tree_upward(
        root,
        origin,
        |_, states, location| match surface_location(states, *location) {
            Some((location, _)) => TraversalAction::DoChildren(location),
            None => TraversalAction::SkipChildren,
        },
        |surface, states, location| {
            if let Some((location, size)) = surface_location(states, *location) {
                out.push(SceneSurface {
                    surface: surface.clone(),
                    dst: transform.rect(location, size),
                    logical_size: [f64::from(size.w), f64::from(size.h)],
                    opacity: transform.opacity,
                    clip,
                    owner,
                    bounds: None,
                    fx: None,
                });
            }
        },
        |_, _, _| true,
    );
}

/// Where a surface lands (given where its parent's origin is) and its size;
/// `None` if it has nothing to show.
fn surface_location(
    states: &SurfaceData,
    parent: Point<i32, Logical>,
) -> Option<(Point<i32, Logical>, Size<i32, Logical>)> {
    let view = states
        .data_map
        .get::<RendererSurfaceStateUserData>()?
        .lock()
        .unwrap()
        .view()?;
    let mut location = parent + view.offset;
    if states.role == Some("subsurface") {
        location += states.cached_state.get::<SurfaceOffset>().current().total;
    }
    Some((location, view.dst))
}

/// The layer-shell namespace of the shell's indicator that the screen or a
/// window is being captured (victi-shell's `privacy` scene, which answers
/// to that name; a look's parts answer to names the shell gives them, none
/// of them this one).
pub const ABOVE_OVERLAY: &str = "victi-privacy";

/// Whether a layer surface of this namespace is the shell's capture
/// indicator: drawn, and hit, above every other surface of the overlay
/// layer, so nothing a look shows there covers it. It takes no input (an
/// empty input region), so it covers nothing either. A look's parts cannot
/// take the name: the shell names them. Any other program of the person's
/// could, as it could stop the shell: the rule keeps looks out, not the
/// person's own programs.
pub fn above_overlay(namespace: &str) -> bool {
    namespace
        .strip_prefix(ABOVE_OVERLAY)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radii_shrink_to_fit_their_sides() {
        assert_eq!(clamp_radii(100.0, 100.0, [10.0; 4]), [10.0; 4]);
        assert_eq!(
            clamp_radii(100.0, 40.0, [30.0, 30.0, 30.0, 30.0]),
            [20.0; 4]
        );
        assert_eq!(
            clamp_radii(100.0, 100.0, [80.0, 80.0, 0.0, 0.0]),
            [50.0, 50.0, 0.0, 0.0]
        );
    }

    #[test]
    fn only_the_shells_capture_indicator_goes_above_the_overlay_layer() {
        assert!(above_overlay("victi-privacy"));
        assert!(above_overlay("victi-privacy.dot"));
        for other in [
            "victi-privacyx",
            "victi-bar-DP-1",
            "victi-bar-DP-1.victi-privacy",
            "",
        ] {
            assert!(!above_overlay(other), "{other}");
        }
    }
}
