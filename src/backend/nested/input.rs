//! Input from the host seat, before it enters limen's input path (pure).
//!
//! - [`BackendKeys`]: the keys forwarded to the seat (released when the
//!   window loses the host's keyboard focus, as their releases would never
//!   come) and the grab key, Ctrl+Alt+G, which never reaches clients.
//! - [`AxisAccumulator`]: `wl_pointer` axis events of one `wl_pointer.frame`
//!   gathered into one [`InputEvent::PointerAxis`].

use smithay::backend::input::AxisSource;

use crate::input::InputEvent;

/// Linux evdev codes the backend looks at.
pub mod codes {
    pub const KEY_LEFTCTRL: u32 = 29;
    pub const KEY_RIGHTCTRL: u32 = 97;
    pub const KEY_LEFTALT: u32 = 56;
    pub const KEY_RIGHTALT: u32 = 100;
    pub const KEY_G: u32 = 34;
}

/// What the grab key is, for the title and the documentation.
pub const GRAB_KEY_NAME: &str = "Ctrl+Alt+G";

/// What becomes of one key event from the host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyVerdict {
    /// Into the seat.
    Forward,
    /// Taken by the backend (the release of the grab key).
    Swallow,
    /// Ctrl+Alt+G was pressed: grab or release the host's input.
    ToggleGrab,
}

/// Keys held down, as far as the seat was told.
#[derive(Debug, Default)]
pub struct BackendKeys {
    /// Forwarded presses without a release yet.
    forwarded: Vec<u32>,
    /// Presses taken by the backend; their releases are taken too.
    swallowed: Vec<u32>,
}

impl BackendKeys {
    pub fn key(&mut self, code: u32, pressed: bool) -> KeyVerdict {
        use codes::*;
        if !pressed {
            if let Some(i) = self.swallowed.iter().position(|c| *c == code) {
                self.swallowed.swap_remove(i);
                return KeyVerdict::Swallow;
            }
            self.forwarded.retain(|c| *c != code);
            return KeyVerdict::Forward;
        }
        let held = |a: u32, b: u32| self.forwarded.contains(&a) || self.forwarded.contains(&b);
        if code == KEY_G && held(KEY_LEFTCTRL, KEY_RIGHTCTRL) && held(KEY_LEFTALT, KEY_RIGHTALT) {
            self.swallowed.push(code);
            return KeyVerdict::ToggleGrab;
        }
        if self.swallowed.contains(&code) {
            return KeyVerdict::Swallow;
        }
        if !self.forwarded.contains(&code) {
            self.forwarded.push(code);
        }
        KeyVerdict::Forward
    }

    /// The window lost the keyboard: the keys still held, whose releases
    /// will never come. Forgets them.
    pub fn release_all(&mut self) -> Vec<u32> {
        self.swallowed.clear();
        std::mem::take(&mut self.forwarded)
    }
}

/// Axis events of one pointer frame.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct AxisAccumulator {
    source: Option<AxisSource>,
    /// Horizontal, vertical; logical pixels.
    value: [f64; 2],
    /// Wheel steps in 1/120 of a detent.
    v120: [Option<i32>; 2],
    stop: bool,
    any: bool,
}

/// `wl_pointer.axis` axis numbers.
pub const AXIS_VERTICAL: u32 = 0;
pub const AXIS_HORIZONTAL: u32 = 1;

fn index(axis: u32) -> usize {
    if axis == AXIS_HORIZONTAL { 0 } else { 1 }
}

impl AxisAccumulator {
    pub fn source(&mut self, source: AxisSource) {
        self.source = Some(source);
        self.any = true;
    }

    pub fn value(&mut self, axis: u32, value: f64) {
        self.value[index(axis)] += value;
        self.any = true;
    }

    /// `axis_value120` (wl_pointer 8 and later).
    pub fn value120(&mut self, axis: u32, steps: i32) {
        let slot = &mut self.v120[index(axis)];
        *slot = Some(slot.unwrap_or(0) + steps);
        self.any = true;
    }

    /// `axis_discrete` (wl_pointer 5 to 7): whole detents.
    pub fn discrete(&mut self, axis: u32, detents: i32) {
        self.value120(axis, detents * 120);
    }

    pub fn stop(&mut self, axis: u32) {
        let _ = axis;
        self.stop = true;
        self.any = true;
    }

    /// The frame ended: the event, if any axis event came.
    pub fn finish(&mut self) -> Option<InputEvent> {
        let frame = std::mem::take(self);
        frame.any.then(|| InputEvent::PointerAxis {
            source: frame.source.unwrap_or(AxisSource::Wheel),
            horizontal: frame.value[0],
            vertical: frame.value[1],
            v120: (frame.v120[0], frame.v120[1]),
            stop: frame.stop,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{codes::*, *};

    #[test]
    fn keys_are_forwarded_and_released_on_leave() {
        let mut keys = BackendKeys::default();
        assert_eq!(keys.key(30, true), KeyVerdict::Forward);
        assert_eq!(keys.key(31, true), KeyVerdict::Forward);
        assert_eq!(keys.key(30, false), KeyVerdict::Forward);
        assert_eq!(keys.release_all(), vec![31]);
        assert!(keys.release_all().is_empty());
        // A release without a press still goes on (the seat ignores it).
        assert_eq!(keys.key(44, false), KeyVerdict::Forward);
    }

    #[test]
    fn ctrl_alt_g_toggles_the_grab_and_never_reaches_clients() {
        let mut keys = BackendKeys::default();
        assert_eq!(keys.key(KEY_G, true), KeyVerdict::Forward);
        assert_eq!(keys.key(KEY_G, false), KeyVerdict::Forward);
        keys.key(KEY_LEFTCTRL, true);
        assert_eq!(keys.key(KEY_G, true), KeyVerdict::Forward);
        keys.key(KEY_G, false);
        keys.key(KEY_RIGHTALT, true);
        assert_eq!(keys.key(KEY_G, true), KeyVerdict::ToggleGrab);
        assert_eq!(keys.key(KEY_G, false), KeyVerdict::Swallow);
        // Ctrl and Alt themselves were forwarded and are released on leave.
        let mut held = keys.release_all();
        held.sort();
        assert_eq!(held, vec![KEY_LEFTCTRL, KEY_RIGHTALT]);
    }

    #[test]
    fn axis_events_of_a_frame_become_one_event() {
        let mut axis = AxisAccumulator::default();
        assert_eq!(axis.finish(), None);
        axis.source(AxisSource::Wheel);
        axis.value(AXIS_VERTICAL, 15.0);
        axis.value120(AXIS_VERTICAL, 120);
        axis.value(AXIS_HORIZONTAL, -2.5);
        assert_eq!(
            axis.finish(),
            Some(InputEvent::PointerAxis {
                source: AxisSource::Wheel,
                horizontal: -2.5,
                vertical: 15.0,
                v120: (None, Some(120)),
                stop: false,
            })
        );
        // The next frame starts empty.
        assert_eq!(axis.finish(), None);
        axis.source(AxisSource::Finger);
        axis.stop(AXIS_VERTICAL);
        axis.discrete(AXIS_HORIZONTAL, -1);
        let Some(InputEvent::PointerAxis {
            source, stop, v120, ..
        }) = axis.finish()
        else {
            panic!("no event");
        };
        assert_eq!(
            (source, stop, v120),
            (AxisSource::Finger, true, (Some(-120), None))
        );
    }
}
