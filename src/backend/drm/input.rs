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

/// How long after an activation the seat may stay without a single input
/// device before limen says so (loudly; it does not stop).
pub const DEVICE_CHECK_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// When libinput holds the seat's devices: only while the session is active.
///
/// What logind and libinput do, which this follows:
///
/// - A device logind hands out while the session is not active is revoked
///   at once (seatd refuses it); libinput cannot even read its name, so it
///   never adds it. And `libinput_resume` of a context that was never
///   suspended does nothing. So the seat is assigned at the first
///   activation (at start if the session is active then, else when it
///   becomes active), never before.
/// - On a pause logind revokes every input fd. libinput is suspended (it
///   closes them, and releases what was held) and resumed on the next
///   activation, which opens every device anew through the session.
/// - `udev_assign_seat`, `suspend` and `resume` queue their device events
///   without making libinput's fd readable: read at once ([`InputStep::Pump`]),
///   they would otherwise wait for the first key press or mouse motion.
/// - `udev_assign_seat` can be called once: if it fails, libinput keeps the
///   seat name, and a later `resume` tries the devices again.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InputSeat {
    active: bool,
    /// `udev_assign_seat` was called.
    assigned: bool,
    /// libinput holds no devices (suspended, or never got them).
    suspended: bool,
    /// Devices libinput added and has not removed.
    devices: usize,
}

/// One thing to do to the libinput context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputStep {
    AssignSeat,
    Suspend,
    Resume,
    /// Read the device events libinput queued.
    Pump,
    /// Look again after [`DEVICE_CHECK_DELAY`]: still no device is an error.
    ArmDeviceCheck,
}

/// The libinput context, as [`InputSeat::run`] drives it.
pub trait SeatDevices {
    /// `libinput_udev_assign_seat`; whether it worked.
    fn assign_seat(&mut self) -> bool;
    fn suspend(&mut self);
    /// `libinput_resume`; whether it worked.
    fn resume(&mut self) -> bool;
    /// Handles the device events libinput queued: `(added, removed)`.
    fn pump(&mut self) -> (usize, usize);
    fn arm_device_check(&mut self);
}

impl InputSeat {
    /// The session became active (at start, or back from another VT).
    pub fn activated(&mut self) -> Vec<InputStep> {
        use InputStep::*;
        if self.active {
            return Vec::new();
        }
        self.active = true;
        if !self.assigned {
            vec![AssignSeat, Pump, ArmDeviceCheck]
        } else if self.suspended {
            vec![Resume, Pump, ArmDeviceCheck]
        } else {
            Vec::new()
        }
    }

    /// The session was paused: its devices are revoked.
    pub fn paused(&mut self) -> Vec<InputStep> {
        use InputStep::*;
        if !self.active {
            return Vec::new();
        }
        self.active = false;
        if self.assigned && !self.suspended {
            vec![Suspend, Pump]
        } else {
            Vec::new()
        }
    }

    /// Carries the steps out on `devices`.
    pub fn run(&mut self, steps: Vec<InputStep>, devices: &mut impl SeatDevices) {
        for step in steps {
            match step {
                InputStep::AssignSeat => {
                    self.assigned = true;
                    // Failed: libinput keeps the seat; `resume` tries again.
                    self.suspended = !devices.assign_seat();
                }
                InputStep::Suspend => {
                    devices.suspend();
                    self.suspended = true;
                }
                InputStep::Resume => self.suspended = !devices.resume(),
                InputStep::Pump => {
                    let (added, removed) = devices.pump();
                    self.devices = (self.devices + added).saturating_sub(removed);
                }
                InputStep::ArmDeviceCheck => devices.arm_device_check(),
            }
        }
    }

    /// A device event that came through the event loop.
    pub fn device_added(&mut self) {
        self.devices += 1;
    }

    pub fn device_removed(&mut self) {
        self.devices = self.devices.saturating_sub(1);
    }

    pub fn devices(&self) -> usize {
        self.devices
    }

    pub fn active(&self) -> bool {
        self.active
    }

    /// The session is active and libinput has not a single device: what
    /// the device check reports.
    pub fn missing_devices(&self) -> bool {
        self.active && self.devices == 0
    }
}

/// What opening the input devices through the session did, for the report
/// when no device could be had.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct OpenLog {
    pub opened: u32,
    /// The device nodes that could not be opened, with the errno.
    pub failed: Vec<(std::path::PathBuf, i32)>,
}

/// libinput's way to its devices: through the session (logind or seatd),
/// noting what failed.
pub struct SessionInterface<S: smithay::backend::session::Session> {
    inner: smithay::backend::libinput::LibinputSessionInterface<S>,
    log: std::rc::Rc<std::cell::RefCell<OpenLog>>,
}

