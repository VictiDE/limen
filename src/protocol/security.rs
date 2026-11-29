//! `wp_security_context_v1`: a sandbox (Flatpak) opens a listening socket
//! for its app and attaches metadata (engine, app id, instance id); clients
//! connecting there are restricted.
//!
//! [`is_restricted`] is the one predicate for privileged globals: a global
//! that a sandboxed client must not see filters on it (`GlobalDispatch::can_view`,
//! or the filter closure smithay's constructors take). Restricted from them
//! today: the session lock manager (`protocol::lock::may_lock`),
//! layer-shell (covering everything, exclusive keyboard), data control (`zwlr_data_control_manager_v1`,
//! `ext_data_control_manager_v1`: reading every clipboard), the input method
//! and virtual keyboard (reading and typing into every window), and the
//! security-context manager itself (no nesting), and screen capture
//! (`ext_image_copy_capture_manager_v1`, both capture source managers,
//! `zwlr_screencopy_manager_v1`, `ext_foreign_toplevel_list_v1`). The window
//! manager's global is restricted to its own socket anyway.

use std::sync::Arc;

use smithay::{
    delegate_security_context,
    reexports::wayland_server::{Client, DisplayHandle},
    wayland::security_context::{
        SecurityContext, SecurityContextHandler, SecurityContextListenerSource,
        SecurityContextState,
    },
};

use crate::{Limen, state::ClientState};

/// Whether `client` connected through a security context: it must not see
/// privileged globals.
pub fn is_restricted(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_none_or(|data| data.security_context.is_some())
}

/// The security context a client connected through, if any.
pub fn security_context(client: &Client) -> Option<SecurityContext> {
    client
        .get_data::<ClientState>()
        .and_then(|data| data.security_context.clone())
}

pub fn new_global(dh: &DisplayHandle) -> SecurityContextState {
    SecurityContextState::new::<Limen, _>(dh, |client| !is_restricted(client))
}

impl SecurityContextHandler for Limen {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        tracing::info!(
            engine = context.sandbox_engine.as_deref().unwrap_or("?"),
            app_id = context.app_id.as_deref().unwrap_or("?"),
            "security context created"
        );
        let inserted = self
            .loop_handle
            .insert_source(source, move |stream, _, state| {
                let data = ClientState {
                    security_context: Some(context.clone()),
                    gone: Some(Arc::clone(&state.clients.selection.client_gone)),
                    ..ClientState::default()
                };
                if let Err(err) = state.display_handle.insert_client(stream, Arc::new(data)) {
                    tracing::warn!("cannot add a sandboxed client: {err}");
                }
            });
        if let Err(err) = inserted {
            tracing::warn!("cannot listen for a security context: {err}");
        }
    }
}

delegate_security_context!(Limen);
