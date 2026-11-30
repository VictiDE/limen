//! The card out of memory: what limen does when the GPU has no memory for
//! something limen itself makes (found in a soak run; scaena's rule for its
//! side is `scaena/victi/runtime.md`, "The card out of memory", and this
//! mirrors it).
//!
//! wgpu reports `OutOfMemory` to the error scope of the thread that asked,
//! and hands back an object that is invalid: every later use of it is an
//! error of its own. So nothing the card had no memory for is kept or used:
//!
//! - **A client's buffer** ([`AllocClass::Import`]: the texture an shm
//!   buffer is copied into, a dmabuf's import). The surface keeps the
//!   texture of its last content and is drawn from it; the new buffer is
//!   tried again later ([`BACK_OFF`]). It is not quarantined: the client did
//!   nothing wrong (before, a frame failing for memory left out the
//!   surfaces that had changed, "until they commit again": 537 times in 71 s
//!   in the soak's GPU run).
//! - **Glass captures** ([`AllocClass::Blur`]: the sharp base and the blur
//!   ladder a capture is made in). For [`LEAN_FOR`] after the card last said
//!   no, frames take no capture: glass is drawn without blur or refraction,
//!   its tint over what is behind, with its shape and opacity (lean). The
//!   output's capture images are let go of.
//! - **A frame's own images** ([`AllocClass::Frame`]: the working image).
//!   The frame is tried again at once, lean, after letting go of the
//!   output's glass images; if that fails too, nothing is presented (the
//!   output keeps showing its last frame, never a partial or empty one) and
//!   the next try waits ([`BACK_OFF`]).
//! - **A capture's images** ([`AllocClass::Capture`]: the staging image and
//!   readback buffer of an shm capture, a dmabuf target's import). The
//!   capture fails to its client (`failed`, which it may retry); nothing
//!   invalid is kept for the next one.
//!
//! Said once per episode: `the card is out of memory (WHAT): ...` when the
//! first allocation is refused, `the card has memory again after N s (M
//! refused)` when a frame is drawn whole again. The debug state's
//! `gpu.memory` has the counts.
//!
//! **Tests without a card that runs out.** [`CardMemory::fail_next`] (the
//! debug socket's `test-alloc-fail CLASS N`, only with `LIMEN_TEST_HOOKS=1`)
//! makes the next N allocations of a class report out of memory, after the
//! thing was made, so everything after it is the card's own answer.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

/// How long frames stay lean after the card last refused an allocation.
pub const LEAN_FOR: Duration = Duration::from_secs(30);

/// The waits between tries of what the card had no memory for: a frame
/// that could not be drawn, a client buffer that could not be imported.
/// The last one repeats.
pub const BACK_OFF: [Duration; 4] = [
    Duration::from_millis(100),
    Duration::from_millis(500),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

/// What an allocation is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AllocClass {
    /// A client buffer's texture.
    Import,
    /// A glass capture's images (the blur ladder).
    Blur,
    /// A frame's working image.
    Frame,
    /// A screen capture's staging image, readback buffer or target.
    Capture,
}

impl AllocClass {
    pub const ALL: [AllocClass; 4] = [Self::Import, Self::Blur, Self::Frame, Self::Capture];

