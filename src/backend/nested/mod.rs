//! The nested backend: limen as windows inside another Wayland compositor,
//! for development and for showing the desktop without taking over the
//! machine. See `docs/nested.md`.
//!
//! - Host: limen is a Wayland client of the compositor `WAYLAND_DISPLAY`
//!   names, with one `xdg_toplevel` per output (`--nested-outputs N`, one
//!   by default; app id `limen`, titled `limen` when alone, `limen
//!   NESTED-2` among several; `host.rs`).
//! - Outputs: window k is output `NESTED-k` ([`NestedOutput`]), with its
//!   own `wl_output` global, size and scale, presenter, frame texture,
//!   render state, frame clock, presentation feedback and counters. limen
//!   lays the outputs out like any others (left to right unless
//!   configured); every presenter is on the one GPU device.
//! - Frames: rendered by the normal pipeline into the output's frame
//!   texture, then presented through Vulkan's Wayland WSI or, where that is
//!   unusable, as `wl_shm` buffers (`present.rs`), chosen per window. The
//!   present pass encodes to sRGB as on DRM.
//! - Frame clock: each window's own frame callbacks. A frame of an output
//!   is drawn at once when something changes and no frame of it is with the
//!   host; otherwise when the host's frame callback for its last one comes.
//!   A hidden window gets no callbacks, so limen draws nothing for its
//!   output. A frame that shows no change is not committed, so no callback
//!   paces the next one: that waits a refresh of the host
//!   ([`NestedBackend::frame_unchanged`]). Presentation feedback is
//!   answered from the host's (`wp_presentation`), else at the frame
//!   callback.
//! - Size and scale: a toplevel's configured size is its output's logical
//!   size, the host's preferred scale for it (fractional with a viewport,
//!   else integer) the output's scale (`geometry.rs`). A new size or scale
//!   is a new mode of that output; the window manager hears of it like of
//!   any output change.
//! - Input: the host seat's keyboard (with its keymap, locked modifiers,
//!   layout and repeat rate), pointer motion, buttons and scrolling go into
//!   limen's input path; pointer positions are local to the window the
//!   pointer is in, and that window's output's position in the layout is
//!   added. Ctrl+Alt+G grabs the host's input: keyboard shortcuts
//!   inhibited on every window and the pointer confined to the window with
//!   the keyboard focus, where the host offers that, so that Super bindings
//!   reach the nested session (`input.rs`). Over the windows the host shows
//!   limen's arrow cursor (`cursor.rs`), or its theme's default cursor
//!   through `wp_cursor_shape_v1`.
//! - The host closing any window stops limen; losing the connection to the
//!   host stops it with an error.

pub mod cursor;
pub mod geometry;
pub mod host;
pub mod input;
pub mod present;
pub mod shm;

use std::{
    os::fd::OwnedFd,
    ptr::NonNull,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context;
use calloop::{
    Interest, LoopHandle, Mode as PollMode, PostAction, RegistrationToken,
    generic::Generic,
    ping::{Ping, make_ping},
    timer::{TimeoutAction, Timer},
};
use smithay::{
    desktop::utils::OutputPresentationFeedback,
    input::keyboard::{Layout, xkb},
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback::Kind,
        wayland_server::{DisplayHandle, backend::GlobalId},
    },
    utils::{Monotonic, Time, Transform},
    wayland::presentation::Refresh,
};
use wayland_client::{Connection, EventQueue, Proxy, protocol::wl_surface::WlSurface};
use wayland_protocols::wp::{
    cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape,
    keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
    pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1::ZwpConfinedPointerV1, zwp_pointer_constraints_v1::Lifetime,
    },
};

use self::{
    geometry::{Geometry, HostScale, configured_size},
    host::{
        CursorTag, FrameTag, Host, HostEvent, PresentTag, WindowTag, output_name, window_title,
    },
    input::{BackendKeys, GRAB_KEY_NAME, KeyVerdict},
    present::{PresentChoice, PresentOutcome, Presenter, Shm, Wsi},
    shm::ShmBuffer,
};
use crate::{
    Limen,
    backend::{Backend, OutputPins, drm::readback},
    input::InputEvent,
    render::{
        GpuDevice, OutputEncoding, RenderTarget,
        capture::RgbaImage,
        device::{GPU_WAIT, create_bounded, wait_for_gpu},
        frame::OutputRenderState,
    },
};

/// The nested backend's settings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NestedOptions {
    /// How frames get to the host (`--nested-present`).
    pub present: PresentChoice,
    /// How many windows, one output each (`--nested-outputs`; 0 is 1).
    pub outputs: usize,
}

/// How long to wait for the host's first configure of every window.
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(10);

/// `CLOCK_MONOTONIC`, the clock limen's presentation feedback uses.
const CLOCK_MONOTONIC: u32 = libc::CLOCK_MONOTONIC as u32;

/// The input grab on the host: a shortcuts inhibitor on every window (the
/// host applies the one of the window with its keyboard focus) and the
/// pointer confined to one window. Confining it to every window would trap
/// it in the first one it enters, cutting the other outputs off.
#[derive(Debug, Default)]
struct Grab {
    on: bool,
    inhibitors: Vec<ZwpKeyboardShortcutsInhibitorV1>,
    /// The window the pointer is confined to, and the confinement.
    confined: Option<(usize, ZwpConfinedPointerV1)>,
    /// What the host says is in effect: the windows whose inhibitor is
    /// active, and the confinement.
    inhibited: Vec<usize>,
    confined_active: bool,
}

impl Grab {
    fn inhibited(&self) -> bool {
        !self.inhibited.is_empty()
    }

    /// Ends the grab: the host's objects destroyed.
    fn release(&mut self) {
        for i in self.inhibitors.drain(..) {
            i.destroy();
        }
        if let Some((_, c)) = self.confined.take() {
            c.destroy();
        }
        *self = Self::default();
    }
}

/// The arrow over the windows, as a host cursor surface.
struct HostCursor {
    surface: WlSurface,
    _buffer: ShmBuffer,
    scale: u32,
}

impl Drop for HostCursor {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}

/// One host window and the output it is: everything of the output that is
/// the window's own. Its host objects are `Host::windows` at the same
/// index.
struct NestedOutput {
    output: Output,
    global: GlobalId,
    presenter: Option<Presenter>,
    render_state: OutputRenderState,
    frame: Option<(wgpu::Texture, wgpu::TextureView)>,

    geometry: Geometry,
    refresh_mhz: i32,
    fractional_120: Option<u32>,
    buffer_scale: Option<i32>,
    /// A configure to acknowledge with the next commit.
    pending_ack: Option<u32>,
    /// A frame has been committed to the host since the start.
    presented_once: bool,

    /// A frame is wanted (something changed).
    frame_wanted: bool,
    /// A committed frame's callback has not come yet.
    callback_pending: bool,
    /// A frame is due as soon as the event loop turns (see `wake`).
    due: bool,
    retry: Option<RegistrationToken>,
    /// After a frame that showed no change: the timer until the next may
    /// be drawn, a refresh later.
    paced: Option<RegistrationToken>,
    waiting_for_buffer: bool,
    next_frame_id: u64,
    feedback: Vec<(u64, OutputPresentationFeedback)>,
    /// Answered at the frame callback (no `wp_presentation` on the host).
    callback_feedback: Vec<OutputPresentationFeedback>,
    /// Frames committed to the host.
    presented: u64,
    /// The last committed frame (by its number in `presented`) the host
    /// has shown: its presentation feedback said `presented`, or, on a
    /// host without `wp_presentation`, its frame callback came.
    shown: u64,
    /// Committed frames waiting for their presentation feedback: the
    /// feedback's id and the frame's number.
    commits: Vec<(u64, u64)>,
    /// The host said the window is `suspended` (shown nowhere).
    suspended: bool,
}

