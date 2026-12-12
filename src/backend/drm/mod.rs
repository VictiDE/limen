//! The DRM backend: a real session on a virtual terminal.
//!
//! - Session: libseat (logind or seatd) through smithay; it opens the card
//!   and the input devices and says when the VT is switched away
//!   (`PauseSession`: limen is no longer DRM master) and back.
//! - Outputs: one per connected connector (`--drm-connector` drives only
//!   that one), named after the connector, identified by the monitor's
//!   EDID. Each has its own pipe: a CRTC (`assign.rs` decides which), the
//!   CRTC's primary plane, and atomic commits of its own (`atomic.rs`,
//!   `kms.rs`): a modeset or a flip touches one CRTC and spares the pipes
//!   of the other outputs. The mode is the connector's preferred one unless
//!   `--drm-mode`, `limen.toml` or `wlr-output-management` ask for another
//!   (`set_mode`).
//! - Frames, per output: three scan-out images (`alloc.rs`, `swapchain.rs`)
//!   that the normal render pipeline draws into; the present pass encodes
//!   to the scan-out format. A sync file from the GPU (`sync.rs`) is the
//!   plane's `IN_FENCE_FD`, or limen waits for the GPU before the commit.
//!   Page-flip events, routed by CRTC, drive each output's frame clock
//!   (`clock.rs`) and presentation feedback.
//! - Before an output's first modeset a ladder of `TEST_ONLY` commits finds
//!   a configuration the driver takes: Vulkan or GBM buffers, 10 or 8 bits,
//!   with or without resetting state left by the previous master.
//! - Input: libinput through smithay (`input.rs`), into the same path as
//!   the injected test input. Ctrl+Alt+F1..F12 switch VTs,
//!   Ctrl+Alt+Backspace stops limen.
//! - Hotplug: udev change events re-read the connectors; outputs come and
//!   go per connector (`hotplug.rs`).
//!
//! When an output may draw and commit is the pure state machine in
//! `session.rs`, one per output.

pub mod alloc;
pub mod assign;
pub mod atomic;
pub mod clock;
pub mod cursor;
/// The arrow, painted into captures by `crate::capture` (the frame's own
/// cursor is `crate::cursor`).
pub mod edid;
pub mod formats;
pub mod gamma;
pub mod gpu;
pub mod handover;
pub mod hotplug;
pub mod input;
pub mod kms;
pub mod mode;
pub mod oom;
pub mod planes;
pub mod probe;
pub mod pump;
pub mod readback;
pub mod session;
pub mod swapchain;
pub mod sync;

use std::{
    cell::RefCell,
    os::fd::OwnedFd,
    path::{Path, PathBuf},
    rc::Rc,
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
    backend::{
        input::InputEvent as RawInput,
        libinput::LibinputInputBackend,
        session::{Event as SessionEvent, Session, libseat::LibSeatSession},
        udev::{UdevBackend, UdevEvent},
    },
    desktop::utils::OutputPresentationFeedback,
    output::{Mode as OutputMode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        drm::control::{self, AtomicCommitFlags, Device as _, connector, crtc, plane},
        gbm, input as libinput,
        rustix::fs::OFlags,
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{DisplayHandle, backend::GlobalId},
    },
    utils::{Monotonic, Time, Transform},
    wayland::presentation::Refresh,
};

use self::{
    alloc::{Allocator, ScanoutImage},
    assign::assign_crtcs,
    atomic::{
        ModesetOptions, ObjectId, Pipe, PlaneFrame, build_disable, build_flip, build_modeset,
        build_power_off,
    },
    clock::FrameClock,
    formats::{FormatChoice, FormatPreference, ScanoutFormat, choose_format, modifier_name},
    gpu::{AdapterChoice, VulkanCtx, create_gpu},
    hotplug::{Action, ConnectorState},
    input::{
        BackendKeys, DEVICE_CHECK_DELAY, InputConfig, InputSeat, KeyVerdict, OpenLog, SeatDevices,
        Translated,
    },
    kms::{Card, Framebuffer, KmsState, object_id},
    mode::{ModeInfo, ModeRequest, choose_mode, refresh_mhz},
    session::OutputMachine,
    swapchain::Swapchain,
    sync::SyncFdExporter,
};
use crate::{
    Limen,
    backend::Backend,
    input::InputEvent,
    render::{
        GpuDevice, OutputEncoding, RenderTarget, Transfer,
        device::{GPU_WAIT, wait_for_gpu},
        frame::OutputRenderState,
    },
};

/// Scan-out images per output.
pub const BUFFERS: usize = 3;

/// How long to wait for a page-flip event before going on without it.
pub const FLIP_TIMEOUT: Duration = Duration::from_secs(1);

/// The DRM backend's settings (command line now, settings file later).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DrmOptions {
    /// The card node; default: the seat's primary GPU.
    pub device: Option<PathBuf>,
    /// Drive only this connector (`HDMI-A-1`); default: every connected
    /// one.
    pub connector: Option<String>,
    /// The mode of every output (a pin: it wins over `limen.toml`); an
    /// output without a mode of that size takes its default one.
    pub mode: Option<ModeRequest>,
    pub format: FormatPreference,
    /// Only this allocator; default: Vulkan, then GBM.
    pub allocator: Option<Allocator>,
    /// Never hand KMS a fence; wait for the GPU before each commit.
    pub no_fence: bool,
    /// Variable refresh on every output whose monitor can do it, whatever
    /// the settings say.
    pub vrr: bool,
    /// Draw a frame as soon as it is asked for, not as late as the
    /// measured frame time allows (`--drm-draw-at-once`).
    pub draw_at_once: bool,
    /// Show a full-screen client buffer on the primary plane without
    /// composing (`--drm-direct-scanout`; off until proven on a display).
    pub direct_scanout: bool,
    /// `--drm-cursor-plane`: the cursor plane as `LIMEN_CURSOR_PLANE=on`
    /// (every fallback to the composed cursor logged as a warning). The
    /// plane is used by default (`auto`, `crate::cursor_plane`).
    pub cursor_plane: bool,
    pub input: InputConfig,
    /// `limen.toml`'s `[[output]]` entries: their mode and VRR are used
    /// from an output's first modeset on (the compositor applies the same
    /// settings again afterwards, which then changes nothing).
    pub outputs: Vec<victi_config::OutputConfig>,
    /// Leave the last frame on the monitors when limen exits
    /// (`--drm-keep-frame-on-exit`, on in kiosk mode; see `handover`).
    pub keep_frame_on_exit: bool,
}

struct Slot {
    image: ScanoutImage,
    fb: Option<Framebuffer>,
    /// Counted in the GPU memory report (`render::accounting`).
    _accounting: crate::render::accounting::ExternalToken,
    /// Released to the foreign queue family (KMS) after its last frame;
    /// acquired back before the next one draws into it.
    released: std::cell::Cell<bool>,
}

impl Slot {
    fn fb_id(&self) -> u32 {
        self.fb.as_ref().map(|f| object_id(f.fb)).unwrap_or(0)
    }
}

/// The cursor plane of an output's CRTC (`cursor.rs`): what it shows, its
/// two CPU-filled buffers, and the timer of a cursor-only commit that
/// waits (VRR, `EBUSY`).
struct CursorPlane {
    state: cursor::PlaneState,
    buffers: Vec<cursor::Buffer>,
    timer: Option<RegistrationToken>,
}

/// The pipe of one output and its buffers.
struct Surface {
    connector: connector::Handle,
    crtc: crtc::Handle,
    plane: plane::Handle,
    mode: control::Mode,
    mode_blob: u64,
    format: ScanoutFormat,
    allocator: Allocator,
    swapchain: Swapchain<Slot>,
    /// The slot being drawn.
    drawing: Option<usize>,
    /// Whether commits carry `IN_FENCE_FD` (`pump::Fences`).
    fences: pump::Fences,
    /// What the driver accepted in a `TEST_ONLY` commit; `None` until
    /// tested (needs master).
    modeset_options: Option<ModesetOptions>,
    /// The CRTC shows this mode on this connector already (another master
    /// left it so): the first commit takes it over without a modeset
    /// (`handover`).
    adopt: bool,
}

impl Surface {
    fn pipe(&self) -> Pipe {
        Pipe {
            connector: object_id(self.connector),
            crtc: object_id(self.crtc),
            plane: object_id(self.plane),
        }
    }

    fn size(&self) -> (u32, u32) {
        let (w, h) = self.mode.size();
        (u32::from(w), u32::from(h))
    }
}

/// One connected connector limen made an output for: driven (it has a
/// pipe), waiting for a CRTC, or disabled.
struct DrmOutput {
    connector: connector::Handle,
    name: String,
    output: Output,
    /// While it is driven and enabled.
    global: Option<GlobalId>,
    /// The monitor's make, model and serial number, from its EDID.
    identity: edid::Identity,
    /// The pipe and its buffers, while it has a CRTC.
    surface: Option<Surface>,
    /// Why an enabled output has no pipe (no free CRTC, no buffers).
    waiting: Option<String>,
    /// Whether what it lacked was memory for its buffers: it is tried
    /// again by itself (`oom`).
    waiting_for_memory: bool,
    /// `[[output]] enabled`, `wlr-output-management`: a disabled output
    /// has no CRTC.
    enabled: bool,
    /// The mode asked for (`--drm-mode`, `set_mode`); `None`: the default
    /// choice.
    mode_request: Option<ModeRequest>,
    /// Variable refresh asked for (settings, `--drm-vrr`).
    vrr: bool,
    machine: OutputMachine,
    clock: FrameClock,
    render_state: OutputRenderState,
    fallback: Option<(wgpu::Texture, wgpu::TextureView)>,
    feedback: Option<OutputPresentationFeedback>,
    idle_scheduled: bool,
    /// How long its frames take (`clock::RenderBudget`), and the timer that
    /// starts the next one late.
    budget: clock::RenderBudget,
    frame_timer: Option<RegistrationToken>,
    /// After a frame that showed no change, the timer until the vblank it
    /// was drawn for: no frame before it (`pump::unchanged_wait`).
    paced: Option<RegistrationToken>,
    /// The frame being drawn or waiting for its flip (`CLOCK_MONOTONIC`).
    drawing: Option<pump::Drawing>,
    /// When the GPU finished the last submitted frame, if the queue said
    /// so before its flip (`on_submitted_work_done`; only a fallback for
    /// [`Self::frame_fence`]).
    gpu_done: Arc<std::sync::Mutex<Option<Duration>>>,
    /// The sync file of the frame waiting for its flip: when it signalled
    /// is when the GPU finished the frame.
    frame_fence: Option<OwnedFd>,
    /// When the last commit was made: a flip event stamped before it
    /// belongs to an earlier commit.
    last_commit_at: Duration,
    /// The timer that tries a failed commit again.
    retry_timer: Option<RegistrationToken>,
    /// The cursor plane, made on first use (`crate::cursor_plane`).
    cursor: Option<CursorPlane>,
    /// The CRTC for which no cursor plane could be made (not tried again
    /// for it).
    cursor_missing: Option<ObjectId>,
    /// Client buffers scanned out directly, with the commit that showed
    /// each: held until a later commit is on the screen.
    direct: Vec<(u64, Framebuffer, smithay::backend::renderer::utils::Buffer)>,
    /// Which frames are known to be on the screen (`pump::Presentation`).
    presentation: pump::Presentation,
    /// Commits of any kind (cursor-only ones too): the flip watchdog checks
    /// it still waits for the same one.
    serial: u64,
    flip_watchdog: Option<RegistrationToken>,
}

impl DrmOutput {
    fn id(&self) -> ObjectId {
        object_id(self.connector)
    }

    /// In `Backend::outputs`: driven, or disabled (a head that can be
    /// enabled again). An enabled output waiting for a CRTC is not.
    fn listed(&self) -> bool {
        self.surface.is_some() || !self.enabled
    }
}

pub struct DrmBackend {
    session: LibSeatSession,
    /// Whether limen is DRM master now (the session is active).
    session_active: bool,
    card_path: PathBuf,
    card: Card,
    gbm: Option<gbm::Device<Card>>,
    ctx: VulkanCtx,
    /// The device the renderer draws with too; every submission goes
    /// through it (`GpuDevice::submit`).
    gpu: Arc<GpuDevice>,
    device: wgpu::Device,
    display: DisplayHandle,
    libinput: libinput::Libinput,
    /// When libinput holds devices (only while the session is active).
    input_seat: InputSeat,
    /// What opening the input devices through the session did.
    input_log: Rc<RefCell<OpenLog>>,
    /// The check that the seat has an input device, after an activation.
    device_check: Option<RegistrationToken>,
    seat_name: String,
    /// A udev change of the card waits for the idle callback, so that a
    /// pause arriving in the same dispatch comes first.
    rescan_due: bool,
    /// The settings' `[input]`, applied to every device
    /// (`apply_input_settings`).
    input_settings: victi_config::InputConfig,
    /// The input devices, to configure again when the settings change.
    input_devices: Vec<libinput::Device>,
    kms: KmsState,
    /// The last reading of the connectors.
    connectors: Vec<ConnectorState>,
    /// In the device's connector order: the order of the layout.
    outputs: Vec<DrmOutput>,
    start: Instant,
    keys: BackendKeys,
    /// The pointer of absolute devices (tablets, VMs' pointers).
    pointer: [f64; 2],
    sync: Option<SyncFdExporter>,
    handle: LoopHandle<'static, Limen>,
    /// Outputs came, went or changed: the compositor's layout follows
    /// (`apply_output_change`).
    outputs_dirty: bool,
    /// The timer that tries again the outputs left without buffers for
    /// lack of memory, and its back-off (`oom`).
    memory_timer: Option<RegistrationToken>,
    memory_retry: oom::MemoryRetry,
    options: DrmOptions,
    /// Page-flip events are stamped with `CLOCK_MONOTONIC`; if the driver
    /// says not, the time an event is read is taken instead.
    monotonic_timestamps: bool,
    /// The gamma ramps clients set (`gamma.rs`).
    gamma: gamma::Ramps,
}

