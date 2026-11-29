//! Per-client limits on what a client can make the compositor hold
//! (`docs/limits.md`). A client that goes beyond one where the protocol has
//! no error of its own is disconnected with `wl_display.no_memory`, the
//! error the core protocol has for "the compositor will not hold more";
//! where a protocol has a way to refuse (a capture session can be stopped,
//! an icon image ignored), that is used instead.
//!
//! The counts live in the client's data ([`ClientLimits`] in
//! `state::ClientState`), so they go with the client.

use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use smithay::reexports::wayland_server::{
    Client, DisplayHandle,
    backend::{ClientId, protocol::ProtocolError},
};

use crate::state::ClientState;

/// `wl_surface`s per client.
pub const MAX_SURFACES: usize = 4096;
/// `wl_shm_pool`s per client (each holds an fd and a mapping).
pub const MAX_SHM_POOLS: usize = 1024;
/// shm `wl_buffer`s per client (each holds its pool's fd and mapping).
pub const MAX_SHM_BUFFERS: usize = 8192;
/// Rectangles added to or subtracted from one `wl_region`.
pub const MAX_REGION_RECTS: usize = 4096;
/// Frame callbacks of one surface not yet committed.
pub const MAX_PENDING_FRAME_CALLBACKS: usize = 256;
/// Damage rectangles of one surface not yet committed; beyond this the
/// whole buffer counts as damaged.
pub const MAX_PENDING_DAMAGE: usize = 256;
/// Idle inhibitors per client.
pub const MAX_IDLE_INHIBITORS: usize = 256;
/// Activation tokens per client not used yet (older ones are forgotten
/// after `activation::TOKEN_LIFETIME` anyway).
pub const MAX_ACTIVATION_TOKENS: usize = 64;
/// Screen capture sessions per client (output, window and cursor sessions
/// of both protocols); each may hold a working image on the GPU.
pub const MAX_CAPTURE_SESSIONS: usize = 64;
/// Configures a toplevel may leave unacked before its state requests
/// (maximize, fullscreen and their opposites) get no new one.
pub const MAX_PENDING_CONFIGURES: usize = 64;
/// Events from clients and input queued for the window manager while it
/// has an update open; further ones are dropped.
pub const MAX_WM_EVENTS: usize = 4096;
/// The largest side of a toplevel icon image that is copied; larger ones
/// are ignored.
pub const MAX_ICON_SIZE: i32 = 1024;
/// Images per toplevel icon; further ones are ignored.
pub const MAX_ICON_IMAGES: usize = 16;

/// What one client holds, counted where limits apply.
#[derive(Debug, Default)]
pub struct ClientLimits {
    pub surfaces: AtomicUsize,
    pub shm_pools: AtomicUsize,
    pub shm_buffers: AtomicUsize,
    /// Rectangles per live region, by the region's protocol id.
    pub region_rects: Mutex<HashMap<u32, usize>>,
}

/// The counts of `client`, if it is one limen accepted.
pub fn of(client: &Client) -> Option<&ClientLimits> {
    client.get_data::<ClientState>().map(|data| &data.limits)
}

/// Runs `f` on the counts of the client `id` (also while it is being
/// cleaned up).
pub fn with_id(dh: &DisplayHandle, id: ClientId, f: impl FnOnce(&ClientLimits)) {
    if let Ok(data) = dh.backend_handle().get_client_data(id)
        && let Ok(data) = data.downcast_arc::<ClientState>()
    {
        f(&data.limits);
    }
}

/// Counts one more of something in `counter`; `false` (and the client
/// disconnected) if that is more than `max`.
pub fn take(
    dh: &DisplayHandle,
    client: &Client,
    counter: &AtomicUsize,
    max: usize,
    what: &str,
) -> bool {
    if counter.fetch_add(1, Ordering::Relaxed) < max {
        return true;
    }
    exceeded(dh, client, &format!("more than {max} {what}"));
    false
}

/// Counts one less.
pub fn give_back(counter: &AtomicUsize) {
    let _ = counter.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
}

/// Disconnects `client` with `wl_display.no_memory`.
pub fn exceeded(dh: &DisplayHandle, client: &Client, what: &str) {
    tracing::warn!(client = ?client.id(), "a client went beyond limen's limits: {what}");
    // 2: wl_display.error.no_memory.
    display_error(dh, client.id(), 2, &format!("limen's limit: {what}"));
}

/// Sends `client` a `wl_display.error` (which ends it). `Client::kill`
/// closes the connection without one.
pub fn display_error(dh: &DisplayHandle, client: ClientId, code: u32, message: &str) {
    let handle = dh.backend_handle();
    // The client's wl_display: its object 1.
    let mut display = None;
    let _ = handle.with_all_objects_for(client.clone(), |id| {
        if id.protocol_id() == 1 {
            display = Some(id);
        }
    });
    let text = std::ffi::CString::new(message.replace('\0', " ")).unwrap_or_default();
    match display {
        Some(display) => handle.post_error(display, code, text),
        None => handle.kill_client(
            client,
            smithay::reexports::wayland_server::backend::DisconnectReason::ProtocolError(
                ProtocolError {
                    code,
                    object_id: 1,
                    object_interface: "wl_display".into(),
                    message: message.into(),
                },
            ),
        ),
    }
}
