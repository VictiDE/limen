//! Selections and drag and drop: `wl_data_device` (the clipboard, drag and
//! drop with a drag icon), `zwp_primary_selection_v1`, and the clipboard
//! managers' `zwlr_data_control_v1` and `ext_data_control_v1`.
//!
//! smithay keeps the selections per seat and moves the data between clients
//! (the compositor only hands file descriptors over). What limen adds:
//!
//! - the selection follows keyboard focus: the client that has it gets the
//!   current selections as offers ([`Limen::selection_focus_changed`]); only
//!   that client may set the clipboard;
//! - when the client owning a selection goes away its source dies and smithay
//!   clears the selection: the other clients are told there is none;
//! - drag and drop starts from a pointer grab (smithay's `DnDGrab`, entered
//!   through the press's implicit grab) only with the serial of a press
//!   delivered to the client that asks, and never while the session is
//!   locked (smithay checks only that the serial is the implicit grab's,
//!   whoever got the press); it offers enter, motion
//!   and drop to the
//!   surfaces under the pointer; the drag icon is drawn at the pointer, moved
//!   by its `wl_surface.offset`, above everything but the cursor, until the
//!   drop;
//! - data control is hidden from sandboxed clients (`security::is_restricted`);
//! - while the session is locked no client is offered the selections (the
//!   lock client has keyboard focus but gets no clipboard), no drag icon is
//!   drawn, and a selection set during the lock (by the lock client, the
//!   only one with focus) is cleared right away, so nothing typed into the
//!   lock reaches the session or clipboard managers.

use std::{
    os::fd::OwnedFd,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use smithay::{
    delegate_data_control, delegate_ext_data_control, delegate_primary_selection,
    input::Seat,
    reexports::wayland_server::{
        DisplayHandle, Resource,
        protocol::{wl_data_source::WlDataSource, wl_surface::WlSurface},
    },
    utils::{Logical, Point},
    wayland::{
        compositor::with_states,
        selection::{
            SelectionHandler, SelectionSource, SelectionTarget,
            data_device::{
                ClientDndGrabHandler, DataDeviceHandler, DataDeviceState, ServerDndGrabHandler,
                set_data_device_focus,
            },
            ext_data_control::{
                DataControlHandler as ExtDataControlHandler,
                DataControlState as ExtDataControlState,
            },
            primary_selection::{
                PrimarySelectionHandler, PrimarySelectionState, set_primary_focus,
            },
            wlr_data_control::{DataControlHandler, DataControlState},
        },
    },
};

use super::security::may_see;
use crate::{Limen, scene::tree::SurfaceOffset};

/// The globals of this module.
#[derive(Debug)]
pub struct SelectionGlobals {
    pub data_device: DataDeviceState,
    pub primary: PrimarySelectionState,
    pub wlr_data_control: DataControlState,
    pub ext_data_control: ExtDataControlState,
    /// The drag icon of the drag and drop under way, if it has one.
    pub dnd_icon: Option<WlSurface>,
    /// A selection was set while locked: clear it after this dispatch.
    clear_pending: bool,
    /// Set when one of this compositor's clients disconnects
    /// (`ClientState::disconnected`, which cannot reach the compositor's
    /// state, holds a clone). One per compositor: tests run many in one
    /// process, and a process-wide flag let one compositor take another's
    /// disconnect, so the other never refreshed its selections.
    pub client_gone: Arc<AtomicBool>,
}

impl SelectionGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        let primary = PrimarySelectionState::new::<Limen>(dh);
        let wlr_data_control = DataControlState::new::<Limen, _>(dh, Some(&primary), |client| {
            may_see(client, "zwlr_data_control_manager_v1")
        });
        let ext_data_control = ExtDataControlState::new::<Limen, _>(dh, Some(&primary), |client| {
            may_see(client, "ext_data_control_manager_v1")
        });
        Self {
            data_device: DataDeviceState::new::<Limen>(dh),
            primary,
            wlr_data_control,
            ext_data_control,
            dnd_icon: None,
            clear_pending: false,
            client_gone: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Limen {
    /// Whether one of this compositor's clients went away since the last
    /// call.
    pub(crate) fn take_disconnects(&self) -> bool {
        self.clients
            .selection
            .client_gone
            .swap(false, Ordering::AcqRel)
    }

    /// A client went away. smithay notices a dead selection source only when
    /// it sends the selection again; moving the focus away and back makes it
    /// send it, so the focused client and data control hear at once that the
    /// selection is gone.
    pub(crate) fn refresh_selections(&mut self) {
        let seat = self.seat.clone();
        let focus = self.input.keyboard_focus.clone();
        let client = focus
            .filter(|_| !self.scene.lock.is_locked())
            .and_then(|s| self.display_handle.get_client(s.id()).ok());
        set_data_device_focus(&self.display_handle, &seat, None);
        set_primary_focus(&self.display_handle, &seat, None);
        set_data_device_focus(&self.display_handle, &seat, client.clone());
        set_primary_focus(&self.display_handle, &seat, client);
    }

    /// Keyboard focus moved: the newly focused client gets the selections.
    pub(crate) fn selection_focus_changed(
        &mut self,
        seat: &Seat<Self>,
        focused: Option<&WlSurface>,
    ) {
        let client = focused
            .filter(|_| !self.scene.lock.is_locked())
            .and_then(|s| self.display_handle.get_client(s.id()).ok());
        set_data_device_focus(&self.display_handle, seat, client.clone());
        set_primary_focus(&self.display_handle, seat, client);
    }

    /// Clears the selections if one was set while locked.
    pub(crate) fn clear_selections_set_while_locked(&mut self) {
        if !std::mem::take(&mut self.clients.selection.clear_pending) {
            return;
        }
        tracing::debug!("a selection was set while locked: cleared");
        let seat = self.seat.clone();
        smithay::wayland::selection::data_device::clear_data_device_selection(
            &self.display_handle,
            &seat,
        );
        smithay::wayland::selection::primary_selection::clear_primary_selection(
            &self.display_handle,
            &seat,
        );
    }

    /// The drag icon and where its origin goes, while a drag is under way.
    pub(crate) fn dnd_icon(&self) -> Option<(WlSurface, Point<i32, Logical>)> {
        if self.scene.lock.is_locked() {
            return None;
        }
        let icon = self.clients.selection.dnd_icon.as_ref()?;
        if !icon.is_alive() {
            return None;
        }
        let offset = with_states(icon, |states| {
            states.cached_state.get::<SurfaceOffset>().current().total
        });
        let pointer = self.input.pointer;
        let origin = Point::from((pointer[0].floor() as i32, pointer[1].floor() as i32)) + offset;
        Some((icon.clone(), origin))
    }
}

impl SelectionHandler for Limen {
    type SelectionUserData = ();

    fn new_selection(
        &mut self,
        target: SelectionTarget,
        source: Option<SelectionSource>,
        _seat: Seat<Self>,
    ) {
        tracing::debug!(?target, mime_types = ?source.as_ref().map(|s| s.mime_types()), "new selection");
        if self.scene.lock.is_locked() && source.is_some() {
            self.clients.selection.clear_pending = true;
        }
    }
}

impl DataDeviceHandler for Limen {
    fn data_device_state(&self) -> &DataDeviceState {
        &self.clients.selection.data_device
    }
}

impl ClientDndGrabHandler for Limen {
    fn started(
        &mut self,
        _source: Option<WlDataSource>,
        icon: Option<WlSurface>,
        _seat: Seat<Self>,
    ) {
        self.clients.selection.dnd_icon = icon;
        self.mark_changed();
    }

    fn dropped(&mut self, _target: Option<WlSurface>, _validated: bool, _seat: Seat<Self>) {
        self.clients.selection.dnd_icon = None;
        self.mark_changed();
    }
}

impl ServerDndGrabHandler for Limen {
    fn send(&mut self, _mime_type: String, _fd: OwnedFd, _seat: Seat<Self>) {
        // limen starts no drags of its own.
    }
}

impl PrimarySelectionHandler for Limen {
    fn primary_selection_state(&self) -> &PrimarySelectionState {
        &self.clients.selection.primary
    }
}

impl DataControlHandler for Limen {
    fn data_control_state(&self) -> &DataControlState {
        &self.clients.selection.wlr_data_control
    }
}

impl ExtDataControlHandler for Limen {
    fn data_control_state(&self) -> &ExtDataControlState {
        &self.clients.selection.ext_data_control
    }
}

// The data device: smithay's, except that `start_drag` is checked first
// (see the module documentation).
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [
    smithay::reexports::wayland_server::protocol::wl_data_device_manager::WlDataDeviceManager: ()
] => DataDeviceState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    smithay::reexports::wayland_server::protocol::wl_data_device_manager::WlDataDeviceManager: ()
] => DataDeviceState);
smithay::reexports::wayland_server::delegate_dispatch!(Limen: [
    WlDataSource: smithay::wayland::selection::data_device::DataSourceUserData
] => DataDeviceState);

