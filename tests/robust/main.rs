//! limen against misbehaving clients: a fuzzer that speaks real Wayland
//! (`client.rs`, `wire.rs`, `gen.rs`) to a headless compositor in the test
//! process, with oracles (`session.rs`): no panic, no turn of the loop
//! longer than a bound, everything a client made gone after it went, only
//! errors the protocols define, other clients answered and their pixels
//! unchanged. The regression tests of what it found are in `regress.rs`,
//! the resource limits in `limits.rs`, the window manager's socket in
//! `privileged.rs`, malformed wire data in `malformed.rs`, outputs that
//! come and go (nothing of an unplugged one held) in `outputs.rs`, frame
//! callbacks and registries a client cannot destroy itself in
//! `callbacks.rs`.
//!
//! `LIMEN_FUZZ_SECONDS=600` fuzzes for that long instead of the quick fixed
//! seeds (`LIMEN_FUZZ_SEED` picks the first seed, `LIMEN_FUZZ_STEPS` the
//! steps per client).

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

mod callbacks;
mod client;
mod fuzz;
mod generator;
mod limits;
mod malformed;
mod outputs;
mod privileged;
mod proto;
mod regress;
mod rng;
mod session;
mod wire;
