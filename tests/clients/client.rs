//! A Wayland client inside the test, driven from the test thread: requests
//! are flushed, the compositor's loop runs, and a `wl_display.sync` tells
//! when the compositor has handled everything. Events of every object are
//! written to `ClientState::log` as short lines (`pointer-enter 12 10 20`,
//! `key 30 pressed`, ...) for tests to look for.
//!
//! The protocol modules of this test target add their own `Dispatch`
//! implementations for `ClientState`.

use std::{
    collections::HashMap,
    io::Write,
    os::{fd::OwnedFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{ObjectId, WaylandError},
    delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_output::{self, WlOutput},
        wl_pointer::{self, WlPointer},
        wl_region::WlRegion,
        wl_registry::{self, WlRegistry},
        wl_seat::{self, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::{self, WlSurface},
    },
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::XdgPositioner,
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use crate::harness::{Compositor, TIMEOUT};

/// What the client has been told.
#[derive(Default)]
pub struct ClientState {
    pub globals: Vec<(u32, String, u32)>,
    pub synced: bool,
    /// Every event, as a short line.
    pub log: Vec<String>,
    /// Size of the last configure per xdg_toplevel or xdg_popup (popups:
    /// x, y, w, h).
    pub configure: HashMap<ObjectId, Vec<i32>>,
    /// The serial of an xdg_surface's last configure, not yet acked.
    pub to_ack: HashMap<ObjectId, u32>,
    /// The last wl_pointer.enter serial, and the last serial of any input.
    pub enter_serial: u32,
    pub input_serial: u32,
    /// The last `preferred_scale` per wp_fractional_scale_v1 surface, in
    /// 120ths.
    pub preferred_scale: HashMap<ObjectId, u32>,
    /// `wlr-output-management` (`output_management.rs`): the heads, every
    /// mode with its size, the last `done` serial.
    pub om_heads: Vec<crate::output_management::Head>,
    pub om_modes: Vec<(
        wayland_protocols_wlr::output_management::v1::client::zwlr_output_mode_v1::ZwlrOutputModeV1,
        (i32, i32),
    )>,
    pub om_serial: u32,
    /// Data this client offers, by source object (any selection protocol).
    pub offered: HashMap<ObjectId, Vec<u8>>,
    /// Mime types per offer object.
    pub offers: HashMap<ObjectId, Vec<String>>,
    /// Free-form values the protocol modules keep.
    pub values: HashMap<String, String>,
    /// The latest wl_data_device offer (selection or drag).
    pub current_offer: Option<wayland_client::protocol::wl_data_offer::WlDataOffer>,
    /// The current primary selection offer.
    pub primary_offer: Option<
        wayland_protocols::wp::primary_selection::zv1::client::zwp_primary_selection_offer_v1::ZwpPrimarySelectionOfferV1,
    >,
    /// The keymap the seat's keyboard sent (fd and size).
    pub keymap: Option<(OwnedFd, u32)>,
}

impl ClientState {
    /// Whether a line equal to `line` has been logged.
    pub fn has(&self, line: &str) -> bool {
        self.log.iter().any(|l| l == line)
    }

    /// Lines that start with `prefix`.
    pub fn with_prefix(&self, prefix: &str) -> Vec<String> {
        self.log
            .iter()
            .filter(|l| l.starts_with(prefix))
            .cloned()
            .collect()
    }
}

/// A client connection driven from the test thread.
pub struct TestClient {
    /// The connection's socket, to shut it as a process dying would.
    socket: UnixStream,
    pub conn: Connection,
    pub queue: EventQueue<ClientState>,
    pub qh: QueueHandle<ClientState>,
    pub registry: WlRegistry,
    pub state: ClientState,
}

/// An xdg toplevel with a buffer.
pub struct Window {
    pub surface: WlSurface,
    pub xdg: XdgSurface,
    pub toplevel: XdgToplevel,
    pub app_id: String,
}

impl TestClient {
    pub fn connect(compositor: &mut Compositor) -> Self {
        Self::connect_to(compositor, &compositor.state.socket_path.clone())
    }

    /// Connects to another socket of the compositor (the window manager's).
    pub fn connect_to(compositor: &mut Compositor, path: &std::path::Path) -> Self {
        let stream = UnixStream::connect(path).expect("connecting");
        Self::from_stream(compositor, stream)
    }

    /// A client on a connected socket (one end of a socket pair whose other
    /// end the compositor was handed).
    pub fn from_stream(compositor: &mut Compositor, stream: UnixStream) -> Self {
        let socket = stream.try_clone().expect("cloning the socket");
        let conn = Connection::from_socket(stream).expect("wrapping the socket");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut client = Self {
            socket,
            conn,
            queue,
            qh,
            registry,
            state: ClientState::default(),
        };
        client.roundtrip(compositor).expect("the first roundtrip");
        client
    }

    /// The process dies: its socket is shut without a word.
    pub fn die(self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }

    /// Sends everything, lets the compositor handle it, and reads what it
    /// sent back. Fails with the connection's error (a protocol error).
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

    /// One turn: flush, the compositor's loop, read and dispatch.
    pub fn pump(&mut self, compositor: &mut Compositor) -> Result<(), String> {
        if let Err(err) = self.conn.flush() {
            return Err(format!("flush: {err}"));
        }
        compositor.dispatch(Duration::from_millis(5));
        self.read()
    }

    /// Reads and dispatches what has arrived, without running the
    /// compositor.
    pub fn read(&mut self) -> Result<(), String> {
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

    /// Pumps until `done` holds; fails after the harness timeout.
    pub fn pump_until(
        &mut self,
        compositor: &mut Compositor,
        what: &str,
        mut done: impl FnMut(&ClientState, &mut Compositor) -> bool,
    ) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(&self.state, compositor) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; log: {:?}",
                self.state.log
            );
            self.pump(compositor).expect("the connection broke");
        }
    }

    /// Whether the compositor offers `interface` to this client.
    pub fn has_global(&self, interface: &str) -> bool {
        self.state.globals.iter().any(|(_, i, _)| i == interface)
    }

    /// Binds the global of interface `I` at up to `version`.
    pub fn bind<I: Proxy + 'static>(&self, version: u32) -> I
    where
        ClientState: Dispatch<I, ()>,
    {
        let interface = I::interface().name;
        let (name, _, advertised) = self
            .state
            .globals
            .iter()
            .find(|(_, i, _)| i == interface)
            .unwrap_or_else(|| panic!("no global {interface}"));
        self.registry
            .bind(*name, version.min(*advertised), &self.qh, ())
    }

    /// Every `wl_output` global, bound at up to version 4, with its name
    /// (after a roundtrip, `output-name` lines tell the names).
    pub fn bind_outputs(&self) -> Vec<(u32, WlOutput)> {
        self.state
            .globals
            .iter()
            .filter(|(_, i, _)| i == "wl_output")
            .map(|(name, _, version)| {
                (
                    *name,
                    self.registry.bind(*name, (*version).min(4), &self.qh, ()),
                )
            })
            .collect()
    }

    /// The name a bound `wl_output` said it has.
    pub fn output_name(&self, output: &WlOutput) -> Option<String> {
        let prefix = format!("output-name {} ", pid(output));
        self.state
            .log
            .iter()
            .rev()
            .find_map(|l| l.strip_prefix(&prefix).map(str::to_string))
    }

    /// A wl_shm buffer of `width` x `height` pixels; `pixel(x, y)` gives
    /// B, G, R, A (premultiplied). `Argb8888`.
    pub fn buffer(&self, width: i32, height: i32, pixel: impl Fn(i32, i32) -> [u8; 4]) -> WlBuffer {
        let shm: WlShm = self.bind(1);
        let mut bytes = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                bytes.extend_from_slice(&pixel(x, y));
            }
        }
        let fd: OwnedFd = rustix::fs::memfd_create("limen-test", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd_create");
        let mut file = std::fs::File::from(fd);
        file.write_all(&bytes).expect("writing the buffer");
        let pool: WlShmPool = shm.create_pool(
            std::os::fd::AsFd::as_fd(&file),
            bytes.len() as i32,
            &self.qh,
            (),
        );
        let buffer = pool.create_buffer(
            0,
            width,
            height,
            width * 4,
            wl_shm::Format::Argb8888,
            &self.qh,
            (),
        );
        pool.destroy();
        buffer
    }

    /// A buffer of one opaque colour (`rrggbb`).
    pub fn solid(&self, width: i32, height: i32, rgb: u32) -> WlBuffer {
        let [b, g, r] = [rgb as u8, (rgb >> 8) as u8, (rgb >> 16) as u8];
        self.buffer(width, height, move |_, _| [b, g, r, 255])
    }

    pub fn surface(&self) -> WlSurface {
        let compositor: WlCompositor = self.bind(6);
        compositor.create_surface(&self.qh, ())
    }

    pub fn region(&self, rects: &[(i32, i32, i32, i32)]) -> WlRegion {
        let compositor: WlCompositor = self.bind(6);
        let region = compositor.create_region(&self.qh, ());
        for (x, y, w, h) in rects {
            region.add(*x, *y, *w, *h);
        }
        region
    }

    pub fn subsurface(&self, child: &WlSurface, parent: &WlSurface) -> WlSubsurface {
        let sub: WlSubcompositor = self.bind(1);
        sub.get_subsurface(child, parent, &self.qh, ())
    }

    /// A toplevel with `app_id`, configured and acked, without a buffer.
    pub fn toplevel(&mut self, compositor: &mut Compositor, app_id: &str) -> Window {
        let wm_base: XdgWmBase = self.bind(6);
        let surface = self.surface();
        let xdg = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg.get_toplevel(&self.qh, ());
        toplevel.set_app_id(app_id.to_string());
        surface.commit();
        let id = xdg.id();
        self.pump_until(compositor, "the initial configure", |s, _| {
            s.to_ack.contains_key(&id)
        });
        let window = Window {
            surface,
            xdg,
            toplevel,
            app_id: app_id.to_string(),
        };
        self.ack(&window.xdg);
        window
    }

    /// Acks the last configure of `xdg`.
    pub fn ack(&mut self, xdg: &XdgSurface) {
        if let Some(serial) = self.state.to_ack.remove(&xdg.id()) {
            xdg.ack_configure(serial);
        }
    }

    /// The size the compositor configured a toplevel to (0 x 0: the client
    /// chooses).
    pub fn configured_size(&self, toplevel: &XdgToplevel) -> (i32, i32) {
        self.state
            .configure
            .get(&toplevel.id())
            .map(|c| (c[0], c[1]))
            .unwrap_or((0, 0))
    }

    /// A mapped toplevel of one colour at its configured size (or 400x300),
    /// shown by the compositor (fallback placement or a window manager).
    pub fn window(&mut self, compositor: &mut Compositor, app_id: &str, rgb: u32) -> Window {
        let window = self.toplevel(compositor, app_id);
        let (mut w, mut h) = self.configured_size(&window.toplevel);
        if w <= 0 || h <= 0 {
            (w, h) = (400, 300);
        }
        let buffer = self.solid(w, h, rgb);
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage_buffer(0, 0, w, h);
        window.surface.commit();
        self.roundtrip(compositor).unwrap();
        compositor.wait_for_windows(&[app_id]);
        window
    }

    /// The seat's pointer and keyboard.
    pub fn seat(&self) -> (WlSeat, WlPointer, WlKeyboard) {
        let seat: WlSeat = self.bind(9);
        let pointer = seat.get_pointer(&self.qh, ());
        let keyboard = seat.get_keyboard(&self.qh, ());
        (seat, pointer, keyboard)
    }

    /// A positioner for a `w` x `h` popup anchored at the rectangle (x, y,
    /// aw, ah) of the parent's window geometry.
    pub fn positioner(&self, size: (i32, i32), anchor: (i32, i32, i32, i32)) -> XdgPositioner {
        let wm_base: XdgWmBase = self.bind(6);
        let positioner = wm_base.create_positioner(&self.qh, ());
        positioner.set_size(size.0, size.1);
        positioner.set_anchor_rect(anchor.0, anchor.1, anchor.2, anchor.3);
        positioner
    }
}