impl NestedOutput {
    /// Whether a frame is wanted and may be drawn now: none waits for the
    /// host's frame callback, no present is to be retried.
    fn may_draw(&self) -> bool {
        self.frame_wanted
            && !self.callback_pending
            && self.retry.is_none()
            && self.paced.is_none()
            && !self.waiting_for_buffer
    }

    /// A rendered frame did not reach the host: draw it again later.
    fn not_shown(&mut self) {
        self.render_state.reset_damage();
        self.frame_wanted = true;
    }

    fn describe(&self, index: usize, count: usize) -> serde_json::Value {
        serde_json::json!({
            "output": self.output.name(),
            "title": window_title(index, count),
            "present": self.presenter.as_ref().map(Presenter::describe),
            "logical_size": [self.geometry.logical.0, self.geometry.logical.1],
            "buffer_size": self.geometry.physical(),
            "scale": self.geometry.scale.value(),
            "presented": self.presented,
            "shown": self.shown,
            "suspended": self.suspended,
            "callback_pending": self.callback_pending,
        })
    }
}

pub struct NestedBackend {
    // Dropped in this order: the wgpu surfaces (in `outputs`; `drop` takes
    // them first) before the host's wl_surfaces, the host's objects before
    // the connection.
    outputs: Vec<NestedOutput>,
    cursor: Option<HostCursor>,
    host: Host,
    queue: EventQueue<Host>,
    conn: Connection,

    /// The device the renderer draws with too; every submission and
    /// present goes through its submission lock.
    gpu: Arc<GpuDevice>,
    device: wgpu::Device,
    adapter: String,
    start: Instant,
    default_size: (u32, u32),

    /// The window the host's pointer is in.
    pointer_window: Option<usize>,
    /// The window with the host's keyboard focus.
    keyboard_window: Option<usize>,
    keys: BackendKeys,
    grab: Grab,
    exit_error: Option<String>,
    handle: LoopHandle<'static, Limen>,
    /// Wakes the event loop to draw the outputs that are `due`.
    ping: Ping,
    /// `--nested-present`, for a new device (`recreate_gpu`).
    present: PresentChoice,
    /// A software adapter was asked for (tests).
    software: bool,
}

impl std::fmt::Debug for NestedBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let windows: Vec<_> = self
            .outputs
            .iter()
            .map(|o| {
                (
                    o.output.name(),
                    o.geometry,
                    o.presenter.as_ref().map(Presenter::name),
                )
            })
            .collect();
        f.debug_struct("NestedBackend")
            .field("windows", &windows)
            .finish_non_exhaustive()
    }
}

/// Runs `f` on the nested backend, if that is what runs.
fn with_nested<R>(state: &mut Limen, f: impl FnOnce(&mut NestedBackend) -> R) -> Option<R> {
    match &mut state.backend {
        Backend::Nested(b) => Some(f(b)),
        _ => None,
    }
}

/// Which adapter to render on: the host's GPU (its dmabuf main device)
/// where every window can be presented from, else a GPU that can present
/// to every window, else any GPU, else a software adapter. `software` asks
/// for a CPU adapter (tests).
fn choose_adapter(
    adapters: &[wgpu::Adapter],
    surfaces: &[&wgpu::Surface<'_>],
    main_device: Option<libc::dev_t>,
    software: bool,
) -> Option<wgpu::Adapter> {
    let is_cpu = |a: &wgpu::Adapter| a.get_info().device_type == wgpu::DeviceType::Cpu;
    let presents = |a: &wgpu::Adapter| surfaces.iter().all(|s| a.is_surface_supported(s));
    let host_gpu = |a: &wgpu::Adapter| {
        main_device.is_some_and(|dev| {
            crate::render::device::adapter_drm_nodes(a).is_some_and(|n| n.contains(dev))
        })
    };
    if software {
        return adapters.iter().find(|a| is_cpu(a)).cloned();
    }
    let ranked: [&dyn Fn(&wgpu::Adapter) -> bool; 4] = [
        &|a| !is_cpu(a) && host_gpu(a) && presents(a),
        &|a| !is_cpu(a) && presents(a),
        &|a| !is_cpu(a),
        &|_| true,
    ];
    ranked
        .iter()
        .find_map(|test| adapters.iter().find(|a| test(a)))
        .cloned()
}

/// Drops `wsi` presenters on a thread of their own, waiting at most
/// `GPU_WAIT`; false if they did not go in time (the thread is left to
/// finish or hang on its own).
fn drop_bounded(wsi: Vec<present::Wsi>) -> bool {
    let (done, finished) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("nested swapchain drop".into())
        .spawn(move || {
            drop(wsi);
            let _ = done.send(());
        });
    match spawned {
        Ok(_) => finished.recv_timeout(GPU_WAIT).is_ok(),
        Err(e) => {
            tracing::error!("nested: cannot start a thread to drop the swapchains: {e}");
            false
        }
    }
}

/// How logs and errors name window `index` of `count`.
fn window_label(index: usize, count: usize) -> String {
    if count <= 1 {
        "the window".to_string()
    } else {
        format!("window {}", output_name(index))
    }
}

/// A Vulkan surface on a host window's `wl_surface`.
fn vulkan_surface(
    instance: &wgpu::Instance,
    conn: &Connection,
    surface: &WlSurface,
) -> anyhow::Result<wgpu::Surface<'static>> {
    let display_ptr =
        NonNull::new(conn.backend().display_ptr().cast()).context("no wl_display pointer")?;
    let surface_ptr =
        NonNull::new(surface.id().as_ptr().cast()).context("no wl_surface pointer")?;
    let target = wgpu::SurfaceTargetUnsafe::RawHandle {
        raw_display_handle: Some(wgpu::rwh::RawDisplayHandle::Wayland(
            wgpu::rwh::WaylandDisplayHandle::new(display_ptr),
        )),
        raw_window_handle: wgpu::rwh::RawWindowHandle::Wayland(
            wgpu::rwh::WaylandWindowHandle::new(surface_ptr),
        ),
    };
    // SAFETY: the wl_display and wl_surface live in the backend's `conn`
    // and `host`, which it keeps until after the surface (its window's
    // presenter) is dropped.
    unsafe { instance.create_surface_unsafe(target) }.map_err(|e| anyhow::anyhow!("{e}"))
}

/// The presentation path of window `window`, as `choice` asks: WSI on
/// `surface`, else (`auto`) or always (`shm`) `wl_shm` buffers.
fn presenter_for(
    choice: PresentChoice,
    surface: Option<wgpu::Surface<'static>>,
    host: &Host,
    gpu: &GpuDevice,
    window: usize,
    physical: (u32, u32),
) -> anyhow::Result<Presenter> {
    let shm = || -> anyhow::Result<Presenter> {
        let shm = host
            .shm
            .clone()
            .context("the host offers no wl_shm for the fallback")?;
        Ok(Presenter::Shm(Shm::new(shm, window, physical)))
    };
    match (choice, surface) {
        (PresentChoice::Shm, _) | (PresentChoice::Auto, None) => shm(),
        (choice, Some(surface)) => match Wsi::new(surface, &gpu.adapter, &gpu.device, physical) {
            Ok(w) => Ok(Presenter::Wsi(w)),
            Err(e) if choice == PresentChoice::Auto => {
                tracing::warn!(window, "nested: Vulkan WSI unusable ({e:#}); using wl_shm");
                shm()
            }
            Err(e) => Err(e.context("presenting through Vulkan WSI")),
        },
        (PresentChoice::Wsi, None) => unreachable!("a surface was made or start failed"),
    }
}

