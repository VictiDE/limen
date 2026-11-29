//! Wayland protocol handlers, on smithay's protocol implementations and the
//! generated `limen-protocols` bindings.
//!
//! - `compositor`: wl_compositor, wl_subcompositor, wl_shm, wl_buffer
//! - `xdg`: xdg_wm_base (toplevels, popups), xdg-decoration
//! - `output`: wl_output with xdg-output, wp_presentation
//! - `layer`: wlr-layer-shell
//! - [`wm`]: `limen_window_management_v1`, the window manager
//! - [`materials`]: `limen_materials_v1` and `ext-background-effect-v1`
//! - [`activation`]: `xdg-activation-v1`, reported to the window manager
//!
//! The seat lives in `input::seat`.

pub mod activation;
mod compositor;
mod layer;
pub mod materials;
mod output;
pub mod wm;
mod xdg;
