//! Shell extras: `xdg_wm_dialog_v1` (modal dialogs), `xdg_toplevel_icon_v1`,
//! `zxdg_exporter_v2`/`zxdg_importer_v2` (xdg-foreign: a portal or another
//! process makes its dialog a child of a window it does not own) and
//! `xdg_system_bell_v1`.
//!
//! limen decides no window policy; it keeps what the clients say for the
//! window manager:
//!
//! - **Parents.** A parent set through xdg-foreign is the toplevel's parent
//!   like `xdg_toplevel.set_parent`, so the window manager gets it with
//!   `limen_window_v1.parent` in the next update.
//! - **Modality, icons, the bell.** Kept per window ([`window_extras`]),
//!   shown in the debug state and told to the window manager:
//!   `limen_window_v1.modal`, `icon` and `icon_image` (the copied pixels in
//!   a memfd), `limen_window_manager_v1.bell`.
//! - **Icons** are served here, not by smithay: smithay's implementation
//!   keeps the client's buffers and posts `no_buffer` when one is destroyed
//!   after its icon, because the icon's destructor runs only after the
//!   client's whole batch of requests; Qt 6 destroys the icon, then the
//!   buffer, and was disconnected. Here `set_icon` copies the name and the
//!   pixels (double-buffered, applied with the toplevel's commit), so the
//!   client may destroy icon and buffers right away.

use smithay::{
    delegate_xdg_system_bell,
    reexports::{
        wayland_protocols::xdg::{
            dialog::v1::server::{
                xdg_dialog_v1::{self, XdgDialogV1},
                xdg_wm_dialog_v1::{self, XdgWmDialogV1},
            },
            foreign::zv2::server::{
                zxdg_exported_v2::ZxdgExportedV2,
                zxdg_exporter_v2::{self, ZxdgExporterV2},
                zxdg_imported_v2::ZxdgImportedV2,
                zxdg_importer_v2::ZxdgImporterV2,
            },
            shell::server::xdg_toplevel::XdgToplevel,
            toplevel_icon::v1::server::{
                xdg_toplevel_icon_manager_v1::{self, XdgToplevelIconManagerV1},
                xdg_toplevel_icon_v1::{self, XdgToplevelIconV1},
            },
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource, Weak,
            backend::GlobalId, protocol::wl_surface::WlSurface,
        },
    },
    wayland::{
        compositor::{Cacheable, with_states},
        shm::with_buffer_contents,
        xdg_foreign::{
            XdgExportedUserData, XdgForeignHandler, XdgForeignState, XdgImportedUserData,
        },
        xdg_system_bell::{XdgSystemBellHandler, XdgSystemBellState},
    },
};

use crate::Limen;

/// The globals of this module.
#[derive(Debug)]
pub struct ShellGlobals {
    pub dialog: GlobalId,
    pub icon: GlobalId,
    pub foreign: XdgForeignState,
    pub bell: XdgSystemBellState,
    /// How often the bell rang, and for which surface last.
    pub bells: u64,
    pub last_bell: Option<WlSurface>,
}

impl ShellGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            dialog: dh.create_global::<Limen, XdgWmDialogV1, ()>(1, ()),
            icon: dh.create_global::<Limen, XdgToplevelIconManagerV1, ()>(1, ()),
            foreign: XdgForeignState::new::<Limen>(dh),
            bell: XdgSystemBellState::new::<Limen>(dh),
            bells: 0,
            last_bell: None,
        }
    }
}

/// Marks a toplevel as a modal dialog.
#[derive(Debug, Default)]
struct Modal(std::sync::atomic::AtomicBool);

/// What a window said about itself beyond xdg-shell.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowExtras {
    pub modal: bool,
    /// The icon's name in the icon theme, if it named one.
    pub icon_name: Option<String>,
    /// The icon's buffers: their scales.
    pub icon_buffers: Vec<i32>,
}

/// The extras of a toplevel's surface.
pub fn window_extras(surface: &WlSurface) -> WindowExtras {
    with_states(surface, |states| {
        let modal = states
            .data_map
            .get::<Modal>()
            .is_some_and(|m| m.0.load(std::sync::atomic::Ordering::Acquire));
        let mut icon = states.cached_state.get::<ToplevelIcon>();
        let icon = icon.current();
        WindowExtras {
            modal,
            icon_name: icon.name.clone(),
            icon_buffers: icon.images.iter().map(|i| i.scale).collect(),
        }
    })
}

