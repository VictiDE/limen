//! The nested backend: limen as a window inside another Wayland compositor,
//! for development and for showing the desktop without taking over the
//! machine. See `docs/nested.md`.
//!
//! - Host: limen is a Wayland client of the compositor `WAYLAND_DISPLAY`
//!   names, with one `xdg_toplevel` (title and app id `limen`) as its one
//!   output (`host.rs`).
//! - Frames: rendered by the normal pipeline into a frame texture, then
//!   presented through Vulkan's Wayland WSI or, where that is unusable, as
//!   `wl_shm` buffers (`present.rs`). The present pass encodes to sRGB as
//!   on DRM.
//! - Frame clock: the host's frame callbacks. A frame is drawn at once when
//!   something changes and no frame is with the host; otherwise when the
//!   host's frame callback for the last one comes. A hidden window gets no
//!   callbacks, so limen draws nothing. Presentation feedback is answered
//!   from the host's (`wp_presentation`), else at the frame callback.
//! - Size and scale: the toplevel's configured size is the output's logical
//!   size, the host's preferred scale (fractional with a viewport, else
//!   integer) the output's scale (`geometry.rs`). A new size or scale is a
//!   new mode of the output; the window manager hears of it like of any
//!   output change.
//! - Input: the host seat's keyboard (with its keymap, locked modifiers,
//!   layout and repeat rate), pointer motion, buttons and scrolling go into
//!   limen's input path. Ctrl+Alt+G grabs the host's input: keyboard
//!   shortcuts inhibited and the pointer confined to the window, where the
//!   host offers that, so that Super bindings reach the nested session
//!   (`input.rs`). Over the window the host shows limen's arrow cursor
//!   (`cursor.rs`), or its theme's default cursor through
//!   `wp_cursor_shape_v1`.
//! - The host closing the window stops limen; losing the connection to the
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
use wayland_client::{Connection, EventQueue, Proxy};
use wayland_protocols::wp::{
    cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape,
    keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
    pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1::ZwpConfinedPointerV1, zwp_pointer_constraints_v1::Lifetime,
    },
};

