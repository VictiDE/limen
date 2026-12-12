//! Backends: where frames go, and when an output is due a new one.
//!
//! - headless: offscreen textures and a timer per output (tests);
//! - drm: a real session; scan-out images that wgpu renders into, page
//!   flips drive [`Limen::output_due`](crate::Limen::output_due). See
//!   `drm/mod.rs` and `docs/drm.md`;
//! - nested: a window inside another Wayland compositor; the host's frame
//!   callbacks drive frames. See `nested/mod.rs` and `docs/nested.md`.

pub mod drm;
pub mod headless;
pub mod nested;

use std::{fmt, str::FromStr};

use std::time::Duration;

use calloop::LoopHandle;
use smithay::{
    desktop::utils::OutputPresentationFeedback,
    output::Output,
    reexports::wayland_server::{DisplayHandle, backend::GlobalId},
    utils::{Monotonic, Time},
    wayland::presentation::Refresh,
};

use crate::{
    Limen,
    render::{GpuDevice, RenderTarget, capture::RgbaImage, frame::OutputRenderState},
};

pub use drm::{DrmBackend, DrmOptions};
pub use headless::{HeadlessBackend, HeadlessClock, TestInput};
pub use nested::{NestedBackend, NestedOptions};

/// The backend chosen on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// Paints into memory; for tests.
    #[default]
    Headless,
    /// A real session on DRM/KMS.
    Drm,
    /// A window inside another Wayland compositor.
    Nested,
}

impl BackendKind {
    /// The backend when none is named: inside a Wayland session
    /// (`WAYLAND_DISPLAY` set and not empty) a window there, else the
    /// console. Tests and the session launcher always name one.
    pub fn automatic(wayland_display: Option<&str>) -> Self {
        match wayland_display {
            Some(d) if !d.is_empty() => Self::Nested,
            _ => Self::Drm,
        }
    }
}

impl FromStr for BackendKind {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "headless" => Ok(Self::Headless),
            "drm" => Ok(Self::Drm),
            "nested" => Ok(Self::Nested),
            other => Err(format!(
                "unknown backend {other:?} (expected headless, drm or nested)"
            )),
        }
    }
}

impl fmt::Display for BackendKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Headless => "headless",
            Self::Drm => "drm",
            Self::Nested => "nested",
        })
    }
}

/// What a backend pins of an output's settings: the command line's
/// values, which win over `limen.toml` (as other flags do).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct OutputPins {
    pub mode: Option<ModeRequest>,
    pub scale: Option<f64>,
    pub transform: Option<smithay::utils::Transform>,
    pub position: Option<(i32, i32)>,
}

/// A mode to set on an output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModeRequest {
    /// What the monitor prefers (headless: the spec's size).
    Preferred,
    /// A size, at the given refresh rate (millihertz) or the fastest one.
    Size {
        width: u32,
        height: u32,
        refresh_mhz: Option<u32>,
    },
}

/// The running backend.
///
/// Every backend drives a list of outputs ([`Backend::outputs`]); most
/// methods are per output. The compositor's side of the outputs (the
/// layout, what is on them) is `crate::output` and `crate::scene::outputs`.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // one per compositor, never moved around
pub enum Backend {
    Headless(HeadlessBackend),
    Drm(DrmBackend),
    Nested(NestedBackend),
}

impl Backend {
    /// Every output the backend has (connected, enabled or not), in its
    /// order: the order of the layout.
    pub fn outputs(&self) -> Vec<Output> {
        match self {
            Self::Headless(b) => b.outputs(),
            Self::Drm(b) => b.outputs(),
            Self::Nested(b) => b.outputs(),
        }
    }

    /// The first output. For tests, which run with one output unless they
    /// make more; panics if there is none.
    pub fn output(&self) -> Output {
        self.outputs()
            .into_iter()
            .next()
            .expect("the backend has no output")
    }

