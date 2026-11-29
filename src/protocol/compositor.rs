//! wl_compositor, wl_subcompositor, wl_shm and wl_buffer.

use smithay::{
    backend::renderer::utils::{on_commit_buffer_handler, with_renderer_surface_state},
    delegate_compositor,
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
        // Its client buffer waits for the GPU when it goes.
        smithay::wayland::compositor::add_destruction_hook::<Limen, _>(
            surface,
            |state, surface| {
                crate::render::import::surface_destroyed(surface, &state.renderer.retirement);
            },
        );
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

delegate_compositor!(Limen);
// wl_shm: smithay's, through `protocol::limits` (descriptors per client).
