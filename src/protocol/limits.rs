//! What a client can make limen hold, and how limen survives running out
//! (a failed `accept` ended limen, and a locked session
//! started from a console then dropped to the user's shell).
//!
//! - **Nothing a client does is fatal.** The listening sockets (the main
//!   one, the window manager's, every security context's) never return an
//!   error to the event loop: an `accept` that fails (`EMFILE`, `ENFILE`,
//!   ...) disables that listener and a timer enables it again after
//!   [`LISTENER_BACKOFF`]; the connections wait in the kernel's backlog
//!   meanwhile. The display's dispatch logs its errors and goes on. A
//!   client that breaks the protocol is disconnected by wayland-server, as
//!   before.
//! - **More descriptors.** The soft `RLIMIT_NOFILE` is raised to the hard
//!   limit at start ([`raise_fd_limit`]); programs limen starts get the
//!   original soft limit back.
//! - **Connections per process.** At most [`CONNECTIONS_PER_PROCESS`] live
//!   connections from one process (by `SO_PEERCRED`), and
//!   [`CONNECTIONS`] in all; a connection over a limit is closed at once.
//!   Clients the launcher hands in (`protocol::launcher`) are not counted
//!   and never refused.
//! - **Descriptors per client.** A client holds a descriptor in limen for
//!   every `wl_shm_pool` (also after the pool object is destroyed, while a
//!   buffer of it lives); live shm pools and shm buffers together are
//!   capped at [`SHM_OBJECTS_PER_CLIENT`]; over the cap the client gets a
//!   protocol error and is disconnected. Live security contexts (two
//!   descriptors and a listening socket each; smithay does not say which
//!   client made one) are capped at [`SECURITY_CONTEXTS`] in all; one over
//!   the cap is not listened on (its sandbox gets no connection). Other objects (dmabuf planes,
//!   objects in general) are left to the general per-client limits.

use std::{
    cell::Cell,
    collections::HashMap,
    os::unix::net::UnixStream,
    rc::Rc,
    sync::atomic::{AtomicU32, Ordering},
    time::Duration,
};

use calloop::{
    EventSource, Poll, PostAction, Readiness, RegistrationToken, Token, TokenFactory,
    timer::{TimeoutAction, Timer},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, Resource,
    backend::ClientId,
    protocol::{
        wl_buffer::WlBuffer,
        wl_shm::{self, WlShm},
        wl_shm_pool::{self, WlShmPool},
    },
};
use smithay::wayland::shm::{ShmBufferUserData, ShmPoolUserData, ShmState};

use crate::{Limen, state::ClientState};

/// How long a listener whose `accept` failed waits before it tries again.
pub const LISTENER_BACKOFF: Duration = Duration::from_millis(250);
/// Live connections of one process (not counting the launcher's clients).
pub const CONNECTIONS_PER_PROCESS: usize = 32;
/// Live connections in all (not counting the launcher's clients).
pub const CONNECTIONS: usize = 1024;
/// Live shm pools and shm buffers of one client.
pub const SHM_OBJECTS_PER_CLIENT: u32 = 1024;
/// Live security contexts in all.
pub const SECURITY_CONTEXTS: usize = 256;

/// Per-client counters, in [`ClientState`].
#[derive(Debug, Default)]
pub struct ClientCounts {
    /// Live shm pools and buffers.
    pub shm_objects: AtomicU32,
}

/// Raises the soft `RLIMIT_NOFILE` to the hard limit; returns the original
/// soft limit (for programs limen starts).
pub fn raise_fd_limit() -> Option<libc::rlim_t> {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: getrlimit/setrlimit with a valid pointer to an owned struct.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) != 0 {
            return None;
        }
        let original = limit.rlim_cur;
        if limit.rlim_cur < limit.rlim_max {
            let raised = libc::rlimit {
                rlim_cur: limit.rlim_max,
                rlim_max: limit.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                tracing::debug!(
                    from = original,
                    to = limit.rlim_max,
                    "raised the descriptor limit"
                );
            }
        }
        Some(original)
    }
}

/// The soft descriptor limit limen started with, restored for its children.
pub(crate) static ORIGINAL_FD_LIMIT: std::sync::OnceLock<libc::rlim_t> = std::sync::OnceLock::new();

/// Restores the original soft descriptor limit; for `pre_exec` (only
/// getrlimit/setrlimit, which are async-signal-safe).
pub(crate) fn restore_fd_limit_in_child() {
    if let Some(&original) = ORIGINAL_FD_LIMIT.get() {
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: as above; async-signal-safe calls only.
        unsafe {
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 {
                limit.rlim_cur = original.min(limit.rlim_max);
                libc::setrlimit(libc::RLIMIT_NOFILE, &limit);
            }
        }
    }
}

