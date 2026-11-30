//! The frame clock of one output, driven by page-flip events.
//!
//! The kernel stamps every completed flip with the vblank time
//! (`CLOCK_MONOTONIC`) and the CRTC's vblank counter. From these the clock
//! knows when the picture changed on screen (for presentation feedback), the
//! refresh interval actually seen, how many vblanks a frame missed, and when
//! the next vblanks are due.
//!
//! Scheduling: a frame is drawn as late as it can be and still make the
//! next vblank. [`RenderBudget`] measures how long frames of the output take
//! (from the start of drawing until the GPU is done) and keeps a margin on
//! top that grows when a frame misses its vblank and shrinks slowly while
//! frames make it; [`FrameClock::render_deadline`] turns that into the
//! moment to start. Without measurements yet, or when the budget does not
//! fit before the next vblank, a frame is drawn at once (and catches the
//! vblank after, as before); one asked for while a flip is pending is drawn
//! when that flip completes, or later by the same rule.
//!
//! The clock works on plain durations since the `CLOCK_MONOTONIC` epoch so
//! that tests can feed it made-up timestamps.
//!
//! **Timestamps it does not believe** ([`check_stamp`]). Drivers have sent
//! zero (NVIDIA's proprietary driver with realtime stamps, as niri found),
//! stamps in another clock (`CLOCK_REALTIME`, decades ahead), stamps after
//! the moment the event was read, and stamps that go backwards. Such a
//! stamp is replaced by the time the event was read and marked estimated:
//! it moves the clock's phase but measures no interval, and presentation
//! feedback for it has no `HwClock` flag (`mod.rs`). Predictions stay in
//! (now, now + one interval] whatever came before ([`FrameClock::next_vblank`]).
//!
//! **Variable refresh** ([`FrameClock::set_vrr`], from the CRTC's
//! `VRR_ENABLED`). The monitor refreshes when a frame comes, no sooner than
//! the mode's interval after the previous one. So once a whole interval has
//! passed since the last flip, a frame is shown as soon as it is ready: it
//! is drawn at once, aimed at no vblank, and motion is sampled at now
//! (niri's rule, behaviour only). Within the interval the next refresh is
//! last flip + interval, and frames are drawn late for it as with a fixed
//! rate. The interval is the mode's (the fastest), never measured: flips
//! come at the content's pace then, not the monitor's.

use std::time::Duration;

/// How many intervals the measured refresh averages over.
const WINDOW: usize = 16;

#[derive(Debug, Clone)]
pub struct FrameClock {
    /// The mode's nominal refresh interval.
    nominal: Duration,
    /// The last presentation: time and vblank sequence.
    last: Option<(Duration, u64)>,
    /// Recent per-vblank intervals, measured.
    intervals: Vec<Duration>,
    /// The vblank sequence wraps at 32 bits; this extends it.
    sequence_high: u64,
    /// Frames that were shown later than the vblank after the previous one.
    pub missed: u64,
    /// The last presentation's time was estimated, not the driver's
    /// ([`check_stamp`]).
    last_estimated: bool,
    /// Variable refresh is on for the CRTC.
    vrr: bool,
    /// Stamps not believed so far.
    pub estimated: u64,
}

/// A page-flip event's timestamp, checked ([`check_stamp`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stamp {
    /// The driver's vblank time.
    Trusted(Duration),
    /// The driver's stamp was not believed; the time the event was read.
    Estimated(Duration),
}

impl Stamp {
    pub fn time(self) -> Duration {
        match self {
            Self::Trusted(t) | Self::Estimated(t) => t,
        }
    }

    pub fn trusted(self) -> bool {
        matches!(self, Self::Trusted(_))
    }
}

/// How far after the moment an event was read its stamp may be (two reads
/// of one clock in different places).
const FUTURE_SLACK: Duration = Duration::from_millis(2);

