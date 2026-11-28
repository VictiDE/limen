//! Stacking order and surface positions for the output.

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    desktop::{PopupManager, Window},
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, Rectangle},
    wayland::compositor::{
        Cacheable, SurfaceAttributes, SurfaceData, TraversalAction, add_pre_commit_hook,
        with_states, with_surface_tree_upward,
    },
};

use super::node::{NodeId, ToplevelNode};
use crate::Limen;

/// One surface to draw, with the position of its top-left corner on the
/// output.
#[derive(Debug, Clone)]
pub struct SceneSurface {
    pub surface: WlSurface,
    pub location: Point<i32, Logical>,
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

/// The toplevels of one output, bottom to top.
#[derive(Debug)]
pub struct Scene {
    nodes: Vec<ToplevelNode>,
    next_id: u64,
    /// The output's area in the global space.
    pub output_area: Rectangle<i32, Logical>,
}

impl Scene {
    pub fn new(output_area: Rectangle<i32, Logical>) -> Self {
        Self {
            nodes: Vec::new(),
            next_id: 1,
            output_area,
        }
    }

    /// Adds a toplevel on top of the stack, unmapped and without a place yet.
    pub fn add_toplevel(&mut self, window: Window) -> NodeId {
        let id = NodeId(self.next_id);
        self.next_id += 1;
        self.nodes.push(ToplevelNode {
            id,
            window,
            geometry: Rectangle::default(),
            mapped: false,
        });
        id
    }

    pub fn remove(&mut self, id: NodeId) -> Option<ToplevelNode> {
        let index = self.nodes.iter().position(|n| n.id == id)?;
        Some(self.nodes.remove(index))
    }

    /// Toplevels bottom to top.
    pub fn toplevels(&self) -> impl Iterator<Item = &ToplevelNode> {
        self.nodes.iter()
    }

    pub fn node(&self, id: NodeId) -> Option<&ToplevelNode> {
        self.nodes.iter().find(|n| n.id == id)
    }

    pub fn node_mut(&mut self, id: NodeId) -> Option<&mut ToplevelNode> {
        self.nodes.iter_mut().find(|n| n.id == id)
    }

    /// The node whose toplevel surface is `surface`.
    pub fn node_for_surface(&self, surface: &WlSurface) -> Option<NodeId> {
        self.nodes
            .iter()
            .find(|n| n.wl_surface() == surface)
            .map(|n| n.id)
    }

    /// Every surface to draw, back to front: each mapped toplevel with its
    /// subsurfaces, then its popups, in stacking order.
    pub fn visible_surfaces(&self) -> Vec<SceneSurface> {
        let mut out = Vec::new();
        for node in self.nodes.iter().filter(|n| n.mapped) {
            let window_geometry = node.window.geometry();
            // The window geometry's corner goes to node.geometry.loc; the
            // surface origin is that far up and left of it.
            let origin = node.geometry.loc - window_geometry.loc;
            push_surface_tree(&mut out, node.wl_surface(), origin);
            for (popup, popup_offset) in PopupManager::popups_for_surface(node.wl_surface()) {
                let popup_origin = node.geometry.loc + popup_offset - popup.geometry().loc;
                push_surface_tree(&mut out, popup.wl_surface(), popup_origin);
            }
        }
        out
    }
}

/// Appends `root` and its subsurfaces in drawing order. Surfaces without a
/// buffer are skipped together with their children.
fn push_surface_tree(out: &mut Vec<SceneSurface>, root: &WlSurface, origin: Point<i32, Logical>) {
    with_surface_tree_upward(
        root,
        origin,
        |_, states, location| match surface_location(states, *location) {
            Some(location) => TraversalAction::DoChildren(location),
            None => TraversalAction::SkipChildren,
        },
        |surface, states, location| {
            if let Some(location) = surface_location(states, *location) {
                out.push(SceneSurface {
                    surface: surface.clone(),
                    location,
                });
            }
        },
        |_, _, _| true,
    );
}

/// Where a surface lands, given where its parent's origin is; `None` if it
/// has nothing to show.
fn surface_location(
    states: &SurfaceData,
    parent: Point<i32, Logical>,
) -> Option<Point<i32, Logical>> {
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
    Some(location)
}
