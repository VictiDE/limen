//! The DRM backend: a real session on a virtual terminal.
//!
//! - Pure logic, tested without hardware: scan-out formats and modifiers,
//!   mode choice, atomic requests, the swapchain, the frame clock, hotplug,
//!   the session state machine and the backend's own keys.
//! - The GPU side: the Vulkan device that drives the card (`gpu.rs`),
//!   scan-out images allocated by Vulkan or GBM and wrapped for wgpu
//!   (`alloc.rs`), sync files (`sync.rs`), reading images back
//!   (`readback.rs`).
//! - The KMS side: reading the device, framebuffers, commits (`kms.rs`),
//!   and `--drm-probe` (`probe.rs`).

pub mod alloc;
pub mod atomic;
pub mod clock;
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
