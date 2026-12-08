//! wl_output (with xdg-output) and wp_presentation, and how output globals
//! go away.
//!
//! # Global names are not reused
//!
//! wayland-backend's registry gives a new global the lowest free name, so an
//! output plugged in right after another was unplugged got the unplugged
//! one's name, in the same burst of registry events. libwayland never
//! reuses a name, and clients are entitled to assume a name is not reused
//! soon: victi-lock matched outputs by registry name and took the new
//! output for the gone one (found in a soak run). An output's global is
//! therefore retired in two steps ([`retire_global`]):
//!
//! - disabled at once: clients get `global_remove`, and a bind that crossed
//!   it on the wire still succeeds (the race the registry's documentation
//!   warns of), with an output object that is simply never on screen;
//! - removed [`REMOVE_AFTER`] later, and its name taken over at once by a
//!   tombstone ([`Tombstone`]): a global that no client sees or can bind,
//!   which keeps the name used for good.
//!
//! The registry hands out the lowest free name, and every global limen
//! removes goes this way, so the freed name is the only free one when the
//! tombstone is made and the tombstone gets it. What stays per removed
//! global is one registry entry with no data (a few dozen bytes).

use std::time::Duration;

use calloop::{
    LoopHandle,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    delegate_output, delegate_presentation,
    reexports::wayland_server::{
        Client, DataInit, DisplayHandle, GlobalDispatch, New, backend::GlobalId,
        protocol::wl_callback::WlCallback,
    },
    wayland::output::OutputHandler,
};

use crate::Limen;

impl OutputHandler for Limen {}

delegate_output!(Limen);
delegate_presentation!(Limen);

/// How long a disabled global stays bindable before it is removed.
pub const REMOVE_AFTER: Duration = Duration::from_secs(5);

/// Disables `global` now and removes it [`REMOVE_AFTER`] later, keeping its
/// name from ever going to another global (see the module documentation).
pub(crate) fn retire_global(
    display: &DisplayHandle,
    handle: &LoopHandle<'static, Limen>,
    global: GlobalId,
) {
    display.disable_global::<Limen>(global.clone());
    let later = global.clone();
    let dh = display.clone();
    let timer = handle.insert_source(Timer::from_duration(REMOVE_AFTER), move |_, _, _| {
        crate::wakes::woke("output-global-removal");
        remove_keeping_name(&dh, later.clone());
        TimeoutAction::Drop
    });
    if let Err(err) = timer {
        tracing::warn!("cannot delay the removal of a global: {err}");
        remove_keeping_name(display, global);
    }
}

/// Removes `global` and puts a [`Tombstone`] on its name.
fn remove_keeping_name(display: &DisplayHandle, global: GlobalId) {
    display.remove_global::<Limen>(global);
    display.create_global::<Limen, WlCallback, Tombstone>(1, Tombstone);
}

/// The global that holds a removed global's name: never shown to a client,
/// so never bound. Its interface does not matter; `wl_callback` is one no
/// client would look for in the registry.
#[derive(Debug)]
pub struct Tombstone;

impl GlobalDispatch<WlCallback, Tombstone> for Limen {
    fn bind(
        _state: &mut Self,
        _handle: &DisplayHandle,
        _client: &Client,
        resource: New<WlCallback>,
        _global_data: &Tombstone,
        data_init: &mut DataInit<'_, Self>,
    ) {
        // Unreachable: `can_view` hides it from everyone, and the registry
        // checks that before binding.
        data_init.post_error(resource, 0u32, "this global was removed");
    }

    fn can_view(_client: Client, _global_data: &Tombstone) -> bool {
        false
    }
}