/// A toplevel's icon as it last committed it; `None` if it has none (never
/// set, or removed).
pub fn window_icon(surface: &WlSurface) -> Option<ToplevelIcon> {
    with_states(surface, |states| {
        let mut icon = states.cached_state.get::<ToplevelIcon>();
        let icon = icon.current();
        (icon.name.is_some() || !icon.images.is_empty()).then(|| icon.clone())
    })
}

/// The pixels of an icon image in a sealed memfd (it can neither shrink,
/// grow nor change: the window manager maps it without fear), for
/// `icon_image`.
pub fn icon_image_fd(image: &IconImage) -> std::io::Result<std::os::fd::OwnedFd> {
    use rustix::fs::{MemfdFlags, SealFlags};
    let fd = rustix::fs::memfd_create(
        "limen-icon",
        MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
    )?;
    let mut file = std::fs::File::from(fd);
    std::io::Write::write_all(&mut file, &image.pixels)?;
    rustix::fs::fcntl_add_seals(
        &file,
        SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL,
    )?;
    Ok(std::os::fd::OwnedFd::from(file))
}

/// The largest icon edge limen keeps, in buffer pixels, and how many images
/// one icon may have (images were heap copies without
/// bound).
pub const ICON_MAX_EDGE: i32 = 512;
pub const ICON_MAX_IMAGES: usize = 16;

/// `xdg_wm_dialog_v1` is served here, not by smithay: smithay's
/// `xdg_dialog_v1` holds its toplevel and the toplevel's data holds the
/// dialog, a reference cycle that only the dialog's `destroy` request
/// breaks. A client that went without destroying it (one killed by a
/// protocol error, say) left its toplevel's state, surface and last buffer
/// (with the shm pool's fd and mapping) behind for good. Here a dialog
/// holds its toplevel weakly.
#[derive(Debug)]
pub struct DialogData {
    toplevel: Weak<XdgToplevel>,
}

/// Marks a toplevel that has an `xdg_dialog_v1`.
#[derive(Debug, Default)]
struct HasDialog(std::sync::atomic::AtomicBool);

impl Limen {
    fn modal_changed(&mut self, surface: &WlSurface, is_modal: bool) {
        let changed = with_states(surface, |states| {
            states.data_map.insert_if_missing_threadsafe(Modal::default);
            states
                .data_map
                .get::<Modal>()
                .unwrap()
                .0
                .swap(is_modal, std::sync::atomic::Ordering::AcqRel)
                != is_modal
        });
        if changed {
            self.mark_changed();
        }
    }

    /// The wl_surface of a dialog's toplevel, while both are alive.
    fn dialog_surface(&self, data: &DialogData) -> Option<WlSurface> {
        let toplevel = data.toplevel.upgrade().ok()?;
        self.xdg_shell_state
            .get_toplevel(&toplevel)
            .map(|t| t.wl_surface().clone())
    }
}

impl GlobalDispatch<XdgWmDialogV1, ()> for Limen {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<XdgWmDialogV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }
}

impl Dispatch<XdgWmDialogV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        resource: &XdgWmDialogV1,
        request: xdg_wm_dialog_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let xdg_wm_dialog_v1::Request::GetXdgDialog { id, toplevel } = request {
            let surface = state
                .xdg_shell_state
                .get_toplevel(&toplevel)
                .map(|t| t.wl_surface().clone());
            let used = surface.as_ref().is_some_and(|surface| {
                with_states(surface, |states| {
                    states
                        .data_map
                        .insert_if_missing_threadsafe(HasDialog::default);
                    states
                        .data_map
                        .get::<HasDialog>()
                        .unwrap()
                        .0
                        .swap(true, std::sync::atomic::Ordering::AcqRel)
                })
            });
            if used {
                resource.post_error(
                    xdg_wm_dialog_v1::Error::AlreadyUsed,
                    "the toplevel already has a dialog object",
                );
                return;
            }
            data_init.init(
                id,
                DialogData {
                    toplevel: toplevel.downgrade(),
                },
            );
        }
    }
}