/// The protocol id of an object, as the compositor's logs and the scene
/// name it.
pub fn pid(proxy: &impl Proxy) -> u32 {
    proxy.id().protocol_id()
}

impl Dispatch<WlRegistry, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => state.globals.push((name, interface, version)),
            wl_registry::Event::GlobalRemove { name } => {
                state.log.push(format!("global-remove {name}"));
                state.globals.retain(|g| g.0 != name)
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for ClientState {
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

/// Frame callbacks the tests ask for themselves.
pub struct FrameCallback(pub String);

impl Dispatch<WlCallback, FrameCallback> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        data: &FrameCallback,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.log.push(format!("frame {}", data.0));
        }
    }
}

delegate_noop!(ClientState: ignore WlCompositor);
delegate_noop!(ClientState: ignore WlSubcompositor);
delegate_noop!(ClientState: ignore WlSubsurface);
delegate_noop!(ClientState: ignore WlShm);
delegate_noop!(ClientState: ignore WlShmPool);
delegate_noop!(ClientState: ignore WlRegion);
delegate_noop!(ClientState: ignore XdgPositioner);

impl Dispatch<WlBuffer, ()> for ClientState {
    fn event(
        state: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.log.push(format!("buffer-release {}", pid(buffer)));
        }
    }
}

