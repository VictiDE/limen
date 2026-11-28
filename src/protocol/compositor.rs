//! wl_compositor, wl_subcompositor and wl_shm.

use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    delegate_compositor, delegate_shm,
    desktop::PopupKind,
    reexports::wayland_server::{
        Client,
        protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, get_parent,
            is_sync_subsurface,
        },
        shm::{ShmHandler, ShmState},
    },
};

use crate::{Limen, scene::tree::track_surface_offset, state::ClientState};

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
    }

    fn commit(&mut self, surface: &WlSurface) {
        // Lets smithay track the buffer, its damage and the surface view
        // (size, viewport, subsurface position) in RendererSurfaceState.
        on_commit_buffer_handler::<Self>(surface);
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
            let node = self.scene.node_mut(id).expect("node exists");
            node.window.on_commit();
            if &root == surface {
                let toplevel = node.toplevel().clone();
                if !toplevel.is_initial_configure_sent() {
                    toplevel.send_configure();
                }
                let has_buffer =
                    with_renderer_surface_state(surface, |s| s.buffer().is_some()).unwrap_or(false);
                if node.mapped != has_buffer {
                    node.mapped = has_buffer;
                    tracing::debug!(
                        app_id = node.app_id().unwrap_or_default(),
                        mapped = has_buffer,
                        "toplevel mapped state changed"
                    );
                }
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

impl BufferHandler for Limen {
    fn buffer_destroyed(&mut self, _buffer: &WlBuffer) {}
}

impl ShmHandler for Limen {
    fn shm_state(&self) -> &ShmState {
        &self.shm_state
    }
}

delegate_compositor!(Limen);
delegate_shm!(Limen);
