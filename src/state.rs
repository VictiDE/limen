//! The one state struct the event loop owns.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context;
use calloop::{
    EventLoop, Interest, LoopHandle, LoopSignal, Mode as PollMode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    desktop::{PopupManager, utils::OutputPresentationFeedback},
    input::{Seat, SeatState, keyboard::XkbConfig},
    reexports::{
        wayland_protocols::{
            wp::presentation_time::server::wp_presentation_feedback,
            xdg::shell::server::xdg_toplevel,
        },
        wayland_server::{
            Display, DisplayHandle, ListeningSocket,
            backend::{ClientData, ClientId, DisconnectReason},
        },
    },
    utils::{Clock, Logical, Monotonic, Rectangle},
    wayland::{
        compositor::{CompositorClientState, CompositorState},
        dmabuf::DmabufState,
        output::OutputManagerState,
        presentation::{PresentationState, Refresh},
        shell::{
            wlr_layer::WlrLayerShellState,
            xdg::{XdgShellState, decoration::XdgDecorationState},
        },
        shm::ShmState,
        xdg_activation::XdgActivationState,
    },
};

use crate::{
    backend::{
        Backend, BackendKind, DrmBackend, DrmOptions, HeadlessBackend, NestedBackend, NestedOptions,
    },
    input::InputState,
    motion::{Motion, property},
    protocol::{
        dmabuf::DmabufGlobals,
        idle::Idle,
        lock::SessionLock,
        materials::MaterialsState,
        wm::{HoldTimeouts, WmState},
    },
    render::{
        GpuDevice, Renderer,
        capture::RgbaImage,
        color::Srgb8,
        frame::{FrameOutcome, render_frame_with_cursor},
    },
    scene::{NodeBox, NodeId, Placement, Scene, placement},
};

/// The default background: a dark blue-grey, as 8-bit sRGB.
pub const DEFAULT_BACKGROUND: Srgb8 = Srgb8::new(0x20, 0x28, 0x38);

/// Everything needed to start a compositor.
#[derive(Debug, Clone)]
pub struct Options {
    pub backend: BackendKind,
    /// Socket name inside the runtime directory, or an absolute path. `None`
    /// takes the first free `wayland-N`.
    pub socket: Option<String>,
    /// Where sockets go; `None` means `$XDG_RUNTIME_DIR`.
    pub runtime_dir: Option<PathBuf>,
    /// Size of the headless output in pixels; the nested window's size
    /// when the host leaves it to limen.
    pub size: (u32, u32),
    /// Refresh rate of the headless output in millihertz.
    pub refresh_mhz: u32,
    pub background: Srgb8,
    /// Render on a software (CPU) Vulkan adapter such as lavapipe, even if a
    /// GPU is present. Tests use this for reproducible pictures.
    pub software_gpu: bool,
    /// The window manager's socket, named like `socket`. `None` appends
    /// `-wm` to the main socket's name.
    pub wm_socket: Option<String>,
    /// Place windows that no window manager placed in equal columns.
    /// Without it, such windows are not shown.
    pub fallback_placement: bool,
    /// How long limen holds things back for the window manager.
    pub hold_timeouts: HoldTimeouts,
    /// Headless only: motion time advances only through
    /// [`Limen::advance_clock`], so tests can step it.
    pub manual_clock: bool,
    /// Keep a [`FrameRecord`] of every rendered frame in `Limen::frame_log`.
    pub record_frames: bool,
    /// High-contrast mode: materials are opaque fills.
    pub high_contrast: bool,
    /// A GPU device to render with instead of creating one. Tests that run
    /// many compositors in one process share one device: the NVIDIA driver
    /// can deadlock when one thread destroys a device while others use
    /// theirs. `software_gpu` is ignored then.
    pub gpu: Option<Arc<GpuDevice>>,
    /// Settings of the DRM backend.
    pub drm: DrmOptions,
    /// Settings of the nested backend.
    pub nested: NestedOptions,
    /// Offer `zwp_linux_dmabuf_v1` where the GPU can import dmabufs.
    pub dmabuf: bool,
    /// Offer `wp_linux_drm_syncobj_manager_v1` (explicit sync) with dmabufs.
    pub explicit_sync: bool,
    /// The client protocols: output scale, cursor.
    pub clients: crate::protocol::clients::ClientOptions,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            backend: BackendKind::Headless,
            socket: None,
            runtime_dir: None,
            size: (1280, 720),
            refresh_mhz: 60_000,
            background: DEFAULT_BACKGROUND,
            software_gpu: false,
            wm_socket: None,
            fallback_placement: false,
            hold_timeouts: HoldTimeouts::default(),
            manual_clock: false,
            record_frames: false,
            high_contrast: false,
            gpu: None,
            drm: DrmOptions::default(),
            nested: NestedOptions::default(),
            dmabuf: true,
            explicit_sync: true,
            clients: Default::default(),
        }
    }
}

