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
        presentation::PresentationState,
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
        frame::{FrameOutcome, FrameView, render_frame_with_cursor},
    },
    scene::{NodeBox, NodeId, Placement, Scene, SceneSurface, placement},
};
use smithay::{output::Output, reexports::wayland_server::protocol::wl_surface::WlSurface};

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
    /// Size of the headless output in pixels (when `outputs` is empty);
    /// the nested windows' size when the host leaves it to limen.
    pub size: (u32, u32),
    /// Refresh rate of the headless output in millihertz (when `outputs`
    /// is empty).
    pub refresh_mhz: u32,
    /// The headless outputs (`--outputs`, `--output`); empty: one of `size`
    /// at `refresh_mhz`.
    pub outputs: Vec<crate::output::OutputSpec>,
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
    /// The GPU time a client's material shader may take in one frame
    /// before the watchdog counts it (`render::passes::material::Watch`).
    pub material_budget: Duration,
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
    /// The launcher channel (`--launcher-fd`, `protocol::launcher`): an
    /// inherited Unix socket over which the session launcher hands in the
    /// window manager's and the lock program's connections. limen takes
    /// ownership of the descriptor. With it no window-manager socket is
    /// bound, and only the lock program may lock (unless
    /// `allow_any_lock_client`).
    pub launcher_fd: Option<i32>,
    /// The shell channel (`--shell-fd`, `protocol::handing`): an inherited
    /// Unix socket over which the shell hands in the connections of the
    /// scene processes it starts, VictiDE's own and looks'. limen takes
    /// ownership of the descriptor.
    pub shell_fd: Option<i32>,
    /// With a launcher channel, still let any unsandboxed client lock
    /// (`--allow-any-lock-client`). Without a channel any unsandboxed
    /// client may lock anyway (standalone use, as other compositors).
    pub allow_any_lock_client: bool,
    /// The lock state file (`--state-file`, `protocol::lock::StateFile`): a
    /// name in the runtime directory or an absolute path. `None`: the
    /// socket's path with `.state` appended.
    pub state_file: Option<String>,
    /// The client protocols: output scale, cursor.
    pub clients: crate::protocol::clients::ClientOptions,
    /// Kiosk placement (`--kiosk`, see `crate::kiosk`): every toplevel
    /// full-screen, without a window manager.
    pub kiosk: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            backend: BackendKind::Headless,
            socket: None,
            runtime_dir: None,
            size: (1280, 720),
            refresh_mhz: 60_000,
            outputs: Vec::new(),
            background: DEFAULT_BACKGROUND,
            software_gpu: false,
            wm_socket: None,
            fallback_placement: false,
            hold_timeouts: HoldTimeouts::default(),
            manual_clock: false,
            record_frames: false,
            high_contrast: false,
            material_budget: crate::render::passes::material::DEFAULT_BUDGET,
            gpu: None,
            drm: DrmOptions::default(),
            nested: NestedOptions::default(),
            dmabuf: true,
            explicit_sync: true,
            launcher_fd: None,
            shell_fd: None,
            allow_any_lock_client: false,
            state_file: None,
            clients: Default::default(),
            kiosk: false,
        }
    }
}

/// Puts `node` at `geometry` at once and asks its client for that size
/// (`Limen::set_window_geometry`).
fn place_window(
    node: &mut crate::scene::ToplevelNode,
    geometry: Rectangle<i32, Logical>,
    now: Duration,
) {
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
        crate::protocol::wm::proposals::send_pending_configure(&toplevel);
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
    /// Connected through the window manager's socket, or handed in by the
    /// launcher as the window manager: may see and bind
    /// `limen_window_manager_v1`.
    pub privileged: bool,
    /// Handed in by the launcher as the lock program (`protocol::launcher`):
    /// may lock and take over a lock (`protocol::lock`).
    pub locker: bool,
    /// Handed in by the launcher (either role): not counted against the
    /// connection limits.
    pub trusted: bool,
    /// Handed in by the launcher: the inode of limen's end of the socket
    /// pair, by which its program is found (`protocol::wm`'s `process`;
    /// the pair's credentials are the launcher's).
    pub socket: Option<u64>,
    /// Connected through a `wp_security_context_v1` listener (a sandbox):
    /// sees no privileged globals (`protocol::security::is_restricted`).
    pub security_context: Option<smithay::wayland::security_context::SecurityContext>,
    /// The compositor's flag for a client gone
    /// (`SelectionGlobals::client_gone`).
    pub gone: Option<Arc<std::sync::atomic::AtomicBool>>,
    /// What it holds (`protocol::limits`).
    pub counts: crate::protocol::limits::ClientCounts,
    /// Globals a test withheld when it connected
    /// (`protocol::security::WITHHOLDABLE`).
    pub withheld: Arc<Vec<String>>,
    /// Its commits, and those that asked for a frame callback (`wakes`).
    pub activity: crate::wakes::ClientActivity,
    /// Whether clients' material shaders were allowed when it connected
    /// (`limen.toml` `[render] material_shaders`): which of the two
    /// material manager globals it sees, for its whole life, so that a
    /// global it was told of stays one it may bind (`protocol::materials`'
    /// `ManagerGlobal`). `None`: allowed.
    pub material_shaders: Option<bool>,
    /// What program it is, read once when it connected
    /// (`input::program`): only ever whether it is held to what a look's
    /// or a plugin's program may do, never that it is VictiDE's own.
    pub program: crate::input::program::Program,
    /// Whether the shell handed it in, and as what (`protocol::handing`):
    /// the only way a client is one of VictiDE's own scenes.
    pub handed: crate::protocol::handing::Handed,
    /// Whether it is a connection of the portal's process, the one the
    /// session launcher started and handed in (`protocol::launcher`):
    /// VictiDE's own, its consent dialog protected.
    pub portal: bool,
}

impl ClientState {
    /// Whether it is VictiDE's own: handed in by the shell as one of its
    /// scenes, handed in by the session launcher (the window manager, the
    /// lock program), or in limen's own process (a test's). Nothing a
    /// client says of itself makes it so.
    pub fn own(&self) -> bool {
        self.trusted
            || self.portal
            || self.handed == crate::protocol::handing::Handed::Own
            || self.program == crate::input::program::Program::Limen
    }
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

/// What one rendered frame showed, for tests: the output, the motion time
/// it was sampled at and the box of every visible node.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameRecord {
    pub output: String,
    pub time: Duration,
    /// Headless: when the output's frame timer for this frame was due (its
    /// own pacing; `time` is when the frame sampled the scene).
    pub due: Option<std::time::Instant>,
    pub nodes: Vec<NodeBox>,
}

/// Counters that tests and logs look at.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    /// Frames painted and submitted.
    pub rendered: u64,
    /// Times an output was due a frame but nothing had changed.
    pub unchanged: u64,
    /// Frames the GPU rejected every attempt at (`render::errors`): not
    /// shown, tried again with the next frame.
    pub failed: u64,
    /// CPU time of every `output_due` so far (building, encoding and
    /// submitting frames, frame callbacks), rendered or not.
    pub cpu_time: Duration,
    /// Frames due only because something moved that showed no change, in
    /// a row: the most of any output (`Limen::unseen_motion` counts each
    /// output's). See [`crate::motion::unseen`].
    pub unseen_motion: u64,
    /// Times motions were ended because every output that presents showed
    /// nothing of them for [`UNSEEN_FRAMES`](crate::motion::unseen::UNSEEN_FRAMES)
    /// frames in a row.
    pub motions_ended_unseen: u64,
    /// Times motions were ended because no output presents at all (the
    /// monitors powered off, a nested host hiding every window): no frame
    /// advances them there (found in a soak run).
    pub motions_ended_dark: u64,
}

