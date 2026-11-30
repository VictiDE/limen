//! The frame pump's decisions, apart from the card: when a failed commit is
//! tried again, when `IN_FENCE_FD` is used, what a frame's render time is
//! and when the next frame starts, and which frame is known to be on the
//! screen. The backend (`mod.rs`) calls these at the same points it talks
//! to KMS; the tests below drive them with a fake display (vblanks, commit
//! results, GPU times), which is how the glue is tested without a monitor.
//!
//! - A failed commit or rebuild is tried again after [`retry_delay`] (one
//!   refresh, doubling, at most [`RETRY_CAP`]), for as long as it fails:
//!   a still desktop otherwise kept the old picture, also the
//!   session's picture after a lock began.
//! - [`Fences`]: a commit refused with a fence that is taken without one
//!   turns fences off for a while, not for good (one flip
//!   refused around a VT switch made every later frame wait for the GPU on
//!   the main loop), and a resume tries them again at once.
//! - [`account_flip`]: a frame's time is from the start of drawing until
//!   the GPU finished it (the sync file's signal time, or the CPU wait's
//!   end), never until its page flip (the flip time made every
//!   sample about one refresh long, so frames were never drawn late).
//! - [`Presentation`]: only a page-flip event shows that a commit is on the
//!   screen; the flip watchdog's "going on without it" does not, and the
//!   session lock asks this (`Backend::frame_shown`). A pipe limen turned
//!   off (commits failing, or powered off) shows black: covered.
//! - [`early_flip_wait`]: a flip event less than half a refresh after the
//!   previous one (drivers that deliver vblanks early, as niri found) does
//!   not start the next frame before the refresh is over.

use std::time::Duration;

use super::clock::{FrameClock, RenderBudget};

/// The longest wait before a failed commit is tried again.
pub const RETRY_CAP: Duration = Duration::from_secs(1);

/// How long after the `failures`-th failed commit in a row the next try
/// is made: one refresh `interval`, doubling with each failure, at most
/// [`RETRY_CAP`].
pub fn retry_delay(failures: u32, interval: Duration) -> Duration {
    let factor = 1u32 << failures.saturating_sub(1).min(16);
    interval.saturating_mul(factor).min(RETRY_CAP)
}

/// Commits made without a fence after a fence was refused, the first time.
pub const FIRST_SUSPENSION: u32 = 120;
/// At most (doubling each time fences are refused again).
pub const MAX_SUSPENSION: u32 = 7680;

/// Whether an output's commits carry the frame's sync file as the plane's
/// `IN_FENCE_FD`, or wait for the GPU on the CPU first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fences {
    /// The plane has `IN_FENCE_FD` and sync files can be made.
    possible: bool,
    /// Commits still to make without a fence.
    suspended: u32,
    /// The length of the last suspension.
    last: u32,
    /// Commits refused with a fence and taken without one.
    pub refusals: u64,
}

impl Fences {
    pub fn new(possible: bool) -> Self {
        Self {
            possible,
            suspended: 0,
            last: 0,
            refusals: 0,
        }
    }

    pub fn possible(&self) -> bool {
        self.possible
    }

    /// Whether the next commit carries a fence.
    pub fn use_fence(&self) -> bool {
        self.possible && self.suspended == 0
    }

    /// A commit with a fence was refused and the same one without a fence
    /// was taken: no fences for a while ([`FIRST_SUSPENSION`] commits,
    /// twice as many each time this happens again). Returns how many.
    pub fn refused(&mut self) -> u32 {
        self.refusals += 1;
        self.last = if self.last == 0 {
            FIRST_SUSPENSION
        } else {
            (self.last * 2).min(MAX_SUSPENSION)
        };
        self.suspended = self.last;
        self.suspended
    }

    /// A commit was made. Returns true when fences are to be tried again
    /// with the next one.
    pub fn committed(&mut self) -> bool {
        if self.suspended == 0 {
            return false;
        }
        self.suspended -= 1;
        self.suspended == 0
    }

    /// The session is active again (another master had the card): fences
    /// are tried again with the next commit.
    pub fn resume(&mut self) {
        self.suspended = 0;
    }
}

