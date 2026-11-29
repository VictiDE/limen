//! Motion that shows nothing ends: frames that only motion asked for and
//! that changed nothing, counted per output (found in a soak run).
//!
//! A value that crawls below a pixel, or moves where no output shows it,
//! would keep limen drawing (or waking at every output's refresh rate) with
//! nothing changing. So when every output that presents has shown no change
//! for [`UNSEEN_FRAMES`] of its frames in a row while something moved, the
//! motions end on their targets.
//!
//! The count is each output's own: frames of one output cannot end a motion
//! another output shows. With one count for all outputs (raised by any
//! output's unchanged frame, reset by any output's changed one), an output
//! that makes many frames between two of the output showing the motion (a
//! 1000 Hz output next to a 30 Hz one; any output whose frames come back to
//! back, as the nested backend's unchanged frames did before they were
//! paced, see `Backend::frame_unchanged`) ended a motion the other one
//! shows. An output that does not present (powered off, a nested window the
//! host suspended) has no say: it shows nothing of any motion, and waiting
//! for frames it does not make would keep a motion no output shows going
//! until [`MAX_MOTION`](super::target::MAX_MOTION). An output that presents
//! but gets no frames (a nested window the host hides without saying so)
//! keeps its count, so there it is that limit that ends a motion.

/// Frames in a row on each presenting output that show no change while
/// something moves, after which the motions end.
pub const UNSEEN_FRAMES: u64 = 30;

/// The count of unseen frames of each output, keyed by `K` (an output).
#[derive(Debug, Clone)]
pub struct UnseenMotion<K> {
    counts: Vec<(K, u64)>,
}

impl<K> Default for UnseenMotion<K> {
    fn default() -> Self {
        Self { counts: Vec::new() }
    }
}

impl<K: PartialEq + Clone> UnseenMotion<K> {
    /// A frame of `output` while something moved: `changed` says whether it
    /// showed a change. `outputs` are the outputs there are, `presents`
    /// says which of them can show anything. Returns whether the motions
    /// are to end now (the counts start again from zero then).
    pub fn frame(
        &mut self,
        output: &K,
        changed: bool,
        outputs: &[K],
        presents: impl Fn(&K) -> bool,
    ) -> bool {
        self.counts.retain(|(k, _)| outputs.contains(k));
        let count = match self.counts.iter_mut().find(|(k, _)| k == output) {
            Some((_, count)) => count,
            None => {
                self.counts.push((output.clone(), 0));
                &mut self.counts.last_mut().unwrap().1
            }
        };
        *count = if changed { 0 } else { *count + 1 };
        if *count < UNSEEN_FRAMES {
            return false;
        }
        let all = outputs
            .iter()
            .filter(|o| *o != output && presents(o))
            .all(|o| self.count(o) >= UNSEEN_FRAMES);
        if all {
            self.reset();
        }
        all
    }

    /// Nothing moves (or the motions ended): the next motion counts from
    /// zero.
    pub fn reset(&mut self) {
        self.counts.clear();
    }

    /// The unseen frames in a row of `output`.
    pub fn count(&self, output: &K) -> u64 {
        self.counts
            .iter()
            .find(|(k, _)| k == output)
            .map_or(0, |(_, c)| *c)
    }

    /// The most unseen frames in a row of any output.
    pub fn most(&self) -> u64 {
        self.counts.iter().map(|(_, c)| *c).max().unwrap_or(0)
    }

    /// The outputs with a count.
    pub fn outputs(&self) -> impl Iterator<Item = &K> {
        self.counts.iter().map(|(k, _)| k)
    }

    /// Outputs with a count (for tests: a removed output keeps nothing).
    pub fn len(&self) -> usize {
        self.counts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AB: [&str; 2] = ["a", "b"];

    fn all(_: &&str) -> bool {
        true
    }

    /// One output that shows nothing for `UNSEEN_FRAMES` frames ends the
    /// motion; a changed frame in between starts the count again.
    #[test]
    fn one_output() {
        let mut u = UnseenMotion::default();
        for _ in 0..UNSEEN_FRAMES - 1 {
            assert!(!u.frame(&"a", false, &["a"], all));
        }
        assert!(!u.frame(&"a", true, &["a"], all));
        for _ in 0..UNSEEN_FRAMES - 1 {
            assert!(!u.frame(&"a", false, &["a"], all));
        }
        assert!(u.frame(&"a", false, &["a"], all));
        assert_eq!(u.most(), 0, "the count starts again");
    }

    /// Another output's unchanged frames, however many come between two
    /// frames of the output that shows the motion, do not end it.
    #[test]
    fn another_outputs_frames_do_not_end_a_motion_this_one_shows() {
        let mut u = UnseenMotion::default();
        for _ in 0..10 {
            assert!(!u.frame(&"a", true, &AB, all));
            for _ in 0..100 {
                assert!(!u.frame(&"b", false, &AB, all));
            }
        }
        assert_eq!(u.count(&"a"), 0);
        // Once the first output shows nothing either, it ends.
        for _ in 0..UNSEEN_FRAMES - 1 {
            assert!(!u.frame(&"a", false, &AB, all));
        }
        assert!(u.frame(&"a", false, &AB, all));
    }

    /// An output that does not present has no say: a motion only it would
    /// show ends when the others have shown nothing, also when it never
    /// had a frame.
    #[test]
    fn an_output_that_does_not_present_has_no_say() {
        let mut u = UnseenMotion::default();
        let only_a = |o: &&str| *o == "a";
        assert!(!u.frame(&"b", true, &AB, all));
        for _ in 0..UNSEEN_FRAMES - 1 {
            assert!(!u.frame(&"a", false, &AB, only_a));
        }
        assert!(u.frame(&"a", false, &AB, only_a));
        // While it presents, its count decides too.
        for _ in 0..UNSEEN_FRAMES {
            assert!(!u.frame(&"a", false, &AB, all));
        }
        for _ in 0..UNSEEN_FRAMES - 1 {
            assert!(!u.frame(&"b", false, &AB, all));
        }
        assert!(u.frame(&"b", false, &AB, all));
    }

    /// A removed output's count goes with it.
    #[test]
    fn removed_outputs_are_forgotten() {
        let mut u = UnseenMotion::default();
        u.frame(&"a", false, &AB, all);
        u.frame(&"b", false, &AB, all);
        assert_eq!(u.len(), 2);
        u.frame(&"a", false, &["a"], all);
        assert_eq!(u.len(), 1);
        assert_eq!(u.count(&"b"), 0);
    }
}