impl Dispatch<XdgDialogV1, DialogData> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &XdgDialogV1,
        request: xdg_dialog_v1::Request,
        data: &DialogData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        let Some(surface) = state.dialog_surface(data) else {
            return;
        };
        match request {
            xdg_dialog_v1::Request::SetModal => state.modal_changed(&surface, true),
            xdg_dialog_v1::Request::UnsetModal => state.modal_changed(&surface, false),
            _ => {}
        }
    }

    fn destroyed(
        state: &mut Self,
        _client: smithay::reexports::wayland_server::backend::ClientId,
        _resource: &XdgDialogV1,
        data: &DialogData,
    ) {
        // The window is no modal dialog any more, and may get a new
        // dialog object.
        let Some(surface) = state.dialog_surface(data) else {
            return;
        };
        state.modal_changed(&surface, false);
        with_states(&surface, |states| {
            if let Some(flag) = states.data_map.get::<HasDialog>() {
                flag.0.store(false, std::sync::atomic::Ordering::Release);
            }
        });
    }
}

/// One image of an icon: a copy of the client's buffer.
#[derive(Debug, Clone, PartialEq)]
pub struct IconImage {
    pub size: u32,
    pub scale: i32,
    /// Premultiplied B, G, R, A rows.
    pub pixels: std::sync::Arc<Vec<u8>>,
}

/// A toplevel's icon, double-buffered with its surface.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToplevelIcon {
    pub name: Option<String>,
    pub images: Vec<IconImage>,
}

impl Cacheable for ToplevelIcon {
    fn commit(&mut self, _dh: &DisplayHandle) -> Self {
        self.clone()
    }

    fn merge_into(self, into: &mut Self, _dh: &DisplayHandle) {
        *into = self;
    }
}

/// An icon being built; frozen once given to a toplevel.
#[derive(Debug, Default)]
pub struct IconBuilder {
    icon: std::sync::Mutex<ToplevelIcon>,
    frozen: std::sync::atomic::AtomicBool,
}

impl GlobalDispatch<XdgToplevelIconManagerV1, ()> for Limen {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<XdgToplevelIconManagerV1>,
        _global_data: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        // No preferred sizes: clients send what they have.
        data_init.init(resource, ()).done();
    }
}

impl Dispatch<XdgToplevelIconManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _client: &Client,
        _resource: &XdgToplevelIconManagerV1,
        request: xdg_toplevel_icon_manager_v1::Request,
        _data: &(),
        _dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        use xdg_toplevel_icon_manager_v1::Request;
        match request {
            Request::CreateIcon { id } => {
                data_init.init(id, IconBuilder::default());
            }
            Request::SetIcon { toplevel, icon } => {
                let Some(surface) = state
                    .scene
                    .toplevels()
                    .find(|n| n.toplevel().xdg_toplevel() == &toplevel)
                    .map(|n| n.wl_surface().clone())
                else {
                    return;
                };
                let copy = icon
                    .as_ref()
                    .and_then(|i| i.data::<IconBuilder>())
                    .map(|b| {
                        b.frozen.store(true, std::sync::atomic::Ordering::Release);
                        b.icon.lock().unwrap().clone()
                    })
                    .unwrap_or_default();
                with_states(&surface, |states| {
                    *states.cached_state.get::<ToplevelIcon>().pending() = copy;
                });
                state.mark_changed();
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl Dispatch<XdgToplevelIconV1, IconBuilder> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        icon: &XdgToplevelIconV1,
        request: xdg_toplevel_icon_v1::Request,
        data: &IconBuilder,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        use xdg_toplevel_icon_v1::{Error, Request};
        let frozen = data.frozen.load(std::sync::atomic::Ordering::Acquire);
        match request {
            Request::SetName { .. } | Request::AddBuffer { .. } if frozen => {
                icon.post_error(Error::Immutable, "the icon was already given to a toplevel");
            }
            Request::SetName { icon_name } => data.icon.lock().unwrap().name = Some(icon_name),
            Request::AddBuffer { scale, .. } if scale < 1 => {
                icon.post_error(Error::InvalidBuffer, "the scale must be at least 1");
            }
            Request::AddBuffer { buffer, scale } => {
                let copied = with_buffer_contents(&buffer, |ptr, len, d| {
                    if d.width != d.height || d.width <= 0 {
                        return Err("the buffer must be a square");
                    }
                    if d.width > ICON_MAX_EDGE {
                        return Err("the icon is larger than 512 pixels");
                    }
                    let (w, stride, offset) =
                        (d.width as usize, d.stride as usize, d.offset as usize);
                    let need = offset + stride * (w - 1) + w * 4;
                    if stride < w * 4 || need > len {
                        return Err("the buffer does not fit its pool");
                    }
                    let mut pixels = Vec::with_capacity(w * w * 4);
                    for row in 0..w {
                        // SAFETY: inside the pool's mapping (checked above);
                        // copied out without a reference, as in
                        // `render::import`.
                        unsafe {
                            let start = ptr.add(offset + row * stride);
                            let mut line = vec![0u8; w * 4];
                            std::ptr::copy_nonoverlapping(start, line.as_mut_ptr(), w * 4);
                            pixels.extend_from_slice(&line);
                        }
                    }
                    Ok((d.width as u32, pixels))
                });
                match copied {
                    Ok(Ok((size, pixels))) => {
                        let mut icon = data.icon.lock().unwrap();
                        // A buffer of the same size and scale replaces the old one.
                        icon.images
                            .retain(|i| !(i.size == size && i.scale == scale));
                        if icon.images.len() >= ICON_MAX_IMAGES {
                            tracing::debug!(scale, "an icon with too many images: one ignored");
                            return;
                        }
                        icon.images.push(IconImage {
                            size,
                            scale,
                            pixels: std::sync::Arc::new(pixels),
                        });
                    }
                    Ok(Err(message)) => icon.post_error(Error::InvalidBuffer, message),
                    Err(_) => icon.post_error(Error::InvalidBuffer, "the buffer must be wl_shm"),
                }
            }
            Request::Destroy => {}
            _ => {}
        }
    }
}