/// What the host said of a window before limen started: its first
/// configure and preferred scale.
struct FirstConfigure {
    logical: (i32, i32),
    pending_ack: Option<u32>,
    fractional_120: Option<u32>,
    buffer_scale: Option<i32>,
    suspended: bool,
}

impl NestedBackend {
    /// Connects to the host, makes the windows, waits for the first
    /// configure of each, opens the GPU and the presentation paths, and
    /// inserts the host connection into the event loop.
    pub fn new(
        display: &DisplayHandle,
        handle: &LoopHandle<'static, Limen>,
        options: NestedOptions,
        default_size: (u32, u32),
        software: bool,
    ) -> anyhow::Result<(Arc<GpuDevice>, Self)> {
        let count = options.outputs.max(1);
        let (conn, mut queue, mut host) = Host::connect(count)?;
        tracing::info!(
            protocols = ?host.protocols(),
            windows = count,
            "nested: connected to the host compositor"
        );
        // Seat capabilities, the keymap, the dmabuf feedback, the clock.
        queue
            .roundtrip(&mut host)
            .context("talking to the host compositor")?;
        let configured = host::dispatch_until(
            &conn,
            &mut queue,
            &mut host,
            Instant::now() + CONFIGURE_TIMEOUT,
            |h| h.windows.iter().all(|w| w.configured),
        )?;
        anyhow::ensure!(
            configured,
            "the host compositor did not configure {} within {CONFIGURE_TIMEOUT:?}",
            if count == 1 {
                "the window".to_string()
            } else {
                format!("all {count} windows")
            }
        );

        // The GPU: an instance, each window's Vulkan surface, an adapter.
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(descriptor);
        let mut surfaces = Vec::with_capacity(count);
        for (index, window) in host.windows.iter().enumerate() {
            if options.present == PresentChoice::Shm {
                surfaces.push(None);
                continue;
            }
            match vulkan_surface(&instance, &conn, &window.surface) {
                Ok(s) => surfaces.push(Some(s)),
                Err(e) => {
                    anyhow::ensure!(
                        options.present == PresentChoice::Auto,
                        "cannot make a Vulkan surface for {}: {e:#}",
                        window_label(index, count)
                    );
                    tracing::warn!(
                        "nested: no Vulkan surface for {}: {e:#}",
                        window_label(index, count)
                    );
                    surfaces.push(None);
                }
            }
        }
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
        let adapter = {
            let presentable: Vec<&wgpu::Surface<'_>> = surfaces.iter().flatten().collect();
            choose_adapter(&adapters, &presentable, host.main_device, software)
        }
        .with_context(|| {
            if software {
                "no software Vulkan adapter (lavapipe) found"
            } else {
                "no Vulkan adapter found"
            }
        })?;
        let adapter_name = adapter.get_info().name;
        let gpu = Arc::new(create_bounded(move || {
            GpuDevice::from_adapter(instance, adapter)
        })?);

        // The first configures.
        let mut first: Vec<FirstConfigure> = (0..count)
            .map(|_| FirstConfigure {
                logical: (default_size.0 as i32, default_size.1 as i32),
                pending_ack: None,
                fractional_120: None,
                buffer_scale: None,
                suspended: false,
            })
            .collect();
        for event in std::mem::take(&mut host.events) {
            match event {
                HostEvent::Configure {
                    window,
                    size,
                    bounds,
                    serial,
                    suspended,
                } if window < count => {
                    let f = &mut first[window];
                    f.logical = configured_size(size, None, default_size, bounds);
                    f.pending_ack = Some(serial);
                    f.suspended = suspended;
                }
                HostEvent::PreferredScale { window, scale } if window < count => {
                    first[window].fractional_120 = Some(scale);
                }
                HostEvent::PreferredBufferScale { window, factor } if window < count => {
                    first[window].buffer_scale = Some(factor);
                }
                other => host.events.push(other),
            }
        }

        let refresh_mhz = 60_000;
        let mut outputs = Vec::with_capacity(count);
        for (index, (f, surface)) in first.into_iter().zip(surfaces).enumerate() {
            let geometry = Geometry {
                logical: f.logical,
                scale: scale_for(&host, f.fractional_120, f.buffer_scale),
            };
            let physical = geometry.physical();
            let presenter = presenter_for(options.present, surface, &host, &gpu, index, physical)?;
            let output = Output::new(
                output_name(index),
                PhysicalProperties {
                    size: (0, 0).into(),
                    subpixel: Subpixel::Unknown,
                    make: "VictiDE".to_string(),
                    model: "limen nested".to_string(),
                },
            );
            let mode = Mode {
                size: (physical.0 as i32, physical.1 as i32).into(),
                refresh: refresh_mhz,
            };
            // Placed by the layout once the compositor takes the outputs.
            output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                Some(geometry.scale.output_scale()),
                Some((0, 0).into()),
            );
            output.set_preferred(mode);
            let global = output.create_global::<Limen>(display);
            outputs.push(NestedOutput {
                output,
                global,
                presenter: Some(presenter),
                render_state: OutputRenderState::default(),
                frame: None,
                geometry,
                refresh_mhz,
                fractional_120: f.fractional_120,
                buffer_scale: f.buffer_scale,
                pending_ack: f.pending_ack,
                presented_once: false,
                frame_wanted: false,
                callback_pending: false,
                due: false,
                retry: None,
                paced: None,
                waiting_for_buffer: false,
                next_frame_id: 0,
                feedback: Vec::new(),
                callback_feedback: Vec::new(),
                presented: 0,
                shown: 0,
                commits: Vec::new(),
                suspended: f.suspended,
            });
        }