/// Parses `WIDTHxHEIGHT`.
pub fn parse_size(s: &str) -> Result<(u32, u32), String> {
    let parsed = s
        .split_once('x')
        .and_then(|(w, h)| Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?)));
    match parsed {
        Some((w, h)) if w > 0 && h > 0 => Ok((w, h)),
        _ => Err(format!(
            "{s:?} is not a size (expected WIDTHxHEIGHT, e.g. 1280x720)"
        )),
    }
}

/// Per-client data.
#[derive(Debug, Default)]
pub struct ClientState {
    pub compositor_state: CompositorClientState,
    /// Connected through the window manager's socket: may see and bind
    /// `limen_window_manager_v1`.
    pub privileged: bool,
    /// Connected through a `wp_security_context_v1` listener (a sandbox):
    /// sees no privileged globals (`protocol::security::is_restricted`).
    pub security_context: Option<smithay::wayland::security_context::SecurityContext>,
    /// The compositor's flag for a client gone
    /// (`SelectionGlobals::client_gone`).
    pub gone: Option<Arc<std::sync::atomic::AtomicBool>>,
}

impl ClientData for ClientState {
    fn initialized(&self, client_id: ClientId) {
        tracing::debug!(?client_id, "client connected");
    }

    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        tracing::debug!(?client_id, ?reason, "client disconnected");
        if let Some(gone) = &self.gone {
            gone.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

/// What one rendered frame showed, for tests: the motion time it was made
/// at and the box of every visible node.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameRecord {
    pub time: Duration,
    pub nodes: Vec<NodeBox>,
}

/// Counters that tests and logs look at.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    /// Frames painted and submitted.
    pub rendered: u64,
    /// Times an output was due a frame but nothing had changed.
    pub unchanged: u64,
}

pub struct Limen {
    pub display_handle: DisplayHandle,
    pub loop_handle: LoopHandle<'static, Limen>,
    pub loop_signal: LoopSignal,
    pub clock: Clock<Monotonic>,
    /// Full path of the listening socket.
    pub socket_path: PathBuf,
    /// What clients put in `WAYLAND_DISPLAY`.
    pub socket_name: String,
    /// The window manager's socket, and what it puts in `WAYLAND_DISPLAY`.
    pub wm_socket_path: PathBuf,
    pub wm_socket_name: String,

    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub output_manager_state: OutputManagerState,
    pub presentation_state: PresentationState,
    pub seat_state: SeatState<Limen>,
    pub seat: Seat<Limen>,
    pub popups: PopupManager,
    pub layer_shell_state: WlrLayerShellState,
    pub activation_state: XdgActivationState,
    pub wm: WmState,
    /// `ext-session-lock-v1` (`protocol::lock`); the scene's side is
    /// `scene.lock`.
    pub session_lock: SessionLock,
    /// `ext-idle-notify-v1` and idle inhibitors (`protocol::idle`).
    pub idle: Idle,
    pub input: InputState,
    pub fallback_placement: bool,
    pub materials: MaterialsState,
    pub dmabuf_state: DmabufState,
    /// The dmabuf and explicit-sync globals; empty when the GPU cannot
    /// import dmabufs.
    pub dmabuf: DmabufGlobals,
    /// Screen capture: its globals, sessions and copies (`crate::capture`).
    pub capture: crate::capture::CaptureState,
    /// Polls the GPU while client buffers wait for it (see
    /// `render::import::Retirement`).
    retire_timer: Option<RegistrationToken>,
    /// The client-facing protocols beyond the core (`protocol::clients`).
    pub clients: crate::protocol::clients::ClientProtocols,

