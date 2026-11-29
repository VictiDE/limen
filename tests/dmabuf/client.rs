//! A Wayland client inside the test that attaches dmabufs it allocates on
//! the GPU (`tools/stub-client/gpu.rs`): requests are flushed, the
//! compositor's loop runs, and a `wl_display.sync` tells when the compositor
//! has handled everything.

use std::{
    collections::HashSet,
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use smithay::backend::allocator::Fourcc;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{ObjectId, WaylandError},
    delegate_noop,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_registry::{self, WlRegistry},
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    wp::{
        linux_dmabuf::zv1::client::{
            zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
            zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
            zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        },
        linux_drm_syncobj::v1::client::{
            wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
            wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
            wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
        },
    },
    xdg::shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};

use crate::{gpu, harness::Compositor};

/// One tranche of the default feedback.
#[derive(Debug, Default, Clone)]
pub struct Tranche {
    pub target_device: Option<libc::dev_t>,
    pub flags: u32,
    pub formats: Vec<(u32, u64)>,
}

#[derive(Debug, Default)]
pub struct Feedback {
    pub main_device: Option<libc::dev_t>,
    pub table: Vec<(u32, u64)>,
    pub tranches: Vec<Tranche>,
    current: Tranche,
    pub done: bool,
}

/// What `create` on a params object answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Created {
    Buffer(WlBuffer),
    Failed,
}

#[derive(Default)]
pub struct ClientState {
    pub globals: Vec<(u32, String, u32)>,
    synced: bool,
    pub feedback: Feedback,
    /// `(xdg_surface, serial, width, height)` of configures not acked yet.
    configures: Vec<(XdgSurface, u32, i32, i32)>,
    pub toplevel_size: (i32, i32),
    pub released: HashSet<ObjectId>,
    pub created: Vec<(ObjectId, Created)>,
    pub frames: u32,
}

pub struct DmabufClient {
    pub conn: Connection,
    queue: EventQueue<ClientState>,
    pub qh: QueueHandle<ClientState>,
    registry: WlRegistry,
    pub state: ClientState,
}

fn dev_from_bytes(bytes: &[u8]) -> Option<libc::dev_t> {
    Some(libc::dev_t::from_ne_bytes(bytes.try_into().ok()?))
}

impl DmabufClient {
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
        };
        client.roundtrip(compositor).expect("the first roundtrip");
        client
    }

    pub fn has_global(&self, interface: &str) -> bool {
        self.state.globals.iter().any(|(_, i, _)| i == interface)
    }

    /// Sends everything, lets the compositor handle it, and reads what it
    /// sent back. Fails with the connection's error (a protocol error).
    pub fn roundtrip(&mut self, compositor: &mut Compositor) -> Result<(), String> {
        self.state.synced = false;
        self.conn.display().sync(&self.qh, ());
        let deadline = Instant::now() + crate::harness::TIMEOUT;
        while !self.state.synced {
            assert!(Instant::now() < deadline, "the compositor never answered");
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
        }
        Ok(())
    }

    /// The protocol error that ended the connection, if any.
    pub fn protocol_error(&self) -> Option<wayland_client::backend::protocol::ProtocolError> {
        self.conn.protocol_error()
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

    /// Binds `zwp_linux_dmabuf_v1` and reads its default feedback.
    pub fn dmabuf(&mut self, compositor: &mut Compositor) -> ZwpLinuxDmabufV1 {
        let dmabuf: ZwpLinuxDmabufV1 = self.bind(5);
        let feedback = dmabuf.get_default_feedback(&self.qh, ());
        while !self.state.feedback.done {
            self.roundtrip(compositor).expect("reading the feedback");
        }
        feedback.destroy();
        dmabuf
    }

    /// The modifiers the feedback offers for `fourcc`.
    pub fn offered(&self, fourcc: Fourcc) -> Vec<u64> {
        self.state
            .feedback
            .tranches
            .iter()
            .flat_map(|t| t.formats.iter())
            .filter(|(f, _)| *f == fourcc as u32)
            .map(|(_, m)| *m)
            .collect()
    }

    /// A toplevel with `app_id`, configured: returns its surface and the
    /// size the compositor asked for.
    pub fn toplevel(&mut self, compositor: &mut Compositor, app_id: &str) -> Window {
        let wl_compositor: WlCompositor = self.bind(6);
        let wm_base: XdgWmBase = self.bind(1);
        let surface = wl_compositor.create_surface(&self.qh, ());
        let xdg = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let toplevel = xdg.get_toplevel(&self.qh, ());
        toplevel.set_app_id(app_id.to_string());
        surface.commit();
        while self.state.configures.is_empty() {
            self.roundtrip(compositor)
                .expect("waiting for the configure");
        }
        let (xdg_surface, serial, w, h) = self.state.configures.pop().unwrap();
        xdg_surface.ack_configure(serial);
        let size = if w > 0 && h > 0 { (w, h) } else { (400, 300) };
        Window {
            surface,
            _xdg: xdg,
            _toplevel: toplevel,
            _wm_base: wm_base,
            size,
        }
    }

    /// Wraps `buffer` in a wl_buffer through `create_immed`.
    pub fn create_immed(&self, dmabuf: &ZwpLinuxDmabufV1, buffer: &gpu::GpuBuffer) -> WlBuffer {
        let params = self.params(dmabuf, buffer);
        let wl_buffer = params.create_immed(
            buffer.size.0 as i32,
            buffer.size.1 as i32,
            buffer.fourcc as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
            &self.qh,
            (),
        );
        params.destroy();
        wl_buffer
    }

    /// A params object with the planes of `buffer`.
    pub fn params(
        &self,
        dmabuf: &ZwpLinuxDmabufV1,
        buffer: &gpu::GpuBuffer,
    ) -> ZwpLinuxBufferParamsV1 {
        let params = dmabuf.create_params(&self.qh, ());
        for (index, plane) in buffer.planes.iter().enumerate() {
            params.add(
                buffer.fd.as_fd(),
                index as u32,
                plane.offset,
                plane.stride,
                (buffer.modifier >> 32) as u32,
                buffer.modifier as u32,
            );
        }
        params
    }

    /// Waits until the compositor released `buffer`.
    pub fn wait_for_release(&mut self, compositor: &mut Compositor, buffer: &WlBuffer) {
        let deadline = Instant::now() + crate::harness::TIMEOUT;
        while !self.state.released.contains(&buffer.id()) {
            assert!(
                Instant::now() < deadline,
                "the compositor never released {}",
                buffer.id()
            );
            self.roundtrip(compositor).expect("waiting for a release");
        }
    }
}