/// Checks the timestamp `stamp` of a page-flip event read at `now`
/// (`CLOCK_MONOTONIC`), `last` being the previous presentation's time and
/// `monotonic` whether the driver says its stamps are `CLOCK_MONOTONIC`:
/// zero, from another clock, after `now` or not after `last` is not
/// believed, and `now` stands in.
pub fn check_stamp(
    stamp: Duration,
    now: Duration,
    last: Option<Duration>,
    monotonic: bool,
) -> Stamp {
    if !monotonic
        || stamp.is_zero()
        || stamp > now + FUTURE_SLACK
        || last.is_some_and(|l| stamp <= l)
    {
        Stamp::Estimated(now)
    } else {
        Stamp::Trusted(stamp)
    }
}

/// What a flip told the clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Presented {
    pub time: Duration,
    /// Monotonic vblank sequence (64-bit).
    pub sequence: u64,
    /// Vblanks since the previous presentation (1 = every vblank).
    pub vblanks: u64,
}

impl FrameClock {
    /// A clock for a mode of `refresh_mhz` millihertz.
    pub fn new(refresh_mhz: u32) -> Self {
        Self {
            nominal: interval_from_mhz(refresh_mhz),
            last: None,
            intervals: Vec::with_capacity(WINDOW),
            sequence_high: 0,
            missed: 0,
            last_estimated: false,
            vrr: false,
            estimated: 0,
        }
    }

    pub fn nominal_interval(&self) -> Duration {
        self.nominal
    }

    /// Variable refresh on or off for the CRTC (its `VRR_ENABLED`).
    pub fn set_vrr(&mut self, vrr: bool) {
        if self.vrr != vrr {
            self.vrr = vrr;
            // Measured with the other pace.
            self.intervals.clear();
        }
    }

    pub fn vrr(&self) -> bool {
        self.vrr
    }

    /// The refresh interval: measured once a few flips came in, else the
    /// mode's. With variable refresh, the mode's: the shortest the monitor
    /// waits between refreshes.
    pub fn interval(&self) -> Duration {
        if self.vrr || self.intervals.len() < 4 {
            return self.nominal;
        }
        let mut sorted = self.intervals.clone();
        sorted.sort();
        // The median ignores the odd late event.
        sorted[sorted.len() / 2]
    }

    /// The mode changed or the output was off: forget the history.
    pub fn reset(&mut self, refresh_mhz: u32) {
        *self = Self {
            missed: self.missed,
            vrr: self.vrr,
            estimated: self.estimated,
            ..Self::new(refresh_mhz)
        };
    }

    /// The last presentation, if any.
    pub fn last_presented(&self) -> Option<(Duration, u64)> {
        self.last
    }

    /// The last presentation, if its time is the driver's (not estimated).
    pub fn last_presented_by_driver(&self) -> Option<(Duration, u64)> {
        self.last.filter(|_| !self.last_estimated)
    }

    /// Records a completed flip with a checked stamp ([`check_stamp`]): an
    /// estimated one measures no interval.
    pub fn presented_at(&mut self, stamp: Stamp, frame: u32) -> Presented {
        let estimated = !stamp.trusted() || self.last_estimated;
        let keep = self.intervals.len();
        let p = self.presented(stamp.time(), frame);
        if estimated {
            self.intervals.truncate(keep);
        }
        if !stamp.trusted() {
            self.estimated += 1;
        }
        self.last_estimated = !stamp.trusted();
        p
    }

    /// Records a completed flip: `time` is the event's timestamp, `frame`
    /// the kernel's 32-bit vblank counter.
    pub fn presented(&mut self, time: Duration, frame: u32) -> Presented {
        let mut sequence = self.sequence_high | u64::from(frame);
        if let Some((_, last_seq)) = self.last
            && sequence < last_seq
            && last_seq - sequence > u64::from(u32::MAX / 2)
        {
            // The 32-bit counter wrapped.
            self.sequence_high += 1 << 32;
            sequence = self.sequence_high | u64::from(frame);
        }
        let vblanks = match self.last {
            Some((last_time, last_seq)) if sequence > last_seq && time > last_time => {
                let vblanks = sequence - last_seq;
                let per_vblank = (time - last_time) / vblanks.max(1) as u32;
                // Ignore nonsense (a mode change, a counter reset), and
                // the content's pace with variable refresh.
                if !self.vrr && per_vblank > self.nominal / 2 && per_vblank < self.nominal * 2 {
                    if self.intervals.len() == WINDOW {
                        self.intervals.remove(0);
                    }
                    self.intervals.push(per_vblank);
                }
                vblanks
            }
            _ => 1,
        };
        // With variable refresh the counter counts the monitor's
        // refreshes, which follow the content: no frame is late by it.
        if vblanks > 1 && !self.vrr {
            self.missed += 1;
        }
        self.last = Some((time, sequence));
        self.last_estimated = false;
        Presented {
            time,
            sequence,
            vblanks,
        }
    }

