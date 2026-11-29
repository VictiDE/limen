//! libinput devices: their events become the [`InputEvent`]s that tests
//! inject, so the seat sees one input path.
//!
//! Some keys are the backend's own and never reach the seat:
//! Ctrl+Alt+F1..F12 switch virtual terminals (with a seat, the kernel no
//! longer does it), Ctrl+Alt+Backspace stops limen (the way out when
//! nothing else works). They are matched on evdev codes, before xkb and
//! before any input hold, so they work whatever the keymap and whatever the
//! window manager does.

use std::collections::BTreeSet;

use smithay::backend::input::{
    AbsolutePositionEvent, Axis, AxisSource, ButtonState, GestureBeginEvent, GestureEndEvent,
    GesturePinchUpdateEvent, GestureSwipeUpdateEvent, InputBackend, InputEvent as Raw, KeyState,
    KeyboardKeyEvent, PointerAxisEvent, PointerButtonEvent, PointerMotionEvent, TouchEvent,
};

use crate::protocol::pointer_ext::{Gesture, Touch};
use smithay::reexports::input as libinput;

use crate::input::InputEvent;

const KEY_BACKSPACE: u32 = 14;
const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTALT: u32 = 56;
const KEY_F1: u32 = 59;
const KEY_F10: u32 = 68;
const KEY_F11: u32 = 87;
const KEY_F12: u32 = 88;
const KEY_RIGHTCTRL: u32 = 97;
const KEY_RIGHTALT: u32 = 100;

/// What the backend does with a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyVerdict {
    /// To the seat.
    Forward,
    /// Eaten (the release of a key whose press was the backend's).
    Swallow,
    SwitchVt(i32),
    Quit,
}

/// Tracks modifiers and pressed keys on raw evdev codes.
#[derive(Debug, Default)]
pub struct BackendKeys {
    ctrl: BTreeSet<u32>,
    alt: BTreeSet<u32>,
    /// Keys whose press the backend ate.
    swallowed: BTreeSet<u32>,
    /// Keys whose press went to the seat and are still down.
    forwarded: BTreeSet<u32>,
}

impl BackendKeys {
    pub fn key(&mut self, code: u32, pressed: bool) -> KeyVerdict {
        match code {
            KEY_LEFTCTRL | KEY_RIGHTCTRL => toggle(&mut self.ctrl, code, pressed),
            KEY_LEFTALT | KEY_RIGHTALT => toggle(&mut self.alt, code, pressed),
            _ => {}
        }
        if !pressed {
            if self.swallowed.remove(&code) {
                return KeyVerdict::Swallow;
            }
            self.forwarded.remove(&code);
            return KeyVerdict::Forward;
        }
        if self.swallowed.contains(&code) {
            // Pressed again while held: still the backend's.
            return KeyVerdict::Swallow;
        }
        if !self.ctrl.is_empty() && !self.alt.is_empty() {
            let verdict = match code {
                KEY_F1..=KEY_F10 => Some(KeyVerdict::SwitchVt((code - KEY_F1 + 1) as i32)),
                KEY_F11 => Some(KeyVerdict::SwitchVt(11)),
                KEY_F12 => Some(KeyVerdict::SwitchVt(12)),
                KEY_BACKSPACE => Some(KeyVerdict::Quit),
                _ => None,
            };
            if let Some(verdict) = verdict {
                self.swallowed.insert(code);
                return verdict;
            }
        }
        self.forwarded.insert(code);
        KeyVerdict::Forward
    }

    /// The session is paused: the releases of everything held down will
    /// never come. Returns the keys to release at the seat, and forgets the
    /// modifier state.
    pub fn release_all(&mut self) -> Vec<u32> {
        self.ctrl.clear();
        self.alt.clear();
        self.swallowed.clear();
        std::mem::take(&mut self.forwarded).into_iter().collect()
    }
}

fn toggle(set: &mut BTreeSet<u32>, code: u32, pressed: bool) {
    if pressed {
        set.insert(code);
    } else {
        set.remove(&code);
    }
}

