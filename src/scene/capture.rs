//! A window drawn alone, for window capture (`crate::capture`).
//!
//! The capture of a window shows what its client drew: the window's
//! surface and subsurfaces with its popups, at the window geometry's
//! origin, without the window manager's placement (position, box fitting,
//! scale, opacity, clip) and without its decorations, which are the window
//! manager's surfaces. Popups are cut at the window geometry's edges, since
//! the capture's size is the window's.

use smithay::{
    desktop::PopupManager,
    utils::{Logical, Point, Size},
};

use super::{
    NodeId, Owner, Scene, SceneSurface,
    tree::{NodeTransform, push_surface_tree},
};

impl Scene {
    /// The surfaces of window `id`, back to front, in coordinates whose
    /// origin is the window geometry's top-left corner, and the window
    /// geometry's size. `None` if there is no such window.
    pub fn window_alone(&self, id: NodeId) -> Option<(Vec<SceneSurface>, Size<i32, Logical>)> {
        let node = self.node(id)?;
        let geometry = node.window.geometry();
        let transform = NodeTransform::identity(Point::default());
        let owner = Owner::Window(id);
        let mut out = Vec::new();
        if node.mapped {
            let origin = Point::default() - geometry.loc;
            push_surface_tree(&mut out, node.wl_surface(), origin, &transform, None, owner);
            for (popup, popup_offset) in PopupManager::popups_for_surface(node.wl_surface()) {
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
        Some((out, geometry.size))
    }
}