/// Removes an event source once the current turn of the event loop is
/// over, instead of now. An event of the same poll batch may still be on
/// its way to it (a hold's timer that expired in the batch whose window
/// manager request ends the hold, a dmabuf's fences signalled as its client
/// went), and calloop warns about each event for a source removed in the
/// meantime ("Received an event for non-existent source": hundreds per
/// burst of windows closing at once, found in a soak run). Only for sources
/// whose callback finds nothing left to do once their purpose is gone.
pub(crate) fn remove_source_later(
    handle: &calloop::LoopHandle<'static, Limen>,
    token: calloop::RegistrationToken,
) {
    let later = handle.clone();
    handle.insert_idle(move |_| later.remove(token));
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
    /// Popups of popups held back until their parent is placed and mapped
    /// (`protocol::popup`).
    pub(crate) deferred_popups: Vec<smithay::wayland::shell::xdg::PopupSurface>,
    /// Globals withheld from clients that connect from now on (the debug
    /// socket's `test-withhold-global`; `protocol::security::WITHHOLDABLE`).
    pub(crate) withheld_globals: Arc<Vec<String>>,
    /// Test hook: what program the clients that connect from now on count
    /// as, instead of the one read (`input::program`); tests connect from
    /// limen's own process.
    #[doc(hidden)]
    pub test_program: Option<crate::input::program::Program>,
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
    /// Kiosk placement (`crate::kiosk`).
    pub kiosk: bool,
    pub(crate) kiosk_placement: crate::kiosk::KioskPlacement,
    /// The kiosk's program, once started.
    pub(crate) kiosk_child: Option<crate::kiosk::KioskChild>,
    pub materials: MaterialsState,
    /// Window shaders (`limen_window_shader_v1`).
    pub(crate) window_shaders: crate::protocol::wm::effects::WindowShaders,
    pub dmabuf_state: DmabufState,
    /// The dmabuf and explicit-sync globals; empty when the GPU cannot
    /// import dmabufs.
    pub dmabuf: DmabufGlobals,
    /// Listener back-off, connection counts (`protocol::limits`).
    pub limits: crate::protocol::limits::Limits,
    /// Frame callbacks nothing draws an answer for
    /// (`protocol::frame_callbacks`).
    pub frame_callbacks: crate::protocol::frame_callbacks::FrameCallbacks,
    /// `wlr-output-management` (`protocol::output_management`).
    pub output_management: crate::protocol::output_management::OutputManagementState,
    /// `wlr-gamma-control` (`protocol::gamma`): the live controls.
    pub gamma: crate::protocol::gamma::GammaControls,
    /// `zwlr_output_power_management_v1` (`protocol::output_power`).
    pub output_power: crate::protocol::output_power::OutputPowerState,
    /// `wlr-foreign-toplevel-management` (`protocol::toplevel_management`).
    pub toplevel_management: crate::protocol::toplevel_management::ToplevelManagementState,
    /// `ext-workspace-v1` and the window manager's workspaces
    /// (`protocol::workspaces`).
    pub workspaces: crate::protocol::workspaces::WorkspaceState,
    /// `limen_pointer_position_v1` (`protocol::pointer_position`).
    pub pointer_position: crate::protocol::pointer_position::PointerPositionState,
    /// `limen_screen_colour_v1` (`protocol::screen_colour`).
    pub screen_colour: crate::protocol::screen_colour::ScreenColourState,
    /// Outputs powered off, waking them, the lid (`output::power`).
    pub power: crate::output::power::PowerState,
    /// Screen capture: its globals, sessions and copies (`crate::capture`).
    pub capture: crate::capture::CaptureState,
    /// Polls the GPU while client buffers wait for it (see
    /// `render::import::Retirement`).
    retire_timer: Option<RegistrationToken>,
    /// When frames are asked for again after the card had no memory
    /// (`render::memory`), and the timer.
    memory_retry: Option<(std::time::Instant, RegistrationToken)>,
    /// The timer of a paced material shader's next step (version 6): when it
    /// is due, on the real clock.
    pace_timer: Option<(std::time::Instant, RegistrationToken)>,
    /// The client-facing protocols beyond the core (`protocol::clients`).
    pub clients: crate::protocol::clients::ClientProtocols,
    /// Panics caught while handling a client's requests (`crate::guard`).
    pub guard: crate::guard::Guard,

    pub scene: Scene,
    /// Outputs beyond the scene's list: their settings and layout
    /// (`crate::output::management`).
    pub outputs: crate::output::management::OutputsState,
    pub renderer: Renderer,
    pub backend: Backend,
    pub background: Srgb8,
    pub stats: FrameStats,
    /// Test hook (`test-render stub`): frames are counted, presented and
    /// answer frame callbacks, but nothing is drawn; what the rest of the
    /// compositor costs reads apart from what a software renderer costs.
    pub test_render_stub: bool,
    /// The window manager ended the session (`exit_session`); the loop
    /// stops.
    pub exit_requested: bool,
    /// Every rendered frame, when `Options::record_frames` is set.
    pub frame_log: Option<Vec<FrameRecord>>,
    /// Recovery from a lost GPU device (`crate::gpu_loss`).
    pub gpu_recovery: crate::gpu_loss::GpuRecovery,
    /// Frames that motion asked for and that showed nothing, per output
    /// (`crate::motion::unseen`).
    pub unseen_motion: crate::motion::unseen::UnseenMotion<Output>,
    /// The fallback placement is to be done again
    /// (`Limen::windows_changed_later`).
    pub(crate) fallback_dirty: bool,
    /// The launcher channel (`--launcher-fd`, `protocol::launcher`).
    pub launcher: Option<crate::protocol::launcher::Launcher>,
    /// The shell channel (`--shell-fd`, `protocol::handing`).
    pub shell_channel: Option<crate::protocol::handing::ShellChannel>,
    /// Who may have the keyboard now: the presses and summons that let a
    /// look's or a plugin's surface take it (`input::rights`).
    pub rights: crate::input::rights::Rights,
    /// The portal's process, as the session launcher handed it in
    /// (`protocol::launcher`, role `p`): a pidfd.
    pub portal_process: Option<std::os::fd::OwnedFd>,
    /// Where the lock state is written for whoever started limen
    /// (`protocol::lock`, `--state-file`).
    pub state_file: Option<crate::protocol::lock::StateFile>,
    /// The window animation shaders of `[motion.shaders]`
    /// (`crate::window_effects`).
    pub effect_shaders: crate::window_effects::EffectShaders,

    /// Bumped by every change that can alter the picture; each output
    /// records the generation its last frame looked at
    /// (`OutputsState::evaluated`).
    pub(crate) generation: u64,

    /// What the clients' buffers need when they go: the render node their
    /// syncobj release points are signalled through (smithay's timelines
    /// hold it weakly). Shared with the display's event source, which drops
    /// the display (and with it the clients' buffers) first and this after,
    /// so that the release points are still signalled at exit, whether the
    /// state or the event loop goes first. Last here for the same reason
    /// (the renderer's retired buffers).
    pub(crate) keep_until_display_gone: KeepAlive,
}

/// See [`Limen::keep_until_display_gone`].
pub(crate) type KeepAlive =
    std::rc::Rc<std::cell::RefCell<Vec<smithay::backend::drm::DrmDeviceFd>>>;

/// The display in its event source, dropped before what it keeps alive.
struct DisplaySource {
    display: Display<Limen>,
    _keep: KeepAlive,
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
                let specs = if options.outputs.is_empty() {
                    vec![crate::output::OutputSpec {
                        refresh_mhz: Some(options.refresh_mhz),
                        ..crate::output::OutputSpec::with_size(options.size)
                    }]
                } else {
                    options.outputs.clone()
                };
                // `--scale` (or a test's scale) is every output's unless
                // its spec says otherwise; without it `limen.toml` decides.
                let default_scale = (options.clients.config.pinned.scale
                    || options.clients.scale != 1.0)
                    .then_some(options.clients.scale);
                let backend =
                    HeadlessBackend::new(&gpu, &specs, default_scale, options.manual_clock)?;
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
        let mut renderer = Renderer::new(gpu, options.dmabuf);
        renderer.material.high_contrast = options.high_contrast;
        renderer.material.watch.budget = options.material_budget;

        let (socket, socket_path) = bind_socket(&options)?;
        let socket_name = socket_display_name(&options.socket, &socket_path);
        // With a launcher channel the window manager is handed in over it
        // and no window-manager socket exists (a
        // process that connected to it early became the next window
        // manager). Without one, the socket is for development.
        let mut sockets = vec![(socket, false)];
        let (wm_socket_path, wm_socket_name) = if options.launcher_fd.is_some() {
            (PathBuf::new(), String::new())
        } else {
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
            sockets.push((wm_socket, true));
            let name = socket_display_name(&wm_socket_option, &wm_socket_path);
            (wm_socket_path, name)
        };

