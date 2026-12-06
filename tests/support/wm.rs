//! A minimal window manager for the scenario tests.
//!
//! It speaks `limen_window_management_v1` from the test thread: the harness
//! pumps its connection after every turn of the compositor's event loop, so
//! a test decides exactly when the window manager reads events and answers.
//! What it does in an update is up to the test: a [`Policy`] closure runs on
//! every `update_start`, and the update is finished after it unless
//! `auto_finish` is off.
//!
//! Nothing here blocks: the compositor runs on the same thread, so even the
//! registry is read through [`TestWm::pump`] (a `sync` callback says when
//! the list of globals is complete, then the globals are bound).
//!
//! The window manager also binds `limen_material_manager_v1` when limen has
//! it, so its own surfaces (decorations, shell surfaces) can have glass, as
//! the desktop's window frames and panels will.

use std::{
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::Path,
};

use limen_protocols::materials::client::{
    limen_material_manager_v1::{self, LimenMaterialManagerV1},
    limen_material_region_v1::{self, LimenMaterialRegionV1},
    limen_surface_materials_v1::{self, LimenSurfaceMaterialsV1},
};
use limen_protocols::window_management::client::{
    limen_decoration_v1::{self, LimenDecorationV1},
    limen_gesture_binding_v1::{self, LimenGestureBindingV1},
    limen_key_binding_v1::{self, LimenKeyBindingV1},
    limen_layer_v1::{self, LimenLayerV1},
    limen_node_v1::{self, LimenNodeV1},
    limen_output_v1::{self, LimenOutputV1},
    limen_pointer_binding_v1::{self, LimenPointerBindingV1},
    limen_seat_v1::{self, LimenSeatV1},
    limen_shell_surface_v1::{self, LimenShellSurfaceV1},
    limen_window_effects_v1::LimenWindowEffectsV1,
    limen_window_manager_v1::{self, LimenWindowManagerV1},
    limen_window_shader_v1::{self, LimenWindowShaderV1},
    limen_window_v1::{self, LimenWindowV1},
    limen_workspace_v1::{self, LimenWorkspaceV1},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::WaylandError,
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::{self, XdgPopup},
    xdg_positioner::{self, XdgPositioner},
    xdg_surface::{self, XdgSurface},
    xdg_wm_base::{self, XdgWmBase},
};

pub use limen_node_v1::Property;

/// What the window manager does on `update_start`.
pub type Policy = Box<dyn FnMut(&mut WmState, &QueueHandle<WmState>)>;

#[derive(Debug)]
pub struct WmWindow {
    pub object: LimenWindowV1,
    pub identifier: Option<String>,
    pub app_id: Option<String>,
    pub title: Option<String>,
    pub dimensions: Option<(i32, i32)>,
    /// Every `dimensions`: width, height and the proposal serial, in order.
    pub dimension_events: Vec<(i32, i32, u32)>,
    /// `current_node`: x, y, width, height, scale, opacity, shown.
    pub current: Option<(i32, i32, i32, i32, f64, f64, u32)>,
    /// `current_clip`: x, y, width, height and the four radii.
    pub current_clip: Option<(i32, i32, i32, i32, [f64; 4])>,
    /// `activation_requested` events, with whether a seat came with them.
    pub activation_requests: Vec<bool>,
    /// Every `fullscreen_requested`, with its output.
    pub fullscreen_requests: Vec<Option<LimenOutputV1>>,
    /// The last `urgent`.
    pub urgent: Option<u32>,
    /// `pid`: process, user and group id.
    pub pid: Option<(i32, u32, u32)>,
    pub closed: bool,
    pub node: Option<LimenNodeV1>,
    /// Its effects object (capability `window_effects`), made on first use.
    pub effects: Option<LimenWindowEffectsV1>,
}

#[derive(Debug)]
pub struct WmOutput {
    pub object: LimenOutputV1,
    pub wl_output: Option<u32>,
    pub name: Option<String>,
    /// make, model, serial number
    pub identity: Option<[Option<String>; 3]>,
    pub geometry: Option<(i32, i32, i32, i32)>,
    pub usable_area: Option<(i32, i32, i32, i32)>,
    pub scale: Option<f64>,
    /// The last `scale` as sent, in 120ths.
    pub scale_120: Option<u32>,
    /// The last `primary`.
    pub primary: Option<u32>,
    /// `removed` came.
    pub removed: bool,
}

#[derive(Debug)]
pub struct WmLayer {
    pub object: LimenLayerV1,
    /// The output object it is on (`output`).
    pub output: Option<LimenOutputV1>,
    pub namespace: Option<String>,
    pub layer: Option<u32>,
    pub geometry: Option<(i32, i32, i32, i32)>,
    pub closed: bool,
}

