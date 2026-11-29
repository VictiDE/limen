//! The DRM backend: a real session on a virtual terminal.
//!
//! The parts that are pure logic come first, each tested without
//! hardware: scan-out formats and modifiers, mode choice, atomic requests,
//! the swapchain, the frame clock, hotplug, the session state machine and
//! the backend's own keys.

pub mod atomic;
pub mod clock;
pub mod formats;
pub mod hotplug;
pub mod input;
pub mod mode;
pub mod session;
pub mod swapchain;
