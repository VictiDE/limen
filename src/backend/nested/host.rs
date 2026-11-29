//! The connection to the host compositor: its globals, limen's window
//! there (one `xdg_toplevel`), the host seat. Events are collected as
//! [`HostEvent`]s while the queue is dispatched and handled afterwards with
//! the whole compositor at hand (see `mod.rs`).

use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    time::{Duration, Instant},
};

use anyhow::Context;
use smithay::backend::input::AxisSource;
use wayland_client::{
    Connection, Dispatch, DispatchError, EventQueue, Proxy, QueueHandle, WEnum,
    backend::WaylandError,
    delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_pointer::{self, WlPointer},
        wl_region::WlRegion,
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::WlShm,
        wl_shm_pool::WlShmPool,
        wl_surface::{self, WlSurface},
    },
};
use wayland_protocols::{
    wp::{
        cursor_shape::v1::client::{
            wp_cursor_shape_device_v1::WpCursorShapeDeviceV1,
            wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
        },
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
            wp_fractional_scale_v1::{self, WpFractionalScaleV1},
        },
        keyboard_shortcuts_inhibit::zv1::client::{
            zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
            zwp_keyboard_shortcuts_inhibitor_v1::{self, ZwpKeyboardShortcutsInhibitorV1},
        },
        linux_dmabuf::zv1::client::{
            zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
            zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
        },
        pointer_constraints::zv1::client::{
            zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
            zwp_pointer_constraints_v1::ZwpPointerConstraintsV1,
        },
        presentation_time::client::{
            wp_presentation::{self, WpPresentation},
            wp_presentation_feedback::{self, WpPresentationFeedback},
        },
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::{
        decoration::zv1::client::{
            zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
            zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
        },
        shell::client::{
            xdg_surface::{self, XdgSurface},
            xdg_toplevel::{self, XdgToplevel},
            xdg_wm_base::{self, XdgWmBase},
        },
    },
};

use super::input::AxisAccumulator;
use crate::input::InputEvent;

/// The window's title and app id on the host.
pub const APP_ID: &str = "limen";
pub const TITLE: &str = "limen";

/// What happened on the host since the last look.
#[derive(Debug, Clone, PartialEq)]
pub enum HostEvent {
    /// `xdg_surface.configure` with the toplevel's size (0 = ours to pick)
    /// and the bounds the host gave for sizes limen picks.
    Configure {
        size: (i32, i32),
        bounds: Option<(i32, i32)>,
        serial: u32,
        /// The `suspended` state (xdg-shell 6): the host shows the window
        /// nowhere and sends it no frame callbacks.
        suspended: bool,
    },
    /// The host asks the window to close.
    Close,
    /// The frame callback of the last presented frame.
    FrameDone,
    /// `wp_presentation_feedback.presented` of frame `id`.
    Presented {
        id: u64,
        /// In the host's presentation clock.
        time: Duration,
        refresh: Duration,
        seq: u64,
        flags: u32,
    },
    Discarded {
        id: u64,
    },
    /// `wp_fractional_scale_v1.preferred_scale`, in 120ths.
    PreferredScale(u32),
    /// `wl_surface.preferred_buffer_scale`.
    PreferredBufferScale(i32),
    Keymap(String),
    KeyboardEnter,
    KeyboardLeave,
    Key {
        code: u32,
        pressed: bool,
    },
    Modifiers {
        locked: u32,
        group: u32,
    },
    RepeatInfo {
        rate: i32,
        delay: i32,
    },
    PointerEnter {
        serial: u32,
        x: f64,
        y: f64,
    },
    PointerLeave,
    /// Motion, buttons, scrolling, in window-local logical pixels.
    Pointer(InputEvent),
    Confined(bool),
    ShortcutsInhibited(bool),
    /// The host is done with shm frame buffer `slot`.
    BufferReleased(usize),
}

/// User data of frame callbacks.
pub struct FrameTag;
/// User data of presentation feedback: the frame's id.
pub struct PresentTag(pub u64);
/// User data of the shm frame buffers: the slot.
pub struct SlotTag(pub usize);
/// User data of the cursor buffer.
pub struct CursorTag;