impl Dispatch<WlSurface, ()> for ClientState {
    fn event(
        state: &mut Self,
        surface: &WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = pid(surface);
        match event {
            wl_surface::Event::Enter { output } => {
                state.log.push(format!("surface-enter {id}"));
                state
                    .log
                    .push(format!("surface-enter {id} output {}", pid(&output)));
            }
            wl_surface::Event::Leave { output } => {
                state.log.push(format!("surface-leave {id}"));
                state
                    .log
                    .push(format!("surface-leave {id} output {}", pid(&output)));
            }
            wl_surface::Event::PreferredBufferScale { factor } => {
                state.log.push(format!("buffer-scale {id} {factor}"))
            }
            wl_surface::Event::PreferredBufferTransform { transform } => state
                .log
                .push(format!("buffer-transform {id} {:?}", transform)),
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, ()> for ClientState {
    fn event(
        state: &mut Self,
        output: &WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_output::Event::Scale { factor } => {
                state.log.push(format!("output-scale {factor}"));
            }
            wl_output::Event::Name { name } => {
                state
                    .log
                    .push(format!("output-name {} {name}", pid(output)));
            }
            _ => {}
        }
    }
}

delegate_noop!(ClientState: ignore wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1);

impl Dispatch<wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::ZxdgOutputV1, ()>
    for ClientState
{
    fn event(
        state: &mut Self,
        output: &wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::ZxdgOutputV1,
        event: wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::Event;
        let id = pid(output);
        match event {
            Event::LogicalPosition { x, y } => {
                state.log.push(format!("xdg-output {id} position {x} {y}"))
            }
            Event::LogicalSize { width, height } => state
                .log
                .push(format!("xdg-output {id} size {width} {height}")),
            Event::Name { name } => state.log.push(format!("xdg-output {id} name {name}")),
            _ => {}
        }
    }
}

impl Dispatch<XdgWmBase, ()> for ClientState {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for ClientState {
    fn event(
        state: &mut Self,
        xdg: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            state.to_ack.insert(xdg.id(), serial);
            state.log.push(format!("xdg-configure {}", pid(xdg)));
        }
    }
}

impl Dispatch<XdgToplevel, ()> for ClientState {
    fn event(
        state: &mut Self,
        toplevel: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                state.configure.insert(toplevel.id(), vec![width, height]);
            }
            xdg_toplevel::Event::Close => state.log.push(format!("close {}", pid(toplevel))),
            _ => {}
        }
    }
}

