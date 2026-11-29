//! A capture client inside the test: it speaks `ext-image-capture-source-v1`,
//! `ext-image-copy-capture-v1`, `ext-foreign-toplevel-list-v1` and
//! `wlr-screencopy-unstable-v1`, and can show a window of its own whose
//! colour the test changes. Requests are flushed, the compositor's loop
//! runs, events are read: [`CaptureClient::pump_until`].

use std::{
    collections::HashMap,
    fs::File,
    os::{
        fd::{AsFd, OwnedFd},
        unix::{fs::FileExt, net::UnixStream},
    },
    time::{Duration, Instant},
};

use limen::render::capture::RgbaImage;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{ObjectId, WaylandError},
    event_created_child,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_output::WlOutput,
        wl_pointer::WlPointer,
        wl_registry::{self, WlRegistry},
        wl_seat::WlSeat,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    ext::{
        foreign_toplevel_list::v1::client::{
            ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
            ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
        },
        image_capture_source::v1::client::{
            ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
            ext_image_capture_source_v1::ExtImageCaptureSourceV1,
            ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
        },
        image_copy_capture::v1::client::{
            ext_image_copy_capture_cursor_session_v1::{self, ExtImageCopyCaptureCursorSessionV1},
            ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
            ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
            ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
        },
    },
    wp::linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
    xdg::shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1::{self, ZwlrScreencopyFrameV1},
    zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
};

use crate::harness::{Compositor, TIMEOUT};

/// What a session told the client.
#[derive(Debug, Default, Clone)]
pub struct SessionEvents {
    pub size: Option<(u32, u32)>,
    pub shm_formats: Vec<u32>,
    pub dmabuf_device: Option<Vec<u8>>,
    pub dmabuf_formats: Vec<(u32, Vec<u64>)>,
    /// `done` events so far.
    pub done: u32,
    pub stopped: bool,
}

/// What a frame told the client.
#[derive(Debug, Default, Clone)]
pub struct FrameEvents {
    pub transform: Option<u32>,
    pub damage: Vec<[i32; 4]>,
    pub time: Option<Duration>,
    pub ready: bool,
    pub failed: Option<u32>,
}

impl FrameEvents {
    pub fn finished(&self) -> bool {
        self.ready || self.failed.is_some()
    }
}

/// What a cursor session told the client, in order.
#[derive(Debug, Default, Clone)]
pub struct CursorEvents {
    pub log: Vec<String>,
    pub position: Option<(i32, i32)>,
    pub hotspot: Option<(i32, i32)>,
    pub inside: bool,
}

/// What a wlr-screencopy frame told the client.
#[derive(Debug, Default, Clone)]
pub struct WlrEvents {
    pub buffer: Option<(u32, u32, u32, u32)>,
    pub linux_dmabuf: Option<(u32, u32, u32)>,
    pub buffer_done: bool,
    pub damage: Vec<[u32; 4]>,
    pub time: Option<Duration>,
    pub ready: bool,
    pub failed: bool,
}

#[derive(Debug, Clone)]
pub struct Toplevel {
    pub handle: ExtForeignToplevelHandleV1,
    pub title: String,
    pub app_id: String,
    pub identifier: String,
    pub closed: bool,
}

#[derive(Default)]
pub struct ClientState {
    globals: Vec<(u32, String, u32)>,
    synced: bool,
    pub toplevels: Vec<Toplevel>,
    pub sessions: HashMap<ObjectId, SessionEvents>,
    pub frames: HashMap<ObjectId, FrameEvents>,
    pub cursors: HashMap<ObjectId, CursorEvents>,
    pub wlr: HashMap<ObjectId, WlrEvents>,
    /// xdg_surface → the last configure serial, acked.
    configured: HashMap<ObjectId, u32>,
    /// xdg_toplevel → the size of its last configure.
    sizes: HashMap<ObjectId, (i32, i32)>,
}

/// A wl_shm buffer and the file behind it.
pub struct ShmBuffer {
    pub buffer: WlBuffer,
    file: File,
    pub size: (u32, u32),
    pub stride: u32,
    _pool: WlShmPool,
}