        let mut listeners = Vec::new();
        for (socket, privileged) in sockets {
            // A failed accept (EMFILE, ENFILE, ...) is never fatal:
            // the listener pauses and is enabled
            // again after a back-off (`protocol::limits`).
            let paused = std::rc::Rc::new(std::cell::Cell::new(false));
            let pause = std::rc::Rc::clone(&paused);
            let token = loop_handle
                .insert_source(
                    Generic::new(socket, Interest::READ, PollMode::Level),
                    move |_, socket, state| {
                        crate::wakes::woke("accept");
                        loop {
                            let stream = match socket.accept() {
                                Ok(Some(stream)) => stream,
                                Ok(None) => break,
                                Err(err) => {
                                    tracing::warn!(
                                        "accepting a connection: {err}; the socket pauses"
                                    );
                                    pause.set(true);
                                    return Ok(PostAction::Disable);
                                }
                            };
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
                            state.admit_client(stream, data);
                        }
                        Ok(PostAction::Continue)
                    },
                )
                .map_err(|e| anyhow::anyhow!("inserting the socket source: {e}"))?;
            listeners.push((token, paused));
        }

        // The display is moved into its callback; only its fd is polled.
        let display_fd = display
            .backend()
            .poll_fd()
            .try_clone_to_owned()
            .context("duplicating the display fd")?;
        let keep_until_display_gone = KeepAlive::default();
        let mut source = DisplaySource {
            display,
            _keep: keep_until_display_gone.clone(),
        };
        loop_handle
            .insert_source(
                Generic::new(display_fd, Interest::READ, PollMode::Level),
                move |_, _, state| {
                    // One client at a time, so that a panic in one
                    // client's requests ends only that client
                    // (`crate::guard`); nothing that comes back is fatal.
                    crate::wakes::woke("clients");
                    crate::guard::dispatch_clients(&mut source.display, state);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the display source: {e}"))?;

        let clock = Clock::<Monotonic>::new();
        // Version 6: the preferred buffer scale and transform are sent
        // (`protocol::surface`).
        let compositor_state = CompositorState::new_v6::<Self>(&dh);
        // wl_fixes: registries can be destroyed (`protocol::fixes`).
        crate::protocol::fixes::create_global(&dh);
        let shm_state = ShmState::new::<Self>(&dh, Vec::new());
        let xdg_shell_state = XdgShellState::new::<Self>(&dh);
        let xdg_decoration_state = XdgDecorationState::new::<Self>(&dh);
        let output_manager_state = OutputManagerState::new_with_xdg_output::<Self>(&dh);
        // Not for sandboxed clients: a layer surface
        // on the top or overlay layer covers every window, can take the
        // keyboard (exclusive interactivity) and can imitate system
        // dialogs, the portal's consent dialog among them.
        let layer_shell_state = WlrLayerShellState::new_with_filter::<Self, _>(&dh, |client| {
            crate::protocol::security::may_see(client, "zwlr_layer_shell_v1")
        });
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
        let session_lock = SessionLock::new(
            &dh,
            options.launcher_fd.is_some() && !options.allow_any_lock_client,
        );
        let idle = Idle::new(&dh, loop_handle.clone());
        let capture = crate::capture::CaptureState::new(&dh, &renderer);
        let mut clients = crate::protocol::clients::ClientProtocols::new(
            &dh,
            &options.clients,
            matches!(backend, Backend::Drm(_)),
        );
        // `--drm-cursor-plane`: as `LIMEN_CURSOR_PLANE=on` when that is not
        // set. On DRM the plane is opt-in until it has been seen on a
        // display (the supervised run of `docs/drm.md`): unset or `auto`
        // is `off` there; the made-up plane of the headless backend (tests)
        // keeps `auto`.
        if options.drm.cursor_plane {
            clients.cursor.plane.mode =
                crate::cursor_plane::PlaneMode::from_env(crate::cursor_plane::PlaneMode::On);
        }
        if matches!(backend, Backend::Drm(_))
            && clients.cursor.plane.mode == crate::cursor_plane::PlaneMode::Auto
        {
            tracing::info!(
                "the cursor plane is off by default until it has run on a display; \
                 LIMEN_CURSOR_PLANE=on or --drm-cursor-plane turns it on"
            );
            clients.cursor.plane.mode = crate::cursor_plane::PlaneMode::Off;
        }

        let display_handle_for_globals = dh.clone();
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
            deferred_popups: Vec::new(),
            withheld_globals: Arc::default(),
            test_program: None,
            materials,
            window_shaders: Default::default(),
            dmabuf_state: DmabufState::new(),
            dmabuf: DmabufGlobals::default(),
            capture,
            output_management: crate::protocol::output_management::OutputManagementState::new(
                &display_handle_for_globals,
            ),
            gamma: crate::protocol::gamma::GammaControls::new(&display_handle_for_globals),
            output_power: crate::protocol::output_power::OutputPowerState::new(
                &display_handle_for_globals,
            ),
            toplevel_management: crate::protocol::toplevel_management::ToplevelManagementState::new(
                &display_handle_for_globals,
            ),
            workspaces: crate::protocol::workspaces::WorkspaceState::new(
                &display_handle_for_globals,
            ),
            pointer_position: crate::protocol::pointer_position::PointerPositionState::new(
                &display_handle_for_globals,
            ),
            screen_colour: crate::protocol::screen_colour::ScreenColourState::new(
                &display_handle_for_globals,
            ),
            power: crate::output::power::PowerState::new(),
            retire_timer: None,
            memory_retry: None,
            pace_timer: None,
            limits: Default::default(),
            frame_callbacks: Default::default(),
            clients,
            guard: Default::default(),
            layer_shell_state,
            activation_state,
            wm,
            session_lock,
            idle,
            input: InputState::default(),
            fallback_placement: options.fallback_placement || options.kiosk,
            kiosk: options.kiosk,
            kiosk_placement: Default::default(),
            kiosk_child: None,
            scene: Scene::new(),
            outputs: Default::default(),
            renderer,
            backend,
            background: options.background,
            stats: FrameStats::default(),
            test_render_stub: false,
            exit_requested: false,
            frame_log: options.record_frames.then(Vec::new),
            gpu_recovery: Default::default(),
            unseen_motion: Default::default(),
            fallback_dirty: false,
            launcher: None,
            shell_channel: None,
            rights: Default::default(),
            portal_process: None,
            state_file: None,
            effect_shaders: Default::default(),
            generation: 1,
            keep_until_display_gone,
        };
        for (token, paused) in listeners {
            state.watch_paused(token, paused);
        }
        state.create_dmabuf_globals(options.explicit_sync);
        // The system's keymap without a settings file (with one, applying
        // the file loads it).
        if options.clients.config.dir.is_none() {
            state.apply_keymap(&crate::config::LimenConfig::default());
        }
        state.state_file = crate::protocol::lock::StateFile::open(
            options.state_file.as_deref(),
            options.runtime_dir.as_deref(),
            &state.socket_path,
        );
        // The shaders' status, next to it (`crate::window_effects`).
        if state.socket_path.is_absolute() {
            let mut path = state.socket_path.as_os_str().to_owned();
            path.push(".shaders");
            state.effect_shaders.status_path = Some(path.into());
        }
        // Effect pipelines made on other threads wake the loop.
        if let Ok((ping, source)) = calloop::ping::make_ping() {
            let inserted = state
                .loop_handle
                .insert_source(source, |_, _, state: &mut Limen| {
                    state.effects_poll_compiled()
                });
            if inserted.is_ok() {
                state.effect_shaders.wake = Some(ping);
            }
        }
        if let Some(fd) = options.launcher_fd {
            // SAFETY: the caller hands limen this descriptor (`--launcher-fd`,
            // or a test's socket pair end) and does not use it again.
            let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
            state.listen_launcher(fd)?;
        }
        if let Some(fd) = options.shell_fd {
            // SAFETY: as the launcher's: the caller hands limen this
            // descriptor (`--shell-fd`, or a test's socket pair end).
            let fd = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
            state.listen_shell_channel(fd)?;
        }
        state.clients.config_pinned.high_contrast |= options.high_contrast;
        if let Some(dir) = options.clients.config.dir.clone() {
            let shared = crate::config::load_shared(&dir);
            state.apply_shared_config(&shared);
            state.watch_shared_config(&dir);
            let (config, extras) = crate::config::load_with_extras(&dir);
            state.outputs.primary_entry = extras.primary;
            state.set_material_shaders(extras.material_shaders());
            state.apply_config_at_start(&config);
            state.watch_config(dir);
        }
        // The outputs join the layout, with their settings.
        state.outputs_changed();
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
        crate::wakes::woke("loop");
        let _timed = crate::wakes::timed("after-dispatch");
        self.feed_after_dispatch();
        // A dispatch that brought nothing but pointer motion (a mouse at
        // 8000 reports a second wakes the loop that often) does only what
        // motion needs (`input::pointer`).
        let other = crate::wakes::take_other_woke();
        let other_input = std::mem::take(&mut self.input.other_input);
        if !other && !other_input && self.after_motion_only_dispatch() {
            crate::wakes::count("motion-only-dispatches", 1);
            return;
        }
        self.gpu_loss_check();
        self.arrange_fallback();
        self.popups.cleanup();
        // A popup held back for its parent holds its surface: not past its
        // client (`protocol::popup`).
        self.deferred_popups.retain(|p| p.alive());
        // Nor surfaces remembered for input: a dead surface's handle keeps
        // its state, buffers and pools (a client's memory) alive.
        self.forget_dead_input_surfaces();
        // Each output remembers the surfaces that entered it (to send
        // `leave`); a destroyed one stays in its set until this sweep, which
        // smithay leaves to the compositor: without it every window that
        // ever showed on an output was kept there for the output's life.
        for output in self.scene.outputs() {
            output.cleanup();
        }
        self.lock_after_dispatch();
        // The lock, a prompt or a focus change since: the seat's modifiers
        // are put right before anything else reads them (`input::remap`).
        if self.input.remap.has_table() || self.input.remap.is_applying() {
            self.remap_settle();
        }
        // The cursor's frame and the motion told to clients (coalesced).
        self.pointer_after_dispatch();
        self.motion_in_the_dark();
        self.exclusive_guard_keyboard();
        self.popup_grab_check();
        self.repick_pointer_if_due();
        // The invariant the debug state reports as `grab_consistent`, the
        // same function: fatal in debug builds, said once per episode in
        // release builds (where a debug_assert alone said nothing).
        if self.popup_grab_consistent() {
            self.input.grab_invariant_said = false;
        } else {
            if cfg!(debug_assertions) {
                panic!("the keyboard is grabbed by a popup grab whose popups are gone");
            }
            if !std::mem::replace(&mut self.input.grab_invariant_said, true) {
                tracing::error!("the keyboard is grabbed by a popup grab whose popups are gone");
            }
        }
        self.after_dispatch_clients();
        self.wm_maybe_start_update();
        self.release_retired_buffers();
        self.capture_after_dispatch();
        self.toplevel_management_sync();
        self.workspaces_sync();
        self.pointer_position_after_dispatch();
        self.screen_colour_after_dispatch();
        self.output_management_refresh();
        self.gamma_after_dispatch();
        self.listeners_after_dispatch();
        if let Err(err) = self.display_handle.flush_clients() {
            tracing::warn!("flushing clients: {err}");
        }
        self.wm_flush();
    }

