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
//! - **Modality, icons, the bell.** Kept per window ([`window_extras`]) and
//!   shown in the debug state; `limen_window_management_v1` has no events
//!   for them yet.

use smithay::{
    delegate_xdg_dialog, delegate_xdg_foreign, delegate_xdg_system_bell,
    delegate_xdg_toplevel_icon,
    reexports::{
        wayland_protocols::xdg::shell::server::xdg_toplevel::XdgToplevel,
        wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    },
    wayland::{
        compositor::with_states,
        shell::xdg::{
            ToplevelSurface,
            dialog::{XdgDialogHandler, XdgDialogState},
        },
        xdg_foreign::{XdgForeignHandler, XdgForeignState},
        xdg_system_bell::{XdgSystemBellHandler, XdgSystemBellState},
        xdg_toplevel_icon::{ToplevelIconCachedState, XdgToplevelIconHandler, XdgToplevelIconManager},
    },
};

use crate::Limen;

/// The globals of this module.
#[derive(Debug)]
pub struct ShellGlobals {
    pub dialog: XdgDialogState,
    pub icon: XdgToplevelIconManager,
    pub foreign: XdgForeignState,
    pub bell: XdgSystemBellState,
    /// How often the bell rang, and for which surface last.
    pub bells: u64,
    pub last_bell: Option<WlSurface>,
}

impl ShellGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            dialog: XdgDialogState::new::<Limen>(dh),
            icon: XdgToplevelIconManager::new::<Limen>(dh),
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
        let mut icon = states.cached_state.get::<ToplevelIconCachedState>();
        let icon = icon.current();
        WindowExtras {
            modal,
            icon_name: icon.icon_name().map(str::to_string),
            icon_buffers: icon.buffers().iter().map(|(_, scale)| *scale).collect(),
        }
    })
}

impl XdgDialogHandler for Limen {
    fn modal_changed(&mut self, toplevel: ToplevelSurface, is_modal: bool) {
        with_states(toplevel.wl_surface(), |states| {
            states.data_map.insert_if_missing_threadsafe(Modal::default);
            states
                .data_map
                .get::<Modal>()
                .unwrap()
                .0
                .store(is_modal, std::sync::atomic::Ordering::Release);
        });
        self.mark_changed();
    }
}

impl XdgToplevelIconHandler for Limen {
    fn set_icon(&mut self, _toplevel: XdgToplevel, wl_surface: WlSurface) {
        tracing::debug!(surface = ?wl_surface.id(), "toplevel icon pending");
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
        self.clients.shell.last_bell = surface;
    }
}

delegate_xdg_dialog!(Limen);
delegate_xdg_toplevel_icon!(Limen);
delegate_xdg_foreign!(Limen);
delegate_xdg_system_bell!(Limen);