#[derive(Debug)]
pub struct WmSeat {
    pub object: LimenSeatV1,
    pub wl_seat: Option<u32>,
    /// `focused_window`, once it came.
    pub focused_window: Option<Option<LimenWindowV1>>,
    /// Every `pointer_window`, in order.
    pub pointer_windows: Vec<Option<LimenWindowV1>>,
    /// Every `pointer_region` (region, block bits), in order.
    pub pointer_regions: Vec<(u32, u32)>,
}

#[derive(Debug)]
pub struct WmKeyBinding {
    pub object: LimenKeyBindingV1,
    pub pressed: u32,
    pub released: u32,
}

#[derive(Debug)]
pub struct WmPointerBinding {
    pub object: LimenPointerBindingV1,
    pub pressed: u32,
    pub released: u32,
    /// What the last `pressed` said: the window under the pointer, x, y.
    pub pressed_on: Option<(Option<LimenWindowV1>, f64, f64)>,
}

/// A gesture binding and what it heard.
#[derive(Debug)]
pub struct WmGestureBinding {
    pub object: LimenGestureBindingV1,
    /// Every `begin`: the window under the pointer, x, y.
    pub begins: Vec<(Option<LimenWindowV1>, f64, f64)>,
    /// Every `update`: dx, dy, dx and dy without acceleration, scale,
    /// rotation.
    pub updates: Vec<[f64; 6]>,
    /// Every `end`: cancelled, velocity x and y.
    pub ends: Vec<(u32, f64, f64)>,
}

/// The window manager's view of the world.
pub struct WmState {
    pub registry: WlRegistry,
    /// Globals as (name, interface, version).
    pub globals: Vec<(u32, String, u32)>,
    pub registry_done: bool,
    /// Bind the window-management globals once the registry is read.
    bind: bool,
    pub manager: Option<LimenWindowManagerV1>,
    /// The version the manager is bound at: the revision, or another to act
    /// as a window manager of another revision.
    pub manager_version: u32,
    /// `capabilities` (revision 6), as bits.
    pub capabilities: Option<u32>,
    /// The serial of the last `propose_size` made through [`WmState::propose`].
    pub last_proposal: u32,
    pub compositor: Option<WlCompositor>,
    pub shm: Option<WlShm>,
    pub materials: Option<LimenMaterialManagerV1>,
    pub wm_base: Option<XdgWmBase>,
    /// Popups waiting for their first configure, with the buffer they
    /// commit then.
    pub popups_pending: Vec<(XdgSurface, WlSurface, WlBuffer)>,
    /// Every `xdg_popup.configure`: x, y, width, height.
    pub popup_configures: Vec<(i32, i32, i32, i32)>,
    pub windows: Vec<WmWindow>,
    pub outputs: Vec<WmOutput>,
    pub seats: Vec<WmSeat>,
    pub layers: Vec<WmLayer>,
    pub key_bindings: Vec<WmKeyBinding>,
    pub pointer_bindings: Vec<WmPointerBinding>,
    pub gesture_bindings: Vec<WmGestureBinding>,
    /// `keyboard_layouts`/`keyboard_layout_name`: the names, and the last
    /// `keyboard_layout`.
    pub keyboard_layouts: Vec<String>,
    pub keyboard_layout: Option<u32>,
    /// Every `keyboard_locks` (revision 5), in order.
    pub keyboard_locks: Vec<u32>,
    /// Every `switch_toggled` (revision 5) as (kind, state), in order.
    pub switches: Vec<(u32, u32)>,
    /// Nodes that got `direct_started`, with the position.
    pub direct_started: Vec<(f64, f64)>,
    /// The last `pointer_op_motion` and `pointer_op_release` of a seat.
    pub pointer_op_motion: Option<(f64, f64)>,
    pub pointer_op_release: Option<(f64, f64)>,
    pub pointer_position: Option<(f64, f64)>,
    pub in_update: bool,
    pub updates: u32,
    /// Every event, as text, in order.
    pub log: Vec<String>,
    pub policy: Option<Policy>,
    pub auto_finish: bool,
    /// Frame callbacks of the window manager's own surfaces that were done
    /// (asked for with `Tag` as their user data).
    pub frame_callbacks: u32,
}

/// User data of objects the window manager creates.
#[derive(Debug, Clone, Copy)]
pub struct Tag;

pub struct TestWm {
    pub conn: Connection,
    pub queue: EventQueue<WmState>,
    pub state: WmState,
}

impl TestWm {
    /// Connects to limen's window-manager socket; the manager is bound once
    /// [`Self::pump`] has read the registry (see [`Self::is_bound`]).
    pub fn connect(socket: &Path) -> Result<Self, String> {
        Self::connect_with(socket, true)
    }