/// What the command line says about input devices; it wins over the
/// settings file (`[input.pointer]`, `[input.touchpad]`) where it says
/// something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputConfig {
    /// Tap to click on touchpads.
    pub tap: bool,
    /// Content follows the fingers (and the wheel is reversed).
    pub natural_scroll: bool,
    /// `tap` was given on the command line (`--no-tap`).
    pub pin_tap: bool,
    /// `natural_scroll` was given on the command line (`--natural-scroll`).
    pub pin_natural_scroll: bool,
}

impl Default for InputConfig {
    fn default() -> Self {
        Self {
            tap: true,
            natural_scroll: false,
            pin_tap: false,
            pin_natural_scroll: false,
        }
    }
}

/// Whether libinput treats `device` as a touchpad.
pub fn is_touchpad(device: &libinput::Device) -> bool {
    device.config_tap_finger_count() > 0
}

/// Applies the settings (touchpad or pointer, by the device) to a device;
/// the command line's values win.
pub fn configure_device(
    device: &mut libinput::Device,
    config: InputConfig,
    settings: &victi_config::InputConfig,
) {
    use victi_config::{AccelProfile, ClickMethod, ScrollMethod};
    let touchpad = is_touchpad(device);
    let (speed, profile, natural, left) = if touchpad {
        let t = &settings.touchpad;
        (
            t.accel_speed,
            t.accel_profile,
            t.natural_scroll,
            t.left_handed,
        )
    } else {
        let p = &settings.pointer;
        (
            p.accel_speed,
            p.accel_profile,
            p.natural_scroll,
            p.left_handed,
        )
    };
    let natural = if config.pin_natural_scroll {
        config.natural_scroll
    } else {
        natural
    };
    if device.config_accel_is_available() {
        let _ = device.config_accel_set_speed(speed);
        let _ = device.config_accel_set_profile(match profile {
            AccelProfile::Flat => libinput::AccelProfile::Flat,
            AccelProfile::Adaptive => libinput::AccelProfile::Adaptive,
        });
    }
    if device.config_scroll_has_natural_scroll() {
        let _ = device.config_scroll_set_natural_scroll_enabled(natural);
    }
    if device.config_left_handed_is_available() {
        let _ = device.config_left_handed_set(left);
    }
    let mut tap = false;
    if touchpad {
        let t = &settings.touchpad;
        tap = if config.pin_tap { config.tap } else { t.tap };
        let _ = device.config_tap_set_enabled(tap);
        let _ = device.config_tap_set_drag_enabled(t.tap_drag);
        if device.config_dwt_is_available() {
            let _ = device.config_dwt_set_enabled(t.disable_while_typing);
        }
        let _ = device.config_click_set_method(match t.click_method {
            ClickMethod::ButtonAreas => libinput::ClickMethod::ButtonAreas,
            ClickMethod::Clickfinger => libinput::ClickMethod::Clickfinger,
        });
        let _ = device.config_scroll_set_method(match t.scroll_method {
            ScrollMethod::TwoFinger => libinput::ScrollMethod::TwoFinger,
            ScrollMethod::Edge => libinput::ScrollMethod::Edge,
        });
    }
    tracing::info!(
        name = device.name(),
        touchpad,
        tap,
        natural_scroll = device.config_scroll_has_natural_scroll() && natural,
        speed,
        "input device configured"
    );
}

/// How much scrolling on `device` is multiplied (`scroll_factor`).
pub fn scroll_factor(device: &libinput::Device, settings: &victi_config::InputConfig) -> f64 {
    if is_touchpad(device) {
        settings.touchpad.scroll_factor
    } else {
        settings.pointer.scroll_factor
    }
}

