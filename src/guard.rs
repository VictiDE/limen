//! The last line of defence against a panic while handling one client's
//! requests: clients are dispatched one at a time, each inside
//! `catch_unwind`; a panic disconnects that client (with
//! `wl_display.implementation`) and the session goes on.
//!
//! It is not a substitute for handling what clients send: every panic it
//! catches is counted ([`Guard::caught`]) and logged as an error, and the
//! robustness tests fail on any. It exists because a panic can come from
//! code limen does not control before limen sees the request: wayland-rs
//! parses a null string for an argument that may not be null with an
//! `unwrap` in generated code, so one client sending one malformed message
//! would otherwise end the session.
//!
//! What it cannot cover:
//!
//! - panics outside the dispatch of a client's requests: rendering, timers,
//!   event sources, `after_dispatch` hooks;
//! - state left half-updated by the handler that panicked: a `Mutex` it
//!   held is poisoned (smithay's surface state, say), a `RefCell` borrow is
//!   released but what it guarded may be inconsistent. The client is
//!   disconnected right away, so its own objects go, but state shared with
//!   other clients (the scene, the seat, selections) may stay wrong, and a
//!   later use of a poisoned lock panics again (caught again if it happens
//!   while dispatching a client, else not);
//! - a panic in destructors that run when the offending client is cleaned
//!   up outside a client's dispatch;
//! - `panic = "abort"` builds, and aborts that are no panics (stack
//!   overflow, out of memory, signals such as SIGBUS).

use std::panic::{AssertUnwindSafe, catch_unwind};

use smithay::reexports::wayland_server::{
    Display,
    backend::{ClientId, InvalidId},
};

use crate::Limen;

/// What the guard caught.
#[derive(Debug, Default)]
pub struct Guard {
    /// Panics caught while dispatching a client's requests.
    pub caught: u64,
    /// The message of the last one.
    pub last: Option<String>,
}

/// Dispatches every client's pending requests, each client on its own,
/// disconnecting a client whose requests made the compositor panic.
pub(crate) fn dispatch_clients(display: &mut Display<Limen>, state: &mut Limen) {
    let handle = display.backend().handle();
    let mut clients = Vec::new();
    handle.with_all_clients(|id| clients.push(id));
    for id in clients {
        let backend = display.backend();
        let result = catch_unwind(AssertUnwindSafe(|| {
            backend.dispatch_single_client(state, id.clone())
        }));
        if let Err(panic) = result {
            let message = panic_message(panic.as_ref());
            tracing::error!(
                client = ?id,
                "a panic while handling a client's requests: {message}; the client is disconnected"
            );
            state.guard.caught += 1;
            state.guard.last = Some(message.clone());
            if let Err(err) = disconnect(&state.display_handle, id, &message) {
                tracing::error!("cannot disconnect the client: {err}");
            }
        }
    }
}

/// Ends `client` with `wl_display.implementation`.
fn disconnect(
    dh: &smithay::reexports::wayland_server::DisplayHandle,
    client: ClientId,
    message: &str,
) -> Result<(), InvalidId> {
    let handle = dh.backend_handle();
    // The client's wl_display: its object 1.
    let mut display = None;
    handle.with_all_objects_for(client, |id| {
        if id.protocol_id() == 1 {
            display = Some(id);
        }
    })?;
    let Some(display) = display else {
        return Err(InvalidId);
    };
    let text = format!("internal compositor error while handling a request: {message}");
    let text = std::ffi::CString::new(text.replace('\0', " ")).unwrap_or_default();
    // 3: wl_display.error.implementation.
    handle.post_error(display, 3, text);
    Ok(())
}

fn panic_message(panic: &(dyn std::any::Any + Send)) -> String {
    panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "(no message)".to_string())
}
