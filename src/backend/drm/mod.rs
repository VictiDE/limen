//! The DRM backend: a real session on a virtual terminal.
//!
//! - Session: libseat (logind or seatd) through smithay; it opens the card
//!   and the input devices and says when the VT is switched away
//!   (`PauseSession`: limen is no longer DRM master) and back.
//! - Output: one connector, its CRTC and the CRTC's primary plane, atomic
//!   commits only (`atomic.rs`, `kms.rs`). The mode is the connector's
//!   preferred one unless `--drm-mode` asks for another.
//! - Frames: three scan-out images per output (`alloc.rs`, `swapchain.rs`)
//!   that the normal render pipeline draws into; the present pass encodes
//!   to the scan-out format. A sync file from the GPU (`sync.rs`) is the
//!   plane's `IN_FENCE_FD`, or limen waits for the GPU before the commit.
//!   Page-flip events drive the frame clock (`clock.rs`) and presentation
//!   feedback.
//! - Before the first modeset a ladder of `TEST_ONLY` commits finds a
//!   configuration the driver takes: Vulkan or GBM buffers, 10 or 8 bits,
//!   with or without resetting state left by the previous master.
//! - Input: libinput through smithay (`input.rs`), into the same path as
//!   the injected test input. Ctrl+Alt+F1..F12 switch VTs,
//!   Ctrl+Alt+Backspace stops limen.
//! - Hotplug: udev change events re-read the connectors (`hotplug.rs`).
//!
//! When frames may be drawn is the pure state machine in `session.rs`.

pub mod alloc;
pub mod assign;
pub mod atomic;
pub mod clock;
/// The arrow, painted into captures by `crate::capture` (the frame's own
/// cursor is `crate::cursor`).
pub mod cursor;
pub mod edid;
pub mod formats;
pub mod gpu;
pub mod hotplug;
pub mod input;
pub mod kms;
pub mod mode;
pub mod probe;
pub mod readback;
pub mod session;
pub mod swapchain;
pub mod sync;

use std::{
    os::fd::OwnedFd,
    path::{Path, PathBuf},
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
        libinput::{LibinputInputBackend, LibinputSessionInterface},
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
    atomic::{
        ModesetOptions, Pipe, PlaneFrame, build_disable, build_flip, build_modeset, build_power_off,
    },
    clock::FrameClock,
    formats::{FormatChoice, FormatPreference, ScanoutFormat, choose_format, modifier_name},
    gpu::{AdapterChoice, VulkanCtx, create_gpu},
    hotplug::{ConnectorState, OutputPlan},
    input::{BackendKeys, InputConfig, KeyVerdict, Translated},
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
    /// The connector to drive (`HDMI-A-1`); default: the first connected.
    pub connector: Option<String>,
    pub mode: Option<ModeRequest>,
    pub format: FormatPreference,
    /// Only this allocator; default: Vulkan, then GBM.
    pub allocator: Option<Allocator>,
    /// Never hand KMS a fence; wait for the GPU before each commit.
    pub no_fence: bool,
    /// Ask for variable refresh where the monitor can.
    pub vrr: bool,
    pub input: InputConfig,
}

struct Slot {
    image: ScanoutImage,
    fb: Option<Framebuffer>,
    /// Released to the foreign queue family (KMS) after its last frame;
    /// acquired back before the next one draws into it.
    released: std::cell::Cell<bool>,
}

impl Slot {
    fn fb_id(&self) -> u32 {
        self.fb.as_ref().map(|f| object_id(f.fb)).unwrap_or(0)
    }
}