    /// Connects as a window manager of another revision: binds the manager
    /// at `version` (1 for the revisions before the sixth).
    #[allow(dead_code, reason = "used by the window-management scenarios only")]
    pub fn connect_at_version(socket: &Path, version: u32) -> Result<Self, String> {
        let mut wm = Self::connect_with(socket, true)?;
        wm.state.manager_version = version;
        Ok(wm)
    }

    /// Connects and only reads the registry (to look at the globals).
    pub fn connect_registry_only(socket: &Path) -> Result<Self, String> {
        Self::connect_with(socket, false)
    }

    fn connect_with(socket: &Path, bind: bool) -> Result<Self, String> {
        let stream = UnixStream::connect(socket).map_err(|e| format!("connect: {e}"))?;
        Self::from_stream(stream, bind)
    }

    /// A window manager on a connected socket (one the launcher handed to
    /// the compositor, `protocol::launcher`).
    pub fn from_stream(stream: UnixStream, bind: bool) -> Result<Self, String> {
        let conn = Connection::from_socket(stream).map_err(|e| format!("connection: {e}"))?;
        let queue = conn.new_event_queue::<WmState>();
        let qh = queue.handle();
        let display = conn.display();
        let registry = display.get_registry(&qh, ());
        display.sync(&qh, ());
        conn.flush().map_err(|e| format!("flush: {e}"))?;
        Ok(Self {
            conn,
            queue,
            state: WmState {
                registry,
                globals: Vec::new(),
                registry_done: false,
                bind,
                manager: None,
                manager_version: limen_protocols::window_management::REVISION,
                capabilities: None,
                last_proposal: 0,
                compositor: None,
                shm: None,
                materials: None,
                wm_base: None,
                popups_pending: Vec::new(),
                popup_configures: Vec::new(),
                windows: Vec::new(),
                outputs: Vec::new(),
                seats: Vec::new(),
                layers: Vec::new(),
                key_bindings: Vec::new(),
                pointer_bindings: Vec::new(),
                gesture_bindings: Vec::new(),
                keyboard_layouts: Vec::new(),
                keyboard_layout: None,
                keyboard_locks: Vec::new(),
                switches: Vec::new(),
                direct_started: Vec::new(),
                pointer_op_motion: None,
                pointer_op_release: None,
                pointer_position: None,
                in_update: false,
                updates: 0,
                log: Vec::new(),
                policy: None,
                auto_finish: true,
                frame_callbacks: 0,
            },
        })
    }

    pub fn qh(&self) -> QueueHandle<WmState> {
        self.queue.handle()
    }

    /// The manager is bound.
    pub fn is_bound(&self) -> bool {
        self.state.manager.is_some()
    }

    pub fn has_global(&self, interface: &str) -> bool {
        self.state.globals.iter().any(|(_, i, _)| i == interface)
    }

    fn bind_globals(&mut self) {
        let qh = self.queue.handle();
        let state = &mut self.state;
        let find = |interface: &str| {
            state
                .globals
                .iter()
                .find(|(_, i, _)| i == interface)
                .map(|(name, _, version)| (*name, *version))
        };
        let manager = find("limen_window_manager_v1");
        let compositor = find("wl_compositor");
        let shm = find("wl_shm");
        let materials = find("limen_material_manager_v1");
        let wm_base = find("xdg_wm_base");
        if let Some((name, _)) = manager {
            state.manager = Some(state.registry.bind(name, state.manager_version, &qh, ()));
        }
        if let Some((name, version)) = compositor {
            state.compositor = Some(state.registry.bind(name, version.min(6), &qh, ()));
        }
        if let Some((name, _)) = shm {
            state.shm = Some(state.registry.bind(name, 1, &qh, ()));
        }
        if let Some((name, version)) = materials {
            let version = version.min(limen_protocols::materials::VERSION);
            state.materials = Some(state.registry.bind(name, version, &qh, ()));
        }
        if let Some((name, _)) = wm_base {
            state.wm_base = Some(state.registry.bind(name, 1, &qh, ()));
        }
    }

