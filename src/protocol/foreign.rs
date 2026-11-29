//! `zxdg_exporter_v2` / `zxdg_importer_v2` (xdg-foreign): a portal or another
//! process makes its dialog a child of a window it does not own. A parent
//! set this way is the toplevel's parent like `xdg_toplevel.set_parent`,
//! so the window manager gets it with `limen_window_v1.parent`.
//!
//! Served here, not by smithay: smithay's `set_parent_of` checks the
//! relationship while it holds the child's state lock, and the check locks
//! the parent's; with the exported surface as its own child the lock is
//! taken twice and the compositor deadlocks for good (one request of one
//! client). It also exported surfaces that are no toplevel, and then the
//! importing client was disconnected for the exporter's mistake.
//!
//! - `export_toplevel` of a surface without the toplevel role is the
//!   exporter's `invalid_surface`.
//! - `set_parent_of` with a child that is no toplevel, the exported surface
//!   itself, or a child that would close a loop of parents is the
//!   importer's `invalid_surface`.
//! - When an export goes, its importers get `destroyed` and a parent set
//!   through it is unset; when an import goes, the parent it set is unset.

use std::collections::HashMap;

use smithay::{
    reexports::{
        wayland_protocols::xdg::foreign::zv2::server::{
            zxdg_exported_v2::{self, ZxdgExportedV2},
            zxdg_exporter_v2::{self, ZxdgExporterV2},
            zxdg_imported_v2::{self, ZxdgImportedV2},
            zxdg_importer_v2::{self, ZxdgImporterV2},
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
            backend::{ClientId, GlobalId},
            protocol::wl_surface::WlSurface,
        },
    },
    wayland::{
        compositor::{get_role, with_states},
        shell::{
            is_valid_parent,
            xdg::{XDG_TOPLEVEL_ROLE, XdgShellHandler, XdgToplevelSurfaceData},
        },
    },
};

use crate::Limen;

/// The exports, by handle.
#[derive(Debug)]
pub struct ForeignState {
    _exporter: GlobalId,
    _importer: GlobalId,
    exports: HashMap<String, Export>,
}

#[derive(Debug)]
struct Export {
    surface: WlSurface,
    imported: Vec<ZxdgImportedV2>,
    /// The child a `set_parent_of` gave this surface as parent, and by
    /// which import.
    child: Option<(WlSurface, ZxdgImportedV2)>,
}

/// The handle of an `zxdg_exported_v2` or `zxdg_imported_v2`.
#[derive(Debug)]
pub struct Handle(String);

impl ForeignState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            _exporter: dh.create_global::<Limen, ZxdgExporterV2, ()>(1, ()),
            _importer: dh.create_global::<Limen, ZxdgImporterV2, ()>(1, ()),
            exports: HashMap::new(),
        }
    }
}

/// 32 random alphanumeric characters (unguessable: a handle is a
/// capability).
fn new_handle() -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = [0u8; 32];
    let random = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut bytes));
    if random.is_err() {
        // No urandom: a hash of the time and a counter, still unique.
        use std::hash::{BuildHasher, Hasher};
        for (i, chunk) in bytes.chunks_mut(8).enumerate() {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_usize(i);
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_nanos()),
            );
            chunk.copy_from_slice(&h.finish().to_ne_bytes()[..chunk.len()]);
        }
    }
    bytes
        .iter()
        .map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char)
        .collect()
}

impl Limen {
    /// Unsets the parent `handle`'s export gave its child, if `by` (or any
    /// import, for `None`) set it.
    fn foreign_unset_parent(&mut self, handle: &str, by: Option<&ZxdgImportedV2>) {
        let Some(export) = self.clients.shell.foreign.exports.get_mut(handle) else {
            return;
        };
        let Some((child, setter)) = export.child.as_ref() else {
            return;
        };
        if by.is_some_and(|by| by != setter) {
            return;
        }
        let child = child.clone();
        let parent = export.surface.clone();
        export.child = None;
        let changed = child.is_alive()
            && with_states(&child, |states| {
                let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
                    return false;
                };
                let mut role = data.lock().unwrap();
                let set = role.parent.as_ref() == Some(&parent);
                if set {
                    role.parent = None;
                }
                set
            });
        if changed {
            self.foreign_parent_changed(&child);
        }
    }

    fn foreign_parent_changed(&mut self, child: &WlSurface) {
        if let Some(toplevel) = self
            .xdg_shell_state
            .toplevel_surfaces()
            .iter()
            .find(|t| t.wl_surface() == child)
            .cloned()
        {
            XdgShellHandler::parent_changed(self, toplevel);
        }
    }
}

