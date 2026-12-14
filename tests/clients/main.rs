//! The client-facing protocols, driven by Wayland clients inside the test
//! (`client.rs`) against a headless compositor: surface extras (viewports,
//! fractional scale, buffer transforms, input regions, single-pixel buffers,
//! alpha, content type, tearing, subsurfaces), the cursor, layer-shell
//! arrangement, popups, the seat
//! (selections, drag and drop, pointer constraints, input methods), shell
//! extras, security contexts, gamma control (night light), the screen's
//! colours and Xwayland.
//!
//! Pictures land in `target/scenarios/`.

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../support/mod.rs"]
mod support;
// The watchdog's own test, so that this target is shown to be watched too.
#[path = "../scenarios/watchdog.rs"]
mod watchdog;

mod client;
mod config;
mod cursor;
mod cursor_plane;
mod exclusive_keyboard;
mod gamma;
mod layer;
mod lock;
mod lock_attack;
mod look_keyboard;
mod material_shader;
mod output_management;
mod output_power;
mod outputs;
mod pointer_rate;
mod popup;
mod proposals;
mod screen_colour;
mod seat;
mod shell;
mod surface;
mod taskbars;
mod wm;
mod xwayland;

/// B, G, R, A of an opaque `rrggbb`.
pub fn bgra(rgb: u32) -> [u8; 4] {
    [rgb as u8, (rgb >> 8) as u8, (rgb >> 16) as u8, 255]
}

/// R, G, B of `rrggbb`, as the frame has it.
pub fn rgb(rgb: u32) -> [u8; 3] {
    [(rgb >> 16) as u8, (rgb >> 8) as u8, rgb as u8]
}