/// The host's globals and limen's objects there.
pub struct Host {
    pub compositor: WlCompositor,
    pub shm: Option<WlShm>,
    pub wm_base: XdgWmBase,
    pub seat: Option<WlSeat>,
    pub presentation: Option<WpPresentation>,
    /// The clock of `wp_presentation` (a `clockid_t`).
    pub presentation_clock: Option<u32>,
    pub viewporter: Option<WpViewporter>,
    pub fractional_manager: Option<WpFractionalScaleManagerV1>,
    pub decoration_manager: Option<ZxdgDecorationManagerV1>,
    pub constraints: Option<ZwpPointerConstraintsV1>,
    pub inhibit_manager: Option<ZwpKeyboardShortcutsInhibitManagerV1>,
    pub cursor_shape_manager: Option<WpCursorShapeManagerV1>,
    pub dmabuf: Option<ZwpLinuxDmabufV1>,
    /// The host's main device (`zwp_linux_dmabuf_feedback_v1.main_device`).
    pub main_device: Option<libc::dev_t>,
    dmabuf_feedback: Option<ZwpLinuxDmabufFeedbackV1>,

    pub surface: WlSurface,
    pub xdg_surface: XdgSurface,
    pub toplevel: XdgToplevel,
    pub decoration: Option<ZxdgToplevelDecorationV1>,
    pub viewport: Option<WpViewport>,
    pub fractional: Option<WpFractionalScaleV1>,

    pub keyboard: Option<WlKeyboard>,
    pub pointer: Option<WlPointer>,
    pub cursor_shape_device: Option<WpCursorShapeDeviceV1>,
    pointer_version: u32,

    /// The first configure came.
    pub configured: bool,
    pending_size: (i32, i32),
    pending_suspended: bool,
    bounds: Option<(i32, i32)>,
    axis: AxisAccumulator,
    pub events: Vec<HostEvent>,
}

impl Host {
    /// Connects to the compositor `WAYLAND_DISPLAY` names, binds the
    /// globals and makes the window. Its first configure comes later
    /// ([`wait_for_configure`]).
    pub fn connect() -> anyhow::Result<(Connection, EventQueue<Host>, Host)> {
        let conn = Connection::connect_to_env().map_err(|e| {
            let display = std::env::var("WAYLAND_DISPLAY").unwrap_or_default();
            anyhow::anyhow!(
                "cannot connect to the host compositor (WAYLAND_DISPLAY={display:?}): {e}. \
                 The nested backend runs inside another Wayland compositor."
            )
        })?;
        let (globals, queue): (GlobalList, EventQueue<Host>) =
            registry_queue_init(&conn).context("reading the host's globals")?;
        let qh = queue.handle();

        let compositor: WlCompositor = globals
            .bind(&qh, 4..=6, ())
            .context("the host has no wl_compositor (version 4 or later)")?;
        let wm_base: XdgWmBase = globals
            .bind(&qh, 1..=6, ())
            .context("the host has no xdg_wm_base")?;
        let shm: Option<WlShm> = globals.bind(&qh, 1..=1, ()).ok();
        let seat: Option<WlSeat> = globals.bind(&qh, 1..=8, ()).ok();
        let presentation: Option<WpPresentation> = globals.bind(&qh, 1..=1, ()).ok();
        let viewporter: Option<WpViewporter> = globals.bind(&qh, 1..=1, ()).ok();
        let fractional_manager: Option<WpFractionalScaleManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let decoration_manager: Option<ZxdgDecorationManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
        let constraints: Option<ZwpPointerConstraintsV1> = globals.bind(&qh, 1..=1, ()).ok();
        let inhibit_manager: Option<ZwpKeyboardShortcutsInhibitManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let cursor_shape_manager: Option<WpCursorShapeManagerV1> =
            globals.bind(&qh, 1..=1, ()).ok();
        let dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&qh, 4..=5, ()).ok();
        let dmabuf_feedback = dmabuf.as_ref().map(|d| d.get_default_feedback(&qh, ()));