impl ShmBuffer {
    /// The pixels as RGBA (the buffer holds B, G, R, A or X bytes).
    pub fn read_rgba(&self) -> RgbaImage {
        let mut bytes = vec![0u8; (self.stride * self.size.1) as usize];
        self.file
            .read_exact_at(&mut bytes, 0)
            .expect("reading the shm buffer");
        let mut pixels = Vec::with_capacity((self.size.0 * self.size.1 * 4) as usize);
        for row in bytes.chunks_exact(self.stride as usize) {
            for p in row[..(self.size.0 * 4) as usize].as_chunks::<4>().0 {
                pixels.extend_from_slice(&[p[2], p[1], p[0], p[3]]);
            }
        }
        RgbaImage {
            width: self.size.0,
            height: self.size.1,
            pixels,
        }
    }

    /// The raw bytes, rows without padding.
    pub fn read_raw(&self) -> Vec<u8> {
        let mut bytes = vec![0u8; (self.stride * self.size.1) as usize];
        self.file
            .read_exact_at(&mut bytes, 0)
            .expect("reading the shm buffer");
        bytes
            .chunks_exact(self.stride as usize)
            .flat_map(|r| r[..(self.size.0 * 4) as usize].to_vec())
            .collect()
    }

    pub fn fill(&self, bgra: [u8; 4]) {
        let row: Vec<u8> = (0..self.size.0).flat_map(|_| bgra).collect();
        for y in 0..self.size.1 {
            self.file
                .write_all_at(&row, u64::from(y * self.stride))
                .expect("writing the shm buffer");
        }
    }
}

/// A window of the client: an xdg toplevel showing a solid colour.
pub struct Window {
    pub surface: WlSurface,
    _xdg: XdgSurface,
    toplevel: XdgToplevel,
    buffers: Vec<ShmBuffer>,
}

/// A client connection driven from the test thread.
pub struct CaptureClient {
    pub conn: Connection,
    queue: EventQueue<ClientState>,
    pub qh: QueueHandle<ClientState>,
    registry: WlRegistry,
    pub state: ClientState,
    shm: Option<WlShm>,
    list: Option<ExtForeignToplevelListV1>,
}

impl CaptureClient {
    pub fn connect(compositor: &mut Compositor) -> Self {
        let stream = UnixStream::connect(&compositor.state.socket_path).expect("connecting");
        let conn = Connection::from_socket(stream).expect("wrapping the socket");
        let queue = conn.new_event_queue();
        let qh = queue.handle();
        let registry = conn.display().get_registry(&qh, ());
        let mut client = Self {
            conn,
            queue,
            qh,
            registry,
            state: ClientState::default(),
            shm: None,
            list: None,
        };
        client.roundtrip(compositor);
        client
    }

