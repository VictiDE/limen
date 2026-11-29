//! The frame clock of one output, driven by page-flip events.
//!
//! The kernel stamps every completed flip with the vblank time
//! (`CLOCK_MONOTONIC`) and the CRTC's vblank counter. From these the clock
//! knows when the picture changed on screen (for presentation feedback), the
//! refresh interval actually seen, how many vblanks a frame missed, and when
//! the next vblanks are due.
//!
//! Scheduling is simple for now: a frame asked for while no flip is
//! pending is drawn at once and catches the next vblank; one asked for while
//! a flip is pending is drawn when that flip completes. [`FrameClock::
//! render_deadline`] is the hook for drawing later, closer to the vblank
//! (lower latency), once frame times are measured.
//!
//! The clock works on plain durations since the `CLOCK_MONOTONIC` epoch so
//! that tests can feed it made-up timestamps.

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
        }
    }

    pub fn nominal_interval(&self) -> Duration {
        self.nominal
    }

    /// The refresh interval: measured once a few flips came in, else the
    /// mode's.
    pub fn interval(&self) -> Duration {
        if self.intervals.len() < 4 {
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
            ..Self::new(refresh_mhz)
        };
    }

    /// The last presentation, if any.
    pub fn last_presented(&self) -> Option<(Duration, u64)> {
        self.last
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
                // Ignore nonsense (a mode change, a counter reset).
                if per_vblank > self.nominal / 2 && per_vblank < self.nominal * 2 {
                    if self.intervals.len() == WINDOW {
                        self.intervals.remove(0);
                    }
                    self.intervals.push(per_vblank);
                }
                vblanks
            }
            _ => 1,
        };
        if vblanks > 1 {
            self.missed += 1;
        }
        self.last = Some((time, sequence));
        Presented {
            time,
            sequence,
            vblanks,
        }
    }

    /// The first vblank strictly after `now`, predicted from the last
    /// presentation; `None` before the first flip.
    pub fn next_vblank(&self, now: Duration) -> Option<Duration> {
        let (last, _) = self.last?;
        let interval = self.interval();
        if interval.is_zero() {
            return None;
        }
        if now < last {
            return Some(last);
        }
        let elapsed = now - last;
        let n = elapsed.as_nanos() / interval.as_nanos() + 1;
        Some(last + interval * n as u32)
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
}