    pub fn name(self) -> &'static str {
        match self {
            Self::Import => "import",
            Self::Blur => "blur",
            Self::Frame => "frame",
            Self::Capture => "capture",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.name() == name)
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Runs `f` inside an error scope of out-of-memory errors only (other
/// errors go to the scopes around it); returns its result and whether the
/// card had no memory for what it made.
pub fn catch_oom<R>(device: &wgpu::Device, f: impl FnOnce() -> R) -> (R, bool) {
    let guard = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
    let result = f();
    let error = pollster::block_on(guard.pop());
    (result, error.is_some())
}

/// Whether `errors` say the card had no memory.
pub fn out_of_memory(errors: &[wgpu::Error]) -> bool {
    errors
        .iter()
        .any(|e| matches!(e, wgpu::Error::OutOfMemory { .. }))
}

#[derive(Debug, Default)]
struct Inner {
    /// Test hook: allocations of each class still to fail.
    faults: [u32; 4],
    /// The episode under way: since when, allocations refused in it.
    short_since: Option<Instant>,
    refused_now: u64,
    /// Frames are lean until then.
    lean_until: Option<Instant>,
    /// Whether the last frame looked lean (to notice the change).
    was_lean: bool,
    /// A test fault made the frame being drawn fail (taken by the frame).
    simulated: bool,
    /// The next wait of a frame that could not be drawn.
    frame_backoff: usize,
    /// No frame is tried before then.
    frames_held_until: Option<Instant>,
    /// When something refused is to be tried again (the earliest).
    retry_at: Option<Instant>,
    /// Counts for the debug state and tests.
    episodes: u64,
    refused: [u64; 4],
}

/// The card's memory as limen's own allocations found it (see the module
/// documentation). One per renderer.
#[derive(Debug, Default)]
pub struct CardMemory {
    inner: Mutex<Inner>,
}

impl CardMemory {
    /// Test hook: the next `n` allocations of `class` report out of memory
    /// (0 ends it).
    pub fn fail_next(&self, class: AllocClass, n: u32) {
        self.inner.lock().unwrap().faults[class.index()] = n;
    }

    /// Whether the test hook makes this allocation of `class` fail (and
    /// counts it down).
    pub fn take_fault(&self, class: AllocClass) -> bool {
        let mut inner = self.inner.lock().unwrap();
        let left = &mut inner.faults[class.index()];
        if *left == 0 {
            return false;
        }
        *left -= 1;
        true
    }

    /// Test hook: a fault made the frame under way fail as if the card had
    /// refused its images ([`Self::take_simulated`] tells the frame).
    pub fn simulate(&self) {
        self.inner.lock().unwrap().simulated = true;
    }

    /// Whether a test fault failed the frame under way.
    pub fn take_simulated(&self) -> bool {
        std::mem::take(&mut self.inner.lock().unwrap().simulated)
    }

    /// The card refused an allocation of `class` (`what` says which).
    /// Logged once per episode; frames are lean from now on for
    /// [`LEAN_FOR`].
    pub fn refused(&self, class: AllocClass, what: &str) {
        let mut inner = self.inner.lock().unwrap();
        let now = Instant::now();
        inner.refused[class.index()] += 1;
        inner.refused_now += 1;
        inner.lean_until = Some(now + LEAN_FOR);
        if inner.short_since.is_none() {
            inner.short_since = Some(now);
            inner.episodes += 1;
            tracing::error!(
                class = class.name(),
                "the card is out of memory ({what}): glass is drawn without blur for a while, \
                 a surface whose new buffer cannot be imported keeps its last content, and a \
                 frame that cannot be drawn leaves the last one on the screen; tried again \
                 with back-off"
            );
        } else {
            tracing::debug!(
                class = class.name(),
                "the card is still out of memory ({what})"
            );
        }
    }

    /// Whether frames are to be lean now (no glass captures).
    pub fn lean(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.lean_until.is_some_and(|t| Instant::now() < t)
    }

    /// Whether the card refused something and has not been seen to have
    /// memory again since.
    pub fn short(&self) -> bool {
        self.inner.lock().unwrap().short_since.is_some()
    }

    /// Whether frames went lean or whole since the last call: every output
    /// is then painted again in full, so that no glass is left half drawn
    /// one way and half the other.
    pub fn take_lean_change(&self) -> bool {
        let lean = self.lean();
        let mut inner = self.inner.lock().unwrap();
        let changed = inner.was_lean != lean;
        inner.was_lean = lean;
        changed
    }

    /// A frame was drawn. A whole one (not lean) ends an episode, said
    /// once.
    pub fn frame_drawn(&self, lean: bool) {
        let mut inner = self.inner.lock().unwrap();
        inner.frame_backoff = 0;
        inner.frames_held_until = None;
        if lean {
            return;
        }
        if let Some(since) = inner.short_since.take() {
            tracing::warn!(
                seconds = since.elapsed().as_secs_f64(),
                refused = inner.refused_now,
                "the card has memory again: frames are drawn whole"
            );
            inner.refused_now = 0;
        }
    }

    /// A frame could not be drawn for memory: how long until it is tried
    /// again.
    pub fn frame_failed(&self) -> Duration {
        let mut inner = self.inner.lock().unwrap();
        let wait = BACK_OFF[inner.frame_backoff.min(BACK_OFF.len() - 1)];
        inner.frame_backoff += 1;
        inner.frames_held_until = Some(Instant::now() + wait);
        Self::retry_in(&mut inner, wait);
        wait
    }

    /// Whether frames wait out the back-off of one the card had no memory
    /// for: none is tried before it is over.
    pub fn frames_held(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.frames_held_until.is_some_and(|t| Instant::now() < t)
    }

    /// Something refused is to be tried again in `wait` (a client buffer's
    /// import): [`Self::take_retry`] says when a frame should look.
    pub fn retry_after(&self, wait: Duration) {
        Self::retry_in(&mut self.inner.lock().unwrap(), wait);
    }

    fn retry_in(inner: &mut Inner, wait: Duration) {
        let at = Instant::now() + wait;
        inner.retry_at = Some(inner.retry_at.map_or(at, |t| t.min(at)));
    }

    /// When a frame should be made to try again what was refused, if
    /// anything (taken: asked once).
    pub fn take_retry(&self) -> Option<Instant> {
        self.inner.lock().unwrap().retry_at.take()
    }

    /// The counts, for the debug state.
    pub fn describe(&self) -> serde_json::Value {
        let inner = self.inner.lock().unwrap();
        let refused: serde_json::Map<String, serde_json::Value> = AllocClass::ALL
            .iter()
            .map(|c| (c.name().to_string(), inner.refused[c.index()].into()))
            .collect();
        let faults: serde_json::Map<String, serde_json::Value> = AllocClass::ALL
            .iter()
            .filter(|c| inner.faults[c.index()] > 0)
            .map(|c| (c.name().to_string(), inner.faults[c.index()].into()))
            .collect();
        serde_json::json!({
            "short": inner.short_since.is_some(),
            "lean": inner.lean_until.is_some_and(|t| Instant::now() < t),
            "episodes": inner.episodes,
            "refused": refused,
            "faults": faults,
        })
    }

    /// Tests: frames are whole again from now on (instead of [`LEAN_FOR`]
    /// after the last refusal).
    pub fn end_lean_for_test(&self) {
        self.inner.lock().unwrap().lean_until = None;
    }

    /// Allocations of `class` the card refused so far (tests).
    pub fn refused_count(&self, class: AllocClass) -> u64 {
        self.inner.lock().unwrap().refused[class.index()]
    }
}

/// A surface's client buffer the card had no memory to import: which
/// contents, and when to try again (kept in the surface's data map).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ImportShort {
    pub wanted: super::import::ImportedFrom,
    pub next: Instant,
    pub tries: usize,
}

impl ImportShort {
    /// The wait after the `tries`-th refusal.
    pub fn wait(tries: usize) -> Duration {
        BACK_OFF[tries.saturating_sub(1).min(BACK_OFF.len() - 1)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn faults_count_down_per_class() {
        let m = CardMemory::default();
        m.fail_next(AllocClass::Import, 2);
        assert!(!m.take_fault(AllocClass::Blur));
        assert!(m.take_fault(AllocClass::Import));
        assert!(m.take_fault(AllocClass::Import));
        assert!(!m.take_fault(AllocClass::Import));
        assert_eq!(AllocClass::parse("capture"), Some(AllocClass::Capture));
        assert_eq!(AllocClass::parse("vram"), None);
    }

    #[test]
    fn an_episode_is_lean_until_a_whole_frame() {
        let m = CardMemory::default();
        assert!(!m.lean() && !m.short());
        m.refused(AllocClass::Blur, "a test");
        m.refused(AllocClass::Blur, "a test");
        assert!(m.lean() && m.short());
        assert!(m.take_lean_change());
        assert!(!m.take_lean_change());
        m.frame_drawn(true);
        assert!(m.short(), "a lean frame does not end it");
        m.frame_drawn(false);
        assert!(!m.short());
        assert_eq!(m.describe()["episodes"], 1);
        assert_eq!(m.refused_count(AllocClass::Blur), 2);
    }

    #[test]
    fn frames_back_off() {
        let m = CardMemory::default();
        let waits: Vec<Duration> = (0..6).map(|_| m.frame_failed()).collect();
        assert_eq!(&waits[..4], &BACK_OFF);
        assert_eq!(waits[5], BACK_OFF[3]);
        assert!(m.take_retry().is_some());
        assert!(m.take_retry().is_none());
        m.frame_drawn(false);
        assert_eq!(m.frame_failed(), BACK_OFF[0]);
        assert_eq!(ImportShort::wait(1), BACK_OFF[0]);
        assert_eq!(ImportShort::wait(9), BACK_OFF[3]);
    }
}