    /// Reads and handles whatever arrived, without blocking, and sends what
    /// the handlers asked for. Errors (a protocol error, limen gone) are
    /// returned; `conn.protocol_error()` tells which.
    pub fn pump(&mut self) -> Result<(), String> {
        self.queue.flush().map_err(|e| format!("flush: {e}"))?;
        if let Some(guard) = self.queue.prepare_read() {
            let readable = {
                let fd = guard.connection_fd();
                let mut fds = [rustix::event::PollFd::new(
                    &fd,
                    rustix::event::PollFlags::IN,
                )];
                let zero = rustix::event::Timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                };
                rustix::event::poll(&mut fds, Some(&zero)).is_ok_and(|n| n > 0)
            };
            if readable {
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(e)) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(format!("read: {e}")),
                }
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|e| format!("dispatch: {e}"))?;
        if self.state.registry_done && self.state.bind && self.state.manager.is_none() {
            self.state.bind = false;
            self.bind_globals();
        }
        self.queue.flush().map_err(|e| format!("flush: {e}"))?;
        Ok(())
    }

    /// Asks for an update (`update_dirty`).
    pub fn request_update(&mut self) {
        self.state.manager().update_dirty();
        let _ = self.queue.flush();
    }

    /// Finishes the update in progress (for tests with `auto_finish` off).
    pub fn finish_update(&mut self) {
        assert!(self.state.in_update, "no update in progress");
        self.state.manager().update_finish();
        self.state.in_update = false;
        let _ = self.queue.flush();
    }
}

impl WmState {
    pub fn manager(&self) -> &LimenWindowManagerV1 {
        self.manager.as_ref().expect("the manager is not bound yet")
    }

    pub fn window_index(&self, app_id: &str) -> Option<usize> {
        self.windows
            .iter()
            .position(|w| !w.closed && w.app_id.as_deref() == Some(app_id))
    }

    pub fn window(&self, app_id: &str) -> &WmWindow {
        let index = self
            .window_index(app_id)
            .unwrap_or_else(|| panic!("the window manager knows no window {app_id}"));
        &self.windows[index]
    }

    /// The node of a window, made on first use with instant motion.
    pub fn node(&mut self, index: usize, qh: &QueueHandle<WmState>) -> LimenNodeV1 {
        let window = &mut self.windows[index];
        window
            .node
            .get_or_insert_with(|| {
                let node = window.object.get_node(qh, Tag);
                node.set_motion_instant(Property::all());
                node
            })
            .clone()
    }

    /// The effects object of window `index`, made on first use.
    #[allow(dead_code)]
    pub fn effects(&mut self, index: usize, qh: &QueueHandle<WmState>) -> LimenWindowEffectsV1 {
        let window = &mut self.windows[index];
        window
            .effects
            .get_or_insert_with(|| window.object.get_effects(qh, ()))
            .clone()
    }

    /// Places a window: position and proposed size.
    pub fn place(&mut self, app_id: &str, qh: &QueueHandle<WmState>, rect: (i32, i32, i32, i32)) {
        let Some(index) = self.window_index(app_id) else {
            return;
        };
        let node = self.node(index, qh);
        node.set_position(rect.0, rect.1);
        self.propose(index, rect.2, rect.3);
    }

    /// Proposes a size to window `index` with the next serial (1, 2, ...);
    /// returns the serial.
    pub fn propose(&mut self, index: usize, width: i32, height: i32) -> u32 {
        self.last_proposal += 1;
        self.windows[index]
            .object
            .propose_size(width, height, self.last_proposal);
        self.last_proposal
    }

    /// Makes a surface with a solid buffer of `size` (sRGB `rgb`, opaque).
    pub fn solid_surface(
        &self,
        qh: &QueueHandle<WmState>,
        size: (i32, i32),
        rgb: [u8; 3],
    ) -> (WlSurface, WlBuffer) {
        let surface = self.compositor.as_ref().unwrap().create_surface(qh, Tag);
        let buffer = self.solid_buffer(qh, size, rgb);
        (surface, buffer)
    }

    pub fn solid_buffer(
        &self,
        qh: &QueueHandle<WmState>,
        size: (i32, i32),
        rgb: [u8; 3],
    ) -> WlBuffer {
        self.buffer(qh, size, [rgb[0], rgb[1], rgb[2], 255])
    }

