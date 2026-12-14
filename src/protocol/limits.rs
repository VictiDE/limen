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
//!   the cap is not listened on (its sandbox gets no connection). Live
//!   dmabuf buffers are capped at [`MAX_DMABUFS`] per client (beyond,
//!   the import `failed`s).
//! - **Objects.** Every [`OBJECT_COUNT_EVERY`] requests of a client its
//!   objects (of any kind) are counted; beyond [`MAX_OBJECTS`] it is
//!   disconnected. Commits queued behind buffers that are not ready are
//!   capped at [`MAX_HELD_COMMITS`] per client.
//! - **What a client can pile up** (the robustness tests' findings): the
//!   `MAX_*` limits below, counted per client where needed
//!   ([`ClientCounts`]). A client that goes beyond one where the protocol
//!   has no error of its own is disconnected with `wl_display.no_memory`
//!   ([`exceeded`]); where a protocol has a way to refuse (a capture
//!   session can be stopped, an icon image ignored), that is used instead.
//!   `docs/limits.md` lists them all.

use std::{
    cell::Cell,
    collections::HashMap,
    os::unix::net::UnixStream,
    rc::Rc,
    sync::{
        Mutex,
        atomic::{AtomicU32, AtomicUsize, Ordering},
    },
    time::Duration,
};

use calloop::{
    EventSource, Poll, PostAction, Readiness, RegistrationToken, Token, TokenFactory,
    timer::{TimeoutAction, Timer},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, Resource,
    backend::{ClientId, protocol::ProtocolError},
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
    /// Live surfaces.
    pub surfaces: AtomicUsize,
    /// Rectangles per live region, by the region's protocol id.
    pub region_rects: Mutex<HashMap<u32, usize>>,
    /// Live dmabuf `wl_buffer`s.
    pub dmabufs: AtomicUsize,
    /// Commits queued behind a buffer that is not ready yet (an acquire
    /// point or fences not signalled), over all its surfaces.
    pub held_commits: AtomicUsize,
    /// Requests handled since its objects were last counted.
    pub requests_since_count: AtomicUsize,
}

/// `wl_surface`s per client.
pub const MAX_SURFACES: usize = 4096;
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
/// Live dmabuf `wl_buffer`s per client (each holds the client's dmabuf fds
/// and a `VkImage` with its imported memory; drivers bound the number of
/// memory objects of a device, 4096 on some).
pub const MAX_DMABUFS: usize = 256;
/// Commits of one client queued behind buffers that are not ready (an
/// explicit-sync acquire point or a dmabuf's fences not signalled yet):
/// smithay keeps every later commit of such a surface, with its state and
/// buffer, until the wait ends.
pub const MAX_HELD_COMMITS: usize = 128;
/// Objects per client (every protocol object wayland-rs keeps for it,
/// whatever its kind).
pub const MAX_OBJECTS: usize = 65536;
/// How many requests of a client are handled between two counts of its
/// objects ([`MAX_OBJECTS`]; a count walks them all).
pub const OBJECT_COUNT_EVERY: usize = 4096;

/// The counts of `client`, if it is one limen accepted.
pub fn of(client: &Client) -> Option<&ClientCounts> {
    client.get_data::<ClientState>().map(|data| &data.counts)
}

