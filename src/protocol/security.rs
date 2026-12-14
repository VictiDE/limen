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
//! `zwlr_screencopy_manager_v1`, `ext_foreign_toplevel_list_v1`), output
//! management (`zwlr_output_manager_v1`) and gamma control
//! (`zwlr_gamma_control_manager_v1`: a ramp can black out the screen) and
//! output power (`zwlr_output_power_manager_v1`: the monitors off), and
//! what says what every window and workspace is and acts on them or tells
//! where the pointer is anywhere: `zwlr_foreign_toplevel_manager_v1`
//! (taskbars), `ext_workspace_manager_v1` (bars' workspaces),
//! `limen_pointer_position_manager_v1` and the screen's colours
//! (`limen_screen_colour_manager_v1`). The window manager's global is
//! restricted to its own socket anyway. And one
//! request rather than a global: `limen_material_manager_v1.create_shader`
//! (a client's shader run in the compositor's frames) answers `failed` to
//! a sandboxed client (`protocol::materials`).

use std::sync::Arc;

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
    SecurityContextState::new::<Limen, _>(dh, |client| {
        may_see(client, "wp_security_context_manager_v1")
    })
}

/// The globals a test may withhold from the clients that connect from
/// then on (the debug socket's `test-withhold-global`, only with
/// `LIMEN_TEST_HOOKS=1`; victi-settings tests "no output management" with
/// it): the ones whose visibility limen decides per client, and
/// `limen_material_shader_v1`, which is not a global: `create_shader` is
/// refused as for a sandboxed client (`protocol::materials`).
pub const WITHHOLDABLE: [&str; 20] = [
    "zwlr_output_manager_v1",
    "zwlr_gamma_control_manager_v1",
    "zwlr_output_power_manager_v1",
    "zwlr_layer_shell_v1",
    "ext_session_lock_manager_v1",
    "zwlr_data_control_manager_v1",
    "ext_data_control_manager_v1",
    "zwp_input_method_manager_v2",
    "zwp_virtual_keyboard_manager_v1",
    "wp_security_context_manager_v1",
    "ext_image_copy_capture_manager_v1",
    "ext_output_image_capture_source_manager_v1",
    "ext_foreign_toplevel_image_capture_source_manager_v1",
    "zwlr_screencopy_manager_v1",
    "ext_foreign_toplevel_list_v1",
    "zwlr_foreign_toplevel_manager_v1",
    "ext_workspace_manager_v1",
    "limen_pointer_position_manager_v1",
    "limen_screen_colour_manager_v1",
    "limen_material_shader_v1",
];

/// Whether `interface` was withheld from `client` by a test (see
/// [`WITHHOLDABLE`]).
pub fn withheld(client: &Client, interface: &str) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|data| data.withheld.iter().any(|w| w == interface))
}

/// The privileged globals a look's part's clients, and a plugin's, never see
/// (`input::program::Program::is_withheld`; a shell look's processes see
/// them as any program does): those that type for the person (an
/// input method, a virtual keyboard) or read and set the clipboard
/// whenever they like. A look's scenes draw and take what the person types
/// into their own surfaces; scaena binds none of these, so only a scene
/// that broke out of its sandbox, or a program a look or a plugin started,
/// would ask.
pub const LOOK_WITHHELD: [&str; 4] = [
    "zwp_input_method_manager_v2",
    "zwp_virtual_keyboard_manager_v1",
    "zwlr_data_control_manager_v1",
    "ext_data_control_manager_v1",
];

/// Whether `client` is a look's part's or a plugin's
/// (`input::program::Program::is_withheld`): read when it connected.
pub fn is_withheld(client: &Client) -> bool {
    client
        .get_data::<ClientState>()
        .is_some_and(|data| data.program.is_withheld())
}

/// Whether `client` may see the privileged global `interface`: not when
/// it is sandboxed (`is_restricted`), nor when a test withheld it, nor one
/// of [`LOOK_WITHHELD`] when it is a look's or a plugin's.
pub fn may_see(client: &Client, interface: &str) -> bool {
    !is_restricted(client)
        && !withheld(client, interface)
        && !(is_withheld(client) && LOOK_WITHHELD.contains(&interface))
}

impl SecurityContextHandler for Limen {
    fn context_created(&mut self, source: SecurityContextListenerSource, context: SecurityContext) {
        tracing::info!(
            engine = context.sandbox_engine.as_deref().unwrap_or("?"),
            app_id = context.app_id.as_deref().unwrap_or("?"),
            "security context created"
        );
        if self.limits.security_contexts.get() >= crate::protocol::limits::SECURITY_CONTEXTS {
            // Dropping the source closes its descriptors: the sandbox's
            // clients get no connection (descriptors are limen's to
            // keep).
            tracing::warn!("too many security contexts: this one is not listened on");
            return;
        }
        // smithay's listener returns accept errors to the event loop, which
        // would end limen: wrapped, an error pauses it instead.
        let (source, paused) =
            crate::protocol::limits::Resilient::new(source, "a security context")
                .0
                .counted(&self.limits.security_contexts)
                .with_paused();
        let inserted = self
            .loop_handle
            .insert_source(source, move |stream, _, state| {
                crate::wakes::woke("security-accept");
                let data = ClientState {
                    security_context: Some(context.clone()),
                    gone: Some(Arc::clone(&state.clients.selection.client_gone)),
                    ..ClientState::default()
                };
                state.admit_client(stream, data);
            });
        match inserted {
            Ok(token) => self.watch_paused(token, paused),
            Err(err) => tracing::warn!("cannot listen for a security context: {err}"),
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

// smithay's `delegate_security_context!`, with the manager above.
delegate_global_dispatch!(Limen: [WpSecurityContextManagerV1: SecurityContextGlobalData] => SecurityContextState);
delegate_dispatch!(Limen: [WpSecurityContextV1: SecurityContextUserData] => SecurityContextState);