        let fd: OwnedFd = conn
            .backend()
            .poll_fd()
            .try_clone_to_owned()
            .context("duplicating the host connection's fd")?;
        handle
            .insert_source(
                Generic::new(fd, Interest::READ, PollMode::Level),
                |_, _, state| {
                    crate::wakes::woke("nested-host");
                    Ok(host_readable(state))
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the host connection: {e}"))?;
        let (ping, ping_source) = make_ping().context("making the frame ping")?;
        handle
            .insert_source(ping_source, |_, _, state| {
                crate::wakes::woke("nested-frames");
                frames_due(state)
            })
            .map_err(|e| anyhow::anyhow!("inserting the frame ping: {e}"))?;

        let mut backend = Self {
            outputs,
            cursor: None,
            host,
            queue,
            conn,
            device: gpu.device.clone(),
            gpu: Arc::clone(&gpu),
            adapter: adapter_name,
            start: Instant::now(),
            default_size,
            pointer_window: None,
            keyboard_window: None,
            keys: BackendKeys::default(),
            grab: Grab::default(),
            exit_error: None,
            handle: handle.clone(),
            ping,
            present: options.present,
            software,
        };
        for index in 0..count {
            backend.set_window_geometry(index);
        }
        let _ = backend.conn.flush();
        for o in &backend.outputs {
            tracing::info!(
                adapter = %backend.adapter,
                output = o.output.name(),
                logical = ?o.geometry.logical,
                scale = ?o.geometry.scale,
                present = ?o.presenter.as_ref().map(Presenter::describe),
                "nested: window configured"
            );
        }
        Ok((gpu, backend))
    }

    /// A new GPU device after the old one was lost (`crate::gpu_loss`,
    /// `docs/gpu-errors.md`), and everything of the windows that lived on
    /// the old one: each window's Vulkan swapchain is dropped (on a thread,
    /// waited for at most `GPU_WAIT`: wgpu-hal waits for the old device to
    /// be idle) and made again on a new Vulkan surface of a new instance;
    /// the shm path keeps its buffers and only makes a new staging buffer.
    /// Each output's frame texture and renderer state go, so its next frame
    /// is drawn and presented in full. A window whose old swapchain could
    /// not be dropped in time presents through `wl_shm` (`auto`) or the
    /// recovery fails (`--nested-present wsi`) and is tried again.
    pub fn recreate_gpu(&mut self) -> anyhow::Result<Arc<GpuDevice>> {
        let count = self.outputs.len();
        // Which windows present through WSI on the new device: those that
        // did (or have no presenter left from a failed try), unless shm is
        // asked for.
        let mut wants_wsi = vec![false; count];
        let mut doomed = Vec::new();
        for (i, o) in self.outputs.iter_mut().enumerate() {
            match o.presenter.take() {
                Some(Presenter::Shm(mut shm)) => {
                    shm.device_replaced();
                    o.presenter = Some(Presenter::Shm(shm));
                }
                Some(Presenter::Wsi(wsi)) => {
                    wants_wsi[i] = true;
                    doomed.push(wsi);
                }
                None => wants_wsi[i] = self.present != PresentChoice::Shm,
            }
            o.frame = None;
            o.render_state = OutputRenderState::default();
            o.frame_wanted = true;
            o.waiting_for_buffer = false;
        }
        if !doomed.is_empty() && !drop_bounded(doomed) {
            tracing::error!(
                "nested: the old swapchains were not dropped within {GPU_WAIT:?}; \
                 their windows present through wl_shm"
            );
            anyhow::ensure!(
                self.present != PresentChoice::Wsi,
                "the old swapchains still hold the windows (--nested-present wsi)"
            );
            wants_wsi.iter_mut().for_each(|w| *w = false);
        }

        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(descriptor);
        let mut surfaces = Vec::with_capacity(count);
        for (i, window) in self.host.windows.iter().enumerate() {
            if !wants_wsi[i] {
                surfaces.push(None);
                continue;
            }
            match vulkan_surface(&instance, &self.conn, &window.surface) {
                Ok(s) => surfaces.push(Some(s)),
                Err(e) if self.present == PresentChoice::Auto => {
                    tracing::warn!(
                        "nested: no Vulkan surface for {}: {e:#}",
                        window_label(i, count)
                    );
                    surfaces.push(None);
                }
                Err(e) => return Err(e.context("making a Vulkan surface again")),
            }
        }
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
        let adapter = {
            let presentable: Vec<&wgpu::Surface<'_>> = surfaces.iter().flatten().collect();
            choose_adapter(
                &adapters,
                &presentable,
                self.host.main_device,
                self.software,
            )
        }
        .context("no Vulkan adapter for a new device")?;
        let adapter_name = adapter.get_info().name;
        let gpu = Arc::new(create_bounded(move || {
            GpuDevice::from_adapter(instance, adapter)
        })?);
        for (i, surface) in surfaces.into_iter().enumerate() {
            if self.outputs[i].presenter.is_some() {
                continue;
            }
            let choice = if surface.is_none() && self.present != PresentChoice::Shm {
                // WSI is not possible on this window now: shm (or fail).
                if self.present == PresentChoice::Wsi {
                    anyhow::bail!("no Vulkan surface for {}", window_label(i, count));
                }
                PresentChoice::Shm
            } else {
                self.present
            };
            let physical = self.outputs[i].geometry.physical();
            let presenter = presenter_for(choice, surface, &self.host, &gpu, i, physical)?;
            let o = &mut self.outputs[i];
            o.presenter = Some(presenter);
            // The old swapchain's commit may never call back.
            o.callback_pending = false;
        }
        self.gpu = Arc::clone(&gpu);
        self.device = gpu.device.clone();
        self.adapter = adapter_name;
        for o in &self.outputs {
            tracing::info!(
                adapter = %self.adapter,
                output = o.output.name(),
                present = ?o.presenter.as_ref().map(Presenter::describe),
                "nested: the window presents on the new GPU device"
            );
        }
        for index in 0..count {
            self.wake(index);
        }
        Ok(gpu)
    }

    fn index_of(&self, output: &Output) -> Option<usize> {
        self.outputs.iter().position(|o| &o.output == output)
    }

    fn get(&self, output: &Output) -> Option<&NestedOutput> {
        self.outputs.iter().find(|o| &o.output == output)
    }

    /// The outputs, one per window, in the windows' order.
    pub fn outputs(&self) -> Vec<Output> {
        self.outputs.iter().map(|o| o.output.clone()).collect()
    }

    pub fn output_global(&self, output: &Output) -> Option<&GlobalId> {
        self.get(output).map(|o| &o.global)
    }

    /// What the host decides of an output, over `limen.toml`: its scale is
    /// the host's preferred scale for the window.
    pub fn pins(&self, output: &Output) -> OutputPins {
        OutputPins {
            scale: self.get(output).map(|o| o.geometry.scale.value()),
            ..OutputPins::default()
        }
    }

    /// A window cannot be switched off: its output stays enabled.
    pub fn set_enabled(
        &mut self,
        _display: &DisplayHandle,
        output: &Output,
        enabled: bool,
    ) -> bool {
        if !enabled && self.get(output).is_some() {
            tracing::warn!(
                output = output.name(),
                "a nested output cannot be disabled; close its window instead"
            );
        }
        false
    }

    pub fn is_enabled(&self, output: &Output) -> bool {
        self.get(output).is_some()
    }

    pub fn now(&self) -> Duration {
        self.start.elapsed()
    }

    pub fn frame_pending(&self) -> bool {
        self.outputs.iter().any(|o| o.frame_wanted)
    }

    /// Asks every output for a frame; each draws when its window may.
    pub fn schedule_frame(&mut self, _handle: &LoopHandle<'static, Limen>) {
        for index in 0..self.outputs.len() {
            self.outputs[index].frame_wanted = true;
            self.wake(index);
        }
    }

    /// Draws output `index` soon (on the next turn of the event loop) if a
    /// frame is wanted and may be drawn.
    fn wake(&mut self, index: usize) {
        if self.exit_error.is_some() {
            return;
        }
        let Some(o) = self.outputs.get_mut(index) else {
            return;
        };
        if o.due || !o.may_draw() {
            return;
        }
        // Not an idle callback: one asked for outside an event source's
        // callback (the window manager's update, after a dispatch) would
        // wait for the next event, and with nothing else to come the loop
        // sleeps. The ping wakes it.
        o.due = true;
        self.ping.ping();
    }

    /// The output's render state, read only (`Backend::render_state`).
    pub fn render_state(&self, output: &Output) -> Option<&OutputRenderState> {
        self.outputs
            .iter()
            .find(|o| &o.output == output)
            .map(|o| &o.render_state)
    }

    /// What one frame of `output` renders into: its frame texture, made at
    /// its window's buffer size.
    pub fn frame_parts(
        &mut self,
        output: &Output,
    ) -> Option<(RenderTarget<'_>, &mut OutputRenderState)> {
        let device = &self.device;
        let o = self.outputs.iter_mut().find(|o| &o.output == output)?;
        if o.render_state.owner.is_empty() {
            // For the GPU memory report (`render::accounting`).
            o.render_state.owner = o.output.name();
        }
        let size = o.geometry.physical();
        let format = o
            .presenter
            .as_ref()
            .map(Presenter::format)
            .unwrap_or(present::SHM_FORMAT);
        let fresh = o
            .frame
            .as_ref()
            .is_none_or(|(t, _)| (t.width(), t.height()) != size || t.format() != format);
        if fresh {
            let texture = crate::render::accounting::texture(
                device,
                crate::render::accounting::Kind::Output,
                &o.output.name(),
                "nested frame",
                &wgpu::TextureDescriptor {
                    label: None,
                    size: wgpu::Extent3d {
                        width: size.0,
                        height: size.1,
                        depth_or_array_layers: 1,
                    },
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                    view_formats: &[],
                },
            );
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            o.frame = Some((texture, view));
        }
        let (texture, view) = o.frame.as_ref().unwrap();
        Some((
            RenderTarget {
                view,
                texture: Some(texture),
                format: texture.format(),
                size,
                encoding: OutputEncoding::default(),
                // The frame texture holds the last frame, unless it was
                // just made.
                age: if fresh { 0 } else { 1 },
                chained: true,
            },
            &mut o.render_state,
        ))
    }

    /// A frame of `output` was rendered into its frame texture: present it
    /// in its window.
    pub fn frame_submitted(
        &mut self,
        output: &Output,
        mut feedback: OutputPresentationFeedback,
        _time: Time<Monotonic>,
        _refresh: Refresh,
    ) {
        let Some(index) = self.index_of(output) else {
            feedback.discarded();
            return;
        };
        let qh = self.queue.handle();
        let host = &self.host;
        let window = &host.windows[index];
        let o = &mut self.outputs[index];
        let id = o.next_frame_id;
        let NestedOutput {
            presenter,
            frame,
            pending_ack,
            render_state,
            ..
        } = &mut *o;
        let (Some(presenter), Some((texture, _))) = (presenter.as_mut(), frame.as_ref()) else {
            feedback.discarded();
            return;
        };
        let damage = render_state.last_damage().rects().to_vec();
        let outcome = presenter.present(&self.gpu, texture, &window.surface, &qh, &damage, || {
            if let Some(serial) = pending_ack.take() {
                window.xdg_surface.ack_configure(serial);
            }
            window.surface.frame(&qh, FrameTag(index));
            if let Some(p) = &host.presentation {
                p.feedback(&window.surface, &qh, PresentTag { window: index, id });
            }
        });
        o.next_frame_id += 1;
        match outcome {
            Ok(PresentOutcome::Committed) => {
                o.callback_pending = true;
                o.presented_once = true;
                o.presented += 1;
                if host.presentation.is_some() {
                    // A host that never answers (a hidden window) must not
                    // make this grow without end.
                    if o.commits.len() >= 64 {
                        o.commits.remove(0);
                    }
                    o.commits.push((id, o.presented));
                    o.feedback.push((id, feedback));
                } else {
                    o.callback_feedback.push(feedback);
                }
            }
            Ok(PresentOutcome::Retry(after)) => {
                feedback.discarded();
                o.not_shown();
                self.arm_retry(index, after);
            }
            Ok(PresentOutcome::WaitForBuffer) => {
                feedback.discarded();
                o.not_shown();
                o.waiting_for_buffer = true;
            }
            Err(e) => {
                tracing::error!(output = output.name(), "nested: presenting a frame: {e:#}");
                feedback.discarded();
                o.not_shown();
                self.arm_retry(index, Duration::from_secs(1));
            }
        }
        if let Err(e) = self.conn.flush() {
            tracing::warn!("nested: writing to the host: {e}");
        }
    }

    /// Frames committed to `output`'s window so far
    /// (`Backend::frames_submitted`).
    pub fn frames_submitted(&self, output: &Output) -> u64 {
        self.get(output).map_or(0, |o| o.presented)
    }

    /// The last committed frame of `output` the host has shown.
    pub fn frames_presented(&self, output: &Output) -> u64 {
        self.get(output).map_or(0, |o| o.shown)
    }

    /// Whether the host shows `output`'s window anywhere: not while it says
    /// the window is suspended. A host without the `suspended` state (or a
    /// window merely hidden without it) counts as showing it.
    pub fn output_visible(&self, output: &Output) -> bool {
        self.get(output).is_some_and(|o| !o.suspended)
    }

    /// Whether frame `n` (or a later one) of `output` is what the host
    /// shows, or the first thing it will show: shown, or committed while
    /// the window is suspended (the host shows a window's last committed
    /// buffer when it shows it again). See `Backend::frame_shown`.
    pub fn frame_shown(&self, output: &Output, n: u64) -> bool {
        self.get(output)
            .is_none_or(|o| frame_shown(o.shown, o.presented, o.suspended, n))
    }

    /// See `Backend::forget_frames`. Also lets the next frame of every
    /// output be committed without waiting for the host's frame callback
    /// of the last one, where presenting never waits in the driver: a
    /// hidden window may get no callbacks, and the lock frame must be the
    /// host's buffer before the window is shown again.
    pub fn forget_frames(&mut self) {
        for index in 0..self.outputs.len() {
            let o = &mut self.outputs[index];
            o.render_state.forget();
            if let Some(token) = o.paced.take() {
                self.handle.remove(token);
            }
            let o = &mut self.outputs[index];
            if o.presenter.as_ref().is_some_and(Presenter::never_waits) {
                o.callback_pending = false;
                self.wake(index);
            }
        }
    }

    /// See [`super::Backend::trim`].
    pub fn trim(&mut self) {
        for o in &mut self.outputs {
            o.render_state.trim();
        }
    }

    /// A frame of `output` showed no change, so nothing was committed and
    /// no frame callback will pace the next one: that waits a refresh of
    /// the host (`Backend::frame_unchanged`). Without it, while anything
    /// moved, unchanged frames followed each other as fast as they could
    /// be made (the motion moved less than a pixel between two of them),
    /// thirty of them within a millisecond in a release build.
    pub fn frame_unchanged(&mut self, output: &Output) {
        let Some(index) = self.index_of(output) else {
            return;
        };
        let o = &mut self.outputs[index];
        if o.paced.is_some() {
            return;
        }
        let refresh = Duration::from_secs_f64(1000.0 / f64::from(o.refresh_mhz.max(1_000)));
        let token = self
            .handle
            .insert_source(Timer::from_duration(refresh), move |_, _, state| {
                crate::wakes::woke("nested-paced");
                with_nested(state, |b| {
                    if let Some(o) = b.outputs.get_mut(index) {
                        o.paced = None;
                    }
                    b.wake(index);
                });
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => self.outputs[index].paced = Some(token),
            Err(e) => tracing::warn!("nested: cannot insert the frame pacing timer: {e}"),
        }
    }

    fn arm_retry(&mut self, index: usize, after: Duration) {
        let Some(o) = self.outputs.get_mut(index) else {
            return;
        };
        if o.retry.is_some() {
            return;
        }
        let token = self
            .handle
            .insert_source(Timer::from_duration(after), move |_, _, state| {
                crate::wakes::woke("nested-retry");
                with_nested(state, |b| {
                    if let Some(o) = b.outputs.get_mut(index) {
                        o.retry = None;
                    }
                    b.wake(index);
                });
                TimeoutAction::Drop
            });
        o.retry = token.ok();
    }

    /// Reads back the last rendered frame of `output`.
    pub fn read_last_frame(&self, output: &Output) -> anyhow::Result<RgbaImage> {
        let o = self
            .get(output)
            .with_context(|| format!("no nested output {}", output.name()))?;
        let (texture, _) = o.frame.as_ref().context("no frame rendered yet")?;
        readback::read_texture(&self.gpu, texture, false)
    }

    /// Why limen has to stop, if the host went away.
    pub fn exit_error(&self) -> Option<&str> {
        self.exit_error.as_deref()
    }

    /// For the debug socket and logs: the first window's state at the top
    /// (as with one window), every window's under `windows`.
    pub fn describe(&self) -> serde_json::Value {
        let count = self.outputs.len();
        let first = &self.outputs[0];
        serde_json::json!({
            "kind": "nested",
            "adapter": self.adapter,
            "present": first.presenter.as_ref().map(Presenter::describe),
            "logical_size": [first.geometry.logical.0, first.geometry.logical.1],
            "buffer_size": first.geometry.physical(),
            "scale": first.geometry.scale.value(),
            "presented": first.presented,
            "windows": self
                .outputs
                .iter()
                .enumerate()
                .map(|(i, o)| o.describe(i, count))
                .collect::<Vec<_>>(),
            "pointer_window": self.pointer_window.map(output_name),
            "keyboard_window": self.keyboard_window.map(output_name),
            "grab": {
                "on": self.grab.on,
                "shortcuts_inhibited": self.grab.inhibited(),
                "pointer_confined": self.grab.confined_active,
                "confined_to": self.grab.confined.as_ref().map(|(w, _)| output_name(*w)),
            },
            "host_protocols": self.host.protocols(),
        })
    }

    /// Window `index`'s state on the host that follows its size and scale;
    /// applied with the next commit.
    fn set_window_geometry(&mut self, index: usize) {
        let (Some(o), Some(window)) = (self.outputs.get(index), self.host.windows.get(index))
        else {
            return;
        };
        let (w, h) = o.geometry.logical;
        match (&window.viewport, o.geometry.scale) {
            (Some(viewport), _) => {
                window.surface.set_buffer_scale(1);
                viewport.set_destination(w, h);
            }
            (None, scale) => {
                let n = match scale {
                    HostScale::Integer(n) => n,
                    HostScale::Fractional(s) => s.ceil() as i32,
                };
                window.surface.set_buffer_scale(n.max(1));
            }
        }
        let qh = self.queue.handle();
        let region = self.host.compositor.create_region(&qh, ());
        region.add(0, 0, w, h);
        window.surface.set_opaque_region(Some(&region));
        region.destroy();
    }

    /// Every window's title: its name, and the grab while it is on.
    fn set_titles(&self) {
        let suffix = match (
            &self.grab,
            self.host.inhibit_manager.is_some() || self.host.constraints.is_some(),
        ) {
            (g, _) if !g.on => String::new(),
            (_, false) => " [no input grab on this host]".to_string(),
            (g, true) => format!(
                " [input grabbed{}: {GRAB_KEY_NAME} releases]",
                if g.inhibited() {
                    ""
                } else {
                    ", shortcuts not inhibited"
                }
            ),
        };
        let count = self.host.windows.len();
        for (index, window) in self.host.windows.iter().enumerate() {
            window
                .toplevel
                .set_title(format!("{}{suffix}", window_title(index, count)));
        }
    }

    /// Ctrl+Alt+G: grabs the host's input (every window's shortcuts
    /// inhibited, the pointer confined to the window with the keyboard
    /// focus) or releases it.
    fn toggle_grab(&mut self) {
        let qh = self.queue.handle();
        if self.grab.on {
            self.grab.release();
            tracing::info!("nested: input released");
        } else {
            self.grab.on = true;
            if let (Some(manager), Some(seat)) = (&self.host.inhibit_manager, &self.host.seat) {
                self.grab.inhibitors = self
                    .host
                    .windows
                    .iter()
                    .enumerate()
                    .map(|(i, w)| manager.inhibit_shortcuts(&w.surface, seat, &qh, WindowTag(i)))
                    .collect();
            }
            let window = self
                .keyboard_window
                .or(self.pointer_window)
                .unwrap_or(0)
                .min(self.host.windows.len() - 1);
            if let (Some(constraints), Some(pointer)) = (&self.host.constraints, &self.host.pointer)
            {
                let confined = constraints.confine_pointer(
                    &self.host.windows[window].surface,
                    pointer,
                    None,
                    Lifetime::Persistent,
                    &qh,
                    (),
                );
                self.grab.confined = Some((window, confined));
            }
            tracing::info!(
                inhibit = !self.grab.inhibitors.is_empty(),
                confine = self.grab.confined.is_some(),
                confined_to = output_name(window),
                "nested: input grabbed ({GRAB_KEY_NAME} releases)"
            );
        }
        self.set_titles();
    }

    /// Shows limen's cursor over window `window`: the host's default
    /// shape, or the arrow as a cursor surface at the window's scale.
    fn set_cursor(&mut self, serial: u32, window: usize) {
        let Some(pointer) = self.host.pointer.clone() else {
            return;
        };
        if let Some(device) = &self.host.cursor_shape_device {
            device.set_shape(serial, Shape::Default);
            return;
        }
        let Some(shm) = self.host.shm.clone() else {
            pointer.set_cursor(serial, None, 0, 0);
            return;
        };
        let scale = self
            .outputs
            .get(window)
            .map_or(1.0, |o| o.geometry.scale.value())
            .ceil()
            .max(1.0) as u32;
        if self.cursor.as_ref().is_none_or(|c| c.scale != scale) {
            let qh = self.queue.handle();
            let (w, h, pixels) = cursor::arrow(scale);
            match shm::buffer_with(&shm, &qh, (w, h), &pixels, CursorTag) {
                Ok(buffer) => {
                    let surface = self.host.compositor.create_surface(&qh, ());
                    surface.set_buffer_scale(scale as i32);
                    surface.attach(Some(&buffer.buffer), 0, 0);
                    surface.damage_buffer(0, 0, w as i32, h as i32);
                    surface.commit();
                    self.cursor = Some(HostCursor {
                        surface,
                        _buffer: buffer,
                        scale,
                    });
                }
                Err(e) => tracing::warn!("nested: cannot make the cursor: {e:#}"),
            }
        }
        match &self.cursor {
            Some(c) => pointer.set_cursor(serial, Some(&c.surface), 0, 0),
            None => pointer.set_cursor(serial, None, 0, 0),
        }
    }

    /// Where window `window`'s output is in the layout: what turns its
    /// window-local pointer positions into global ones.
    fn window_offset(&self, window: Option<usize>) -> (f64, f64) {
        let location = self
            .outputs
            .get(window.unwrap_or(0))
            .map(|o| o.output.current_location())
            .unwrap_or_default();
        (f64::from(location.x), f64::from(location.y))
    }

    fn answer_feedback(
        &mut self,
        index: usize,
        id: u64,
        time: Duration,
        refresh: Duration,
        seq: u64,
        flags: u32,
    ) {
        let clock = self.host.presentation_clock;
        let Some(o) = self.outputs.get_mut(index) else {
            return;
        };
        let Some(i) = o.feedback.iter().position(|(f, _)| *f == id) else {
            return;
        };
        let (_, mut feedback) = o.feedback.swap_remove(i);
        let time = match clock {
            Some(CLOCK_MONOTONIC) => time,
            // Another clock than limen's: the time it was learnt.
            _ => smithay::utils::Clock::<Monotonic>::new().now().into(),
        };
        let refresh = if refresh.is_zero() {
            Refresh::Unknown
        } else {
            Refresh::fixed(refresh)
        };
        feedback.presented::<_, Monotonic>(time, refresh, seq, Kind::from_bits_truncate(flags));
    }
}

/// Whether frame `n` is shown or will be shown first (see
/// `NestedBackend::frame_shown`).
fn frame_shown(shown: u64, committed: u64, suspended: bool, n: u64) -> bool {
    shown >= n || (suspended && committed >= n)
}

/// The scale to use from what the host said.
fn scale_for(host: &Host, fractional_120: Option<u32>, buffer_scale: Option<i32>) -> HostScale {
    let fractional = if host.fractional_manager.is_some() && host.viewporter.is_some() {
        fractional_120
    } else {
        None
    };
    HostScale::choose(fractional, buffer_scale)
}

/// The frame ping: draws every output that is due.
fn frames_due(state: &mut Limen) {
    let due: Vec<usize> = with_nested(state, |b| {
        (0..b.outputs.len()).filter(|i| b.outputs[*i].due).collect()
    })
    .unwrap_or_default();
    for index in due {
        frame(state, index);
    }
}

/// Draws a frame of output `index` if one is wanted and may be drawn now.
fn frame(state: &mut Limen, index: usize) {
    let output = with_nested(state, |b| {
        let exiting = b.exit_error.is_some();
        let o = b.outputs.get_mut(index)?;
        o.due = false;
        if exiting || !o.may_draw() {
            return None;
        }
        o.frame_wanted = false;
        Some(o.output.clone())
    })
    .flatten();
    if let Some(output) = output {
        state.output_due(&output);
    }
}

/// The host connection is readable.
fn host_readable(state: &mut Limen) -> PostAction {
    let read = with_nested(state, |b| {
        host::read_and_dispatch(&mut b.queue, &mut b.host)
    });
    if let Some(Err(e)) = read {
        lost(state, &e);
        return PostAction::Remove;
    }
    handle_events(state);
    let flushed = with_nested(state, |b| b.conn.flush());
    if let Some(Err(e)) = flushed
        && !matches!(&e, wayland_client::backend::WaylandError::Io(io) if io.kind() == std::io::ErrorKind::WouldBlock)
    {
        lost(state, &e.to_string());
        return PostAction::Remove;
    }
    PostAction::Continue
}

/// The host went away: stop, with an error.
fn lost(state: &mut Limen, error: &str) {
    tracing::error!("nested: lost the connection to the host compositor: {error}");
    with_nested(state, |b| {
        b.exit_error = Some(format!(
            "lost the connection to the host compositor ({error})"
        ));
    });
    state.loop_signal.stop();
}

fn handle_events(state: &mut Limen) {
    loop {
        let events = with_nested(state, |b| std::mem::take(&mut b.host.events)).unwrap_or_default();
        if events.is_empty() {
            return;
        }
        for event in events {
            handle_event(state, event);
        }
    }
}

fn handle_event(state: &mut Limen, event: HostEvent) {
    match event {
        HostEvent::Configure {
            window,
            size,
            bounds,
            serial,
            suspended,
        } => {
            let changed = with_nested(state, |b| {
                let default_size = b.default_size;
                let o = b.outputs.get_mut(window)?;
                let w = &b.host.windows[window];
                if o.suspended != suspended {
                    tracing::debug!(
                        output = o.output.name(),
                        suspended,
                        "nested: the host suspends the window or shows it"
                    );
                    o.suspended = suspended;
                }
                let logical = configured_size(size, Some(o.geometry.logical), default_size, bounds);
                if logical == o.geometry.logical && o.presented_once && o.pending_ack.is_none() {
                    // Nothing to redraw for: acknowledge at once. (With an
                    // earlier configure still waiting for its frame, this
                    // one replaces it and is acknowledged with that frame.)
                    w.xdg_surface.ack_configure(serial);
                    w.surface.commit();
                    Some(false)
                } else {
                    o.pending_ack = Some(serial);
                    let changed = logical != o.geometry.logical;
                    o.geometry.logical = logical;
                    Some(changed)
                }
            })
            .flatten();
            if changed == Some(true) {
                geometry_changed(state, window);
            }
            state.mark_changed();
        }
        HostEvent::Close { window } => {
            tracing::info!(
                output = output_name(window),
                "nested: the host closed a window; stopping"
            );
            state.loop_signal.stop();
        }
        HostEvent::FrameDone { window } => {
            with_nested(state, |b| {
                let has_presentation = b.host.presentation.is_some();
                let Some(o) = b.outputs.get_mut(window) else {
                    return;
                };
                o.callback_pending = false;
                if !has_presentation {
                    // The callback rides on the last commit.
                    o.shown = o.presented;
                }
                for mut f in std::mem::take(&mut o.callback_feedback) {
                    f.presented::<_, Monotonic>(
                        smithay::utils::Clock::<Monotonic>::new().now(),
                        Refresh::Unknown,
                        0,
                        Kind::empty(),
                    );
                }
                b.wake(window);
            });
        }
        HostEvent::Presented {
            window,
            id,
            time,
            refresh,
            seq,
            flags,
        } => {
            let changed = with_nested(state, |b| {
                let o = b.outputs.get_mut(window)?;
                if let Some(&(_, n)) = o.commits.iter().find(|(f, _)| *f == id) {
                    o.shown = o.shown.max(n);
                }
                // Feedback comes in commit order: older ones are done too.
                o.commits.retain(|(f, _)| *f > id);
                // The host's refresh is the output's.
                let mhz = if refresh.is_zero() {
                    0
                } else {
                    (1e12 / refresh.as_nanos() as f64).round() as i32
                };
                let changed = mhz > 0 && (mhz - o.refresh_mhz).abs() > 500;
                if changed {
                    o.refresh_mhz = mhz;
                }
                b.answer_feedback(window, id, time, refresh, seq, flags);
                Some(changed)
            })
            .flatten();
            if changed == Some(true) {
                set_output_mode(state, window);
            }
        }
        HostEvent::Discarded { window, id } => {
            with_nested(state, |b| {
                let Some(o) = b.outputs.get_mut(window) else {
                    return;
                };
                o.commits.retain(|(f, _)| *f != id);
                if let Some(i) = o.feedback.iter().position(|(f, _)| *f == id) {
                    let (_, mut f) = o.feedback.swap_remove(i);
                    f.discarded();
                }
            });
        }
        HostEvent::PreferredScale { window, scale } => {
            rescale(state, window, Some(Some(scale)), None);
        }
        HostEvent::PreferredBufferScale { window, factor } => {
            rescale(state, window, None, Some(Some(factor)));
        }
        HostEvent::Keymap(text) => {
            if let Some(keyboard) = state.seat.get_keyboard() {
                match keyboard.set_keymap_from_string(state, text) {
                    Ok(()) => tracing::debug!("nested: took the host's keymap"),
                    Err(e) => tracing::warn!("nested: the host's keymap does not load: {e:?}"),
                }
            }
        }
        HostEvent::KeyboardEnter { window } => {
            with_nested(state, |b| b.keyboard_window = Some(window));
        }
        HostEvent::KeyboardLeave => {
            let keys = with_nested(state, |b| {
                b.keyboard_window = None;
                b.keys.release_all()
            })
            .unwrap_or_default();
            for code in keys {
                state.inject(InputEvent::Key {
                    code,
                    pressed: false,
                });
            }
        }
        HostEvent::Key { code, pressed } => {
            let verdict = with_nested(state, |b| b.keys.key(code, pressed));
            match verdict {
                Some(KeyVerdict::Forward) => state.inject(InputEvent::Key { code, pressed }),
                Some(KeyVerdict::ToggleGrab) => {
                    with_nested(state, NestedBackend::toggle_grab);
                }
                _ => {}
            }
        }
        HostEvent::Modifiers { locked, group } => sync_locks(state, locked, group),
        HostEvent::RepeatInfo { rate, delay } => {
            if let Some(keyboard) = state.seat.get_keyboard() {
                keyboard.change_repeat_info(rate, delay);
            }
        }
        HostEvent::PointerEnter {
            window,
            serial,
            x,
            y,
        } => {
            let offset = with_nested(state, |b| {
                b.pointer_window = Some(window);
                b.set_cursor(serial, window);
                b.window_offset(Some(window))
            });
            if let Some((dx, dy)) = offset {
                state.inject(InputEvent::PointerMotion {
                    x: x + dx,
                    y: y + dy,
                });
            }
        }
        HostEvent::PointerLeave => {
            with_nested(state, |b| b.pointer_window = None);
        }
        HostEvent::Pointer(InputEvent::PointerMotion { x, y }) => {
            let (dx, dy) =
                with_nested(state, |b| b.window_offset(b.pointer_window)).unwrap_or_default();
            state.inject(InputEvent::PointerMotion {
                x: x + dx,
                y: y + dy,
            });
        }
        HostEvent::Pointer(event) => state.inject(event),
        HostEvent::Confined(on) => {
            with_nested(state, |b| {
                b.grab.confined_active = on;
            });
        }
        HostEvent::ShortcutsInhibited { window, on } => {
            with_nested(state, |b| {
                if b.grab.on {
                    b.grab.inhibited.retain(|w| *w != window);
                    if on {
                        b.grab.inhibited.push(window);
                    }
                    b.set_titles();
                }
            });
        }
        HostEvent::BufferReleased { window, slot } => {
            with_nested(state, |b| {
                let Some(o) = b.outputs.get_mut(window) else {
                    return;
                };
                if let Some(p) = o.presenter.as_mut() {
                    p.released(slot);
                }
                if o.waiting_for_buffer {
                    o.waiting_for_buffer = false;
                    b.wake(window);
                }
            });
        }
    }
}

/// The host's scale preference for window `index` changed.
fn rescale(
    state: &mut Limen,
    index: usize,
    fractional: Option<Option<u32>>,
    buffer: Option<Option<i32>>,
) {
    let changed = with_nested(state, |b| {
        let o = b.outputs.get_mut(index)?;
        if let Some(v) = fractional {
            o.fractional_120 = v;
        }
        if let Some(n) = buffer {
            o.buffer_scale = n;
        }
        let scale = scale_for(&b.host, o.fractional_120, o.buffer_scale);
        let changed = scale != o.geometry.scale;
        o.geometry.scale = scale;
        Some(changed)
    })
    .flatten();
    if changed == Some(true) {
        tracing::info!(
            output = output_name(index),
            "nested: the host's scale changed"
        );
        geometry_changed(state, index);
        state.mark_changed();
    }
}

/// Sets output `index`'s mode from its window's buffer size and the host's
/// refresh.
fn set_output_mode(state: &mut Limen, index: usize) {
    with_nested(state, |b| {
        let Some(o) = b.outputs.get(index) else {
            return;
        };
        let physical = o.geometry.physical();
        let mode = Mode {
            size: (physical.0 as i32, physical.1 as i32).into(),
            refresh: o.refresh_mhz,
        };
        o.output.change_current_state(
            Some(mode),
            None,
            Some(o.geometry.scale.output_scale()),
            None,
        );
        o.output.set_preferred(mode);
    });
}

/// Window `index`'s size or scale changed: a new mode for its output, its
/// presentation path resized, the layout, the scene's output areas and
/// everything laid out on them.
fn geometry_changed(state: &mut Limen, index: usize) {
    set_output_mode(state, index);
    let changed = with_nested(state, |b| {
        let o = b.outputs.get_mut(index)?;
        let physical = o.geometry.physical();
        if let Some(p) = o.presenter.as_mut() {
            p.resize(&b.device, physical);
        }
        o.render_state.reset_damage();
        tracing::info!(
            output = o.output.name(),
            logical = ?o.geometry.logical,
            buffer = ?physical,
            scale = o.geometry.scale.value(),
            "nested: new output mode"
        );
        b.set_window_geometry(index);
        Some(())
    })
    .flatten();
    if changed.is_none() {
        return;
    }
    state.outputs_changed();
    state.mark_changed();
}

/// Takes the host's locked modifiers (Caps Lock, Num Lock) and layout.
/// limen loads the host's keymap, so the modifier bits mean the same.
fn sync_locks(state: &mut Limen, locked: u32, group: u32) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    let (caps, num, layout) = keyboard.with_xkb_state(state, |ctx| {
        let xkb = ctx.xkb().lock().unwrap();
        // SAFETY: the reference does not outlive the lock guard.
        let keymap = unsafe { xkb.keymap() };
        let bit = |name: &str| {
            let index = keymap.mod_get_index(name);
            (index != xkb::MOD_INVALID).then(|| locked & (1 << index) != 0)
        };
        (
            bit(xkb::MOD_NAME_CAPS),
            bit(xkb::MOD_NAME_NUM),
            xkb.active_layout(),
        )
    });
    let mut mods = keyboard.modifier_state();
    let wanted_caps = caps.unwrap_or(mods.caps_lock);
    let wanted_num = num.unwrap_or(mods.num_lock);
    if mods.caps_lock != wanted_caps || mods.num_lock != wanted_num {
        mods.caps_lock = wanted_caps;
        mods.num_lock = wanted_num;
        keyboard.set_modifier_state(mods);
    }
    if layout.0 != group {
        keyboard.with_xkb_state(state, |mut ctx| ctx.set_layout(Layout(group)));
    }
}

impl Drop for NestedBackend {
    fn drop(&mut self) {
        // The Vulkan surfaces go before the wl_surfaces they were made on.
        // Dropping a swapchain makes wgpu-hal wait for the device to be
        // idle without a bound: wait with one first, and leave the
        // swapchains to the process's exit if the GPU does not finish.
        match wait_for_gpu(&self.device, None, GPU_WAIT) {
            Ok(()) => {
                for o in &mut self.outputs {
                    o.presenter = None;
                }
            }
            Err(e) => {
                tracing::error!("{e:#}; leaking the swapchains instead of waiting for the GPU");
                for o in &mut self.outputs {
                    std::mem::forget(o.presenter.take());
                }
            }
        }
        self.grab.release();
        self.cursor = None;
        for o in &mut self.outputs {
            for (_, mut f) in o.feedback.drain(..) {
                f.discarded();
            }
            for mut f in o.callback_feedback.drain(..) {
                f.discarded();
            }
        }
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        frame_shown,
        host::{has_state, output_name, window_title},
    };
    use wayland_protocols::xdg::shell::client::xdg_toplevel::State;

