//! A lock client inside the test: `ext-session-lock-v1` from the client
//! side, driven from the test thread like `materials/protocol.rs`'s client.
//! It draws its lock surfaces with solid wl_shm colours (optionally with a
//! glass region), records what its seat hears, and can die without
//! unlocking (its socket is shut).

use std::{
    io::Write,
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use limen_protocols::materials::client::{
    limen_material_manager_v1::LimenMaterialManagerV1,
    limen_material_region_v1::LimenMaterialRegionV1,
    limen_surface_materials_v1::LimenSurfaceMaterialsV1,
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_output::WlOutput,
        wl_pointer::{self, WlPointer},
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::ext::{
    idle_notify::v1::client::{
        ext_idle_notification_v1::{self, ExtIdleNotificationV1},
        ext_idle_notifier_v1::ExtIdleNotifierV1,
    },
    session_lock::v1::client::{
        ext_session_lock_manager_v1::ExtSessionLockManagerV1,
        ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
        ext_session_lock_v1::{self, ExtSessionLockV1},
    },
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};

use crate::harness::{Compositor, TIMEOUT};

/// One lock surface and what the compositor asked of it.
pub struct LockSurface {
    /// The registry name of its output.
    pub output: u32,
    pub surface: WlSurface,
    pub lock_surface: ExtSessionLockSurfaceV1,
    /// The last configure: serial, width, height.
    pub configure: Option<(u32, u32, u32)>,
    /// The size its last buffer had.
    pub drawn: Option<(u32, u32)>,
    /// The serial last acked (a serial is acked once).
    pub acked: Option<u32>,
}

#[derive(Default)]
pub struct State {
    pub globals: Vec<(u32, String, u32)>,
    pub outputs: Vec<(u32, WlOutput)>,
    /// Registry names of outputs that went away.
    pub removed: Vec<u32>,
    pub synced: bool,
    pub locked: bool,
    pub finished: bool,
    pub surfaces: Vec<LockSurface>,
    /// What the seat heard, as text: `enter`, `leave`, `key CODE pressed`, ...
    pub keyboard: Vec<String>,
    pub pointer: Vec<String>,
    pub idle: Vec<String>,
}

pub struct LockClient {
    pub conn: Connection,
    socket: UnixStream,
    queue: EventQueue<State>,
    pub qh: QueueHandle<State>,
    pub registry: WlRegistry,
    pub state: State,
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    manager: Option<ExtSessionLockManagerV1>,
    pub lock: Option<ExtSessionLockV1>,
    seat: Option<WlSeat>,
    _keyboard: Option<WlKeyboard>,
    _pointer: Option<WlPointer>,
    _idle: Option<ExtIdleNotificationV1>,
    /// A glass region on every lock surface.
    glass: Option<LimenMaterialManagerV1>,
    /// Buffers kept alive until the compositor lets go of them.
    buffers: Vec<WlBuffer>,
}

impl LockClient {
    /// Connects as the lock program: handed in by the launcher when the
    /// compositor has a launcher channel (the trusted path), else on the
    /// main socket.
    pub fn connect(compositor: &mut Compositor) -> Self {
        if compositor.launched() {
            let socket = compositor.launch(limen::protocol::launcher::ROLE_LOCK);
            return Self::from_socket(compositor, socket);
        }
        let path = compositor.socket_path();
        Self::connect_to(compositor, &path)
    }

    /// Connects to another compositor's socket (a nested limen) while
    /// `compositor` (its host) is pumped.
    pub fn connect_to(compositor: &mut Compositor, path: &std::path::Path) -> Self {
        let socket = UnixStream::connect(path).expect("connecting");
        Self::from_socket(compositor, socket)
    }

    pub fn from_socket(compositor: &mut Compositor, socket: UnixStream) -> Self {
        let conn = Connection::from_socket(socket.try_clone().unwrap()).expect("wrapping");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut client = Self {
            conn,
            socket,
            queue,
            qh,
            registry,
            state: State::default(),
            compositor: None,
            shm: None,
            manager: None,
            lock: None,
            seat: None,
            _keyboard: None,
            _pointer: None,
            _idle: None,
            glass: None,
            buffers: Vec::new(),
        };
        client.roundtrip(compositor).expect("the first roundtrip");
        client.compositor = Some(client.bind(6));
        client.shm = Some(client.bind(1));
        client.manager = Some(client.bind(1));
        let seat: WlSeat = client.bind(7);
        client._keyboard = Some(seat.get_keyboard(&client.qh, ()));
        client._pointer = Some(seat.get_pointer(&client.qh, ()));
        client.seat = Some(seat);
        client.roundtrip(compositor).expect("binding");
        client
    }

    /// Sends everything, lets the compositor handle it, and reads its
    /// answers. Fails with the connection's error (a protocol error).
    pub fn roundtrip(&mut self, compositor: &mut Compositor) -> Result<(), String> {
        self.state.synced = false;
        self.conn.display().sync(&self.qh, ());
        let deadline = Instant::now() + TIMEOUT;
        while !self.state.synced {
            assert!(Instant::now() < deadline, "the compositor never answered");
            self.pump(compositor)?;
        }
        Ok(())
    }

    /// One turn: flush, the compositor's loop, read.
    pub fn pump(&mut self, compositor: &mut Compositor) -> Result<(), String> {
        if let Err(err) = self.conn.flush() {
            return Err(format!("flush: {err}"));
        }
        compositor.dispatch(Duration::from_millis(5));
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| format!("dispatch: {e}"))?;
        Ok(())
    }

    /// Pumps until `done` holds.
    pub fn run_until(
        &mut self,
        compositor: &mut Compositor,
        what: &str,
        mut done: impl FnMut(&State, &mut Compositor) -> bool,
    ) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(&self.state, compositor) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            self.pump(compositor).expect("the lock client's connection");
        }
    }

    pub fn bind<I: Proxy + 'static>(&self, version: u32) -> I
    where
        State: Dispatch<I, ()>,
    {
        let interface = I::interface().name;
        let (name, _, advertised) = self
            .state
            .globals
            .iter()
            .find(|(n, i, _)| i == interface && !self.state.removed.contains(n))
            .unwrap_or_else(|| panic!("no global {interface}"));
        self.registry
            .bind(*name, version.min(*advertised), &self.qh, ())
    }

    /// Every lock surface gets a glass region over all of it from now on.
    pub fn with_glass(&mut self) {
        self.glass = Some(self.bind(1));
    }

    /// `ext_session_lock_manager_v1.lock`.
    pub fn lock(&mut self) {
        let lock = self.manager.as_ref().unwrap().lock(&self.qh, ());
        self.lock = Some(lock);
    }

    /// A lock surface for every output that has none.
    pub fn make_surfaces(&mut self) {
        let lock = self.lock.clone().expect("no lock");
        let compositor = self.compositor.clone().unwrap();
        for (name, output) in self.state.outputs.clone() {
            if self.state.surfaces.iter().any(|s| s.output == name) {
                continue;
            }
            let surface = compositor.create_surface(&self.qh, ());
            let lock_surface = lock.get_lock_surface(&surface, &output, &self.qh, name);
            self.state.surfaces.push(LockSurface {
                output: name,
                surface,
                lock_surface,
                configure: None,
                drawn: None,
                acked: None,
            });
        }
    }

    /// Acks the last configure of every lock surface and draws it in `argb`
    /// (straight alpha) at the configured size.
    pub fn draw(&mut self, argb: u32) {
        let count = self.state.surfaces.len();
        for i in 0..count {
            let Some((serial, w, h)) = self.state.surfaces[i].configure else {
                continue;
            };
            let surface = self.state.surfaces[i].surface.clone();
            if self.state.surfaces[i].acked != Some(serial) {
                self.state.surfaces[i].lock_surface.ack_configure(serial);
                self.state.surfaces[i].acked = Some(serial);
            }
            let buffer = self.shm_buffer(w as i32, h as i32, argb);
            if let Some(manager) = &self.glass
                && self.state.surfaces[i].drawn.is_none()
            {
                let materials = manager.get_surface_materials(&surface, &self.qh, ());
                let region = materials.get_region(&self.qh, ());
                region.set_rounded_rect(0.0, 0.0, f64::from(w), f64::from(h), 0.0, 0.0, 0.0, 0.0);
                region.set_blur(24.0);
            }
            surface.attach(Some(&buffer), 0, 0);
            surface.damage_buffer(0, 0, w as i32, h as i32);
            surface.commit();
            self.buffers.push(buffer);
            self.state.surfaces[i].drawn = Some((w, h));
        }
    }

    /// Destroys the lock surfaces of outputs that went away and releases
    /// those outputs.
    pub fn forget_removed_outputs(&mut self) {
        let removed = self.state.removed.clone();
        self.state.surfaces.retain(|s| {
            if removed.contains(&s.output) {
                s.lock_surface.destroy();
                s.surface.destroy();
                false
            } else {
                true
            }
        });
        self.state.outputs.retain(|(name, output)| {
            if removed.contains(name) {
                output.release();
                false
            } else {
                true
            }
        });
    }

    pub fn unlock(&mut self) {
        if let Some(lock) = self.lock.take() {
            lock.unlock_and_destroy();
        }
    }

    /// `ext_idle_notifier_v1.get_idle_notification`.
    pub fn idle_notification(&mut self, timeout_ms: u32) {
        let notifier: ExtIdleNotifierV1 = self.bind(1);
        let seat = self.seat.clone().unwrap();
        self._idle = Some(notifier.get_idle_notification(timeout_ms, &seat, &self.qh, ()));
    }

    /// An idle inhibitor on the first lock surface.
    pub fn inhibit_idle(&mut self) -> ZwpIdleInhibitorV1 {
        let manager: ZwpIdleInhibitManagerV1 = self.bind(1);
        let surface = self.state.surfaces[0].surface.clone();
        manager.create_inhibitor(&surface, &self.qh, ())
    }

    /// The process dies: its socket is shut without a word.
    pub fn die(self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    fn shm_buffer(&mut self, w: i32, h: i32, argb: u32) -> WlBuffer {
        let alpha = (argb >> 24) & 0xff;
        let premultiply = |c: u32| c * alpha / 255;
        let pixel = (alpha << 24)
            | (premultiply((argb >> 16) & 0xff) << 16)
            | (premultiply((argb >> 8) & 0xff) << 8)
            | premultiply(argb & 0xff);
        let stride = w * 4;
        let len = (stride * h) as usize;
        let fd = rustix::fs::memfd_create("lock-test", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd_create");
        let mut file = std::fs::File::from(fd);
        let bytes: Vec<u8> = std::iter::repeat_n(pixel.to_le_bytes(), (w * h) as usize)
            .flatten()
            .collect();
        file.write_all(&bytes).expect("writing the buffer");
        let pool = self
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), len as i32, &self.qh, ());
        let format = if alpha == 255 {
            wl_shm::Format::Xrgb8888
        } else {
            wl_shm::Format::Argb8888
        };
        let buffer = pool.create_buffer(0, w, h, stride, format, &self.qh, ());
        pool.destroy();
        buffer
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "wl_output" {
                    let output: WlOutput = registry.bind(name, version.min(4), qh, ());
                    state.outputs.push((name, output));
                }
                state.globals.push((name, interface, version));
            }
            wl_registry::Event::GlobalRemove { name } => state.removed.push(name),
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.synced = true;
        }
    }
}