    /// The first vblank strictly after `now`, predicted from the last
    /// presentation; `None` before the first flip. With variable refresh,
    /// `now` itself once an interval has passed since the last flip (the
    /// monitor refreshes when the frame comes).
    pub fn next_vblank(&self, now: Duration) -> Option<Duration> {
        let (last, _) = self.last?;
        let interval = self.interval();
        if interval.is_zero() {
            return None;
        }
        if self.shows_at_once(now) {
            return Some(now);
        }
        if now < last {
            // A stamp after `now` (the event and the read raced): within
            // an interval it is the next vblank; further ahead it is
            // nonsense, and the next vblank is at most an interval away.
            return Some(last.min(now + interval));
        }
        // In u128 nanoseconds: `interval * n as u32` truncated `n` after
        // 2^32 intervals (about 207 days idle at 240 Hz).
        let interval_ns = interval.as_nanos();
        let n = (now - last).as_nanos() / interval_ns + 1;
        let ahead = u64::try_from(interval_ns.saturating_mul(n)).unwrap_or(u64::MAX);
        Some(
            last.checked_add(Duration::from_nanos(ahead))
                .unwrap_or(now + interval),
        )
    }

    /// Whether a frame ready at `now` is shown at once: variable refresh,
    /// and a whole interval since the last flip.
    pub fn shows_at_once(&self, now: Duration) -> bool {
        self.vrr
            && self
                .last
                .is_some_and(|(last, _)| now >= last.saturating_add(self.nominal))
    }

    /// The vblank a frame started at `now` is drawn for: the next one, or
    /// none when it is shown as soon as it is done (variable refresh past
    /// an interval) or nothing is known yet. Whether it made it is judged
    /// by this (`pump::account_flip`), and an unchanged frame's successor
    /// waits for it, or an interval without one (`pump::unchanged_wait`).
    pub fn aim(&self, now: Duration) -> Option<Duration> {
        if self.shows_at_once(now) {
            return None;
        }
        self.next_vblank(now)
    }

    /// When to start drawing a frame asked for at `now` so that it makes
    /// the next vblank, given that drawing and committing take `budget`.
    /// `None` means "now" (no history, or the budget does not fit before
    /// the next vblank, so the one after is aimed for by drawing at once).
    pub fn render_deadline(&self, now: Duration, budget: Duration) -> Option<Duration> {
        let next = self.next_vblank(now)?;
        let start = next.checked_sub(budget)?;
        (start > now).then_some(start)
    }
}

/// Frames measured for the budget.
const BUDGET_SAMPLES: usize = 32;
/// Measured frames before frames are drawn late.
const BUDGET_MIN_SAMPLES: usize = 8;
/// The margin's range.
pub const MIN_MARGIN: Duration = Duration::from_micros(1500);
const START_MARGIN: Duration = Duration::from_millis(3);

/// How long before the vblank a frame of one output must start: the
/// slowest of the recent frames plus a margin that adapts to misses.
#[derive(Debug, Clone)]
pub struct RenderBudget {
    samples: std::collections::VecDeque<Duration>,
    margin: Duration,
    /// Frames that missed the vblank they were drawn for.
    pub missed: u64,
}

