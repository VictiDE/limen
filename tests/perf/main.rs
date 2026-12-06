//! What frames cost, and that damage tracking changes nothing in them.
//!
//! - `scenes.rs`: desktop scenes built with the test window manager (a
//!   wallpaper, windows, a glass bar, glass frames, views, two outputs)
//!   and the change each makes per frame (a blinking cursor, a window under
//!   a spring, a video-like surface, ...);
//! - `bench.rs`: the ignored benchmark over those scenes (see
//!   `docs/performance.md`);
//! - `damage.rs`: the same scenes, small, with every frame checked against
//!   a full repaint, and what damage tracking saves;
//! - `ages.rs`: the same on a simulated swapchain of three images (buffer
//!   ages 2 and 3), and the cases damage tracking must get right there
//!   (failed presents, frames off the swapchain, output changes, hotplug,
//!   resets, animations coming to rest);
//! - `cursor_plane.rs`: pointer motion over a still desktop with the
//!   cursor on a (made-up) cursor plane: no frame, no render, no frame
//!   callback;
//! - `errors.rs`: frames the GPU rejects (`render::errors`): drawn again
//!   without what caused it, never left on the screen stale;
//! - `memory.rs`: the card out of memory for limen's own allocations
//!   (`render::memory`): a client buffer keeps its last content, glass is
//!   drawn without blur, a frame keeps the last one and backs off;
//! - `dark.rs`: monitors powered off: busy clients throttled, limen's loop
//!   near idle, a fresh frame at the wake;
//! - `vram.rs`: limen's GPU memory (`render::accounting`): the glass
//!   ladder without its finest levels unless a blur reads them, the same
//!   picture without them;
//! - `window_fx.rs`: effects over windows at rest, their GPU memory, and
//!   (ignored) their frame time;
//! - `idle.rs`: a still desktop after mixed use (outputs, windows, glass,
//!   gamma, dmabufs, power) leaves the loop as idle as a fresh one, and what
//!   a frame costs in wake-ups of the process's threads (found in a soak run).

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

mod ages;
mod bench;
mod cursor_plane;
mod damage;
mod dark;
mod errors;
mod idle;
mod memory;
mod scenes;
mod vram;
mod window_fx;
