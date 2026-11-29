//! Backends: where frames go, and when an output is due a new one.
//!
//! Only the headless backend exists. The DRM backend will own the session
//! (libseat), the KMS device and its connectors; it will create the GPU device
//! on the render node that matches the KMS device (instead of
//! `GpuDevice::new_headless`), allocate scan-out images that wgpu renders into,
//! and call [`Limen::output_due`](crate::Limen::output_due) from page-flip
//! events instead of a timer.

pub mod headless;

use std::{fmt, str::FromStr};

use std::time::Duration;

use calloop::LoopHandle;
use smithay::{output::Output, reexports::wayland_server::backend::GlobalId};

use crate::{
    Limen,
    render::{RenderTarget, frame::OutputRenderState},
};

pub use headless::{HeadlessBackend, HeadlessClock, TestInput};

/// The backend chosen on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendKind {
    /// Paints into memory; for tests.
    #[default]
    Headless,
    /// A real session on DRM/KMS. Not implemented yet.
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
pub enum Backend {
    Headless(HeadlessBackend),
}

impl Backend {
    /// The output this backend drives. Every backend has one output for now.
    pub fn output(&self) -> &Output {
        match self {
            Self::Headless(b) => b.output(),
        }
    }

    /// The wl_output global of the output.
    pub fn output_global(&self) -> Option<&GlobalId> {
        match self {
            Self::Headless(b) => Some(b.output_global()),
        }
    }

    /// The monitor's make, model and serial number, as its EDID says them
    /// (`None` for what it does not say). The connector name is the
    /// output's `name()`. The headless output reports what limen calls it
    /// and has no serial number; the DRM backend will read the EDID.
    pub fn output_identity(&self) -> [Option<String>; 3] {
        let properties = self.output().physical_properties();
        let known = |s: String| (!s.is_empty() && s != "Unknown").then_some(s);
        let serial = match self {
            Self::Headless(_) => None,
        };
        [known(properties.make), known(properties.model), serial]
    }

    /// Motion time: a duration since an arbitrary start.
    pub fn now(&self) -> Duration {
        match self {
            Self::Headless(b) => b.now(),
        }
    }

    /// Whether motion time only moves when told to (headless tests).
    pub fn clock_is_manual(&self) -> bool {
        match self {
            Self::Headless(b) => b.clock_is_manual(),
        }
    }

    /// Moves a manual clock forward.
    pub fn advance_clock(&mut self, by: Duration) {
        match self {
            Self::Headless(b) => b.advance_clock(by),
        }
    }

    /// Asks for a frame on the output as soon as the output can take one.
    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        match self {
            Self::Headless(b) => b.schedule_frame(handle),
        }
    }

    /// Whether a frame has been asked for and not produced yet.
    pub fn frame_pending(&self) -> bool {
        match self {
            Self::Headless(b) => b.frame_pending(),
        }
    }

    /// The output's render target and the renderer's per-output state.
    pub fn frame_parts(&mut self) -> (RenderTarget<'_>, &mut OutputRenderState) {
        match self {
            Self::Headless(b) => b.frame_parts(),
        }
    }

    /// Tells the backend a frame was submitted. Returns the presentation
    /// sequence number of that frame.
    pub fn frame_submitted(&mut self) -> u64 {
        match self {
            Self::Headless(b) => b.frame_submitted(),
        }
    }

    /// The headless backend, if that is what runs.
    pub fn as_headless(&self) -> Option<&HeadlessBackend> {
        match self {
            Self::Headless(b) => Some(b),
        }
    }
}