    /// Gives clients back the buffers the GPU is done with; while some are
    /// still waiting, polls again shortly.
    fn release_retired_buffers(&mut self) {
        let waiting = self.renderer.retirement.collect(&self.renderer.gpu);
        if !waiting || self.retire_timer.is_some() {
            return;
        }
        let timer = Timer::from_duration(Duration::from_millis(1));
        let token = self.loop_handle.insert_source(timer, |_, _, state| {
            crate::wakes::woke("retire-timer");
            if state.renderer.retirement.collect(&state.renderer.gpu) {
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

    /// Motion while no output presents (every monitor powered off, the
    /// session inactive on DRM, every nested window suspended by its host)
    /// ends on its targets at once. Motion is advanced only by frames, and
    /// no output makes one then: a spring started in the dark (a window
    /// manager placing windows again after a restart, as a soak run
    /// did) stayed "moving" until the next input, so the scene never
    /// settled; nobody sees it, which is the rule of `motion::unseen` with
    /// no output left to have a say.
    fn motion_in_the_dark(&mut self) {
        if !self.scene.is_moving()
            || self
                .scene
                .outputs()
                .iter()
                .any(|o| self.backend.output_presents(o))
        {
            return;
        }
        tracing::debug!("motion while no output presents: it ends on its targets");
        let now = self.backend.now();
        self.scene.advance(now);
        self.scene.finish_motions();
        self.unseen_motion.reset();
        self.stats.motions_ended_dark += 1;
        self.mark_changed();
    }

    /// Asks for a frame of every output in `wait` (something the card had
    /// no memory for is tried again then, `render::memory`). One such
    /// timer at a time: the earliest wins.
    fn retry_frames_in(&mut self, wait: Duration) {
        let at = std::time::Instant::now() + wait;
        if let Some((due, token)) = self.memory_retry.take() {
            if due <= at {
                self.memory_retry = Some((due, token));
                return;
            }
            self.loop_handle.remove(token);
        }
        let timer = Timer::from_duration(wait);
        match self.loop_handle.insert_source(timer, |_, _, state| {
            crate::wakes::woke("frame-retry");
            state.memory_retry = None;
            state.mark_changed();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.memory_retry = Some((at, token)),
            Err(err) => tracing::error!("cannot insert the frame retry timer: {err}"),
        }
    }

    /// A paced material shader (version 6) was drawn: a frame when its time
    /// next moves, `wait` from now, and not before. One timer for all of
    /// them, the earliest step; nothing else asks for it, so once no frame
    /// draws one (it is hidden, its output is off or locked away) there is
    /// no next step and the timer is not armed again.
    fn pace_frames_in(&mut self, wait: Duration) {
        let at = std::time::Instant::now() + wait;
        if let Some((due, token)) = self.pace_timer.take() {
            if due <= at {
                self.pace_timer = Some((due, token));
                return;
            }
            self.loop_handle.remove(token);
        }
        let timer = Timer::from_duration(wait);
        match self.loop_handle.insert_source(timer, |_, _, state| {
            crate::wakes::woke("material-pace");
            state.pace_timer = None;
            state.mark_changed();
            TimeoutAction::Drop
        }) {
            Ok(token) => self.pace_timer = Some((at, token)),
            Err(err) => tracing::error!("cannot insert the material pace timer: {err}"),
        }
    }

    /// The debug socket's `wakes`: what woke limen and asked it for frames
    /// so far (`crate::wakes`), each client's commits, and what is armed
    /// now (timers that come back by themselves, frames due).
    pub fn wakes_json(&self) -> serde_json::Value {
        use serde_json::json;
        let handle = self.display_handle.backend_handle();
        let mut ids = Vec::new();
        handle.with_all_clients(|id| ids.push(id));
        let clients: Vec<serde_json::Value> = ids
            .into_iter()
            .filter_map(|id| {
                let data = handle
                    .get_client_data(id.clone())
                    .ok()?
                    .downcast_arc::<ClientState>()
                    .ok()?;
                let pid = handle
                    .get_client_credentials(id.clone())
                    .ok()
                    .map(|c| c.pid);
                let mut v = data.activity.json();
                v["id"] = json!(format!("{id:?}"));
                v["pid"] = json!(pid);
                Some(v)
            })
            .collect();
        let outputs: Vec<serde_json::Value> = self
            .scene
            .outputs()
            .iter()
            .map(|o| {
                json!({
                    "name": o.name(),
                    "frames": self.backend.frames_submitted(o),
                    "presents": self.backend.output_presents(o),
                    "due": self.frame_due(o),
                })
            })
            .collect();
        let mut v = crate::wakes::json();
        let work = self.renderer.stats();
        v["render"] = json!({
            "frames": work.frames,
            "passes": work.passes,
            "draws": work.draws,
            "pixels": work.pixels,
            "upload_bytes": work.upload_bytes,
            "rendered": self.stats.rendered,
            "unchanged": self.stats.unchanged,
            "material_pointer": self.materials.pointer_shown(),
            "material_animated": self.materials.animated_shown(),
            "material_paced": self.materials.paced_shown(),
        });
        v["clients"] = json!(clients);
        v["outputs"] = json!(outputs);
        v["armed"] = json!({
            "retire_timer": self.retire_timer.is_some(),
            "retire_waiting": self.renderer.retirement.waiting(),
            "frame_retry": self.memory_retry.is_some(),
            "material_pace": self.pace_timer.is_some(),
            "frame_sweep": self.frame_callbacks.sweeping(),
            "frame_callbacks_watched": self.frame_callbacks.watched(),
            "capture_poll": self.capture_polling(),
            "frame_pending": self.backend.frame_pending(),
            "moving": self.scene.is_moving(),
            "generation": self.generation,
        });
        v
    }

    /// Records that the picture may have changed and asks for a frame.
    #[track_caller]
    pub fn mark_changed(&mut self) {
        crate::wakes::asked();
        self.generation += 1;
        self.backend.schedule_frame(&self.loop_handle);
    }

    #[track_caller]
    pub fn schedule_frame(&mut self) {
        crate::wakes::asked();
        self.backend.schedule_frame(&self.loop_handle);
    }

    /// True when no change is waiting to be looked at by a frame: every
    /// commit so far has been rendered or found to change nothing, and
    /// nothing is moving.
    pub fn frame_is_current(&self) -> bool {
        self.frame_done() && !self.scene.is_moving()
    }

    /// True when every change so far has been looked at by a frame of
    /// every output that presents (one powered off makes no frames), even
    /// if something is still moving (with the manual clock, motion only
    /// goes on when the clock is advanced).
    pub fn frame_done(&self) -> bool {
        self.scene
            .outputs()
            .iter()
            .filter(|o| self.backend.output_presents(o))
            .all(|o| self.outputs.evaluated(o) == self.generation)
            && !self.backend.frame_pending()
            && !self.clients.cursor.plane.motion_due()
            && self.materials.pointer_timer.is_none()
            // Pointer motion not yet drawn or told (`input::pointer`).
            && !self.input.motion.cursor_moved
            && !self.input.motion.pending()
    }

    /// Whether a change waits for a frame of `output`.
    pub(crate) fn frame_due(&self, output: &Output) -> bool {
        self.outputs.evaluated(output) != self.generation
    }

    /// Advances the headless backend's manual clock (see
    /// `Options::manual_clock`) and asks for a frame if anything moves.
    pub fn advance_clock(&mut self, by: Duration) {
        self.backend.advance_clock(by);
        if self.scene.is_moving()
            || self.materials.animated_shown()
            || self.materials.paced_shown()
            || self.window_shaders.animated_shown()
        {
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
        self.windows_changed_later();
        self.arrange_fallback();
    }

    /// [`Self::windows_changed`], done at the end of the dispatch
    /// ([`Self::arrange_fallback`]): a client that creates or destroys a
    /// thousand toplevels in one go (or goes away with them) has them
    /// arranged once, not once per window (each arrangement touches every
    /// window and configures it: cubic, seconds of a frozen loop).
    pub(crate) fn windows_changed_later(&mut self) {
        if self.fallback_placement && !self.wm.is_bound() {
            self.fallback_dirty = true;
        }
    }

    /// Arranges the windows if [`Self::windows_changed_later`] asked for it
    /// (after every dispatch, and before a toplevel's initial configure).
    pub(crate) fn arrange_fallback(&mut self) {
        if !std::mem::take(&mut self.fallback_dirty)
            || !self.fallback_placement
            || self.wm.is_bound()
        {
            return;
        }
        if self.kiosk {
            self.kiosk_arrange();
            return;
        }
        let placed: std::collections::HashMap<NodeId, Rectangle<i32, Logical>> =
            placement::arrange(&self.scene).into_iter().collect();
        let now = self.backend.now();
        for node in self.scene.toplevels_mut() {
            if let Some(geometry) = placed.get(&node.id) {
                place_window(node, *geometry, now);
            }
        }
        self.mark_changed();
        self.fallback_focus(None);
    }

    /// Before window `id`'s initial configure: if the fallback placement is
    /// to be done again, `id` gets its place and size now (for that
    /// configure); the others at the end of the dispatch
    /// ([`Self::arrange_fallback`]). Arranging (and configuring) every
    /// window for each new one made a client mapping a thousand windows in
    /// one go take seconds.
    pub(crate) fn arrange_fallback_for(&mut self, id: NodeId) {
        if !self.fallback_dirty || !self.fallback_placement || self.wm.is_bound() {
            return;
        }
        if self.kiosk {
            self.arrange_fallback();
            return;
        }
        let Some(geometry) = placement::arrange(&self.scene)
            .into_iter()
            .find_map(|(window, geometry)| (window == id).then_some(geometry))
        else {
            return;
        };
        self.set_window_geometry(id, geometry);
    }

    /// Puts a window at `geometry` (output coordinates of its window
    /// geometry) at once and asks the client for that size. The fallback
    /// placement's entry point.
    pub fn set_window_geometry(&mut self, id: NodeId, geometry: Rectangle<i32, Logical>) {
        let now = self.backend.now();
        let Some(node) = self.scene.node_mut(id) else {
            return;
        };
        place_window(node, geometry, now);
        self.mark_changed();
    }

    /// `output` is due a frame: advance motion, render it if anything it
    /// shows changed, then answer frame callbacks of what is on it. Called
    /// by the backend, per output.
    ///
    /// Motion is advanced to now (the state every output shares) and
    /// sampled at the output's presentation time, so each output shows
    /// motion at its own pace: an output at 144 Hz draws a spring at 144
    /// positions a second, one at 60 Hz at 60, neither driven by the
    /// other's clock.
    pub fn output_due(&mut self, output: &Output) {
        if !self.scene.has_output(output) {
            return;
        }
        let started = std::time::Instant::now();
        let _timed = crate::wakes::timed("frame");
        // `vrr = "fullscreen"`: on while a full-screen window is here.
        self.vrr_follow_fullscreen(output);
        let frame_time = self.clock.now();
        let now = self.backend.now();
        // Windows shown for the first time open (`crate::window_effects`).
        self.start_open_effects(now);
        let moving = self.scene.advance(now);
        self.repick_after_motion(moving);
        let sample = self.backend.presentation_time(output);
        self.outputs.set_evaluated(output, self.generation);
        let view = self.frame_view(output);
        let reach = frame_reach(output, &view);
        self.scene.sample_time = (sample > now).then_some(sample);
        let everything = self.scene.visible_surfaces();
        // Windows nothing of is seen get frame callbacks as hidden ones do.
        let occluded = crate::scene::occlusion::occluded_windows(&everything);
        let mut surfaces: Vec<SceneSurface> = everything
            .into_iter()
            .filter(|s| crate::output::overlap(s.drawn(), reach) > 0.0)
            .collect();
        let nodes = self.frame_log.is_some().then(|| self.scene.node_boxes());
        // Window animations drawn through shaders, at the frame's time.
        let area = crate::output::logical_area(output);
        let output_rect = [
            f64::from(area.loc.x),
            f64::from(area.loc.y),
            f64::from(area.size.w),
            f64::from(area.size.h),
        ];
        let mut effects = self
            .scene
            .frame_effects(&surfaces, sample.max(now), output_rect);
        // The lock's picture fading out after an unlock, over everything:
        // through the unlock's effect when it has one.
        let through = self.scene.effects.ready[crate::render::effects::EffectKind::Unlock.index()];
        let (veil, unlock) = self.scene.frame_veil_with(sample.max(now), through);
        let mut veil: Vec<_> = veil
            .into_iter()
            .filter(|d| crate::output::overlap(d.dst, reach) > 0.0)
            .collect();
        if let Some(values) = unlock
            && !veil.is_empty()
        {
            effects.push(self.scene.unlock_effect(
                std::mem::take(&mut veil),
                values,
                output_rect,
                surfaces.len(),
            ));
        }
        self.scene.sample_time = None;
        let scale = view.scale;
        // What client material shaders read in this frame.
        self.renderer.material.frame = crate::render::passes::material::MaterialFrame {
            now: sample.max(now),
            // As client shaders see it (`materials::POINTER_RATE`).
            pointer: Some(self.materials.pointer_seen.unwrap_or(self.input.pointer)),
            reduced_motion: self.clients.appearance.reduced_motion,
        };
        let mut cursors = self.frame_overlays(&mut surfaces, output, scale);
        let locked = self.scene.lock.is_locked();
        // Some animations keep a frame from being sampled for screen
        // colour (`protocol::screen_colour`).
        let colour_unsafe = self.screen_colour_unsafe(&surfaces, &effects, &veil);
        let background = if locked {
            crate::scene::lock::LOCKED_BACKGROUND.to_linear()
        } else {
            self.background.to_linear()
        };

        let mut feedback = OutputPresentationFeedback::new(output);
        for node in self.scene.toplevels().filter(|n| n.is_visible()) {
            let primary = self
                .scene
                .output_for_rect(node_rect(&self.scene, node))
                .cloned();
            node.window.take_presentation_feedback(
                &mut feedback,
                |_, _| primary.clone(),
                |_, _| wp_presentation_feedback::Kind::empty(),
            );
        }

        let capture_policy = self.capture_policy();
        let capture_windows = self.capture_windows_for(output);
        // The screen's cursor as captures paint it (also where the screen
        // does not draw it), when a capture is waiting.
        let (capture_cursor, window_cursors) = if self.capture.is_waiting() {
            let pointer = self.input.pointer;
            let cursor = self
                .cursor_draw(pointer, scale)
                .filter(|c| crate::output::overlap(c.dst, reach) > 0.0);
            let windows: Vec<(NodeId, crate::cursor::CursorDraw)> = capture_windows
                .iter()
                .filter_map(|(node, scale)| {
                    let local = crate::capture::window_cursor_local(&self.scene, *node, pointer)?;
                    Some((*node, self.cursor_draw(local, *scale)?))
                })
                .collect();
            (cursor, windows)
        } else {
            (None, Vec::new())
        };
        // A lost device draws nothing (`crate::gpu_loss`): the frame goes
        // on without drawing, for its frame callbacks.
        let lost = self.renderer.gpu.is_lost();
        // The cursor plane (`crate::cursor_plane`): where the backend's
        // plane takes the cursor, it is left out of the frame.
        let cursor_on_plane = self.cursor_plane_frame(output, &mut cursors, lost);
        // Direct scan-out (DRM, `--drm-direct-scanout`): a full-screen
        // client buffer on the primary plane, nothing composed.
        let mut direct = false;
        // The sign that another program holds the keyboard
        // (`input::exclusive`), over everything of this frame: the cursor
        // too, which the present pass lays over the frame, is cut to the
        // output inside the band (and kept off the cursor plane,
        // `cursor_plane_frame`).
        self.renderer.signs = self.keyboard_sign_bands(output);
        if !self.renderer.signs.is_empty() {
            let area = crate::output::logical_area(output);
            let b = crate::input::exclusive::SIGN_WIDTH;
            let inside = [
                f64::from(area.loc.x) + b,
                f64::from(area.loc.y) + b,
                f64::from(area.size.w) - 2.0 * b,
                f64::from(area.size.h) - 2.0 * b,
            ];
            cursors.retain_mut(|c| crate::render::frame::crop_cursor(c, inside));
        }
        if !lost
            && let Backend::Drm(b) = &self.backend
            && b.direct_scanout_enabled()
            && !locked
            // The sign is composed over the frame.
            && self.renderer.signs.is_empty()
            && !self.renderer.verify_damage
            && !self.capture_counts().outputs.contains_key(&output.name())
            // Screen colour samples the composed frame.
            && !self.screen_colour.watching()
            // An animation is composed: no scan-out while one runs.
            && effects.is_empty()
            && veil.is_empty()
            && let Some((formats, size)) = b.primary_plane_formats(output)
        {
            let quads =
                crate::render::frame::scanout_quads(&self.renderer, &surfaces, &cursors, view);
            let shapes: Vec<_> = quads.iter().map(|(q, _)| q.clone()).collect();
            let turned = view.transform != smithay::utils::Transform::Normal;
            if let Ok(d) = crate::backend::drm::planes::direct_scanout(
                &shapes,
                size,
                turned,
                false,
                cursor_on_plane,
                &formats,
            ) && let Some((dmabuf, buffer)) = quads[d.quad].1.clone()
                && let Backend::Drm(b) = &mut self.backend
            {
                match b.present_direct(output, &dmabuf, d.fourcc, buffer, feedback) {
                    Ok(()) => {
                        direct = true;
                        feedback = OutputPresentationFeedback::new(output);
                    }
                    Err(f) => feedback = f,
                }
            }
        }
        // A frame the card had no memory for waits out its back-off: no
        // frame is tried meanwhile (`render::memory`), the last one stays.
        let held = !lost && self.renderer.memory.frames_held();
        // The secret windows' surfaces in this frame: plates in captures.
        let secret_whole =
            self.capture
                .note_secret(&output.name(), &self.scene, &surfaces, &effects, &veil);
        let mut shown = crate::render::passes::material::CustomShown::default();
        let outcome = if lost || held {
            FrameOutcome::Failed
        } else if self.test_render_stub {
            FrameOutcome::Rendered
        } else {
            let Some((target, render_state)) = self.backend.frame_parts(output) else {
                return;
            };
            let mut outcome = if direct {
                // Nothing composed: captures and the rest see no new frame.
                FrameOutcome::Unchanged
            } else {
                render_frame_with_cursor(
                    &mut self.renderer,
                    render_state,
                    target,
                    view,
                    background,
                    &surfaces,
                    &cursors,
                    &effects,
                    &veil,
                )
            };
            if outcome == FrameOutcome::Rendered && self.renderer.gpu.is_lost() {
                // Lost while the frame was submitted: wgpu dropped it.
                render_state.forget();
                outcome = FrameOutcome::Failed;
            }
            // What it showed of client shaders (taken before a window
            // capture renders again).
            shown = std::mem::take(&mut self.renderer.material.shown);
            // Captures that are due, while this frame's working image is current
            // (a failed frame has none: they wait for the next).
            if outcome != FrameOutcome::Failed {
                crate::capture::frame_rendered(
                    &mut self.capture,
                    &mut self.renderer,
                    render_state,
                    &self.scene,
                    crate::capture::FrameInfo {
                        output,
                        outcome,
                        time: frame_time.into(),
                        pointer: self.input.pointer,
                        scale,
                        background,
                        policy: capture_policy,
                        windows: &capture_windows,
                        view,
                        cursor: capture_cursor,
                        window_cursors: &window_cursors,
                        secret_whole,
                    },
                );
            }
            outcome
        };
        // Variable with VRR on (DRM), else the refresh interval.
        let refresh = self.backend.output_refresh(output);
        match outcome {
            FrameOutcome::Rendered => {
                self.stats.rendered += 1;
                if let (Some(log), Some(nodes)) = (&mut self.frame_log, nodes) {
                    let due = match &self.backend {
                        crate::backend::Backend::Headless(b) => b.last_frame_due(output),
                        _ => None,
                    };
                    log.push(FrameRecord {
                        output: output.name(),
                        time: sample.max(now),
                        due,
                        nodes,
                    });
                }
                tracing::trace!(
                    output = output.name(),
                    surfaces = surfaces.len(),
                    "frame rendered"
                );
                self.backend
                    .frame_submitted(output, feedback, frame_time, refresh);
                self.lock_record_frame(output, locked);
                self.screen_colour_frame(output, colour_unsafe);
            }
            FrameOutcome::Failed => {
                // Nothing was drawn: nothing is shown or committed, and the
                // next frame (in full, without what made the GPU refuse
                // this one) is asked for at once. Frame callbacks still go
                // out below, so clients keep drawing. (With the device
                // lost, `crate::gpu_loss` runs the frames instead.)
                feedback.discarded();
                if !lost {
                    self.stats.failed += 1;
                    if held {
                        // Its retry is set.
                        self.generation += 1;
                    } else if self.renderer.memory.short() {
                        // The card had no memory for it: the last frame
                        // stays on the screen and the next try waits
                        // (`render::memory`), instead of asking the card
                        // again at every refresh.
                        let wait = self.renderer.memory.frame_failed();
                        self.generation += 1;
                        self.retry_frames_in(wait);
                    } else {
                        self.mark_changed();
                    }
                }
            }
            FrameOutcome::Unchanged if direct => {
                // Shown on the primary plane; its feedback went with it.
                self.stats.rendered += 1;
                feedback.discarded();
                // The working image is not what is on screen.
                self.screen_colour_frame(output, true);
            }
            FrameOutcome::Unchanged => {
                self.stats.unchanged += 1;
                // The pointer may have moved over an unchanged frame: the
                // cursor plane alone is committed.
                self.backend.cursor_plane_commit(output);
                // What is on screen already shows these commits: when it
                // was shown, where the backend knows it (DRM: the last
                // flip's time and vblank sequence).
                match self.backend.last_presented(output) {
                    Some((time, sequence)) => {
                        use wp_presentation_feedback::Kind;
                        feedback.presented::<_, Monotonic>(
                            time,
                            refresh,
                            sequence,
                            Kind::Vsync | Kind::HwClock | Kind::HwCompletion,
                        );
                    }
                    None => feedback.presented(
                        frame_time,
                        refresh,
                        0,
                        wp_presentation_feedback::Kind::empty(),
                    ),
                }
            }
        }

        // Frame callbacks, from the output that shows most of a surface:
        // visible windows every frame of it; hidden ones (not mapped or not
        // placed yet, behind the lock, or covered by opaque surfaces
        // everywhere, `scene::occlusion`) none here, unless a capture or a
        // view (`limen_view_v1`) shows them (not while locked: a window's
        // capture is black then). What no frame answers is answered about
        // a second after its commit (`protocol::frame_callbacks`).
        let primary_output = self.scene.primary_output().cloned();
        for node in self.scene.toplevels() {
            let seen = node.is_visible() && !occluded.contains(&node.id);
            let shown =
                (seen || self.capture.is_captured(node.id) || self.scene.has_visible_view(node.id))
                    && !locked;
            let on = if node.is_visible() {
                self.scene
                    .output_for_rect(node_rect(&self.scene, node))
                    .cloned()
            } else {
                // Captured or viewed only: the primary output's frames.
                primary_output.clone()
            };
            let send = shown && on.as_ref() == Some(output);
            node.window.send_frame(output, frame_time, None, |_, _| {
                send.then(|| output.clone())
            });
        }
        // Shell, layer and decoration surfaces from the output they are
        // on, unless they are hidden; behind the lock none of them is
        // shown. Lock surfaces from their own output.
        let mut others: Vec<(WlSurface, Option<Output>)> = Vec::new();
        others.extend(self.scene.shells().map(|s| {
            let on = s
                .is_visible()
                .then(|| {
                    self.scene
                        .output_for_rect(shell_rect(&self.scene, s))
                        .cloned()
                })
                .flatten();
            (s.surface.clone(), on)
        }));
        others.extend(self.scene.layers().map(|l| {
            let on = (!l.hidden).then(|| l.output.clone());
            (l.surface.wl_surface().clone(), on)
        }));
        others.extend(self.scene.toplevels().flat_map(|n| {
            let on = n
                .is_visible()
                .then(|| {
                    self.scene
                        .output_for_rect(node_rect(&self.scene, n))
                        .cloned()
                })
                .flatten();
            n.decorations
                .iter()
                .map(move |d| (d.surface.clone(), on.clone()))
        }));
        if locked {
            for (_, on) in &mut others {
                *on = None;
            }
        }
        others.extend(
            self.scene
                .lock
                .entries()
                .iter()
                .filter(|e| e.surface.alive())
                .map(|e| (e.surface.wl_surface().clone(), Some(e.output.clone()))),
        );
        for (surface, on) in others {
            send_frames_for_tree(&surface, output, frame_time, on.as_ref());
        }
        self.frame_done_clients(output, frame_time);
        self.send_output_state_to_surfaces();

        self.idle_refresh_inhibit();

        // An output's frames come at most once a refresh, also when they
        // show nothing (`Backend::frame_unchanged`).
        if outcome == FrameOutcome::Unchanged && !direct {
            self.backend.frame_unchanged(output);
        }
        // Something that moves must show: once the frames that only motion
        // asked for showed no change on any output that presents, for
        // `UNSEEN_FRAMES` frames of each in a row, the motions end
        // (`crate::motion::unseen`).
        let mut moving = moving;
        let changed = match outcome {
            FrameOutcome::Rendered => Some(true),
            FrameOutcome::Unchanged if !direct => Some(false),
            _ => None,
        };
        if !moving {
            self.unseen_motion.reset();
        } else if let Some(changed) = changed {
            let outputs = self.scene.outputs().to_vec();
            let backend = &self.backend;
            if self
                .unseen_motion
                .frame(output, changed, &outputs, |o| backend.output_presents(o))
            {
                tracing::debug!(
                    frames = crate::motion::unseen::UNSEEN_FRAMES,
                    "motion showed no change on any output; it ends on its targets"
                );
                self.scene.finish_motions();
                self.stats.motions_ended_unseen += 1;
                moving = false;
            }
        }
        self.stats.unseen_motion = self.unseen_motion.most();
        // The card out of memory (`render::memory`): frames gone lean or
        // whole repaint every output in full; what was refused is tried
        // again when its wait is over.
        if self.renderer.memory.take_lean_change() {
            self.backend.forget_frames();
            if self.renderer.memory.lean() {
                // Short of memory: what only makes frames cheaper goes
                // too, on every output.
                self.backend.trim();
            }
            self.mark_changed();
        }
        if let Some(at) = self.renderer.memory.take_retry() {
            self.retry_frames_in(at.saturating_duration_since(std::time::Instant::now()));
        }
        // Client shaders: what this frame showed of them, and the
        // watchdog's verdicts.
        let animated_shader =
            self.material_frame_done(&output.name(), shown, outcome == FrameOutcome::Rendered);
        // A paced one (version 6): what the last drawn frame of this output
        // showed, also when this one changed nothing (a step not reached
        // yet). Not on an output that does not present: its frames stop.
        let paced_next = if self.backend.output_presents(output) {
            let now = self.backend.now().max(self.renderer.material.frame.now);
            self.materials.next_pace_step(
                &output.name(),
                &self.renderer.material.program_info,
                now,
                self.clients.appearance.reduced_motion,
            )
        } else {
            None
        };
        // Keep frames coming while anything moves, or an animated client
        // shader was drawn (that one at most `materials::SHADER_RATE`
        // frames a second: `shader_step`). With the manual clock, time
        // stands still between steps, so the next step asks instead.
        let shader_step =
            crate::protocol::materials::shader_step(output.current_mode().map_or(0, |m| m.refresh));
        if moving && !self.backend.clock_is_manual() {
            self.mark_changed();
        } else if animated_shader && !self.backend.clock_is_manual() {
            match shader_step {
                Some(step) => self.pace_frames_in(step.saturating_sub(started.elapsed())),
                None => self.mark_changed(),
            }
        } else if let Some(next) = paced_next
            && outcome != FrameOutcome::Failed
            && !self.backend.clock_is_manual()
        {
            // A paced one (version 6): the next frame when its time moves.
            let wait = next.saturating_sub(self.backend.now());
            self.pace_frames_in(wait.max(Duration::from_millis(1)));
        }
        self.stats.cpu_time += started.elapsed();
    }

    /// Which part of the layout `output`'s frames show: its area at its
    /// scale and transform, with a margin on every side where another
    /// output is near (see [`SEAM_MARGIN`]).
    pub fn frame_view(&self, output: &Output) -> FrameView {
        let area = crate::output::logical_area(output);
        let scale = output.current_scale().fractional_scale();
        let margin = (SEAM_MARGIN * scale).ceil() as u32;
        let m = SEAM_MARGIN.ceil() as i32;
        let (x, y, w, h) = (area.loc.x, area.loc.y, area.size.w, area.size.h);
        let strips = [
            Rectangle::new((x - m, y).into(), (m, h).into()),
            Rectangle::new((x, y - m).into(), (w, m).into()),
            Rectangle::new((x + w, y).into(), (m, h).into()),
            Rectangle::new((x, y + h).into(), (w, m).into()),
        ];
        let others: Vec<Rectangle<i32, Logical>> = self
            .scene
            .outputs()
            .iter()
            .filter(|o| *o != output)
            .map(crate::output::logical_area)
            .collect();
        let pad = strips.map(|strip| {
            if others.iter().any(|o| o.overlaps(strip)) {
                margin
            } else {
                0
            }
        });
        FrameView {
            origin: [f64::from(x), f64::from(y)],
            scale,
            transform: output.current_transform(),
            pad,
        }
    }

    /// Reads the primary output's last rendered frame back as RGBA pixels.
    pub fn read_last_frame(&self) -> anyhow::Result<RgbaImage> {
        let output = self
            .scene
            .primary_output()
            .cloned()
            .or_else(|| self.backend.outputs().into_iter().next())
            .ok_or_else(|| anyhow::anyhow!("there is no output"))?;
        self.read_output_frame(&output)
    }

    /// Reads `output`'s last rendered frame back, in its mode's
    /// orientation.
    pub fn read_output_frame(&self, output: &Output) -> anyhow::Result<RgbaImage> {
        let mut frame = self.backend.read_last_frame(&self.renderer.gpu, output)?;
        // The cursor on the plane, as the display engine lays it over.
        if let Some(cursor) = self.cursor_plane_shown(output) {
            crate::cursor_plane::blend_over(&mut frame, &cursor);
        }
        Ok(frame)
    }

    /// What `output`'s monitor shows: its last frame through the gamma
    /// ramp a client set (`zwlr_gamma_control_v1`), as the display engine
    /// applies it after scan-out. Screenshots and captures are the frame
    /// without the ramp ([`Self::read_output_frame`]), as on other
    /// compositors.
    pub fn read_displayed_frame(&self, output: &Output) -> anyhow::Result<RgbaImage> {
        let mut image = self.read_output_frame(output)?;
        if let Some(ramp) = self.backend.gamma_ramp(output) {
            ramp.apply_rgba(&mut image);
        }
        Ok(image)
    }

    /// The whole layout as one picture at `scale` pixels per logical pixel:
    /// every output's last frame, turned upright, resampled (nearest
    /// pixel) to its logical size times `scale`, at its place; the
    /// background colour where no output is.
    pub fn read_layout_frame(&self, scale: f64) -> anyhow::Result<RgbaImage> {
        let bounds = self.scene.layout_bounds();
        anyhow::ensure!(bounds.size.w > 0 && bounds.size.h > 0, "there is no output");
        let width = (f64::from(bounds.size.w) * scale).round().max(1.0) as u32;
        let height = (f64::from(bounds.size.h) * scale).round().max(1.0) as u32;
        let fill = self.background.to_array();
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..width * height {
            pixels.extend_from_slice(&[fill[0], fill[1], fill[2], 255]);
        }
        let mut image = RgbaImage {
            width,
            height,
            pixels,
        };
        for output in self.scene.outputs() {
            let frame = self.read_output_frame(output)?;
            let area = crate::output::logical_area(output);
            let transform = output.current_transform();
            let upright = crate::output::upright_pixel_size(output);
            let x0 = (f64::from(area.loc.x - bounds.loc.x) * scale).round() as i64;
            let y0 = (f64::from(area.loc.y - bounds.loc.y) * scale).round() as i64;
            let w = (f64::from(area.size.w) * scale).round() as i64;
            let h = (f64::from(area.size.h) * scale).round() as i64;
            for dy in 0..h {
                for dx in 0..w {
                    // The upright pixel, then where it is in the frame.
                    let ux = ((dx as f64 + 0.5) * f64::from(upright.0) / w as f64) as u32;
                    let uy = ((dy as f64 + 0.5) * f64::from(upright.1) / h as f64) as u32;
                    let (fx, fy) = crate::output::frame_pixel(
                        transform,
                        (ux.min(upright.0 - 1), uy.min(upright.1 - 1)),
                        upright,
                    );
                    let (x, y) = (x0 + dx, y0 + dy);
                    if x < 0 || y < 0 || x >= i64::from(width) || y >= i64::from(height) {
                        continue;
                    }
                    let from = ((fy * frame.width + fx) * 4) as usize;
                    let to = ((y as u32 * width + x as u32) * 4) as usize;
                    image.pixels[to..to + 4].copy_from_slice(&frame.pixels[from..from + 4]);
                }
            }
        }
        Ok(image)
    }

    /// Asks a toplevel to close.
    pub fn close_toplevel(&self, id: NodeId) {
        if let Some(node) = self.scene.node(id) {
            node.toplevel().send_close();
        }
    }
}

/// How far beyond its edges an output composes the layout where another
/// output is near, in logical pixels: glass within this distance of a seam
/// sees what is on the other side (blur, refraction and frost reach about
/// 3.5 σ plus the refraction depth; 128 covers a blur of σ 30 at the seam).
pub const SEAM_MARGIN: f64 = 128.0;

/// The part of the layout an output's frame composes (its area and the
/// margins of `view`), in global logical coordinates.
fn frame_reach(output: &Output, view: &FrameView) -> Rectangle<i32, Logical> {
    let area = crate::output::logical_area(output);
    let m = |px: u32| (f64::from(px) / view.scale).ceil() as i32;
    let [l, t, r, b] = view.pad.map(m);
    Rectangle::new(
        (area.loc.x - l, area.loc.y - t).into(),
        (area.size.w + l + r, area.size.h + t + b).into(),
    )
}

/// A window's box as drawn now, for choosing its output.
pub(crate) fn node_rect(scene: &Scene, node: &crate::scene::ToplevelNode) -> [f64; 4] {
    let (position, size) = scene.drawn_box(&node.props, node.committed_size());
    let scale = node.props.scale.value()[0];
    [position[0], position[1], size[0] * scale, size[1] * scale]
}

/// A shell surface's box as drawn now.
pub(crate) fn shell_rect(scene: &Scene, shell: &crate::scene::node::ShellNode) -> [f64; 4] {
    let content = crate::scene::tree::surface_size(&shell.surface);
    let (position, size) = scene.drawn_box(&shell.props, content);
    let scale = shell.props.scale.value()[0];
    [position[0], position[1], size[0] * scale, size[1] * scale]
}

/// Sends frame callbacks for a surface tree that is not a window, from the
/// output it is on (`on`; `None`: it is not shown). What is not answered
/// here is answered about a second after its commit
/// (`protocol::frame_callbacks`).
fn send_frames_for_tree(
    surface: &WlSurface,
    output: &Output,
    time: smithay::utils::Time<Monotonic>,
    on: Option<&Output>,
) {
    let here = on == Some(output);
    smithay::desktop::utils::send_frames_surface_tree(surface, output, time, None, |_, _| {
        here.then(|| output.clone())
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
        // Wayland clients reach the socket by its path (libwayland has no way
        // round the limit of a socket address): said at once, with the
        // limit, rather than as no free socket.
        if path.as_os_str().len() > crate::sockpath::MAX_PATH {
            return Err(crate::sockpath::too_long(
                &path,
                ": Wayland clients could not connect to it",
            )
            .into());
        }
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
                if path.as_os_str().len() > crate::sockpath::MAX_PATH {
                    return bind(path);
                }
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

#[cfg(test)]
mod socket_tests {
    use super::*;

    /// A Wayland socket whose path is past what a socket address holds is
    /// refused at once, with the path and the limit (clients could never
    /// reach it): not "no free wayland-N socket", as every name was tried.
    #[test]
    fn a_wayland_socket_past_the_limit_is_said_with_the_path_and_the_limit() {
        let mut dir = std::env::temp_dir().join(format!("limen-long-{}", std::process::id()));
        while dir.as_os_str().len() < 200 {
            dir.push("a-rather-long-runtime-directory");
        }
        std::fs::create_dir_all(&dir).unwrap();
        for socket in [None, Some("wayland-x".to_owned())] {
            let options = Options {
                socket,
                runtime_dir: Some(dir.clone()),
                ..Options::default()
            };
            let error = match bind_socket(&options) {
                Ok(_) => panic!("a socket bound at {}", dir.display()),
                Err(e) => format!("{e:#}"),
            };
            assert!(error.contains(&dir.display().to_string()), "{error}");
            assert!(error.contains("107"), "{error}");
            assert!(!error.contains("no free"), "{error}");
        }
        let root = std::env::temp_dir().join(format!("limen-long-{}", std::process::id()));
        std::fs::remove_dir_all(root).unwrap();
    }
}
