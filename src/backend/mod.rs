//! Backends: where frames go, and when an output is due a new one.
//!
//! - headless: an offscreen texture and a timer (tests);
//! - drm: a real session; scan-out images that wgpu renders into, page
//!   flips drive [`Limen::output_due`](crate::Limen::output_due). See
//!   `drm/mod.rs` and `docs/drm.md`.

pub mod drm;
pub mod headless;

use std::{fmt, str::FromStr};

use std::time::Duration;

use calloop::LoopHandle;
use smithay::{
    desktop::utils::OutputPresentationFeedback,
    output::Output,
    reexports::wayland_server::backend::GlobalId,
    utils::{Monotonic, Time},
    wayland::presentation::Refresh,
};

use crate::{
    Limen,
    render::{GpuDevice, RenderTarget, capture::RgbaImage, frame::OutputRenderState},
};

pub use drm::{DrmBackend, DrmOptions};
pub use headless::{HeadlessBackend, HeadlessClock, TestInput};

/// The backend chosen on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// Paints into memory; for tests.
    #[default]
    Headless,
    /// A real session on DRM/KMS.
    Drm,
    /// A window inside another compositor. Not implemented yet.
    Nested,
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

/// The running backend.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)] // one per compositor, never moved around
pub enum Backend {
    Headless(HeadlessBackend),
    Drm(DrmBackend),
}

impl Backend {
    /// The output this backend drives. Every backend has one output for now.
    pub fn output(&self) -> &Output {
        match self {
            Self::Headless(b) => b.output(),
            Self::Drm(b) => b.output(),
        }
    }

    /// The wl_output global of the output.
    pub fn output_global(&self) -> Option<&GlobalId> {
        match self {
            Self::Headless(b) => Some(b.output_global()),
            Self::Drm(b) => Some(b.output_global()),
        }
    }

    /// Motion time: a duration since an arbitrary start.
    pub fn now(&self) -> Duration {
        match self {
            Self::Headless(b) => b.now(),
            Self::Drm(b) => b.now(),
        }
    }

    /// Whether motion time only moves when told to (headless tests).
    pub fn clock_is_manual(&self) -> bool {
        match self {
            Self::Headless(b) => b.clock_is_manual(),
            Self::Drm(_) => false,
        }
    }

    /// Moves a manual clock forward.
    pub fn advance_clock(&mut self, by: Duration) {
        match self {
            Self::Headless(b) => b.advance_clock(by),
            Self::Drm(_) => {}
        }
    }

    /// Asks for a frame on the output as soon as the output can take one.
    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        match self {
            Self::Headless(b) => b.schedule_frame(handle),
            Self::Drm(b) => b.schedule_frame(handle),
        }
    }

    /// Whether a frame has been asked for and not produced yet.
    pub fn frame_pending(&self) -> bool {
        match self {
            Self::Headless(b) => b.frame_pending(),
            Self::Drm(b) => b.frame_pending(),
        }
    }

    /// The output's render target and the renderer's per-output state.
    pub fn frame_parts(&mut self) -> (RenderTarget<'_>, &mut OutputRenderState) {
        match self {
            Self::Headless(b) => b.frame_parts(),
            Self::Drm(b) => b.frame_parts(),
        }
    }

    /// Tells the backend a frame was submitted. The backend answers the
    /// frame's presentation feedback when the frame is shown (headless: at
    /// once, `time` and `refresh` are used; DRM: at the page flip, with the
    /// vblank's time).
    pub fn frame_submitted(
        &mut self,
        feedback: OutputPresentationFeedback,
        time: Time<Monotonic>,
        refresh: Refresh,
    ) {
        match self {
            Self::Headless(b) => b.frame_submitted(feedback, time, refresh),
            Self::Drm(b) => b.frame_submitted(feedback, time, refresh),
        }
    }

    /// Reads the last rendered frame back as RGBA pixels.
    pub fn read_last_frame(&self, gpu: &GpuDevice) -> anyhow::Result<RgbaImage> {
        match self {
            Self::Headless(b) => b.read_last_frame(gpu),
            Self::Drm(b) => b.read_last_frame(),
        }
    }

    /// Frames handed to the output so far (the number of the last one).
    pub fn frames_submitted(&self) -> u64 {
        match self {
            Self::Headless(b) => b.frames_submitted(),
            Self::Drm(b) => b.frames_submitted(),
        }
    }

    /// The number of the last frame that is on the screen: shown by a page
    /// flip (DRM), or at once (headless).
    pub fn frames_presented(&self) -> u64 {
        match self {
            Self::Headless(b) => b.frames_submitted(),
            Self::Drm(b) => b.frames_presented(),
        }
    }

    /// Whether the output can show anything at all (it is connected and
    /// driven). The session lock counts an output that cannot as covered.
    pub fn output_visible(&self) -> bool {
        match self {
            Self::Headless(b) => b.connected(),
            Self::Drm(b) => b.output_visible(),
        }
    }

    /// Makes the next frame paint in full and drops what the renderer keeps
    /// from earlier frames (the glass backdrop images), so nothing drawn
    /// before can be read by a later frame. The session lock calls it when
    /// it starts and when it ends.
    pub fn forget_frames(&mut self) {
        match self {
            Self::Headless(b) => b.frame_parts().1.forget(),
            Self::Drm(b) => b.forget_frames(),
        }
    }

    /// The headless backend, if that is what runs.
    pub fn as_headless(&self) -> Option<&HeadlessBackend> {
        match self {
            Self::Headless(b) => Some(b),
            Self::Drm(_) => None,
        }
    }

    pub fn as_headless_mut(&mut self) -> Option<&mut HeadlessBackend> {
        match self {
            Self::Headless(b) => Some(b),
            Self::Drm(_) => None,
        }
    }
}