    /// The wl_output global of `output`, while it has one.
    pub fn output_global(&self, output: &Output) -> Option<GlobalId> {
        match self {
            Self::Headless(b) => b.output_global(output).cloned(),
            Self::Drm(b) => b.output_global(output).cloned(),
            Self::Nested(b) => b.output_global(output).cloned(),
        }
    }

    /// The monitor's make, model and serial number, as its EDID says them
    /// (`None` for what it does not say). The connector name is the
    /// output's `name()` (`DP-1`; `HEADLESS-1`, `NESTED-1`). The headless
    /// and nested outputs report what limen calls them (a headless spec may
    /// say otherwise, and give a serial number); the DRM backend reads the
    /// monitor's EDID.
    pub fn output_identity(&self, output: &Output) -> [Option<String>; 3] {
        if let Self::Drm(b) = self
            && let Some(id) = b.identity(output)
        {
            return [id.make.clone(), id.model.clone(), id.serial.clone()];
        }
        let properties = output.physical_properties();
        let known = |s: String| (!s.is_empty() && s != "Unknown").then_some(s);
        let serial = match self {
            Self::Headless(b) => b.serial(output),
            _ => None,
        };
        [known(properties.make), known(properties.model), serial]
    }

    /// What the command line pins of `output`'s settings (nested: what
    /// the host decides, the window's scale).
    pub fn output_pins(&self, output: &Output) -> OutputPins {
        match self {
            Self::Headless(b) => b.pins(output),
            Self::Drm(b) => b.pins(output),
            Self::Nested(b) => b.pins(output),
        }
    }

    /// The modes `output` offers, for `wlr-output-management`.
    pub fn output_modes(&self, output: &Output) -> Vec<smithay::output::Mode> {
        match self {
            Self::Headless(b) => b.modes(output),
            Self::Drm(b) => b.modes(output),
            Self::Nested(_) => output.current_mode().into_iter().collect(),
        }
    }

    /// Whether `output` takes a mode it does not list (headless: any size).
    pub fn custom_modes(&self) -> bool {
        matches!(self, Self::Headless(_))
    }

    /// Sets `output`'s mode. Returns whether it changed. The nested
    /// backend's size is the host window's: a request is ignored there.
    pub fn set_output_mode(
        &mut self,
        gpu: &GpuDevice,
        output: &Output,
        request: ModeRequest,
    ) -> anyhow::Result<bool> {
        match self {
            Self::Headless(b) => b.set_mode(gpu, output, request),
            Self::Drm(b) => b.set_mode(output, request),
            Self::Nested(_) => Ok(false),
        }
    }

    /// Turns `output` on or off: its global, its frames (DRM: its CRTC).
    /// Returns whether anything changed.
    pub fn set_output_enabled(
        &mut self,
        display: &DisplayHandle,
        handle: &LoopHandle<'static, Limen>,
        output: &Output,
        enabled: bool,
    ) -> bool {
        match self {
            Self::Headless(b) => b.set_enabled(display, handle, output, enabled),
            Self::Drm(b) => b.set_enabled(display, handle, output, enabled),
            Self::Nested(b) => b.set_enabled(display, output, enabled),
        }
    }

    /// Whether `output` is enabled (whether or not it is in the layout yet).
    pub fn output_enabled(&self, output: &Output) -> bool {
        match self {
            Self::Headless(b) => b.is_enabled(output),
            Self::Drm(b) => b.is_enabled(output),
            Self::Nested(b) => b.is_enabled(output),
        }
    }

    /// Variable refresh rate on `output`: `Some(on)` where the monitor and
    /// the backend can do it (DRM's `VRR_ENABLED` on a `vrr_capable`
    /// connector), `None` where it is not possible (a documented no-op on
    /// the headless and nested backends).
    pub fn set_output_vrr(&mut self, output: &Output, on: bool) -> Option<bool> {
        match self {
            Self::Drm(b) => b.set_vrr(output, on),
            Self::Headless(_) | Self::Nested(_) => None,
        }
    }