impl Dispatch<XdgPopup, ()> for ClientState {
    fn event(
        state: &mut Self,
        popup: &XdgPopup,
        event: xdg_popup::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => {
                state
                    .configure
                    .insert(popup.id(), vec![x, y, width, height]);
                state.log.push(format!(
                    "popup-configure {} {x} {y} {width} {height}",
                    pid(popup)
                ));
            }
            xdg_popup::Event::PopupDone => state.log.push(format!("popup-done {}", pid(popup))),
            xdg_popup::Event::Repositioned { token } => state
                .log
                .push(format!("popup-repositioned {} {token}", pid(popup))),
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for ClientState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlPointer, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                serial,
                surface,
                surface_x,
                surface_y,
            } => {
                state.enter_serial = serial;
                state.input_serial = serial;
                state.log.push(format!(
                    "pointer-enter {} {} {}",
                    pid(&surface),
                    surface_x.round(),
                    surface_y.round()
                ));
            }
            wl_pointer::Event::Leave { surface, .. } => {
                state.log.push(format!("pointer-leave {}", pid(&surface)))
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => state.log.push(format!(
                "pointer-motion {} {}",
                surface_x.round(),
                surface_y.round()
            )),
            wl_pointer::Event::Button {
                serial,
                button,
                state: s,
                ..
            } => {
                state.input_serial = serial;
                let pressed = s == WEnum::Value(wl_pointer::ButtonState::Pressed);
                state.log.push(format!(
                    "button {button} {}",
                    if pressed { "pressed" } else { "released" }
                ));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter {
                serial, surface, ..
            } => {
                state.input_serial = serial;
                state.log.push(format!("keyboard-enter {}", pid(&surface)));
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                state.log.push(format!("keyboard-leave {}", pid(&surface)))
            }
            wl_keyboard::Event::Key {
                serial,
                key,
                state: s,
                ..
            } => {
                state.input_serial = serial;
                let pressed = s == WEnum::Value(wl_keyboard::KeyState::Pressed);
                state.log.push(format!(
                    "key {key} {}",
                    if pressed { "pressed" } else { "released" }
                ));
            }
            wl_keyboard::Event::RepeatInfo { rate, delay } => {
                state.log.push(format!("repeat-info {rate} {delay}"))
            }
            wl_keyboard::Event::Keymap { size, fd, .. } => {
                state.log.push(format!("keymap {}", size > 0));
                state.keymap = Some((fd, size));
            }
            _ => {}
        }
    }
}
