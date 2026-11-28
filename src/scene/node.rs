//! A node of the scene. Only toplevel windows exist so far; layer surfaces,
//! the WM's decoration surfaces and groups will be further kinds. Animated
//! properties (springs towards a target) come with `motion`.

use smithay::{
    desktop::Window,
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::{Logical, Rectangle, Size},
    wayland::{
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};

/// Identifies a node for as long as the scene lives; never reused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(pub u64);

/// An xdg toplevel and where it is.
#[derive(Debug)]
pub struct ToplevelNode {
    pub id: NodeId,
    /// smithay's window wrapper: bounding box, window geometry, popups,
    /// frame callbacks and presentation feedback for the whole surface tree.
    pub window: Window,
    /// Where the window geometry (as set by the client with
    /// `xdg_surface.set_window_geometry`) sits on the output. Set by the
    /// window policy.
    pub geometry: Rectangle<i32, Logical>,
    /// The toplevel has committed a buffer.
    pub mapped: bool,
}

impl ToplevelNode {
    pub fn toplevel(&self) -> &ToplevelSurface {
        self.window
            .toplevel()
            .expect("toplevel nodes hold Wayland windows")
    }

    pub fn wl_surface(&self) -> &WlSurface {
        self.toplevel().wl_surface()
    }

    pub fn app_id(&self) -> Option<String> {
        self.with_role_data(|data| data.app_id.clone())
    }

    pub fn title(&self) -> Option<String> {
        self.with_role_data(|data| data.title.clone())
    }

    /// The size of the window geometry the client has committed.
    pub fn committed_size(&self) -> Size<i32, Logical> {
        self.window.geometry().size
    }

    fn with_role_data<T>(
        &self,
        f: impl FnOnce(&smithay::wayland::shell::xdg::XdgToplevelSurfaceRoleAttributes) -> Option<T>,
    ) -> Option<T> {
        with_states(self.wl_surface(), |states| {
            let data = states.data_map.get::<XdgToplevelSurfaceData>()?;
            f(&data.lock().unwrap())
        })
    }
}