        let surface = compositor.create_surface(&qh, ());
        let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, ());
        let toplevel = xdg_surface.get_toplevel(&qh, ());
        toplevel.set_title(TITLE.to_string());
        toplevel.set_app_id(APP_ID.to_string());
        toplevel.set_min_size(160, 120);
        let decoration = decoration_manager.as_ref().map(|m| {
            let d = m.get_toplevel_decoration(&toplevel, &qh, ());
            d.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
            d
        });
        // A fractional scale needs a viewport to give the buffer its
        // logical size.
        let (viewport, fractional) = match (&viewporter, &fractional_manager) {
            (Some(v), Some(f)) => (
                Some(v.get_viewport(&surface, &qh, ())),
                Some(f.get_fractional_scale(&surface, &qh, ())),
            ),
            (Some(v), None) => (Some(v.get_viewport(&surface, &qh, ())), None),
            _ => (None, None),
        };
        surface.commit();

        let host = Host {
            compositor,
            shm,
            wm_base,
            seat,
            presentation,
            presentation_clock: None,
            viewporter,
            fractional_manager,
            decoration_manager,
            constraints,
            inhibit_manager,
            cursor_shape_manager,
            dmabuf,
            main_device: None,
            dmabuf_feedback,
            surface,
            xdg_surface,
            toplevel,
            decoration,
            viewport,
            fractional,
            keyboard: None,
            pointer: None,
            cursor_shape_device: None,
            pointer_version: 0,
            configured: false,
            pending_size: (0, 0),
            pending_suspended: false,
            bounds: None,
            axis: AxisAccumulator::default(),
            events: Vec::new(),
        };
        Ok((conn, queue, host))
    }

    /// Which optional host protocols there are, for logs and the debug
    /// socket.
    pub fn protocols(&self) -> Vec<&'static str> {
        let mut list = Vec::new();
        let mut add = |present: bool, name: &'static str| {
            if present {
                list.push(name);
            }
        };
        add(self.shm.is_some(), "wl_shm");
        add(self.seat.is_some(), "wl_seat");
        add(self.presentation.is_some(), "wp_presentation");
        add(self.viewporter.is_some(), "wp_viewporter");
        add(self.fractional_manager.is_some(), "wp_fractional_scale_v1");
        add(self.decoration_manager.is_some(), "xdg_decoration");
        add(self.constraints.is_some(), "pointer_constraints");
        add(self.inhibit_manager.is_some(), "keyboard_shortcuts_inhibit");
        add(self.cursor_shape_manager.is_some(), "cursor_shape");
        add(self.dmabuf.is_some(), "linux_dmabuf");
        list
    }
}

/// Reads what the host sent, if anything, and dispatches it.
pub fn read_and_dispatch(queue: &mut EventQueue<Host>, host: &mut Host) -> Result<(), String> {
    if let Some(guard) = queue.prepare_read() {
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(e.to_string()),
        }
    }
    queue
        .dispatch_pending(host)
        .map(|_| ())
        .map_err(|e: DispatchError| e.to_string())
}

/// Dispatches until `done` holds, waiting at most until `deadline`.
pub fn dispatch_until(
    conn: &Connection,
    queue: &mut EventQueue<Host>,
    host: &mut Host,
    deadline: Instant,
    mut done: impl FnMut(&Host) -> bool,
) -> anyhow::Result<bool> {
    loop {
        queue
            .dispatch_pending(host)
            .context("dispatching the host's events")?;
        if done(host) {
            return Ok(true);
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Ok(false);
        };
        conn.flush().context("writing to the host")?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fd = libc::pollfd {
            fd: guard.connection_fd().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready =
            unsafe { libc::poll(&mut fd, 1, left.as_millis().min(i32::MAX as u128) as i32) };
        if ready > 0 {
            match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) => anyhow::bail!("reading from the host: {e}"),
            }
        }
    }
}

/// Reads the keymap the host sent (`wl_keyboard.keymap`).
fn read_keymap(fd: OwnedFd, size: u32) -> io::Result<String> {
    let len = size as usize;
    if len == 0 {
        return Err(io::Error::other("empty keymap"));
    }
    // SAFETY: a private read-only mapping of the fd the host sent; it is
    // unmapped before returning.
    let map = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_PRIVATE,
            fd.as_raw_fd(),
            0,
        )
    };
    if map == libc::MAP_FAILED {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the mapping is `len` bytes long.
    let bytes = unsafe { std::slice::from_raw_parts(map.cast::<u8>(), len) };
    let text = String::from_utf8_lossy(bytes)
        .trim_end_matches('\0')
        .to_string();
    // SAFETY: unmapping what was mapped above.
    unsafe { libc::munmap(map, len) };
    Ok(text)
}

impl Dispatch<WlRegistry, GlobalListContents> for Host {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wayland_client::protocol::wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // Globals that come and go later (outputs) do not matter here.
    }
}

impl Dispatch<XdgWmBase, ()> for Host {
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

impl Dispatch<XdgSurface, ()> for Host {
    fn event(
        host: &mut Self,
        _: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            host.configured = true;
            host.events.push(HostEvent::Configure {
                size: host.pending_size,
                bounds: host.bounds,
                serial,
                suspended: host.pending_suspended,
            });
        }
    }
}

impl Dispatch<XdgToplevel, ()> for Host {
    fn event(
        host: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure {
                width,
                height,
                states,
            } => {
                host.pending_size = (width, height);
                host.pending_suspended = has_state(&states, xdg_toplevel::State::Suspended);
            }
            xdg_toplevel::Event::ConfigureBounds { width, height } => {
                host.bounds = Some((width, height));
            }
            xdg_toplevel::Event::Close => host.events.push(HostEvent::Close),
            _ => {}
        }
    }
}