/// The pipe limen drives and its buffers.
struct Surface {
    connector: connector::Handle,
    name: String,
    crtc: crtc::Handle,
    plane: plane::Handle,
    mode: control::Mode,
    mode_blob: u64,
    format: ScanoutFormat,
    allocator: Allocator,
    swapchain: Swapchain<Slot>,
    /// The slot being drawn.
    drawing: Option<usize>,
    /// The plane has `IN_FENCE_FD` and fences work.
    in_fence: bool,
    /// What the driver accepted in a `TEST_ONLY` commit; `None` until
    /// tested (needs master).
    modeset_options: Option<ModesetOptions>,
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

pub struct DrmBackend {
    session: LibSeatSession,
    card_path: PathBuf,
    card: Card,
    gbm: Option<gbm::Device<Card>>,
    ctx: VulkanCtx,
    /// The device the renderer draws with too; every submission goes
    /// through it (`GpuDevice::submit`).
    gpu: Arc<GpuDevice>,
    device: wgpu::Device,
    libinput: libinput::Libinput,
    /// The settings' `[input]`, applied to every device
    /// (`apply_input_settings`).
    input_settings: victi_config::InputConfig,
    /// The input devices, to configure again when the settings change.
    input_devices: Vec<libinput::Device>,
    output: Output,
    output_global: GlobalId,
    /// The monitor's make, model and serial number, from its EDID.
    identity: edid::Identity,
    kms: KmsState,
    connectors: Vec<ConnectorState>,
    surface: Option<Surface>,
    machine: OutputMachine,
    clock: FrameClock,
    start: Instant,
    render_state: OutputRenderState,
    fallback: Option<(wgpu::Texture, wgpu::TextureView)>,
    keys: BackendKeys,
    pointer: [f64; 2],
    sync: Option<SyncFdExporter>,
    idle_scheduled: bool,
    feedback: Option<OutputPresentationFeedback>,
    handle: LoopHandle<'static, Limen>,
    /// Commits made so far; the flip watchdog checks it still waits for
    /// the same one.
    commits: u64,
    /// The commit whose page flip came last (or that the watchdog gave up
    /// waiting for): the frame on the screen.
    flipped_commit: u64,
    flip_watchdog: Option<RegistrationToken>,
    /// A new mode for the output, to apply to the compositor's state.
    output_changed: bool,
    options: DrmOptions,
}

impl std::fmt::Debug for DrmBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DrmBackend")
            .field("card", &self.card_path)
            .field("surface", &self.surface.as_ref().map(|s| &s.name))
            .field("machine", &self.machine)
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

/// Runs `f` on the DRM backend, if that is what runs.
fn with_drm<R>(state: &mut Limen, f: impl FnOnce(&mut DrmBackend) -> R) -> Option<R> {
    match &mut state.backend {
        Backend::Drm(b) => Some(f(b)),
        _ => None,
    }
}

impl DrmBackend {
    /// Opens the session, the card, the GPU and the input devices, picks
    /// the output and inserts the event sources.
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

        let kms = kms::read_state(&card, true)?;
        let connectors = kms.connector_states();
        for c in &connectors {
            tracing::info!(
                connector = c.name,
                connected = c.connected,
                modes = c.modes.len(),
                "connector"
            );
        }

        // The output object exists from the start (the scene needs one);
        // it is named after the first connector it drives.
        let first = hotplug::pick_connector(&connectors, options.connector.as_deref())
            .context("no connected monitor")?;
        let info = kms.connector(first).context("connector vanished")?.clone();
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
        let identity = info.identity.clone().unwrap_or_default();
        let output_global = output.create_global::<Limen>(display);

        let mut libinput =
            libinput::Libinput::new_with_udev(LibinputSessionInterface::from(session.clone()));
        libinput
            .udev_assign_seat(&seat)
            .map_err(|()| anyhow::anyhow!("libinput cannot take the devices of {seat}"))?;

        let active = session.is_active();
        let mut backend = Self {
            card_path,
            gbm,
            device: gpu.device.clone(),
            gpu: Arc::clone(&gpu),
            ctx,
            libinput: libinput.clone(),
            input_settings: victi_config::InputConfig::default(),
            input_devices: Vec::new(),
            output,
            output_global,
            identity,
            kms,
            connectors,
            surface: None,
            machine: OutputMachine::new(active, true),
            clock: FrameClock::new(60_000),
            start: Instant::now(),
            render_state: OutputRenderState::default(),
            fallback: None,
            keys: BackendKeys::default(),
            pointer: [0.0, 0.0],
            sync,
            idle_scheduled: false,
            handle: handle.clone(),
            commits: 0,
            flipped_commit: 0,
            flip_watchdog: None,
            feedback: None,
            output_changed: false,
            options,
            card,
            session,
        };
        backend.drive(first)?;
        let (w, h) = backend
            .surface
            .as_ref()
            .map(Surface::size)
            .unwrap_or((1920, 1080));
        backend.pointer = [f64::from(w) / 2.0, f64::from(h) / 2.0];

