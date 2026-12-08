//! The pointer: focus under the pointer, buttons, pointer bindings and
//! pointer operations (interactive move or resize run by the window manager).
//!
//! Hit testing uses where surfaces are drawn (node position, box fitting and
//! scale, the clip) and their input regions.

use smithay::{
    backend::input::{Axis, AxisSource, ButtonState},
    input::pointer::{AxisFrame, ButtonEvent, ClickGrab, MotionEvent},
    utils::{Logical, Point, SERIAL_COUNTER},
};

use super::{PointerOp, keyboard::BINDING_MODIFIERS};
use crate::{
    Limen,
    scene::{NodeId, Owner},
};

/// How far back the release velocity of a pointer operation looks.
const VELOCITY_WINDOW: f64 = 0.1;

/// What [`Limen::repick_pointer`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Repick {
    /// Nothing to tell, or not now (a grab, a pointer operation).
    Unchanged,
    /// The surfaces under the pointer were told.
    Changed,
    /// Something else is under the pointer, but an active pointer
    /// constraint keeps it where it is.
    HeldByConstraint,
}

/// An enabled pointer binding, as the matcher sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerBindingSpec {
    pub id: u64,
    pub button: u32,
    pub modifiers: u32,
}

impl Limen {
    pub(crate) fn active_modifiers(&self) -> u32 {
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
            Owner::Shell(_) | Owner::View(_) | Owner::Layer(_) | Owner::Cursor | Owner::Lock => {
                None
            }
        }
    }

    pub(crate) fn handle_pointer_motion(&mut self, x: f64, y: f64) {
        // The pointer is always on an output (`Scene::nearest_in_layout`).
        let inside = self.scene.nearest_in_layout((x, y).into());
        let (x, y) = (inside.x, inside.y);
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
        self.input.pointer_focus_at = focus.clone();
        let event = MotionEvent {
            location: point,
            serial: SERIAL_COUNTER.next_serial(),
            time: self.input.time_ms(),
        };
        let grabbed = pointer.is_grabbed();
        crate::wakes::pointer_sent(pointer.current_focus().as_ref(), 2);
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

    /// After anything that may change what is under a pointer that did not
    /// move (a surface mapped, unmapped, resized or given another input
    /// region; layer surfaces arranged again; the window manager moving,
    /// restacking or hiding nodes; a frame of motion; outputs changing):
    /// picks the pointer's surface again, if that is due (see
    /// [`Self::repick_pointer`]). After every dispatch: at most once per
    /// change of the scene, and once per frame while something moves (the
    /// frame asks for it: [`Self::repick_after_motion`]).
    pub(crate) fn repick_pointer_if_due(&mut self) {
        let due = std::mem::take(&mut self.input.repick_due)
            || self.input.repicked_generation != self.generation;
        if !due {
            return;
        }
        self.input.repicked_generation = self.generation;
        if self.repick_pointer() == Repick::HeldByConstraint {
            // Again after the next dispatch: the constraint may be gone.
            self.input.repick_due = true;
        }
    }

    /// A frame advanced motion: while anything moves, and once more for the
    /// step that ended it, the pointer's surface is due to be picked again.
    pub(crate) fn repick_after_motion(&mut self, moving: bool) {
        if moving || self.input.repick_moving {
            self.input.repick_due = true;
        }
        self.input.repick_moving = moving;
    }

    /// Picks the surface under the pointer again where the pointer is, as
    /// wlroots compositors rebase the cursor: a new surface gets
    /// `wl_pointer.enter` (the old one `leave`, and the cursor goes back to
    /// the default until the new client sets its own), the same surface
    /// moved under the pointer gets a `motion` with the new surface-local
    /// point; nothing is sent when neither changed. The window manager is
    /// told no pointer motion (the pointer did not move: its position is
    /// reported only when it changes), so focus follows the mouse only on
    /// real motion.
    ///
    /// Not during a grab (a held button, a drag, a popup's grab) or a
    /// pointer operation, where focus stays put; not while a pointer
    /// constraint is active on a surface still shown (a game keeps its
    /// locked or confined pointer whatever slides over it). While the
    /// session is locked only lock surfaces are under the pointer.
    pub(crate) fn repick_pointer(&mut self) -> Repick {
        let Some(pointer) = self.seat.get_pointer() else {
            return Repick::Unchanged;
        };
        if self.input.pointer_op.is_some()
            || pointer.is_grabbed()
            || !self.input.pressed_buttons.is_empty()
        {
            return Repick::Unchanged;
        }
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        let under = self
            .scene
            .surface_under(point)
            .map(|(surface, local)| (surface.surface, point - local));
        let current = pointer.current_focus();
        let unchanged = under.as_ref().map(|(s, _)| s) == current.as_ref()
            && under == self.input.pointer_focus_at;
        if unchanged {
            return Repick::Unchanged;
        }
        if let Some(focused) = &current
            && smithay::reexports::wayland_server::Resource::is_alive(focused)
            && self.pointer_constrained(focused)
            && self
                .scene
                .visible_surfaces()
                .iter()
                .any(|s| &s.surface == focused)
        {
            return Repick::HeldByConstraint;
        }
        tracing::trace!("the surface under a still pointer changed: picked again");
        self.update_pointer_focus();
        Repick::Changed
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

    /// Where a drag that starts now begins: the latest press of a held
    /// button, or the pointer if none is held.
    pub(crate) fn drag_start(&self) -> [f64; 2] {
        if self.input.pressed_buttons.is_empty() {
            self.input.pointer
        } else {
            self.input.press_position
        }
    }

    pub(crate) fn handle_pointer_button(&mut self, button: u32, pressed: bool) {
        if pressed {
            if !self.input.pressed_buttons.contains(&button) {
                self.input.pressed_buttons.push(button);
            }
            self.input.press_position = self.input.pointer;
        } else {
            self.input.pressed_buttons.retain(|b| *b != button);
            // What changed under the pointer while the button was held is
            // told once it is let go (`repick_pointer`).
            self.input.repick_due = true;
        }

        if let Some(op) = &mut self.input.pointer_op {
            if !pressed && self.input.pressed_buttons.is_empty() && !op.released {
                op.released = true;
                let velocity = self.pointer_velocity();
                self.wm_pointer_op_released(velocity);
            }
            if !pressed && let Some(binding) = self.input.swallowed_buttons.remove(&button) {
                // Its press went to a binding, never to a client.
                if let Some(id) = binding {
                    self.wm_pointer_binding_released(id);
                }
                return;
            }
            // No surface has pointer focus during the operation, so no
            // client gets this; smithay still sees it, so that the buttons
            // it believes held are the real ones and the implicit grab of
            // the next press starts and ends as it should.
            self.send_button(button, pressed);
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
                    Owner::View(_) | Owner::Layer(_) | Owner::Cursor | Owner::Lock => {}
                }
            }
        }

        self.send_button(button, pressed);
    }

    /// A button event through smithay's pointer (its grab, then the surface
    /// with pointer focus).
    fn send_button(&mut self, button: u32, pressed: bool) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let serial = SERIAL_COUNTER.next_serial();
        // The press goes to the surface with pointer focus (also under a
        // popup's grab, which keeps focus within its client): only that
        // client may name its serial.
        if pressed
            && let Some(client) = pointer
                .current_focus()
                .and_then(|f| smithay::reexports::wayland_server::Resource::client(&f))
        {
            self.clients.note_press(serial, client.id());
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
        crate::wakes::pointer_sent(pointer.current_focus().as_ref(), 2);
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
        crate::wakes::pointer_sent(pointer.current_focus().as_ref(), 2);
        pointer.axis(self, frame);
        pointer.frame(self);
    }

    /// Ends the implicit grab of a press (smithay's click grab), which keeps
    /// the pressed surface focused until every button is up; other grabs
    /// (a popup's) stay.
    fn end_implicit_grab(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let implicit = pointer
            .with_grab(|_, grab| grab.is::<ClickGrab<Limen>>())
            .unwrap_or(false);
        if implicit {
            let time = self.input.time_ms();
            pointer.unset_grab(self, SERIAL_COUNTER.next_serial(), time);
        }
    }

    /// Starts or ends a pointer operation (from the window manager's update).
    pub(crate) fn set_pointer_op(&mut self, active: bool) {
        // While locked the pointer is the lock's: no operation starts.
        let active = active && !self.scene.lock.is_locked();
        match (active, self.input.pointer_op.is_some()) {
            (true, false) => {
                // Measured from the press that began the drag, so the point
                // grabbed stays under the pointer even if it moved while the
                // window manager started the operation.
                let start = self.drag_start();
                let pointer = self.input.pointer;
                let delta = [pointer[0] - start[0], pointer[1] - start[1]];
                // With no button held there is nothing to wait for: the
                // release is reported at once (a move the client asked for
                // after its button was already up).
                let released = self.input.pressed_buttons.is_empty();
                self.input.pointer_op = Some(PointerOp {
                    start,
                    delta,
                    moved: delta != [0.0, 0.0],
                    released,
                });
                self.wm_pointer_op_started(start);
                if released {
                    self.wm_pointer_op_released([0.0, 0.0]);
                }
                self.end_implicit_grab();
                // Nothing has pointer focus now: the surface that had it
                // gets `leave`.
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