/// The frame being drawn or waiting for its flip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drawing {
    /// When drawing began (`CLOCK_MONOTONIC`).
    pub started: Duration,
    /// The vblank it was drawn for, if one was predicted.
    pub aimed: Option<Duration>,
    /// When the GPU finished it, once known.
    pub gpu_done: Option<Duration>,
}

/// When the next frame of an output starts: as late as its budget allows
/// before the next vblank; `None` for now (no budget yet, it does not
/// fit, or frames are drawn at once).
pub fn start_at(
    clock: &FrameClock,
    budget: &RenderBudget,
    now: Duration,
    at_once: bool,
) -> Option<Duration> {
    if at_once {
        return None;
    }
    budget
        .budget()
        .and_then(|budget| clock.render_deadline(now, budget))
}

/// How long the next frame of an output waits after one that showed no
/// change (and so was not committed, and no flip will pace the next): until
/// the vblank it was drawn for, so that unchanged frames come at most once
/// a refresh; one refresh when no vblank was predicted (also with variable
/// refresh past an interval, where a frame aims at no vblank:
/// `FrameClock::aim`). Without the wait,
/// a motion that showed nothing (or an idle output while another one
/// shows a motion) drew frame after frame until that vblank, every one
/// sampled at the same time and unchanged (`Backend::frame_unchanged`).
pub fn unchanged_wait(aimed: Option<Duration>, interval: Duration, now: Duration) -> Duration {
    match aimed {
        Some(vblank) => vblank.saturating_sub(now),
        None => interval,
    }
}

/// After a flip event at `this`, how long the next frame waits when the
/// event came less than half a refresh `interval` after the previous one
/// at `previous` (a driver delivering vblanks early): until a refresh after
/// the previous one. `None`: it does not wait. (niri's `VBlankThrottle`
/// rule, behaviour only.)
pub fn early_flip_wait(
    previous: Option<Duration>,
    this: Duration,
    interval: Duration,
) -> Option<Duration> {
    let previous = previous?;
    let passed = this.saturating_sub(previous);
    (passed < interval / 2).then(|| interval - passed)
}

/// A page flip showed `drawing`'s frame at `flip`: its render time goes
/// into the budget (when the GPU time is known; a frame without one is no
/// sample), and the margin follows whether it made the vblank it aimed
/// for.
pub fn account_flip(
    budget: &mut RenderBudget,
    interval: Duration,
    drawing: Drawing,
    flip: Duration,
) {
    // A time before the frame began is not this frame's (a sync file of an
    // already signalled stub fence carries the stub's old stamp).
    if let Some(done) = drawing.gpu_done.filter(|d| *d >= drawing.started) {
        budget.record(done - drawing.started);
    }
    match drawing.aimed {
        Some(aimed) if flip > aimed + interval / 2 => budget.missed(interval),
        Some(_) => budget.made_it(),
        None => {}
    }
}

/// Which commits of an output are known to be on the screen.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Presentation {
    /// Commits made (the number of the last one).
    pub commits: u64,
    /// The last commit a page-flip event showed.
    pub flipped: u64,
    /// The last commit taken for shown: flipped, or given up waiting for
    /// (the flip watchdog). What frames are scheduled by, not proof.
    pub assumed: u64,
    /// The pipe was turned off (after commits kept failing, or powered
    /// off): the screen is black, whatever was committed.
    pub blanked: bool,
    /// Flip events that came less than half a refresh after the previous
    /// one ([`early_flip_wait`]).
    pub early_flips: u64,
}

impl Presentation {
    /// A commit was made; returns its number.
    pub fn committed(&mut self) -> u64 {
        self.commits += 1;
        self.blanked = false;
        self.commits
    }

    /// A page-flip event of the commit pending.
    pub fn flip_event(&mut self) {
        self.flipped = self.commits;
        self.assumed = self.commits;
    }

    /// The flip watchdog gave up waiting for the pending commit's event.
    pub fn flip_timed_out(&mut self) {
        self.assumed = self.commits;
    }

