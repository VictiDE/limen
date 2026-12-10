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
//! - Per client (`ClientState::activity`): commits, commits that asked
//!   for a frame callback, and the pointer events limen sent it.
//! - [`count`]: how often something was done (`input-events`, `hit-tests`,
//!   `wm-updates`, ...), and [`timed`]: the time the event loop's thread
//!   spent in a stage (`input`, `after-dispatch`, `frame`), so that what
//!   handling input costs reads apart from what drawing costs.
//!
//! The counters only grow; a reader takes two readings and compares them.
//! They cost a mutex each, uncontended (only the event loop's thread counts).

use std::{collections::BTreeMap, panic::Location, sync::Mutex};

use serde_json::{Value, json};

static WOKE: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());
static ASKED: Mutex<BTreeMap<(&'static str, u32), u64>> = Mutex::new(BTreeMap::new());
static COUNTS: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());
/// Nanoseconds by stage.
static SPENT: Mutex<BTreeMap<&'static str, u64>> = Mutex::new(BTreeMap::new());

/// `n` more of `what`.
pub fn count(what: &'static str, n: u64) {
    if let Ok(mut m) = COUNTS.lock() {
        *m.entry(what).or_default() += n;
    }
}

/// The time from now until the guard is dropped, added to `stage`. Wall
/// time of the event loop's thread: on a loaded machine it includes what
/// the thread waited for the CPU.
pub fn timed(stage: &'static str) -> Timed {
    Timed(stage, std::time::Instant::now())
}

/// See [`timed`].
pub struct Timed(&'static str, std::time::Instant);

impl Drop for Timed {
    fn drop(&mut self) {
        let ns = self.1.elapsed().as_nanos() as u64;
        if let Ok(mut m) = SPENT.lock() {
            *m.entry(self.0).or_default() += ns;
        }
        SPENT_HERE.with_borrow_mut(|m| *m.entry(self.0).or_default() += ns);
    }
}

/// The milliseconds this thread spent in `stage` ([`timed`]) so far: in
/// tests, where several compositors run at once in one process, each on its
/// test's thread, the time of one of them (the `spent_ms` of [`json`] is
/// the process's).
pub fn spent_here_ms(stage: &str) -> f64 {
    SPENT_HERE.with_borrow(|m| m.get(stage).copied().unwrap_or(0)) as f64 / 1e6
}

thread_local! {
    /// [`SPENT`], of this thread alone.
    static SPENT_HERE: std::cell::RefCell<BTreeMap<&'static str, u64>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };

    /// A source other than the input devices' woke the loop since the last
    /// [`take_other_woke`]. The event loop's thread's own: every source runs
    /// on it, and in tests each compositor's loop runs on its test's thread.
    static OTHER_WOKE: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// The input devices' sources: a dispatch woken only by them may be one of
/// pointer motion alone (`Limen::after_dispatch`).
const INPUT_SOURCES: &[&str] = &["loop", "drm-libinput", "test-feed"];

/// Whether a source other than the input devices' woke the loop since the
/// last call.
pub fn take_other_woke() -> bool {
    OTHER_WOKE.replace(false)
}

/// One dispatch of `source`.
pub fn woke(source: &'static str) {
    if !INPUT_SOURCES.contains(&source) {
        OTHER_WOKE.set(true);
    }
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
    /// Pointer events sent to it (`wl_pointer` motion, button, axis and
    /// frame; relative motion), and positions told to its pointer watches.
    pub pointer_events: std::sync::atomic::AtomicU64,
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
            "pointer_events": self.pointer_events.load(Relaxed),
            "by_role": by_role,
        })
    }
}

/// `n` pointer events sent to the client of `surface` (`ClientActivity`).
pub fn pointer_sent(
    surface: Option<&smithay::reexports::wayland_server::protocol::wl_surface::WlSurface>,
    n: u64,
) {
    use smithay::reexports::wayland_server::Resource;
    if let Some(client) = surface.and_then(|s| s.client()) {
        pointer_sent_to(&client, n);
    }
}

/// `n` pointer events sent to `client` (`ClientActivity`).
pub fn pointer_sent_to(client: &smithay::reexports::wayland_server::Client, n: u64) {
    if let Some(data) = client.get_data::<crate::state::ClientState>() {
        data.activity
            .pointer_events
            .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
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
    let counts: serde_json::Map<String, Value> = COUNTS
        .lock()
        .map(|m| m.iter().map(|(k, v)| ((*k).to_owned(), json!(v))).collect())
        .unwrap_or_default();
    let spent: serde_json::Map<String, Value> = SPENT
        .lock()
        .map(|m| {
            m.iter()
                .map(|(k, v)| ((*k).to_owned(), json!(*v as f64 / 1e6)))
                .collect()
        })
        .unwrap_or_default();
    json!({ "woke": woke, "frames_asked_by": asked, "counts": counts, "spent_ms": spent })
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