impl Default for RenderBudget {
    fn default() -> Self {
        Self {
            samples: std::collections::VecDeque::with_capacity(BUDGET_SAMPLES),
            margin: START_MARGIN,
            missed: 0,
        }
    }
}

impl RenderBudget {
    /// A frame took `took`, from the start of drawing until the GPU was
    /// done with it.
    pub fn record(&mut self, took: Duration) {
        if self.samples.len() == BUDGET_SAMPLES {
            self.samples.pop_front();
        }
        self.samples.push_back(took);
    }

    /// A frame drawn for a vblank was shown later: more margin, up to half
    /// the refresh interval.
    pub fn missed(&mut self, interval: Duration) {
        self.missed += 1;
        self.margin = (self.margin * 2).min(interval / 2).max(MIN_MARGIN);
    }

    /// A frame made its vblank: the margin shrinks a little.
    pub fn made_it(&mut self) {
        self.margin = (self.margin * 31 / 32).max(MIN_MARGIN);
    }

    pub fn margin(&self) -> Duration {
        self.margin
    }

    /// How long before the vblank to start drawing; `None` while too few
    /// frames are measured (draw at once).
    pub fn budget(&self) -> Option<Duration> {
        if self.samples.len() < BUDGET_MIN_SAMPLES {
            return None;
        }
        let slowest = self.samples.iter().copied().max()?;
        Some(slowest + self.margin)
    }

    /// Forgets the measurements (a new mode, the output off).
    pub fn reset(&mut self) {
        self.samples.clear();
        self.margin = START_MARGIN;
    }
}

/// A `CLOCK_MONOTONIC` time (a predicted vblank) in another timebase (the
/// backend's motion time): `monotonic_now` and `base_now` are the same
/// moment read on both clocks. A time already past is now.
pub fn rebase(time: Duration, monotonic_now: Duration, base_now: Duration) -> Duration {
    base_now + time.saturating_sub(monotonic_now)
}