    #[test]
    fn a_frame_counts_as_shown_once_presented_or_committed_while_suspended() {
        // Frame 3 committed, only frame 2 presented: not yet.
        assert!(!frame_shown(2, 3, false, 3));
        assert!(frame_shown(3, 3, false, 3));
        assert!(frame_shown(4, 4, false, 3));
        // Suspended: committed is enough, the host shows it first.
        assert!(frame_shown(2, 3, true, 3));
        // Suspended but not committed yet: not shown.
        assert!(!frame_shown(2, 2, true, 3));
    }

    #[test]
    fn toplevel_states_are_read() {
        let states: Vec<u8> = [State::Activated as u32, State::Suspended as u32]
            .iter()
            .flat_map(|s| s.to_ne_bytes())
            .collect();
        assert!(has_state(&states, State::Suspended));
        assert!(!has_state(&states, State::Fullscreen));
        assert!(!has_state(&[], State::Suspended));
    }

    #[test]
    fn windows_are_named_after_their_outputs() {
        assert_eq!(output_name(0), "NESTED-1");
        assert_eq!(output_name(2), "NESTED-3");
        // One window keeps the plain title.
        assert_eq!(window_title(0, 1), "limen");
        assert_eq!(window_title(0, 2), "limen NESTED-1");
        assert_eq!(window_title(1, 2), "limen NESTED-2");
    }
}
