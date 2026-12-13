//! `ext-image-capture-source-v1` and `ext-foreign-toplevel-list-v1`.
//!
//! A source names an output (from a `wl_output`) or a window (from an
//! `ext_foreign_toplevel_handle_v1`). The toplevel list is smithay's
//! `ForeignToplevelListState`, kept in step with the scene after every
//! dispatch: a window is listed once it has mapped, its title and app id
//! follow the client's (a secret window's title is never told:
//! `protocol::toplevel_management`), and it is closed when the window goes
//! away, which also stops every capture of it.

use smithay::{
    delegate_foreign_toplevel_list,
    output::Output,
    reexports::{
        wayland_protocols::ext::image_capture_source::v1::server::{
            ext_foreign_toplevel_image_capture_source_manager_v1::{
                self, ExtForeignToplevelImageCaptureSourceManagerV1,
            },
            ext_image_capture_source_v1::{self, ExtImageCaptureSourceV1},
            ext_output_image_capture_source_manager_v1::{
                self, ExtOutputImageCaptureSourceManagerV1,
            },
        },
        wayland_server::{Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New},
    },
    wayland::foreign_toplevel_list::{
        ForeignToplevelHandle, ForeignToplevelListHandler, ForeignToplevelListState,
    },
};

use super::{SourceKind, ToplevelEntry, copy, screencopy};
use crate::Limen;

/// Creates the capture globals.
pub fn create_globals(dh: &DisplayHandle) {
    dh.create_global::<Limen, ExtOutputImageCaptureSourceManagerV1, _>(1, ());
    dh.create_global::<Limen, ExtForeignToplevelImageCaptureSourceManagerV1, _>(1, ());
    copy::create_global(dh);
    screencopy::create_global(dh);
}

impl GlobalDispatch<ExtOutputImageCaptureSourceManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtOutputImageCaptureSourceManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    /// Not for sandboxed clients (`protocol::security`).
    fn can_view(client: smithay::reexports::wayland_server::Client, _global_data: &()) -> bool {
        crate::protocol::security::may_see(&client, "ext_output_image_capture_source_manager_v1")
    }
}

impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ExtOutputImageCaptureSourceManagerV1,
        request: ext_output_image_capture_source_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_output_image_capture_source_manager_v1::Request::CreateSource {
                source,
                output,
            } => {
                let kind = Output::from_resource(&output)
                    .map(SourceKind::Output)
                    .unwrap_or(SourceKind::Gone);
                data_init.init(source, kind);
            }
            ext_output_image_capture_source_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl GlobalDispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<ExtForeignToplevelImageCaptureSourceManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    /// Not for sandboxed clients (`protocol::security`).
    fn can_view(client: smithay::reexports::wayland_server::Client, _global_data: &()) -> bool {
        crate::protocol::security::may_see(
            &client,
            "ext_foreign_toplevel_image_capture_source_manager_v1",
        )
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &ExtForeignToplevelImageCaptureSourceManagerV1,
        request: ext_foreign_toplevel_image_capture_source_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        match request {
            ext_foreign_toplevel_image_capture_source_manager_v1::Request::CreateSource {
                source,
                toplevel_handle,
            } => {
                let kind = ForeignToplevelHandle::from_resource(&toplevel_handle)
                    .filter(|h| !h.is_closed())
                    .and_then(|h| state.capture.node_for_handle(&h))
                    .map(SourceKind::Toplevel)
                    .unwrap_or(SourceKind::Gone);
                data_init.init(source, kind);
            }
            ext_foreign_toplevel_image_capture_source_manager_v1::Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCaptureSourceV1, SourceKind> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &ExtImageCaptureSourceV1,
        _: ext_image_capture_source_v1::Request,
        _: &SourceKind,
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        // Only `destroy`, which needs nothing.
    }
}

impl ForeignToplevelListHandler for Limen {
    fn foreign_toplevel_list_state(&mut self) -> &mut ForeignToplevelListState {
        &mut self.capture.toplevel_list
    }
}

delegate_foreign_toplevel_list!(Limen);

/// Brings the toplevel list in step with the scene; windows that went away
/// stop their captures.
pub fn sync_toplevels(state: &mut Limen) {
    // What every client is told of each window: a secret one's title never
    // (`Limen::taskbar_title`).
    let told: Vec<(crate::scene::NodeId, String, String)> = state
        .scene
        .toplevels()
        .filter(|n| n.mapped)
        .map(|n| (n.id, state.taskbar_title(n), n.app_id().unwrap_or_default()))
        .collect();
    let capture = &mut state.capture;
    let mut gone: Vec<_> = capture
        .toplevels
        .keys()
        .filter(|id| state.scene.node(**id).is_none_or(|n| !n.mapped))
        .copied()
        .collect();
    gone.sort();
    for id in gone {
        if let Some(entry) = capture.toplevels.remove(&id) {
            capture.toplevel_list.remove_toplevel(&entry.handle);
        }
        copy::source_gone(capture, id);
    }
    for (id, title, app_id) in told {
        match capture.toplevels.get_mut(&id) {
            Some(entry) => {
                let mut changed = false;
                if entry.title != title {
                    entry.handle.send_title(&title);
                    entry.title = title;
                    changed = true;
                }
                if entry.app_id != app_id {
                    entry.handle.send_app_id(&app_id);
                    entry.app_id = app_id;
                    changed = true;
                }
                if changed {
                    entry.handle.send_done();
                }
            }
            None => {
                let handle = capture
                    .toplevel_list
                    .new_toplevel::<Limen>(title.clone(), app_id.clone());
                capture.toplevels.insert(
                    id,
                    ToplevelEntry {
                        handle,
                        title,
                        app_id,
                    },
                );
            }
        }
    }
}