impl GlobalDispatch<ZxdgExporterV2, ()> for Limen {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZxdgExporterV2>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZxdgExporterV2, ()> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZxdgExporterV2,
        request: zxdg_exporter_v2::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_exporter_v2::Request::ExportToplevel { id, surface } = request {
            if get_role(&surface) != Some(XDG_TOPLEVEL_ROLE) {
                resource.post_error(
                    zxdg_exporter_v2::Error::InvalidSurface,
                    "only an xdg_toplevel can be exported",
                );
                return;
            }
            let handle = new_handle();
            let exported = data_init.init(id, Handle(handle.clone()));
            exported.handle(handle.clone());
            state.clients.shell.foreign.exports.insert(
                handle,
                Export {
                    surface,
                    imported: Vec::new(),
                    child: None,
                },
            );
        }
    }
}

impl Dispatch<ZxdgExportedV2, Handle> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &ZxdgExportedV2,
        _request: zxdg_exported_v2::Request,
        _data: &Handle,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
    }

    fn destroyed(state: &mut Self, _client: ClientId, _resource: &ZxdgExportedV2, data: &Handle) {
        state.foreign_unset_parent(&data.0, None);
        if let Some(export) = state.clients.shell.foreign.exports.remove(&data.0) {
            for imported in export.imported {
                if imported.is_alive() {
                    imported.destroyed();
                }
            }
        }
    }
}

impl GlobalDispatch<ZxdgImporterV2, ()> for Limen {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<ZxdgImporterV2>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<ZxdgImporterV2, ()> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &ZxdgImporterV2,
        request: zxdg_importer_v2::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_importer_v2::Request::ImportToplevel { id, handle } = request {
            let imported = data_init.init(id, Handle(handle.clone()));
            match state.clients.shell.foreign.exports.get_mut(&handle) {
                Some(export) => export.imported.push(imported),
                None => imported.destroyed(),
            }
        }
    }
}

impl Dispatch<ZxdgImportedV2, Handle> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &ZxdgImportedV2,
        request: zxdg_imported_v2::Request,
        data: &Handle,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let zxdg_imported_v2::Request::SetParentOf { surface: child } = request else {
            return;
        };
        let Some(parent) = state
            .clients
            .shell
            .foreign
            .exports
            .get(&data.0)
            .map(|e| e.surface.clone())
        else {
            return;
        };
        if get_role(&child) != Some(XDG_TOPLEVEL_ROLE) {
            resource.post_error(
                zxdg_imported_v2::Error::InvalidSurface,
                "the child is no xdg_toplevel",
            );
            return;
        }
        // Checked with no surface's state locked (smithay checked it
        // under the child's lock, which the check takes again when the
        // child is the parent).
        if child == parent || !is_valid_parent(&child, &parent) {
            resource.post_error(
                zxdg_imported_v2::Error::InvalidSurface,
                "invalid parent relationship",
            );
            return;
        }
        let changed = with_states(&child, |states| {
            let Some(data) = states.data_map.get::<XdgToplevelSurfaceData>() else {
                return false;
            };
            let mut role = data.lock().unwrap();
            let changed = role.parent.as_ref() != Some(&parent);
            role.parent = Some(parent.clone());
            changed
        });
        if let Some(export) = state.clients.shell.foreign.exports.get_mut(&data.0) {
            export.child = Some((child.clone(), resource.clone()));
        }
        if changed {
            state.foreign_parent_changed(&child);
        }
    }

    fn destroyed(state: &mut Self, _client: ClientId, resource: &ZxdgImportedV2, data: &Handle) {
        state.foreign_unset_parent(&data.0, Some(resource));
        if let Some(export) = state.clients.shell.foreign.exports.get_mut(&data.0) {
            export.imported.retain(|i| i != resource);
        }
    }
}