        // Event sources.
        handle
            .insert_source(notifier, |event, _, state| match event {
                SessionEvent::PauseSession => pause(state),
                SessionEvent::ActivateSession => resume(state),
            })
            .map_err(|e| anyhow::anyhow!("inserting the session source: {e}"))?;
        handle
            .insert_source(LibinputInputBackend::new(libinput), |event, _, state| {
                input_event(state, event)
            })
            .map_err(|e| anyhow::anyhow!("inserting the libinput source: {e}"))?;
        let udev = UdevBackend::new(&seat).context("watching udev")?;
        handle
            .insert_source(udev, move |event, _, state| match event {
                UdevEvent::Changed { device_id } if device_id == dev => hotplug(state),
                UdevEvent::Removed { device_id } if device_id == dev => {
                    tracing::error!("the DRM device was removed; stopping");
                    state.loop_signal.stop();
                }
                _ => {}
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
                    drm_events(state);
                    Ok(PostAction::Continue)
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the DRM event source: {e}"))?;

        Ok((gpu, backend))
    }

    /// The outputs driven now.
    pub fn outputs(&self) -> Vec<Output> {
        vec![self.output.clone()]
    }

    /// The monitor's make, model and serial number, from its EDID.
    pub fn identity(&self, output: &Output) -> Option<&edid::Identity> {
        (output == &self.output).then_some(&self.identity)
    }

    pub fn output_global(&self, output: &Output) -> Option<&GlobalId> {
        (output == &self.output).then_some(&self.output_global)
    }

    /// What the command line pins: `--drm-mode`.
    pub fn pins(&self, _output: &Output) -> crate::backend::OutputPins {
        crate::backend::OutputPins {
            mode: self.options.mode.map(|m| crate::backend::ModeRequest::Size {
                width: u32::from(m.size.0),
                height: u32::from(m.size.1),
                refresh_mhz: m.refresh_hz.map(|hz| (hz * 1000.0).round() as u32),
            }),
            ..Default::default()
        }
    }

    /// The connector's modes.
    pub fn modes(&self, output: &Output) -> Vec<OutputMode> {
        if output != &self.output {
            return Vec::new();
        }
        let Some(surface) = &self.surface else {
            return Vec::new();
        };
        self.kms
            .connector(object_id(surface.connector))
            .map(|c| c.modes.iter().map(output_mode).collect())
            .unwrap_or_default()
    }

    pub fn set_mode(
        &mut self,
        _output: &Output,
        _request: crate::backend::ModeRequest,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }

    pub fn set_enabled(
        &mut self,
        _display: &DisplayHandle,
        _handle: &LoopHandle<'static, Limen>,
        _output: &Output,
        _enabled: bool,
    ) -> bool {
        false
    }

    pub fn is_enabled(&self, output: &Output) -> bool {
        output == &self.output
    }

    pub fn set_vrr(&mut self, _output: &Output, _on: bool) -> Option<bool> {
        None
    }

    pub fn vrr_capable(&self, _output: &Output) -> bool {
        false
    }

    pub fn presentation_time(&self, _output: &Output) -> Duration {
        self.now()
    }

    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({ "kind": "drm" })
    }

    pub fn now(&self) -> Duration {
        self.start.elapsed()
    }

    pub fn frame_pending(&self) -> bool {
        self.machine.frame_wanted
    }

    /// Frames committed so far (see `Backend::frames_submitted`).
    pub fn frames_submitted(&self, _output: &Output) -> u64 {
        self.commits
    }

    /// The last committed frame that is on the screen.
    pub fn frames_presented(&self, _output: &Output) -> u64 {
        self.flipped_commit
    }

    /// Whether a monitor is connected and driven.
    pub fn output_visible(&self, _output: &Output) -> bool {
        self.surface.is_some() && self.machine.connected
    }

    /// See `Backend::forget_frames`.
    pub fn forget_frames(&mut self) {
        self.render_state.forget();
    }

    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        self.machine.request_frame();
        self.wake(handle);
    }

    /// Inserts an idle callback that draws or powers off, if one is due.
    fn wake(&mut self, handle: &LoopHandle<'static, Limen>) {
        if self.idle_scheduled || !(self.machine.should_render() || self.machine.should_power_off())
        {
            return;
        }
        self.idle_scheduled = true;
        handle.insert_idle(|state| {
            with_drm(state, |b| b.idle_scheduled = false);
            frame(state);
        });
    }

    /// The cursor moved: the next frame must be drawn even if the scene did
    /// not change.
    fn cursor_moved(&mut self) {
        self.render_state.reset_damage();
    }

