//! An animated value: a target set from outside, and the motion towards it.
//!
//! A target change while the value is still moving continues from the
//! current value (and, for springs, the current velocity), so there is no
//! jump. The first value is applied without motion.
//!
//! A motion that has not arrived [`MAX_MOTION`] after its target last
//! changed ends there, on its target: a spring the window manager made very
//! soft or very damped, or a timed curve of minutes, would otherwise keep
//! limen drawing frames that change next to nothing (found in a soak run).

use std::time::Duration;

use super::{Motion, spring::Spring, timed::Timed};

/// The longest a motion runs towards one target (see the module
/// documentation).
pub const MAX_MOTION: Duration = Duration::from_secs(10);

/// When a value counts as arrived: both its distance to the target and its
/// velocity are below these.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tolerance {
    pub value: f64,
    pub velocity: f64,
}

impl Tolerance {
    /// For values in logical pixels.
    pub const PIXELS: Tolerance = Tolerance {
        value: 0.05,
        velocity: 1.0,
    };
    /// For factors such as scale and opacity.
    pub const FACTOR: Tolerance = Tolerance {
        value: 1e-4,
        velocity: 1e-3,
    };
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Active<const N: usize> {
    Spring(Spring),
    Timed {
        timed: Timed,
        from: [f64; N],
        start: Duration,
    },
}

/// `N` numbers that move together towards a target.
#[derive(Debug, Clone, PartialEq)]
pub struct Animated<const N: usize> {
    value: [f64; N],
    velocity: [f64; N],
    target: [f64; N],
    /// The motion used for the next target change.
    motion: Motion,
    /// The motion under way, with the parameters it started with.
    active: Option<Active<N>>,
    /// The time `value` and `velocity` refer to.
    time: Duration,
    /// When the motion under way started (its target last changed).
    since: Duration,
    initialized: bool,
    tolerance: Tolerance,
}

impl<const N: usize> Animated<N> {
    /// A value that has none yet: its first target is applied at once.
    pub fn new(tolerance: Tolerance) -> Self {
        Self {
            value: [0.0; N],
            velocity: [0.0; N],
            target: [0.0; N],
            motion: Motion::default(),
            active: None,
            time: Duration::ZERO,
            since: Duration::ZERO,
            initialized: false,
            tolerance,
        }
    }

    /// A value that starts at `value`, at rest.
    pub fn with_value(value: [f64; N], tolerance: Tolerance) -> Self {
        let mut animated = Self::new(tolerance);
        animated.jump(value);
        animated
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized
    }

    pub fn value(&self) -> [f64; N] {
        self.value
    }

    pub fn velocity(&self) -> [f64; N] {
        self.velocity
    }

    pub fn target(&self) -> [f64; N] {
        self.target
    }

    pub fn motion(&self) -> Motion {
        self.motion
    }

    pub fn is_moving(&self) -> bool {
        self.active.is_some()
    }

    /// Sets the motion for later target changes. A motion under way keeps
    /// its parameters.
    pub fn set_motion(&mut self, motion: Motion) {
        self.motion = motion;
    }

    /// Puts the value at `value` and its target too, at rest.
    pub fn jump(&mut self, value: [f64; N]) {
        self.value = value;
        self.target = value;
        self.velocity = [0.0; N];
        self.active = None;
        self.initialized = true;
    }

    /// Ends any motion by jumping to the target. A value that has none yet
    /// stays so: its first target is still applied at once. Before, a node
    /// hidden before its first picture (a window manager keeping a new
    /// window back until its frame is drawn) had its box size finished at
    /// 0 × 0, and the first picture's size then grew out of nothing, the
    /// window drawn without its frame meanwhile.
    pub fn finish(&mut self) {
        if !self.initialized {
            return;
        }
        let target = self.target;
        self.jump(target);
    }

    /// Moves towards `target` from where the value is at `now`, with the
    /// configured motion. An unchanged target leaves a motion under way
    /// alone.
    pub fn set_target(&mut self, target: [f64; N], now: Duration) {
        if !self.initialized {
            self.time = now;
            self.jump(target);
            return;
        }
        self.advance(now);
        if target == self.target {
            return;
        }
        self.target = target;
        self.start(now);
    }

