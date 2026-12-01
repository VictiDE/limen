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
    desktop::PopupKind,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, Resource, delegate_dispatch,
        delegate_global_dispatch,
        protocol::{
            wl_buffer::WlBuffer,
            wl_callback::WlCallback,
            wl_compositor::WlCompositor,
            wl_region::{self, WlRegion},
            wl_subcompositor::{self, WlSubcompositor},
            wl_subsurface::{self, WlSubsurface},
            wl_surface::{self, WlSurface},
        },
    },
    wayland::{
        buffer::BufferHandler,
        compositor::{
            CompositorClientState, CompositorHandler, CompositorState, Damage, RegionUserData,
            SubsurfaceUserData, SurfaceAttributes, SurfaceUserData, get_children, get_parent,
            is_sync_subsurface, with_states,
        },
        shm::{ShmHandler, ShmState},
    },
};

use super::limits;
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

    /// Called before the surface's destruction hooks and before smithay
    /// takes it out of its tree: a window's surface that goes before its
    /// toplevel (a client that dies) is still whole here, for the picture
    /// of its close animation (`crate::window_effects`).
    fn destroyed(&mut self, surface: &WlSurface) {
        if let Some(id) = self.scene.node_for_surface(surface) {
            self.start_close_effect(id);
        }
    }

    fn new_surface(&mut self, surface: &WlSurface) {
        if let Some(client) = surface.client()
            && let Some(counts) = limits::of(&client)
            && !limits::take(
                &self.display_handle,
                &client,
                &counts.surfaces,
                limits::MAX_SURFACES,
                "surfaces",
            )
        {
            return;
        }
        track_surface_offset(surface);
        super::dmabuf::add_dmabuf_pre_commit_hook(surface);
        // Its client buffer waits for the GPU when it goes.
        smithay::wayland::compositor::add_destruction_hook::<Limen, _>(
            surface,
            |state, surface| {
                crate::render::import::surface_destroyed(surface, &state.renderer.retirement);
                // Its frame callbacks die with it (`protocol::frame_callbacks`).
                super::frame_callbacks::surface_destroyed(state, surface);
                // A grab whose last popup this was ends now (a client that
                // goes destroys its objects in any order).
                state.popup_gone();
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
        // Committed frame callbacks are answered by a frame that shows the
        // surface, else about a second later (`protocol::frame_callbacks`).
        self.frame_callbacks_committed(surface);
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
        self.popup_committed(surface);
        self.popups.commit(surface);
        // A parent popup that mapped now takes its held-back children.
        self.track_deferred_popups();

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

        if let Some(PopupKind::Xdg(popup)) = self.popups.find_popup(surface) {
            self.initial_popup_configure(&popup);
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
            // Its place (the fallback placement), if it is still to be
            // worked out.
            self.arrange_fallback_for(id);
            // With a window manager, the initial configure waits for the
            // update that announces the window.
            if !self.hold_initial_configure(id) {
                self.apply_decoration_mode(id);
                crate::protocol::wm::proposals::send_configure(&toplevel);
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
                node.opened = false;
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
            // A resize whose old picture was kept starts with the box.
            self.scene.start_resize(id, now);
        }
        if mapped_changed {
            if !has_buffer {
                self.popups_parent_unmapped(root);
            }
            // A focused window gets the keyboard once it maps.
            self.refresh_keyboard_focus();
        }
    }
}

impl BufferHandler for Limen {
    fn buffer_destroyed(&mut self, buffer: &WlBuffer) {
        if let Some(client) = self.limits.dmabuf_owners.remove(&buffer.id()) {
            limits::with_id(&self.display_handle, client, |counts| {
                limits::give_back(&counts.dmabufs)
            });
        }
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
        if matches!(
            request,
            wl_region::Request::Add { .. } | wl_region::Request::Subtract { .. }
        ) && let Some(counts) = limits::of(client)
        {
            let mut rects = counts.region_rects.lock().unwrap();
            let n = rects.entry(resource.id().protocol_id()).or_default();
            *n += 1;
            if *n > limits::MAX_REGION_RECTS {
                drop(rects);
                let what = format!(
                    "more than {} rectangles in a region",
                    limits::MAX_REGION_RECTS
                );
                limits::exceeded(dh, client, &what);
                return;
            }
        }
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
        limits::with_id(&state.display_handle, client.clone(), |counts| {
            counts
                .region_rects
                .lock()
                .unwrap()
                .remove(&resource.id().protocol_id());
        });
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
        match request {
            wl_surface::Request::Frame { callback } => {
                let pending = with_states(resource, |states| {
                    states
                        .cached_state
                        .get::<SurfaceAttributes>()
                        .pending()
                        .frame_callbacks
                        .len()
                });
                if pending >= limits::MAX_PENDING_FRAME_CALLBACKS {
                    let what = format!(
                        "more than {} frame callbacks before a commit",
                        limits::MAX_PENDING_FRAME_CALLBACKS
                    );
                    limits::exceeded(dh, client, &what);
                    return;
                }
                // Made as smithay makes it, and known until it is gone.
                super::frame_callbacks::frame_requested(resource, callback, data_init);
                return;
            }
            wl_surface::Request::Damage { .. } | wl_surface::Request::DamageBuffer { .. } => {
                // Beyond the limit the whole buffer counts as damaged.
                let full = with_states(resource, |states| {
                    let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                    let damage = &mut attributes.pending().damage;
                    if damage.len() < limits::MAX_PENDING_DAMAGE {
                        return false;
                    }
                    damage.clear();
                    damage.push(Damage::Buffer(smithay::utils::Rectangle::from_size(
                        (COORDINATE_LIMIT, COORDINATE_LIMIT).into(),
                    )));
                    true
                });
                if full {
                    return;
                }
            }
            _ => {}
        }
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
        limits::with_id(&state.display_handle, client.clone(), |counts| {
            limits::give_back(&counts.surfaces);
        });
        <CompositorState as Dispatch<WlSurface, SurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

/// How deep a surface's subsurfaces may nest. smithay walks the tree on
/// every commit of a member (recursively), so a deep chain costs every
/// commit its depth: a client nesting thousands of subsurfaces stalled the
/// compositor for minutes. A `get_subsurface` that would nest deeper ends
/// the client (`wl_display.no_memory`).
pub const MAX_SUBSURFACE_DEPTH: usize = 32;

/// How many levels of subsurfaces hang below `surface` (0 for none),
/// counted up to `limit`.
fn subtree_height(surface: &WlSurface, limit: usize) -> usize {
    let mut height = 0;
    let mut level = vec![surface.clone()];
    while !level.is_empty() && height <= limit {
        level = level.iter().flat_map(get_children).collect();
        if !level.is_empty() {
            height += 1;
        }
    }
    height
}

impl Dispatch<WlSubcompositor, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlSubcompositor,
        request: wl_subcompositor::Request,
        data: &(),
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_subcompositor::Request::GetSubsurface {
            surface, parent, ..
        } = &request
        {
            let mut above = 1;
            let mut at = parent.clone();
            while let Some(p) = get_parent(&at) {
                above += 1;
                at = p;
                if above > MAX_SUBSURFACE_DEPTH {
                    break;
                }
            }
            if above + subtree_height(surface, MAX_SUBSURFACE_DEPTH) > MAX_SUBSURFACE_DEPTH {
                let what = format!("subsurfaces nested more than {MAX_SUBSURFACE_DEPTH} deep");
                limits::exceeded(dh, client, &what);
                return;
            }
        }
        <CompositorState as Dispatch<WlSubcompositor, (), Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }
}

// wl_shm: smithay's, through `protocol::limits` (descriptors per client).

// smithay's `delegate_compositor!`, without wl_region and wl_surface (above).
delegate_global_dispatch!(Limen: [WlCompositor: ()] => CompositorState);
delegate_global_dispatch!(Limen: [WlSubcompositor: ()] => CompositorState);
delegate_dispatch!(Limen: [WlCompositor: ()] => CompositorState);
delegate_dispatch!(Limen: [WlCallback: ()] => CompositorState);
/// `place_above` and `place_below` with the subsurface itself as the
/// sibling: smithay takes it out of its parent's list and inserts it one
/// past where it was, beyond the end (a panic). The protocol's answer is
/// `bad_surface`: a surface is no sibling of itself.
impl Dispatch<WlSubsurface, SubsurfaceUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlSubsurface,
        request: wl_subsurface::Request,
        data: &SubsurfaceUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wl_subsurface::Request::PlaceAbove { sibling }
        | wl_subsurface::Request::PlaceBelow { sibling } = &request
            && sibling == data.surface()
        {
            resource.post_error(
                wl_subsurface::Error::BadSurface,
                "a subsurface is no sibling of itself",
            );
            return;
        }
        <CompositorState as Dispatch<WlSubsurface, SubsurfaceUserData, Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: smithay::reexports::wayland_server::backend::ClientId,
        resource: &WlSubsurface,
        data: &SubsurfaceUserData,
    ) {
        <CompositorState as Dispatch<WlSubsurface, SubsurfaceUserData, Self>>::destroyed(
            state, client, resource, data,
        );
    }
}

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