    /// Powers `output` off or on (DPMS): off, it keeps its place and its
    /// global and makes no frames (DRM: its CRTC is turned off); on, its
    /// next frame is drawn in full (DRM: a modeset). False where the
    /// backend cannot (nested: the host's monitor is not limen's).
    /// `crate::output::power` decides when.
    pub fn set_output_power(&mut self, output: &Output, on: bool) -> bool {
        match self {
            Self::Headless(b) => b.set_power(output, on),
            Self::Drm(b) => {
                b.set_power(output, on);
                true
            }
            Self::Nested(_) => false,
        }
    }

    /// Whether the backend can power outputs off.
    pub fn output_power_capable(&self) -> bool {
        !matches!(self, Self::Nested(_))
    }

    /// What presentation feedback says of `output`'s refresh: the mode's
    /// interval (DRM: as measured), or with variable refresh on the
    /// fastest interval as `Refresh::Variable` (smithay sends it to
    /// clients of `wp_presentation` version 2 and 0 to older ones, as the
    /// protocol asks).
    pub fn output_refresh(&self, output: &Output) -> Refresh {
        if let Self::Drm(b) = self
            && let Some(refresh) = b.refresh(output)
        {
            return refresh;
        }
        output
            .current_mode()
            .map(|m| {
                Refresh::fixed(Duration::from_secs_f64(
                    1000.0 / f64::from(m.refresh.max(1)),
                ))
            })
            .unwrap_or(Refresh::Unknown)
    }

    /// Whether `output` can do variable refresh rate.
    pub fn output_vrr_capable(&self, output: &Output) -> bool {
        match self {
            Self::Drm(b) => b.vrr_capable(output),
            Self::Headless(_) | Self::Nested(_) => false,
        }
    }

    /// The size of `output`'s gamma ramps (`zwlr_gamma_control_v1`), or
    /// `None` where ramps cannot be set: DRM, the CRTC's `GAMMA_LUT_SIZE`
    /// (or its legacy gamma size) while the output is driven; headless, the
    /// software path's size when it is on (`LIMEN_TEST_HOOKS=1`, tests);
    /// nested, never (the host owns the display's ramps). See
    /// `output::gamma`.
    pub fn gamma_size(&self, output: &Output) -> Option<u32> {
        match self {
            Self::Drm(b) => b.gamma_size(output),
            Self::Headless(b) => b.gamma_size(output),
            Self::Nested(_) => None,
        }
    }

    /// Sets `output`'s gamma ramp (`None`: none, the identity). The ramp
    /// has [`Self::gamma_size`] entries per channel. An output that is gone
    /// just has its ramp forgotten.
    pub fn set_gamma(
        &mut self,
        output: &smithay::output::WeakOutput,
        ramp: Option<crate::output::gamma::GammaRamp>,
    ) -> anyhow::Result<()> {
        match self {
            Self::Drm(b) => b.set_gamma(output, ramp),
            Self::Headless(b) => b.set_gamma(output, ramp),
            Self::Nested(_) => {
                anyhow::ensure!(ramp.is_none(), "no gamma ramps when nested");
                Ok(())
            }
        }
    }

    /// The gamma ramp set on `output`, if any.
    pub fn gamma_ramp(&self, output: &Output) -> Option<crate::output::gamma::GammaRamp> {
        match self {
            Self::Drm(b) => b.gamma_ramp(output),
            Self::Headless(b) => b.gamma_ramp(output),
            Self::Nested(_) => None,
        }
    }

    /// Motion time: a duration since an arbitrary start.
    pub fn now(&self) -> Duration {
        match self {
            Self::Headless(b) => b.now(),
            Self::Drm(b) => b.now(),
            Self::Nested(b) => b.now(),
        }
    }

    /// When the frame `output` is about to make will be shown, in motion
    /// time: the time its motion is sampled at, so each output shows motion
    /// at its own pace (DRM: the predicted vblank of its CRTC; headless and
    /// nested: now, they show frames when they are made).
    pub fn presentation_time(&self, output: &Output) -> Duration {
        match self {
            Self::Drm(b) => b.presentation_time(output),
            _ => self.now(),
        }
    }