    /// Stores a target without moving towards it (direct mode).
    pub fn store_target(&mut self, target: [f64; N]) {
        if !self.initialized {
            self.jump(target);
        } else {
            self.target = target;
        }
    }

    /// Stops where the value is at `now` and drops the velocity. The target
    /// is kept but not moved to until [`Self::release`].
    pub fn freeze(&mut self, now: Duration) {
        self.advance(now);
        self.velocity = [0.0; N];
        self.active = None;
    }

    /// Sets the value directly, without motion (direct mode).
    pub fn set_value(&mut self, value: [f64; N], now: Duration) {
        self.time = now;
        self.value = value;
        self.velocity = [0.0; N];
        self.active = None;
        self.initialized = true;
    }

    /// Starts moving from the current value to the target with the
    /// configured motion. A spring starts with `velocity`; timed and
    /// instant motion ignore it.
    pub fn release(&mut self, velocity: [f64; N], now: Duration) {
        self.time = now;
        self.velocity = velocity;
        self.start(now);
    }

    /// Moves the value by `value` and the target by `target`, and adds
    /// `velocity`, as when a node leaves a group and takes up the group's
    /// offset: a motion under way goes on (a timed one starts again from
    /// where the value now is); at rest with value and target apart, the
    /// configured motion starts. `frozen`: the value is set directly
    /// (direct mode); only the numbers move.
    pub fn rebase(
        &mut self,
        value: [f64; N],
        target: [f64; N],
        velocity: [f64; N],
        now: Duration,
        frozen: bool,
    ) {
        self.advance(now);
        for i in 0..N {
            self.value[i] += value[i];
            self.target[i] += target[i];
            self.velocity[i] += velocity[i];
        }
        self.initialized = true;
        if frozen {
            self.velocity = [0.0; N];
            return;
        }
        if self.value != self.target || self.velocity.iter().any(|v| *v != 0.0) {
            self.time = now;
            self.start(now);
        }
    }

    fn start(&mut self, now: Duration) {
        self.since = now;
        match self.motion {
            Motion::Instant => self.finish(),
            Motion::Spring(spring) => {
                self.active = Some(Active::Spring(spring));
                self.settle_if_arrived();
            }
            Motion::Timed(timed) if timed.duration.is_zero() => self.finish(),
            Motion::Timed(timed) => {
                self.velocity = [0.0; N];
                self.active = Some(Active::Timed {
                    timed,
                    from: self.value,
                    start: now,
                });
            }
        }
    }

    /// Advances the motion to `now`. Returns whether it is still moving.
    pub fn advance(&mut self, now: Duration) -> bool {
        if now <= self.time {
            return self.is_moving();
        }
        let dt = (now - self.time).as_secs_f64();
        self.time = now;
        match self.active {
            None => {}
            Some(Active::Spring(spring)) => {
                for i in 0..N {
                    let (x, v) = spring.step(self.value[i] - self.target[i], self.velocity[i], dt);
                    self.value[i] = self.target[i] + x;
                    self.velocity[i] = v;
                }
                self.settle_if_arrived();
            }
            Some(Active::Timed { timed, from, start }) => {
                let duration = timed.duration.as_secs_f64();
                let progress = ((now - start).as_secs_f64() / duration).min(1.0);
                if progress >= 1.0 {
                    self.finish();
                } else {
                    let eased = timed.curve.ease(progress);
                    let slope = timed.curve.ease_slope(progress) / duration;
                    for i in 0..N {
                        let distance = self.target[i] - from[i];
                        self.value[i] = from[i] + distance * eased;
                        self.velocity[i] = distance * slope;
                    }
                }
            }
        }
        if self.active.is_some() && now.saturating_sub(self.since) >= MAX_MOTION {
            tracing::debug!("a motion did not arrive within {MAX_MOTION:?}; it ends on its target");
            self.finish();
        }
        self.is_moving()
    }

