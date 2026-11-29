//! wl_compositor, wl_subcompositor, wl_shm and wl_buffer.
//!
//! `wl_region` and `wl_surface` requests pass through [`sane_rect`] before
//! smithay handles them: smithay builds a `Rectangle` of the client's
//! numbers as they come, which asserts on a negative size (a debug build
//! panics) and overflows on edges beyond `i32` later. A negative width or
//! height is an empty rectangle (as in pixman); edges are kept within
//! [`COORDINATE_LIMIT`].

use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    delegate_shm,
    desktop::PopupKind,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, delegate_dispatch, delegate_global_dispatch,
        protocol::{
            wl_buffer::WlBuffer,
            wl_callback::WlCallback,
            wl_compositor::WlCompositor,
            wl_region::{self, WlRegion},
            wl_subcompositor::WlSubcompositor,
            wl_subsurface::WlSubsurface,
            wl_surface::{self, WlSurface},
        },
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, RegionUserData,
            SubsurfaceUserData, SurfaceUserData, get_parent, is_sync_subsurface,
        },
        shm::{ShmHandler, ShmState},
    },
};

use crate::{Limen, scene::tree::track_surface_offset, state::ClientState};

// Pre-commit hooks of toplevels (size holds) and of window-manager surfaces
// (synced commits) are added where those roles are given: `protocol::xdg`
// and `protocol::wm`.

impl CompositorHandler for Limen {
    fn compositor_state(&mut self) -> &mut CompositorState {
        &mut self.compositor_state
    }

    fn client_compositor_state<'a>(&self, client: &'a Client) -> &'a CompositorClientState {
        &client
            .get_data::<ClientState>()
            .expect("every client is inserted with ClientState")
            .compositor_state
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        track_surface_offset(surface);
        super::dmabuf::add_dmabuf_pre_commit_hook(surface);
        super::surface::add_subsurface_position_hook(surface);
        // The scale to draw at, before the first buffer: the primary
        // output's until the surface is somewhere (`protocol::surface`).
        if let Some(output) = self.scene.primary_output().cloned() {
            smithay::wayland::compositor::with_states(surface, |states| {
                super::surface::send_output_state(surface, states, &output)
            });
        }
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Lets smithay track the buffer, its damage and the surface view
        // (size, viewport, subsurface position) in RendererSurfaceState.
        on_commit_buffer_handler::<Self>(surface);
        // A dmabuf the surface no longer shows goes back to the client once
        // the GPU is done with it.
        crate::render::import::surface_committed(surface, &self.renderer.retirement);
        if is_sync_subsurface(surface) {
            // Applied when the parent commits.
            return;
        }
        self.popups.commit(surface);

        let mut root = surface.clone();
        while let Some(parent) = get_parent(&root) {
            root = parent;
        }

        if let Some(id) = self.scene.node_for_surface(&root) {
            self.toplevel_committed(id, &root, &root == surface);
        } else if self.layer_committed(&root) {
        } else if let Some(id) = self.scene.shell_for_surface(&root) {
            let mapped = crate::scene::tree::surface_size(&root).w > 0;
            if let Some(shell) = self.scene.shell_mut(id) {
                shell.mapped = mapped;
            }
        }

        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface)
            && !popup.is_initial_configure_sent()
            // The initial configure is always allowed.
            && let Err(err) = popup.send_configure()
        {
            tracing::warn!("cannot configure popup: {err}");
        }

        self.mark_changed();
    }
}

impl Limen {
    /// A toplevel's surface tree committed (`root_commit`: the toplevel
    /// surface itself).
    fn toplevel_committed(
        &mut self,
        id: crate::scene::NodeId,
        root: &WlSurface,
        root_commit: bool,
    ) {
        let now = self.backend.now();
        let node = self.scene.node_mut(id).expect("node exists");
        node.window.on_commit();
        if !root_commit {
            return;
        }
        let toplevel = node.toplevel().clone();
        if !toplevel.is_initial_configure_sent() {
            node.initial_commit = true;
            // With a window manager, the initial configure waits for the
            // update that announces the window.
            if !self.hold_initial_configure(id) {
                self.apply_decoration_mode(id);
                toplevel.send_configure();
            }
        }
        let has_buffer =
            with_renderer_surface_state(root, |s| s.buffer().is_some()).unwrap_or(false);
        let node = self.scene.node_mut(id).expect("node exists");
        let mapped_changed = node.mapped != has_buffer;
        if mapped_changed {
            node.mapped = has_buffer;
            if !has_buffer {
                node.latest_size = None;
            }
            tracing::debug!(
                app_id = node.app_id().unwrap_or_default(),
                mapped = has_buffer,
                "toplevel mapped state changed"
            );
        }
        if has_buffer {
            let content = node.committed_size();
            if node.latest_size.is_none() {
                node.latest_size = Some(content);
            }
            node.props.retarget_size(content, now);
        }
        if mapped_changed {
            // A focused window gets the keyboard once it maps.
            self.refresh_keyboard_focus();
        }
    }
}

