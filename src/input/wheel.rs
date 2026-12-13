//! Steps of scrolling for the window manager's wheel bindings
//! (`limen_seat_v1.get_wheel_binding`).
//!
//! Scrolling is cut into steps: a wheel's notch is 120 of
//! `axis_value120` (a high-resolution wheel steps once its fractions add up
//! to a notch), the touchpad's step is [`TOUCHPAD_STEP`] logical pixels of
//! the fingers (as niri counts them for its touchpad scroll bindings). What
//! has added up is dropped when the direction turns on an axis, when the
//! modifiers change, and when the fingers leave the touchpad.

/// One notch of a wheel, in `axis_value120` units.
pub const WHEEL_NOTCH: f64 = 120.0;

/// One step of the touchpad's two-finger scroll, in logical pixels.
pub const TOUCHPAD_STEP: f64 = 15.0;

/// At most this many steps from one event: a flung high-resolution wheel
/// or a fast swipe is not a hundred presses.
pub const MAX_STEPS_PER_EVENT: usize = 8;

/// Where a scroll comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelSource {
    Wheel,
    Touchpad,
}

/// A step of scrolling in one direction (`limen_seat_v1.wheel_step`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WheelStep {
    pub source: WheelSource,
    /// 0 up, 1 down, 2 left, 3 right.
    pub direction: u8,
}

impl WheelStep {
    /// From the protocol's value; `None` for one it does not know.
    pub fn from_wire(value: u32) -> Option<WheelStep> {
        let source = match value / 4 {
            0 => WheelSource::Wheel,
            1 => WheelSource::Touchpad,
            _ => return None,
        };
        Some(WheelStep {
            source,
            direction: (value % 4) as u8,
        })
    }

    pub fn to_wire(self) -> u32 {
        let base = match self.source {
            WheelSource::Wheel => 0,
            WheelSource::Touchpad => 4,
        };
        base + u32::from(self.direction)
    }

    /// The step of `axis` (0 horizontal, 1 vertical), towards positive
    /// values (down, right) or not.
    fn of(source: WheelSource, axis: usize, positive: bool) -> WheelStep {
        let direction = match (axis, positive) {
            (1, false) => 0,
            (1, true) => 1,
            (_, false) => 2,
            (_, true) => 3,
        };
        WheelStep { source, direction }
    }
}

/// What has added up, per source and axis.
#[derive(Debug, Default)]
pub struct WheelSteps {
    /// [wheel, touchpad] × [horizontal, vertical].
    added: [[f64; 2]; 2],
    /// The modifiers the added amounts were scrolled with.
    modifiers: u32,
}

fn index(source: WheelSource) -> usize {
    match source {
        WheelSource::Wheel => 0,
        WheelSource::Touchpad => 1,
    }
}

impl WheelSteps {
    /// Adds a scroll of `source` with `modifiers` held (`delta`: per axis,
    /// horizontal then vertical; `axis_value120` for the wheel, logical
    /// pixels for the touchpad) and returns the steps it completes, the
    /// horizontal axis's first.
    pub fn add(&mut self, source: WheelSource, modifiers: u32, delta: [f64; 2]) -> Vec<WheelStep> {
        if modifiers != self.modifiers {
            self.added = [[0.0; 2]; 2];
            self.modifiers = modifiers;
        }
        let size = match source {
            WheelSource::Wheel => WHEEL_NOTCH,
            WheelSource::Touchpad => TOUCHPAD_STEP,
        };
        let added = &mut self.added[index(source)];
        let mut steps = Vec::new();
        for axis in 0..2 {
            let d = delta[axis];
            if d == 0.0 || !d.is_finite() {
                continue;
            }
            // The direction turned: what added up the other way goes.
            if added[axis] != 0.0 && added[axis].signum() != d.signum() {
                added[axis] = 0.0;
            }
            added[axis] += d;
            let whole = (added[axis].abs() / size).floor();
            if whole >= 1.0 {
                added[axis] -= whole * size * added[axis].signum();
                let step = WheelStep::of(source, axis, d > 0.0);
                let room = MAX_STEPS_PER_EVENT - steps.len();
                steps.extend(std::iter::repeat_n(step, (whole as usize).min(room)));
            }
        }
        steps
    }

    /// Drops what added up for `source` (the fingers left the touchpad, no
    /// binding matches any more).
    pub fn reset(&mut self, source: WheelSource) {
        self.added[index(source)] = [0.0; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UP: WheelStep = WheelStep {
        source: WheelSource::Wheel,
        direction: 0,
    };
    const DOWN: WheelStep = WheelStep {
        source: WheelSource::Wheel,
        direction: 1,
    };

    #[test]
    fn a_notch_is_a_step_and_fractions_add_up() {
        let mut s = WheelSteps::default();
        assert_eq!(s.add(WheelSource::Wheel, 64, [0.0, 120.0]), [DOWN]);
        assert_eq!(s.add(WheelSource::Wheel, 64, [0.0, -240.0]), [UP, UP]);
        // A high-resolution wheel: fourteen moves of 8 make no step, the
        // fifteenth (120 in all) does.
        for _ in 0..14 {
            assert!(s.add(WheelSource::Wheel, 64, [0.0, 8.0]).is_empty());
        }
        assert_eq!(s.add(WheelSource::Wheel, 64, [0.0, 8.0]), [DOWN]);
    }

    #[test]
    fn turning_and_new_modifiers_drop_what_added_up() {
        let mut s = WheelSteps::default();
        assert!(s.add(WheelSource::Wheel, 64, [0.0, 100.0]).is_empty());
        // Turned: the 100 down are gone, 100 up are not a notch yet.
        assert!(s.add(WheelSource::Wheel, 64, [0.0, -100.0]).is_empty());
        assert_eq!(s.add(WheelSource::Wheel, 64, [0.0, -20.0]), [UP]);
        assert!(s.add(WheelSource::Wheel, 64, [0.0, 100.0]).is_empty());
        assert!(
            s.add(WheelSource::Wheel, 4, [0.0, 100.0]).is_empty(),
            "other modifiers"
        );
        assert_eq!(s.add(WheelSource::Wheel, 4, [0.0, 20.0]), [DOWN]);
    }

    #[test]
    fn the_touchpad_steps_by_distance_and_the_wire_values_match() {
        let mut s = WheelSteps::default();
        let right = WheelStep::from_wire(7).unwrap();
        assert_eq!(right.source, WheelSource::Touchpad);
        assert_eq!(right.to_wire(), 7);
        assert_eq!(WheelStep::from_wire(8), None);
        assert_eq!(
            s.add(WheelSource::Touchpad, 64, [31.0, 0.0]),
            [right, right]
        );
        s.reset(WheelSource::Touchpad);
        assert!(s.add(WheelSource::Touchpad, 64, [14.0, 0.0]).is_empty());
        // A fling is a few steps, not a hundred.
        assert_eq!(
            s.add(WheelSource::Touchpad, 64, [0.0, 3000.0]).len(),
            MAX_STEPS_PER_EVENT
        );
    }
}