    /// Reads and dispatches what arrived; returns an error on a protocol
    /// error.
    fn read(&mut self) -> Result<(), String> {
        if let Err(err) = self.conn.flush() {
            return Err(format!("flush: {err}"));
        }
        if let Some(guard) = self.queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("read: {e}")),
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map(|_| ())
            .map_err(|e| format!("dispatch: {e}"))
    }

    /// Runs the compositor and the client until `done` holds.
    pub fn pump_until(
        &mut self,
        compositor: &mut Compositor,
        what: &str,
        mut done: impl FnMut(&ClientState) -> bool,
    ) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(&self.state) {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            compositor.dispatch(Duration::from_millis(2));
            if let Err(err) = self.read() {
                panic!("the client failed while waiting for {what}: {err}");
            }
        }
    }

    /// Runs both for `duration`.
    pub fn pump_for(&mut self, compositor: &mut Compositor, duration: Duration) {
        let deadline = Instant::now() + duration;
        while Instant::now() < deadline {
            compositor.dispatch(Duration::from_millis(2));
            self.read().expect("the client failed");
        }
    }

    /// Sends everything and waits until the compositor has answered.
    pub fn roundtrip(&mut self, compositor: &mut Compositor) {
        self.try_roundtrip(compositor).expect("roundtrip");
    }

    /// Like [`Self::roundtrip`], returning the connection's error.
    pub fn try_roundtrip(&mut self, compositor: &mut Compositor) -> Result<(), String> {
        self.state.synced = false;
        self.conn.display().sync(&self.qh, ());
        let deadline = Instant::now() + TIMEOUT;
        while !self.state.synced {
            assert!(Instant::now() < deadline, "the compositor never answered");
            compositor.dispatch(Duration::from_millis(2));
            self.read()?;
        }
        Ok(())
    }

    pub fn has_global(&self, interface: &str) -> bool {
        self.state.globals.iter().any(|(_, i, _)| i == interface)
    }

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

    fn shm(&mut self) -> WlShm {
        if self.shm.is_none() {
            self.shm = Some(self.bind(1));
        }
        self.shm.clone().unwrap()
    }

    /// A wl_shm buffer of `size` in `format`.
    pub fn shm_buffer(&mut self, size: (u32, u32), format: wl_shm::Format) -> ShmBuffer {
        let stride = size.0 * 4;
        let len = stride * size.1;
        let fd: OwnedFd = rustix::fs::memfd_create("capture-test", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd_create");
        let file = File::from(fd);
        file.set_len(u64::from(len)).expect("sizing the memfd");
        let shm = self.shm();
        let pool = shm.create_pool(file.as_fd(), len as i32, &self.qh, ());
        let buffer = pool.create_buffer(
            0,
            size.0 as i32,
            size.1 as i32,
            stride as i32,
            format,
            &self.qh,
            (),
        );
        ShmBuffer {
            buffer,
            file,
            size,
            stride,
            _pool: pool,
        }
    }

    // Sources.

    /// A source for the `index`-th `wl_output` global (limen advertises
    /// outputs in the layout's order).
    pub fn output_source_at(
        &mut self,
        compositor: &mut Compositor,
        index: usize,
    ) -> ExtImageCaptureSourceV1 {
        let (name, _, version) = self
            .state
            .globals
            .iter()
            .filter(|(_, i, _)| i == "wl_output")
            .nth(index)
            .cloned()
            .expect("no such wl_output");
        let output: WlOutput = self.registry.bind(name, version.min(4), &self.qh, ());
        let manager: ExtOutputImageCaptureSourceManagerV1 = self.bind(1);
        let source = manager.create_source(&output, &self.qh, ());
        self.roundtrip(compositor);
        source
    }

    pub fn output_source(&mut self, compositor: &mut Compositor) -> ExtImageCaptureSourceV1 {
        let output: WlOutput = self.bind(4);
        let manager: ExtOutputImageCaptureSourceManagerV1 = self.bind(1);
        let source = manager.create_source(&output, &self.qh, ());
        self.roundtrip(compositor);
        source
    }

    /// Binds the toplevel list and waits for a toplevel with `app_id`.
    pub fn find_toplevel(&mut self, compositor: &mut Compositor, app_id: &str) -> Toplevel {
        if self.list.is_none() {
            self.list = Some(self.bind(1));
        }
        self.pump_until(compositor, &format!("toplevel {app_id}"), |s| {
            s.toplevels.iter().any(|t| t.app_id == app_id && !t.closed)
        });
        self.state
            .toplevels
            .iter()
            .find(|t| t.app_id == app_id && !t.closed)
            .cloned()
            .unwrap()
    }

    pub fn toplevel_source(
        &mut self,
        compositor: &mut Compositor,
        app_id: &str,
    ) -> ExtImageCaptureSourceV1 {
        let toplevel = self.find_toplevel(compositor, app_id);
        let manager: ExtForeignToplevelImageCaptureSourceManagerV1 = self.bind(1);
        let source = manager.create_source(&toplevel.handle, &self.qh, ());
        self.roundtrip(compositor);
        source
    }

    // Sessions and frames.

    pub fn session(
        &mut self,
        compositor: &mut Compositor,
        source: &ExtImageCaptureSourceV1,
        paint_cursors: bool,
    ) -> ExtImageCopyCaptureSessionV1 {
        let manager: ExtImageCopyCaptureManagerV1 = self.bind(1);
        let options = if paint_cursors {
            ext_image_copy_capture_manager_v1::Options::PaintCursors
        } else {
            ext_image_copy_capture_manager_v1::Options::empty()
        };
        let session = manager.create_session(source, options, &self.qh, ());
        self.state
            .sessions
            .insert(session.id(), SessionEvents::default());
        let id = session.id();
        self.pump_until(compositor, "the session's constraints", |s| {
            s.sessions[&id].done > 0 || s.sessions[&id].stopped
        });
        session
    }

    pub fn session_events(&self, session: &ExtImageCopyCaptureSessionV1) -> SessionEvents {
        self.state.sessions[&session.id()].clone()
    }

    /// Creates a frame, attaches `buffer`, damages it all and captures.
    pub fn capture(
        &mut self,
        session: &ExtImageCopyCaptureSessionV1,
        buffer: &WlBuffer,
        size: (u32, u32),
    ) -> ExtImageCopyCaptureFrameV1 {
        let frame = session.create_frame(&self.qh, ());
        self.state.frames.insert(frame.id(), FrameEvents::default());
        frame.attach_buffer(buffer);
        frame.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        frame.capture();
        frame
    }

    pub fn frame_events(&self, frame: &ExtImageCopyCaptureFrameV1) -> FrameEvents {
        self.state.frames[&frame.id()].clone()
    }

    pub fn wait_frame(
        &mut self,
        compositor: &mut Compositor,
        frame: &ExtImageCopyCaptureFrameV1,
    ) -> FrameEvents {
        let id = frame.id();
        self.pump_until(compositor, "the frame", |s| s.frames[&id].finished());
        self.state.frames[&id].clone()
    }

    /// A whole capture into a new shm buffer of `format`: the picture and
    /// the frame's events. The frame is destroyed afterwards.
    pub fn capture_shm(
        &mut self,
        compositor: &mut Compositor,
        session: &ExtImageCopyCaptureSessionV1,
        format: wl_shm::Format,
    ) -> (RgbaImage, FrameEvents) {
        let size = self.session_events(session).size.expect("a buffer size");
        let buffer = self.shm_buffer(size, format);
        let frame = self.capture(session, &buffer.buffer, size);
        let events = self.wait_frame(compositor, &frame);
        frame.destroy();
        (buffer.read_rgba(), events)
    }

    pub fn cursor_session(
        &mut self,
        compositor: &mut Compositor,
        source: &ExtImageCaptureSourceV1,
    ) -> ExtImageCopyCaptureCursorSessionV1 {
        let seat: WlSeat = self.bind(7);
        let pointer = seat.get_pointer(&self.qh, ());
        let manager: ExtImageCopyCaptureManagerV1 = self.bind(1);
        let cursor = manager.create_pointer_cursor_session(source, &pointer, &self.qh, ());
        self.state
            .cursors
            .insert(cursor.id(), CursorEvents::default());
        self.roundtrip(compositor);
        cursor
    }

    // wlr-screencopy.

    pub fn wlr_frame(
        &mut self,
        compositor: &mut Compositor,
        overlay_cursor: bool,
        region: Option<[i32; 4]>,
    ) -> ZwlrScreencopyFrameV1 {
        let output: WlOutput = self.bind(4);
        let manager: ZwlrScreencopyManagerV1 = self.bind(3);
        let cursor = i32::from(overlay_cursor);
        let frame = match region {
            None => manager.capture_output(cursor, &output, &self.qh, ()),
            Some([x, y, w, h]) => {
                manager.capture_output_region(cursor, &output, x, y, w, h, &self.qh, ())
            }
        };
        self.state.wlr.insert(frame.id(), WlrEvents::default());
        let id = frame.id();
        self.pump_until(compositor, "the screencopy buffer events", |s| {
            s.wlr[&id].buffer_done || s.wlr[&id].failed
        });
        frame
    }

    pub fn wlr_events(&self, frame: &ZwlrScreencopyFrameV1) -> WlrEvents {
        self.state.wlr[&frame.id()].clone()
    }

    pub fn wait_wlr(
        &mut self,
        compositor: &mut Compositor,
        frame: &ZwlrScreencopyFrameV1,
    ) -> WlrEvents {
        let id = frame.id();
        self.pump_until(compositor, "the screencopy frame", |s| {
            s.wlr[&id].ready || s.wlr[&id].failed
        });
        self.state.wlr[&id].clone()
    }

    // dmabuf buffers.

    /// A wl_buffer for a dmabuf (`create_immed`).
    pub fn dmabuf_buffer(
        &mut self,
        fd: std::os::fd::BorrowedFd<'_>,
        size: (u32, u32),
        fourcc: u32,
        modifier: u64,
        planes: &[(u32, u32)],
    ) -> WlBuffer {
        let dmabuf: ZwpLinuxDmabufV1 = self.bind(4);
        let params = dmabuf.create_params(&self.qh, ());
        for (i, (offset, stride)) in planes.iter().enumerate() {
            params.add(
                fd,
                i as u32,
                *offset,
                *stride,
                (modifier >> 32) as u32,
                modifier as u32,
            );
        }
        params.create_immed(
            size.0 as i32,
            size.1 as i32,
            fourcc,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.qh,
            (),
        )
    }

    // A window of our own.

    /// Opens a toplevel with `app_id` showing `colour` (BGRA bytes) at the
    /// size the compositor configures (400x300 for 0x0).
    pub fn window(&mut self, compositor: &mut Compositor, app_id: &str, bgra: [u8; 4]) -> Window {
        let wl_compositor: WlCompositor = self.bind(6);
        let wm_base: XdgWmBase = self.bind(1);
        let surface = wl_compositor.create_surface(&self.qh, ());
        let xdg = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg.get_toplevel(&self.qh, ());
        toplevel.set_app_id(app_id.to_string());
        toplevel.set_title(format!("{app_id} title"));
        surface.commit();
        let id = xdg.id();
        self.pump_until(compositor, "the first configure", |s| {
            s.configured.contains_key(&id)
        });
        let mut window = Window {
            surface,
            _xdg: xdg,
            toplevel,
            buffers: Vec::new(),
        };
        self.paint(compositor, &mut window, bgra);
        window
    }

    /// Commits a new buffer of `bgra` to `window`, at its last configured
    /// size.
    pub fn paint(&mut self, compositor: &mut Compositor, window: &mut Window, bgra: [u8; 4]) {
        let size = self
            .state
            .sizes
            .get(&window.toplevel.id())
            .filter(|(w, h)| *w > 0 && *h > 0)
            .map(|(w, h)| (*w as u32, *h as u32))
            .unwrap_or((400, 300));
        let buffer = self.shm_buffer(size, wl_shm::Format::Xrgb8888);
        buffer.fill(bgra);
        window.surface.attach(Some(&buffer.buffer), 0, 0);
        window
            .surface
            .damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        window.surface.commit();
        window.buffers.push(buffer);
        if window.buffers.len() > 4 {
            window.buffers.remove(0);
        }
        self.roundtrip(compositor);
    }
}

