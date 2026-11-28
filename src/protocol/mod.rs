//! Wayland protocol handlers, on smithay's protocol implementations.
//!
//! - `compositor`: wl_compositor, wl_subcompositor, wl_shm, wl_buffer
//! - `xdg`: xdg_wm_base (toplevels, popups), xdg-decoration
//! - `output`: wl_output with xdg-output, wp_presentation
//! - `materials`: limen_materials_v1 and ext-background-effect-v1
//!
//! The seat lives in `input::seat`.

mod compositor;
pub mod materials;
mod output;
mod xdg;