    pub fn frame_parts(
        &mut self,
        output: &Output,
    ) -> Option<(RenderTarget<'_>, &mut OutputRenderState)> {
        if output != &self.output {
            return None;
        }
        let drawing = self
            .surface
            .as_ref()
            .and_then(|s| s.drawing.map(|d| &s.swapchain.buffer(d).image));
        if let Some(image) = drawing {
            return Some((
                RenderTarget {
                    view: &image.view,
                    format: image.format.wgpu,
                    size: image.dmabuf.size,
                    encoding: OutputEncoding {
                        transfer: Transfer::Srgb,
                        swap_rb: image.format.swap_rb,
                    },
                },
                &mut self.render_state,
            ));
        }
        // Not between acquire and submit (a test pokes at it): an image of
        // the output's size that is never shown.
        let size = self
            .output
            .current_mode()
            .map(|m| (m.size.w.max(1) as u32, m.size.h.max(1) as u32))
            .unwrap_or((1, 1));
        if self
            .fallback
            .as_ref()
            .is_none_or(|(t, _)| (t.width(), t.height()) != size)
        {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("offscreen"),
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
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.fallback = Some((texture, view));
        }
        let (texture, view) = self.fallback.as_ref().unwrap();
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

    /// The frame was drawn into the drawing slot: cursor, fence, commit.
    pub fn frame_submitted(
        &mut self,
        _output: &Output,
        mut feedback: OutputPresentationFeedback,
        _time: Time<Monotonic>,
        _refresh: Refresh,
    ) {
        let Some(slot) = self.surface.as_mut().and_then(|s| s.drawing.take()) else {
            feedback.discarded();
            return;
        };

        // The fence over everything submitted so far. The cursor is the
        // frame's last quad (`crate::cursor`).
        let surface = self.surface.as_ref().unwrap();
        let use_fence = surface.in_fence;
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
        }

        match self.commit_frame(slot, fence) {
            Ok(()) => {
                let surface = self.surface.as_mut().unwrap();
                surface.swapchain.queue(slot);
                self.machine.committed();
                self.arm_flip_watchdog();
                if let Some(mut old) = self.feedback.replace(feedback) {
                    old.discarded();
                }
            }
            Err(e) => {
                tracing::error!("commit failed: {e:#}");
                if let Some(surface) = self.surface.as_mut() {
                    surface.swapchain.commit_failed(slot);
                    // Test again before the next try; maybe another
                    // configuration works.
                    surface.modeset_options = None;
                }
                self.machine.commit_failed();
                self.render_state.reset_damage();
                feedback.discarded();
            }
        }
    }

    fn wait_gpu(&self, index: wgpu::SubmissionIndex) {
        if let Err(e) = wait_for_gpu(&self.device, Some(index), Duration::from_secs(2)) {
            tracing::warn!("{e:#}");
        }
    }

    /// Commits the drawn slot: a modeset if one is needed, else a flip.
    fn commit_frame(&mut self, slot: usize, fence: Option<OwnedFd>) -> anyhow::Result<()> {
        use std::os::fd::AsRawFd;
        let surface = self.surface.as_ref().context("no output")?;
        let pipe = surface.pipe();
        let size = surface.size();
        let fb = surface.swapchain.buffer(slot).fb_id();
        let mut frame = PlaneFrame::full(fb, size);
        frame.in_fence = fence.as_ref().map(|f| f.as_raw_fd());

        if self.machine.needs_modeset {
            let options = surface.modeset_options.unwrap_or_default();
            let blob = surface.mode_blob;
            let flags = AtomicCommitFlags::ALLOW_MODESET | AtomicCommitFlags::PAGE_FLIP_EVENT;
            let request = build_modeset(
                &self.kms.props,
                &self.kms.objects,
                pipe,
                blob,
                &frame,
                options,
            )?;
            tracing::info!(request = request.describe(), "modeset");
            match kms::commit(&self.card, &request, flags) {
                Ok(()) => {
                    self.kms.props.apply(&request);
                    self.clock.reset(refresh_mhz(&surface.mode));
                    return Ok(());
                }
                Err(e) if frame.in_fence.is_some() => {
                    tracing::warn!(
                        "modeset with IN_FENCE_FD failed ({e}); without fences from now on"
                    );
                }
                Err(e) => return Err(e).context("atomic modeset"),
            }
            // Without the fence.
            self.disable_fences();
            frame.in_fence = None;
            self.wait_gpu_idle();
            let request = build_modeset(
                &self.kms.props,
                &self.kms.objects,
                pipe,
                blob,
                &frame,
                options,
            )?;
            kms::commit(&self.card, &request, flags).context("atomic modeset")?;
            self.kms.props.apply(&request);
            self.clock
                .reset(refresh_mhz(&self.surface.as_ref().unwrap().mode));
            return Ok(());
        }

        let flags = AtomicCommitFlags::NONBLOCK | AtomicCommitFlags::PAGE_FLIP_EVENT;
        let request = build_flip(&self.kms.props, pipe, &frame)?;
        match kms::commit(&self.card, &request, flags) {
            Ok(()) => Ok(()),
            Err(e) if frame.in_fence.is_some() => {
                tracing::warn!("flip with IN_FENCE_FD failed ({e}); without fences from now on");
                self.disable_fences();
                frame.in_fence = None;
                self.wait_gpu_idle();
                let request = build_flip(&self.kms.props, pipe, &frame)?;
                kms::commit(&self.card, &request, flags).context("atomic page flip")
            }
            Err(e) => Err(e).context("atomic page flip"),
        }
    }

