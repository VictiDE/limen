//! limen's own memory over a long session (`docs/memory.md`): windows
//! opened and closed and outputs plugged in and out, again and again, on a
//! headless compositor in this test process. After a warm-up (every kind
//! of window and output seen once), the bytes Rust holds
//! (`heap::CountingAlloc`, installed below as this binary's allocator; the
//! Vulkan driver's own memory apart), malloc's blocks in use, the
//! renderer's GPU objects, the clients' objects and the descriptors must
//! stay where they were.
//!
//! The only test of this binary besides `support`'s own quick ones, which
//! are over before the warm-up is: nothing else allocates in the process
//! meanwhile. `LIMEN_MEMORY_CYCLES=N` runs N cycles after the warm-up
//! (default 200); `LIMEN_MEMORY_TRACE=1` says where what Rust still holds
//! after them was allocated (slow).

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../support/mod.rs"]
mod support;
// The compositor is watched as in every target (`support::watchdog`); the
// watchdog's own test is left out of this one, which must be alone.

mod cycles;
mod trace;

/// Counts what Rust holds (`limen::heap::rust_live`), and traces it with
/// `LIMEN_MEMORY_TRACE=1` (`trace`).
#[global_allocator]
static ALLOCATOR: trace::Traced = trace::Traced;