impl Dispatch<WlSurface, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WlSurface,
        event: wl_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_surface::Event::PreferredBufferScale { factor } = event {
            host.events.push(HostEvent::PreferredBufferScale(factor));
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            host.events.push(HostEvent::PreferredScale(scale));
        }
    }
}

impl Dispatch<WlCallback, FrameTag> for Host {
    fn event(
        host: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &FrameTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            host.events.push(HostEvent::FrameDone);
        }
    }
}

impl Dispatch<WpPresentation, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WpPresentation,
        event: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_presentation::Event::ClockId { clk_id } = event {
            host.presentation_clock = Some(clk_id);
        }
    }
}

impl Dispatch<WpPresentationFeedback, PresentTag> for Host {
    fn event(
        host: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        tag: &PresentTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wp_presentation_feedback::Event::Presented {
                tv_sec_hi,
                tv_sec_lo,
                tv_nsec,
                refresh,
                seq_hi,
                seq_lo,
                flags,
            } => {
                let secs = (u64::from(tv_sec_hi) << 32) | u64::from(tv_sec_lo);
                host.events.push(HostEvent::Presented {
                    id: tag.0,
                    time: Duration::new(secs, tv_nsec),
                    refresh: Duration::from_nanos(u64::from(refresh)),
                    seq: (u64::from(seq_hi) << 32) | u64::from(seq_lo),
                    flags: match flags {
                        WEnum::Value(k) => k.bits(),
                        WEnum::Unknown(v) => v,
                    },
                });
            }
            wp_presentation_feedback::Event::Discarded => {
                host.events.push(HostEvent::Discarded { id: tag.0 })
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for Host {
    fn event(
        host: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities { capabilities } = event else {
            return;
        };
        let caps = match capabilities {
            WEnum::Value(c) => c,
            WEnum::Unknown(bits) => wl_seat::Capability::from_bits_truncate(bits),
        };
        let has_keyboard = caps.contains(wl_seat::Capability::Keyboard);
        let has_pointer = caps.contains(wl_seat::Capability::Pointer);
        match (&host.keyboard, has_keyboard) {
            (None, true) => host.keyboard = Some(seat.get_keyboard(qh, ())),
            (Some(k), false) => {
                if k.version() >= 3 {
                    k.release();
                }
                host.keyboard = None;
                host.events.push(HostEvent::KeyboardLeave);
            }
            _ => {}
        }
        match (&host.pointer, has_pointer) {
            (None, true) => {
                let pointer = seat.get_pointer(qh, ());
                host.pointer_version = pointer.version();
                host.cursor_shape_device = host
                    .cursor_shape_manager
                    .as_ref()
                    .map(|m| m.get_pointer(&pointer, qh, ()));
                host.pointer = Some(pointer);
            }
            (Some(p), false) => {
                if let Some(d) = host.cursor_shape_device.take() {
                    d.destroy();
                }
                if p.version() >= 3 {
                    p.release();
                }
                host.pointer = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let event = match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                if format != WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    tracing::warn!(?format, "the host's keymap is not an xkb keymap");
                    return;
                }
                match read_keymap(fd, size) {
                    Ok(text) => HostEvent::Keymap(text),
                    Err(e) => {
                        tracing::warn!("cannot read the host's keymap: {e}");
                        return;
                    }
                }
            }
            wl_keyboard::Event::Enter { .. } => HostEvent::KeyboardEnter,
            wl_keyboard::Event::Leave { .. } => HostEvent::KeyboardLeave,
            wl_keyboard::Event::Key { key, state, .. } => HostEvent::Key {
                code: key,
                pressed: state == WEnum::Value(wl_keyboard::KeyState::Pressed),
            },
            wl_keyboard::Event::Modifiers {
                mods_locked, group, ..
            } => HostEvent::Modifiers {
                locked: mods_locked,
                group,
            },
            wl_keyboard::Event::RepeatInfo { rate, delay } => HostEvent::RepeatInfo { rate, delay },
            _ => return,
        };
        host.events.push(event);
    }
}

impl Dispatch<WlPointer, ()> for Host {
    fn event(
        host: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wl_pointer::Event as E;
        let axis_number = |axis: WEnum<wl_pointer::Axis>| match axis {
            WEnum::Value(a) => a as u32,
            WEnum::Unknown(v) => v,
        };
        match event {
            E::Enter {
                serial,
                surface_x,
                surface_y,
                ..
            } => host.events.push(HostEvent::PointerEnter {
                serial,
                x: surface_x,
                y: surface_y,
            }),
            E::Leave { .. } => host.events.push(HostEvent::PointerLeave),
            E::Motion {
                surface_x,
                surface_y,
                ..
            } => host
                .events
                .push(HostEvent::Pointer(InputEvent::PointerMotion {
                    x: surface_x,
                    y: surface_y,
                })),
            E::Button { button, state, .. } => {
                host.events
                    .push(HostEvent::Pointer(InputEvent::PointerButton {
                        button,
                        pressed: state == WEnum::Value(wl_pointer::ButtonState::Pressed),
                    }))
            }
            E::Axis { axis, value, .. } => host.axis.value(axis_number(axis), value),
            E::AxisSource { axis_source } => host.axis.source(match axis_source {
                WEnum::Value(wl_pointer::AxisSource::Finger) => AxisSource::Finger,
                WEnum::Value(wl_pointer::AxisSource::Continuous) => AxisSource::Continuous,
                WEnum::Value(wl_pointer::AxisSource::WheelTilt) => AxisSource::WheelTilt,
                _ => AxisSource::Wheel,
            }),
            E::AxisStop { axis, .. } => host.axis.stop(axis_number(axis)),
            E::AxisDiscrete { axis, discrete } => host.axis.discrete(axis_number(axis), discrete),
            E::AxisValue120 { axis, value120 } => host.axis.value120(axis_number(axis), value120),
            E::Frame => {
                if let Some(e) = host.axis.finish() {
                    host.events.push(HostEvent::Pointer(e));
                }
            }
            _ => {}
        }
        // Before version 5 there are no frames: every axis event stands
        // alone.
        if host.pointer_version < 5
            && let Some(e) = host.axis.finish()
        {
            host.events.push(HostEvent::Pointer(e));
        }
    }
}

impl Dispatch<ZwpConfinedPointerV1, ()> for Host {
    fn event(
        host: &mut Self,
        _: &ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => host.events.push(HostEvent::Confined(true)),
            zwp_confined_pointer_v1::Event::Unconfined => {
                host.events.push(HostEvent::Confined(false))
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for Host {
    fn event(
        host: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitorV1,
        event: zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Active => {
                host.events.push(HostEvent::ShortcutsInhibited(true))
            }
            zwp_keyboard_shortcuts_inhibitor_v1::Event::Inactive => {
                host.events.push(HostEvent::ShortcutsInhibited(false))
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, SlotTag> for Host {
    fn event(
        host: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        tag: &SlotTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            host.events.push(HostEvent::BufferReleased(tag.0));
        }
    }
}

impl Dispatch<WlBuffer, CursorTag> for Host {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: wl_buffer::Event,
        _: &CursorTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        // The cursor buffer stays attached; releases do not matter.
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Host {
    fn event(
        host: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } = event
            && let Ok(bytes) =
                <[u8; std::mem::size_of::<libc::dev_t>()]>::try_from(device.as_slice())
        {
            host.main_device = Some(libc::dev_t::from_ne_bytes(bytes));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(f) = self.dmabuf_feedback.take() {
            f.destroy();
        }
        if let Some(d) = self.cursor_shape_device.take() {
            d.destroy();
        }
        if let Some(f) = self.fractional.take() {
            f.destroy();
        }
        if let Some(v) = self.viewport.take() {
            v.destroy();
        }
        if let Some(d) = self.decoration.take() {
            d.destroy();
        }
        self.toplevel.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

delegate_noop!(Host: WlCompositor);
delegate_noop!(Host: WlShmPool);
delegate_noop!(Host: WlRegion);
delegate_noop!(Host: WpViewporter);
delegate_noop!(Host: WpViewport);
delegate_noop!(Host: WpFractionalScaleManagerV1);
delegate_noop!(Host: ZxdgDecorationManagerV1);
delegate_noop!(Host: ZwpPointerConstraintsV1);
delegate_noop!(Host: ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(Host: WpCursorShapeManagerV1);
delegate_noop!(Host: WpCursorShapeDeviceV1);
delegate_noop!(Host: ignore WlShm);
delegate_noop!(Host: ignore ZxdgToplevelDecorationV1);
delegate_noop!(Host: ignore ZwpLinuxDmabufV1);

/// Whether an `xdg_toplevel.configure` states array holds `state`.
pub fn has_state(states: &[u8], state: xdg_toplevel::State) -> bool {
    states
        .as_chunks::<4>()
        .0
        .iter()
        .any(|c| u32::from_ne_bytes(*c) == state as u32)
}