    /// Whether motion time only moves when told to (headless tests).
    pub fn clock_is_manual(&self) -> bool {
        match self {
            Self::Headless(b) => b.clock_is_manual(),
            Self::Drm(_) | Self::Nested(_) => false,
        }
    }

    /// Moves a manual clock forward.
    pub fn advance_clock(&mut self, by: Duration) {
        match self {
            Self::Headless(b) => b.advance_clock(by),
            Self::Drm(_) | Self::Nested(_) => {}
        }
    }

    /// Asks for a frame on every output as soon as each can take one. An
    /// output whose damage tracker finds nothing changed on it renders
    /// nothing.
    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        match self {
            Self::Headless(b) => b.schedule_frame(handle),
            Self::Drm(b) => b.schedule_frame(handle),
            Self::Nested(b) => b.schedule_frame(handle),
        }
    }

    /// A frame of `output` showed no change: nothing was committed, so
    /// nothing paces the output's next frame. Its next frame comes no
    /// sooner than its next refresh, as if one had been shown: headless,
    /// by its timer anyway; DRM, not before the vblank this one was drawn
    /// for; nested, a refresh of the host later. Without this, while
    /// anything moved, the nested backend drew unchanged frame after
    /// unchanged frame without waiting, and the DRM backend until the
    /// vblank they were drawn for (all the time on an output without a
    /// render budget yet): a busy loop that also ended motions after their
    /// first frame (`crate::motion::unseen`: thirty frames came in well
    /// under a millisecond in a release build).
    pub fn frame_unchanged(&mut self, output: &Output) {
        match self {
            Self::Headless(_) => {}
            Self::Drm(b) => b.frame_unchanged(output),
            Self::Nested(b) => b.frame_unchanged(output),
        }
    }

    /// Whether `output` presents frames now, so that it could show a
    /// motion: plugged in, enabled and powered on (headless, DRM: also the
    /// session active), not suspended by the host (nested). See
    /// `crate::motion::unseen`.
    pub fn output_presents(&self, output: &Output) -> bool {
        match self {
            Self::Headless(b) => b.presents(output),
            Self::Drm(b) => b.output_presents(output),
            Self::Nested(b) => b.output_visible(output),
        }
    }

    /// Whether a frame has been asked for and not produced yet, on any
    /// output.
    pub fn frame_pending(&self) -> bool {
        match self {
            Self::Headless(b) => b.frame_pending(),
            Self::Drm(b) => b.frame_pending(),
            Self::Nested(b) => b.frame_pending(),
        }
    }

    /// The output's render target and the renderer's per-output state.
    pub fn frame_parts(
        &mut self,
        output: &Output,
    ) -> Option<(RenderTarget<'_>, &mut OutputRenderState)> {
        match self {
            Self::Headless(b) => b.frame_parts(output),
            Self::Drm(b) => b.frame_parts(output),
            Self::Nested(b) => b.frame_parts(output),
        }
    }

    /// What the renderer keeps for `output` between frames, read only:
    /// nothing is acquired or released (screen colour samples the last
    /// frame's working image from it, `protocol::screen_colour`).
    pub fn render_state(&self, output: &Output) -> Option<&OutputRenderState> {
        match self {
            Self::Headless(b) => b.render_state(output),
            Self::Drm(b) => b.render_state(output),
            Self::Nested(b) => b.render_state(output),
        }
    }

    /// Makes the next frame of every output paint in full.
    pub fn reset_damage(&mut self) {
        for output in self.outputs() {
            if let Some((_, state)) = self.frame_parts(&output) {
                state.reset_damage();
            }
        }
    }

    /// Tells the backend a frame of `output` was submitted. The backend
    /// answers the frame's presentation feedback when the frame is shown
    /// (headless: at once, `time` and `refresh` are used; DRM: at the page
    /// flip, with the vblank's time).
    pub fn frame_submitted(
        &mut self,
        output: &Output,
        feedback: OutputPresentationFeedback,
        time: Time<Monotonic>,
        refresh: Refresh,
    ) {
        match self {
            Self::Headless(b) => b.frame_submitted(output, feedback, time, refresh),
            Self::Drm(b) => b.frame_submitted(output, feedback, time, refresh),
            Self::Nested(b) => b.frame_submitted(output, feedback, time, refresh),
        }
    }

    /// Reads the last rendered frame of `output` back as RGBA pixels, in
    /// the mode's orientation.
    pub fn read_last_frame(&self, gpu: &GpuDevice, output: &Output) -> anyhow::Result<RgbaImage> {
        match self {
            Self::Headless(b) => b.read_last_frame(gpu, output),
            Self::Drm(b) => b.read_last_frame(output),
            Self::Nested(b) => b.read_last_frame(output),
        }
    }

    /// Why the compositor has to stop with an error, if the backend lost
    /// what it runs on (nested: the host compositor).
    pub fn exit_error(&self) -> Option<&str> {
        match self {
            Self::Nested(b) => b.exit_error(),
            Self::Headless(_) | Self::Drm(_) => None,
        }
    }

    /// The backend and how it presents, for the debug socket.
    pub fn describe(&self) -> serde_json::Value {
        match self {
            Self::Headless(_) => serde_json::json!({ "kind": "headless" }),
            Self::Drm(b) => b.describe(),
            Self::Nested(b) => b.describe(),
        }
    }

    /// Frames handed to `output` so far (the number of the last one).
    pub fn frames_submitted(&self, output: &Output) -> u64 {
        match self {
            Self::Headless(b) => b.frames_submitted(output),
            Self::Drm(b) => b.frames_submitted(output),
            Self::Nested(b) => b.frames_submitted(output),
        }
    }

    /// The number of the last frame that is on `output`'s screen: shown by
    /// a page flip (DRM), or at once (headless), or when the host's
    /// presentation feedback (else its frame callback) says so (nested).
    pub fn frames_presented(&self, output: &Output) -> u64 {
        match self {
            Self::Headless(b) => b.frames_submitted(output),
            Self::Drm(b) => b.frames_presented(output),
            Self::Nested(b) => b.frames_presented(output),
        }
    }

    /// Whether `output` can show anything at all: connected and driven
    /// (headless, DRM), not suspended by the host (nested).
    pub fn output_visible(&self, output: &Output) -> bool {
        match self {
            Self::Headless(b) => b.connected(output),
            Self::Drm(b) => b.output_visible(output),
            Self::Nested(b) => b.output_visible(output),
        }
    }

    /// Whether frame `n` (or a later one) of `output` is on the screen, or
    /// is sure to be the first thing the output shows when it shows
    /// anything again. The session lock sends `locked` once the first
    /// locked frame of every output is.
    ///
    /// - headless, DRM: presented; or the output is unplugged (it gets a
    ///   newly drawn frame when it comes back); or it is powered off (DPMS,
    ///   `crate::output::power`: it shows nothing, and powered on it shows
    ///   a frame drawn anew, a lock frame while locked). On DRM a power-off
    ///   counts once its commit was made (the screen is dark then); one
    ///   still waiting for a flip in flight waits with it.
    /// - nested: presented by the host; or committed while the host has
    ///   the window suspended (the host shows the last committed buffer
    ///   when it shows the window again). A window the host hides without
    ///   saying so waits, like DPMS.
    ///
    /// On DRM only a page-flip event counts (not the flip watchdog's
    /// giving up), and a pipe turned off after failed commits shows black
    /// (`drm::pump::Presentation`).
    pub fn frame_shown(&self, output: &Output, n: u64) -> bool {
        match self {
            Self::Nested(b) => b.frame_shown(output, n),
            Self::Drm(b) => b.frame_shown(output, n),
            Self::Headless(b) => {
                self.frames_presented(output) >= n
                    || !self.output_visible(output)
                    || !b.presents(output)
            }
        }
    }

    /// The last presentation on `output`'s screen, where the backend knows
    /// it: its time (`CLOCK_MONOTONIC`) and vblank sequence. What an
    /// unchanged frame's presentation feedback reports.
    pub fn last_presented(&self, output: &Output) -> Option<(Duration, u64)> {
        match self {
            Self::Drm(b) => b.last_presented(output),
            Self::Headless(_) | Self::Nested(_) => None,
        }
    }

    /// Makes the next frame of every output paint in full and drops what
    /// the renderer keeps from earlier frames (the glass backdrop images),
    /// so nothing drawn before can be read by a later frame. The session
    /// lock calls it when it starts and when it ends.
    pub fn forget_frames(&mut self) {
        match self {
            Self::Headless(b) => b.forget_frames(),
            Self::Drm(b) => b.forget_frames(),
            Self::Nested(b) => b.forget_frames(),
        }
    }

    /// Lets go of what every output keeps only to make later frames
    /// cheaper (`OutputRenderState::trim`: glass pyramids, animation
    /// layers): the card short of memory, `memory trim`.
    pub fn trim(&mut self) {
        match self {
            Self::Headless(b) => b.trim(),
            Self::Drm(b) => b.trim(),
            Self::Nested(b) => b.trim(),
        }
    }

    /// The GPU device `old` was lost: makes a new one for the backend's
    /// GPU, and everything of the backend's that lived on the old one
    /// again on it (images; the next frame of every output paints in full).
    /// See `crate::gpu_loss`.
    pub fn recreate_gpu(&mut self, old: &GpuDevice) -> anyhow::Result<std::sync::Arc<GpuDevice>> {
        match self {
            Self::Headless(b) => {
                let software = old.info.device_type == wgpu::DeviceType::Cpu;
                let gpu = std::sync::Arc::new(GpuDevice::new_headless_bounded(software)?);
                b.replace_gpu(&gpu);
                Ok(gpu)
            }
            Self::Drm(b) => b.recreate_gpu(),
            Self::Nested(b) => b.recreate_gpu(),
        }
    }

    /// The headless backend, if that is what runs.
    pub fn as_headless(&self) -> Option<&HeadlessBackend> {
        match self {
            Self::Headless(b) => Some(b),
            Self::Drm(_) | Self::Nested(_) => None,
        }
    }

    pub fn as_headless_mut(&mut self) -> Option<&mut HeadlessBackend> {
        match self {
            Self::Headless(b) => Some(b),
            Self::Drm(_) | Self::Nested(_) => None,
        }
    }

    // The cursor plane (`crate::cursor_plane`). DRM: the CRTC's cursor
    // plane (`drm::cursor`); headless: only the made-up plane of tests
    // (`Limen::headless_fake_cursor_plane`); nested: none.

    /// Whether `output` has a cursor plane the cursor can be put on (made
    /// on first use).
    pub fn cursor_plane_available(&mut self, output: &Output) -> bool {
        match self {
            Self::Headless(b) => b.cursor_plane_available(output),
            Self::Drm(b) => b.cursor_plane_available(output),
            Self::Nested(_) => false,
        }
    }

    /// What `output`'s cursor plane shows from its next commit on (`None`:
    /// nothing). Refused where the plane cannot show it; then it shows
    /// nothing, and the cursor is to be composed.
    pub fn cursor_plane_show(
        &mut self,
        output: &Output,
        cursor: Option<&crate::cursor_plane::PlaneCursor>,
    ) -> Result<(), crate::cursor_plane::Fallback> {
        match self {
            Self::Headless(b) => b.cursor_plane_show(output, cursor),
            Self::Drm(b) => b.cursor_plane_show(output, cursor),
            Self::Nested(_) => Err(crate::cursor_plane::Fallback::NoPlane),
        }
    }

    /// Commits `output`'s cursor plane alone if what it is to show changed
    /// (no frame was drawn): at once, or once a pending page flip is done.
    pub fn cursor_plane_commit(&mut self, output: &Output) {
        match self {
            Self::Headless(b) => b.cursor_plane_commit(output),
            Self::Drm(b) => b.cursor_plane_commit(output),
            Self::Nested(_) => {}
        }
    }
}
