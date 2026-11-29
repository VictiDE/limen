//! The pointer: focus under the pointer, buttons, pointer bindings and
//! pointer operations (interactive move or resize run by the window manager).
//!
//! Hit testing uses where surfaces are drawn (node position, box fitting and
//! scale, the clip) and their input regions.

use smithay::{
    backend::input::{Axis, AxisSource, ButtonState},
    input::pointer::{AxisFrame, ButtonEvent, MotionEvent},
    utils::{Logical, Point, SERIAL_COUNTER},
};

use super::{PointerOp, keyboard::BINDING_MODIFIERS};
use crate::{
    Limen,
    scene::{NodeId, Owner},
};

/// How far back the release velocity of a pointer operation looks.
const VELOCITY_WINDOW: f64 = 0.1;

/// An enabled pointer binding, as the matcher sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerBindingSpec {
    pub id: u64,
    pub button: u32,
    pub modifiers: u32,
}

impl Limen {
    fn active_modifiers(&self) -> u32 {
        self.seat
            .get_keyboard()
            .map(|k| {
                let mods = k.modifier_state().serialized;
                (mods.depressed | mods.latched | mods.locked) & BINDING_MODIFIERS
            })
            .unwrap_or(0)
    }

    /// The window whose content, decorations or popups are the topmost
    /// surface under the pointer, as drawn now; `None` for a layer or shell
    /// surface, or nothing.
    pub(crate) fn window_under_pointer(&self) -> Option<NodeId> {
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        match self.scene.surface_under(point)?.0.owner {
            Owner::Window(id) | Owner::Decoration(id) => Some(id),
            Owner::Shell(_) | Owner::Layer(_) | Owner::Cursor | Owner::Lock => None,
        }
    }

    pub(crate) fn handle_pointer_motion(&mut self, x: f64, y: f64) {
        self.input.pointer = [x, y];
        let now = self.backend.now().as_secs_f64();
        self.input.pointer_trail.push_back((now, [x, y]));
        while self
            .input
            .pointer_trail
            .front()
            .is_some_and(|(t, _)| now - t > VELOCITY_WINDOW)
        {
            self.input.pointer_trail.pop_front();
        }
        self.cursor_moved();
        if let Some(op) = &mut self.input.pointer_op {
            op.delta = [x - op.start[0], y - op.start[1]];
            op.moved = true;
            return;
        }
        self.update_pointer_focus();
    }

    /// Sends the pointer's position to the surface under it.
    pub(crate) fn update_pointer_focus(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        let focus = if self.input.pointer_op.is_some() {
            None
        } else {
            // smithay gives the client `location - focus origin`; with the
            // origin chosen this way that is the surface-local point, also
            // for scaled nodes.
            self.scene
                .surface_under(point)
                .map(|(surface, local)| (surface.surface, point - local))
        };
        let focus_surface = focus.as_ref().map(|(s, _)| s.clone());
        if focus_surface.is_none() && self.input.pointer_focus.is_some() {
            // Over nothing a client drew: the compositor's own arrow.
            self.clients.cursor.status =
                smithay::input::pointer::CursorImageStatus::default_named();
        }
        self.input.pointer_focus = focus_surface;
        let event = MotionEvent {
            location: point,
            serial: SERIAL_COUNTER.next_serial(),
            time: self.input.time_ms(),
        };
        let grabbed = pointer.is_grabbed();
        pointer.motion(self, focus.clone(), &event);
        if grabbed && !pointer.is_grabbed() {
            // A grab that had ended (a dismissed popup) took this motion to
            // remove itself; the surface under the pointer still has to
            // hear of it.
            pointer.motion(self, focus, &event);
        }
        pointer.frame(self);
        self.update_pointer_constraint();
    }

    fn pointer_velocity(&self) -> [f64; 2] {
        let trail = &self.input.pointer_trail;
        match (trail.front(), trail.back()) {
            (Some((t0, p0)), Some((t1, p1))) if t1 > t0 => {
                let dt = t1 - t0;
                [(p1[0] - p0[0]) / dt, (p1[1] - p0[1]) / dt]
            }
            _ => [0.0, 0.0],
        }
    }