/// Runs `f` on the counts of the client `id` (also while it is being
/// cleaned up).
pub fn with_id(dh: &DisplayHandle, id: ClientId, f: impl FnOnce(&ClientCounts)) {
    if let Ok(data) = dh.backend_handle().get_client_data(id)
        && let Ok(data) = data.downcast_arc::<ClientState>()
    {
        f(&data.counts);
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

/// After `requests` more requests of client `id` were handled: every
/// [`OBJECT_COUNT_EVERY`] requests its objects are counted, and a client
/// with more than [`MAX_OBJECTS`] is disconnected with
/// `wl_display.no_memory`.
pub fn count_objects(dh: &DisplayHandle, id: ClientId, requests: usize) {
    let mut due = false;
    with_id(dh, id.clone(), |counts| {
        let before = counts
            .requests_since_count
            .fetch_add(requests, Ordering::Relaxed);
        if before + requests >= OBJECT_COUNT_EVERY {
            counts.requests_since_count.store(0, Ordering::Relaxed);
            due = true;
        }
    });
    if !due {
        return;
    }
    let mut objects = 0usize;
    let _ = dh
        .backend_handle()
        .with_all_objects_for(id.clone(), |_| objects += 1);
    if objects > MAX_OBJECTS {
        tracing::warn!(client = ?id, objects, "a client went beyond limen's limits: objects");
        display_error(
            dh,
            id,
            2,
            &format!("limen's limit: more than {MAX_OBJECTS} objects"),
        );
    }
}

/// What one client holds in objects (`state`'s `clients` on the debug
/// socket, tests, the soak tool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientObjects {
    pub client: ClientId,
    /// From the socket's credentials (`SO_PEERCRED`).
    pub pid: Option<i32>,
    /// Every live object of the client, of any interface.
    pub objects: usize,
    /// The interfaces with the most objects, most first (then by name),
    /// at most [`TOP_INTERFACES`].
    pub interfaces: Vec<(&'static str, usize)>,
}

/// How many interfaces [`client_objects`] lists per client.
pub const TOP_INTERFACES: usize = 10;

/// The live objects of every client, counted now (a walk over all of
/// them: on request only, not per frame).
pub fn client_objects(dh: &DisplayHandle) -> Vec<ClientObjects> {
    let handle = dh.backend_handle();
    let mut clients = Vec::new();
    handle.with_all_clients(|id| clients.push(id));
    clients
        .into_iter()
        .map(|client| {
            let mut by_interface: HashMap<&'static str, usize> = HashMap::new();
            let mut objects = 0;
            let _ = handle.with_all_objects_for(client.clone(), |id| {
                objects += 1;
                *by_interface.entry(id.interface().name).or_default() += 1;
            });
            let mut interfaces: Vec<(&'static str, usize)> = by_interface.into_iter().collect();
            interfaces.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            interfaces.truncate(TOP_INTERFACES);
            let pid = handle
                .get_client_credentials(client.clone())
                .ok()
                .map(|c| c.pid);
            ClientObjects {
                client,
                pid,
                objects,
                interfaces,
            }
        })
        .collect()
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
    /// The back-off timer: armed only while a listener is paused (it
    /// re-armed itself every 250 ms for the life of limen before, four
    /// wake-ups a second on an idle desktop).
    timer: Option<RegistrationToken>,
    /// Live connections by process (untrusted ones).
    by_process: HashMap<i32, Vec<ClientId>>,
    /// Live security contexts.
    pub security_contexts: Rc<Cell<usize>>,
    /// The client of each live dmabuf `wl_buffer` ([`MAX_DMABUFS`]).
    pub dmabuf_owners: HashMap<smithay::reexports::wayland_server::backend::ObjectId, ClientId>,
}

impl Limen {
    /// Watches a [`Resilient`] source (or a listener that sets `paused`
    /// and disables itself): once it pauses, it is enabled again after a
    /// back-off ([`Self::listeners_after_dispatch`] arms the timer).
    pub(crate) fn watch_paused(&mut self, token: RegistrationToken, paused: Rc<Cell<bool>>) {
        // Sources gone since (a security context closed) hold the only
        // other reference to their flag.
        self.limits.paused.retain(|(_, p)| Rc::strong_count(p) > 1);
        self.limits.paused.push((token, paused));
        self.listeners_after_dispatch();
    }

    /// After each turn of the loop: a listener that paused in it gets the
    /// back-off timer, which enables every paused listener again once and
    /// goes. Nothing is armed while none is paused, so an idle limen is not
    /// woken for it.
    pub(crate) fn listeners_after_dispatch(&mut self) {
        if self.limits.timer.is_some() || !self.limits.paused.iter().any(|(_, p)| p.get()) {
            return;
        }
        let timer = Timer::from_duration(LISTENER_BACKOFF);
        let inserted = self.loop_handle.insert_source(timer, |_, _, state| {
            crate::wakes::woke("listener-backoff");
            state.limits.timer = None;
            state.limits.paused.retain(|(_, p)| Rc::strong_count(p) > 1);
            for (token, paused) in &state.limits.paused {
                if paused.replace(false)
                    && let Err(err) = state.loop_handle.enable(token)
                {
                    tracing::warn!("cannot enable a listener again: {err}");
                }
            }
            // One that fails again pauses again, and the next turn arms
            // a new timer.
            TimeoutAction::Drop
        });
        match inserted {
            Ok(token) => self.limits.timer = Some(token),
            Err(err) => tracing::error!("cannot insert the listener back-off timer: {err}"),
        }
    }

    /// Whether the listener back-off timer is armed (tests).
    pub fn listener_backoff_armed(&self) -> bool {
        self.limits.timer.is_some()
    }

    /// Adds a connection accepted on a listening socket (the main one, a
    /// security context's), unless its process is over a limit; `data` is
    /// its client data.
    pub(crate) fn admit_client(&mut self, stream: UnixStream, mut data: ClientState) {
        // What a test withholds from clients from now on
        // (`protocol::security::WITHHOLDABLE`).
        data.withheld = std::sync::Arc::clone(&self.withheld_globals);
        data.material_shaders = Some(self.material_shaders_allowed());
        // What program it is, now that the process that connected is
        // certainly the one the socket names (`input::program`).
        data.program = if data.security_context.is_some() {
            crate::input::program::Program::Other
        } else if let Some(program) = self.test_program {
            program
        } else {
            crate::input::program::of_stream(&stream)
        };
        // The portal's process, by the pidfd the launcher handed in.
        data.portal = data.security_context.is_none() && self.portal_connection(&stream);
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
        // smithay posts the error for a size of zero or less, then goes
        // on and unwraps it as a `NonZeroUsize` (a panic).
        if let wl_shm_pool::Request::Resize { size } = request
            && size <= 0
        {
            resource.post_error(wl_shm::Error::InvalidFd, "invalid wl_shm_pool size");
            return;
        }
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