impl
    smithay::reexports::wayland_server::Dispatch<
        smithay::reexports::wayland_server::protocol::wl_data_device::WlDataDevice,
        smithay::wayland::selection::data_device::DataDeviceUserData,
    > for Limen
{
    fn request(
        state: &mut Self,
        client: &smithay::reexports::wayland_server::Client,
        resource: &smithay::reexports::wayland_server::protocol::wl_data_device::WlDataDevice,
        request: smithay::reexports::wayland_server::protocol::wl_data_device::Request,
        data: &smithay::wayland::selection::data_device::DataDeviceUserData,
        dh: &DisplayHandle,
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, Self>,
    ) {
        use smithay::reexports::wayland_server::protocol::wl_data_device::Request;
        if let Request::StartDrag { serial, .. } = &request {
            let serial = smithay::utils::Serial::from(*serial);
            if state.scene.lock.is_locked() || !state.clients.is_press_for(serial, &client.id()) {
                // As smithay refuses a drag without its grab: nothing
                // happens, the source is not told.
                tracing::debug!(
                    ?serial,
                    "a drag without a press of its client, or while locked: refused"
                );
                return;
            }
        }
        <DataDeviceState as smithay::reexports::wayland_server::Dispatch<
            smithay::reexports::wayland_server::protocol::wl_data_device::WlDataDevice,
            smithay::wayland::selection::data_device::DataDeviceUserData,
            Limen,
        >>::request(state, client, resource, request, data, dh, data_init);
    }
}
delegate_primary_selection!(Limen);
delegate_data_control!(Limen);
delegate_ext_data_control!(Limen);