use self::{
    geometry::{Geometry, HostScale, configured_size},
    host::{CursorTag, FrameTag, Host, HostEvent, PresentTag},
    input::{BackendKeys, GRAB_KEY_NAME, KeyVerdict},
    present::{PresentChoice, PresentOutcome, Presenter, Shm, Wsi},
    shm::ShmBuffer,
};
use crate::{
    Limen,
    backend::{Backend, drm::readback},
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

/// How long to wait for the host's first configure.
const CONFIGURE_TIMEOUT: Duration = Duration::from_secs(10);

/// `CLOCK_MONOTONIC`, the clock limen's presentation feedback uses.
const CLOCK_MONOTONIC: u32 = libc::CLOCK_MONOTONIC as u32;

/// The input grab on the host.
#[derive(Debug, Default)]
struct Grab {
    on: bool,
    inhibitor: Option<ZwpKeyboardShortcutsInhibitorV1>,
    confined: Option<ZwpConfinedPointerV1>,
    /// What the host says is in effect.
    inhibited: bool,
    confined_active: bool,
}

/// The arrow over the window, as a host cursor surface.
struct HostCursor {
    surface: wayland_client::protocol::wl_surface::WlSurface,
    _buffer: ShmBuffer,
    scale: u32,
}

impl Drop for HostCursor {
    fn drop(&mut self) {
        self.surface.destroy();
    }
}

pub struct NestedBackend {
    // Dropped in this order: the wgpu surface before the host's wl_surface,
    // the host's objects before the connection.
    presenter: Option<Presenter>,
    cursor: Option<HostCursor>,
    host: Host,
    queue: EventQueue<Host>,
    conn: Connection,

    /// The device the renderer draws with too; every submission and
    /// present goes through its submission lock.
    gpu: Arc<GpuDevice>,
    device: wgpu::Device,
    adapter: String,
    output: Output,
    output_global: GlobalId,
    start: Instant,
    render_state: OutputRenderState,
    frame: Option<(wgpu::Texture, wgpu::TextureView)>,

    geometry: Geometry,
    default_size: (u32, u32),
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
    idle_scheduled: bool,
    retry: Option<RegistrationToken>,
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

    keys: BackendKeys,
    grab: Grab,
    exit_error: Option<String>,
    handle: LoopHandle<'static, Limen>,
}

impl std::fmt::Debug for NestedBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NestedBackend")
            .field("geometry", &self.geometry)
            .field("presenter", &self.presenter)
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
/// where the window can be presented from, else a GPU that can present to
/// the window, else any GPU, else a software adapter. `software` asks for
/// a CPU adapter (tests).
fn choose_adapter(
    adapters: &[wgpu::Adapter],
    surface: Option<&wgpu::Surface<'_>>,
    main_device: Option<libc::dev_t>,
    software: bool,
) -> Option<wgpu::Adapter> {
    let is_cpu = |a: &wgpu::Adapter| a.get_info().device_type == wgpu::DeviceType::Cpu;
    let presents = |a: &wgpu::Adapter| surface.is_none_or(|s| a.is_surface_supported(s));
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

impl NestedBackend {
    /// Connects to the host, makes the window, waits for its first
    /// configure, opens the GPU and the presentation path, and inserts the
    /// host connection into the event loop.
    pub fn new(
        display: &DisplayHandle,
        handle: &LoopHandle<'static, Limen>,
        options: NestedOptions,
        default_size: (u32, u32),
        software: bool,
    ) -> anyhow::Result<(Arc<GpuDevice>, Self)> {
        let (conn, mut queue, mut host) = Host::connect()?;
        tracing::info!(protocols = ?host.protocols(), "nested: connected to the host compositor");
        // Seat capabilities, the keymap, the dmabuf feedback, the clock.
        queue
            .roundtrip(&mut host)
            .context("talking to the host compositor")?;
        let configured = host::dispatch_until(
            &conn,
            &mut queue,
            &mut host,
            Instant::now() + CONFIGURE_TIMEOUT,
            |h| h.configured,
        )?;
        anyhow::ensure!(
            configured,
            "the host compositor did not configure the window within {CONFIGURE_TIMEOUT:?}"
        );

        // The GPU: an instance, the window's Vulkan surface, an adapter.
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(descriptor);
        let surface = if options.present == PresentChoice::Shm {
            None
        } else {
            let display_ptr = NonNull::new(conn.backend().display_ptr().cast())
                .context("no wl_display pointer")?;
            let surface_ptr =
                NonNull::new(host.surface.id().as_ptr().cast()).context("no wl_surface pointer")?;
            let target = wgpu::SurfaceTargetUnsafe::RawHandle {
                raw_display_handle: Some(wgpu::rwh::RawDisplayHandle::Wayland(
                    wgpu::rwh::WaylandDisplayHandle::new(display_ptr),
                )),
                raw_window_handle: wgpu::rwh::RawWindowHandle::Wayland(
                    wgpu::rwh::WaylandWindowHandle::new(surface_ptr),
                ),
            };
            // SAFETY: the wl_display and wl_surface live in `conn` and
            // `host`, which the backend keeps until after the surface (the
            // presenter) is dropped.
            match unsafe { instance.create_surface_unsafe(target) } {
                Ok(s) => Some(s),
                Err(e) => {
                    anyhow::ensure!(
                        options.present == PresentChoice::Auto,
                        "cannot make a Vulkan surface for the window: {e}"
                    );
                    tracing::warn!("nested: no Vulkan surface for the window: {e}");
                    None
                }
            }
        };
        let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
        let adapter = choose_adapter(&adapters, surface.as_ref(), host.main_device, software)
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

        // The first configure.
        let mut pending_ack = None;
        let mut logical = (default_size.0 as i32, default_size.1 as i32);
        let mut fractional_120 = None;
        let mut buffer_scale = None;
        let mut suspended = false;
        for event in std::mem::take(&mut host.events) {
            match event {
                HostEvent::Configure {
                    size,
                    bounds,
                    serial,
                    suspended: s,
                } => {
                    logical = configured_size(size, None, default_size, bounds);
                    pending_ack = Some(serial);
                    suspended = s;
                }
                HostEvent::PreferredScale(v) => fractional_120 = Some(v),
                HostEvent::PreferredBufferScale(n) => buffer_scale = Some(n),
                other => host.events.push(other),
            }
        }
        let geometry = Geometry {
            logical,
            scale: scale_for(&host, fractional_120, buffer_scale),
        };
        let physical = geometry.physical();

        let presenter = {
            let shm = |host: &Host| -> anyhow::Result<Presenter> {
                let shm = host
                    .shm
                    .clone()
                    .context("the host offers no wl_shm for the fallback")?;
                Ok(Presenter::Shm(Shm::new(shm, physical)))
            };
            match (options.present, surface) {
                (PresentChoice::Shm, _) | (PresentChoice::Auto, None) => shm(&host)?,
                (choice, Some(surface)) => {
                    match Wsi::new(surface, &gpu.adapter, &gpu.device, physical) {
                        Ok(w) => Presenter::Wsi(w),
                        Err(e) if choice == PresentChoice::Auto => {
                            tracing::warn!("nested: Vulkan WSI unusable ({e:#}); using wl_shm");
                            shm(&host)?
                        }
                        Err(e) => return Err(e.context("presenting through Vulkan WSI")),
                    }
                }
                (PresentChoice::Wsi, None) => unreachable!("a surface was made or start failed"),
            }
        };

        let output = Output::new(
            "NESTED-1".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "VictiDE".to_string(),
                model: "limen nested".to_string(),
            },
        );
        let refresh_mhz = 60_000;
        let mode = Mode {
            size: (physical.0 as i32, physical.1 as i32).into(),
            refresh: refresh_mhz,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(geometry.scale.output_scale()),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let output_global = output.create_global::<Limen>(display);

        let fd: OwnedFd = conn
            .backend()
            .poll_fd()
            .try_clone_to_owned()
            .context("duplicating the host connection's fd")?;
        handle
            .insert_source(
                Generic::new(fd, Interest::READ, PollMode::Level),
                |_, _, state| Ok(host_readable(state)),
            )
            .map_err(|e| anyhow::anyhow!("inserting the host connection: {e}"))?;

        let mut backend = Self {
            presenter: Some(presenter),
            cursor: None,
            host,
            queue,
            conn,
            device: gpu.device.clone(),
            gpu: Arc::clone(&gpu),
            adapter: adapter_name,
            output,
            output_global,
            start: Instant::now(),
            render_state: OutputRenderState::default(),
            frame: None,
            geometry,
            default_size,
            refresh_mhz,
            fractional_120,
            buffer_scale,
            pending_ack,
            presented_once: false,
            frame_wanted: false,
            callback_pending: false,
            idle_scheduled: false,
            retry: None,
            waiting_for_buffer: false,
            next_frame_id: 0,
            feedback: Vec::new(),
            callback_feedback: Vec::new(),
            presented: 0,
            shown: 0,
            commits: Vec::new(),
            suspended,
            keys: BackendKeys::default(),
            grab: Grab::default(),
            exit_error: None,
            handle: handle.clone(),
        };
        backend.set_window_geometry();
        let _ = backend.conn.flush();
        tracing::info!(
            adapter = %backend.adapter,
            logical = ?backend.geometry.logical,
            scale = ?backend.geometry.scale,
            present = ?backend.presenter.as_ref().map(Presenter::describe),
            "nested: window configured"
        );
        Ok((gpu, backend))
    }

    /// The outputs, one per window.
    pub fn outputs(&self) -> Vec<Output> {
        vec![self.output.clone()]
    }

    pub fn output_global(&self, output: &Output) -> Option<&GlobalId> {
        (output == &self.output).then_some(&self.output_global)
    }

    /// A window cannot be switched off: its output stays enabled.
    pub fn set_enabled(&mut self, _display: &DisplayHandle, output: &Output, enabled: bool) -> bool {
        if !enabled && output == &self.output {
            tracing::warn!(
                output = output.name(),
                "a nested output cannot be disabled; close its window instead"
            );
        }
        false
    }

    pub fn is_enabled(&self, output: &Output) -> bool {
        output == &self.output
    }

    pub fn now(&self) -> Duration {
        self.start.elapsed()
    }

    pub fn frame_pending(&self) -> bool {
        self.frame_wanted
    }

    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        self.frame_wanted = true;
        self.wake(handle);
    }

    /// Draws soon if a frame is wanted and may be drawn: no frame waits
    /// for the host's frame callback, no present is to be retried.
    fn wake(&mut self, handle: &LoopHandle<'static, Limen>) {
        if self.idle_scheduled
            || !self.frame_wanted
            || self.callback_pending
            || self.retry.is_some()
            || self.waiting_for_buffer
            || self.exit_error.is_some()
        {
            return;
        }
        self.idle_scheduled = true;
        handle.insert_idle(frame);
    }

    /// What one frame renders into: the frame texture, made at the
    /// window's buffer size.
    pub fn frame_parts(
        &mut self,
        output: &Output,
    ) -> Option<(RenderTarget<'_>, &mut OutputRenderState)> {
        if output != &self.output {
            return None;
        }
        let size = self.geometry.physical();
        let format = self
            .presenter
            .as_ref()
            .map(Presenter::format)
            .unwrap_or(present::SHM_FORMAT);
        if self
            .frame
            .as_ref()
            .is_none_or(|(t, _)| (t.width(), t.height()) != size || t.format() != format)
        {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("nested frame"),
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
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.frame = Some((texture, view));
        }
        let (texture, view) = self.frame.as_ref().unwrap();
        Some((
            RenderTarget {
                view,
                format: texture.format(),
                size,
                encoding: OutputEncoding::default(),
            },
            &mut self.render_state,
        ))
    }

    /// The frame was rendered into the frame texture: present it.
    pub fn frame_submitted(
        &mut self,
        _output: &Output,
        mut feedback: OutputPresentationFeedback,
        _time: Time<Monotonic>,
        _refresh: Refresh,
    ) {
        let (Some(presenter), Some((texture, _))) = (self.presenter.as_mut(), self.frame.as_ref())
        else {
            feedback.discarded();
            return;
        };
        let id = self.next_frame_id;
        self.next_frame_id += 1;
        let qh = self.queue.handle();
        let host = &self.host;
        let pending_ack = &mut self.pending_ack;
        let outcome = presenter.present(&self.gpu, texture, &host.surface, &qh, || {
            if let Some(serial) = pending_ack.take() {
                host.xdg_surface.ack_configure(serial);
            }
            host.surface.frame(&qh, FrameTag);
            if let Some(p) = &host.presentation {
                p.feedback(&host.surface, &qh, PresentTag(id));
            }
        });
        match outcome {
            Ok(PresentOutcome::Committed) => {
                self.callback_pending = true;
                self.presented_once = true;
                self.presented += 1;
                if self.host.presentation.is_some() {
                    // A host that never answers (a hidden window) must not
                    // make this grow without end.
                    if self.commits.len() >= 64 {
                        self.commits.remove(0);
                    }
                    self.commits.push((id, self.presented));
                    self.feedback.push((id, feedback));
                } else {
                    self.callback_feedback.push(feedback);
                }
            }
            Ok(PresentOutcome::Retry(after)) => {
                feedback.discarded();
                self.not_shown();
                self.arm_retry(after);
            }
            Ok(PresentOutcome::WaitForBuffer) => {
                feedback.discarded();
                self.not_shown();
                self.waiting_for_buffer = true;
            }
            Err(e) => {
                tracing::error!("nested: presenting a frame: {e:#}");
                feedback.discarded();
                self.not_shown();
                self.arm_retry(Duration::from_secs(1));
            }
        }
        if let Err(e) = self.conn.flush() {
            tracing::warn!("nested: writing to the host: {e}");
        }
    }

    /// Frames committed to the host so far (`Backend::frames_submitted`).
    pub fn frames_submitted(&self, _output: &Output) -> u64 {
        self.presented
    }

    /// The last committed frame the host has shown.
    pub fn frames_presented(&self, _output: &Output) -> u64 {
        self.shown
    }

    /// Whether the host shows the window anywhere: not while it says the
    /// window is suspended. A host without the `suspended` state (or a
    /// window merely hidden without it) counts as showing it.
    pub fn output_visible(&self, _output: &Output) -> bool {
        !self.suspended
    }

    /// Whether frame `n` (or a later one) is what the host shows, or the
    /// first thing it will show: shown, or committed while the window is
    /// suspended (the host shows a window's last committed buffer when it
    /// shows it again). See `Backend::frame_shown`.
    pub fn frame_shown(&self, _output: &Output, n: u64) -> bool {
        frame_shown(self.shown, self.presented, self.suspended, n)
    }

    /// See `Backend::forget_frames`. Also lets the next frame be committed
    /// without waiting for the host's frame callback of the last one,
    /// where presenting never waits in the driver: a hidden window may get
    /// no callbacks, and the lock frame must be the host's buffer before
    /// the window is shown again.
    pub fn forget_frames(&mut self) {
        self.render_state.forget();
        if self.presenter.as_ref().is_some_and(Presenter::never_waits) {
            self.callback_pending = false;
            self.wake(&self.handle.clone());
        }
    }

    /// A rendered frame did not reach the host: draw it again later.
    fn not_shown(&mut self) {
        self.render_state.reset_damage();
        self.frame_wanted = true;
    }

    fn arm_retry(&mut self, after: Duration) {
        if self.retry.is_some() {
            return;
        }
        let token = self
            .handle
            .insert_source(Timer::from_duration(after), |_, _, state| {
                let handle = state.loop_handle.clone();
                with_nested(state, |b| {
                    b.retry = None;
                    b.wake(&handle);
                });
                TimeoutAction::Drop
            });
        self.retry = token.ok();
    }

    /// Reads back the last rendered frame.
    pub fn read_last_frame(&self, _output: &Output) -> anyhow::Result<RgbaImage> {
        let (texture, _) = self.frame.as_ref().context("no frame rendered yet")?;
        readback::read_texture(&self.gpu, texture, false)
    }

    /// Why limen has to stop, if the host went away.
    pub fn exit_error(&self) -> Option<&str> {
        self.exit_error.as_deref()
    }

    /// For the debug socket and logs.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "kind": "nested",
            "adapter": self.adapter,
            "present": self.presenter.as_ref().map(Presenter::describe),
            "logical_size": [self.geometry.logical.0, self.geometry.logical.1],
            "buffer_size": self.geometry.physical(),
            "scale": self.geometry.scale.value(),
            "presented": self.presented,
            "grab": {
                "on": self.grab.on,
                "shortcuts_inhibited": self.grab.inhibited,
                "pointer_confined": self.grab.confined_active,
            },
            "host_protocols": self.host.protocols(),
        })
    }

    /// The window's state on the host that follows its size and scale;
    /// applied with the next commit.
    fn set_window_geometry(&mut self) {
        let (w, h) = self.geometry.logical;
        match (&self.host.viewport, self.geometry.scale) {
            (Some(viewport), _) => {
                self.host.surface.set_buffer_scale(1);
                viewport.set_destination(w, h);
            }
            (None, scale) => {
                let n = match scale {
                    HostScale::Integer(n) => n,
                    HostScale::Fractional(s) => s.ceil() as i32,
                };
                self.host.surface.set_buffer_scale(n.max(1));
            }
        }
        let qh = self.queue.handle();
        let region = self.host.compositor.create_region(&qh, ());
        region.add(0, 0, w, h);
        self.host.surface.set_opaque_region(Some(&region));
        region.destroy();
    }

    fn set_title(&self) {
        let title = match (
            &self.grab,
            self.host.inhibit_manager.is_some() || self.host.constraints.is_some(),
        ) {
            (g, _) if !g.on => host::TITLE.to_string(),
            (_, false) => format!("{} [no input grab on this host]", host::TITLE),
            (g, true) => format!(
                "{} [input grabbed{}: {GRAB_KEY_NAME} releases]",
                host::TITLE,
                if g.inhibited {
                    ""
                } else {
                    ", shortcuts not inhibited"
                }
            ),
        };
        self.host.toplevel.set_title(title);
    }

    fn toggle_grab(&mut self) {
        let qh = self.queue.handle();
        if self.grab.on {
            if let Some(i) = self.grab.inhibitor.take() {
                i.destroy();
            }
            if let Some(c) = self.grab.confined.take() {
                c.destroy();
            }
            self.grab = Grab::default();
            tracing::info!("nested: input released");
        } else {
            self.grab.on = true;
            if let (Some(manager), Some(seat)) = (&self.host.inhibit_manager, &self.host.seat) {
                self.grab.inhibitor =
                    Some(manager.inhibit_shortcuts(&self.host.surface, seat, &qh, ()));
            }
            if let (Some(constraints), Some(pointer)) = (&self.host.constraints, &self.host.pointer)
            {
                self.grab.confined = Some(constraints.confine_pointer(
                    &self.host.surface,
                    pointer,
                    None,
                    Lifetime::Persistent,
                    &qh,
                    (),
                ));
            }
            tracing::info!(
                inhibit = self.grab.inhibitor.is_some(),
                confine = self.grab.confined.is_some(),
                "nested: input grabbed ({GRAB_KEY_NAME} releases)"
            );
        }
        self.set_title();
    }

    /// Shows limen's cursor over the window: the host's default shape, or
    /// the arrow as a cursor surface.
    fn set_cursor(&mut self, serial: u32) {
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
        let scale = self.geometry.scale.value().ceil().max(1.0) as u32;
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

    fn answer_feedback(
        &mut self,
        id: u64,
        time: Duration,
        refresh: Duration,
        seq: u64,
        flags: u32,
    ) {
        let Some(i) = self.feedback.iter().position(|(f, _)| *f == id) else {
            return;
        };
        let (_, mut feedback) = self.feedback.swap_remove(i);
        let time = match self.host.presentation_clock {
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
    let fractional = if host.fractional.is_some() && host.viewport.is_some() {
        fractional_120
    } else {
        None
    };
    HostScale::choose(fractional, buffer_scale)
}

/// Draws a frame if one is wanted and may be drawn now.
fn frame(state: &mut Limen) {
    let go = with_nested(state, |b| {
        b.idle_scheduled = false;
        if !b.frame_wanted
            || b.callback_pending
            || b.retry.is_some()
            || b.waiting_for_buffer
            || b.exit_error.is_some()
        {
            return false;
        }
        b.frame_wanted = false;
        true
    });
    if go == Some(true) {
        let output = state.backend.output();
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
    let handle = state.loop_handle.clone();
    match event {
        HostEvent::Configure {
            size,
            bounds,
            serial,
            suspended,
        } => {
            let changed = with_nested(state, |b| {
                if b.suspended != suspended {
                    tracing::debug!(
                        suspended,
                        "nested: the host suspends the window or shows it"
                    );
                    b.suspended = suspended;
                }
                let logical =
                    configured_size(size, Some(b.geometry.logical), b.default_size, bounds);
                if logical == b.geometry.logical && b.presented_once && b.pending_ack.is_none() {
                    // Nothing to redraw for: acknowledge at once. (With an
                    // earlier configure still waiting for its frame, this
                    // one replaces it and is acknowledged with that frame.)
                    b.host.xdg_surface.ack_configure(serial);
                    b.host.surface.commit();
                    false
                } else {
                    b.pending_ack = Some(serial);
                    let changed = logical != b.geometry.logical;
                    b.geometry.logical = logical;
                    changed
                }
            });
            if changed == Some(true) {
                geometry_changed(state);
            }
            state.mark_changed();
        }
        HostEvent::Close => {
            tracing::info!("nested: the host closed the window; stopping");
            state.loop_signal.stop();
        }
        HostEvent::FrameDone => {
            with_nested(state, |b| {
                b.callback_pending = false;
                if b.host.presentation.is_none() {
                    // The callback rides on the last commit.
                    b.shown = b.presented;
                }
                for mut f in std::mem::take(&mut b.callback_feedback) {
                    f.presented::<_, Monotonic>(
                        smithay::utils::Clock::<Monotonic>::new().now(),
                        Refresh::Unknown,
                        0,
                        Kind::empty(),
                    );
                }
                b.wake(&handle);
            });
        }
        HostEvent::Presented {
            id,
            time,
            refresh,
            seq,
            flags,
        } => {
            let changed = with_nested(state, |b| {
                if let Some(&(_, n)) = b.commits.iter().find(|(f, _)| *f == id) {
                    b.shown = b.shown.max(n);
                }
                // Feedback comes in commit order: older ones are done too.
                b.commits.retain(|(f, _)| *f > id);
                b.answer_feedback(id, time, refresh, seq, flags);
                // The host's refresh is the output's.
                let mhz = if refresh.is_zero() {
                    0
                } else {
                    (1e12 / refresh.as_nanos() as f64).round() as i32
                };
                if mhz > 0 && (mhz - b.refresh_mhz).abs() > 500 {
                    b.refresh_mhz = mhz;
                    true
                } else {
                    false
                }
            });
            if changed == Some(true) {
                set_output_mode(state);
            }
        }
        HostEvent::Discarded { id } => {
            with_nested(state, |b| {
                b.commits.retain(|(f, _)| *f != id);
                if let Some(i) = b.feedback.iter().position(|(f, _)| *f == id) {
                    let (_, mut f) = b.feedback.swap_remove(i);
                    f.discarded();
                }
            });
        }
        HostEvent::PreferredScale(v) => rescale(state, Some(Some(v)), None),
        HostEvent::PreferredBufferScale(n) => rescale(state, None, Some(Some(n))),
        HostEvent::Keymap(text) => {
            if let Some(keyboard) = state.seat.get_keyboard() {
                match keyboard.set_keymap_from_string(state, text) {
                    Ok(()) => tracing::debug!("nested: took the host's keymap"),
                    Err(e) => tracing::warn!("nested: the host's keymap does not load: {e:?}"),
                }
            }
        }
        HostEvent::KeyboardEnter => {}
        HostEvent::KeyboardLeave => {
            let keys = with_nested(state, |b| b.keys.release_all()).unwrap_or_default();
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
        HostEvent::PointerEnter { serial, x, y } => {
            with_nested(state, |b| b.set_cursor(serial));
            state.inject(InputEvent::PointerMotion { x, y });
        }
        HostEvent::PointerLeave => {}
        HostEvent::Pointer(event) => state.inject(event),
        HostEvent::Confined(on) => {
            with_nested(state, |b| {
                b.grab.confined_active = on;
            });
        }
        HostEvent::ShortcutsInhibited(on) => {
            with_nested(state, |b| {
                if b.grab.on {
                    b.grab.inhibited = on;
                    b.set_title();
                }
            });
        }
        HostEvent::BufferReleased(slot) => {
            with_nested(state, |b| {
                if let Some(p) = b.presenter.as_mut() {
                    p.released(slot);
                }
                if b.waiting_for_buffer {
                    b.waiting_for_buffer = false;
                    b.wake(&handle);
                }
            });
        }
    }
}

/// The host's scale preference changed.
fn rescale(state: &mut Limen, fractional: Option<Option<u32>>, buffer: Option<Option<i32>>) {
    let changed = with_nested(state, |b| {
        if let Some(v) = fractional {
            b.fractional_120 = v;
        }
        if let Some(n) = buffer {
            b.buffer_scale = n;
        }
        let scale = scale_for(&b.host, b.fractional_120, b.buffer_scale);
        let changed = scale != b.geometry.scale;
        b.geometry.scale = scale;
        changed
    });
    if changed == Some(true) {
        tracing::info!("nested: the host's scale changed");
        geometry_changed(state);
        state.mark_changed();
    }
}

/// Sets the output's mode from the window's buffer size and the host's
/// refresh.
fn set_output_mode(state: &mut Limen) {
    with_nested(state, |b| {
        let physical = b.geometry.physical();
        let mode = Mode {
            size: (physical.0 as i32, physical.1 as i32).into(),
            refresh: b.refresh_mhz,
        };
        b.output.change_current_state(
            Some(mode),
            None,
            Some(b.geometry.scale.output_scale()),
            None,
        );
        b.output.set_preferred(mode);
    });
}

/// The window's size or scale changed: a new mode for the output, the
/// presentation path resized, the scene's output area and everything laid
/// out on it.
fn geometry_changed(state: &mut Limen) {
    set_output_mode(state);
    let logical = with_nested(state, |b| {
        let physical = b.geometry.physical();
        if let Some(p) = b.presenter.as_mut() {
            p.resize(&b.device, physical);
        }
        b.set_window_geometry();
        b.render_state.reset_damage();
        tracing::info!(
            logical = ?b.geometry.logical,
            buffer = ?physical,
            scale = b.geometry.scale.value(),
            "nested: new output mode"
        );
        b.geometry.logical
    });
    if logical.is_none() {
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
        // The Vulkan surface goes before the wl_surface it was made on.
        // Dropping its swapchain makes wgpu-hal wait for the device to be
        // idle without a bound: wait with one first, and leave the
        // swapchain to the process's exit if the GPU does not finish.
        match wait_for_gpu(&self.device, None, GPU_WAIT) {
            Ok(()) => self.presenter = None,
            Err(e) => {
                tracing::error!("{e:#}; leaking the swapchain instead of waiting for the GPU");
                std::mem::forget(self.presenter.take());
            }
        }
        if let Some(i) = self.grab.inhibitor.take() {
            i.destroy();
        }
        if let Some(c) = self.grab.confined.take() {
            c.destroy();
        }
        self.cursor = None;
        for (_, mut f) in self.feedback.drain(..) {
            f.discarded();
        }
        for mut f in self.callback_feedback.drain(..) {
            f.discarded();
        }
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::{frame_shown, host::has_state};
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
}