/// One backend event, translated.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Translated {
    Key {
        code: u32,
        pressed: bool,
    },
    /// Relative pointer motion in logical pixels (libinput's normalized
    /// units), accelerated and raw.
    PointerDelta {
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
    },
    /// A touch point at a fraction of the output (0..1).
    TouchAt {
        down: bool,
        slot: u32,
        x: f64,
        y: f64,
    },
    /// Absolute pointer position as a fraction of the output (0..1).
    PointerAbsolute {
        x: f64,
        y: f64,
    },
    Event(InputEvent),
    DeviceAdded,
    Other,
}

/// Translates a smithay input event.
pub fn translate<B: InputBackend>(event: &Raw<B>) -> Translated {
    match event {
        Raw::Keyboard { event } => Translated::Key {
            code: event.key_code().raw().saturating_sub(8),
            pressed: event.state() == KeyState::Pressed,
        },
        Raw::PointerMotion { event } => Translated::PointerDelta {
            dx: event.delta_x(),
            dy: event.delta_y(),
            dx_unaccel: event.delta_x_unaccel(),
            dy_unaccel: event.delta_y_unaccel(),
        },
        Raw::GestureSwipeBegin { event } => gesture(Gesture::SwipeBegin {
            fingers: event.fingers(),
        }),
        Raw::GestureSwipeUpdate { event } => gesture(Gesture::SwipeUpdate {
            dx: event.delta_x(),
            dy: event.delta_y(),
        }),
        Raw::GestureSwipeEnd { event } => gesture(Gesture::SwipeEnd {
            cancelled: event.cancelled(),
        }),
        Raw::GesturePinchBegin { event } => gesture(Gesture::PinchBegin {
            fingers: event.fingers(),
        }),
        Raw::GesturePinchUpdate { event } => gesture(Gesture::PinchUpdate {
            dx: event.delta_x(),
            dy: event.delta_y(),
            scale: event.scale(),
            rotation: event.rotation(),
        }),
        Raw::GesturePinchEnd { event } => gesture(Gesture::PinchEnd {
            cancelled: event.cancelled(),
        }),
        Raw::GestureHoldBegin { event } => gesture(Gesture::HoldBegin {
            fingers: event.fingers(),
        }),
        Raw::GestureHoldEnd { event } => gesture(Gesture::HoldEnd {
            cancelled: event.cancelled(),
        }),
        Raw::TouchDown { event } => Translated::TouchAt {
            down: true,
            slot: touch_slot(event.slot()),
            x: event.x_transformed(1_000_000) / 1_000_000.0,
            y: event.y_transformed(1_000_000) / 1_000_000.0,
        },
        Raw::TouchMotion { event } => Translated::TouchAt {
            down: false,
            slot: touch_slot(event.slot()),
            x: event.x_transformed(1_000_000) / 1_000_000.0,
            y: event.y_transformed(1_000_000) / 1_000_000.0,
        },
        Raw::TouchUp { event } => Translated::Event(InputEvent::Touch(Touch::Up {
            slot: touch_slot(event.slot()),
        })),
        Raw::TouchFrame { .. } => Translated::Event(InputEvent::Touch(Touch::Frame)),
        Raw::TouchCancel { .. } => Translated::Event(InputEvent::Touch(Touch::Cancel)),
        Raw::PointerMotionAbsolute { event } => Translated::PointerAbsolute {
            x: event.x_transformed(1_000_000) / 1_000_000.0,
            y: event.y_transformed(1_000_000) / 1_000_000.0,
        },
        Raw::PointerButton { event } => Translated::Event(InputEvent::PointerButton {
            button: event.button_code(),
            pressed: event.state() == ButtonState::Pressed,
        }),
        Raw::PointerAxis { event } => {
            let source = event.source();
            let amount = |axis| {
                event.amount(axis).unwrap_or_else(|| {
                    // Wheels without a continuous value: 15 px per detent.
                    event
                        .amount_v120(axis)
                        .map(|v| v / 120.0 * 15.0)
                        .unwrap_or(0.0)
                })
            };
            let v120 = |axis| event.amount_v120(axis).map(|v| v as i32);
            Translated::Event(InputEvent::PointerAxis {
                source,
                horizontal: amount(Axis::Horizontal),
                vertical: amount(Axis::Vertical),
                v120: (v120(Axis::Horizontal), v120(Axis::Vertical)),
                stop: source == AxisSource::Finger
                    && event.amount(Axis::Horizontal) == Some(0.0)
                    && event.amount(Axis::Vertical) == Some(0.0),
            })
        }
        Raw::DeviceAdded { .. } => Translated::DeviceAdded,
        _ => Translated::Other,
    }
}