impl<S: smithay::backend::session::Session> SessionInterface<S> {
    pub fn new(session: S, log: std::rc::Rc<std::cell::RefCell<OpenLog>>) -> Self {
        Self {
            inner: session.into(),
            log,
        }
    }
}

impl<S: smithay::backend::session::Session> libinput::LibinputInterface for SessionInterface<S> {
    fn open_restricted(
        &mut self,
        path: &std::path::Path,
        flags: i32,
    ) -> Result<std::os::fd::OwnedFd, i32> {
        let result = libinput::LibinputInterface::open_restricted(&mut self.inner, path, flags);
        let mut log = self.log.borrow_mut();
        match &result {
            Ok(_) => log.opened += 1,
            Err(errno) => {
                tracing::warn!(
                    path = %path.display(),
                    "cannot open an input device through the session: {}",
                    std::io::Error::from_raw_os_error(*errno)
                );
                log.failed.push((path.to_path_buf(), *errno));
            }
        }
        result
    }

    fn close_restricted(&mut self, fd: std::os::fd::OwnedFd) {
        libinput::LibinputInterface::close_restricted(&mut self.inner, fd);
    }
}

/// Why the seat has no input device, from what opening them did and how
/// many event devices exist.
pub fn no_device_reason(seat: &str, log: &OpenLog, event_nodes: usize) -> String {
    if event_nodes == 0 {
        return "there is no /dev/input/event* device at all".to_string();
    }
    if let Some((path, errno)) = log.failed.last() {
        return format!(
            "{} of {} input devices could not be opened through the session; the last: {}: {} \
             (does the session of seat {seat} own the devices? `loginctl session-status`)",
            log.failed.len(),
            log.failed.len() as u32 + log.opened,
            path.display(),
            std::io::Error::from_raw_os_error(*errno)
        );
    }
    if log.opened > 0 {
        return format!(
            "libinput opened {} device nodes through the session but kept none: the session \
             handed them out revoked (was it active?), or libinput refused them",
            log.opened
        );
    }
    format!(
        "libinput found none of the {event_nodes} event devices on seat {seat} (their udev \
         ID_SEAT, or a udev database limen cannot read)"
    )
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
    /// A switch toggled: the laptop's lid closed (on) or opened, a
    /// convertible in tablet mode or not (libinput's switch events;
    /// libinput also says it once when a device is added with the lid
    /// closed or in tablet mode).
    Switch {
        kind: crate::input::switches::SwitchKind,
        on: bool,
    },
    DeviceAdded,
    Other,
}

/// A switch toggled: the lid (on: closed) or tablet mode.
pub fn translate_switch(
    switch: Option<smithay::backend::input::Switch>,
    state: smithay::backend::input::SwitchState,
) -> Translated {
    use crate::input::switches::SwitchKind;
    use smithay::backend::input::{Switch, SwitchState};
    let kind = match switch {
        Some(Switch::Lid) => SwitchKind::Lid,
        Some(Switch::TabletMode) => SwitchKind::TabletMode,
        _ => return Translated::Other,
    };
    Translated::Switch {
        kind,
        on: state == SwitchState::On,
    }
}

/// The kinds of switches a libinput device has.
pub fn switch_kinds(device: &libinput::Device) -> Vec<crate::input::switches::SwitchKind> {
    use crate::input::switches::SwitchKind;
    use libinput::event::switch::Switch;
    if !device.has_capability(libinput::DeviceCapability::Switch) {
        return Vec::new();
    }
    [
        (Switch::Lid, SwitchKind::Lid),
        (Switch::TabletMode, SwitchKind::TabletMode),
    ]
    .into_iter()
    .filter(|(s, _)| device.switch_has_switch(*s) == Ok(true))
    .map(|(_, k)| k)
    .collect()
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
            dx_unaccel: event.delta_x(),
            dy_unaccel: event.delta_y(),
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
            dx_unaccel: event.delta_x(),
            dy_unaccel: event.delta_y(),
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
        Raw::SwitchToggle { event } => {
            use smithay::backend::input::SwitchToggleEvent;
            translate_switch(event.switch(), event.state())
        }
        _ => Translated::Other,
    }
}

