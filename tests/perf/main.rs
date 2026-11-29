//! What frames cost, and that damage tracking changes nothing in them.
//!
//! - `scenes.rs`: desktop scenes built with the test window manager (a
//!   wallpaper, windows, a glass bar, glass frames, views, two outputs)
//!   and the change each makes per frame (a blinking cursor, a window under
//!   a spring, a video-like surface, ...);
//! - `bench.rs`: the ignored benchmark over those scenes (see
//!   `docs/performance.md`).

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

mod bench;
mod scenes;
