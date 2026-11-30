//! `wl_fixes` (wayland 1.24, version 1): `destroy_registry`.
//!
//! A `wl_registry` has no destructor request, so before `wl_fixes` a
//! registry stayed in the compositor for the life of the connection. Mesa's
//! Vulkan WSI makes a registry for every query (each swapchain, each
//! surface support query) and destroys it only when the compositor offers
//! `wl_fixes`; without it, clients drawing through the driver's swapchain
//! leaked registries in limen, towards `limits::MAX_OBJECTS`.
//!
//! wayland-server keeps registries itself; `Handle::destroy_object` sends
//! `wl_display.delete_id`, frees the id and makes wayland-backend forget the
//! registry (it prunes destroyed registries from those it sends globals to).
//! Version 2's `ack_global_remove` is not offered: limen never gives a
//! removed global's name to another (`protocol::output`), so it has
//! nothing to wait for.

use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    protocol::wl_fixes::{self, WlFixes},
};

use crate::Limen;

/// The version offered.
pub const VERSION: u32 = 1;

/// Creates the global.
pub fn create_global(dh: &DisplayHandle) {
    dh.create_global::<Limen, WlFixes, ()>(VERSION, ());
}

impl GlobalDispatch<WlFixes, ()> for Limen {
    fn bind(
        _state: &mut Self,
        _dh: &DisplayHandle,
        _client: &Client,
        resource: New<WlFixes>,
        _data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<WlFixes, ()> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlFixes,
        request: wl_fixes::Request,
        _data: &(),
        dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // `destroy` is the destructor; `ack_global_remove` is of version 2,
        // never offered (wayland-server refuses it).
        if let wl_fixes::Request::DestroyRegistry { registry } = request
            && let Err(err) = dh.backend_handle().destroy_object::<Limen>(&registry.id())
        {
            tracing::debug!("wl_fixes.destroy_registry of a registry gone: {err:?}");
        }
    }
}
