//! The one state struct the event loop owns.

use std::{path::PathBuf, sync::Arc, time::Duration};

use anyhow::Context;
use calloop::{
    EventLoop, Interest, LoopHandle, LoopSignal, Mode as PollMode, PostAction, generic::Generic,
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
        output::OutputManagerState,
        presentation::{PresentationState, Refresh},
        shell::xdg::{XdgShellState, decoration::XdgDecorationState},
        shm::ShmState,
    },
};

use crate::{
    backend::{Backend, BackendKind, HeadlessBackend},
    protocol::materials::MaterialsState,
    render::{
        GpuDevice, Renderer,
        capture::RgbaImage,
        color::Srgb8,
        frame::{FrameOutcome, render_frame},
    },
    scene::{NodeId, Scene, placement},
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
    /// Size of the headless output in pixels.
    pub size: (u32, u32),
    /// Refresh rate of the headless output in millihertz.
    pub refresh_mhz: u32,
    pub background: Srgb8,
    /// Render on a software (CPU) Vulkan adapter such as lavapipe, even if a
    /// GPU is present. Tests use this for reproducible pictures.
    pub software_gpu: bool,
    /// High-contrast mode: materials are opaque fills.
    pub high_contrast: bool,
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
            high_contrast: false,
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
}

impl ClientData for ClientState {
    fn initialized(&self, client_id: ClientId) {
        tracing::debug!(?client_id, "client connected");
    }

    fn disconnected(&self, client_id: ClientId, reason: DisconnectReason) {
        tracing::debug!(?client_id, ?reason, "client disconnected");
    }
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

    pub compositor_state: CompositorState,
    pub shm_state: ShmState,
    pub xdg_shell_state: XdgShellState,
    pub xdg_decoration_state: XdgDecorationState,
    pub output_manager_state: OutputManagerState,
    pub presentation_state: PresentationState,
    pub seat_state: SeatState<Limen>,
    pub seat: Seat<Limen>,
    pub popups: PopupManager,
    pub materials: MaterialsState,