/// `CLOCK_MONOTONIC` now, the clock of page-flip timestamps.
pub fn monotonic_now() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid pointer to a timespec; CLOCK_MONOTONIC always exists.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// The interval of a refresh rate given in millihertz (60 Hz if unknown).
pub fn interval_from_mhz(refresh_mhz: u32) -> Duration {
    let mhz = if refresh_mhz == 0 {
        60_000
    } else {
        refresh_mhz
    };
    Duration::from_nanos(1_000_000_000_000 / u64::from(mhz))
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn us(us: u64) -> Duration {
        Duration::from_micros(us)
    }

    #[test]
    fn nominal_interval_until_measured() {
        let clock = FrameClock::new(60_000);
        assert_eq!(clock.interval(), us(16_666) + Duration::from_nanos(666));
        assert_eq!(clock.next_vblank(us(5)), None);
        assert_eq!(FrameClock::new(0).interval(), clock.interval());
    }

    #[test]
    fn measures_the_real_refresh() {
        // A "60 Hz" mode that really runs at 59.94 Hz: 16.683 ms.
        let mut clock = FrameClock::new(60_000);
        let mut t = us(1_000_000);
        for frame in 100..110u32 {
            let p = clock.presented(t, frame);
            assert_eq!(p.vblanks, 1);
            t += us(16_683);
        }
        assert_eq!(clock.interval(), us(16_683));
        assert_eq!(clock.missed, 0);
    }

    #[test]
    fn counts_missed_vblanks() {
        let mut clock = FrameClock::new(60_000);
        clock.presented(us(0) + MS, 10);
        let p = clock.presented(MS + us(16_667) * 3, 13);
        assert_eq!(p.vblanks, 3);
        assert_eq!(clock.missed, 1);
        // The per-vblank interval is still sensible.
        assert_eq!(clock.intervals, vec![us(16_667)]);
    }

    #[test]
    fn predicts_the_next_vblank() {
        let mut clock = FrameClock::new(100_000); // 10 ms
        clock.presented(us(50_000), 1);
        assert_eq!(clock.next_vblank(us(50_000)), Some(us(60_000)));
        assert_eq!(clock.next_vblank(us(54_000)), Some(us(60_000)));
        assert_eq!(clock.next_vblank(us(60_000)), Some(us(70_000)));
        assert_eq!(clock.next_vblank(us(95_500)), Some(us(100_000)));
        // An event stamped after `now` (clock skew between reads).
        assert_eq!(clock.next_vblank(us(49_000)), Some(us(50_000)));
        // One far in the future is not believed: an interval from now.
        assert_eq!(clock.next_vblank(us(10_000)), Some(us(20_000)));
        // More than 2^32 intervals after the last flip (a long idle).
        let later = us(50_000) + Duration::from_millis(10) * u32::MAX + us(4_000);
        let next = clock.next_vblank(later).unwrap();
        assert!(
            next > later && next - later <= us(10_000),
            "{next:?} after {later:?}"
        );
    }

    #[test]
    fn render_deadline_leaves_the_budget() {
        let mut clock = FrameClock::new(100_000); // 10 ms
        clock.presented(us(50_000), 1);
        // At 51 ms with a 3 ms budget: start at 57 ms for the 60 ms vblank.
        assert_eq!(
            clock.render_deadline(us(51_000), us(3_000)),
            Some(us(57_000))
        );
        // At 58 ms the budget does not fit: draw now.
        assert_eq!(clock.render_deadline(us(58_000), us(3_000)), None);
        assert_eq!(FrameClock::new(60_000).render_deadline(us(1), us(1)), None);
    }

    #[test]
    fn extends_the_sequence_across_wrap() {
        let mut clock = FrameClock::new(60_000);
        clock.presented(us(1_000_000), u32::MAX - 1);
        let p = clock.presented(us(1_016_667), u32::MAX);
        assert_eq!(p.sequence, u64::from(u32::MAX));
        let p = clock.presented(us(1_033_334), 0);
        assert_eq!(p.sequence, 1 << 32);
        assert_eq!(p.vblanks, 1);
        let p = clock.presented(us(1_050_001), 1);
        assert_eq!(p.sequence, (1 << 32) + 1);
    }

    #[test]
    fn predicted_vblanks_in_motion_time() {
        // Motion time started 2 s after boot: monotonic 2.5 s is motion
        // 0.5 s. The next vblank of a 100 Hz output that flipped at
        // monotonic 2.495 s is at 2.505 s: motion 0.505 s.
        let mut clock = FrameClock::new(100_000);
        clock.presented(us(2_495_000), 1);
        let mono_now = us(2_500_000);
        let motion_now = us(500_000);
        let next = clock.next_vblank(mono_now).unwrap();
        assert_eq!(rebase(next, mono_now, motion_now), us(505_000));
        // Another output of the same backend at 60 Hz, flipped at 2.49 s:
        // its own next vblank, 2.506667 s.
        let mut other = FrameClock::new(60_000);
        other.presented(us(2_490_000), 7);
        let next = other.next_vblank(mono_now).unwrap();
        assert_eq!(
            rebase(next, mono_now, motion_now),
            us(506_666) + Duration::from_nanos(666)
        );
        // Never before now.
        assert_eq!(rebase(us(1), mono_now, motion_now), motion_now);
        // The real clock moves forward.
        let a = monotonic_now();
        assert!(monotonic_now() >= a);
    }

    #[test]
    fn ignores_nonsense_intervals() {
        let mut clock = FrameClock::new(60_000);
        clock.presented(us(1_000_000), 5);
        // A second later, one vblank: not a refresh interval.
        clock.presented(us(2_000_000), 6);
        assert!(clock.intervals.is_empty());
        // A counter that went backwards (a CRTC reset) is not a wrap.
        let p = clock.presented(us(2_016_000), 3);
        assert_eq!(p.vblanks, 1);
        clock.reset(120_000);
        assert_eq!(clock.last_presented(), None);
        assert_eq!(clock.nominal_interval(), Duration::from_nanos(8_333_333));
    }

    #[test]
    fn frames_start_late_by_the_slowest_recent_frame_and_a_margin() {
        let interval = us(16_667);
        let mut budget = RenderBudget::default();
        // Not measured yet: at once.
        for _ in 0..BUDGET_MIN_SAMPLES - 1 {
            budget.record(us(2_000));
            assert_eq!(budget.budget(), None);
        }
        budget.record(us(3_000));
        assert_eq!(budget.budget(), Some(us(3_000) + START_MARGIN));
        // A frame that missed its vblank doubles the margin, up to half
        // the interval.
        budget.missed(interval);
        assert_eq!(budget.margin(), START_MARGIN * 2);
        for _ in 0..10 {
            budget.missed(interval);
        }
        assert_eq!(budget.margin(), interval / 2);
        // Frames that make it bring it down slowly, never below the least.
        for _ in 0..1000 {
            budget.made_it();
        }
        assert_eq!(budget.margin(), MIN_MARGIN);
        // The slowest of the recent frames counts; old ones age out.
        budget.record(us(9_000));
        assert_eq!(budget.budget(), Some(us(9_000) + MIN_MARGIN));
        for _ in 0..BUDGET_SAMPLES {
            budget.record(us(1_000));
        }
        assert_eq!(budget.budget(), Some(us(1_000) + MIN_MARGIN));
        budget.reset();
        assert_eq!(budget.budget(), None);
    }

    #[test]
    fn a_frame_starts_its_budget_before_the_next_vblank() {
        let mut clock = FrameClock::new(60_000);
        let mut t = us(1_000_000);
        for frame in 0..8u32 {
            clock.presented(t, frame);
            t += us(16_667);
        }
        let last = t - us(16_667);
        // 2 ms after the last vblank, with a 5 ms budget: start at
        // vblank - 5 ms.
        let now = last + us(2_000);
        let start = clock.render_deadline(now, us(5_000)).unwrap();
        assert_eq!(start, last + us(16_667) - us(5_000));
        // A budget that no longer fits: draw at once.
        assert_eq!(clock.render_deadline(last + us(15_000), us(5_000)), None);
    }

    /// Bad stamps: zero, from `CLOCK_REALTIME`, after the read, backwards,
    /// equal; and a driver that says its stamps are not monotonic.
    #[test]
    fn stamps_that_cannot_be_right_are_estimated() {
        let now = us(5_000_000);
        let last = Some(us(4_990_000));
        assert_eq!(
            check_stamp(us(4_995_000), now, last, true),
            Stamp::Trusted(us(4_995_000))
        );
        assert_eq!(check_stamp(us(0), now, last, true), Stamp::Estimated(now));
        // A realtime stamp: 2026 in seconds since 1970.
        let realtime = Duration::from_secs(1_795_000_000);
        assert_eq!(
            check_stamp(realtime, now, last, true),
            Stamp::Estimated(now)
        );
        assert_eq!(
            check_stamp(now + MS * 3, now, last, true),
            Stamp::Estimated(now)
        );
        // Within the slack of two reads of the clock.
        assert!(check_stamp(now + MS, now, last, true).trusted());
        assert_eq!(
            check_stamp(us(4_980_000), now, last, true),
            Stamp::Estimated(now)
        );
        assert_eq!(
            check_stamp(us(4_990_000), now, last, true),
            Stamp::Estimated(now)
        );
        assert_eq!(
            check_stamp(us(4_995_000), now, last, false),
            Stamp::Estimated(now)
        );
        assert!(check_stamp(us(4_995_000), now, None, true).trusted());
    }

    /// A clock fed a sequence of bad stamps among good ones: its predictions
    /// stay within one interval after now, never in the past, and the bad
    /// ones measure nothing.
    #[test]
    fn bad_stamps_never_make_predictions_leave_the_next_interval() {
        let interval = us(10_000);
        let mut clock = FrameClock::new(100_000);
        let mut last = None;
        // Each event is read 0.3 ms after its vblank; `None` is the right
        // stamp.
        let mut vblank = us(1_000_000);
        let mut feed = |clock: &mut FrameClock, stamp: Option<Duration>, frame: u32| {
            vblank += interval;
            let read = vblank + us(300);
            let stamp = check_stamp(stamp.unwrap_or(vblank), read, last, true);
            clock.presented_at(stamp, frame);
            last = clock.last_presented().map(|(t, _)| t);
            read
        };
        let bad = [
            Some(Duration::ZERO),
            Some(Duration::from_secs(1_795_000_000)),
            Some(us(1)),
            Some(us(999_999_999)),
        ];
        for frame in 0..40u32 {
            let stamp = if frame % 3 == 1 {
                bad[(frame as usize / 3) % bad.len()]
            } else {
                None
            };
            let now = feed(&mut clock, stamp, frame);
            for later in [us(0), us(1), us(4_000), us(9_999), us(10_000), us(123_456)] {
                let at = now + later;
                let next = clock.next_vblank(at).unwrap();
                assert!(next > at, "frame {frame}: {next:?} not after {at:?}");
                assert!(
                    next <= at + interval,
                    "frame {frame}: {next:?} too far after {at:?}"
                );
            }
        }
        assert_eq!(clock.interval(), interval, "measured from good stamps only");
        assert!(clock.estimated >= 13, "{}", clock.estimated);
        assert_eq!(clock.missed, 0);
        // A last presentation that was estimated is not the driver's.
        feed(&mut clock, Some(Duration::ZERO), 41);
        assert_eq!(clock.last_presented_by_driver(), None);
        feed(&mut clock, None, 42);
        assert!(clock.last_presented_by_driver().is_some());
    }

    /// Only zero stamps (NVIDIA with realtime stamps): the read time keeps
    /// the clock going at the mode's interval.
    #[test]
    fn a_driver_with_only_zero_stamps_still_paces_frames() {
        let mut clock = FrameClock::new(60_000);
        let mut read = us(2_000_000);
        for frame in 0..20u32 {
            let stamp = check_stamp(
                Duration::ZERO,
                read,
                clock.last_presented().map(|l| l.0),
                true,
            );
            clock.presented_at(stamp, frame);
            read += us(16_667) + us(frame as u64 % 3 * 200);
        }
        assert_eq!(clock.interval(), clock.nominal_interval());
        let next = clock.next_vblank(read).unwrap();
        assert!(next > read && next - read <= clock.interval());
    }

    /// Variable refresh: within an interval of the last flip the next
    /// refresh is the earliest the monitor takes; past it, now. Frames
    /// aimed "now" aim at no vblank; flips at the content's pace measure
    /// nothing and miss nothing.
    #[test]
    fn variable_refresh_shows_a_late_frame_at_once() {
        let mut clock = FrameClock::new(144_000);
        let interval = clock.nominal_interval();
        clock.set_vrr(true);
        clock.presented(us(1_000_000), 1);
        // 2 ms after the flip: the earliest next refresh.
        let now = us(1_002_000);
        assert_eq!(clock.next_vblank(now), Some(us(1_000_000) + interval));
        assert_eq!(clock.aim(now), Some(us(1_000_000) + interval));
        assert!(
            clock.render_deadline(now, us(1_000)).is_some(),
            "drawn late"
        );
        // A whole interval later (a game at 90 fps): at once.
        let now = us(1_011_000);
        assert!(clock.shows_at_once(now));
        assert_eq!(clock.next_vblank(now), Some(now));
        assert_eq!(clock.aim(now), None);
        assert_eq!(clock.render_deadline(now, us(1_000)), None, "drawn at once");
        // Flips at 90 fps: the interval stays the mode's, nothing missed.
        let mut t = us(1_000_000);
        for frame in 2..30u32 {
            t += us(11_111);
            clock.presented(t, frame);
        }
        assert_eq!(clock.interval(), interval);
        assert_eq!(clock.missed, 0);
        // Off again: the fixed rule.
        clock.set_vrr(false);
        let now = t + us(11_000);
        assert!(!clock.shows_at_once(now));
        let next = clock.next_vblank(now).unwrap();
        assert!(next > now && next - now <= interval);
    }
}