/// A configured toplevel.
pub struct Window {
    pub surface: WlSurface,
    _xdg: XdgSurface,
    _toplevel: XdgToplevel,
    _wm_base: XdgWmBase,
    pub size: (i32, i32),
}

impl Window {
    /// Destroys the toplevel, its xdg_surface and the surface, in that
    /// order.
    pub fn destroy(self) {
        self._toplevel.destroy();
        self._xdg.destroy();
        self.surface.destroy();
    }

    /// Attaches `buffer`, damages all of it and commits, asking for a frame
    /// callback.
    pub fn show(&self, buffer: &WlBuffer, qh: &QueueHandle<ClientState>) {
        self.surface.attach(Some(buffer), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.frame(qh, FrameCallback);
        self.surface.commit();
    }
}

/// A solid colour as B, G, R, A rows (premultiplied, like shm `Argb8888`).
pub fn solid_bgra(size: (u32, u32), rgb: [u8; 3]) -> Vec<u8> {
    [rgb[2], rgb[1], rgb[0], 255]
        .iter()
        .copied()
        .cycle()
        .take((size.0 * size.1 * 4) as usize)
        .collect()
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

/// User data of frame callbacks (the display's sync callback has `()`).
pub struct FrameCallback;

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

impl Dispatch<WlCallback, FrameCallback> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &FrameCallback,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frames += 1;
        }
    }
}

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
            state.released.insert(buffer.id());
        }
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        params: &ZwpLinuxBufferParamsV1,
        event: zwp_linux_buffer_params_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_linux_buffer_params_v1::Event::Created { buffer } => {
                state.created.push((params.id(), Created::Buffer(buffer)));
            }
            zwp_linux_buffer_params_v1::Event::Failed => {
                state.created.push((params.id(), Created::Failed));
            }
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClientState, ZwpLinuxBufferParamsV1, [
        zwp_linux_buffer_params_v1::EVT_CREATED_OPCODE => (WlBuffer, ()),
    ]);
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        let feedback = &mut state.feedback;
        match event {
            Event::FormatTable { fd, size } => {
                feedback.table = gpu::read_format_table(&fd, size).expect("the format table");
            }
            Event::MainDevice { device } => feedback.main_device = dev_from_bytes(&device),
            Event::TrancheTargetDevice { device } => {
                feedback.current.target_device = dev_from_bytes(&device);
            }
            Event::TrancheFlags { flags } => {
                feedback.current.flags = flags.into();
            }
            Event::TrancheFormats { indices } => {
                for index in indices.as_chunks::<2>().0 {
                    let index = u16::from_ne_bytes([index[0], index[1]]) as usize;
                    feedback.current.formats.push(feedback.table[index]);
                }
            }
            Event::TrancheDone => {
                let tranche = std::mem::take(&mut feedback.current);
                feedback.tranches.push(tranche);
            }
            Event::Done => feedback.done = true,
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
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            let (w, h) = state.toplevel_size;
            state.configures.push((xdg_surface.clone(), serial, w, h));
        }
    }
}

impl Dispatch<XdgToplevel, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_toplevel::Event::Configure { width, height, .. } = event {
            state.toplevel_size = (width, height);
        }
    }
}

delegate_noop!(ClientState: ignore WlCompositor);
delegate_noop!(ClientState: ignore WlSurface);
delegate_noop!(ClientState: ignore ZwpLinuxDmabufV1);
delegate_noop!(ClientState: ignore WpLinuxDrmSyncobjManagerV1);
delegate_noop!(ClientState: ignore WpLinuxDrmSyncobjSurfaceV1);
delegate_noop!(ClientState: ignore WpLinuxDrmSyncobjTimelineV1);