impl XdgForeignHandler for Limen {
    fn xdg_foreign_state(&mut self) -> &mut XdgForeignState {
        &mut self.clients.shell.foreign
    }
}

impl XdgSystemBellHandler for Limen {
    fn ring(&mut self, surface: Option<WlSurface>) {
        tracing::debug!(surface = ?surface.as_ref().map(|s| s.id()), "system bell");
        self.clients.shell.bells += 1;
        let window = surface
            .as_ref()
            .and_then(|s| self.scene.node_for_surface(s));
        self.clients.shell.last_bell = surface;
        self.wm_bell(window);
    }
}

/// `export_toplevel` of a surface that is no toplevel is the exporter's
/// `invalid_surface`. smithay exports any surface, and the client that
/// imports it and calls `set_parent_of` then gets `invalid_surface`
/// itself: one client could get another (a portal) disconnected.
impl Dispatch<ZxdgExporterV2, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &ZxdgExporterV2,
        request: zxdg_exporter_v2::Request,
        data: &(),
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let zxdg_exporter_v2::Request::ExportToplevel { surface, .. } = &request
            && smithay::wayland::compositor::get_role(surface)
                != Some(smithay::wayland::shell::xdg::XDG_TOPLEVEL_ROLE)
        {
            resource.post_error(
                zxdg_exporter_v2::Error::InvalidSurface,
                "only an xdg_toplevel can be exported",
            );
            return;
        }
        <XdgForeignState as Dispatch<ZxdgExporterV2, (), Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }
}

// smithay's `delegate_xdg_foreign!`, with the exporter above.
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [ZxdgExporterV2: ()] => XdgForeignState);
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [ZxdgImporterV2: ()] => XdgForeignState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [ZxdgImporterV2: ()] => XdgForeignState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [ZxdgExportedV2: XdgExportedUserData] => XdgForeignState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [ZxdgImportedV2: XdgImportedUserData] => XdgForeignState);
delegate_xdg_system_bell!(Limen);

#[cfg(test)]
mod tests {
    use super::*;

    /// The memfd handed to the window manager is sealed: it can neither
    /// shrink, grow nor change.
    #[test]
    fn icon_memfds_are_sealed() {
        let image = IconImage {
            size: 2,
            scale: 1,
            pixels: std::sync::Arc::new(vec![7; 16]),
        };
        let fd = icon_image_fd(&image).unwrap();
        let seals = rustix::fs::fcntl_get_seals(&fd).unwrap();
        use rustix::fs::SealFlags;
        assert!(
            seals
                .contains(SealFlags::SHRINK | SealFlags::GROW | SealFlags::WRITE | SealFlags::SEAL)
        );
        assert!(rustix::fs::ftruncate(&fd, 0).is_err());
    }
}