    pub scene: Scene,
    pub renderer: Renderer,
    pub backend: Backend,
    pub background: Srgb8,
    pub stats: FrameStats,
    /// Every rendered frame, when `Options::record_frames` is set.
    pub frame_log: Option<Vec<FrameRecord>>,

    /// Bumped by every change that can alter the picture.
    generation: u64,
    /// `generation` as of the last time an output was due a frame.
    evaluated_generation: u64,
}

impl std::fmt::Debug for Limen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Limen")
            .field("socket_path", &self.socket_path)
            .field("scene", &self.scene)
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

impl Limen {
    /// Creates the compositor: the Wayland display and its globals, the
    /// listening socket, the GPU device and the backend. Inserts its event
    /// sources into `event_loop`.
    pub fn new(event_loop: &EventLoop<'static, Limen>, options: Options) -> anyhow::Result<Self> {
        let mut display: Display<Limen> = Display::new().context("creating the Wayland display")?;
        let dh = display.handle();
        let loop_handle = event_loop.handle();

        let (gpu, backend) = match options.backend {
            BackendKind::Headless => {
                let gpu = match &options.gpu {
                    Some(gpu) => Arc::clone(gpu),
                    None => Arc::new(GpuDevice::new_headless_bounded(options.software_gpu)?),
                };
                let backend = HeadlessBackend::new(
                    &gpu,
                    &dh,
                    options.size,
                    options.refresh_mhz,
                    options.manual_clock,
                )?;
                (gpu, Backend::Headless(backend))
            }
            BackendKind::Drm => {
                let (gpu, backend) = DrmBackend::new(&dh, &loop_handle, options.drm.clone())?;
                (gpu, Backend::Drm(backend))
            }
            BackendKind::Nested => {
                let (gpu, backend) = NestedBackend::new(
                    &dh,
                    &loop_handle,
                    options.nested.clone(),
                    options.size,
                    options.software_gpu,
                )?;
                (gpu, Backend::Nested(backend))
            }
        };
        if options.backend == BackendKind::Headless {
            crate::protocol::clients::set_output_scale(backend.output(), options.clients.scale);
        }
        let mut renderer = Renderer::new(gpu, options.dmabuf);
        renderer.material.high_contrast = options.high_contrast;

        let (socket, socket_path) = bind_socket(&options)?;
        let socket_name = socket_display_name(&options.socket, &socket_path);
        let wm_socket_option = Some(match &options.wm_socket {
            Some(name) => name.clone(),
            None if options.socket.as_deref().is_some_and(|s| s.contains('/')) => {
                format!("{}-wm", socket_path.display())
            }
            None => format!("{socket_name}-wm"),
        });
        let (wm_socket, wm_socket_path) = bind_socket(&Options {
            socket: wm_socket_option.clone(),
            ..options.clone()
        })?;
        let wm_socket_name = socket_display_name(&wm_socket_option, &wm_socket_path);

        for (socket, privileged) in [(socket, false), (wm_socket, true)] {
            loop_handle
                .insert_source(
                    Generic::new(socket, Interest::READ, PollMode::Level),
                    move |_, socket, state| {
                        while let Some(stream) = socket.accept()? {
                            if privileged {
                                // One process at a time on the window
                                // manager's socket (`protocol::wm`).
                                state.wm_socket_accepted(stream);
                                continue;
                            }
                            let data = ClientState {
                                gone: Some(Arc::clone(&state.clients.selection.client_gone)),
                                ..ClientState::default()
                            };
                            if let Err(err) =
                                state.display_handle.insert_client(stream, Arc::new(data))
                            {
                                tracing::warn!("cannot add a client: {err}");
                            }
                        }
                        Ok(PostAction::Continue)
                    },
                )
                .map_err(|e| anyhow::anyhow!("inserting the socket source: {e}"))?;
        }

        // The display is moved into its callback; only its fd is polled.
        let display_fd = display
            .backend()
            .poll_fd()
            .try_clone_to_owned()
            .context("duplicating the display fd")?;
        loop_handle
            .insert_source(
                Generic::new(display_fd, Interest::READ, PollMode::Level),
                move |_, _, state| {
                    display.dispatch_clients(state)?;
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the display source: {e}"))?;

        let clock = Clock::<Monotonic>::new();
        // Version 6: the preferred buffer scale and transform are sent
        // (`protocol::surface`).
        let compositor_state = CompositorState::new_v6::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, Vec::new());
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let layer_shell_state = WlrLayerShellState::new::<Self>(&dh);
        let activation_state = XdgActivationState::new::<Self>(&dh);
        let wm = WmState::new(&dh, options.hold_timeouts);
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        // Their events come from the backend (headless: from tests).
        seat.add_keyboard(XkbConfig::default(), 600, 25)
            .context("creating the keyboard (xkb keymap)")?;
        seat.add_pointer();
        seat.add_touch();
        let materials = MaterialsState::new(&dh, options.high_contrast);
        let session_lock = SessionLock::new(&dh);
        let idle = Idle::new(&dh, loop_handle.clone());
        let capture = crate::capture::CaptureState::new(&dh, &renderer);
        let clients = crate::protocol::clients::ClientProtocols::new(
            &dh,
            &options.clients,
            matches!(backend, Backend::Drm(_)),
        );

        let output_area = output_area(backend.output());
        let scene = Scene::new(backend.output().clone(), output_area);
        let mut state = Self {
            display_handle: dh,
            loop_handle,
            loop_signal: event_loop.get_signal(),
            clock,
            socket_path,
            socket_name,
            wm_socket_path,
            wm_socket_name,
            compositor_state,
            shm_state,
            xdg_shell_state,
            xdg_decoration_state,
            output_manager_state,
            presentation_state,
            seat_state,
            seat,
            popups: PopupManager::default(),
            materials,
            dmabuf_state: DmabufState::new(),
            dmabuf: DmabufGlobals::default(),
            capture,
            retire_timer: None,
            clients,
            layer_shell_state,
            activation_state,
            wm,
            session_lock,
            idle,
            input: InputState::default(),
            fallback_placement: options.fallback_placement,
            scene,
            renderer,
            backend,
            background: options.background,
            stats: FrameStats::default(),
            frame_log: options.record_frames.then(Vec::new),
            generation: 1,
            evaluated_generation: 0,
        };
        state.create_dmabuf_globals(options.explicit_sync);
        if let Some(dir) = options.clients.config.dir.clone() {
            let config = crate::config::load(&dir);
            state.apply_config_at_start(&config);
            state.watch_config(dir);
        }
        if let Some(xwayland) = options.clients.xwayland.clone()
            && let Err(err) = state.start_xwayland(xwayland)
        {
            tracing::error!("X11 programs cannot run: {err:#}");
        }
        // The first frame shows the empty background.
        state.schedule_frame();
        Ok(state)
    }

    /// Whether clients are offered `zwp_linux_dmabuf_v1`.
    pub fn dmabuf_available(&self) -> bool {
        self.dmabuf.dmabuf.is_some()
    }

    /// Whether clients are offered `wp_linux_drm_syncobj_manager_v1`.
    pub fn explicit_sync_available(&self) -> bool {
        self.dmabuf.syncobj.is_some()
    }

    /// Call after every dispatch of the event loop.
    pub fn after_dispatch(&mut self) {
        self.popups.cleanup();
        self.lock_after_dispatch();
        self.after_dispatch_clients();
        self.wm_maybe_start_update();
        self.release_retired_buffers();
        self.capture_after_dispatch();
        if let Err(err) = self.display_handle.flush_clients() {
            tracing::warn!("flushing clients: {err}");
        }
    }

    /// Gives clients back the buffers the GPU is done with; while some are
    /// still waiting, polls again shortly.
    fn release_retired_buffers(&mut self) {
        let waiting = self.renderer.retirement.collect(&self.renderer.gpu.device);
        if !waiting || self.retire_timer.is_some() {
            return;
        }
        let timer = Timer::from_duration(Duration::from_millis(1));
        let token = self.loop_handle.insert_source(timer, |_, _, state| {
            if state
                .renderer
                .retirement
                .collect(&state.renderer.gpu.device)
            {
                TimeoutAction::ToDuration(Duration::from_millis(1))
            } else {
                state.retire_timer = None;
                TimeoutAction::Drop
            }
        });
        match token {
            Ok(token) => self.retire_timer = Some(token),
            Err(err) => tracing::error!("cannot insert the buffer release timer: {err}"),
        }
    }

    /// Records that the picture may have changed and asks for a frame.
    pub fn mark_changed(&mut self) {
        self.generation += 1;
        self.schedule_frame();
    }

    pub fn schedule_frame(&mut self) {
        self.backend.schedule_frame(&self.loop_handle);
    }

    /// True when no change is waiting to be looked at by a frame: every
    /// commit so far has been rendered or found to change nothing, and
    /// nothing is moving.
    pub fn frame_is_current(&self) -> bool {
        self.frame_done() && !self.scene.is_moving()
    }

    /// True when every change so far has been looked at by a frame, even if
    /// something is still moving (with the manual clock, motion only goes on
    /// when the clock is advanced).
    pub fn frame_done(&self) -> bool {
        self.evaluated_generation == self.generation && !self.backend.frame_pending()
    }

    /// Advances the headless backend's manual clock (see
    /// `Options::manual_clock`) and asks for a frame if anything moves.
    pub fn advance_clock(&mut self, by: Duration) {
        self.backend.advance_clock(by);
        if self.scene.is_moving() {
            self.mark_changed();
        }
    }

    /// The window policy hook, called when a toplevel appears or goes away
    /// and when the window manager goes away.
    ///
    /// The window manager places windows through
    /// `limen_window_management_v1`; until one has, windows are not shown.
    /// With `--fallback-placement`, windows that no window manager placed
    /// are put into equal columns while no window manager is bound.
    pub(crate) fn windows_changed(&mut self) {
        if !self.fallback_placement || self.wm.is_bound() {
            return;
        }
        for (id, geometry) in placement::arrange(&self.scene) {
            self.set_window_geometry(id, geometry);
        }
        self.fallback_focus(None);
    }

    /// Puts a window at `geometry` (output coordinates of its window
    /// geometry) at once and asks the client for that size. The fallback
    /// placement's entry point.
    pub fn set_window_geometry(&mut self, id: NodeId, geometry: Rectangle<i32, Logical>) {
        let now = self.backend.now();
        let Some(node) = self.scene.node_mut(id) else {
            return;
        };
        if node.placement == Placement::None {
            node.placement = Placement::Fallback;
        }
        node.props.set_motion(property::ALL, Motion::Instant);
        node.props
            .position
            .set_target([f64::from(geometry.loc.x), f64::from(geometry.loc.y)], now);
        node.proposed_size = Some(geometry.size);
        let toplevel = node.toplevel().clone();
        toplevel.with_pending_state(|state| {
            state.size = Some(geometry.size);
        });
        // The initial configure is sent in reply to the initial commit.
        if toplevel.is_initial_configure_sent() {
            toplevel.send_pending_configure();
        }
        self.mark_changed();
    }

    /// The output is due a frame: advance motion, render if anything
    /// changed, then answer frame callbacks. Called by the backend.
    pub fn output_due(&mut self) {
        let frame_time = self.clock.now();
        let motion_time = self.backend.now();
        let moving = self.scene.advance(motion_time);
        self.evaluated_generation = self.generation;
        let output = self.backend.output().clone();
        let scale = output.current_scale().fractional_scale();
        let mut surfaces = self.scene.visible_surfaces();
        let cursor = self.frame_overlays(&mut surfaces, scale);
        let locked = self.scene.lock.is_locked();
        let background = if locked {
            crate::scene::lock::LOCKED_BACKGROUND.to_linear()
        } else {
            self.background.to_linear()
        };

        let mut feedback = OutputPresentationFeedback::new(&output);
        for node in self.scene.toplevels().filter(|n| n.is_visible()) {
            node.window.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(output.clone()),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }

        let capture_policy = self.capture_policy();
        let (target, render_state) = self.backend.frame_parts();
        let outcome = render_frame_with_cursor(
            &mut self.renderer,
            render_state,
            target,
            scale,
            background,
            &surfaces,
            cursor.as_ref(),
        );
        // Captures that are due, while this frame's working image is current.
        crate::capture::frame_rendered(
            &mut self.capture,
            &mut self.renderer,
            render_state,
            &self.scene,
            crate::capture::FrameInfo {
                output: &output,
                outcome,
                time: frame_time.into(),
                pointer: self.input.pointer,
                scale,
                background,
                policy: capture_policy,
            },
        );
        let refresh = output
            .current_mode()
            .map(|m| {
                Refresh::fixed(Duration::from_secs_f64(
                    1000.0 / f64::from(m.refresh.max(1)),
                ))
            })
            .unwrap_or(Refresh::Unknown);
        match outcome {
            FrameOutcome::Rendered => {
                self.stats.rendered += 1;
                if let Some(log) = &mut self.frame_log {
                    log.push(FrameRecord {
                        time: motion_time,
                        nodes: self.scene.node_boxes(),
                    });
                }
                tracing::trace!(surfaces = surfaces.len(), "frame rendered");
                self.backend.frame_submitted(feedback, frame_time, refresh);
                self.lock_record_frame(locked);
            }
            FrameOutcome::Unchanged => {
                self.stats.unchanged += 1;
                // What is on screen already shows these commits.
                feedback.presented(
                    frame_time,
                    refresh,
                    0,
                    wp_presentation_feedback::Kind::empty(),
                );
            }
        }

        // Frame callbacks: visible windows every frame, hidden ones (not
        // mapped or not placed yet, or behind the lock) at most about once
        // a second, unless a capture or a view (`limen_view_v1`) shows them (not while locked: a
        // window's capture is black then).
        for node in self.scene.toplevels() {
            let visible = (node.is_visible()
                || self.capture.is_captured(node.id)
                || self.scene.has_visible_view(node.id))
                && !locked;
            node.window.send_frame(
                &output,
                frame_time,
                Some(Duration::from_millis(995)),
                |_, _| visible.then(|| output.clone()),
            );
        }
        let throttle = Some(Duration::from_millis(995));
        let mut others: Vec<smithay::reexports::wayland_server::protocol::wl_surface::WlSurface> =
            Vec::new();
        others.extend(self.scene.shells().map(|s| s.surface.clone()));
        others.extend(self.scene.layers().map(|l| l.surface.wl_surface().clone()));
        others.extend(
            self.scene
                .toplevels()
                .flat_map(|n| n.decorations.iter().map(|d| d.surface.clone())),
        );
        others.extend(
            self.scene
                .lock
                .entries()
                .iter()
                .filter(|e| e.surface.alive())
                .map(|e| e.surface.wl_surface().clone()),
        );
        for surface in others {
            send_frames_for_tree(&surface, &output, frame_time, throttle);
        }
        self.frame_done_clients(&output, frame_time);

        self.idle_refresh_inhibit();

        // Keep frames coming while anything moves. With the manual clock,
        // time stands still between steps, so the next step asks instead.
        if moving && !self.backend.clock_is_manual() {
            self.mark_changed();
        }
    }

    /// Reads the last rendered frame back as RGBA pixels.
    pub fn read_last_frame(&self) -> anyhow::Result<RgbaImage> {
        self.backend.read_last_frame(&self.renderer.gpu)
    }

    /// Asks a toplevel to close.
    pub fn close_toplevel(&self, id: NodeId) {
        if let Some(node) = self.scene.node(id) {
            node.toplevel().send_close();
        }
    }
}

/// Sends frame callbacks for a surface tree that is not a window.
fn send_frames_for_tree(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    output: &smithay::output::Output,
    time: smithay::utils::Time<Monotonic>,
    throttle: Option<Duration>,
) {
    smithay::desktop::utils::send_frames_surface_tree(surface, output, time, throttle, |_, _| {
        Some(output.clone())
    });
}

/// What clients put in `WAYLAND_DISPLAY` for a socket bound from `option`.
fn socket_display_name(option: &Option<String>, path: &Path) -> String {
    match option {
        Some(name) if name.contains('/') => path.display().to_string(),
        _ => path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default(),
    }
}

/// The area of `output` in the global space.
fn output_area(output: &smithay::output::Output) -> Rectangle<i32, Logical> {
    let size = output
        .current_mode()
        .map(|m| {
            m.size
                .to_f64()
                .to_logical(output.current_scale().fractional_scale())
                .to_i32_round()
        })
        .unwrap_or_default();
    Rectangle::new(output.current_location(), size)
}

fn bind_socket(options: &Options) -> anyhow::Result<(ListeningSocket, PathBuf)> {
    let runtime_dir = || -> anyhow::Result<PathBuf> {
        match &options.runtime_dir {
            Some(dir) => Ok(dir.clone()),
            None => std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|d| !d.is_empty())
                .map(PathBuf::from)
                .context("XDG_RUNTIME_DIR is not set"),
        }
    };
    let bind = |path: PathBuf| -> anyhow::Result<(ListeningSocket, PathBuf)> {
        let socket = ListeningSocket::bind_absolute(path.clone())
            .with_context(|| format!("binding the Wayland socket {}", path.display()))?;
        Ok((socket, path))
    };
    match &options.socket {
        Some(name) if name.contains('/') => {
            let path = PathBuf::from(name);
            anyhow::ensure!(path.is_absolute(), "socket path {name:?} is not absolute");
            bind(path)
        }
        Some(name) => bind(runtime_dir()?.join(name)),
        None => {
            let dir = runtime_dir()?;
            for n in 1..33 {
                let path = dir.join(format!("wayland-{n}"));
                if let Ok(bound) = bind(path) {
                    return Ok(bound);
                }
            }
            anyhow::bail!("no free wayland-N socket in {}", dir.display())
        }
    }
}

/// Initial state toplevels get from the fallback placement: tiled on all
/// edges, since it puts them into columns.
pub(crate) fn initial_toplevel_states(state: &mut smithay::wayland::shell::xdg::ToplevelState) {
    for s in [
        xdg_toplevel::State::TiledLeft,
        xdg_toplevel::State::TiledRight,
        xdg_toplevel::State::TiledTop,
        xdg_toplevel::State::TiledBottom,
    ] {
        state.states.set(s);
    }
}
