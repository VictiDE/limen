//! Wayland protocol handlers, on smithay's protocol implementations.
//!
//! - `compositor`: wl_compositor, wl_subcompositor, wl_shm, wl_buffer
//! - `xdg`: xdg_wm_base (toplevels, popups), xdg-decoration
//! - `output`: wl_output with xdg-output, wp_presentation
//!
//! The seat lives in `input::seat`.

mod compositor;
mod output;
mod xdg;