/// An event source whose errors are not fatal: it is disabled instead, and
/// enabled again after [`LISTENER_BACKOFF`] (see [`Limen::watch_paused`]).
pub struct Resilient<S> {
    inner: S,
    what: &'static str,
    paused: Rc<Cell<bool>>,
    /// Counts the live sources of a kind (security contexts), if given.
    live: Option<Rc<Cell<usize>>>,
}

impl<S> Drop for Resilient<S> {
    fn drop(&mut self) {
        if let Some(live) = &self.live {
            live.set(live.get().saturating_sub(1));
        }
    }
}

impl<S> Resilient<S> {
    pub fn new(inner: S, what: &'static str) -> (Self, Rc<Cell<bool>>) {
        let paused = Rc::new(Cell::new(false));
        (
            Self {
                inner,
                what,
                paused: Rc::clone(&paused),
                live: None,
            },
            paused,
        )
    }

    /// The source and its pause flag.
    pub fn with_paused(self) -> (Self, Rc<Cell<bool>>) {
        let paused = Rc::clone(&self.paused);
        (self, paused)
    }

    /// Counts this source in `live` while it exists.
    pub fn counted(mut self, live: &Rc<Cell<usize>>) -> Self {
        live.set(live.get() + 1);
        self.live = Some(Rc::clone(live));
        self
    }
}

impl<S> EventSource for Resilient<S>
where
    S: EventSource,
    S::Error: std::fmt::Display,
{
    type Event = S::Event;
    type Metadata = S::Metadata;
    type Ret = S::Ret;
    type Error = S::Error;

    fn process_events<F>(
        &mut self,
        readiness: Readiness,
        token: Token,
        callback: F,
    ) -> Result<PostAction, Self::Error>
    where
        F: FnMut(Self::Event, &mut Self::Metadata) -> Self::Ret,
    {
        match self.inner.process_events(readiness, token, callback) {
            Ok(action) => Ok(action),
            Err(err) => {
                tracing::warn!("{}: {err}; paused for {LISTENER_BACKOFF:?}", self.what);
                self.paused.set(true);
                Ok(PostAction::Disable)
            }
        }
    }

    fn register(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.register(poll, factory)
    }

    fn reregister(&mut self, poll: &mut Poll, factory: &mut TokenFactory) -> calloop::Result<()> {
        self.inner.reregister(poll, factory)
    }

    fn unregister(&mut self, poll: &mut Poll) -> calloop::Result<()> {
        self.inner.unregister(poll)
    }
}

/// Paused listeners, enabled again by a timer.
#[derive(Debug, Default)]
pub struct Limits {
    paused: Vec<(RegistrationToken, Rc<Cell<bool>>)>,
    timer: Option<RegistrationToken>,
    /// Live connections by process (untrusted ones).
    by_process: HashMap<i32, Vec<ClientId>>,
    /// Live security contexts.
    pub security_contexts: Rc<Cell<usize>>,
}

impl Limen {
    /// Watches a [`Resilient`] source (or a listener that sets `paused`
    /// and disables itself): it is enabled again after a back-off.
    pub(crate) fn watch_paused(&mut self, token: RegistrationToken, paused: Rc<Cell<bool>>) {
        // Sources gone since (a security context closed) hold the only
        // other reference to their flag.
        self.limits.paused.retain(|(_, p)| Rc::strong_count(p) > 1);
        self.limits.paused.push((token, paused));
        if self.limits.timer.is_some() {
            return;
        }
        let timer = Timer::from_duration(LISTENER_BACKOFF);
        let inserted = self.loop_handle.insert_source(timer, |_, _, state| {
            state.limits.paused.retain(|(_, p)| Rc::strong_count(p) > 1);
            for (token, paused) in &state.limits.paused {
                if paused.replace(false)
                    && let Err(err) = state.loop_handle.enable(token)
                {
                    tracing::warn!("cannot enable a listener again: {err}");
                }
            }
            TimeoutAction::ToDuration(LISTENER_BACKOFF)
        });
        match inserted {
            Ok(token) => self.limits.timer = Some(token),
            Err(err) => tracing::error!("cannot insert the listener back-off timer: {err}"),
        }
    }