    /// A buffer of `size` in one sRGB colour with straight alpha `rgba[3]`
    /// (`Argb8888` unless opaque); alpha 0 gives a transparent surface, for
    /// glass.
    pub fn buffer(&self, qh: &QueueHandle<WmState>, size: (i32, i32), rgba: [u8; 4]) -> WlBuffer {
        let (w, h) = size;
        let stride = w * 4;
        let len = (stride * h) as usize;
        let fd: OwnedFd = rustix::fs::memfd_create("test-wm", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd_create");
        let mut file = std::fs::File::from(fd);
        let a = rgba[3];
        let premultiply = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
        let pixel = [
            premultiply(rgba[2]),
            premultiply(rgba[1]),
            premultiply(rgba[0]),
            a,
        ];
        let data: Vec<u8> = pixel.iter().copied().cycle().take(len).collect();
        std::io::Write::write_all(&mut file, &data).expect("writing the buffer");
        let pool = self
            .shm
            .as_ref()
            .unwrap()
            .create_pool(file.as_fd(), len as i32, qh, Tag);
        let format = if a == 255 {
            wl_shm::Format::Xrgb8888
        } else {
            wl_shm::Format::Argb8888
        };
        let buffer = pool.create_buffer(0, w, h, stride, format, qh, Tag);
        pool.destroy();
        buffer
    }

    /// An xdg_popup of `size` in one opaque colour, made without a parent:
    /// `parent` gives it one (a decoration's or shell surface's
    /// `get_popup`). Placed below-right of the anchor point `anchor` (an
    /// anchor rectangle of 1x1 there) in the parent's coordinates. It is
    /// committed at once and gets its buffer with its first configure.
    #[allow(dead_code, reason = "used by the popup tests only")]
    pub fn popup(
        &mut self,
        qh: &QueueHandle<WmState>,
        size: (i32, i32),
        anchor: (i32, i32),
        rgb: [u8; 3],
        parent: impl FnOnce(&XdgPopup),
    ) -> XdgPopup {
        let wm_base = self.wm_base.as_ref().expect("limen has no xdg_wm_base");
        let surface = self.compositor.as_ref().unwrap().create_surface(qh, Tag);
        let xdg_surface = wm_base.get_xdg_surface(&surface, qh, Tag);
        let positioner = wm_base.create_positioner(qh, ());
        positioner.set_size(size.0, size.1);
        positioner.set_anchor_rect(anchor.0, anchor.1, 1, 1);
        positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        let popup = xdg_surface.get_popup(None, &positioner, qh, Tag);
        positioner.destroy();
        parent(&popup);
        surface.commit();
        let buffer = self.solid_buffer(qh, size, rgb);
        self.popups_pending.push((xdg_surface, surface, buffer));
        popup
    }

    /// Gives `surface` a material object with one region per `glass`, bottom
    /// to top; the regions apply with the surface's next commit.
    #[allow(dead_code, reason = "used by the materials tests only")]
    pub fn glass(
        &self,
        qh: &QueueHandle<WmState>,
        surface: &WlSurface,
        glass: &[Glass],
    ) -> (LimenSurfaceMaterialsV1, Vec<LimenMaterialRegionV1>) {
        let manager = self
            .materials
            .as_ref()
            .expect("limen has no limen_material_manager_v1");
        let materials = manager.get_surface_materials(surface, qh, Tag);
        let regions = glass
            .iter()
            .map(|g| {
                let region = materials.get_region(qh, Tag);
                g.apply(&region);
                region
            })
            .collect();
        (materials, regions)
    }
}

/// A glass region for [`WmState::glass`]: a rounded rectangle in surface
/// coordinates, a blur, an optional tint, refraction and rim light.
#[allow(dead_code, reason = "used by the materials tests only")]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Glass {
    pub rect: (f64, f64, f64, f64),
    pub radius: f64,
    pub opacity: f64,
    pub blur: f64,
    /// sRGB colour (straight alpha) and amount.
    pub tint: Option<([u8; 4], f64)>,
    /// Depth and band width; zero for none.
    pub refraction: (f64, f64),
    /// Intensity and width; zero for none.
    pub rim: (f64, f64),
}

#[allow(dead_code, reason = "used by the materials tests only")]
impl Glass {
    pub fn new(rect: (i32, i32, i32, i32), blur: f64) -> Self {
        let (x, y, w, h) = rect;
        Self {
            rect: (f64::from(x), f64::from(y), f64::from(w), f64::from(h)),
            radius: 0.0,
            opacity: 1.0,
            blur,
            tint: None,
            refraction: (0.0, 0.0),
            rim: (0.0, 0.0),
        }
    }

    pub fn apply(&self, region: &LimenMaterialRegionV1) {
        let (x, y, w, h) = self.rect;
        let r = self.radius;
        region.set_rounded_rect(x, y, w, h, r, r, r, r);
        if self.opacity != 1.0 {
            region.set_opacity(self.opacity);
        }
        region.set_blur(self.blur);
        if let Some((c, amount)) = self.tint {
            let channel = |c: u8| u32::from(c) * 0x0101_0101;
            region.set_tint(
                channel(c[0]),
                channel(c[1]),
                channel(c[2]),
                channel(c[3]),
                amount,
            );
        }
        region.set_refraction(self.refraction.0, self.refraction.1);
        region.set_rim_light(self.rim.0, self.rim.1);
    }
}

impl Dispatch<WlRegistry, ()> for WmState {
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
                state.globals.retain(|(n, _, _)| *n != name)
            }
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for WmState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.registry_done = true;
        }
    }
}

impl Dispatch<WlCallback, Tag> for WmState {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            state.frame_callbacks += 1;
        }
    }
}