    pub scene: Scene,
    pub renderer: Renderer,
    pub backend: Backend,
    pub background: Srgb8,
    pub stats: FrameStats,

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
                let gpu = GpuDevice::new_headless(options.software_gpu)?;
                let backend = HeadlessBackend::new(&gpu, &dh, options.size, options.refresh_mhz)?;
                (gpu, Backend::Headless(backend))
            }
            kind @ (BackendKind::Drm | BackendKind::Nested) => {
                anyhow::bail!("the {kind} backend is not implemented yet")
            }
        };
        let mut renderer = Renderer::new(gpu);
        renderer.material.high_contrast = options.high_contrast;

        let (socket, socket_path) = bind_socket(&options)?;
        let socket_name = match &options.socket {
            Some(name) if name.contains('/') => socket_path.display().to_string(),
            _ => socket_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };

        loop_handle
            .insert_source(
                Generic::new(socket, Interest::READ, PollMode::Level),
                |_, socket, state| {
                    while let Some(stream) = socket.accept()? {
                        if let Err(err) = state
                            .display_handle
                            .insert_client(stream, Arc::new(ClientState::default()))
                        {
                            tracing::warn!("cannot add a client: {err}");
                        }
                    }
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the socket source: {e}"))?;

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
        let compositor_state = CompositorState::new::<Self>(&dh);
        let shm_state = ShmState::new::<Self>(&dh, Vec::new());
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        let presentation_state = PresentationState::new::<Self>(&dh, clock.id() as u32);
        let mut seat_state = SeatState::new();
        let mut seat = seat_state.new_wl_seat(&dh, "seat0");
        // No input devices exist yet; the keyboard and pointer objects do, so
        // that clients find a usual seat.
        seat.add_keyboard(XkbConfig::default(), 600, 25)
            .context("creating the keyboard (xkb keymap)")?;
        seat.add_pointer();
        let materials = MaterialsState::new(&dh, options.high_contrast);

        let output_area = output_area(backend.output());
        let mut state = Self {
            display_handle: dh,
            loop_handle,
            loop_signal: event_loop.get_signal(),
            clock,
            socket_path,
            socket_name,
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
            scene: Scene::new(output_area),
            renderer,
            backend,
            background: options.background,
            stats: FrameStats::default(),
            generation: 1,
            evaluated_generation: 0,
        };
        // The first frame shows the empty background.
        state.schedule_frame();
        Ok(state)
    }

    /// Call after every dispatch of the event loop.
    pub fn after_dispatch(&mut self) {
        self.popups.cleanup();
        if let Err(err) = self.display_handle.flush_clients() {
            tracing::warn!("flushing clients: {err}");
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
    /// commit so far has been rendered or found to change nothing.
    pub fn frame_is_current(&self) -> bool {
        self.evaluated_generation == self.generation && !self.backend.frame_pending()
    }

    /// The window policy hook, called when a toplevel appears or goes away.
    ///
    /// TEMPORARY: runs the built-in placement. The next step replaces this
    /// body with events to the `limen_window_management_v1` client; the
    /// geometry it commits then comes back through [`Self::set_window_geometry`].
    pub(crate) fn windows_changed(&mut self) {
        for (id, geometry) in placement::arrange(&self.scene) {
            self.set_window_geometry(id, geometry);
        }
    }

    /// Puts a window at `geometry` (output coordinates of its window
    /// geometry) and asks the client for that size.
    pub fn set_window_geometry(&mut self, id: NodeId, geometry: Rectangle<i32, Logical>) {
        let Some(node) = self.scene.node_mut(id) else {
            return;
        };
        node.geometry = geometry;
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

    /// The output is due a frame: render it if anything changed, then answer
    /// frame callbacks. Called by the backend.
    pub fn output_due(&mut self) {
        let frame_time = self.clock.now();
        self.evaluated_generation = self.generation;
        let output = self.backend.output().clone();
        let scale = output.current_scale().integer_scale();
        let surfaces = self.scene.visible_surfaces();
        let background = self.background.to_linear();

        let mut feedback = OutputPresentationFeedback::new(&output);
        for node in self.scene.toplevels().filter(|n| n.mapped) {
            node.window.take_presentation_feedback(
                &mut feedback,
                |_, _| Some(output.clone()),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }

        let (target, render_state) = self.backend.frame_parts();
        let outcome = render_frame(
            &mut self.renderer,
            render_state,
            target,
            scale,
            background,
            &surfaces,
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
                let sequence = self.backend.frame_submitted();
                tracing::trace!(sequence, surfaces = surfaces.len(), "frame rendered");
                feedback.presented(
                    frame_time,
                    refresh,
                    sequence,
                    wp_presentation_feedback::Kind::empty(),
                );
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
        // mapped yet) at most about once a second.
        for node in self.scene.toplevels() {
            let visible = node.mapped;
            node.window.send_frame(
                &output,
                frame_time,
                Some(Duration::from_millis(995)),
                |_, _| visible.then(|| output.clone()),
            );
        }
    }

    /// Reads the last rendered frame back as RGBA pixels.
    pub fn read_last_frame(&self) -> anyhow::Result<RgbaImage> {
        match &self.backend {
            Backend::Headless(backend) => backend.read_last_frame(&self.renderer.gpu),
        }
    }

    /// Asks a toplevel to close.
    pub fn close_toplevel(&self, id: NodeId) {
        if let Some(node) = self.scene.node(id) {
            node.toplevel().send_close();
        }
    }
}

/// The area of `output` in the global space.
fn output_area(output: &smithay::output::Output) -> Rectangle<i32, Logical> {
    let size = output
        .current_mode()
        .map(|m| m.size.to_logical(output.current_scale().integer_scale()))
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

/// Initial state every toplevel gets: tiled on all edges, since the
/// placement puts it into a column.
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