fn gesture(g: Gesture) -> Translated {
    Translated::Event(InputEvent::Gesture(g))
}

fn touch_slot(slot: smithay::backend::input::TouchSlot) -> u32 {
    i32::from(slot).max(0) as u32
}

/// Moves the pointer by a delta, clamped to the output.
pub fn move_pointer(pos: [f64; 2], delta: (f64, f64), area: (f64, f64, f64, f64)) -> [f64; 2] {
    let (x0, y0, w, h) = area;
    [
        (pos[0] + delta.0).clamp(x0, x0 + (w - 1.0).max(0.0)),
        (pos[1] + delta.1).clamp(y0, y0 + (h - 1.0).max(0.0)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switches_vts_and_swallows_the_keys() {
        let mut keys = BackendKeys::default();
        assert_eq!(keys.key(KEY_LEFTCTRL, true), KeyVerdict::Forward);
        assert_eq!(keys.key(KEY_RIGHTALT, true), KeyVerdict::Forward);
        assert_eq!(keys.key(KEY_F1 + 1, true), KeyVerdict::SwitchVt(2));
        // Repeat and release of F2 are eaten too.
        assert_eq!(keys.key(KEY_F1 + 1, true), KeyVerdict::Swallow);
        assert_eq!(keys.key(KEY_F1 + 1, false), KeyVerdict::Swallow);
        assert_eq!(keys.key(KEY_F12, true), KeyVerdict::SwitchVt(12));
        assert_eq!(keys.key(KEY_F11, true), KeyVerdict::SwitchVt(11));
        assert_eq!(keys.key(KEY_BACKSPACE, true), KeyVerdict::Quit);
        // Without Alt, F2 is an ordinary key.
        assert_eq!(keys.key(KEY_RIGHTALT, false), KeyVerdict::Forward);
        assert_eq!(keys.key(KEY_F1 + 1, true), KeyVerdict::Forward);
        assert_eq!(keys.key(KEY_F1 + 1, false), KeyVerdict::Forward);
        // Releasing a swallowed key after the modifiers went up.
        assert_eq!(keys.key(KEY_LEFTCTRL, false), KeyVerdict::Forward);
        assert_eq!(keys.key(KEY_F12, false), KeyVerdict::Swallow);
    }

    #[test]
    fn releases_held_keys_on_pause() {
        let mut keys = BackendKeys::default();
        keys.key(KEY_LEFTCTRL, true);
        keys.key(KEY_LEFTALT, true);
        assert_eq!(keys.key(KEY_F1 + 2, true), KeyVerdict::SwitchVt(3));
        keys.key(30, true);
        let released = keys.release_all();
        assert_eq!(released, vec![KEY_LEFTCTRL, 30, KEY_LEFTALT]);
        // After resume no modifier is held: F3 alone is ordinary.
        assert_eq!(keys.key(KEY_F1 + 2, true), KeyVerdict::Forward);
        // The release of a key pressed before the pause.
        assert_eq!(keys.key(30, false), KeyVerdict::Forward);
    }

    #[test]
    fn clamps_the_pointer() {
        let area = (0.0, 0.0, 1920.0, 1080.0);
        assert_eq!(move_pointer([10.0, 10.0], (5.0, -20.0), area), [15.0, 0.0]);
        assert_eq!(
            move_pointer([1900.0, 1000.0], (50.0, 200.0), area),
            [1919.0, 1079.0]
        );
    }
}