    fn wait_gpu_idle(&self) {
        if let Err(e) = wait_for_gpu(&self.device, None, Duration::from_secs(2)) {
            tracing::warn!("{e:#}");
        }
    }

    fn disable_fences(&mut self) {
        if let Some(s) = self.surface.as_mut() {
            s.in_fence = false;
        }
    }

    /// Makes `connector` the driven one: picks CRTC, plane, mode and format,
    /// allocates the buffers and, if the session is active, tests the
    /// configuration with `TEST_ONLY` commits.
    fn drive(&mut self, connector: atomic::ObjectId) -> anyhow::Result<()> {
        let old_size = self.surface.as_ref().map(Surface::size);
        if let Some(old) = self.surface.take() {
            self.free_surface(old);
        }
        let surface = self.build_surface(connector)?;
        let mode = output_mode(&surface.mode);
        tracing::info!(
            connector = surface.name,
            crtc = object_id(surface.crtc),
            plane = object_id(surface.plane),
            mode = ?surface.mode,
            format = %surface.format.fourcc,
            allocator = ?surface.allocator,
            modifier = %modifier_name(surface.swapchain.buffer(0).image.dmabuf.modifier),
            fences = surface.in_fence,
            tested = surface.modeset_options.is_some(),
            "output configured"
        );
        self.clock.reset(refresh_mhz(&surface.mode));
        if old_size != Some(surface.size()) || self.output.current_mode() != Some(mode) {
            self.output.change_current_state(
                Some(mode),
                Some(Transform::Normal),
                Some(Scale::Integer(1)),
                Some((0, 0).into()),
            );
            self.output.set_preferred(mode);
            self.output_changed = true;
        }
        self.surface = Some(surface);
        self.render_state.reset_damage();
        Ok(())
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

    fn build_surface(&mut self, connector: atomic::ObjectId) -> anyhow::Result<Surface> {
        let info = self
            .kms
            .connector(connector)
            .context("no such connector")?
            .clone();
        let crtc = self
            .kms
            .crtc_for(&info, &[])
            .with_context(|| format!("no CRTC can drive {}", info.name))?;
        let plane = self
            .kms
            .primary_plane(crtc)
            .with_context(|| format!("CRTC {} has no primary plane", object_id(crtc)))?
            .clone();
        let modes: Vec<ModeInfo> = info.modes.iter().map(ModeInfo::from_drm).collect();
        let mode = info.modes[choose_mode(&modes, self.options.mode).context("no mode")?];
        let size = (u32::from(mode.size().0), u32::from(mode.size().1));
        let mode_blob = kms::mode_blob(&self.card, &mode).context("creating the mode blob")?;

        let allocators = match self.options.allocator {
            Some(a) => vec![a],
            None => vec![Allocator::Vulkan, Allocator::Gbm],
        };
        let choices = self.format_choices(&plane, size);
        anyhow::ensure!(
            !choices.is_empty(),
            "the primary plane of {} has no format limen can render",
            info.name
        );
        let fences_possible =
            self.sync.is_some() && self.kms.props.has(object_id(plane.handle), "IN_FENCE_FD");

        let mut first_untested: Option<Surface> = None;
        let mut errors = Vec::new();
        for choice in &choices {
            for &allocator in &allocators {
                let swapchain = match self.allocate(allocator, choice, size) {
                    Ok(s) => s,
                    Err(e) => {
                        tracing::warn!(
                            format = %choice.format.fourcc,
                            ?allocator,
                            "cannot make scan-out buffers: {e:#}"
                        );
                        errors.push(format!("{} {allocator:?}: {e:#}", choice.format.fourcc));
                        continue;
                    }
                };
                let mut surface = Surface {
                    connector: info.handle,
                    name: info.name.clone(),
                    crtc,
                    plane: plane.handle,
                    mode,
                    mode_blob,
                    format: choice.format,
                    allocator,
                    swapchain,
                    drawing: None,
                    in_fence: fences_possible,
                    modeset_options: None,
                };
                if !self.session.is_active() {
                    // Cannot test without master; the first that allocates.
                    return Ok(surface);
                }
                if let Some(options) = self.test_modeset(&surface) {
                    surface.modeset_options = Some(options);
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
                    "the driver refused every tested configuration ({}); trying the first anyway",
                    errors.join("; ")
                );
                Ok(surface)
            }
            None => {
                kms::destroy_blob(&self.card, mode_blob);
                anyhow::bail!("no scan-out buffers: {}", errors.join("; "))
            }
        }
    }

    fn allocate(
        &self,
        allocator: Allocator,
        choice: &FormatChoice,
        size: (u32, u32),
    ) -> anyhow::Result<Swapchain<Slot>> {
        let mut slots = Vec::new();
        for _ in 0..BUFFERS {
            let image = match allocator {
                Allocator::Vulkan => {
                    alloc::allocate_vulkan(&self.ctx, size, &choice.format, &choice.modifiers)?
                }
                Allocator::Gbm => {
                    let gbm = self.gbm.as_ref().context("no GBM device")?;
                    let mods = if choice.plane_modifiers.is_empty() {
                        &choice.modifiers
                    } else {
                        &choice.plane_modifiers
                    };
                    alloc::allocate_gbm(gbm, &self.device, size, &choice.format, mods)?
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
            slots.push(Slot {
                image,
                fb: Some(fb),
                released: std::cell::Cell::new(false),
            });
        }
        Ok(Swapchain::new(slots))
    }

    /// The `TEST_ONLY` ladder: the full modeset first, then without
    /// resetting colour state, then touching only the pipe.
    fn test_modeset(&self, surface: &Surface) -> Option<ModesetOptions> {
        let vrr = self.options.vrr
            && self
                .kms
                .props
                .value(object_id(surface.connector), "vrr_capable")
                == Some(1);
        let ladder = [
            ModesetOptions {
                vrr: Some(vrr),
                ..ModesetOptions::default()
            },
            ModesetOptions {
                reset_color: false,
                disable_others: true,
                vrr: None,
            },
            ModesetOptions {
                reset_color: false,
                disable_others: false,
                vrr: None,
            },
        ];
        let frame = PlaneFrame::full(surface.swapchain.buffer(0).fb_id(), surface.size());
        for options in ladder {
            let request = match build_modeset(
                &self.kms.props,
                &self.kms.objects,
                surface.pipe(),
                surface.mode_blob,
                &frame,
                options,
            ) {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!(?options, "cannot build the modeset: {e}");
                    continue;
                }
            };
            let flags = AtomicCommitFlags::TEST_ONLY | AtomicCommitFlags::ALLOW_MODESET;
            match kms::commit(&self.card, &request, flags) {
                Ok(()) => {
                    tracing::info!(?options, format = %surface.format.fourcc, allocator = ?surface.allocator, "TEST_ONLY modeset accepted");
                    return Some(options);
                }
                Err(e) => tracing::warn!(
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

    /// Turns the driven pipe off (its connector went away).
    fn disable_pipe(&mut self) {
        let Some(surface) = &self.surface else {
            return;
        };
        if !self.machine.session_active {
            return;
        }
        match build_disable(&self.kms.props, surface.pipe()) {
            Ok(request) => {
                match kms::commit(&self.card, &request, AtomicCommitFlags::ALLOW_MODESET) {
                    Ok(()) => self.kms.props.apply(&request),
                    Err(e) => tracing::warn!("turning the output off: {e}"),
                }
            }
            Err(e) => tracing::warn!("turning the output off: {e}"),
        }
    }

    /// Reads back the frame shown last (or about to be), cursor included.
    pub fn read_last_frame(
        &self,
        _output: &Output,
    ) -> anyhow::Result<crate::render::capture::RgbaImage> {
        use swapchain::SlotState;
        let surface = self.surface.as_ref().context("no output")?;
        let slot = surface
            .swapchain
            .find(SlotState::Queued)
            .or_else(|| surface.swapchain.find(SlotState::OnScreen))
            .context("no frame shown yet")?;
        let image = &surface.swapchain.buffer(slot).image;
        readback::read_texture(&self.gpu, &image.texture, image.format.swap_rb)
    }

    /// DPMS: turns the output off or back on. A hook for the idle and
    /// power settings; nothing calls it yet.
    pub fn set_power(&mut self, on: bool, handle: &LoopHandle<'static, Limen>) {
        self.machine.set_power(on);
        if on {
            self.render_state.reset_damage();
        }
        self.wake(handle);
    }

    fn power_off(&mut self) {
        if let Some(surface) = &self.surface {
            match build_power_off(&self.kms.props, surface.pipe()) {
                Ok(request) => {
                    match kms::commit(&self.card, &request, AtomicCommitFlags::ALLOW_MODESET) {
                        Ok(()) => self.kms.props.apply(&request),
                        Err(e) => tracing::warn!("power off: {e}"),
                    }
                }
                Err(e) => tracing::warn!("power off: {e}"),
            }
        }
        if let Some(s) = self.surface.as_mut() {
            s.swapchain.reset_states();
        }
        self.machine.powered_off();
    }

    /// After each commit: if its page-flip event never comes (a driver that
    /// does not send it for some commits), the output would wait forever.
    fn arm_flip_watchdog(&mut self) {
        self.commits += 1;
        let commit = self.commits;
        if let Some(token) = self.flip_watchdog.take() {
            self.handle.remove(token);
        }
        let token = self.handle.insert_source(
            Timer::from_duration(FLIP_TIMEOUT),
            move |_, _, state| {
                let handle = state.loop_handle.clone();
                with_drm(state, |b| {
                    b.flip_watchdog = None;
                    if b.machine.flip_pending && b.commits == commit {
                        tracing::warn!(
                            "no page-flip event {FLIP_TIMEOUT:?} after a commit; going on without it"
                        );
                        b.machine.flip_done();
                        b.flipped_commit = commit;
                        if let Some(s) = b.surface.as_mut() {
                            s.swapchain.flipped();
                        }
                        if let Some(mut f) = b.feedback.take() {
                            f.discarded();
                        }
                        b.wake(&handle);
                    }
                });
                TimeoutAction::Drop
            },
        );
        self.flip_watchdog = token.ok();
    }

    fn disarm_flip_watchdog(&mut self) {
        if let Some(token) = self.flip_watchdog.take() {
            self.handle.remove(token);
        }
    }

    fn flipped(&mut self, crtc: crtc::Handle, frame: u32, time: Duration) {
        let Some(surface) = self.surface.as_mut() else {
            return;
        };
        if surface.crtc != crtc || !self.machine.flip_done() {
            tracing::debug!(crtc = object_id(crtc), "flip event ignored");
            return;
        }
        surface.swapchain.flipped();
        self.flipped_commit = self.commits;
        if let Some(token) = self.flip_watchdog.take() {
            self.handle.remove(token);
        }
        let presented = self.clock.presented(time, frame);
        if presented.vblanks > 1 {
            tracing::trace!(vblanks = presented.vblanks, "frame missed vblanks");
        }
        if let Some(mut feedback) = self.feedback.take() {
            use wp_presentation_feedback::Kind;
            feedback.presented::<_, Monotonic>(
                time,
                Refresh::fixed(self.clock.interval()),
                presented.sequence,
                Kind::Vsync | Kind::HwClock | Kind::HwCompletion,
            );
        }
    }
}

/// Draws and commits a frame if one is due.
fn frame(state: &mut Limen) {
    let ready = with_drm(state, |b| {
        if b.machine.should_power_off() {
            b.power_off();
        }
        if !b.machine.should_render() {
            return false;
        }
        if b.machine.needs_modeset
            && b.machine.session_active
            && let Some(s) = &b.surface
            && s.modeset_options.is_none()
        {
            // Not tested yet (started while switched away, or after a
            // resume): test the buffers there are; if the driver refuses
            // them now, pick another configuration.
            let connector = object_id(s.connector);
            match b.test_modeset(s) {
                Some(options) => b.surface.as_mut().unwrap().modeset_options = Some(options),
                None => {
                    if let Err(e) = b.drive(connector) {
                        tracing::error!("cannot drive the output: {e:#}");
                        b.machine.commit_failed();
                        return false;
                    }
                }
            }
        }
        let Some(surface) = b.surface.as_mut() else {
            return false;
        };
        let Some(slot) = surface.swapchain.acquire() else {
            return false;
        };
        let buffer = surface.swapchain.buffer(slot);
        if buffer.released.replace(false) {
            // Back from KMS before wgpu draws into it.
            let acquire = alloc::ownership_barriers(
                &b.ctx,
                &b.device,
                &[buffer.image.raw],
                alloc::Ownership::Acquire,
            );
            b.gpu.submit([acquire]);
        }
        surface.drawing = Some(slot);
        b.machine.begin_frame();
        true
    });
    if ready != Some(true) {
        apply_output_change(state);
        return;
    }
    let output = state.backend.output();
    state.output_due(&output);
    with_drm(state, |b| {
        // Unchanged: nothing was submitted; the buffer goes back.
        if let Some(surface) = b.surface.as_mut()
            && let Some(slot) = surface.drawing.take()
        {
            surface.swapchain.release(slot);
        }
    });
    apply_output_change(state);
}

/// A new mode on the output: the compositor's output area follows.
fn apply_output_change(state: &mut Limen) {
    let changed = with_drm(state, |b| std::mem::replace(&mut b.output_changed, false));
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
        )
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
    let handle = state.loop_handle.clone();
    with_drm(state, |b| {
        for (crtc, frame, time) in flips {
            b.flipped(crtc, frame, time);
        }
        b.wake(&handle);
    });
}

fn pause(state: &mut Limen) {
    tracing::info!("session paused (VT switched away)");
    let keys = with_drm(state, |b| {
        b.machine.pause();
        b.disarm_flip_watchdog();
        b.libinput.suspend();
        if let Some(mut f) = b.feedback.take() {
            f.discarded();
        }
        if let Some(s) = b.surface.as_mut() {
            s.swapchain.reset_states();
            if let Some(slot) = s.drawing.take() {
                s.swapchain.release(slot);
            }
            // Tested again on resume: the next master may change anything.
            s.modeset_options = None;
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
    tracing::info!("session active");
    let handle = state.loop_handle.clone();
    with_drm(state, |b| {
        // Flip events of frames committed before the pause would be taken
        // for the next frame's.
        while let Ok(events) = b.card.receive_events() {
            if events.count() == 0 {
                break;
            }
        }
        if b.libinput.resume().is_err() {
            tracing::error!("libinput cannot resume its devices");
        }
        b.machine.resume();
        b.render_state.reset_damage();
        // Connectors may have changed while away; the state certainly did.
        b.rescan();
        b.wake(&handle);
    });
    apply_output_change(state);
}

fn hotplug(state: &mut Limen) {
    tracing::info!("DRM device changed (hotplug)");
    let handle = state.loop_handle.clone();
    with_drm(state, |b| {
        b.rescan();
        b.wake(&handle);
    });
    apply_output_change(state);
}

impl DrmBackend {
    /// Re-reads the device and follows connector changes.
    fn rescan(&mut self) {
        let new_state = match kms::read_state(&self.card, true) {
            Ok(s) => s,
            Err(e) => {
                tracing::error!("reading the DRM device: {e:#}");
                return;
            }
        };
        let new = new_state.connector_states();
        let changes = hotplug::diff(&self.connectors, &new);
        let current = self.surface.as_ref().map(|s| object_id(s.connector));
        let plan = hotplug::plan(current, &new, &changes, self.options.connector.as_deref());
        if !changes.is_empty() {
            tracing::info!(?changes, ?plan, "connectors changed");
        }
        self.kms = new_state;
        self.connectors = new;
        match plan {
            OutputPlan::Keep => {}
            OutputPlan::Remodeset | OutputPlan::Move(_) => {
                let target = match plan {
                    OutputPlan::Move(id) => id,
                    _ => current.unwrap_or_default(),
                };
                if matches!(plan, OutputPlan::Move(_)) && current.is_some() {
                    self.disable_pipe();
                }
                match self.drive(target) {
                    Ok(()) => {
                        if matches!(plan, OutputPlan::Move(_)) {
                            self.machine.set_connected(true);
                        } else {
                            self.machine.remodeset();
                        }
                    }
                    Err(e) => {
                        tracing::error!("cannot drive the new connector: {e:#}");
                        self.machine.set_connected(false);
                    }
                }
            }
            OutputPlan::Disable => {
                self.disable_pipe();
                if let Some(old) = self.surface.take() {
                    self.free_surface(old);
                }
                self.machine.set_connected(false);
            }
        }
    }
}

impl DrmBackend {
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

fn input_event(state: &mut Limen, event: RawInput<LibinputInputBackend>) {
    if let RawInput::DeviceAdded { device } = &event {
        with_drm(state, |b| {
            let mut device = device.clone();
            input::configure_device(&mut device, b.options.input, &b.input_settings);
            b.input_devices.push(device);
        });
        return;
    }
    if let RawInput::DeviceRemoved { device } = &event {
        with_drm(state, |b| b.input_devices.retain(|d| d != device));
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
    let area = state.scene.output_area();
    let area = (
        f64::from(area.loc.x),
        f64::from(area.loc.y),
        f64::from(area.size.w),
        f64::from(area.size.h),
    );
    match input::translate(&event) {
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
            // pointer constraints: `protocol::pointer_ext`).
            state.inject(InputEvent::PointerRelative {
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            });
            let pointer = state.input.pointer;
            with_drm(state, |b| {
                b.pointer = pointer;
                b.cursor_moved();
            });
        }
        Translated::TouchAt { down, slot, x, y } => {
            let (x, y) = (area.0 + x * area.2, area.1 + y * area.3);
            state.inject(InputEvent::Touch(if down {
                crate::protocol::pointer_ext::Touch::Down { slot, x, y }
            } else {
                crate::protocol::pointer_ext::Touch::Motion { slot, x, y }
            }));
        }
        Translated::PointerAbsolute { x, y } => {
            let pos = with_drm(state, |b| {
                b.pointer = input::move_pointer(
                    [area.0 + x * area.2, area.1 + y * area.3],
                    (0.0, 0.0),
                    area,
                );
                b.cursor_moved();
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
        if let Some(surface) = self.surface.take() {
            self.free_surface(surface);
        }
    }
}