impl BufferHandler for Limen {
    fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        if let (Ok(dmabuf), Some(importer)) = (
            smithay::wayland::dmabuf::get_dmabuf(buffer),
            &self.renderer.dmabuf,
        ) {
            importer.forget(dmabuf);
        }
    }
}

impl ShmHandler for Limen {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

/// How far from the origin a region or damage rectangle may reach, in
/// either direction: far beyond any surface, and far from `i32::MAX`, so
/// that edges and scaled values never overflow.
pub const COORDINATE_LIMIT: i32 = 1 << 24;

/// A client's rectangle (x, y, width, height) as one that cannot hurt:
/// `None` if it is empty (a width or height of zero or less), else with
/// its edges clamped to [`COORDINATE_LIMIT`].
pub fn sane_rect(x: i32, y: i32, width: i32, height: i32) -> Option<(i32, i32, i32, i32)> {
    if width <= 0 || height <= 0 {
        return None;
    }
    let l = i64::from(COORDINATE_LIMIT);
    let x0 = i64::from(x).clamp(-l, l);
    let y0 = i64::from(y).clamp(-l, l);
    let x1 = (i64::from(x) + i64::from(width)).clamp(-l, l);
    let y1 = (i64::from(y) + i64::from(height)).clamp(-l, l);
    (x1 > x0 && y1 > y0).then_some((x0 as i32, y0 as i32, (x1 - x0) as i32, (y1 - y0) as i32))
}

impl Dispatch<WlRegion, RegionUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlRegion,
        request: wl_region::Request,
        data: &RegionUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let request = match request {
            wl_region::Request::Add {
                x,
                y,
                width,
                height,
            } => match sane_rect(x, y, width, height) {
                Some((x, y, width, height)) => wl_region::Request::Add {
                    x,
                    y,
                    width,
                    height,
                },
                None => return,
            },
            wl_region::Request::Subtract {
                x,
                y,
                width,
                height,
            } => match sane_rect(x, y, width, height) {
                Some((x, y, width, height)) => wl_region::Request::Subtract {
                    x,
                    y,
                    width,
                    height,
                },
                None => return,
            },
            other => other,
        };
        <CompositorState as Dispatch<WlRegion, RegionUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &WlRegion,
        data: &RegionUserData,
    ) {
        <CompositorState as Dispatch<WlRegion, RegionUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

impl Dispatch<WlSurface, SurfaceUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlSurface,
        request: wl_surface::Request,
        data: &SurfaceUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let request = match request {
            wl_surface::Request::Damage {
                x,
                y,
                width,
                height,
            } => match sane_rect(x, y, width, height) {
                Some((x, y, width, height)) => wl_surface::Request::Damage {
                    x,
                    y,
                    width,
                    height,
                },
                None => return,
            },
            wl_surface::Request::DamageBuffer {
                x,
                y,
                width,
                height,
            } => match sane_rect(x, y, width, height) {
                Some((x, y, width, height)) => wl_surface::Request::DamageBuffer {
                    x,
                    y,
                    width,
                    height,
                },
                None => return,
            },
            other => other,
        };
        <CompositorState as Dispatch<WlSurface, SurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &WlSurface,
        data: &SurfaceUserData,
    ) {
        <CompositorState as Dispatch<WlSurface, SurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

// smithay's `delegate_compositor!`, without wl_region and wl_surface (above).
delegate_global_dispatch!(Limen: [WlCompositor: ()] => CompositorState);
delegate_global_dispatch!(Limen: [WlSubcompositor: ()] => CompositorState);
delegate_dispatch!(Limen: [WlCompositor: ()] => CompositorState);
delegate_dispatch!(Limen: [WlCallback: ()] => CompositorState);
delegate_dispatch!(Limen: [WlSubcompositor: ()] => CompositorState);
delegate_dispatch!(Limen: [WlSubsurface: SubsurfaceUserData] => CompositorState);
delegate_shm!(Limen);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_from_clients_are_made_harmless() {
        assert_eq!(sane_rect(1, 2, 3, 4), Some((1, 2, 3, 4)));
        assert_eq!(sane_rect(0, 0, -5, 10), None);
        assert_eq!(sane_rect(0, 0, 5, 0), None);
        assert_eq!(
            sane_rect(i32::MAX, 0, i32::MAX, 1),
            None,
            "entirely beyond the limit"
        );
        assert_eq!(
            sane_rect(i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            Some((
                -COORDINATE_LIMIT,
                -COORDINATE_LIMIT,
                COORDINATE_LIMIT - 1,
                COORDINATE_LIMIT - 1
            ))
        );
    }
}