impl Dispatch<LimenWindowManagerV1, ()> for WmState {
    fn event(
        state: &mut Self,
        manager: &LimenWindowManagerV1,
        event: limen_window_manager_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        use limen_window_manager_v1::Event;
        match event {
            Event::Window { id } => {
                state.log.push("window".into());
                state.windows.push(WmWindow {
                    object: id,
                    identifier: None,
                    app_id: None,
                    title: None,
                    dimensions: None,
                    dimension_events: Vec::new(),
                    current: None,
                    current_clip: None,
                    activation_requests: Vec::new(),
                    fullscreen_requests: Vec::new(),
                    urgent: None,
                    pid: None,
                    closed: false,
                    node: None,
                    effects: None,
                });
            }
            Event::Output { id } => {
                state.log.push("output".into());
                state.outputs.push(WmOutput {
                    object: id,
                    wl_output: None,
                    name: None,
                    identity: None,
                    geometry: None,
                    usable_area: None,
                    scale: None,
                    scale_120: None,
                    primary: None,
                    removed: false,
                });
            }
            Event::Seat { id } => {
                state.log.push("seat".into());
                state.seats.push(WmSeat {
                    object: id,
                    wl_seat: None,
                    focused_window: None,
                    pointer_windows: Vec::new(),
                    pointer_regions: Vec::new(),
                });
            }
            Event::Layer { id } => {
                state.log.push("layer".into());
                state.layers.push(WmLayer {
                    object: id,
                    output: None,
                    namespace: None,
                    layer: None,
                    geometry: None,
                    closed: false,
                });
            }
            Event::UpdateStart => {
                state.log.push("update_start".into());
                assert!(!state.in_update, "update_start inside an update");
                state.in_update = true;
                state.updates += 1;
                if let Some(mut policy) = state.policy.take() {
                    policy(state, qh);
                    state.policy = Some(policy);
                }
                if state.auto_finish {
                    manager.update_finish();
                    state.in_update = false;
                }
            }
            Event::Finished => state.log.push("finished".into()),
            Event::Capabilities { capabilities } => {
                state.log.push("capabilities".into());
                state.capabilities = Some(wire(capabilities));
            }
            other => state.log.push(format!("{other:?}")),
        }
    }

    wayland_client::event_created_child!(WmState, LimenWindowManagerV1, [
        limen_window_manager_v1::EVT_WINDOW_OPCODE => (LimenWindowV1, ()),
        limen_window_manager_v1::EVT_OUTPUT_OPCODE => (LimenOutputV1, ()),
        limen_window_manager_v1::EVT_SEAT_OPCODE => (LimenSeatV1, ()),
        limen_window_manager_v1::EVT_LAYER_OPCODE => (LimenLayerV1, ()),
    ]);
}

impl Dispatch<LimenWindowV1, ()> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenWindowV1,
        event: limen_window_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use limen_window_v1::Event;
        state.log.push(format!("window {event:?}"));
        let Some(window) = state.windows.iter_mut().find(|w| &w.object == object) else {
            return;
        };
        match event {
            Event::Identifier { identifier } => window.identifier = Some(identifier),
            Event::AppId { app_id } => window.app_id = app_id,
            Event::Title { title } => window.title = title,
            Event::Dimensions {
                width,
                height,
                serial,
            } => {
                window.dimensions = Some((width, height));
                window.dimension_events.push((width, height, serial));
            }
            Event::CurrentNode {
                x,
                y,
                width,
                height,
                scale,
                opacity,
                shown,
            } => window.current = Some((x, y, width, height, scale, opacity, shown)),
            Event::CurrentClip {
                x,
                y,
                width,
                height,
                radius_top_left,
                radius_top_right,
                radius_bottom_right,
                radius_bottom_left,
            } => {
                window.current_clip = Some((
                    x,
                    y,
                    width,
                    height,
                    [
                        radius_top_left,
                        radius_top_right,
                        radius_bottom_right,
                        radius_bottom_left,
                    ],
                ))
            }
            Event::ActivationRequested { seat } => window.activation_requests.push(seat.is_some()),
            Event::FullscreenRequested { output } => window.fullscreen_requests.push(output),
            Event::Urgent { urgent } => window.urgent = Some(urgent),
            Event::Pid { pid, uid, gid } => window.pid = Some((pid, uid, gid)),
            Event::Closed => window.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<LimenOutputV1, ()> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenOutputV1,
        event: limen_output_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use limen_output_v1::Event;
        state.log.push(format!("output {event:?}"));
        let Some(output) = state.outputs.iter_mut().find(|o| &o.object == object) else {
            return;
        };
        match event {
            Event::WlOutput { name } => output.wl_output = Some(name),
            Event::Name { name } => output.name = Some(name),
            Event::Identity {
                make,
                model,
                serial_number,
            } => output.identity = Some([make, model, serial_number]),
            Event::Geometry {
                x,
                y,
                width,
                height,
            } => output.geometry = Some((x, y, width, height)),
            Event::UsableArea {
                x,
                y,
                width,
                height,
            } => output.usable_area = Some((x, y, width, height)),
            Event::Scale { scale } => {
                output.scale_120 = Some(scale);
                output.scale = Some(f64::from(scale) / 120.0);
            }
            Event::Primary { primary } => output.primary = Some(primary),
            Event::Removed => output.removed = true,
            _ => {}
        }
    }
}

