//! `wp_security_context_v1`: a sandbox (Flatpak) opens a listening socket
//! for its app and attaches metadata (engine, app id, instance id); clients
//! connecting there are restricted.
//!
//! [`is_restricted`] is the one predicate for privileged globals: a global
//! that a sandboxed client must not see filters on it (`GlobalDispatch::can_view`,
//! or the filter closure smithay's constructors take). Restricted from them
//! today: data control (`zwlr_data_control_manager_v1`,
//! `ext_data_control_manager_v1`: reading every clipboard), the input method
//! and virtual keyboard (reading and typing into every window), and the
//! security-context manager itself (no nesting), and screen capture
//! (`ext_image_copy_capture_manager_v1`, both capture source managers,
//! `zwlr_screencopy_manager_v1`, `ext_foreign_toplevel_list_v1`). The window
//! manager's global is restricted to its own socket anyway.

use std::sync::Arc;

use calloop::{EventSource, Poll, PostAction, Readiness, Token, TokenFactory};
use smithay::{
    reexports::{
        wayland_protocols::wp::security_context::v1::server::{
            wp_security_context_manager_v1::{self, WpSecurityContextManagerV1},
            wp_security_context_v1::WpSecurityContextV1,
        },
        wayland_server::{
            Client, DataInit, Dispatch, DisplayHandle, Resource, delegate_dispatch,
            delegate_global_dispatch,
        },
    },
    wayland::security_context::{
        SecurityContext, SecurityContextGlobalData, SecurityContextHandler,
        SecurityContextListenerSource, SecurityContextState, SecurityContextUserData,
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
            .insert_source(Tolerant(source), move |stream, _, state| {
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

/// Whether `fd` is what `create_listener` must be given: a listening Unix
/// stream socket. smithay takes any fd and accepts on it when it is
/// readable; an eventfd, a pipe or a socket that does not listen fails the
/// `accept`, and smithay returns that error from its event source, which
/// ends limen's event loop.
fn is_listening_unix_socket(fd: &std::os::fd::OwnedFd) -> bool {
    use rustix::net::{AddressFamily, SocketType, sockopt};
    let is_socket = rustix::fs::fstat(fd).is_ok_and(|st| {
        rustix::fs::FileType::from_raw_mode(st.st_mode) == rustix::fs::FileType::Socket
    });
    is_socket
        && sockopt::socket_domain(fd).is_ok_and(|d| d == AddressFamily::UNIX)
        && sockopt::socket_type(fd).is_ok_and(|t| t == SocketType::STREAM)
        && sockopt::socket_acceptconn(fd).unwrap_or(false)
}

impl Dispatch<WpSecurityContextManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WpSecurityContextManagerV1,
        request: wp_security_context_manager_v1::Request,
        data: &(),
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let wp_security_context_manager_v1::Request::CreateListener { listen_fd, .. } = &request
            && !is_listening_unix_socket(listen_fd)
        {
            resource.post_error(
                wp_security_context_manager_v1::Error::InvalidListenFd,
                "listen_fd is not a listening Unix stream socket",
            );
            return;
        }
        <SecurityContextState as Dispatch<WpSecurityContextManagerV1, (), Self>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }
}

/// An event source whose error is logged and removes it, instead of ending
/// the event loop (calloop returns a source's error from `dispatch`). For
/// sources a client controls: a security context's listener can still fail
/// to accept (`EMFILE`) after its fd was checked.
struct Tolerant<S>(S);

impl<S> EventSource for Tolerant<S>
where
    S: EventSource,
    S::Error: std::fmt::Display,
{
    type Event = S::Event;
    type Metadata = S::Metadata;
    type Ret = S::Ret;
    type Error = std::convert::Infallible;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        Ok(self
            .0
            .process_events(readiness, token, callback)
            .unwrap_or_else(|err| {
                tracing::warn!("a security context's listener failed: {err}; it is closed");
                PostAction::Remove
            }))
    }

    fn register(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.0.register(poll, token_factory)
    }

    fn reregister(
        &mut self,
        poll: &mut Poll,
        token_factory: &mut TokenFactory,
    ) -> calloop::Result<()> {
        self.0.reregister(poll, token_factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.0.unregister(poll)
    }
}

// smithay's `delegate_security_context!`, with the manager above.
delegate_global_dispatch!(Limen: [WpSecurityContextManagerV1: SecurityContextGlobalData] => SecurityContextState);
delegate_dispatch!(Limen: [WpSecurityContextV1: SecurityContextUserData] => SecurityContextState);