    /// Adds a connection accepted on a listening socket (the main one, a
    /// security context's), unless its process is over a limit; `data` is
    /// its client data.
    pub(crate) fn admit_client(&mut self, stream: UnixStream, data: ClientState) {
        let pid = rustix::net::sockopt::socket_peercred(&stream)
            .ok()
            .map(|c| c.pid.as_raw_nonzero().get());
        let dh = self.display_handle.clone();
        let live = |id: &ClientId| dh.backend_handle().get_client_data(id.clone()).is_ok();
        self.limits.by_process.retain(|_, clients| {
            clients.retain(live);
            !clients.is_empty()
        });
        let total: usize = self.limits.by_process.values().map(Vec::len).sum();
        let of_process = pid
            .and_then(|p| self.limits.by_process.get(&p))
            .map_or(0, Vec::len);
        if total >= CONNECTIONS || of_process >= CONNECTIONS_PER_PROCESS {
            tracing::warn!(
                ?pid,
                of_process,
                total,
                "a connection over the limits was refused"
            );
            return;
        }
        match self
            .display_handle
            .insert_client(stream, std::sync::Arc::new(data))
        {
            Ok(client) => {
                self.limits
                    .by_process
                    .entry(pid.unwrap_or(-1))
                    .or_default()
                    .push(client.id());
            }
            Err(err) => tracing::warn!("cannot add a client: {err}"),
        }
    }
}

fn counts(client: &Client) -> Option<&ClientCounts> {
    client.get_data::<ClientState>().map(|d| &d.counts)
}

fn counts_of(dh: &DisplayHandle, id: &ClientId) -> Option<std::sync::Arc<ClientState>> {
    dh.backend_handle()
        .get_client_data(id.clone())
        .ok()?
        .downcast_arc::<ClientState>()
        .ok()
}

/// Counts one more shm object of `client`; false (and a protocol error on
/// `resource`) over the cap.
fn take_shm_object(client: &Client, resource: &impl Resource) -> bool {
    let Some(counts) = counts(client) else {
        return true;
    };
    let n = counts.shm_objects.fetch_add(1, Ordering::Relaxed) + 1;
    if n > SHM_OBJECTS_PER_CLIENT {
        tracing::warn!(n, "a client over its shm limit: disconnected");
        resource.post_error(
            wl_shm::Error::InvalidFd,
            format!("more than {SHM_OBJECTS_PER_CLIENT} shm pools and buffers"),
        );
        return false;
    }
    true
}

fn give_back_shm_object(dh: &DisplayHandle, client: &ClientId) {
    if let Some(data) = counts_of(dh, client) {
        let objects = &data.counts.shm_objects;
        let mut n = objects.load(Ordering::Relaxed);
        while n > 0 {
            match objects.compare_exchange_weak(n, n - 1, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(now) => n = now,
            }
        }
    }
}

// wl_shm: smithay's, with the count of pools and buffers per client.
smithay::reexports::wayland_server::delegate_global_dispatch!(Limen: [WlShm: ()] => ShmState);

impl Dispatch<WlShm, ()> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlShm,
        request: wl_shm::Request,
        data: &(),
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let pool = matches!(request, wl_shm::Request::CreatePool { .. });
        <ShmState as Dispatch<WlShm, (), Limen>>::request(
            state, client, resource, request, data, dh, data_init,
        );
        // Counted after smithay made the object (it must be initialized);
        // over the cap the client is disconnected with it.
        if pool {
            take_shm_object(client, resource);
        }
    }
}

impl Dispatch<WlShmPool, ShmPoolUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlShmPool,
        request: wl_shm_pool::Request,
        data: &ShmPoolUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        let buffer = matches!(request, wl_shm_pool::Request::CreateBuffer { .. });
        <ShmState as Dispatch<WlShmPool, ShmPoolUserData, Limen>>::request(
            state, client, resource, request, data, dh, data_init,
        );
        if buffer {
            take_shm_object(client, resource);
        }
    }

    fn destroyed(state: &mut Self, client: ClientId, resource: &WlShmPool, data: &ShmPoolUserData) {
        give_back_shm_object(&state.display_handle, &client);
        <ShmState as Dispatch<WlShmPool, ShmPoolUserData, Limen>>::destroyed(
            state, client, resource, data,
        );
    }
}

impl Dispatch<WlBuffer, ShmBufferUserData> for Limen {
    fn request(
        state: &mut Self,
        client: &Client,
        resource: &WlBuffer,
        request: smithay::reexports::wayland_server::protocol::wl_buffer::Request,
        data: &ShmBufferUserData,
        dh: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        <ShmState as Dispatch<WlBuffer, ShmBufferUserData, Limen>>::request(
            state, client, resource, request, data, dh, data_init,
        );
    }

    fn destroyed(
        state: &mut Self,
        client: ClientId,
        resource: &WlBuffer,
        data: &ShmBufferUserData,
    ) {
        give_back_shm_object(&state.display_handle, &client);
        <ShmState as Dispatch<WlBuffer, ShmBufferUserData, Limen>>::destroyed(
            state, client, resource, data,
        );
    }
}