impl Dispatch<LimenLayerV1, ()> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenLayerV1,
        event: limen_layer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use limen_layer_v1::Event;
        state.log.push(format!("layer {event:?}"));
        let Some(layer) = state.layers.iter_mut().find(|l| &l.object == object) else {
            return;
        };
        match event {
            Event::Namespace { namespace } => layer.namespace = Some(namespace),
            Event::Output { output } => layer.output = Some(output),
            Event::Layer { layer: l } => layer.layer = Some(u32::from(l)),
            Event::Geometry {
                x,
                y,
                width,
                height,
            } => layer.geometry = Some((x, y, width, height)),
            Event::Closed => layer.closed = true,
            _ => {}
        }
    }
}

/// An enum argument's value on the wire.
fn wire<T: Into<u32>>(value: wayland_client::WEnum<T>) -> u32 {
    match value {
        wayland_client::WEnum::Value(v) => v.into(),
        wayland_client::WEnum::Unknown(v) => v,
    }
}

impl Dispatch<LimenSeatV1, ()> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenSeatV1,
        event: limen_seat_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use limen_seat_v1::Event;
        state.log.push(format!("seat {event:?}"));
        match event {
            Event::WlSeat { name } => {
                if let Some(seat) = state.seats.iter_mut().find(|s| &s.object == object) {
                    seat.wl_seat = Some(name);
                }
            }
            Event::FocusedWindow { window } => {
                if let Some(seat) = state.seats.iter_mut().find(|s| &s.object == object) {
                    seat.focused_window = Some(window);
                }
            }
            Event::PointerWindow { window } => {
                if let Some(seat) = state.seats.iter_mut().find(|s| &s.object == object) {
                    seat.pointer_windows.push(window);
                }
            }
            Event::PointerRegion { region, block } => {
                if let Some(seat) = state.seats.iter_mut().find(|s| &s.object == object) {
                    seat.pointer_regions.push((region, wire(block)));
                }
            }
            Event::PointerOpMotion { dx, dy } => state.pointer_op_motion = Some((dx, dy)),
            Event::PointerOpRelease {
                velocity_x,
                velocity_y,
            } => state.pointer_op_release = Some((velocity_x, velocity_y)),
            Event::PointerPosition { x, y } => state.pointer_position = Some((x, y)),
            Event::KeyboardLayouts { .. } => state.keyboard_layouts.clear(),
            Event::KeyboardLayoutName { name, .. } => state.keyboard_layouts.push(name),
            Event::KeyboardLayout { index } => state.keyboard_layout = Some(index),
            Event::KeyboardLocks { locks } => state.keyboard_locks.push(wire(locks)),
            Event::SwitchToggled { kind, state: on } => {
                state.switches.push((wire(kind), wire(on)));
            }
            _ => {}
        }
    }
}

impl Dispatch<LimenKeyBindingV1, Tag> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenKeyBindingV1,
        event: limen_key_binding_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(format!("key binding {event:?}"));
        let Some(binding) = state.key_bindings.iter_mut().find(|b| &b.object == object) else {
            return;
        };
        match event {
            limen_key_binding_v1::Event::Pressed => binding.pressed += 1,
            limen_key_binding_v1::Event::Released => binding.released += 1,
            _ => {}
        }
    }
}

impl Dispatch<LimenPointerBindingV1, Tag> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenPointerBindingV1,
        event: limen_pointer_binding_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(format!("pointer binding {event:?}"));
        let Some(binding) = state
            .pointer_bindings
            .iter_mut()
            .find(|b| &b.object == object)
        else {
            return;
        };
        match event {
            limen_pointer_binding_v1::Event::Pressed { window, x, y } => {
                binding.pressed += 1;
                binding.pressed_on = Some((window, x, y));
            }
            limen_pointer_binding_v1::Event::Released => binding.released += 1,
            _ => {}
        }
    }
}

