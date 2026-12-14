//! The pointer: focus under the pointer, buttons, pointer bindings and
//! pointer operations (interactive move or resize run by the window manager).
//!
//! Hit testing uses where surfaces are drawn (node position, box fitting and
//! scale, the clip) and their input regions.
//!
//! Motion is coalesced (`docs/performance.md`, "The pointer at a mouse's
//! report rate"): each motion event moves the pointer (and the drawn
//! cursor, and a pointer operation) at once, but clients hear of it at most
//! once per frame period of the output under the pointer, at the end of the
//! dispatch that brought it or at the end of the period: one hit test, one
//! `wl_pointer.motion` with the latest position, the relative motion summed
//! since the last time (never dropped), one `frame`. Anything else from the
//! seat (a button, an axis, a key, a gesture, a touch) first sends the
//! motion waiting, so the order clients see is the order it happened in.

use std::time::{Duration, Instant};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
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

/// The frame period when no output says its rate.
const DEFAULT_PERIOD: Duration = Duration::from_micros(16_667);

/// Idle notifications hear of pointer motion at most this often (a key, a
/// button and the motion told to clients tell them at once): smithay
/// takes their timers out of the loop and puts them back each time.
const IDLE_NOTIFY_EVERY: Duration = Duration::from_millis(50);

/// Pointer motion not yet told to clients (see the module documentation).
#[derive(Debug, Default)]
pub struct PendingMotion {
    /// The pointer moved since clients were last told where it is.
    pub moved: bool,
    /// Relative motion since it was last sent, summed: accelerated (x, y)
    /// and raw (x, y); and how many events that was.
    pub relative: Option<[f64; 4]>,
    pub relative_events: u64,
    /// What the last relative motion sent could not carry: the protocol's
    /// numbers are 24.8 fixed point, so each sum goes rounded to 1/256 and
    /// the rest goes with the next one (over any number of motions the
    /// client's sum stays within 1/512 of the device's).
    pub relative_rest: [f64; 4],
    /// The cursor moved in this dispatch: one frame is asked for after it.
    pub cursor_moved: bool,
    /// Activity not yet told to idle notifications, and when they last were.
    pub idle_due: bool,
    pub idle_told: Option<Instant>,
    /// When clients were last told.
    pub flushed: Option<Instant>,
    /// The timer that tells them at the end of the period.
    pub timer: Option<RegistrationToken>,
}

impl PendingMotion {
    /// Something waits to be told.
    pub fn pending(&self) -> bool {
        self.moved || self.relative.is_some() || self.idle_due
    }
}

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
    /// A wheel binding's step (`limen_seat_v1.get_wheel_binding`): it
    /// matches no button.
    pub wheel: Option<super::wheel::WheelStep>,
}