impl Dispatch<ExtSessionLockV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => state.locked = true,
            ext_session_lock_v1::Event::Finished => state.finished = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, u32> for State {
    fn event(
        state: &mut Self,
        lock_surface: &ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        _: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
            && let Some(s) = state
                .surfaces
                .iter_mut()
                .find(|s| &s.lock_surface == lock_surface)
        {
            s.configure = Some((serial, width, height));
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { .. } => state.keyboard.push("enter".into()),
            wl_keyboard::Event::Leave { .. } => state.keyboard.push("leave".into()),
            wl_keyboard::Event::Key {
                key,
                state: WEnum::Value(s),
                ..
            } => state.keyboard.push(format!(
                "key {key} {}",
                if s == wl_keyboard::KeyState::Pressed {
                    "pressed"
                } else {
                    "released"
                }
            )),
            _ => {}
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { .. } => state.pointer.push("enter".into()),
            wl_pointer::Event::Leave { .. } => state.pointer.push("leave".into()),
            wl_pointer::Event::Button { button, .. } => {
                state.pointer.push(format!("button {button}"))
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtIdleNotificationV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtIdleNotificationV1,
        event: ext_idle_notification_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_idle_notification_v1::Event::Idled => state.idle.push("idled".into()),
            ext_idle_notification_v1::Event::Resumed => state.idle.push("resumed".into()),
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(State: ignore WlCompositor);
wayland_client::delegate_noop!(State: ignore WlSurface);
wayland_client::delegate_noop!(State: ignore WlShm);
wayland_client::delegate_noop!(State: ignore WlShmPool);
wayland_client::delegate_noop!(State: ignore WlSeat);
wayland_client::delegate_noop!(State: ignore WlOutput);
wayland_client::delegate_noop!(State: ExtSessionLockManagerV1);
wayland_client::delegate_noop!(State: ExtIdleNotifierV1);
wayland_client::delegate_noop!(State: ZwpIdleInhibitManagerV1);
wayland_client::delegate_noop!(State: ZwpIdleInhibitorV1);
wayland_client::delegate_noop!(State: ignore LimenMaterialManagerV1);
wayland_client::delegate_noop!(State: LimenSurfaceMaterialsV1);
wayland_client::delegate_noop!(State: LimenMaterialRegionV1);