impl Dispatch<LimenGestureBindingV1, Tag> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenGestureBindingV1,
        event: limen_gesture_binding_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(format!("gesture binding {event:?}"));
        let Some(binding) = state
            .gesture_bindings
            .iter_mut()
            .find(|b| &b.object == object)
        else {
            return;
        };
        match event {
            limen_gesture_binding_v1::Event::Begin { window, x, y } => {
                binding.begins.push((window, x, y))
            }
            limen_gesture_binding_v1::Event::Update {
                dx,
                dy,
                dx_unaccelerated,
                dy_unaccelerated,
                scale,
                rotation,
            } => {
                binding
                    .updates
                    .push([dx, dy, dx_unaccelerated, dy_unaccelerated, scale, rotation])
            }
            limen_gesture_binding_v1::Event::End {
                cancelled,
                velocity_x,
                velocity_y,
            } => binding.ends.push((cancelled, velocity_x, velocity_y)),
            _ => {}
        }
    }
}

impl Dispatch<LimenNodeV1, Tag> for WmState {
    fn event(
        state: &mut Self,
        _: &LimenNodeV1,
        event: limen_node_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(format!("node {event:?}"));
        if let limen_node_v1::Event::DirectStarted { x, y } = event {
            state.direct_started.push((x, y));
        }
    }
}

wayland_client::delegate_noop!(WmState: ignore LimenWindowEffectsV1);

/// Window shaders' answers go to the log: `shader ready`, `shader failed
/// MESSAGE`.
impl Dispatch<LimenWindowShaderV1, Tag> for WmState {
    fn event(
        state: &mut Self,
        _: &LimenWindowShaderV1,
        event: limen_window_shader_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            limen_window_shader_v1::Event::Ready => state.log.push("shader ready".into()),
            limen_window_shader_v1::Event::Failed { message } => {
                state.log.push(format!("shader failed {message}"))
            }
            _ => {}
        }
    }
}

impl WmState {
    /// A window shader from `source`, through a memfd.
    #[allow(dead_code)]
    pub fn window_shader(
        &self,
        qh: &QueueHandle<WmState>,
        source: &str,
        animated: bool,
    ) -> LimenWindowShaderV1 {
        use std::io::Write;
        let fd = rustix::fs::memfd_create("window-shader", rustix::fs::MemfdFlags::CLOEXEC)
            .expect("memfd");
        let mut file = std::fs::File::from(fd);
        file.write_all(source.as_bytes()).unwrap();
        let flags = if animated {
            limen_window_manager_v1::WindowShaderFlags::Animated
        } else {
            limen_window_manager_v1::WindowShaderFlags::None
        };
        self.manager.as_ref().unwrap().create_window_shader(
            std::os::fd::AsFd::as_fd(&file),
            source.len() as u32,
            flags,
            qh,
            Tag,
        )
    }
}

impl Dispatch<WlBuffer, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wl_buffer::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(WmState: ignore WlCompositor);

impl Dispatch<LimenMaterialManagerV1, ()> for WmState {
    fn event(
        _: &mut Self,
        _: &LimenMaterialManagerV1,
        _: limen_material_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // `contrast`; tests of it live in the materials protocol tests.
    }
}

impl Dispatch<LimenSurfaceMaterialsV1, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &LimenSurfaceMaterialsV1,
        _: limen_surface_materials_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<LimenMaterialRegionV1, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &LimenMaterialRegionV1,
        _: limen_material_region_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
wayland_client::delegate_noop!(WmState: ignore WlShm);

impl Dispatch<WlSurface, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &WlSurface,
        _: <WlSurface as Proxy>::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlShmPool, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &WlShmPool,
        _: <WlShmPool as Proxy>::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<LimenShellSurfaceV1, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &LimenShellSurfaceV1,
        _: limen_shell_surface_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// A workspace the window manager describes (`get_workspace`): what
/// clients ask of it goes to the log as `workspace N Event`, N its
/// protocol id.
impl Dispatch<LimenWorkspaceV1, Tag> for WmState {
    fn event(
        state: &mut Self,
        object: &LimenWorkspaceV1,
        event: limen_workspace_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state
            .log
            .push(format!("workspace {} {event:?}", object.id().protocol_id()));
    }
}

impl Dispatch<LimenDecorationV1, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &LimenDecorationV1,
        _: limen_decoration_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for WmState {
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

impl Dispatch<XdgSurface, Tag> for WmState {
    fn event(
        state: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            if let Some(index) = state
                .popups_pending
                .iter()
                .position(|(x, _, _)| x == xdg_surface)
            {
                let (_, surface, buffer) = state.popups_pending.remove(index);
                surface.attach(Some(&buffer), 0, 0);
                surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
                surface.commit();
            }
        }
    }
}

impl Dispatch<XdgPopup, Tag> for WmState {
    fn event(
        state: &mut Self,
        _: &XdgPopup,
        event: xdg_popup::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_popup::Event::Configure {
            x,
            y,
            width,
            height,
        } = event
        {
            state.popup_configures.push((x, y, width, height));
        }
    }
}

wayland_client::delegate_noop!(WmState: ignore XdgPositioner);