/// [`translate`] for libinput's events, which also say how far a gesture's
/// fingers moved before acceleration (the generic events do not).
pub fn translate_libinput(
    event: &Raw<smithay::backend::libinput::LibinputInputBackend>,
) -> Translated {
    use smithay::reexports::input::event::gesture::GestureEventCoordinates;
    match event {
        Raw::GestureSwipeUpdate { event } => gesture(Gesture::SwipeUpdate {
            dx: event.dx(),
            dy: event.dy(),
            dx_unaccel: event.dx_unaccelerated(),
            dy_unaccel: event.dy_unaccelerated(),
        }),
        Raw::GesturePinchUpdate { event } => gesture(Gesture::PinchUpdate {
            dx: event.dx(),
            dy: event.dy(),
            dx_unaccel: event.dx_unaccelerated(),
            dy_unaccel: event.dy_unaccelerated(),
            scale: GesturePinchUpdateEvent::scale(event),
            rotation: GesturePinchUpdateEvent::rotation(event),
        }),
        other => translate(other),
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
    fn the_lid_switch_says_closed_and_open() {
        use crate::input::switches::SwitchKind;
        use smithay::backend::input::{Switch, SwitchState};
        assert_eq!(
            translate_switch(Some(Switch::Lid), SwitchState::On),
            Translated::Switch {
                kind: SwitchKind::Lid,
                on: true
            }
        );
        assert_eq!(
            translate_switch(Some(Switch::Lid), SwitchState::Off),
            Translated::Switch {
                kind: SwitchKind::Lid,
                on: false
            }
        );
        assert_eq!(
            translate_switch(Some(Switch::TabletMode), SwitchState::On),
            Translated::Switch {
                kind: SwitchKind::TabletMode,
                on: true
            }
        );
        assert_eq!(translate_switch(None, SwitchState::On), Translated::Other);
    }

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

    /// libinput on a logind seat, as far as the order of things matters: a
    /// device opened while the session is inactive is revoked and never
    /// added; `resume` without `suspend` does nothing; device events are
    /// queued, not delivered, until read.
    struct FakeLibinput {
        session_active: bool,
        /// Event devices on the seat.
        nodes: usize,
        assigned: bool,
        /// Monitoring the seat (assigned or resumed, not suspended).
        enabled: bool,
        assign_fails: bool,
        /// Devices libinput holds.
        open: usize,
        /// Queued device events: true = added.
        queue: Vec<bool>,
        /// Devices the backend configured and holds.
        configured: usize,
        checks: usize,
    }

    impl FakeLibinput {
        fn new(session_active: bool) -> Self {
            Self {
                session_active,
                nodes: 13,
                assigned: false,
                enabled: false,
                assign_fails: false,
                open: 0,
                queue: Vec::new(),
                configured: 0,
                checks: 0,
            }
        }

        fn open_all(&mut self) {
            if !self.session_active {
                // Revoked as soon as opened: libevdev cannot read them.
                return;
            }
            self.open = self.nodes;
            self.queue.extend(std::iter::repeat_n(true, self.nodes));
        }

        /// logind revokes the fds: libinput removes the devices when it
        /// next reads them (an input event, as on the real host).
        fn revoke(&mut self) {
            self.session_active = false;
            self.queue.extend(std::iter::repeat_n(false, self.open));
            self.open = 0;
        }

        /// What arrives through the event loop (the fd became readable).
        fn dispatch(&mut self, seat: &mut InputSeat) {
            for added in std::mem::take(&mut self.queue) {
                if added {
                    self.configured += 1;
                    seat.device_added();
                } else {
                    self.configured -= 1;
                    seat.device_removed();
                }
            }
        }
    }

    impl SeatDevices for FakeLibinput {
        fn assign_seat(&mut self) -> bool {
            if self.assigned {
                return false;
            }
            self.assigned = true;
            if self.assign_fails {
                return false;
            }
            self.enabled = true;
            self.open_all();
            true
        }

        fn suspend(&mut self) {
            if !self.enabled {
                return;
            }
            self.enabled = false;
            self.queue.extend(std::iter::repeat_n(false, self.open));
            self.open = 0;
        }

        fn resume(&mut self) -> bool {
            if self.enabled {
                // libinput: an enabled context resumes to itself, whatever
                // it holds.
                return true;
            }
            if self.assign_fails {
                return false;
            }
            self.enabled = true;
            self.open_all();
            true
        }

        fn pump(&mut self) -> (usize, usize) {
            let queue = std::mem::take(&mut self.queue);
            let added = queue.iter().filter(|&&a| a).count();
            let removed = queue.len() - added;
            self.configured = self.configured + added - removed;
            (added, removed)
        }

        fn arm_device_check(&mut self) {
            self.checks += 1;
        }
    }

    #[test]
    fn devices_are_there_as_soon_as_the_session_is_active() {
        // Active at start (runs 1 to 3): every device at once, not with the
        // first key press.
        let mut seat = InputSeat::default();
        let mut libinput = FakeLibinput::new(true);
        let steps = seat.activated();
        seat.run(steps, &mut libinput);
        assert_eq!(libinput.configured, 13);
        assert_eq!(seat.devices(), 13);
        assert!(!seat.missing_devices());
        assert_eq!(libinput.checks, 1);
    }

    #[test]
    fn starting_inactive_opens_nothing_until_active() {
        // The session became active a second after limen started.
        let mut seat = InputSeat::default();
        let mut libinput = FakeLibinput::new(false);
        assert!(!libinput.assigned, "nothing is opened while inactive");
        libinput.session_active = true;
        let steps = seat.activated();
        assert_eq!(steps[0], InputStep::AssignSeat);
        seat.run(steps, &mut libinput);
        assert_eq!(libinput.configured, 13);

        // What the first runs did: the seat assigned while inactive (every
        // device revoked), then only `resume` on activation. Nothing.
        let mut old = FakeLibinput::new(false);
        old.assign_seat();
        old.session_active = true;
        old.resume();
        old.pump();
        assert_eq!(old.configured, 0);
    }

    #[test]
    fn every_pause_drops_the_devices_and_every_resume_reopens_them() {
        let mut seat = InputSeat::default();
        let mut libinput = FakeLibinput::new(true);
        let steps = seat.activated();
        seat.run(steps, &mut libinput);
        for round in 0..3 {
            // logind revokes; libinput may notice before the pause arrives.
            libinput.revoke();
            if round == 1 {
                libinput.dispatch(&mut seat);
            }
            let steps = seat.paused();
            seat.run(steps, &mut libinput);
            assert_eq!(libinput.configured, 0, "round {round}");
            assert_eq!(seat.devices(), 0);
            assert!(!seat.missing_devices(), "not active: nothing missing");
            // A second pause: nothing.
            assert!(seat.paused().is_empty());

            libinput.session_active = true;
            let steps = seat.activated();
            assert_eq!(steps[0], InputStep::Resume);
            seat.run(steps, &mut libinput);
            assert_eq!(libinput.configured, 13, "round {round}");
            assert_eq!(seat.devices(), 13);
            // A second activation without a pause: nothing.
            assert!(seat.activated().is_empty());
        }
    }

    #[test]
    fn a_failed_assign_is_tried_again_on_the_next_activation() {
        let mut seat = InputSeat::default();
        let mut libinput = FakeLibinput::new(true);
        libinput.assign_fails = true;
        let steps = seat.activated();
        seat.run(steps, &mut libinput);
        assert!(seat.missing_devices());
        assert_eq!(libinput.checks, 1, "the check reports it");
        let steps = seat.paused();
        seat.run(steps, &mut libinput);
        libinput.assign_fails = false;
        let steps = seat.activated();
        assert_eq!(steps[0], InputStep::Resume);
        seat.run(steps, &mut libinput);
        assert_eq!(libinput.configured, 13);
        assert!(!seat.missing_devices());
    }

    #[test]
    fn says_why_there_is_no_device() {
        let log = OpenLog::default();
        assert!(no_device_reason("seat0", &log, 0).contains("no /dev/input/event*"));
        assert!(no_device_reason("seat0", &log, 13).contains("found none of the 13"));
        let log = OpenLog {
            opened: 2,
            failed: vec![("/dev/input/event3".into(), libc::EACCES)],
        };
        let reason = no_device_reason("seat0", &log, 13);
        assert!(reason.contains("1 of 3"), "{reason}");
        assert!(reason.contains("/dev/input/event3"), "{reason}");
        assert!(reason.contains("ermission denied"), "{reason}");
        let log = OpenLog {
            opened: 13,
            failed: Vec::new(),
        };
        assert!(no_device_reason("seat0", &log, 13).contains("revoked"));
    }

    #[test]
    fn the_backends_keys_come_before_everything_else() {
        // Whatever else is held (Shift, a letter), whichever Ctrl and Alt.
        let mut keys = BackendKeys::default();
        keys.key(42, true);
        keys.key(30, true);
        keys.key(KEY_RIGHTCTRL, true);
        keys.key(KEY_LEFTALT, true);
        assert_eq!(keys.key(KEY_BACKSPACE, true), KeyVerdict::Quit);
        assert_eq!(keys.key(KEY_F1 + 3, true), KeyVerdict::SwitchVt(4));
        // After a pause and resume, with Ctrl and Alt pressed again.
        keys.release_all();
        keys.key(KEY_LEFTCTRL, true);
        keys.key(KEY_RIGHTALT, true);
        assert_eq!(keys.key(KEY_F1 + 1, true), KeyVerdict::SwitchVt(2));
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