    fn settle_if_arrived(&mut self) {
        let arrived = (0..N).all(|i| {
            (self.value[i] - self.target[i]).abs() < self.tolerance.value
                && self.velocity[i].abs() < self.tolerance.velocity
        });
        if arrived {
            self.finish();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::motion::timed::CubicBezier;

    const FRAME: Duration = Duration::from_micros(16_667);

    fn at(frame: u32) -> Duration {
        FRAME * frame
    }

    fn spring_value() -> Animated<1> {
        let mut a = Animated::with_value([0.0], Tolerance::PIXELS);
        a.set_motion(Motion::Spring(Spring::DEFAULT));
        a
    }

    #[test]
    fn first_target_applies_at_once() {
        let mut a = Animated::<2>::new(Tolerance::PIXELS);
        a.set_motion(Motion::Spring(Spring::DEFAULT));
        a.set_target([100.0, 50.0], at(3));
        assert_eq!(a.value(), [100.0, 50.0]);
        assert!(!a.is_moving());
    }

    /// Finishing a value that has no target yet (a node hidden before its
    /// first picture) leaves it so: the first target is still applied at
    /// once, not reached from nothing.
    #[test]
    fn finishing_before_the_first_target_leaves_it_at_once() {
        let mut a = Animated::<2>::new(Tolerance::PIXELS);
        a.set_motion(Motion::Spring(Spring::DEFAULT));
        a.finish();
        assert!(!a.is_initialized());
        a.set_target([624.0, 700.0], at(3));
        assert_eq!(a.value(), [624.0, 700.0]);
        assert!(!a.is_moving());
        // Once it has one, finishing ends a motion under way on its target.
        a.set_target([300.0, 200.0], at(4));
        assert!(a.is_moving());
        a.finish();
        assert_eq!(a.value(), [300.0, 200.0]);
        assert!(!a.is_moving());
    }

    #[test]
    fn spring_settles_on_the_target_without_overshoot() {
        let mut a = spring_value();
        a.set_target([400.0], at(0));
        let mut last = 0.0;
        let mut frame = 0;
        while a.advance(at(frame)) {
            let v = a.value()[0];
            assert!(v >= last && v <= 400.0, "frame {frame}: {v}");
            last = v;
            frame += 1;
            assert!(frame < 120, "did not settle in two seconds");
        }
        assert_eq!(a.value(), [400.0]);
        assert_eq!(a.velocity(), [0.0]);
    }

    /// Found in a soak run: a motion that crawls (a spring with almost no
    /// stiffness, a timed curve of an hour) ends on its target after
    /// `MAX_MOTION`; a new target starts a new one.
    #[test]
    fn a_motion_ends_on_its_target_after_max_motion() {
        let mut soft = Animated::with_value([0.0], Tolerance::PIXELS);
        soft.set_motion(Motion::Spring(Spring {
            stiffness: 1e-4,
            damping_ratio: 50.0,
        }));
        let mut long = Animated::with_value([0.0], Tolerance::PIXELS);
        long.set_motion(Motion::Timed(Timed {
            duration: Duration::from_secs(3600),
            curve: CubicBezier::LINEAR,
        }));
        for a in [&mut soft, &mut long] {
            a.set_target([500.0], Duration::from_secs(1));
            assert!(a.advance(Duration::from_secs(1) + MAX_MOTION / 2));
            assert_ne!(a.value(), [500.0]);
            assert!(!a.advance(Duration::from_secs(1) + MAX_MOTION));
            assert_eq!(a.value(), [500.0]);
            // A new target is a new motion, with its own time.
            a.set_target([0.0], Duration::from_secs(30));
            assert!(a.advance(Duration::from_secs(30) + MAX_MOTION / 2));
            assert!(!a.advance(Duration::from_secs(30) + MAX_MOTION));
            assert_eq!(a.value(), [0.0]);
        }
    }

    #[test]
    fn retarget_keeps_value_and_velocity() {
        let mut a = spring_value();
        a.set_target([400.0], at(0));
        a.advance(at(6));
        let (value, velocity) = (a.value(), a.velocity());
        assert!(velocity[0] > 100.0);
        // A new target at the same moment: nothing jumps.
        a.set_target([-200.0], at(6));
        assert_eq!(a.value(), value);
        assert_eq!(a.velocity(), velocity);
        // And the motion continues smoothly: over the next millisecond the
        // value moves the way the old velocity says (the new pull only
        // bends it), not with a jump or a reversal.
        let dt = Duration::from_millis(1);
        a.advance(at(6) + dt);
        let step = a.value()[0] - value[0];
        let predicted = velocity[0] * dt.as_secs_f64();
        assert!(
            step > 0.0 && (step - predicted).abs() < predicted * 0.3,
            "{step} vs {predicted}"
        );
    }

    #[test]
    fn retarget_mid_way_reaches_the_new_target() {
        let mut a = spring_value();
        a.set_target([400.0], at(0));
        a.advance(at(5));
        a.set_target([100.0], at(5));
        let mut frame = 5;
        while a.advance(at(frame)) {
            frame += 1;
            assert!(frame < 200);
        }
        assert_eq!(a.value(), [100.0]);
    }

    #[test]
    fn motion_parameters_apply_to_the_next_target_change() {
        let mut a = spring_value();
        a.set_target([400.0], at(0));
        // Switching to instant does not stop the motion under way...
        a.set_motion(Motion::Instant);
        a.advance(at(1));
        assert!(a.is_moving());
        // ...but the next target change is instant.
        a.set_target([10.0], at(2));
        assert_eq!(a.value(), [10.0]);
        assert!(!a.is_moving());
    }

    #[test]
    fn timed_motion_follows_the_curve() {
        let mut a = Animated::with_value([0.0], Tolerance::PIXELS);
        a.set_motion(Motion::Timed(Timed {
            duration: Duration::from_millis(100),
            curve: CubicBezier::LINEAR,
        }));
        a.set_target([100.0], Duration::ZERO);
        a.advance(Duration::from_millis(50));
        assert!((a.value()[0] - 50.0).abs() < 1e-6);
        assert!((a.velocity()[0] - 1000.0).abs() < 1.0);
        assert!(!a.advance(Duration::from_millis(100)));
        assert_eq!(a.value(), [100.0]);
    }

    #[test]
    fn rebasing_keeps_the_sum_and_moves_on() {
        // A member at rest at 100 in a group moving from 0 to -300: after
        // taking up the group's offset it is where the sum was and goes
        // where the sum was going, with the group's velocity.
        let mut group = spring_value();
        group.set_target([-300.0], at(0));
        group.advance(at(4));
        let mut member = spring_value();
        member.jump([100.0]);
        let drawn = member.value()[0] + group.value()[0];
        member.rebase(
            group.value(),
            group.target(),
            group.velocity(),
            at(4),
            false,
        );
        assert_eq!(member.value(), [drawn]);
        assert_eq!(member.target(), [-200.0]);
        assert_eq!(member.velocity(), group.velocity());
        let mut frame = 4;
        while member.advance(at(frame)) {
            frame += 1;
            assert!(frame < 200);
        }
        assert_eq!(member.value(), [-200.0]);
        // At rest and in the same place: nothing starts.
        let mut still = spring_value();
        still.rebase([5.0], [5.0], [0.0], at(1), false);
        assert!(!still.is_moving());
        assert_eq!(still.value(), [5.0]);
    }

    #[test]
    fn direct_mode_freezes_and_hands_back_with_velocity() {
        let mut a = spring_value();
        a.set_target([400.0], at(0));
        a.advance(at(5));
        a.freeze(at(5));
        let frozen = a.value();
        a.store_target([300.0]);
        a.advance(at(10));
        assert_eq!(a.value(), frozen, "a frozen value does not move");
        a.set_value([250.0], at(10));
        a.release([2000.0], at(10));
        a.advance(at(11));
        // The fling carries it beyond where it was, towards and past 300.
        assert!(a.value()[0] > 250.0 + 2000.0 * FRAME.as_secs_f64() * 0.5);
        let mut frame = 11;
        while a.advance(at(frame)) {
            frame += 1;
        }
        assert_eq!(a.value(), [300.0]);
    }
}