    /// Whether commit `n` (or a later one) is surely on the screen, or the
    /// screen is surely black: what the session lock waits for before it
    /// says `locked`.
    pub fn shown(&self, n: u64) -> bool {
        self.flipped >= n || self.blanked
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::drm::session::OutputMachine;

    fn us(us: u64) -> Duration {
        Duration::from_micros(us)
    }

    #[test]
    fn a_gpu_time_before_the_frame_is_no_sample() {
        let mut budget = RenderBudget::default();
        let interval = us(16_667);
        for _ in 0..20 {
            account_flip(
                &mut budget,
                interval,
                Drawing {
                    started: us(1_000_000),
                    aimed: None,
                    // lavapipe's sync files: a stub fence stamped at boot.
                    gpu_done: Some(us(2_347)),
                },
                us(1_016_000),
            );
        }
        assert_eq!(budget.budget(), None, "no samples");
    }

    #[test]
    fn retries_wait_longer_each_time_up_to_a_second() {
        let interval = us(16_667);
        assert_eq!(retry_delay(1, interval), interval);
        assert_eq!(retry_delay(2, interval), interval * 2);
        assert_eq!(retry_delay(3, interval), interval * 4);
        assert_eq!(retry_delay(10, interval), RETRY_CAP);
        assert_eq!(retry_delay(u32::MAX, interval), RETRY_CAP);
    }

    /// A fake display for one output: vblanks every `interval`, commits
    /// that fail on demand, and the backend's sequence of calls (as in
    /// `DrmBackend::begin_frame`, `frame_submitted`, the retry timer and
    /// `flipped`).
    struct FakeDisplay {
        machine: OutputMachine,
        presentation: Presentation,
        /// Results of the next commits (`true`: taken); then all taken.
        results: Vec<bool>,
        /// What the screen shows: the commit number.
        on_screen: u64,
        retry_at: Option<Duration>,
        now: Duration,
        interval: Duration,
    }

    impl FakeDisplay {
        fn new() -> Self {
            Self {
                machine: OutputMachine::new(true, true),
                presentation: Presentation::default(),
                results: Vec::new(),
                on_screen: 0,
                retry_at: None,
                now: us(1_000_000),
                interval: us(16_667),
            }
        }

        /// The output is woken (`wake`): draws and commits if it should.
        fn wake(&mut self) {
            if !self.machine.should_render() {
                return;
            }
            self.machine.begin_frame();
            let taken = if self.results.is_empty() {
                true
            } else {
                self.results.remove(0)
            };
            if taken {
                self.machine.committed();
                self.presentation.committed();
            } else {
                self.machine.commit_failed();
                self.retry_at = Some(self.now + retry_delay(self.machine.failures, self.interval));
            }
        }

        /// Time goes on to `until`: retry timers fire, flips complete at
        /// the next vblank.
        fn run(&mut self, until: Duration) {
            while self.now < until {
                self.now += self.interval;
                if self.machine.flip_pending {
                    self.machine.flip_done();
                    self.presentation.flip_event();
                    self.on_screen = self.presentation.commits;
                    self.wake();
                }
                if self.retry_at.is_some_and(|t| t <= self.now) {
                    self.retry_at = None;
                    self.machine.retry_due();
                    self.wake();
                }
            }
        }
    }

    #[test]
    fn a_failed_commit_on_a_still_desktop_is_retried_until_shown() {
        // The lock begins (one frame asked for, nothing else
        // moves) and its first commit fails. Before, nothing asked again
        // and the session's picture stayed on the screen.
        let mut d = FakeDisplay::new();
        d.wake();
        d.run(d.now + us(100_000));
        let session_picture = d.on_screen;
        assert!(session_picture > 0);
        // The lock's first frame: commits + 1.
        let first_locked = d.presentation.commits + 1;
        d.results = vec![false, false, false, false, true];
        d.machine.request_frame();
        d.wake();
        assert!(
            !d.presentation.shown(first_locked),
            "not shown while failing"
        );
        d.run(d.now + Duration::from_secs(3));
        assert!(d.presentation.shown(first_locked), "retried until shown");
        assert!(d.on_screen >= first_locked);
        assert_eq!(d.machine.failures, 0);
    }

    #[test]
    fn retries_go_on_beyond_the_failure_count_at_a_slow_pace() {
        let mut d = FakeDisplay::new();
        d.results = vec![false; 40];
        d.wake();
        d.run(d.now + Duration::from_secs(10));
        // Every try was made (none given up), no more than one a second
        // once the waits reached the cap.
        assert!(d.results.len() < 40 - 10, "{} left", d.results.len());
        d.run(d.now + Duration::from_secs(40));
        assert!(d.results.is_empty());
        assert!(d.presentation.commits >= 1);
    }

    #[test]
    fn a_refused_fence_is_tried_again_later_and_after_a_resume() {
        // One flip refused with a fence around a VT switch.
        let mut f = Fences::new(true);
        assert!(f.use_fence());
        assert_eq!(f.refused(), FIRST_SUSPENSION);
        let mut back = false;
        for _ in 0..FIRST_SUSPENSION {
            assert!(!f.use_fence());
            back = f.committed();
        }
        assert!(back && f.use_fence(), "fences come back");
        // Refused again: a longer pause, but never for good.
        assert_eq!(f.refused(), FIRST_SUSPENSION * 2);
        for _ in 0..20 {
            f.refused();
        }
        assert_eq!(f.refused(), MAX_SUSPENSION);
        // A resume tries them at once.
        f.resume();
        assert!(f.use_fence());
        assert!(!Fences::new(false).use_fence());
    }

    #[test]
    fn only_a_page_flip_shows_a_frame_to_the_lock() {
        let mut p = Presentation::default();
        let n = p.commits + 1;
        assert!(!p.shown(n));
        p.committed();
        assert!(!p.shown(n), "committed is not shown");
        p.flip_timed_out();
        assert!(!p.shown(n), "the watchdog's guess is not proof");
        assert_eq!(p.assumed, n);
        p.flip_event();
        assert!(p.shown(n));
        // A pipe turned off after failures shows black: covered.
        let mut p = Presentation {
            blanked: true,
            ..Default::default()
        };
        assert!(p.shown(1));
        p.committed();
        assert!(!p.shown(1), "a new commit is not shown yet");
    }

    /// The render loop of one output on a fake display: every frame asked
    /// for right after the last flip (an animation), started when
    /// [`start_at`] says, taking `render(frame)` on the GPU; its flip at
    /// the first vblank after the GPU finished (and the commit, 0.2 ms
    /// after the start of drawing). Returns, per frame, (start, vblank
    /// aimed for, flip).
    fn animate(
        frames: usize,
        render: impl Fn(usize) -> Duration,
        measure_until_flip: bool,
    ) -> (Vec<(Duration, Option<Duration>, Duration)>, RenderBudget) {
        let interval = us(16_667);
        let mut clock = FrameClock::new(60_000);
        let mut budget = RenderBudget::default();
        let mut vblank = us(1_000_000);
        clock.presented(vblank, 0);
        let mut sequence = 0u32;
        let mut out = Vec::new();
        let mut now = vblank + us(300);
        for frame in 0..frames {
            let start = start_at(&clock, &budget, now, false).unwrap_or(now);
            let aimed = clock.next_vblank(start);
            let done = start + render(frame);
            let committed = start + us(200);
            let ready = done.max(committed);
            while vblank < ready {
                vblank += interval;
                sequence += 1;
            }
            let flip = vblank;
            clock.presented(flip, sequence);
            let gpu_done = if measure_until_flip { flip } else { done };
            account_flip(
                &mut budget,
                interval,
                Drawing {
                    started: start,
                    aimed,
                    gpu_done: Some(gpu_done),
                },
                flip,
            );
            out.push((start, aimed, flip));
            now = flip + us(300);
        }
        (out, budget)
    }

    #[test]
    fn frames_start_late_and_make_their_vblank() {
        // 2 ms of GPU work a frame at 60 Hz: once measured, a frame starts
        // about the budget (2 ms plus the margin) before its vblank, not at
        // once after the flip, and every one makes the vblank it aims for.
        let (frames, budget) = animate(60, |_| us(2_000), false);
        let late: Vec<_> = frames.iter().skip(12).collect();
        for (start, aimed, flip) in &late {
            let aimed = aimed.expect("a vblank is predicted");
            assert_eq!(*flip, aimed, "made its vblank");
            let before = aimed - *start;
            assert!(
                before < us(6_000),
                "started {before:?} before the vblank (budget {:?})",
                budget.budget()
            );
        }
        assert_eq!(budget.missed, 0);
    }

    #[test]
    fn a_frame_slower_than_the_estimate_misses_at_most_once() {
        // 2 ms, then 3.5 ms (beyond the estimate, within the margin): no
        // miss. Then 9 ms, beyond estimate and margin: one frame misses,
        // the budget grows, and no frame misses again.
        let render = |f: usize| match f {
            0..30 => us(2_000),
            30..50 => us(3_500),
            _ => us(9_000),
        };
        let (frames, budget) = animate(120, render, false);
        let missed: Vec<usize> = frames
            .iter()
            .enumerate()
            .skip(12)
            .filter(|(_, (_, aimed, flip))| aimed.is_some_and(|a| *flip > a))
            .map(|(i, _)| i)
            .collect();
        assert!(missed.iter().all(|&i| i >= 50), "{missed:?}");
        assert!(missed.len() <= 1, "missed {missed:?}");
        assert!(budget.budget().unwrap() >= us(9_000));
        // Still drawn late, not at once.
        let (start, aimed, _) = frames[110];
        assert!(aimed.unwrap() - start < us(16_000));
    }

    #[test]
    fn measured_until_the_flip_frames_never_start_late() {
        // The measurement that kept late frames from engaging: a frame's time taken until its flip
        // is about a refresh, the budget never fits before the next vblank,
        // and every frame is drawn at once after the flip.
        let (frames, budget) = animate(60, |_| us(2_000), true);
        assert!(budget.budget().unwrap() > us(16_000));
        for (start, aimed, _) in frames.iter().skip(12) {
            assert!(aimed.unwrap() - *start > us(16_000), "drawn at once");
        }
    }

    #[test]
    fn an_early_flip_event_holds_the_next_frame_back() {
        let ms = Duration::from_millis;
        let interval = us(16_667);
        assert_eq!(early_flip_wait(None, ms(100), interval), None);
        assert_eq!(early_flip_wait(Some(ms(100)), ms(116), interval), None);
        assert_eq!(
            early_flip_wait(Some(ms(100)), ms(103), interval),
            Some(interval - ms(3))
        );
        // A stamp before the previous one (taken as now by the clock first).
        assert_eq!(
            early_flip_wait(Some(ms(100)), ms(90), interval),
            Some(interval)
        );
        assert_eq!(early_flip_wait(Some(ms(100)), ms(109), interval), None);
    }

    /// A display with variable refresh: a commit ready at `t` is shown at
    /// the later of `t` and the last refresh plus the mode's interval (the
    /// fastest the monitor goes); with a fixed rate, at the next vblank.
    /// Content (a game) makes a frame every `period`; each is drawn when
    /// [`start_at`] says, taking 1 ms. Returns the flip times.
    fn content_flips(vrr: bool, period: Duration, frames: usize) -> Vec<Duration> {
        let mut clock = FrameClock::new(144_000);
        let interval = clock.nominal_interval();
        clock.set_vrr(vrr);
        let mut budget = RenderBudget::default();
        let mut last_flip = us(1_000_000);
        let mut sequence = 0u32;
        clock.presented(last_flip, sequence);
        let mut flips = Vec::new();
        for frame in 1..=frames {
            let ready_at = us(1_000_000) + period * frame as u32;
            let now = ready_at.max(last_flip + us(100));
            let start = start_at(&clock, &budget, now, false).unwrap_or(now);
            let aimed = clock.aim(start);
            let done = start + us(1_000);
            let flip = if vrr {
                done.max(last_flip + interval)
            } else {
                let mut v = last_flip;
                while v < done {
                    v += interval;
                }
                v
            };
            sequence += if vrr {
                1
            } else {
                ((flip - last_flip).as_micros() / interval.as_micros()) as u32
            };
            clock.presented(flip, sequence);
            account_flip(
                &mut budget,
                interval,
                Drawing {
                    started: start,
                    aimed,
                    gpu_done: Some(done),
                },
                flip,
            );
            flips.push(flip);
            last_flip = flip;
        }
        flips
    }

    /// 90 fps content on a 144 Hz monitor: with variable refresh every
    /// frame is shown 11.1 ms after the one before (the content's pace,
    /// drawn at once); with a fixed rate the intervals are 6.9 or 13.9 ms
    /// (judder). 200 fps content is held to 144 Hz either way.
    #[test]
    fn variable_refresh_follows_the_content_and_never_outruns_the_monitor() {
        let interval = FrameClock::new(144_000).nominal_interval();
        let game = us(11_111);
        let gaps = |flips: &[Duration]| -> Vec<Duration> {
            flips.windows(2).map(|w| w[1] - w[0]).collect()
        };
        let vrr = gaps(&content_flips(true, game, 60));
        for gap in &vrr[10..] {
            assert!(
                gap.abs_diff(game) < us(200),
                "VRR shows a 90 fps frame {gap:?} after the last"
            );
        }
        let fixed = gaps(&content_flips(false, game, 60));
        assert!(
            fixed[10..].iter().any(|g| g.abs_diff(interval) < us(50))
                && fixed[10..]
                    .iter()
                    .any(|g| g.abs_diff(interval * 2) < us(50)),
            "a fixed rate quantizes: {fixed:?}"
        );
        // Faster than the monitor: never two refreshes within an interval.
        for gap in gaps(&content_flips(true, us(5_000), 60)) {
            assert!(gap >= interval, "{gap:?} < {interval:?}");
        }
    }

    /// On-demand variable refresh (`vrr = "fullscreen"`) over a run of
    /// flips, against a property table: `VRR_ENABLED` is in a flip only
    /// when it changes, the table follows each commit, and the frame clock,
    /// told the CRTC's value at each flip (as `DrmBackend::flipped` does),
    /// paces by it: a frame late by more than an interval is shown at once
    /// only while the CRTC has it on.
    #[test]
    fn on_demand_vrr_goes_into_flips_only_when_it_changes() {
        use crate::backend::drm::atomic::{PlaneFrame, PropTable, build_flip};
        const CRTC: u32 = 40;
        const PLANE: u32 = 30;
        let pipe = crate::backend::drm::atomic::Pipe {
            connector: 90,
            crtc: CRTC,
            plane: PLANE,
        };
        let mut table = PropTable::default();
        table.insert(CRTC, "VRR_ENABLED", 1, 0);
        for (id, name) in [
            "FB_ID", "CRTC_ID", "SRC_X", "SRC_Y", "SRC_W", "SRC_H", "CRTC_X", "CRTC_Y", "CRTC_W",
            "CRTC_H",
        ]
        .into_iter()
        .enumerate()
        {
            table.insert(PLANE, name, 10 + id as u32, 0);
        }
        let mut clock = FrameClock::new(144_000);
        let interval = clock.nominal_interval();
        // A full-screen game comes, stays three frames, and goes.
        let wanted = [false, true, true, true, false, false];
        let mut t = us(1_000_000);
        let mut set = Vec::new();
        for (frame, vrr) in wanted.into_iter().enumerate() {
            let request = build_flip(
                &table,
                pipe,
                &PlaneFrame::full(frame as u32 + 1, (1920, 1080)),
                Some(vrr),
            )
            .unwrap();
            set.push(request.get(CRTC, "VRR_ENABLED"));
            table.apply(&request);
            assert_eq!(table.value(CRTC, "VRR_ENABLED"), Some(u64::from(vrr)));
            // The flip, 20 ms after the last: later than an interval.
            t += us(20_000);
            clock.set_vrr(table.value(CRTC, "VRR_ENABLED") == Some(1));
            clock.presented(t, frame as u32);
            let late = t + interval + us(1);
            assert_eq!(clock.aim(late).is_none(), vrr, "frame {frame}");
        }
        assert_eq!(set, [None, Some(1), None, None, Some(0), None]);
    }

    /// An unchanged frame's successor waits for the vblank it was drawn
    /// for, or a refresh without one; none once that vblank has passed.
    #[test]
    fn unchanged_frames_wait_for_their_vblank() {
        let ms = Duration::from_millis;
        assert_eq!(unchanged_wait(Some(ms(116)), ms(16), ms(110)), ms(6));
        assert_eq!(unchanged_wait(Some(ms(116)), ms(16), ms(117)), ms(0));
        assert_eq!(unchanged_wait(None, ms(16), ms(117)), ms(16));
    }
}