// Dispatch.

impl Dispatch<WlRegistry, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push((name, interface, version));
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

macro_rules! ignore_events {
    ($($t:ty),* $(,)?) => {
        $(impl Dispatch<$t, ()> for ClientState {
            fn event(
                _: &mut Self,
                _: &$t,
                _: <$t as Proxy>::Event,
                _: &(),
                _: &Connection,
                _: &QueueHandle<Self>,
            ) {
            }
        })*
    };
}

ignore_events!(
    WlOutput,
    WlShm,
    WlShmPool,
    WlBuffer,
    WlCompositor,
    WlSurface,
    WlSeat,
    WlPointer,
    ExtOutputImageCaptureSourceManagerV1,
    ExtForeignToplevelImageCaptureSourceManagerV1,
    ExtImageCaptureSourceV1,
    ExtImageCopyCaptureManagerV1,
    ZwlrScreencopyManagerV1,
    ZwpLinuxDmabufV1,
);

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for ClientState {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        _: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(ClientState, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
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
            xdg.ack_configure(serial);
            state.configured.insert(xdg.id(), serial);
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
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            state.sizes.insert(toplevel.id(), (width, height));
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.toplevels.push(Toplevel {
                handle: toplevel,
                title: String::new(),
                app_id: String::new(),
                identifier: String::new(),
                closed: false,
            });
        }
    }

    event_created_child!(ClientState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(t) = state.toplevels.iter_mut().find(|t| &t.handle == handle) else {
            return;
        };
        match event {
            ext_foreign_toplevel_handle_v1::Event::Title { title } => t.title = title,
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => t.app_id = app_id,
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                t.identifier = identifier
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => t.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        session: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        let s = state.sessions.entry(session.id()).or_default();
        match event {
            Event::BufferSize { width, height } => s.size = Some((width, height)),
            Event::ShmFormat { format } => {
                let format = match format {
                    WEnum::Value(f) => f as u32,
                    WEnum::Unknown(f) => f,
                };
                if !s.shm_formats.contains(&format) {
                    s.shm_formats.push(format);
                }
            }
            Event::DmabufDevice { device } => s.dmabuf_device = Some(device),
            Event::DmabufFormat { format, modifiers } => {
                let modifiers = modifiers
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .map(|b| u64::from_ne_bytes(*b))
                    .collect();
                s.dmabuf_formats.retain(|(f, _)| *f != format);
                s.dmabuf_formats.push((format, modifiers));
            }
            Event::Done => s.done += 1,
            Event::Stopped => s.stopped = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        frame: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        let f = state.frames.entry(frame.id()).or_default();
        match event {
            Event::Transform { transform } => {
                f.transform = Some(match transform {
                    WEnum::Value(t) => t as u32,
                    WEnum::Unknown(t) => t,
                })
            }
            Event::Damage {
                x,
                y,
                width,
                height,
            } => f.damage.push([x, y, width, height]),
            Event::PresentationTime {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                f.time = Some(Duration::new(secs, tv_nsec));
            }
            Event::Ready => f.ready = true,
            Event::Failed { reason } => {
                f.failed = Some(match reason {
                    WEnum::Value(r) => r as u32,
                    WEnum::Unknown(r) => r,
                })
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureCursorSessionV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        cursor: &ExtImageCopyCaptureCursorSessionV1,
        event: ext_image_copy_capture_cursor_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_cursor_session_v1::Event;
        let c = state.cursors.entry(cursor.id()).or_default();
        match event {
            Event::Enter => {
                c.inside = true;
                c.log.push("enter".into());
            }
            Event::Leave => {
                c.inside = false;
                c.log.push("leave".into());
            }
            Event::Position { x, y } => {
                c.position = Some((x, y));
                c.log.push(format!("position {x} {y}"));
            }
            Event::Hotspot { x, y } => {
                c.hotspot = Some((x, y));
                c.log.push(format!("hotspot {x} {y}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrScreencopyFrameV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        frame: &ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_screencopy_frame_v1::Event;
        let f = state.wlr.entry(frame.id()).or_default();
        match event {
            Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let format = match format {
                    WEnum::Value(f) => f as u32,
                    WEnum::Unknown(f) => f,
                };
                f.buffer = Some((format, width, height, stride));
            }
            Event::LinuxDmabuf {
                format,
                width,
                height,
            } => f.linux_dmabuf = Some((format, width, height)),
            Event::BufferDone => f.buffer_done = true,
            Event::Damage {
                x,
                y,
                width,
                height,
            } => f.damage.push([x, y, width, height]),
            Event::Ready {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                f.time = Some(Duration::new(secs, tv_nsec));
                f.ready = true;
            }
            Event::Failed => f.failed = true,
            _ => {}
        }
    }
}