impl std::fmt::Debug for DrmBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrmBackend")
            .field("card", &self.card_path)
            .field(
                "outputs",
                &self
                    .outputs
                    .iter()
                    .map(|o| (&o.name, &o.machine))
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

fn rdev(path: &Path) -> anyhow::Result<libc::dev_t> {
    use std::os::unix::fs::MetadataExt;
    Ok(std::fs::metadata(path)
        .with_context(|| format!("stat {}", path.display()))?
        .rdev() as libc::dev_t)
}

fn output_mode(mode: &control::Mode) -> OutputMode {
    OutputMode {
        size: (i32::from(mode.size().0), i32::from(mode.size().1)).into(),
        refresh: refresh_mhz(mode) as i32,
    }
}

/// `LIMEN_DRM_ZERO_STAMPS=1`: page-flip timestamps are taken as zero (see
/// `DrmBackend::flipped`).
fn zero_stamps() -> bool {
    static ZERO: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ZERO.get_or_init(|| std::env::var_os("LIMEN_DRM_ZERO_STAMPS").is_some_and(|v| v == "1"))
}

/// Runs `f` on the DRM backend, if that is what runs.
fn with_drm<R>(state: &mut Limen, f: impl FnOnce(&mut DrmBackend) -> R) -> Option<R> {
    match &mut state.backend {
        Backend::Drm(b) => Some(f(b)),
        _ => None,
    }
}

impl DrmBackend {
    /// Opens the session, the card, the GPU and the input devices, makes
    /// the outputs and inserts the event sources.
    pub fn new(
        display: &DisplayHandle,
        handle: &LoopHandle<'static, Limen>,
        options: DrmOptions,
    ) -> anyhow::Result<(Arc<GpuDevice>, Self)> {
        let (mut session, notifier) = LibSeatSession::new().map_err(|e| {
            anyhow::anyhow!(
                "cannot open a seat session ({e}). Start limen --backend drm from a text \
                 console login (a VT), not over ssh and not inside another compositor."
            )
        })?;
        let seat = session.seat();
        tracing::info!(seat, active = session.is_active(), "session opened");

        let card_path = match &options.device {
            Some(p) => p.clone(),
            None => smithay::backend::udev::primary_gpu(&seat)
                .ok()
                .flatten()
                .or_else(probe::default_card)
                .context("no DRM card found")?,
        };
        let fd: OwnedFd = session
            .open(
                &card_path,
                OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOCTTY | OFlags::NONBLOCK,
            )
            .map_err(|e| {
                anyhow::anyhow!("opening {} through the session: {e}", card_path.display())
            })?;
        let card = Card(fd);
        card.enable_atomic()
            .context("the DRM driver does not offer atomic modesetting, which limen needs")?;
        tracing::info!(
            card = %card_path.display(),
            driver = card.driver_name(),
            monotonic_timestamps = card.has_monotonic_timestamps(),
            "DRM device opened"
        );
        let dev = rdev(&card_path)?;

        let gpu = Arc::new(create_gpu(AdapterChoice::DrmNode(dev))?);
        let ctx = VulkanCtx::new(&gpu)?;
        let sync = if options.no_fence {
            None
        } else {
            match SyncFdExporter::new(&ctx) {
                Ok(s) => Some(s),
                Err(e) => {
                    tracing::warn!("no sync files ({e}); limen waits for the GPU before commits");
                    None
                }
            }
        };
        let gbm = match card.0.try_clone().map(Card).map(gbm::Device::new) {
            Ok(Ok(g)) => Some(g),
            Ok(Err(e)) | Err(e) => {
                tracing::warn!("no GBM device: {e}");
                None
            }
        };

        let kms = kms::read_state(&card, kms::probe_on(kms::Reading::Start))?;
        let connectors = kms.connector_states();
        for c in &connectors {
            tracing::info!(
                connector = c.name,
                connected = c.connected,
                modes = c.modes.len(),
                non_desktop = c.non_desktop,
                "connector"
            );
            if c.connected && c.non_desktop {
                tracing::info!(
                    connector = c.name,
                    "a non-desktop connector (a VR headset): not an output"
                );
            }
        }
        let wanted: Vec<ObjectId> = hotplug::wanted(&connectors, options.connector.as_deref())
            .map(|c| c.id)
            .collect();
        if wanted.is_empty() {
            let connected: Vec<&str> = connectors
                .iter()
                .filter(|c| c.usable())
                .map(|c| c.name.as_str())
                .collect();
            match &options.connector {
                Some(name) => anyhow::bail!(
                    "connector {name} (--drm-connector) has no monitor; connected: {}",
                    if connected.is_empty() {
                        "none".to_string()
                    } else {
                        connected.join(", ")
                    }
                ),
                None => anyhow::bail!("no connected monitor"),
            }
        }

        // The seat is assigned when the session is active (`InputSeat`).
        let input_log = Rc::new(RefCell::new(OpenLog::default()));
        let libinput = libinput::Libinput::new_with_udev(input::SessionInterface::new(
            session.clone(),
            Rc::clone(&input_log),
        ));

        let active = session.is_active();
        let mut backend = Self {
            card_path,
            gbm,
            device: gpu.device.clone(),
            gpu: Arc::clone(&gpu),
            ctx,
            display: display.clone(),
            libinput: libinput.clone(),
            input_seat: InputSeat::default(),
            input_log,
            device_check: None,
            seat_name: seat.clone(),
            rescan_due: false,
            input_settings: victi_config::InputConfig::default(),
            input_devices: Vec::new(),
            kms,
            connectors,
            outputs: Vec::new(),
            start: Instant::now(),
            keys: BackendKeys::default(),
            pointer: [0.0, 0.0],
            sync,
            handle: handle.clone(),
            outputs_dirty: false,
            memory_timer: None,
            memory_retry: oom::MemoryRetry::default(),
            options,
            monotonic_timestamps: card.has_monotonic_timestamps(),
            gamma: gamma::Ramps::default(),
            card,
            session_active: active,
            session,
        };
        for id in wanted {
            backend.add_output(id);
        }
        backend.assign();
        if !backend.outputs.iter().any(|o| o.surface.is_some()) {
            let why: Vec<String> = backend
                .outputs
                .iter()
                .map(|o| format!("{}: {}", o.name, o.waiting.as_deref().unwrap_or("?")))
                .collect();
            anyhow::bail!("no monitor can be driven ({})", why.join("; "));
        }
        if let Some(s) = backend.outputs.iter().find_map(|o| o.surface.as_ref()) {
            let (w, h) = s.size();
            backend.pointer = [f64::from(w) / 2.0, f64::from(h) / 2.0];
        }
        // The compositor lays the outputs out (`Limen::outputs_changed`)
        // when it starts; nothing to tell it now.
        backend.outputs_dirty = false;

        // Event sources.
        handle
            .insert_source(notifier, |event, _, state| {
                crate::wakes::woke("drm-session");
                match event {
                    SessionEvent::PauseSession => pause(state),
                    SessionEvent::ActivateSession => resume(state),
                }
            })
            .map_err(|e| anyhow::anyhow!("inserting the session source: {e}"))?;
        handle
            .insert_source(LibinputInputBackend::new(libinput), |event, _, state| {
                crate::wakes::woke("drm-libinput");
                input_event(state, event)
            })
            .map_err(|e| anyhow::anyhow!("inserting the libinput source: {e}"))?;
        let udev = UdevBackend::new(&seat).context("watching udev")?;
        handle
            .insert_source(udev, move |event, _, state| {
                crate::wakes::woke("drm-udev");
                match event {
                    UdevEvent::Changed { device_id } if device_id == dev => hotplug(state),
                    UdevEvent::Removed { device_id } if device_id == dev => {
                        tracing::error!("the DRM device was removed; stopping");
                        state.loop_signal.stop();
                    }
                    _ => {}
                }
            })
            .map_err(|e| anyhow::anyhow!("inserting the udev source: {e}"))?;
        let events_fd = backend
            .card
            .0
            .try_clone()
            .context("duplicating the card fd")?;
        handle
            .insert_source(
                Generic::new(events_fd, Interest::READ, PollMode::Level),
                |_, _, state| {
                    crate::wakes::woke("drm-events");
                    drm_events(state);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the DRM event source: {e}"))?;

        // Started on the active VT: the input devices now (else with the
        // activation, `resume`).
        if backend.session_active {
            backend.activate_input();
        }

        Ok((gpu, backend))
    }

    fn index(&self, output: &Output) -> Option<usize> {
        self.outputs.iter().position(|o| &o.output == output)
    }

    fn index_of(&self, connector: ObjectId) -> Option<usize> {
        self.outputs.iter().position(|o| o.id() == connector)
    }

    fn get(&self, output: &Output) -> Option<&DrmOutput> {
        self.outputs.iter().find(|o| &o.output == output)
    }

    /// The outputs: driven ones and disabled ones, in the device's
    /// connector order. A connector waiting for a CRTC has none here.
    pub fn outputs(&self) -> Vec<Output> {
        self.outputs
            .iter()
            .filter(|o| o.listed())
            .map(|o| o.output.clone())
            .collect()
    }

    /// The monitor's make, model and serial number, from its EDID.
    pub fn identity(&self, output: &Output) -> Option<&edid::Identity> {
        self.get(output).map(|o| &o.identity)
    }

    pub fn output_global(&self, output: &Output) -> Option<&GlobalId> {
        self.get(output).and_then(|o| o.global.as_ref())
    }

    /// What the command line pins: `--drm-mode`, for every output.
    pub fn pins(&self, _output: &Output) -> crate::backend::OutputPins {
        crate::backend::OutputPins {
            mode: self.options.mode.map(ModeRequest::to_backend),
            ..Default::default()
        }
    }

    fn mode_infos(&self, connector: ObjectId) -> (Vec<control::Mode>, Vec<ModeInfo>) {
        let modes = self
            .kms
            .connector(connector)
            .map(|c| c.modes.clone())
            .unwrap_or_default();
        let infos = modes.iter().map(ModeInfo::from_drm).collect();
        (modes, infos)
    }

    /// The connector's modes (one per size and refresh rate, progressive).
    pub fn modes(&self, output: &Output) -> Vec<OutputMode> {
        let Some(o) = self.get(output) else {
            return Vec::new();
        };
        let (modes, infos) = self.mode_infos(o.id());
        mode::offered(&infos)
            .into_iter()
            .map(|i| output_mode(&modes[i]))
            .collect()
    }

    /// Sets the output's mode: one of the connector's modes (`Preferred`:
    /// the default choice; a size: that size at the closest refresh rate,
    /// or the fastest). A new size gets new buffers; the modeset comes with
    /// the next frame. Returns whether the mode changed. A size the
    /// connector does not have is an error (the mode stays).
    pub fn set_mode(
        &mut self,
        output: &Output,
        request: crate::backend::ModeRequest,
    ) -> anyhow::Result<bool> {
        let Some(i) = self.index(output) else {
            return Ok(false);
        };
        let request = ModeRequest::from_backend(request);
        let (modes, infos) = self.mode_infos(self.outputs[i].id());
        anyhow::ensure!(
            mode::has_size(&infos, request),
            "{} has no mode {}",
            self.outputs[i].name,
            request
                .map(|r| format!("{}x{}", r.size.0, r.size.1))
                .unwrap_or_else(|| "at all".to_string())
        );
        self.outputs[i].mode_request = request;
        let Some(surface) = &self.outputs[i].surface else {
            // Not driven: the mode is chosen when it is.
            return Ok(false);
        };
        let chosen = choose_mode(&infos, request).context("no mode")?;
        let mode = modes[chosen];
        if mode == surface.mode {
            return Ok(false);
        }
        tracing::info!(
            output = self.outputs[i].name,
            mode = mode::describe_choice(&infos, request, chosen),
            "mode chosen"
        );
        tracing::info!(
            output = self.outputs[i].name,
            from = ?surface.mode,
            to = ?mode,
            "new mode"
        );
        if mode.size() == surface.mode.size() {
            // Same buffers, another timing: a new blob and a modeset.
            let blob = kms::mode_blob(&self.card, &mode).context("creating the mode blob")?;
            let o = &mut self.outputs[i];
            let surface = o.surface.as_mut().unwrap();
            kms::destroy_blob(&self.card, std::mem::replace(&mut surface.mode_blob, blob));
            surface.mode = mode;
            surface.modeset_options = None;
            o.clock.reset(refresh_mhz(&mode));
            o.budget.reset();
            o.machine.remodeset();
            o.render_state.reset_damage();
            o.output
                .change_current_state(Some(output_mode(&mode)), None, None, None);
        } else {
            let crtc = surface.crtc;
            if let Err(e) = self.drive(i, crtc) {
                // No buffers of the new size: the output goes until a
                // rescan finds it a pipe again.
                self.undrive(i);
                self.left_waiting(i, &e);
                self.outputs_dirty = true;
                self.handle.insert_idle(apply_output_change);
                return Err(e);
            }
        }
        self.wake(i);
        Ok(true)
    }

    /// Turns an output on or off. Off: its pipe is turned off, its CRTC
    /// freed (a connector waiting for one may get it), its global removed.
    /// On: it is given a CRTC again if one is free (else it waits, and is
    /// not listed until it has one) and a global. Returns whether anything
    /// changed.
    pub fn set_enabled(
        &mut self,
        _display: &DisplayHandle,
        handle: &LoopHandle<'static, Limen>,
        output: &Output,
        enabled: bool,
    ) -> bool {
        let Some(i) = self.index(output) else {
            return false;
        };
        let changed = self.outputs[i].enabled != enabled;
        self.outputs[i].enabled = enabled;
        if !enabled {
            if self.outputs[i].surface.is_some() {
                tracing::info!(output = self.outputs[i].name, "output disabled");
                self.undrive(i);
            }
            self.outputs[i].waiting = None;
            self.outputs[i].waiting_for_memory = false;
        } else if self.outputs[i].surface.is_none() {
            tracing::info!(output = self.outputs[i].name, "output enabled");
        }
        // A freed CRTC may drive a connector that waited; an enabled one
        // wants one.
        if changed && self.assign() {
            self.outputs_dirty = true;
        }
        let Some(i) = self.index(output) else {
            return changed;
        };
        if enabled && self.outputs[i].surface.is_some() && self.outputs[i].global.is_none() {
            let global = self.outputs[i].output.create_global::<Limen>(&self.display);
            self.outputs[i].global = Some(global);
            self.wake(i);
        }
        if self.outputs_dirty {
            // Other outputs came: the compositor's layout follows, after
            // the change it is making now.
            handle.insert_idle(apply_output_change);
        }
        changed
    }

    /// Whether the output is enabled and driven: in the layout.
    pub fn is_enabled(&self, output: &Output) -> bool {
        self.get(output)
            .is_some_and(|o| o.enabled && o.surface.is_some())
    }

    fn vrr_capable_connector(&self, connector: ObjectId) -> bool {
        self.kms.props.value(connector, "vrr_capable") == Some(1)
    }

    /// Variable refresh: `VRR_ENABLED` on the output's CRTC from its next
    /// commit (a flip, or the modeset), where the connector is
    /// `vrr_capable`; `None` where it is not. `--drm-vrr` keeps it on.
    pub fn set_vrr(&mut self, output: &Output, on: bool) -> Option<bool> {
        let i = self.index(output)?;
        if !self.vrr_capable_connector(self.outputs[i].id()) {
            return None;
        }
        let on = on || self.options.vrr;
        let o = &mut self.outputs[i];
        if o.vrr != on {
            tracing::info!(output = o.name, on, "variable refresh");
            o.vrr = on;
            o.machine.request_frame();
            o.render_state.reset_damage();
            self.wake(i);
        }
        Some(on)
    }

    pub fn vrr_capable(&self, output: &Output) -> bool {
        self.get(output)
            .is_some_and(|o| self.vrr_capable_connector(o.id()))
    }

    /// Whether the output's next commit asks for variable refresh.
    fn vrr_wanted(&self, i: usize) -> bool {
        let o = &self.outputs[i];
        o.vrr && self.vrr_capable_connector(o.id())
    }

    /// When the frame the output is about to draw will be shown, in motion
    /// time (`now`): its CRTC's next vblank, predicted by its frame clock
    /// from the page flips so far; now before the first flip.
    pub fn presentation_time(&self, output: &Output) -> Duration {
        let now = self.now();
        let Some(o) = self.get(output) else {
            return now;
        };
        let monotonic = clock::monotonic_now();
        o.clock
            .next_vblank(monotonic)
            .map(|vblank| clock::rebase(vblank, monotonic, now))
            .unwrap_or(now)
    }

    /// The backend for the debug socket: per output its pipe, mode,
    /// buffers, power and counters; the connectors left without a CRTC.
    pub fn describe(&self) -> serde_json::Value {
        let outputs: Vec<serde_json::Value> = self
            .outputs
            .iter()
            .filter(|o| o.listed())
            .map(|o| {
                let s = o.surface.as_ref();
                let crtc = s.map(|s| object_id(s.crtc));
                serde_json::json!({
                    "name": o.name,
                    "connector": o.id(),
                    "enabled": o.enabled,
                    "crtc": crtc,
                    "plane": s.map(|s| object_id(s.plane)),
                    "mode": s.map(|s| format!(
                        "{}x{}@{:.3}",
                        s.mode.size().0,
                        s.mode.size().1,
                        f64::from(refresh_mhz(&s.mode)) / 1000.0
                    )),
                    "format": s.map(|s| s.format.fourcc.to_string()),
                    "allocator": s.map(|s| format!("{:?}", s.allocator)),
                    "modifier": s.map(|s| modifier_name(s.swapchain.buffer(0).image.dmabuf.modifier)),
                    "fences": s.map(|s| s.fences.use_fence()),
                    "fence_refusals": s.map(|s| s.fences.refusals),
                    "tested": s.map(|s| s.modeset_options.is_some()),
                    "power": if o.machine.power_on { "on" } else { "off" },
                    "vrr": {
                        "capable": self.vrr_capable_connector(o.id()),
                        "requested": o.vrr,
                        "enabled": crtc.and_then(|c| self.kms.props.value(c, "VRR_ENABLED")).map(|v| v == 1),
                    },
                    "refresh_interval_us": o.clock.interval().as_micros() as u64,
                    "estimated_stamps": o.clock.estimated,
                    "commits": o.presentation.commits,
                    "flips": o.presentation.flipped,
                    "blanked": o.presentation.blanked,
                    "missed_vblanks": o.clock.missed,
                    "late_frames_missed": o.budget.missed,
                    "render_budget_us": o.budget.budget().map(|b| b.as_micros() as u64),
                    "cursor_plane": o.cursor.as_ref().map(|c| {
                        let mut v = c.state.describe();
                        v["buffers"] = serde_json::json!(c.buffers.first().map(|b| format!("{:?}", b.kind())));
                        v
                    }),
                    "direct_scanout": !o.direct.is_empty(),
                    "early_flips": o.presentation.early_flips,
                    "failures": o.machine.failures,
                    "needs_modeset": o.machine.needs_modeset,
                })
            })
            .collect();
        let without_crtc: Vec<serde_json::Value> = self
            .outputs
            .iter()
            .filter(|o| !o.listed())
            .map(|o| {
                serde_json::json!({
                    "name": o.name,
                    "connector": o.id(),
                    "reason": o.waiting.as_deref().unwrap_or("no free CRTC"),
                    // Tried again by itself with back-off (`oom`).
                    "for_memory": o.waiting_for_memory,
                })
            })
            .collect();
        serde_json::json!({
            "kind": "drm",
            "card": self.card_path.display().to_string(),
            "session_active": self.session_active,
            "input": {
                "seat": self.seat_name,
                "active": self.input_seat.active(),
                "devices": self.input_seat.devices(),
                "configured": self.input_devices.len(),
                "opened": self.input_log.borrow().opened,
                "open_failures": self.input_log.borrow().failed.len(),
            },
            "only_connector": self.options.connector,
            "outputs": outputs,
            "without_crtc": without_crtc,
            "gamma": self.gamma_describe(),
        })
    }

    pub fn now(&self) -> Duration {
        self.start.elapsed()
    }

    /// Whether an output that can draw has a frame asked for.
    pub fn frame_pending(&self) -> bool {
        self.outputs.iter().any(|o| {
            o.enabled
                && o.surface.is_some()
                && o.machine.frame_wanted
                && o.machine.session_active
                && o.machine.power_on
        })
    }

    /// Frames committed to the output so far (see
    /// `Backend::frames_submitted`).
    pub fn frames_submitted(&self, output: &Output) -> u64 {
        self.get(output).map_or(0, |o| o.presentation.commits)
    }

    /// The last committed frame a page-flip event showed on the screen
    /// (the flip watchdog's guesses do not count).
    pub fn frames_presented(&self, output: &Output) -> u64 {
        self.get(output).map_or(0, |o| o.presentation.flipped)
    }

    /// Whether frame `n` (or a later one) of `output` is surely on the
    /// screen, or the screen is surely black (see `Backend::frame_shown`).
    pub fn frame_shown(&self, output: &Output, n: u64) -> bool {
        self.get(output).is_none_or(|o| o.presentation.shown(n)) || !self.output_visible(output)
    }

    /// The last presentation on `output`'s screen: its time
    /// (`CLOCK_MONOTONIC`) and vblank sequence, when the driver's stamp
    /// was believed (`clock::check_stamp`): what an unchanged frame's
    /// feedback reports with `HwClock`.
    pub fn last_presented(&self, output: &Output) -> Option<(Duration, u64)> {
        self.get(output)
            .and_then(|o| o.clock.last_presented_by_driver())
    }

    /// The refresh presentation feedback reports for `output`: variable
    /// (the mode's interval, the fastest) while its CRTC has
    /// `VRR_ENABLED`, else the measured interval.
    pub fn refresh(&self, output: &Output) -> Option<Refresh> {
        let o = self.get(output)?;
        o.surface.as_ref()?;
        Some(if o.clock.vrr() {
            Refresh::Variable(o.clock.nominal_interval())
        } else {
            Refresh::fixed(o.clock.interval())
        })
    }

    /// Whether the output's monitor is connected and driven.
    pub fn output_visible(&self, output: &Output) -> bool {
        self.get(output)
            .is_some_and(|o| o.enabled && o.surface.is_some() && o.machine.connected)
    }

    /// Whether the output makes frames now: connected, driven, powered on
    /// (not DPMS off) and the session active.
    pub fn output_presents(&self, output: &Output) -> bool {
        self.output_visible(output)
            && self
                .get(output)
                .is_some_and(|o| o.machine.power_on && o.machine.session_active)
    }

    /// The frame being drawn showed no change: the output's next frame
    /// waits for the vblank this one was drawn for (`pump::unchanged_wait`,
    /// `Backend::frame_unchanged`).
    pub fn frame_unchanged(&mut self, output: &Output) {
        let Some(i) = self.index(output) else {
            return;
        };
        let o = &mut self.outputs[i];
        if o.paced.is_some() {
            return;
        }
        let now = clock::monotonic_now();
        let wait = pump::unchanged_wait(o.drawing.and_then(|d| d.aimed), o.clock.interval(), now);
        self.pace(i, wait);
    }

    /// Output `i` draws no frame for `wait` (none if it is zero): after an
    /// unchanged frame, or a flip event that came early.
    fn pace(&mut self, i: usize, wait: Duration) {
        if wait.is_zero() || self.outputs[i].paced.is_some() {
            return;
        }
        let connector = self.outputs[i].id();
        let token = self
            .handle
            .insert_source(Timer::from_duration(wait), move |_, _, state| {
                crate::wakes::woke("drm-paced");
                with_drm(state, |b| {
                    if let Some(i) = b.index_of(connector) {
                        b.outputs[i].paced = None;
                        b.wake(i);
                    }
                });
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => self.outputs[i].paced = Some(token),
            Err(e) => tracing::warn!("cannot insert the frame pacing timer: {e}"),
        }
    }

    /// The GPU device was lost (`crate::gpu_loss`): a new one on the same
    /// card, a new Vulkan context and sync-file exporter, and every driven
    /// output built again on it (new scan-out buffers; the next frame of
    /// each is a modeset). Not proven on a display yet (`docs/drm.md`).
    pub fn recreate_gpu(&mut self) -> anyhow::Result<Arc<GpuDevice>> {
        let dev = rdev(&self.card_path)?;
        let gpu = Arc::new(create_gpu(AdapterChoice::DrmNode(dev))?);
        let ctx = VulkanCtx::new(&gpu)?;
        let sync = if self.options.no_fence {
            None
        } else {
            SyncFdExporter::new(&ctx)
                .inspect_err(|e| tracing::warn!("no sync files on the new device ({e})"))
                .ok()
        };
        // The old exporter waits for its device (bounded) and leaks its
        // semaphore on a lost one.
        self.sync = sync;
        self.ctx = ctx;
        self.gpu = Arc::clone(&gpu);
        self.device = gpu.device.clone();
        for i in 0..self.outputs.len() {
            // The cursor plane's buffers are the CPU's: they stay.
            let o = &mut self.outputs[i];
            o.fallback = None;
            o.render_state = OutputRenderState::default();
            *o.gpu_done.lock().unwrap() = None;
            o.drawing = None;
            let Some(crtc) = o.surface.as_ref().map(|s| s.crtc) else {
                continue;
            };
            if let Err(e) = self.drive(i, crtc) {
                tracing::error!(
                    output = self.outputs[i].name,
                    "cannot drive it on the new GPU device: {e:#}"
                );
                self.undrive(i);
                self.left_waiting(i, &e);
                self.outputs_dirty = true;
            }
        }
        self.wake_all();
        Ok(gpu)
    }

    /// See `Backend::forget_frames`.
    pub fn forget_frames(&mut self) {
        for o in &mut self.outputs {
            o.render_state.forget();
        }
    }

    /// See [`super::Backend::trim`].
    pub fn trim(&mut self) {
        for o in &mut self.outputs {
            o.render_state.trim();
        }
    }

    pub fn schedule_frame(&mut self, _handle: &LoopHandle<'static, Limen>) {
        for i in 0..self.outputs.len() {
            self.outputs[i].machine.request_frame();
            self.wake(i);
        }
    }

    /// Inserts an idle callback that draws or powers off output `i`, if
    /// one is due.
    fn wake(&mut self, i: usize) {
        let draw_at_once = self.options.draw_at_once;
        let o = &mut self.outputs[i];
        if o.idle_scheduled
            || o.frame_timer.is_some()
            || o.paced.is_some()
            || o.surface.is_none()
            || !o.enabled
            || !(o.machine.should_render() || o.machine.should_power_off())
        {
            return;
        }
        let connector = o.id();
        // As late as the frame time allows: the slowest recent frame and a
        // margin before the next vblank (see `clock`).
        let now = clock::monotonic_now();
        let start = pump::start_at(
            &o.clock,
            &o.budget,
            now,
            draw_at_once || o.machine.should_power_off(),
        );
        if let Some(start) = start {
            let timer = Timer::from_duration(start.saturating_sub(now));
            let token = self.handle.insert_source(timer, move |_, _, state| {
                crate::wakes::woke("drm-frame-timer");
                with_drm(state, |b| {
                    if let Some(i) = b.index_of(connector) {
                        b.outputs[i].frame_timer = None;
                    }
                });
                frame(state, connector);
                TimeoutAction::Drop
            });
            match token {
                Ok(token) => {
                    self.outputs[i].frame_timer = Some(token);
                    return;
                }
                Err(e) => tracing::warn!("cannot insert the frame timer: {e}"),
            }
        }
        let o = &mut self.outputs[i];
        o.idle_scheduled = true;
        self.handle.insert_idle(move |state| {
            with_drm(state, |b| {
                if let Some(i) = b.index_of(connector) {
                    b.outputs[i].idle_scheduled = false;
                }
            });
            frame(state, connector);
        });
    }

    fn wake_all(&mut self) {
        for i in 0..self.outputs.len() {
            self.wake(i);
        }
    }

    /// Makes output `i`'s cursor plane if it has none for its CRTC yet;
    /// false if there is none to be had (said once per CRTC).
    fn ensure_cursor_plane(&mut self, i: usize) -> bool {
        let Some(crtc) = self.outputs[i].surface.as_ref().map(|s| s.crtc) else {
            return false;
        };
        if self.outputs[i]
            .cursor
            .as_ref()
            .is_some_and(|c| c.state.crtc == object_id(crtc))
        {
            return true;
        }
        if let Some(old) = self.outputs[i].cursor.take() {
            self.free_cursor(old);
        }
        if self.outputs[i].cursor_missing == Some(object_id(crtc)) {
            return false;
        }
        match self.make_cursor_plane(i, crtc) {
            Ok(c) => {
                tracing::info!(
                    output = self.outputs[i].name,
                    plane = c.state.plane,
                    size = ?c.state.size,
                    buffers = ?c.buffers[0].kind(),
                    "cursor plane"
                );
                self.outputs[i].cursor = Some(c);
                true
            }
            Err(e) => {
                tracing::info!(
                    output = self.outputs[i].name,
                    "no cursor plane: {e:#}; the cursor is composed"
                );
                self.outputs[i].cursor_missing = Some(object_id(crtc));
                false
            }
        }
    }

    fn make_cursor_plane(&self, i: usize, crtc: crtc::Handle) -> anyhow::Result<CursorPlane> {
        let taken: Vec<ObjectId> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .filter_map(|(_, o)| o.cursor.as_ref().map(|c| c.state.plane))
            .collect();
        let candidates: Vec<_> = self
            .kms
            .planes
            .iter()
            .map(|p| {
                (
                    object_id(p.handle),
                    p.kind == control::PlaneType::Cursor,
                    p.possible_crtcs.iter().map(|c| object_id(*c)).collect(),
                    p.formats.clone(),
                )
            })
            .collect();
        let plane = planes::cursor_plane(&candidates, object_id(crtc), &taken)
            .context("the CRTC has no free cursor plane that takes ARGB8888 without a modifier")?;
        let hints = self
            .kms
            .props
            .value(plane, "SIZE_HINTS")
            .filter(|blob| *blob != 0)
            .and_then(|blob| self.card.get_property_blob(blob).ok())
            .map(|blob| cursor::parse_size_hints(&blob))
            .unwrap_or_default();
        let size = cursor::buffer_size(&hints, self.card.cursor_size());
        let only = cursor::buffer_preference();
        let first = cursor::Buffer::allocate(&self.card, self.gbm.as_ref(), size, only)?;
        let second = match cursor::Buffer::allocate(&self.card, self.gbm.as_ref(), size, only) {
            Ok(b) => b,
            Err(e) => {
                first.free(&self.card);
                return Err(e);
            }
        };
        let state = cursor::PlaneState::new(
            plane,
            object_id(crtc),
            size,
            [object_id(first.fb), object_id(second.fb)],
        );
        Ok(CursorPlane {
            state,
            buffers: vec![first, second],
            timer: None,
        })
    }

    fn free_cursor(&self, cursor: CursorPlane) {
        if let Some(timer) = cursor.timer {
            self.handle.remove(timer);
        }
        for buffer in cursor.buffers {
            buffer.free(&self.card);
        }
    }

    /// Whether `output` has a cursor plane (made on first use).
    pub fn cursor_plane_available(&mut self, output: &Output) -> bool {
        let Some(i) = self.index(output) else {
            return false;
        };
        self.outputs[i].enabled && self.ensure_cursor_plane(i)
    }

    /// What `output`'s cursor plane shows from its next commit on. The
    /// first picture after the plane was made or the session resumed is
    /// tried with a `TEST_ONLY` commit; a refusal makes the plane take
    /// nothing until the next resume.
    pub fn cursor_plane_show(
        &mut self,
        output: &Output,
        wanted: Option<&crate::cursor_plane::PlaneCursor>,
    ) -> Result<(), crate::cursor_plane::Fallback> {
        use crate::cursor_plane::Fallback;
        let i = self.index(output).ok_or(Fallback::NoPlane)?;
        let session_active = self.session_active;
        let o = &mut self.outputs[i];
        // The CRTC shows limen's mode: a test means something.
        let ready = !o.machine.needs_modeset && o.machine.power_on && o.machine.connected;
        let pipe = o
            .surface
            .as_ref()
            .map(Surface::pipe)
            .ok_or(Fallback::NoPlane)?;
        let c = o.cursor.as_mut().ok_or(Fallback::NoPlane)?;
        c.state.show(wanted)?;
        if wanted.is_none() || c.state.tested || !session_active || !ready {
            return Ok(());
        }
        // The plane with the picture at its place (any buffer of the
        // right size: a test reads no pixels).
        let prepared = c.state.prepare();
        let request = match planes::build_frame(
            &self.kms.props,
            pipe,
            None,
            Some((c.state.plane, prepared.frame)),
            None,
        ) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(output = o.name, "cursor plane: {e}; the cursor is composed");
                c.state.refuse(Fallback::Refused);
                return Err(Fallback::Refused);
            }
        };
        match kms::commit(&self.card, &request, AtomicCommitFlags::TEST_ONLY) {
            Ok(()) => {
                c.state.tested = true;
                Ok(())
            }
            Err(e) if cursor::refuses_state(&e) => {
                tracing::warn!(
                    output = o.name,
                    request = request.describe(),
                    "the driver refuses the cursor plane ({e}); the cursor is composed"
                );
                c.state.refuse(Fallback::Refused);
                Err(Fallback::Refused)
            }
            // Not about the plane (master lost around a VT switch): tested
            // again with the next picture.
            Err(e) => {
                tracing::debug!(output = o.name, "cursor plane test: {e}");
                Ok(())
            }
        }
    }

    /// Commits `output`'s cursor plane alone if what it shows changed (no
    /// frame was drawn): now, at the pending page flip, or a little later
    /// with VRR (`cursor::when_to_commit`).
    pub fn cursor_plane_commit(&mut self, output: &Output) {
        if let Some(i) = self.index(output) {
            self.cursor_commit(i);
        }
    }

    fn cursor_commit(&mut self, i: usize) {
        let session_active = self.session_active;
        let o = &mut self.outputs[i];
        let (Some(c), Some(surface)) = (o.cursor.as_mut(), o.surface.as_ref()) else {
            return;
        };
        let may_commit = session_active
            && o.enabled
            && o.machine.connected
            && o.machine.power_on
            && !o.machine.needs_modeset
            && !o.machine.failing();
        let vrr = self.kms.props.value(object_id(surface.crtc), "VRR_ENABLED") == Some(1);
        let facts = c.state.facts(
            may_commit,
            o.machine.flip_pending,
            vrr,
            clock::monotonic_now(),
        );
        match cursor::when_to_commit(facts) {
            cursor::CursorCommit::Nothing => {}
            cursor::CursorCommit::AfterFlip => c.state.deferred = true,
            cursor::CursorCommit::In(wait) => self.cursor_commit_after(i, wait),
            cursor::CursorCommit::Now => self.commit_cursor_only(i),
        }
    }

    /// Tries output `i`'s cursor-only commit again after `wait`.
    fn cursor_commit_after(&mut self, i: usize, wait: Duration) {
        let connector = self.outputs[i].id();
        let Some(c) = self.outputs[i].cursor.as_mut() else {
            return;
        };
        if c.timer.is_some() {
            return;
        }
        let token = self
            .handle
            .insert_source(Timer::from_duration(wait), move |_, _, state| {
                crate::wakes::woke("drm-cursor-timer");
                with_drm(state, |b| {
                    if let Some(i) = b.index_of(connector) {
                        if let Some(c) = b.outputs[i].cursor.as_mut() {
                            c.timer = None;
                        }
                        b.cursor_commit(i);
                    }
                });
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => c.timer = Some(token),
            Err(e) => tracing::warn!("cannot insert the cursor plane's timer: {e}"),
        }
    }

    /// Writes the picture `prepared` shows into its buffer, if it does not
    /// hold it yet. Only while no commit of the CRTC is pending.
    fn write_cursor(&mut self, i: usize, prepared: &cursor::Prepared) -> anyhow::Result<()> {
        let (Some(buffer), Some(key)) = (prepared.buffer, prepared.write) else {
            return Ok(());
        };
        let card = &self.card;
        let Some(c) = self.outputs[i].cursor.as_mut() else {
            return Ok(());
        };
        let picture = c
            .state
            .wanted()
            .map(|w| w.picture.clone())
            .filter(|p| p.key == key)
            .context("the cursor's picture changed")?;
        match c.buffers[buffer].write(card, &picture.pixels, picture.size) {
            Ok(()) => {
                c.state.written(buffer, key);
                Ok(())
            }
            Err(e) => {
                c.state.write_failed(buffer);
                Err(e)
            }
        }
    }

    /// A commit of output `i`'s cursor plane alone: not a frame (nothing
    /// drawn, no frame callbacks, no render-time sample), but its page flip
    /// is waited for like a frame's.
    fn commit_cursor_only(&mut self, i: usize) {
        use crate::cursor_plane::Fallback;
        let Some(pipe) = self.outputs[i].surface.as_ref().map(Surface::pipe) else {
            return;
        };
        let Some(prepared) = self.outputs[i].cursor.as_ref().map(|c| c.state.prepare()) else {
            return;
        };
        if let Err(e) = self.write_cursor(i, &prepared) {
            tracing::warn!(output = self.outputs[i].name, "cursor plane: {e:#}");
            self.cursor_refused(i, Fallback::CommitFailed);
            return;
        }
        let plane = self.outputs[i].cursor.as_ref().unwrap().state.plane;
        let request = match planes::build_frame(
            &self.kms.props,
            pipe,
            None,
            Some((plane, prepared.frame)),
            None,
        ) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("cursor plane request: {e}");
                self.cursor_refused(i, Fallback::Refused);
                return;
            }
        };
        let flags = AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::PAGE_FLIP_EVENT;
        let committing = clock::monotonic_now();
        match kms::commit(&self.card, &request, flags) {
            Ok(()) => {
                self.kms.props.apply(&request);
                let o = &mut self.outputs[i];
                if let Some(c) = o.cursor.as_mut() {
                    c.state.taken(&prepared, committing, false);
                }
                // Not a frame: the primary plane keeps what it shows, and
                // the frame count (what the lock waits for) stays.
                o.machine.committed();
                o.last_commit_at = committing;
                self.arm_flip_watchdog(i);
            }
            Err(e) if e.raw_os_error() == Some(libc::EBUSY) => {
                // A commit of the CRTC is still pending (one the flip
                // watchdog stopped waiting for): try again in a refresh.
                tracing::debug!(output = self.outputs[i].name, "cursor plane commit: EBUSY");
                let interval = self.outputs[i].clock.interval();
                self.cursor_commit_after(i, interval);
            }
            Err(e) if cursor::refuses_state(&e) => {
                tracing::warn!(
                    output = self.outputs[i].name,
                    request = request.describe(),
                    "cursor plane commit refused ({e}); the cursor is composed"
                );
                self.cursor_refused(i, Fallback::CommitFailed);
            }
            Err(e) => tracing::debug!(output = self.outputs[i].name, "cursor plane commit: {e}"),
        }
    }

    /// Output `i`'s cursor plane takes nothing until the session resumes;
    /// a frame composes the cursor (the compositor's next `show` hears why).
    fn cursor_refused(&mut self, i: usize, reason: crate::cursor_plane::Fallback) {
        if let Some(c) = self.outputs[i].cursor.as_mut() {
            c.state.refuse(reason);
        }
        self.outputs[i].machine.request_frame();
        self.wake(i);
    }

    /// Output `i`'s cursor plane in a frame's request: its properties if
    /// what it shows changes (always with a modeset, which may have turned
    /// it off), the picture written first. What to record once the commit
    /// is taken ([`Self::cursor_taken`]).
    fn cursor_into(
        &mut self,
        i: usize,
        request: &mut atomic::AtomicRequest,
        pipe: Pipe,
        modeset: bool,
    ) -> Option<cursor::Prepared> {
        let changed = self.outputs[i].cursor.as_ref()?.state.changed();
        if !modeset && !changed {
            return None;
        }
        let mut prepared = self.outputs[i].cursor.as_ref()?.state.prepare();
        if let Err(e) = self.write_cursor(i, &prepared) {
            tracing::warn!(output = self.outputs[i].name, "cursor plane: {e:#}");
            self.cursor_refused(i, crate::cursor_plane::Fallback::CommitFailed);
            prepared = self.outputs[i].cursor.as_ref()?.state.prepare();
        }
        let plane = self.outputs[i].cursor.as_ref()?.state.plane;
        match planes::set_cursor(request, &self.kms.props, pipe, plane, prepared.frame) {
            Ok(()) => Some(prepared),
            Err(e) => {
                tracing::debug!("cursor plane: {e}");
                None
            }
        }
    }

    /// A frame's commit with `prepared` (from [`Self::cursor_into`]) was
    /// taken.
    fn cursor_taken(&mut self, i: usize, prepared: Option<cursor::Prepared>) {
        let now = clock::monotonic_now();
        if let Some(c) = self.outputs[i].cursor.as_mut() {
            match prepared {
                Some(p) => c.state.taken(&p, now, true),
                None => c.state.frame_committed(now),
            }
        }
    }

    /// A frame's commit of output `i` failed: if it carried a change of the
    /// cursor plane and the driver refuses the state, the plane takes
    /// nothing until a resume (the retry composes the cursor).
    fn cursor_frame_failed(&mut self, i: usize, error: &anyhow::Error) {
        let refused = error
            .chain()
            .filter_map(|e| e.downcast_ref::<std::io::Error>())
            .any(cursor::refuses_state);
        let o = &mut self.outputs[i];
        if let Some(c) = o.cursor.as_mut()
            && refused
            && c.state.changed()
            && c.state.wanted().is_some()
        {
            tracing::warn!(
                output = o.name,
                "a frame with the cursor plane was refused; the cursor is composed"
            );
            c.state.refuse(crate::cursor_plane::Fallback::CommitFailed);
        }
    }

    /// The other outputs' cursor planes, with their CRTCs: what a modeset
    /// of output `i` spares (`cursor::spare_cursor_planes`).
    fn other_cursor_planes(&self, i: usize) -> Vec<(ObjectId, ObjectId)> {
        self.outputs
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .filter_map(|(_, o)| o.cursor.as_ref().map(|c| (c.state.plane, c.state.crtc)))
            .collect()
    }

    /// Output `i`'s pipe was turned off (power off, blank, disable): its
    /// cursor plane with it.
    fn cursor_turned_off(&mut self, i: usize) {
        if let Some(c) = self.outputs[i].cursor.as_mut() {
            c.state.turned_off();
        }
    }

    /// Whether direct scan-out is on (`--drm-direct-scanout`).
    pub fn direct_scanout_enabled(&self) -> bool {
        self.options.direct_scanout
    }

    /// What the primary plane of `output` takes, and the mode's size.
    pub fn primary_plane_formats(
        &self,
        output: &Output,
    ) -> Option<(formats::PlaneFormats, (u32, u32))> {
        let o = self.get(output)?;
        let surface = o.surface.as_ref()?;
        let plane = self.kms.planes.iter().find(|p| p.handle == surface.plane)?;
        Some((plane.formats.clone(), surface.size()))
    }

    /// Shows `dmabuf` (as `fourcc`) on `output`'s primary plane instead of
    /// a composed frame: a framebuffer of it, a `TEST_ONLY` commit, then the
    /// flip. `buffer` is held until a later frame is on the screen.
    /// Returns false (and changes nothing) if the driver does not take it:
    /// the frame is then composed.
    pub fn present_direct(
        &mut self,
        output: &Output,
        dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf,
        fourcc: u32,
        buffer: smithay::backend::renderer::utils::Buffer,
        feedback: OutputPresentationFeedback,
    ) -> Result<(), OutputPresentationFeedback> {
        let Some(i) = self.index(output) else {
            return Err(feedback);
        };
        let o = &self.outputs[i];
        let Some(surface) = o.surface.as_ref() else {
            return Err(feedback);
        };
        if o.machine.needs_modeset || !o.machine.should_render() && surface.drawing.is_none() {
            return Err(feedback);
        }
        // A new gamma ramp goes with a composed frame's flip.
        if self.gamma_pending(i) {
            return Err(feedback);
        }
        let Ok(code) = drm_fourcc::DrmFourcc::try_from(fourcc) else {
            return Err(feedback);
        };
        let fb = match kms::add_client_framebuffer(&self.card, dmabuf, code) {
            Ok(fb) => fb,
            Err(e) => {
                tracing::debug!(
                    output = o.name,
                    "no framebuffer of the client's buffer: {e}"
                );
                return Err(feedback);
            }
        };
        let pipe = surface.pipe();
        let frame = PlaneFrame::full(object_id(fb.fb), surface.size());
        let mut request = match planes::build_frame(&self.kms.props, pipe, Some(&frame), None, None)
        {
            Ok(r) => r,
            Err(e) => {
                tracing::debug!("direct scan-out request: {e}");
                kms::remove_framebuffer(&self.card, fb);
                return Err(feedback);
            }
        };
        let cursor = self.cursor_into(i, &mut request, pipe, false);
        let o = &self.outputs[i];
        let test = AtomicCommitFlags::TEST_ONLY;
        if let Err(e) = kms::commit(&self.card, &request, test) {
            tracing::debug!(
                output = o.name,
                "the driver refuses the client's buffer: {e}"
            );
            kms::remove_framebuffer(&self.card, fb);
            return Err(feedback);
        }
        let flags = AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::PAGE_FLIP_EVENT;
        let committing = clock::monotonic_now();
        if let Err(e) = kms::commit(&self.card, &request, flags) {
            tracing::debug!(output = o.name, "direct scan-out commit: {e}");
            kms::remove_framebuffer(&self.card, fb);
            return Err(feedback);
        }
        self.kms.props.apply(&request);
        self.cursor_taken(i, cursor);
        let o = &mut self.outputs[i];
        // The drawing slot goes back unused (`end_frame`); the swapchain's
        // images do not hold this frame, so the next composed frame is
        // painted in full.
        o.render_state.reset_damage();
        o.machine.committed();
        o.presentation.committed();
        o.last_commit_at = committing;
        // Not a frame drawn: no render time to measure.
        o.drawing = None;
        if let Some(mut old) = o.feedback.replace(feedback) {
            old.discarded();
        }
        self.arm_flip_watchdog(i);
        let o = &mut self.outputs[i];
        o.direct.push((o.presentation.commits, fb, buffer));
        Ok(())
    }

    /// The output's render state, read only (`Backend::render_state`).
    pub fn render_state(&self, output: &Output) -> Option<&OutputRenderState> {
        self.outputs
            .iter()
            .find(|o| &o.output == output)
            .map(|o| &o.render_state)
    }

    pub fn frame_parts(
        &mut self,
        output: &Output,
    ) -> Option<(RenderTarget<'_>, &mut OutputRenderState)> {
        let o = self.outputs.iter_mut().find(|o| &o.output == output)?;
        if o.render_state.owner.is_empty() {
            // For the GPU memory report (`render::accounting`).
            o.render_state.owner = o.output.name();
        }
        let drawing = o.surface.as_ref().and_then(|s| {
            s.drawing
                .map(|d| (&s.swapchain.buffer(d).image, s.swapchain.age(d)))
        });
        if let Some((image, age)) = drawing {
            return Some((
                RenderTarget {
                    view: &image.view,
                    texture: Some(&image.texture),
                    format: image.format.wgpu,
                    size: image.dmabuf.size,
                    encoding: OutputEncoding {
                        transfer: Transfer::Srgb,
                        swap_rb: image.format.swap_rb,
                        keep_alpha: false,
                    },
                    age: age.min(u64::from(u32::MAX)) as u32,
                    chained: true,
                },
                &mut o.render_state,
            ));
        }
        // Not between acquire and submit (a test pokes at it): an image of
        // the output's size that is never shown.
        let size = o
            .output
            .current_mode()
            .map(|m| (m.size.w.max(1) as u32, m.size.h.max(1) as u32))
            .unwrap_or((1, 1));
        if o.fallback
            .as_ref()
            .is_none_or(|(t, _)| (t.width(), t.height()) != size)
        {
            let texture = crate::render::accounting::texture(
                &self.device,
                crate::render::accounting::Kind::Output,
                &o.output.name(),
                "offscreen",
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
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: alloc::SCANOUT_USAGE,
                    view_formats: &[],
                },
            );
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            o.fallback = Some((texture, view));
        }
        let (texture, view) = o.fallback.as_ref().unwrap();
        Some((
            RenderTarget {
                view,
                texture: Some(texture),
                format: texture.format(),
                size,
                encoding: OutputEncoding::default(),
                age: 0,
                // Never shown: its damage goes to the next scan-out frame.
                chained: false,
            },
            &mut o.render_state,
        ))
    }

    /// The frame was drawn into the output's drawing slot: fence, commit.
    pub fn frame_submitted(
        &mut self,
        output: &Output,
        mut feedback: OutputPresentationFeedback,
        _time: Time<Monotonic>,
        _refresh: Refresh,
    ) {
        let Some(i) = self.index(output) else {
            feedback.discarded();
            return;
        };
        let Some(slot) = self.outputs[i]
            .surface
            .as_mut()
            .and_then(|s| s.drawing.take())
        else {
            feedback.discarded();
            return;
        };

        // The fence over everything submitted so far. The cursor is the
        // frame's last quad (`crate::cursor`).
        let surface = self.outputs[i].surface.as_ref().unwrap();
        let use_fence = surface.fences.use_fence();
        // The image goes back to KMS in the same submission.
        let slot_state = &surface.swapchain.buffer(slot);
        let release = alloc::ownership_barriers(
            &self.ctx,
            &self.device,
            &[slot_state.image.raw],
            alloc::Ownership::Release,
        );
        slot_state.released.set(true);
        let buffers = [release];
        let (index, fence) = match (&mut self.sync, use_fence) {
            (Some(sync), true) => match sync.submit(&self.gpu, buffers) {
                (index, Ok(fence)) => (index, fence),
                (index, Err(e)) => {
                    tracing::warn!("exporting the frame's sync file: {e:#}; waiting on the CPU");
                    (index, None)
                }
            },
            _ => (self.gpu.submit(buffers), None),
        };
        if fence.is_none() {
            self.wait_gpu(index);
            // Waited for on the CPU: the GPU is done now.
            if let Some(d) = self.outputs[i].drawing.as_mut() {
                d.gpu_done = Some(clock::monotonic_now());
            }
        }
        // Kept until the flip: its signal time is the frame's GPU end.
        self.outputs[i].frame_fence = fence.as_ref().and_then(|f| f.try_clone().ok());
        {
            // When the GPU is done with the frame, for the budget.
            let done = Arc::clone(&self.outputs[i].gpu_done);
            *done.lock().unwrap() = None;
            let _submitting = self.gpu.submission_lock();
            self.gpu.queue.on_submitted_work_done(move || {
                *done.lock().unwrap() = Some(clock::monotonic_now());
            });
        }

        // Before the commit: its page-flip event must not look older than
        // the commit.
        let committing = clock::monotonic_now();
        match self.commit_frame(i, slot, fence) {
            Ok(()) => {
                let o = &mut self.outputs[i];
                let surface = o.surface.as_mut().unwrap();
                surface.swapchain.queue(slot);
                if surface.fences.committed() {
                    tracing::info!(output = o.name, "trying IN_FENCE_FD again");
                }
                o.machine.committed();
                o.presentation.committed();
                o.last_commit_at = committing;
                if let Some(mut old) = o.feedback.replace(feedback) {
                    old.discarded();
                }
                self.arm_flip_watchdog(i);
            }
            Err(e) => {
                self.cursor_frame_failed(i, &e);
                let o = &mut self.outputs[i];
                tracing::error!(output = o.name, "commit failed: {e:#}");
                if let Some(surface) = o.surface.as_mut() {
                    surface.swapchain.commit_failed(slot);
                    // Test again before the next try; maybe another
                    // configuration works.
                    surface.modeset_options = None;
                }
                o.machine.commit_failed();
                o.render_state.reset_damage();
                o.drawing = None;
                o.frame_fence = None;
                feedback.discarded();
                self.commit_failed(i);
            }
        }
    }

    /// After a failed commit (or rebuild) of output `i`: the frame is tried
    /// again after `pump::retry_delay`, for as long as it fails;
    /// once it failed `session::MAX_FAILURES` times in a row, the pipe
    /// is turned off meanwhile, so that no stale picture stays on the
    /// screen.
    fn commit_failed(&mut self, i: usize) {
        let o = &mut self.outputs[i];
        let delay = pump::retry_delay(o.machine.failures, o.clock.interval());
        if o.machine.failures == session::MAX_FAILURES && self.session_active {
            self.blank(i);
        }
        self.wake_after(i, delay);
    }

    /// Wakes output `i` after `delay` (ending a failed commit's wait).
    fn wake_after(&mut self, i: usize, delay: Duration) {
        let o = &mut self.outputs[i];
        if let Some(token) = o.retry_timer.take() {
            self.handle.remove(token);
        }
        let connector = o.id();
        let token = self
            .handle
            .insert_source(Timer::from_duration(delay), move |_, _, state| {
                crate::wakes::woke("drm-retry");
                with_drm(state, |b| {
                    if let Some(i) = b.index_of(connector) {
                        b.outputs[i].retry_timer = None;
                        b.outputs[i].machine.retry_due();
                        b.wake(i);
                    }
                });
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => self.outputs[i].retry_timer = Some(token),
            Err(e) => {
                tracing::error!("cannot insert the retry timer: {e}");
                self.outputs[i].machine.retry_due();
            }
        }
    }

    /// Turns output `i`'s pipe off (its picture can no longer be changed):
    /// the screen is black until a commit works again.
    fn blank(&mut self, i: usize) {
        let Some(pipe) = self.outputs[i].surface.as_ref().map(Surface::pipe) else {
            return;
        };
        let cursor = self.outputs[i].cursor.as_ref().map(|c| c.state.plane);
        let result = build_power_off(&self.kms.props, pipe, cursor)
            .map_err(anyhow::Error::from)
            .and_then(|request| {
                kms::commit(&self.card, &request, AtomicCommitFlags::ALLOW_MODESET)?;
                Ok(request)
            });
        let o = &mut self.outputs[i];
        match result {
            Ok(request) => {
                self.kms.props.apply(&request);
                if let Some(c) = o.cursor.as_mut() {
                    c.state.turned_off();
                }
                o.presentation.blanked = true;
                if let Some(s) = o.surface.as_mut() {
                    s.swapchain.reset_states();
                }
                tracing::warn!(output = o.name, "turned off while its commits fail");
            }
            Err(e) => tracing::error!(output = o.name, "cannot turn it off either: {e:#}"),
        }
    }

    fn wait_gpu(&self, index: wgpu::SubmissionIndex) {
        if let Err(e) = wait_for_gpu(&self.device, Some(index), Duration::from_secs(2)) {
            tracing::warn!("{e:#}");
        }
    }

    /// The pipes of the driven outputs other than `i`: what its modesets
    /// spare.
    fn others(&self, i: usize) -> Vec<Pipe> {
        self.outputs
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .filter_map(|(_, o)| o.surface.as_ref().map(Surface::pipe))
            .collect()
    }

    /// Commits output `i`'s drawn slot: a modeset if one is needed, else a
    /// flip. One request, touching this output's pipe only (and, in a
    /// modeset, what no output drives).
    fn commit_frame(
        &mut self,
        i: usize,
        slot: usize,
        fence: Option<OwnedFd>,
    ) -> anyhow::Result<()> {
        use std::os::fd::AsRawFd;
        let others = self.others(i);
        let vrr = self.vrr_wanted(i);
        let o = &self.outputs[i];
        let name = o.name.clone();
        let surface = o.surface.as_ref().context("no pipe")?;
        let pipe = surface.pipe();
        let size = surface.size();
        let fb = surface.swapchain.buffer(slot).fb_id();
        let blob = surface.mode_blob;
        let refresh = refresh_mhz(&surface.mode);
        let tested = surface.modeset_options;
        let mut frame = PlaneFrame::full(fb, size);
        frame.in_fence = fence.as_ref().map(|f| f.as_raw_fd());

        if o.machine.needs_modeset {
            let mut options = tested.unwrap_or_default();
            if options.vrr.is_some() {
                options.vrr = Some(vrr);
            }
            let adopt = surface.adopt;
            let mode = surface.mode;
            let crtc = surface.crtc;
            let flags = atomic::modeset_flags();
            if adopt {
                // Taking the pipe over as it is: no modeset, no blank.
                let kept = ModesetOptions {
                    keep_mode: true,
                    ..options
                };
                let request = build_modeset(
                    &self.kms.props,
                    &self.kms.objects,
                    pipe,
                    &others,
                    blob,
                    &frame,
                    kept,
                );
                if let Some(s) = self.outputs[i].surface.as_mut() {
                    s.adopt = false;
                }
                let other_cursors = self.other_cursor_planes(i);
                let mut cursor = None;
                match request.map(|mut request| {
                    self.add_gamma(i, &mut request, kept.reset_color);
                    cursor::spare_cursor_planes(
                        &mut request,
                        &self.kms.props,
                        object_id(crtc),
                        &other_cursors,
                    );
                    cursor = self.cursor_into(i, &mut request, pipe, true);
                    request
                }) {
                    Ok(request) => {
                        tracing::info!(
                            output = name,
                            request = request.describe(),
                            "taking the pipe over"
                        );
                        match kms::commit(&self.card, &request, flags) {
                            Ok(()) => {
                                self.kms.props.apply(&request);
                                self.cursor_taken(i, cursor);
                                self.outputs[i].clock.reset(refresh);
                                self.outputs[i].budget.reset();
                                return Ok(());
                            }
                            Err(e) => tracing::warn!(
                                output = name,
                                "taking the pipe over was refused ({e}); a full modeset"
                            ),
                        }
                    }
                    Err(e) => tracing::warn!(output = name, "cannot take the pipe over: {e}"),
                }
            }
            // From here on the CRTC shows limen's mode.
            if let Some(entry) = self.kms.crtc_modes.iter_mut().find(|(c, _)| *c == crtc) {
                entry.1 = Some(mode);
            }
            // The cursor plane: set again (the modeset turns off what no
            // pipe holds), the other outputs' spared.
            let mut cursor_request = atomic::AtomicRequest::default();
            let cursor = self.cursor_into(i, &mut cursor_request, pipe, true);
            let other_cursors = self.other_cursor_planes(i);
            let build = |props: &atomic::PropTable, frame: &PlaneFrame| {
                build_modeset(
                    props,
                    &self.kms.objects,
                    pipe,
                    &others,
                    blob,
                    frame,
                    options,
                )
                .map(|mut request| {
                    self.add_gamma(i, &mut request, options.reset_color);
                    request
                })
            };
            let mut request = build(&self.kms.props, &frame)?;
            cursor::spare_cursor_planes(&mut request, &self.kms.props, pipe.crtc, &other_cursors);
            request.merge(&cursor_request);
            tracing::info!(output = name, request = request.describe(), "modeset");
            match kms::commit(&self.card, &request, flags) {
                Ok(()) => {
                    self.kms.props.apply(&request);
                    self.cursor_taken(i, cursor);
                    self.outputs[i].clock.reset(refresh);
                    self.outputs[i].budget.reset();
                    return Ok(());
                }
                Err(e) if frame.in_fence.is_some() => {
                    tracing::warn!(output = name, "modeset with IN_FENCE_FD failed ({e})");
                }
                Err(e) => return Err(e).context("atomic modeset"),
            }
            // Without the fence: if that is taken, the fence was the
            // trouble, and fences rest a while.
            frame.in_fence = None;
            let mut request = build(&self.kms.props, &frame)?;
            cursor::spare_cursor_planes(&mut request, &self.kms.props, pipe.crtc, &other_cursors);
            request.merge(&cursor_request);
            self.wait_gpu_idle();
            kms::commit(&self.card, &request, flags).context("atomic modeset")?;
            self.fence_refused(i);
            self.kms.props.apply(&request);
            self.cursor_taken(i, cursor);
            self.outputs[i].clock.reset(refresh);
            self.outputs[i].budget.reset();
            return Ok(());
        }

        // VRR between modesets only where the tested modeset controls it.
        let vrr = tested.and_then(|t| t.vrr).map(|_| vrr);
        // A new gamma ramp goes with the flip where the tested modeset
        // takes colour state (`gamma.rs`).
        let colour = tested.is_some_and(|t| t.reset_color);
        let flags = AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::PAGE_FLIP_EVENT;
        let mut request = build_flip(&self.kms.props, pipe, &frame, vrr)?;
        self.add_gamma(i, &mut request, colour);
        let cursor = self.cursor_into(i, &mut request, pipe, false);
        match kms::commit(&self.card, &request, flags) {
            Ok(()) => {
                self.kms.props.apply(&request);
                self.cursor_taken(i, cursor);
                Ok(())
            }
            Err(e) if frame.in_fence.is_some() => {
                tracing::warn!(output = name, "flip with IN_FENCE_FD failed ({e})");
                frame.in_fence = None;
                self.wait_gpu_idle();
                let mut request = build_flip(&self.kms.props, pipe, &frame, vrr)?;
                self.add_gamma(i, &mut request, colour);
                let cursor = self.cursor_into(i, &mut request, pipe, false);
                kms::commit(&self.card, &request, flags).context("atomic page flip")?;
                // Taken without the fence: fences rest a while (were it
                // refused with and without it, the fence was not the
                // trouble, around a VT switch for one).
                self.fence_refused(i);
                self.kms.props.apply(&request);
                self.cursor_taken(i, cursor);
                Ok(())
            }
            Err(e) => Err(e).context("atomic page flip"),
        }
    }

    fn wait_gpu_idle(&self) {
        if let Err(e) = wait_for_gpu(&self.device, None, Duration::from_secs(2)) {
            tracing::warn!("{e:#}");
        }
    }

    /// A commit refused with a fence was taken without one.
    fn fence_refused(&mut self, i: usize) {
        let o = &mut self.outputs[i];
        if let Some(s) = o.surface.as_mut() {
            let commits = s.fences.refused();
            tracing::warn!(
                output = o.name,
                commits,
                "the commit was taken without IN_FENCE_FD; fences rest for that many commits"
            );
        }
    }

    /// Makes an output for a connected connector, not driven yet (no CRTC,
    /// no global). Outputs stay in the device's connector order.
    fn add_output(&mut self, id: ObjectId) {
        let Some(info) = self.kms.connector(id).cloned() else {
            return;
        };
        let output = Output::new(
            info.name.clone(),
            PhysicalProperties {
                size: info
                    .size_mm
                    .map(|(w, h)| (w as i32, h as i32))
                    .unwrap_or((0, 0))
                    .into(),
                subpixel: Subpixel::Unknown,
                make: info
                    .identity
                    .as_ref()
                    .and_then(|i| i.make.clone())
                    .unwrap_or_else(|| "Unknown".to_string()),
                model: info
                    .identity
                    .as_ref()
                    .and_then(|i| i.model.clone())
                    .unwrap_or_else(|| info.name.clone()),
            },
        );
        // The compositor sets scale, transform and position.
        output.change_current_state(
            None,
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        let infos: Vec<ModeInfo> = info.modes.iter().map(ModeInfo::from_drm).collect();
        if let Some(preferred) = choose_mode(&infos, None) {
            output.set_preferred(output_mode(&info.modes[preferred]));
        }
        tracing::info!(
            output = info.name,
            identity = ?info.identity,
            "monitor connected"
        );
        // Its `[[output]]` entry from the start: the first modeset is
        // already the configured mode.
        let identity = info.identity.clone().unwrap_or_default();
        let config = crate::output::management::config_for(
            &self.options.outputs,
            &info.name,
            &[
                identity.make.clone(),
                identity.model.clone(),
                identity.serial.clone(),
            ],
        );
        let mode_request = mode::start_request(self.options.mode, config);
        let vrr = self.options.vrr || config.is_some_and(|c| c.vrr == victi_config::Vrr::On);
        self.outputs.push(DrmOutput {
            connector: info.handle,
            name: info.name.clone(),
            output,
            global: None,
            identity,
            surface: None,
            waiting: None,
            waiting_for_memory: false,
            enabled: true,
            mode_request,
            vrr,
            machine: OutputMachine::new(self.session_active, true),
            clock: FrameClock::new(60_000),
            budget: clock::RenderBudget::default(),
            frame_timer: None,
            paced: None,
            drawing: None,
            gpu_done: Arc::new(std::sync::Mutex::new(None)),
            frame_fence: None,
            last_commit_at: Duration::ZERO,
            retry_timer: None,
            direct: Vec::new(),
            cursor: None,
            cursor_missing: None,
            render_state: OutputRenderState::default(),
            fallback: None,
            feedback: None,
            idle_scheduled: false,
            presentation: pump::Presentation::default(),
            serial: 0,
            flip_watchdog: None,
        });
        let order: Vec<ObjectId> = self
            .kms
            .connectors
            .iter()
            .map(|c| object_id(c.handle))
            .collect();
        self.outputs.sort_by_key(|o| {
            order
                .iter()
                .position(|&c| c == o.id())
                .unwrap_or(usize::MAX)
        });
        self.outputs_dirty = true;
    }

    /// Output `i` is unplugged: its pipe goes off, its output goes.
    fn remove_output(&mut self, i: usize) {
        tracing::info!(output = self.outputs[i].name, "monitor disconnected");
        self.undrive(i);
        if let Some(c) = self.outputs[i].cursor.take() {
            self.free_cursor(c);
        }
        self.outputs.remove(i);
        self.outputs_dirty = true;
    }

    /// Gives CRTCs to the enabled outputs that have none (`assign.rs`);
    /// driven ones keep theirs. Returns whether an output got one.
    fn assign(&mut self) -> bool {
        let candidates: Vec<(usize, assign::CrtcCandidate)> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|(_, o)| o.enabled)
            .filter_map(|(i, o)| {
                let info = self.kms.connector(o.id())?;
                Some((i, info.crtc_candidate(o.surface.as_ref().map(|s| s.crtc))))
            })
            .collect();
        let assignment = assign_crtcs(
            &candidates
                .iter()
                .map(|(_, c)| c.clone())
                .collect::<Vec<_>>(),
        );
        let mut driven = false;
        for (i, candidate) in candidates {
            let crtc = assignment.crtc(candidate.connector);
            let current = self.outputs[i].surface.as_ref().map(|s| object_id(s.crtc));
            if current.is_some() && current == crtc {
                continue;
            }
            if current.is_some() {
                // Never the case in a consistent state (its CRTC is no
                // longer possible for it); set up anew.
                self.undrive(i);
            }
            let Some(crtc) = crtc.and_then(|c| self.kms.crtc(c)) else {
                if self.outputs[i].waiting.is_none() {
                    tracing::warn!(
                        output = self.outputs[i].name,
                        "no free CRTC can drive this connector (more monitors than CRTCs, or \
                         the free ones cannot reach it); it stays off until one is free"
                    );
                }
                self.outputs[i].waiting = Some("no free CRTC".to_string());
                self.outputs[i].waiting_for_memory = false;
                continue;
            };
            match self.drive(i, crtc) {
                Ok(()) => {
                    self.outputs[i].waiting = None;
                    self.outputs[i].waiting_for_memory = false;
                    driven = true;
                }
                Err(e) => {
                    tracing::error!(output = self.outputs[i].name, "cannot drive it: {e:#}");
                    self.left_waiting(i, &e);
                }
            }
        }
        if driven {
            self.outputs_dirty = true;
        }
        driven
    }

    /// Gives output `i` a pipe on `crtc`: primary plane, mode, format,
    /// buffers; if the session is active, tests the configuration with
    /// `TEST_ONLY` commits. The next frame is a modeset.
    fn drive(&mut self, i: usize, crtc: crtc::Handle) -> anyhow::Result<()> {
        // The new pipe first: if it cannot be made, the old one stays
        // (freeing it first left an output with a global and a
        // place in the layout but no pipe).
        let surface = self.build_surface(i, crtc)?;
        if let Some(old) = self.outputs[i].surface.take() {
            self.free_surface(old);
        }
        let o = &mut self.outputs[i];
        tracing::info!(
            output = o.name,
            crtc = object_id(surface.crtc),
            plane = object_id(surface.plane),
            mode = ?surface.mode,
            format = %surface.format.fourcc,
            allocator = ?surface.allocator,
            modifier = %modifier_name(surface.swapchain.buffer(0).image.dmabuf.modifier),
            fences = surface.fences.use_fence(),
            tested = surface.modeset_options.is_some(),
            "output configured"
        );
        o.clock.reset(refresh_mhz(&surface.mode));
        o.budget.reset();
        let mode = output_mode(&surface.mode);
        if o.output.current_mode() != Some(mode) {
            o.output.change_current_state(Some(mode), None, None, None);
        }
        o.surface = Some(surface);
        o.render_state.reset_damage();
        o.machine.session_active = self.session_active;
        o.machine.set_connected(true);
        Ok(())
    }

    /// Takes output `i`'s pipe away: turned off (if limen is master), its
    /// buffers freed, its global removed. The output itself stays.
    fn undrive(&mut self, i: usize) {
        self.disarm_flip_watchdog(i);
        let o = &mut self.outputs[i];
        if let Some(mut f) = o.feedback.take() {
            f.discarded();
        }
        if let Some(global) = o.global.take() {
            crate::protocol::output::retire_global(&self.display, &self.handle, global);
        }
        let flip_pending = o.machine.flip_pending;
        o.machine.set_connected(false);
        o.idle_scheduled = false;
        if let Some(surface) = o.surface.take() {
            self.disable_pipe(&surface);
            self.release_direct(i);
            if flip_pending && self.session_active {
                // The blocking commit waited for that flip: its event is
                // queued now. Taken here, it cannot be mistaken for the
                // flip of an output this CRTC drives next.
                self.drain_flips_of(surface.crtc);
            }
            self.free_surface(surface);
        }
    }

    /// Reads the queued DRM events: page flips of other CRTCs are handled,
    /// those of `crtc` dropped.
    fn drain_flips_of(&mut self, crtc: crtc::Handle) {
        let flips: Vec<(crtc::Handle, u32, Duration)> = match self.card.receive_events() {
            Ok(events) => events
                .filter_map(|e| match e {
                    control::Event::PageFlip(f) => Some((f.crtc, f.frame, f.duration)),
                    _ => None,
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        for (c, frame, time) in flips {
            if c == crtc {
                tracing::debug!(crtc = object_id(c), "flip event of a pipe turned off");
            } else {
                self.flipped(c, frame, time);
            }
        }
    }

    fn format_choices(&self, plane: &kms::PlaneInfo, size: (u32, u32)) -> Vec<FormatChoice> {
        let vulkan = |f: &ScanoutFormat| self.ctx.exportable_modifiers(f, size);
        let mut choices = Vec::new();
        for preference in [self.options.format, FormatPreference::Eight] {
            if let Some(c) = choose_format(&plane.formats, preference, vulkan)
                && !choices.contains(&c)
            {
                choices.push(c);
            }
        }
        choices
    }

    fn build_surface(&mut self, i: usize, crtc: crtc::Handle) -> anyhow::Result<Surface> {
        let connector = self.outputs[i].id();
        let info = self
            .kms
            .connector(connector)
            .context("no such connector")?
            .clone();
        let taken: Vec<plane::Handle> = self
            .outputs
            .iter()
            .enumerate()
            .filter(|&(j, _)| j != i)
            .filter_map(|(_, o)| o.surface.as_ref().map(|s| s.plane))
            .collect();
        let plane = self
            .kms
            .primary_plane(crtc, &taken)
            .with_context(|| format!("CRTC {} has no free primary plane", object_id(crtc)))?
            .clone();
        let modes: Vec<ModeInfo> = info.modes.iter().map(ModeInfo::from_drm).collect();
        let request = self.outputs[i].mode_request;
        let chosen = choose_mode(&modes, request).context("no mode")?;
        tracing::info!(
            output = info.name,
            mode = mode::describe_choice(&modes, request, chosen),
            "mode chosen"
        );
        let mode = info.modes[chosen];
        let size = (u32::from(mode.size().0), u32::from(mode.size().1));
        let mode_blob = kms::mode_blob(&self.card, &mode).context("creating the mode blob")?;
        // The monitor may show this mode already (the login screen's
        // limen left it): taken over without a modeset.
        let current = self
            .kms
            .crtc_modes
            .iter()
            .find(|(c, _)| *c == crtc)
            .and_then(|(_, m)| m.as_ref().map(handover::Timings::of));
        let adopt = handover::adoptable(
            &self.kms.props,
            Pipe {
                connector: object_id(info.handle),
                crtc: object_id(crtc),
                plane: object_id(plane.handle),
            },
            current,
            handover::Timings::of(&mode),
        );
        if adopt {
            tracing::info!(
                output = info.name,
                "the monitor shows this mode already: taking the pipe over without a modeset"
            );
        }

        let allocators = match self.options.allocator {
            Some(a) => vec![a],
            None => vec![Allocator::Vulkan, Allocator::Gbm],
        };
        let choices = self.format_choices(&plane, size);
        if choices.is_empty() {
            kms::destroy_blob(&self.card, mode_blob);
            anyhow::bail!(
                "the primary plane of {} has no format limen can render",
                info.name
            );
        }
        let fences_possible =
            self.sync.is_some() && self.kms.props.has(object_id(plane.handle), "IN_FENCE_FD");
        let vrr = self.vrr_wanted(i);
        let others = self.others(i);

        let mut first_untested: Option<Surface> = None;
        let mut errors = Vec::new();
        // The first refusal for memory, kept as it came: the output is
        // then tried again by itself (`left_waiting`).
        let mut memory_error = None;
        for choice in &choices {
            for &allocator in &allocators {
                let swapchain = match oom::with_memory_freed(
                    self,
                    |b| b.allocate(&info.name, allocator, choice, size),
                    Self::free_for_scanout,
                ) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!(
                            output = info.name,
                            format = %choice.format.fourcc,
                            ?allocator,
                            "cannot make scan-out buffers: {e:#}"
                        );
                        errors.push(format!("{} {allocator:?}: {e:#}", choice.format.fourcc));
                        if memory_error.is_none() && oom::is_out_of_memory(&e) {
                            memory_error = Some(e);
                        }
                        continue;
                    }
                };
                let mut surface = Surface {
                    connector: info.handle,
                    crtc,
                    plane: plane.handle,
                    mode,
                    mode_blob,
                    format: choice.format,
                    allocator,
                    swapchain,
                    drawing: None,
                    fences: pump::Fences::new(fences_possible),
                    modeset_options: None,
                    adopt,
                };
                if !self.session_active {
                    // Cannot test without master; the first that allocates.
                    if let Some(s) = first_untested.take() {
                        self.free_buffers(s.swapchain);
                    }
                    return Ok(surface);
                }
                if let Some(options) = self.test_modeset(&surface, vrr, &others) {
                    surface.modeset_options = Some(options);
                    if let Some(s) = first_untested.take() {
                        self.free_buffers(s.swapchain);
                    }
                    return Ok(surface);
                }
                errors.push(format!(
                    "{} {allocator:?}: every TEST_ONLY modeset was refused",
                    choice.format.fourcc
                ));
                match &first_untested {
                    None => first_untested = Some(surface),
                    Some(_) => self.free_buffers(surface.swapchain),
                }
            }
        }
        match first_untested {
            Some(surface) => {
                tracing::error!(
                    output = info.name,
                    "the driver refused every tested configuration ({}); trying the first anyway",
                    errors.join("; ")
                );
                Ok(surface)
            }
            None => {
                kms::destroy_blob(&self.card, mode_blob);
                Err(oom::no_buffers(&errors, memory_error))
            }
        }
    }

    fn allocate(
        &self,
        output: &str,
        allocator: Allocator,
        choice: &FormatChoice,
        size: (u32, u32),
    ) -> anyhow::Result<Swapchain<Slot>> {
        let mut slots = Vec::new();
        for _ in 0..BUFFERS {
            let image = match allocator {
                Allocator::Vulkan => {
                    alloc::allocate_vulkan(&self.ctx, size, &choice.format, &choice.modifiers)
                }
                Allocator::Gbm => self.gbm.as_ref().context("no GBM device").and_then(|gbm| {
                    let mods = if choice.plane_modifiers.is_empty() {
                        &choice.modifiers
                    } else {
                        &choice.plane_modifiers
                    };
                    alloc::allocate_gbm(gbm, &self.device, size, &choice.format, mods)
                }),
            };
            let image = match image {
                Ok(image) => image,
                Err(e) => {
                    // The buffers made before it go with their framebuffers
                    // (the kernel would keep their memory otherwise).
                    self.free_buffers(Swapchain::new(slots));
                    return Err(e);
                }
            };
            let fb = match kms::add_framebuffer(&self.card, &image) {
                Ok(fb) => fb,
                Err(e) => {
                    self.free_buffers(Swapchain::new(slots));
                    return Err(e).context(format!(
                        "ADDFB2 of a {} buffer with modifier {}",
                        image.dmabuf.fourcc,
                        modifier_name(image.dmabuf.modifier)
                    ));
                }
            };
            let accounting = self.gpu.external.add(crate::render::accounting::External {
                kind: crate::render::accounting::Kind::Scanout,
                owner: output.to_string(),
                what: format!("scan-out image ({allocator:?})"),
                format: format!(
                    "{} {}",
                    image.dmabuf.fourcc,
                    modifier_name(image.dmabuf.modifier)
                ),
                size,
                bytes: image.allocation_bytes,
                ours: true,
            });
            slots.push(Slot {
                _accounting: accounting,
                image,
                fb: Some(fb),
                released: std::cell::Cell::new(false),
            });
        }
        Ok(Swapchain::new(slots))
    }

    /// The `TEST_ONLY` ladder: the full modeset first, then without
    /// resetting colour state, then touching only the pipe. The other
    /// outputs' pipes are spared throughout (`others`).
    fn test_modeset(
        &self,
        surface: &Surface,
        vrr: bool,
        others: &[Pipe],
    ) -> Option<ModesetOptions> {
        let ladder = [
            ModesetOptions {
                vrr: Some(vrr),
                ..ModesetOptions::default()
            },
            ModesetOptions {
                reset_color: false,
                disable_others: true,
                vrr: None,
                keep_mode: false,
            },
            ModesetOptions {
                reset_color: false,
                disable_others: false,
                vrr: None,
                keep_mode: false,
            },
        ];
        let frame = PlaneFrame::full(surface.swapchain.buffer(0).fb_id(), surface.size());
        for options in ladder {
            let request = match build_modeset(
                &self.kms.props,
                &self.kms.objects,
                surface.pipe(),
                others,
                surface.mode_blob,
                &frame,
                options,
            ) {
                Ok(mut r) => {
                    // The output's gamma ramp is part of the colour state.
                    let connector = object_id(surface.connector);
                    self.add_gamma_for(connector, &mut r, options.reset_color);
                    r
                }
                Err(e) => {
                    tracing::warn!(?options, "cannot build the modeset: {e}");
                    continue;
                }
            };
            let flags = AtomicCommitFlags::TEST_ONLY | AtomicCommitFlags::ALLOW_MODESET;
            match kms::commit(&self.card, &request, flags) {
                Ok(()) => {
                    tracing::info!(
                        crtc = object_id(surface.crtc),
                        ?options,
                        format = %surface.format.fourcc,
                        allocator = ?surface.allocator,
                        "TEST_ONLY modeset accepted"
                    );
                    return Some(options);
                }
                Err(e) => tracing::warn!(
                    crtc = object_id(surface.crtc),
                    ?options,
                    format = %surface.format.fourcc,
                    allocator = ?surface.allocator,
                    request = request.describe(),
                    "TEST_ONLY modeset refused: {e}"
                ),
            }
        }
        None
    }

    /// The card had no memory for scan-out buffers: lets go of what the
    /// renderer makes again by itself (every output's glass images; the
    /// next frames paint in full), and has the device destroy what was
    /// dropped (wgpu frees it at a poll once the GPU is done with it).
    fn free_for_scanout(&mut self) {
        for o in &mut self.outputs {
            o.render_state.forget();
        }
        self.gpu.poll();
    }

    /// Output `i` could not be driven (`error`): it waits, and if memory
    /// was what it lacked, it is tried again later by itself, with
    /// back-off (`oom::MemoryRetry`), instead of only at the next rescan.
    fn left_waiting(&mut self, i: usize, error: &anyhow::Error) {
        self.outputs[i].waiting = Some(format!("{error:#}"));
        self.outputs[i].waiting_for_memory = oom::is_out_of_memory(error);
        if self.outputs[i].waiting_for_memory {
            self.schedule_memory_retry();
        }
    }

    /// Arms the timer that tries the outputs waiting for memory again (if
    /// it is not armed already).
    fn schedule_memory_retry(&mut self) {
        if self.memory_timer.is_some() {
            return;
        }
        let wait = self.memory_retry.next_wait();
        tracing::warn!(
            "an output has no scan-out buffers for lack of memory: tried again in {wait:?}"
        );
        let token = self
            .handle
            .insert_source(Timer::from_duration(wait), |_, _, state| {
                crate::wakes::woke("drm-memory-retry");
                let driven = with_drm(state, |b| {
                    b.memory_timer = None;
                    b.retry_for_memory()
                });
                if driven == Some(true) {
                    apply_output_change(state);
                }
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => self.memory_timer = Some(token),
            Err(e) => tracing::warn!("cannot insert the scan-out memory retry timer: {e}"),
        }
    }

    /// The retry timer fired: the outputs waiting for memory are given a
    /// pipe again if they can be. Returns whether one was driven.
    fn retry_for_memory(&mut self) -> bool {
        let waiting = |b: &Self| {
            b.outputs
                .iter()
                .any(|o| o.enabled && o.surface.is_none() && o.waiting_for_memory)
        };
        if !waiting(self) {
            self.memory_retry.reset();
            return false;
        }
        let driven = self.assign();
        if waiting(self) {
            self.schedule_memory_retry();
        } else {
            tracing::info!(
                tries = self.memory_retry.tries(),
                "the outputs that waited for memory have scan-out buffers again"
            );
            self.memory_retry.reset();
        }
        driven
    }

    fn free_buffers(&self, swapchain: Swapchain<Slot>) {
        for slot in swapchain.into_buffers() {
            if let Some(fb) = slot.fb {
                kms::remove_framebuffer(&self.card, fb);
            }
        }
    }

    fn free_surface(&self, surface: Surface) {
        kms::destroy_blob(&self.card, surface.mode_blob);
        self.free_buffers(surface.swapchain);
    }

    /// Turns a pipe off (its connector went away, or its output was
    /// disabled). Without master nothing can be committed: the next
    /// modeset of another output turns it off (it is no longer spared).
    fn disable_pipe(&mut self, surface: &Surface) {
        if !self.session_active {
            return;
        }
        let crtc = object_id(surface.crtc);
        let cursor = self
            .outputs
            .iter()
            .find_map(|o| o.cursor.as_ref().filter(|c| c.state.crtc == crtc))
            .map(|c| c.state.plane);
        match build_disable(&self.kms.props, surface.pipe(), cursor) {
            Ok(request) => {
                match kms::commit(&self.card, &request, AtomicCommitFlags::ALLOW_MODESET) {
                    Ok(()) => {
                        self.kms.props.apply(&request);
                        for o in &mut self.outputs {
                            if let Some(c) = o.cursor.as_mut().filter(|c| c.state.crtc == crtc) {
                                c.state.turned_off();
                            }
                        }
                    }
                    Err(e) => tracing::warn!("turning the pipe off: {e}"),
                }
            }
            Err(e) => tracing::warn!("turning the pipe off: {e}"),
        }
    }

    /// Reads back the frame `output` shows last (or is about to), cursor
    /// included.
    pub fn read_last_frame(
        &self,
        output: &Output,
    ) -> anyhow::Result<crate::render::capture::RgbaImage> {
        use swapchain::SlotState;
        let o = self
            .get(output)
            .with_context(|| format!("no DRM output {}", output.name()))?;
        let surface = o
            .surface
            .as_ref()
            .with_context(|| format!("{} is not driven", o.name))?;
        let slot = surface
            .swapchain
            .find(SlotState::Queued)
            .or_else(|| surface.swapchain.find(SlotState::OnScreen))
            .context("no frame shown yet")?;
        let buffer = surface.swapchain.buffer(slot);
        if buffer.released.replace(false) {
            // It was handed to KMS after its frame (`VK_QUEUE_FAMILY_FOREIGN`,
            // `GENERAL`): taken back first, as before a frame draws into it,
            // so that the copy's layouts are the image's. It
            // stays ours; the frame that next draws into it hands it over
            // again.
            let acquire = alloc::ownership_barriers(
                &self.ctx,
                &self.device,
                &[buffer.image.raw],
                alloc::Ownership::Acquire,
            );
            self.gpu.submit([acquire]);
        }
        let image = &buffer.image;
        readback::read_texture(&self.gpu, &image.texture, image.format.swap_rb)
    }

    /// DPMS: turns `output` off or back on (`crate::output::power` decides
    /// when: idle through `zwlr_output_power_management_v1`, input wakes).
    /// Off: one commit turns the CRTC and its planes off once no flip is in
    /// flight; on: a modeset with the next frame, drawn in full.
    pub fn set_power(&mut self, output: &Output, on: bool) {
        let Some(i) = self.index(output) else {
            return;
        };
        let o = &mut self.outputs[i];
        o.machine.set_power(on);
        if on {
            o.render_state.reset_damage();
        }
        self.wake(i);
    }

    fn power_off(&mut self, i: usize) {
        let cursor = self.outputs[i].cursor.as_ref().map(|c| c.state.plane);
        if let Some(pipe) = self.outputs[i].surface.as_ref().map(Surface::pipe) {
            match build_power_off(&self.kms.props, pipe, cursor) {
                Ok(request) => {
                    match kms::commit(&self.card, &request, AtomicCommitFlags::ALLOW_MODESET) {
                        Ok(()) => {
                            self.kms.props.apply(&request);
                            self.cursor_turned_off(i);
                            // Dark now: covered for the session lock; the
                            // next commit (the power-on modeset) is a frame
                            // drawn anew.
                            self.outputs[i].presentation.blanked = true;
                            tracing::info!(output = self.outputs[i].name, "powered off");
                        }
                        Err(e) => tracing::warn!(output = self.outputs[i].name, "power off: {e}"),
                    }
                }
                Err(e) => tracing::warn!(output = self.outputs[i].name, "power off: {e}"),
            }
        }
        self.release_direct(i);
        let o = &mut self.outputs[i];
        if let Some(s) = o.surface.as_mut() {
            s.swapchain.reset_states();
        }
        // Dark: none of its images is needed until it wakes, whose frame
        // is drawn in full (`OutputRenderState::release`). The scan-out
        // images stay: the wake's modeset shows one at once.
        o.render_state.release();
        o.machine.powered_off();
    }

    /// The client buffers output `i` scanned out directly go back to their
    /// clients, and their framebuffers go (the pipe was turned off): kept
    /// until a later flip before, which never comes for a pipe turned off,
    /// and leaked with the output on an unplug.
    fn release_direct(&mut self, i: usize) {
        for (_, fb, _buffer) in std::mem::take(&mut self.outputs[i].direct) {
            kms::remove_framebuffer(&self.card, fb);
        }
    }

    /// After each commit of output `i`: if its page-flip event never comes
    /// (a driver that does not send it for some commits), the output would
    /// wait forever.
    fn arm_flip_watchdog(&mut self, i: usize) {
        let o = &mut self.outputs[i];
        o.serial += 1;
        let commit = o.serial;
        let connector = o.id();
        if let Some(token) = o.flip_watchdog.take() {
            self.handle.remove(token);
        }
        let token = self.handle.insert_source(
            Timer::from_duration(FLIP_TIMEOUT),
            move |_, _, state| {
                crate::wakes::woke("drm-flip-timeout");
                with_drm(state, |b| {
                    let Some(i) = b.index_of(connector) else {
                        return;
                    };
                    let o = &mut b.outputs[i];
                    o.flip_watchdog = None;
                    if o.machine.flip_pending && o.serial == commit {
                        tracing::warn!(
                            output = o.name,
                            "no page-flip event {FLIP_TIMEOUT:?} after a commit; going on without it"
                        );
                        o.machine.flip_done();
                        // Taken for shown to go on, but not proof (the lock
                        // does not count it), and what was on the screen
                        // may still be: held, not freed.
                        o.presentation.flip_timed_out();
                        o.drawing = None;
                        o.frame_fence = None;
                        if let Some(s) = o.surface.as_mut() {
                            s.swapchain.flip_timed_out();
                        }
                        if let Some(mut f) = o.feedback.take() {
                            f.discarded();
                        }
                        b.wake(i);
                    }
                });
                TimeoutAction::Drop
            },
        );
        self.outputs[i].flip_watchdog = token.ok();
    }

    fn disarm_flip_watchdog(&mut self, i: usize) {
        if let Some(token) = self.outputs[i].flip_watchdog.take() {
            self.handle.remove(token);
        }
    }

    /// A page-flip event of `crtc`: the output it drives shows its frame.
    fn flipped(&mut self, crtc: crtc::Handle, frame: u32, stamp: Duration) {
        let now = clock::monotonic_now();
        // `LIMEN_DRM_ZERO_STAMPS=1`: every stamp zero, as NVIDIA's
        // proprietary driver gives with realtime stamps (niri found it), to
        // try the fallback on a display.
        let stamp = if zero_stamps() { Duration::ZERO } else { stamp };
        let Some(i) = self
            .outputs
            .iter()
            .position(|o| o.surface.as_ref().is_some_and(|s| s.crtc == crtc))
        else {
            tracing::debug!(crtc = object_id(crtc), "flip event of no output");
            return;
        };
        let o = &mut self.outputs[i];
        // A stamp that cannot be right (zero, another clock, after now,
        // backwards; or the driver says they are not `CLOCK_MONOTONIC`):
        // the time the event is read stands in (`clock::check_stamp`).
        let previous = o.clock.last_presented().map(|(t, _)| t);
        let mut stamp = clock::check_stamp(stamp, now, previous, self.monotonic_timestamps);
        if !stamp.trusted() && o.clock.estimated == 0 && self.monotonic_timestamps {
            tracing::warn!(
                output = o.name,
                "a page-flip event's timestamp cannot be right; the time it was read stands in \
                 (said once)"
            );
        }
        let time = stamp.time();
        if o.machine.flip_pending && time < o.last_commit_at {
            // The vblank came before the pending commit was made: the late
            // event of an earlier one, which the watchdog stopped waiting
            // for. What that showed is on screen now; the
            // pending commit still waits for its own event.
            tracing::debug!(crtc = object_id(crtc), "flip event of an earlier commit");
            if let Some(s) = o.surface.as_mut() {
                s.swapchain.earlier_flip();
            }
            return;
        }
        if !o.machine.flip_done() {
            tracing::debug!(crtc = object_id(crtc), "flip event ignored");
            return;
        }
        if let Some(s) = o.surface.as_mut() {
            s.swapchain.flipped();
        }
        o.presentation.flip_event();
        if let Some(token) = o.flip_watchdog.take() {
            self.handle.remove(token);
        }
        // Client buffers no longer on the screen go back to their clients.
        let on_screen = o.presentation.flipped;
        let (gone, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut o.direct)
            .into_iter()
            .partition(|(commit, _, _)| *commit < on_screen);
        o.direct = kept;
        for (_, fb, _buffer) in gone {
            kms::remove_framebuffer(&self.card, fb);
        }
        let o = &mut self.outputs[i];
        let vrr = o
            .surface
            .as_ref()
            .is_some_and(|s| self.kms.props.value(object_id(s.crtc), "VRR_ENABLED") == Some(1));
        o.clock.set_vrr(vrr);
        // Less than half a refresh after the previous flip: a driver that
        // delivers vblanks early. Its stamp is not believed, and the next
        // frame waits until a refresh after the previous one.
        let early = pump::early_flip_wait(previous, time, o.clock.interval());
        if early.is_some() {
            if o.presentation.early_flips == 0 {
                tracing::warn!(
                    output = o.name,
                    "a page-flip event came less than half a refresh after the previous one; \
                     the next frame waits (said once)"
                );
            }
            o.presentation.early_flips += 1;
            stamp = clock::Stamp::Estimated(time);
        }
        let presented = o.clock.presented_at(stamp, frame);
        if presented.vblanks > 1 {
            tracing::trace!(
                output = o.name,
                vblanks = presented.vblanks,
                "frame missed vblanks"
            );
        }
        // How long the frame took: from the start of drawing until the GPU
        // was done (the sync file's signal time; the end of the CPU wait;
        // what the queue reported), never until the flip; and
        // whether it made the vblank it was drawn for.
        let fence = o.frame_fence.take();
        let reported = o.gpu_done.lock().unwrap().take();
        if let Some(mut drawing) = o.drawing.take() {
            let started = drawing.started;
            drawing.gpu_done = drawing
                .gpu_done
                .or_else(|| {
                    fence
                        .as_ref()
                        .and_then(|f| sync::signal_time(std::os::fd::AsFd::as_fd(f)))
                        // An already signalled stub fence's stamp is older.
                        .filter(|t| *t >= started)
                })
                .or(reported);
            pump::account_flip(&mut o.budget, o.clock.interval(), drawing, time);
        }
        if let Some(mut feedback) = o.feedback.take() {
            use wp_presentation_feedback::Kind;
            // The time is the hardware's only when its stamp was believed.
            let kind = if stamp.trusted() {
                Kind::Vsync | Kind::HwClock | Kind::HwCompletion
            } else {
                Kind::Vsync | Kind::HwCompletion
            };
            feedback.presented::<_, Monotonic>(
                time,
                if vrr {
                    Refresh::Variable(o.clock.nominal_interval())
                } else {
                    Refresh::fixed(o.clock.interval())
                },
                presented.sequence,
                kind,
            );
        }
        // A cursor that moved while the flip was pending goes now, unless
        // the next frame carries it; after an early flip it waits as the
        // next frame does.
        let deferred = {
            let o = &self.outputs[i];
            o.cursor.as_ref().is_some_and(|c| c.state.deferred) && !o.machine.frame_wanted
        };
        match early {
            Some(wait) => {
                self.pace(i, wait);
                if deferred {
                    self.cursor_commit_after(i, wait);
                }
            }
            None => {
                self.wake(i);
                if deferred {
                    self.cursor_commit(i);
                }
            }
        }
    }

    /// Output `connector` is due a frame: powers off if that is due, tests
    /// the configuration if it must, acquires a buffer. Returns the output
    /// to render, if a frame is to be drawn now.
    fn begin_frame(&mut self, connector: ObjectId) -> Option<Output> {
        let i = self.index_of(connector)?;
        if self.outputs[i].surface.is_none() || !self.outputs[i].enabled {
            return None;
        }
        if self.outputs[i].machine.should_power_off() {
            self.power_off(i);
        }
        if !self.outputs[i].machine.should_render() || self.outputs[i].paced.is_some() {
            return None;
        }
        let o = &self.outputs[i];
        if o.machine.needs_modeset
            && o.machine.session_active
            && let Some(s) = &o.surface
            && s.modeset_options.is_none()
        {
            // Not tested yet (made while switched away, or after a resume
            // or a failed commit): test the buffers there are; if the
            // driver refuses them now, pick another configuration.
            let crtc = s.crtc;
            match self.test_modeset(s, self.vrr_wanted(i), &self.others(i)) {
                Some(options) => {
                    self.outputs[i].surface.as_mut().unwrap().modeset_options = Some(options)
                }
                None => {
                    if let Err(e) = self.drive(i, crtc) {
                        tracing::error!(
                            output = self.outputs[i].name,
                            "cannot drive the output: {e:#}"
                        );
                        self.outputs[i].machine.commit_failed();
                        self.commit_failed(i);
                        return None;
                    }
                }
            }
        }
        let o = &mut self.outputs[i];
        let surface = o.surface.as_mut()?;
        let Some(slot) = surface.swapchain.acquire() else {
            // Every image is shown, queued or held: look again in a
            // refresh (nothing else may wake this output).
            let interval = o.clock.interval();
            self.wake_after(i, interval);
            return None;
        };
        let buffer = surface.swapchain.buffer(slot);
        if buffer.released.replace(false) {
            // Back from KMS before wgpu draws into it.
            let acquire = alloc::ownership_barriers(
                &self.ctx,
                &self.device,
                &[buffer.image.raw],
                alloc::Ownership::Acquire,
            );
            self.gpu.submit([acquire]);
        }
        surface.drawing = Some(slot);
        o.machine.begin_frame();
        let now = clock::monotonic_now();
        o.drawing = Some(pump::Drawing {
            started: now,
            aimed: o.clock.aim(now),
            gpu_done: None,
        });
        Some(o.output.clone())
    }

    /// After the compositor rendered (or found nothing changed): an
    /// unsubmitted buffer goes back.
    fn end_frame(&mut self, connector: ObjectId) {
        if let Some(i) = self.index_of(connector)
            && let Some(surface) = self.outputs[i].surface.as_mut()
            && let Some(slot) = surface.drawing.take()
        {
            surface.swapchain.release(slot);
            // Nothing drawn: no render time to measure (a cursor-only
            // commit's flip is not this frame's).
            self.outputs[i].drawing = None;
        }
    }
}

/// Draws and commits a frame of the output on `connector` if one is due.
fn frame(state: &mut Limen, connector: ObjectId) {
    let output = with_drm(state, |b| b.begin_frame(connector)).flatten();
    if let Some(output) = output {
        state.output_due(&output);
        with_drm(state, |b| b.end_frame(connector));
    }
    apply_output_change(state);
}

/// Outputs came, went or changed mode: the compositor's layout follows.
fn apply_output_change(state: &mut Limen) {
    let changed = with_drm(state, |b| std::mem::replace(&mut b.outputs_dirty, false));
    if changed != Some(true) {
        return;
    }
    state.outputs_changed();
    let area = state.scene.layout_bounds();
    with_drm(state, |b| {
        b.pointer = input::move_pointer(
            b.pointer,
            (0.0, 0.0),
            (
                f64::from(area.loc.x),
                f64::from(area.loc.y),
                f64::from(area.size.w),
                f64::from(area.size.h),
            ),
        );
        b.wake_all();
    });
    state.mark_changed();
}

fn drm_events(state: &mut Limen) {
    let flips: Vec<(crtc::Handle, u32, Duration)> =
        with_drm(state, |b| match b.card.receive_events() {
            Ok(events) => events
                .filter_map(|e| match e {
                    control::Event::PageFlip(f) => Some((f.crtc, f.frame, f.duration)),
                    _ => None,
                })
                .collect(),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Vec::new(),
            Err(e) => {
                tracing::warn!("reading DRM events: {e}");
                Vec::new()
            }
        })
        .unwrap_or_default();
    if flips.is_empty() {
        return;
    }
    with_drm(state, |b| {
        for (crtc, frame, time) in flips {
            b.flipped(crtc, frame, time);
        }
    });
}

fn pause(state: &mut Limen) {
    let keys = with_drm(state, |b| {
        if !b.session_active {
            tracing::debug!("session paused again; nothing to do");
            return Vec::new();
        }
        tracing::info!("session paused (VT switched away)");
        b.session_active = false;
        // logind revoked the input fds: libinput closes them.
        b.pause_input();
        for i in 0..b.outputs.len() {
            b.disarm_flip_watchdog(i);
            if let Some(token) = b.outputs[i].retry_timer.take() {
                b.handle.remove(token);
            }
            let o = &mut b.outputs[i];
            o.machine.pause();
            o.drawing = None;
            o.frame_fence = None;
            if let Some(c) = o.cursor.as_mut() {
                // Another master may change the plane; it is set again
                // with the resume's modeset.
                c.state.unknown();
                if let Some(timer) = c.timer.take() {
                    b.handle.remove(timer);
                }
            }
            if let Some(mut f) = o.feedback.take() {
                f.discarded();
            }
            if let Some(s) = o.surface.as_mut() {
                // What was on the screen may be scanned out again after
                // the resume until limen's first flip: not drawn into.
                s.swapchain.hold_shown();
                if let Some(slot) = s.drawing.take() {
                    s.swapchain.release(slot);
                }
                // Tested again on resume: the next master may change
                // anything.
                s.modeset_options = None;
            }
        }
        b.keys.release_all()
    })
    .unwrap_or_default();
    // Their releases will never come.
    for code in keys {
        state.inject(InputEvent::Key {
            code,
            pressed: false,
        });
    }
}

fn resume(state: &mut Limen) {
    let resumed = with_drm(state, |b| {
        if b.session_active {
            // Already active (an activation without a pause between): the
            // flips in flight and the tested configurations still hold.
            tracing::debug!("session active again; nothing to do");
            return false;
        }
        tracing::info!("session active");
        // Flip events of frames committed before the pause would be taken
        // for the next frame's.
        while let Ok(events) = b.card.receive_events() {
            if events.count() == 0 {
                break;
            }
        }
        b.session_active = true;
        // Input first: the devices are there before the first frame.
        b.activate_input();
        for o in &mut b.outputs {
            o.machine.resume();
            o.render_state.reset_damage();
            if let Some(c) = o.cursor.as_mut() {
                // Tested again before it shows anything.
                c.state.resume();
            }
            if let Some(s) = o.surface.as_mut() {
                // A refusal around the switch said nothing about fences.
                s.fences.resume();
            }
        }
        // Connectors may have changed while away; the state certainly did.
        // Every output is tested again before its modeset. A udev change
        // still waiting is covered by this.
        b.rescan_due = false;
        b.rescan();
        b.gamma_resume();
        b.wake_all();
        true
    });
    if resumed == Some(true) {
        // No key is held now: whatever the seat still thinks is held goes.
        release_stuck_keys(state);
        // Someone switched back to this VT: monitors powered off come on
        // (as niri does), so none keeps another master's last picture.
        state.power_on_monitors("the session is active again");
    }
    apply_output_change(state);
}

/// A udev change of the card: the connectors are read again in an idle
/// callback, after every other event of this dispatch (a pause that came
/// with it is handled first, so no commit is tried without master).
/// Several changes in a row are read once.
fn hotplug(state: &mut Limen) {
    tracing::info!("DRM device changed (hotplug)");
    let first = with_drm(state, |b| !std::mem::replace(&mut b.rescan_due, true));
    if first != Some(true) {
        return;
    }
    state.loop_handle.insert_idle(|state| {
        let due = with_drm(state, |b| std::mem::replace(&mut b.rescan_due, false));
        if due != Some(true) {
            return;
        }
        with_drm(state, |b| {
            b.rescan();
            b.wake_all();
        });
        apply_output_change(state);
    });
}

/// Keys the seat's keyboard still holds although no key is down (a resume:
/// every key was released at the pause): released, so that no modifier
/// sticks.
fn release_stuck_keys(state: &mut Limen) {
    let Some(keyboard) = state.seat.get_keyboard() else {
        return;
    };
    // A release queued behind an input hold is on its way already.
    let queued: Vec<u32> = state
        .input
        .queue
        .iter()
        .filter_map(|e| match *e {
            InputEvent::Key {
                code,
                pressed: false,
            } => Some(code),
            _ => None,
        })
        .collect();
    let mut held: Vec<u32> = keyboard
        .pressed_keys()
        .into_iter()
        .map(|k| k.raw().saturating_sub(8))
        .filter(|code| !queued.contains(code))
        .collect();
    held.sort_unstable();
    if !held.is_empty() {
        tracing::warn!(?held, "keys still held after the resume; released");
    }
    for code in held {
        state.inject(InputEvent::Key {
            code,
            pressed: false,
        });
    }
}

impl DrmBackend {
    /// Re-reads the device and follows the connectors: outputs for new
    /// monitors, none for unplugged ones, a new setup for new modes, CRTCs
    /// for outputs that wait for one. The compositor's layout follows
    /// (`apply_output_change`).
    fn rescan(&mut self) {
        // Not probed again: the kernel probed the connectors
        // when it sent the change; a forced probe of every connector took
        // hundreds of milliseconds of the loop at every VT switch.
        let new_state = match kms::read_state(&self.card, kms::probe_on(kms::Reading::Rescan)) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("reading the DRM device: {e:#}");
                return;
            }
        };
        let new = new_state.connector_states();
        let changes = hotplug::diff(&self.connectors, &new);
        let known: Vec<ObjectId> = self.outputs.iter().map(DrmOutput::id).collect();
        let actions = hotplug::plan(
            &known,
            &self.connectors,
            &new,
            self.options.connector.as_deref(),
        );
        if !changes.is_empty() || !actions.is_empty() {
            tracing::info!(?changes, ?actions, "connectors changed");
        }
        // Pipes go off while the old state (where their connectors still
        // are) is current.
        for action in &actions {
            if let Action::Remove(id) | Action::Replace(id) = *action
                && let Some(i) = self.index_of(id)
            {
                self.remove_output(i);
            }
        }
        self.kms = new_state;
        self.connectors = new;
        for action in &actions {
            match *action {
                Action::Add(id) | Action::Replace(id) => self.add_output(id),
                Action::Remodeset(id) => {
                    let Some(i) = self.index_of(id) else {
                        continue;
                    };
                    let Some(crtc) = self.outputs[i].surface.as_ref().map(|s| s.crtc) else {
                        continue;
                    };
                    if let Err(e) = self.drive(i, crtc) {
                        tracing::error!(output = self.outputs[i].name, "cannot drive it: {e:#}");
                        self.undrive(i);
                        self.left_waiting(i, &e);
                    }
                    self.outputs_dirty = true;
                }
                Action::Remove(_) => {}
            }
        }
        self.assign();
        // The compositor looks at every output again in any case (a new
        // session state, a mode it may want to set again).
        self.outputs_dirty = true;
    }
}

impl DrmBackend {
    /// The session is active: libinput takes the seat's devices (the
    /// first time) or opens them again (after a pause), at once.
    fn activate_input(&mut self) {
        *self.input_log.borrow_mut() = OpenLog::default();
        let steps = self.input_seat.activated();
        self.run_input(steps);
    }

    /// The session is paused: libinput closes the revoked devices.
    fn pause_input(&mut self) {
        let steps = self.input_seat.paused();
        self.run_input(steps);
        if let Some(token) = self.device_check.take() {
            self.handle.remove(token);
        }
    }

    fn run_input(&mut self, steps: Vec<input::InputStep>) {
        let mut seat = std::mem::take(&mut self.input_seat);
        seat.run(steps, self);
        self.input_seat = seat;
    }

    fn add_input_device(&mut self, mut device: libinput::Device) {
        input::configure_device(&mut device, self.options.input, &self.input_settings);
        self.input_devices.push(device);
    }

    fn remove_input_device(&mut self, device: &libinput::Device) {
        tracing::debug!(name = device.name(), "input device removed");
        self.input_devices.retain(|d| d != device);
    }

    /// Still no input device: says why, loudly. limen goes on (the screen
    /// works; it can be stopped over ssh).
    fn check_input_devices(&self) {
        if !self.input_seat.missing_devices() {
            return;
        }
        let nodes = std::fs::read_dir("/dev/input")
            .map(|dir| {
                dir.filter_map(Result::ok)
                    .filter(|e| e.file_name().to_string_lossy().starts_with("event"))
                    .count()
            })
            .unwrap_or(0);
        let reason = input::no_device_reason(&self.seat_name, &self.input_log.borrow(), nodes);
        tracing::error!(
            seat = self.seat_name,
            "NO INPUT DEVICE {DEVICE_CHECK_DELAY:?} after the session became active: {reason}. \
             No keyboard or mouse works, Ctrl+Alt+Fn and Ctrl+Alt+Backspace neither; limen \
             keeps running. Stop it from elsewhere (ssh: pkill -TERM limen)."
        );
    }
}

impl SeatDevices for DrmBackend {
    fn assign_seat(&mut self) -> bool {
        let ok = self.libinput.udev_assign_seat(&self.seat_name).is_ok();
        if !ok {
            tracing::error!(
                seat = self.seat_name,
                "libinput cannot take the seat's devices"
            );
        }
        ok
    }

    fn suspend(&mut self) {
        self.libinput.suspend();
    }

    fn resume(&mut self) -> bool {
        let ok = self.libinput.resume().is_ok();
        if !ok {
            tracing::error!(
                seat = self.seat_name,
                "libinput cannot open the seat's devices again"
            );
        }
        ok
    }

    /// Handles the device events libinput queued in `udev_assign_seat`,
    /// `suspend` or `resume`. Nothing else is queued then: input events
    /// come only from `dispatch`, which the event source calls. What else
    /// is there (the releases libinput makes up when it closes a device on
    /// suspend) is dropped: the pause releases every key itself.
    fn pump(&mut self) -> (usize, usize) {
        use libinput::event::{DeviceEvent, EventTrait};
        let events: Vec<libinput::Event> = self.libinput.by_ref().collect();
        let (mut added, mut removed, mut other) = (0, 0, 0);
        for event in events {
            match event {
                libinput::Event::Device(DeviceEvent::Added(e)) => {
                    self.add_input_device(e.device());
                    added += 1;
                }
                libinput::Event::Device(DeviceEvent::Removed(e)) => {
                    self.remove_input_device(&e.device());
                    removed += 1;
                }
                _ => other += 1,
            }
        }
        if added + removed + other > 0 {
            tracing::info!(added, removed, dropped = other, "input devices");
        }
        (added, removed)
    }

    fn arm_device_check(&mut self) {
        if let Some(token) = self.device_check.take() {
            self.handle.remove(token);
        }
        self.device_check = self
            .handle
            .insert_source(Timer::from_duration(DEVICE_CHECK_DELAY), |_, _, state| {
                crate::wakes::woke("drm-device-check");
                with_drm(state, |b| {
                    b.device_check = None;
                    b.check_input_devices();
                });
                TimeoutAction::Drop
            })
            .ok();
    }
}

impl DrmBackend {
    /// New `[[output]]` entries: for outputs that come from now on (the
    /// compositor applies them to the others itself).
    pub fn set_output_config(&mut self, outputs: &[victi_config::OutputConfig]) {
        self.options.outputs = outputs.to_vec();
    }

    /// New `[input]` settings: every device is configured again.
    pub fn apply_input_settings(&mut self, settings: &victi_config::InputConfig) {
        self.input_settings = settings.clone();
        let config = self.options.input;
        self.input_devices
            .retain(|d| d.is_initialized_and_available());
        for device in &mut self.input_devices {
            input::configure_device(device, config, settings);
        }
    }
}

trait DeviceAlive {
    fn is_initialized_and_available(&self) -> bool;
}

impl DeviceAlive for libinput::Device {
    fn is_initialized_and_available(&self) -> bool {
        // A removed device has no udev device any more.
        unsafe { self.udev_device() }.is_some()
    }
}

fn rect(area: smithay::utils::Rectangle<i32, smithay::utils::Logical>) -> (f64, f64, f64, f64) {
    (
        f64::from(area.loc.x),
        f64::from(area.loc.y),
        f64::from(area.size.w),
        f64::from(area.size.h),
    )
}

fn input_event(state: &mut Limen, event: RawInput<LibinputInputBackend>) {
    if let RawInput::DeviceAdded { device } = &event {
        with_drm(state, |b| {
            b.add_input_device(device.clone());
            b.input_seat.device_added();
        });
        let kinds = input::switch_kinds(device);
        if !kinds.is_empty() {
            state.switch_device_added(device.sysname(), &kinds);
        }
        return;
    }
    if let RawInput::DeviceRemoved { device } = &event {
        with_drm(state, |b| {
            b.remove_input_device(device);
            b.input_seat.device_removed();
        });
        state.switch_device_removed(device.sysname());
        return;
    }
    // A switch: by its device (several lids combine).
    if let RawInput::SwitchToggle { event: toggle } = &event {
        use smithay::backend::input::Event as _;
        if let input::Translated::Switch { kind, on } = input::translate(&event) {
            state.switch_toggled(toggle.device().sysname(), kind, on);
        }
        return;
    }
    // Scrolling is multiplied by the device's scroll factor.
    let scroll_factor = match &event {
        RawInput::PointerAxis { event } => {
            use smithay::backend::input::Event as _;
            let device = event.device();
            with_drm(state, |b| input::scroll_factor(&device, &b.input_settings)).unwrap_or(1.0)
        }
        _ => 1.0,
    };
    match input::translate_libinput(&event) {
        Translated::Key { code, pressed } => {
            let verdict =
                with_drm(state, |b| b.keys.key(code, pressed)).unwrap_or(KeyVerdict::Forward);
            match verdict {
                KeyVerdict::Forward => state.inject(InputEvent::Key { code, pressed }),
                KeyVerdict::Swallow => {}
                KeyVerdict::SwitchVt(vt) => {
                    tracing::info!(vt, "switching VT");
                    with_drm(state, |b| {
                        if let Err(e) = b.session.change_vt(vt) {
                            tracing::error!(vt, "cannot switch VT: {e}");
                        }
                    });
                }
                // Stopping the compositor would end the lock with it, and
                // from a console login hand the VT back to the user's shell.
                KeyVerdict::Quit if state.scene.lock.is_locked() => {
                    tracing::warn!("Ctrl+Alt+Backspace ignored: the session is locked");
                }
                KeyVerdict::Quit => {
                    tracing::info!("Ctrl+Alt+Backspace: stopping");
                    state.loop_signal.stop();
                }
            }
        }
        Translated::PointerDelta {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
        } => {
            // The seat moves the pointer (relative motion for clients,
            // pointer constraints: `protocol::pointer_ext`) and keeps it
            // in the layout.
            // The cursor is a quad of the frame: where it was and where it
            // is are damage like any surface's.
            state.inject(InputEvent::PointerRelative {
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            });
            let pointer = state.input.pointer;
            with_drm(state, |b| b.pointer = pointer);
        }
        Translated::TouchAt { down, slot, x, y } => {
            // A touch screen is the primary output.
            let area = rect(state.scene.output_area());
            let (x, y) = (area.0 + x * area.2, area.1 + y * area.3);
            state.inject(InputEvent::Touch(if down {
                crate::protocol::pointer_ext::Touch::Down { slot, x, y }
            } else {
                crate::protocol::pointer_ext::Touch::Motion { slot, x, y }
            }));
        }
        Translated::PointerAbsolute { x, y } => {
            // An absolute device spans the whole layout.
            let area = rect(state.scene.layout_bounds());
            let at =
                input::move_pointer([area.0 + x * area.2, area.1 + y * area.3], (0.0, 0.0), area);
            let inside = state.scene.nearest_in_layout((at[0], at[1]).into());
            let pos = with_drm(state, |b| {
                b.pointer = [inside.x, inside.y];
                b.pointer
            });
            if let Some([x, y]) = pos {
                state.inject(InputEvent::PointerMotion { x, y });
                state.mark_changed();
            }
        }
        Translated::Event(InputEvent::PointerAxis {
            source,
            horizontal,
            vertical,
            v120,
            stop,
        }) => state.inject(InputEvent::PointerAxis {
            source,
            horizontal: horizontal * scroll_factor,
            vertical: vertical * scroll_factor,
            v120,
            stop,
        }),
        Translated::Event(e) => state.inject(e),
        // Handled above, with the device.
        Translated::Switch { .. } => {}
        Translated::DeviceAdded | Translated::Other => {}
    }
}

impl Drop for DrmBackend {
    fn drop(&mut self) {
        // Scan-out images and framebuffers go only once the GPU is done
        // with them; a GPU that does not finish leaves them to the kernel.
        if let Err(e) = wait_for_gpu(&self.device, None, GPU_WAIT) {
            tracing::error!("{e:#}");
        }
        // With --drm-keep-frame-on-exit (and only as master: closing
        // leaves the frame to whoever is master next) the framebuffers the
        // primary planes show are closed, not removed (`handover`).
        let keep = self.options.keep_frame_on_exit && self.session_active;
        let primaries: Vec<ObjectId> = self
            .outputs
            .iter()
            .filter_map(|o| o.surface.as_ref().map(|s| object_id(s.plane)))
            .collect();
        let mut framebuffers = Vec::new();
        for o in &mut self.outputs {
            // Removing the cursor's framebuffers turns its plane off.
            if let Some(c) = o.cursor.take() {
                for buffer in c.buffers {
                    buffer.free(&self.card);
                }
            }
            if let Some(surface) = o.surface.take() {
                kms::destroy_blob(&self.card, surface.mode_blob);
                framebuffers.extend(
                    surface
                        .swapchain
                        .into_buffers()
                        .into_iter()
                        .filter_map(|s| s.fb),
                );
            }
            framebuffers.extend(
                std::mem::take(&mut o.direct)
                    .into_iter()
                    .map(|(_, fb, _)| fb),
            );
        }
        let ids: Vec<u32> = framebuffers.iter().map(|f| object_id(f.fb)).collect();
        let plan = handover::exit_plan(&self.kms.props, &primaries, &ids, keep);
        for (fb, (_, at_exit)) in framebuffers.into_iter().zip(plan) {
            match at_exit {
                handover::AtExit::Close => match kms::close_framebuffer(&self.card, &fb) {
                    Ok(()) => tracing::info!(
                        fb = object_id(fb.fb),
                        "the last frame stays on the monitor (CLOSEFB)"
                    ),
                    Err(e) => {
                        tracing::warn!(
                            "DRM_IOCTL_MODE_CLOSEFB: {e} (Linux before 6.9?): the monitor goes dark"
                        );
                        kms::remove_framebuffer(&self.card, fb);
                    }
                },
                handover::AtExit::Remove => kms::remove_framebuffer(&self.card, fb),
            }
        }
    }
}