    pub(crate) fn handle_pointer_button(&mut self, button: u32, pressed: bool) {
        if pressed {
            if !self.input.pressed_buttons.contains(&button) {
                self.input.pressed_buttons.push(button);
            }
        } else {
            self.input.pressed_buttons.retain(|b| *b != button);
        }

        if let Some(op) = &mut self.input.pointer_op {
            if !pressed && self.input.pressed_buttons.is_empty() && !op.released {
                op.released = true;
                let velocity = self.pointer_velocity();
                self.wm_pointer_op_released(velocity);
            }
            if !pressed && let Some(Some(id)) = self.input.swallowed_buttons.remove(&button) {
                self.wm_pointer_binding_released(id);
            }
            return;
        }

        if !pressed && let Some(binding) = self.input.swallowed_buttons.remove(&button) {
            if let Some(id) = binding {
                self.wm_pointer_binding_released(id);
            }
            return;
        }
        if pressed {
            let modifiers = self.active_modifiers();
            // No binding triggers while the session is locked.
            let bindings = if self.scene.lock.is_locked() {
                Vec::new()
            } else {
                self.wm_enabled_pointer_bindings()
            };
            let matched = bindings
                .iter()
                .rev()
                .find(|b| b.button == button && b.modifiers == modifiers)
                .map(|b| b.id);
            if let Some(id) = matched {
                self.input.swallowed_buttons.insert(button, Some(id));
                let window = self.window_under_pointer();
                let at = self.input.pointer;
                self.wm_pointer_binding_pressed(id, window, at);
                self.hold_input();
                return;
            }
            let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
            if let Some((surface, _)) = self.scene.surface_under(point) {
                match surface.owner {
                    Owner::Window(id) | Owner::Decoration(id) => {
                        self.wm_window_interaction(id);
                        self.fallback_focus(Some(id));
                    }
                    Owner::Shell(id) => self.wm_shell_interaction(id),
                    Owner::Layer(_) | Owner::Cursor | Owner::Lock => {}
                }
            }
        }

        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        if pressed {
            self.clients.note_press(serial);
        }
        let event = ButtonEvent {
            serial,
            time: self.input.time_ms(),
            button,
            state: if pressed {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            },
        };
        pointer.button(self, &event);
        pointer.frame(self);
    }

    /// Scrolling goes to the surface with pointer focus.
    pub(crate) fn handle_pointer_axis(
        &mut self,
        source: AxisSource,
        amount: [f64; 2],
        v120: (Option<i32>, Option<i32>),
        stop: bool,
    ) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let mut frame = AxisFrame::new(self.input.time_ms()).source(source);
        for (axis, amount, steps) in [
            (Axis::Horizontal, amount[0], v120.0),
            (Axis::Vertical, amount[1], v120.1),
        ] {
            if amount != 0.0 {
                frame = frame.value(axis, amount);
            }
            if let Some(steps) = steps.filter(|s| *s != 0) {
                frame = frame.v120(axis, steps);
            }
            if stop {
                frame = frame.stop(axis);
            }
        }
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// Starts or ends a pointer operation (from the window manager's update).
    pub(crate) fn set_pointer_op(&mut self, active: bool) {
        // While locked the pointer is the lock's: no operation starts.
        let active = active && !self.scene.lock.is_locked();
        match (active, self.input.pointer_op.is_some()) {
            (true, false) => {
                // With no button held there is nothing to wait for: the
                // release is reported at once (a move the client asked for
                // after its button was already up).
                let released = self.input.pressed_buttons.is_empty();
                self.input.pointer_op = Some(PointerOp {
                    start: self.input.pointer,
                    released,
                    ..PointerOp::default()
                });
                if released {
                    self.wm_pointer_op_released([0.0, 0.0]);
                }
                self.update_pointer_focus();
            }
            (false, true) => {
                self.input.pointer_op = None;
                self.update_pointer_focus();
            }
            _ => {}
        }
    }
}