/// The window a surface of `owner` belongs to, if any.
fn owner_window(owner: Owner) -> Option<NodeId> {
    match owner {
        Owner::Window(id) | Owner::Decoration(id) => Some(id),
        Owner::Shell(_) | Owner::View(_) | Owner::Layer(_) | Owner::Cursor | Owner::Lock => None,
    }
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
        owner_window(self.scene.surface_under(point)?.0.owner)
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
        // The cursor is drawn where the pointer is: one frame after the
        // dispatch, however many motions it brought.
        self.input.motion.cursor_moved = true;
        if let Some(op) = &mut self.input.pointer_op {
            op.delta = [x - op.start[0], y - op.start[1]];
            op.moved = true;
            return;
        }
        self.input.motion.moved = true;
    }

    /// `limen_seat_v1.warp_pointer`: the pointer moves to `(x, y)` as a
    /// motion would take it there (onto the nearest output), without
    /// relative motion and without counting towards the pointer's
    /// velocity. Not while the session is locked (the pointer is the
    /// lock's), during a pointer operation or with a button held (a drag
    /// is the person's), nor while the surface under the pointer holds it
    /// with an active pointer constraint (a game).
    pub(crate) fn warp_pointer(&mut self, x: f64, y: f64) {
        let constrained = self
            .input
            .pointer_focus
            .as_ref()
            .is_some_and(|s| self.pointer_constrained(s));
        if self.scene.lock.is_locked()
            || self.input.pointer_op.is_some()
            || !self.input.pressed_buttons.is_empty()
            || constrained
        {
            tracing::debug!("warp_pointer to {x}, {y}: ignored now");
            return;
        }
        self.flush_pointer_motion();
        self.handle_pointer_motion(x, y);
        // A jump is not a movement of the hand.
        self.input.pointer_trail.clear();
        self.flush_pointer_motion();
    }

    /// The relative motion of one event, summed with what waits (sent with
    /// the next motion told to clients).
    pub(crate) fn add_relative_motion(&mut self, delta: [f64; 2], delta_unaccel: [f64; 2]) {
        let m = &mut self.input.motion;
        let sum = m.relative.get_or_insert([0.0; 4]);
        sum[0] += delta[0];
        sum[1] += delta[1];
        sum[2] += delta_unaccel[0];
        sum[3] += delta_unaccel[1];
        m.relative_events += 1;
    }

    /// Pointer motion: idle notifications hear of it now if they have not
    /// for a while, else with the motion told to clients.
    pub(crate) fn idle_activity_from_motion(&mut self) {
        let m = &mut self.input.motion;
        if m.idle_told.is_some_and(|t| t.elapsed() < IDLE_NOTIFY_EVERY) {
            m.idle_due = true;
            return;
        }
        m.idle_due = false;
        m.idle_told = Some(Instant::now());
        self.idle_activity();
    }

    /// Activity other than motion: idle notifications hear of it now.
    pub(crate) fn idle_activity_now(&mut self) {
        self.input.motion.idle_due = false;
        self.input.motion.idle_told = Some(Instant::now());
        self.idle_activity();
    }

    /// The frame period of the output under the pointer.
    fn motion_period(&self) -> Duration {
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        self.scene
            .output_at(point)
            .and_then(|o| o.current_mode())
            .map(|m| m.refresh)
            .filter(|r| *r > 0)
            .map_or(DEFAULT_PERIOD, |mhz| {
                Duration::from_nanos(1_000_000_000_000 / u64::from(mhz.unsigned_abs()))
            })
    }

    /// After every dispatch: the cursor's frame, and the motion told to
    /// clients if a frame period has passed since they were last told,
    /// else at its end.
    pub(crate) fn pointer_after_dispatch(&mut self) {
        if std::mem::take(&mut self.input.motion.cursor_moved) {
            self.cursor_moved();
        }
        if !self.input.motion.pending() || self.input.motion.timer.is_some() {
            return;
        }
        let period = self.motion_period();
        let due = self
            .input
            .motion
            .flushed
            .map_or(Duration::ZERO, |t| period.saturating_sub(t.elapsed()));
        if due.is_zero() {
            self.flush_pointer_motion();
            return;
        }
        let timer = self
            .loop_handle
            .insert_source(Timer::from_duration(due), |_, _, state| {
                crate::wakes::woke("pointer-motion");
                state.input.motion.timer = None;
                state.flush_pointer_motion();
                TimeoutAction::Drop
            });
        match timer {
            Ok(token) => self.input.motion.timer = Some(token),
            Err(err) => {
                tracing::error!("cannot insert the pointer motion timer: {err}");
                self.flush_pointer_motion();
            }
        }
    }

    /// After a dispatch that brought only pointer motion (no other input, no
    /// client request, no timer: see `Limen::after_dispatch`), what the
    /// motion needs: the cursor's frame, the motion told to clients when it
    /// is due, the pointer's watches, the clients' sockets flushed. False
    /// (and the whole of `after_dispatch` runs) when the motion may have
    /// changed more: a pointer operation the window manager follows, a
    /// pointer region (hot corner) entered or left, a drag, a popup grab,
    /// a capture following the pointer, the lock, and the dispatch that
    /// tells clients (focus may move).
    pub(crate) fn after_motion_only_dispatch(&mut self) -> bool {
        if self.input.pointer_op.is_some()
            || self.input.popup_grab.is_some()
            || self.clients.selection.dnd_icon.is_some()
            || self.scene.lock.is_locked()
            || self.capture.has_sessions()
            || self.wm_pointer_region_changed()
        {
            return false;
        }
        let telling = self.input.motion.pending()
            && self.input.motion.timer.is_none()
            && self
                .input
                .motion
                .flushed
                .is_none_or(|t| t.elapsed() >= self.motion_period());
        if telling {
            return false;
        }
        self.pointer_after_dispatch();
        self.cursor_plane_after_dispatch();
        self.pointer_position_after_dispatch();
        if let Err(err) = self.display_handle.flush_clients() {
            tracing::warn!("flushing clients: {err}");
        }
        true
    }

    /// What the end of a dispatch and of the motion's period do, at once:
    /// the cursor moved and the motion that waits told to clients. For
    /// tests, which check what clients hear rather than the pace
    /// (`tests/clients/pointer_rate.rs` checks the pace).
    pub fn pointer_motion_now(&mut self) {
        if std::mem::take(&mut self.input.motion.cursor_moved) {
            self.cursor_moved();
        }
        self.flush_pointer_motion();
    }

    /// Tells clients the motion that waits: the relative motion summed, the
    /// pointer's position (one hit test), a frame. Before any other input
    /// event, and paced after dispatches (`pointer_after_dispatch`).
    pub(crate) fn flush_pointer_motion(&mut self) {
        if !self.input.motion.pending() {
            return;
        }
        if let Some(token) = self.input.motion.timer.take() {
            self.loop_handle.remove(token);
        }
        if std::mem::take(&mut self.input.motion.idle_due) {
            self.input.motion.idle_told = Some(Instant::now());
            self.idle_activity();
        }
        let relative = self.input.motion.relative.take();
        let moved = std::mem::take(&mut self.input.motion.moved);
        if relative.is_none() && !moved {
            return;
        }
        crate::wakes::count("pointer-flushes", 1);
        self.input.motion.flushed = Some(Instant::now());
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        if let Some(sum) = relative
            && self.input.pointer_op.is_none()
        {
            let rest = &mut self.input.motion.relative_rest;
            let mut sent = [0.0; 4];
            for i in 0..4 {
                let v = sum[i] + rest[i];
                sent[i] = (v * 256.0).round() / 256.0;
                rest[i] = v - sent[i];
            }
            let [dx, dy, ux, uy] = sent;
            let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
            let focus = self
                .scene
                .surface_under(point)
                .map(|(surface, local)| (surface.surface, point - local));
            let utime = u64::from(self.input.time_ms()) * 1000;
            crate::wakes::pointer_sent(focus.as_ref().map(|(s, _)| s), 1);
            pointer.relative_motion(
                self,
                focus,
                &smithay::input::pointer::RelativeMotionEvent {
                    delta: (dx, dy).into(),
                    delta_unaccel: (ux, uy).into(),
                    utime,
                },
            );
        }
        if moved && self.input.pointer_op.is_none() {
            // Motion, frame, and the constraint under the pointer.
            self.update_pointer_focus();
            // What was picked is the scene as it is now.
            self.input.repicked_generation = self.generation;
        } else {
            crate::wakes::pointer_sent(pointer.current_focus().as_ref(), 1);
            pointer.frame(self);
        }
        self.popup_gone();
    }

    /// Sends the pointer's position to the surface under it.
    pub(crate) fn update_pointer_focus(&mut self) {
        let Some(pointer) = self.seat.get_pointer() else {
            return;
        };
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        // Where the pointer is now is told here.
        self.input.motion.moved = false;
        let focus = if self.input.pointer_op.is_some() {
            None
        } else {
            // smithay gives the client `location - focus origin`; with the
            // origin chosen this way that is the surface-local point, also
            // for scaled nodes.
            let under = self.scene.surface_under(point);
            self.input.pointer_window = under.as_ref().and_then(|(s, _)| owner_window(s.owner));
            under.map(|(surface, local)| (surface.surface, point - local))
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
        // Motion waiting to be told picks the surface when it is.
        if self.input.motion.moved {
            return;
        }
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
        if self.input.pointer_op.is_some() {
            return Repick::Unchanged;
        }
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        let under = self.scene.surface_under(point);
        // The window under the pointer, as the window manager is told it,
        // follows the scene also during a grab.
        self.input.pointer_window = under.as_ref().and_then(|(s, _)| owner_window(s.owner));
        if pointer.is_grabbed() || !self.input.pressed_buttons.is_empty() {
            return Repick::Unchanged;
        }
        let under = under.map(|(surface, local)| (surface.surface, point - local));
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
                .find(|b| b.wheel.is_none() && b.button == button && b.modifiers == modifiers)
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
        // The person turned to what they pressed, or to nothing
        // (`input::rights`).
        if pressed {
            let on = pointer.current_focus();
            self.held_grab_press(on.as_ref());
            self.rights.pressed(serial, on.as_ref());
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
        if self.wheel_bindings_take(source, amount, v120, stop) {
            return;
        }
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

    /// The window manager's wheel bindings (`input::wheel`): while an
    /// enabled one of this source matches the modifiers held, the scroll is
    /// theirs (true: no client gets it) and each step it completes is the
    /// pressed and released of the binding of that direction, if there is
    /// one. Not while locked, during a pointer operation, or while the
    /// surface with keyboard focus has an active shortcuts inhibitor (a
    /// virtual machine, a remote desktop, Settings recording a shortcut:
    /// it gets the scroll, as it gets the keys); input is not held for it.
    fn wheel_bindings_take(
        &mut self,
        source: AxisSource,
        amount: [f64; 2],
        v120: (Option<i32>, Option<i32>),
        stop: bool,
    ) -> bool {
        use super::wheel::WheelSource;
        let class = match source {
            AxisSource::Wheel | AxisSource::WheelTilt => WheelSource::Wheel,
            AxisSource::Finger => WheelSource::Touchpad,
            AxisSource::Continuous => return false,
        };
        let bindings: Vec<PointerBindingSpec> = if self.scene.lock.is_locked()
            || self.input.pointer_op.is_some()
            || self.shortcuts_inhibited()
        {
            Vec::new()
        } else {
            let modifiers = self.active_modifiers();
            self.wm_enabled_pointer_bindings()
                .into_iter()
                .filter(|b| b.modifiers == modifiers && b.wheel.is_some_and(|w| w.source == class))
                .collect()
        };
        if bindings.is_empty() {
            self.input.wheel.reset(class);
            return false;
        }
        let delta = match class {
            // A wheel without value120 (an old driver): 15 of its axis
            // value make a notch, as libinput reports one.
            WheelSource::Wheel => [
                v120.0.map_or(amount[0] * 8.0, f64::from),
                v120.1.map_or(amount[1] * 8.0, f64::from),
            ],
            WheelSource::Touchpad => amount,
        };
        let steps = self.input.wheel.add(class, self.active_modifiers(), delta);
        if stop {
            self.input.wheel.reset(class);
        }
        if !steps.is_empty() {
            let window = self.window_under_pointer();
            let at = self.input.pointer;
            for step in steps {
                // The binding made last wins, as for buttons.
                if let Some(b) = bindings.iter().rev().find(|b| b.wheel == Some(step)) {
                    self.wm_pointer_binding_pressed(b.id, window, at);
                    self.wm_pointer_binding_released(b.id);
                }
            }
        }
        true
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
        // What moved before the operation goes to the clients first.
        self.flush_pointer_motion();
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
