//! What wakes limen, and what asks it for frames: counters for the debug
//! socket's `wakes` request, by which a session at rest that is not (found in a
//! soak run: limen waking 90 to 1600 times a second after mixed use) says
//! why.
//!
//! - `woke(SOURCE)`: one dispatch of an event source of limen's own (a
//!   timer, the clients' sockets, the debug socket, a backend's events).
//!   `loop` counts the event loop's rounds, whatever woke it.
//! - [`asked`]: a frame asked for ([`crate::state::Limen::mark_changed`],
//!   `schedule_frame`), by the place in limen's code that asked
//!   (`#[track_caller]`).
//! - Per client (`ClientState::activity`): commits, and commits that asked
//!   for a frame callback.
//!
//! The counters only grow; a reader takes two readings and compares them.
//! They cost a mutex each, uncontended (only the event loop's thread counts).

use std::{collections::BTreeMap, panic::Location, sync::Mutex};

use serde_json::{Value, json};

static WOKE: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());
static ASKED: Mutex<BTreeMap<(&'static str, u32), u64>> = Mutex::new(BTreeMap::new());

/// One dispatch of `source`.
pub fn woke(source: &'static str) {
    if let Ok(mut m) = WOKE.lock() {
        *m.entry(source).or_default() += 1;
    }
}

/// A frame asked for by the caller's caller (the function that called the
/// `#[track_caller]` function that calls this).
#[track_caller]
pub fn asked() {
    let at = Location::caller();
    if let Ok(mut m) = ASKED.lock() {
        *m.entry((at.file(), at.line())).or_default() += 1;
    }
}

/// What a client did (`ClientState::activity`).
#[derive(Debug, Default)]
pub struct ClientActivity {
    pub commits: std::sync::atomic::AtomicU64,
    /// Commits with frame callbacks in them.
    pub frame_asks: std::sync::atomic::AtomicU64,
    /// Commits by the surface's role (`xdg_toplevel`, `subsurface`, ...;
    /// `subsurface (sync)` for one whose state waits for its parent).
    by_role: Mutex<BTreeMap<&'static str, u64>>,
}

impl ClientActivity {
    pub fn committed(&self, with_callbacks: bool, role: &'static str) {
        use std::sync::atomic::Ordering::Relaxed;
        self.commits.fetch_add(1, Relaxed);
        if with_callbacks {
            self.frame_asks.fetch_add(1, Relaxed);
        }
        if let Ok(mut m) = self.by_role.lock() {
            *m.entry(role).or_default() += 1;
        }
    }

    pub fn json(&self) -> Value {
        use std::sync::atomic::Ordering::Relaxed;
        let by_role: serde_json::Map<String, Value> = self
            .by_role
            .lock()
            .map(|m| m.iter().map(|(k, v)| ((*k).to_owned(), json!(v))).collect())
            .unwrap_or_default();
        json!({
            "commits": self.commits.load(Relaxed),
            "frame_asks": self.frame_asks.load(Relaxed),
            "by_role": by_role,
        })
    }
}

/// The sources' and the askers' counts so far.
pub fn json() -> Value {
    let woke: serde_json::Map<String, Value> = WOKE
        .lock()
        .map(|m| m.iter().map(|(k, v)| ((*k).to_owned(), json!(v))).collect())
        .unwrap_or_default();
    let asked: serde_json::Map<String, Value> = ASKED
        .lock()
        .map(|m| {
            m.iter()
                .map(|((file, line), v)| (format!("{file}:{line}"), json!(v)))
                .collect()
        })
        .unwrap_or_default();
    json!({ "woke": woke, "frames_asked_by": asked })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[track_caller]
    fn ask() {
        asked();
    }

    #[test]
    fn a_frame_asked_for_is_counted_where_it_was_asked() {
        let line = line!() + 1;
        ask();
        ask();
        let v = json();
        let key = format!("{}:{line}", file!());
        assert!(v["frames_asked_by"][&key].as_u64() >= Some(1), "{v}");
        woke("test-source");
        woke("test-source");
        assert!(json()["woke"]["test-source"].as_u64() >= Some(2));
    }
}
