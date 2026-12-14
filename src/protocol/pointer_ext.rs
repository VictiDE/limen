//! Pointer extensions: `zwp_pointer_constraints_v1` (lock and confine),
//! `zwp_relative_pointer_v1`, `zwp_pointer_gestures_v1` (touchpad swipe,
//! pinch and hold passed through from libinput), and `wl_touch`.
//!
//! - **Relative motion.** Devices that move by deltas (mice, touchpads)
//!   send [`InputEvent::PointerRelative`](crate::input::InputEvent): the
//!   focused client gets `relative_motion` (accelerated and raw), then the
//!   pointer moves, clamped to the output, unless a constraint says
//!   otherwise. Absolute devices (tablets in mouse mode, the debug socket's
//!   `pointer X Y`) send no relative motion.
//! - **Constraints.** A constraint activates when its surface has pointer
//!   focus and the pointer is inside the constraint's region (all of the
//!   surface by default); smithay deactivates it when the pointer leaves the
//!   surface. While a lock is active the pointer stays where it is and only
//!   relative motion is sent; while a confinement is active the pointer
//!   cannot leave the region. When a lock ends, a position hint the client
//!   committed (`set_cursor_position_hint`) moves the pointer there.
//! - **Gestures** go to the surface with pointer focus, as libinput reports
//!   them, through smithay's pointer (so a grab sees them), unless a gesture
//!   binding of the window manager takes them (`input::gesture`).
//! - **Touch.** Touch points hit-test like the pointer (input regions
//!   included) and stay with the surface they went down on.

use smithay::{
    delegate_pointer_constraints, delegate_pointer_gestures, delegate_relative_pointer,
    input::{
        pointer::{
            GestureHoldBeginEvent, GestureHoldEndEvent, GesturePinchBeginEvent,
            GesturePinchEndEvent, GesturePinchUpdateEvent, GestureSwipeBeginEvent,
            GestureSwipeEndEvent, GestureSwipeUpdateEvent, PointerHandle,
        },
        touch::{DownEvent, MotionEvent as TouchMotionEvent, UpEvent},
    },
    reexports::wayland_server::{DisplayHandle, protocol::wl_surface::WlSurface},
    utils::{Logical, Point, SERIAL_COUNTER},
    wayland::{
        pointer_constraints::{
            PointerConstraint, PointerConstraintsHandler, PointerConstraintsState,
            with_pointer_constraint,
        },
        pointer_gestures::PointerGesturesState,
        relative_pointer::RelativePointerManagerState,
    },
};

use crate::Limen;

/// A touchpad gesture, as libinput reports it: deltas accelerated and
/// without acceleration.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Gesture {
    SwipeBegin {
        fingers: u32,
    },
    SwipeUpdate {
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
    },
    SwipeEnd {
        cancelled: bool,
    },
    PinchBegin {
        fingers: u32,
    },
    PinchUpdate {
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
        scale: f64,
        rotation: f64,
    },
    PinchEnd {
        cancelled: bool,
    },
    HoldBegin {
        fingers: u32,
    },
    HoldEnd {
        cancelled: bool,
    },
}

/// A touch event; positions are global logical coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Touch {
    Down { slot: u32, x: f64, y: f64 },
    Motion { slot: u32, x: f64, y: f64 },
    Up { slot: u32 },
    Frame,
    Cancel,
}

/// The globals of this module.
#[derive(Debug)]
pub struct PointerGlobals {
    pub constraints: PointerConstraintsState,
    pub relative: RelativePointerManagerState,
    pub gestures: PointerGesturesState,
    /// The surface each touch point went down on, with the offset from
    /// global to surface-local coordinates.
    touch_focus: std::collections::HashMap<u32, (WlSurface, Point<f64, Logical>)>,
    /// Where the client of an active lock last said its cursor is (global
    /// coordinates); the pointer goes there once the lock has ended.
    lock_hint: Option<[f64; 2]>,
}

impl PointerGlobals {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            constraints: PointerConstraintsState::new::<Limen>(dh),
            relative: RelativePointerManagerState::new::<Limen>(dh),
            gestures: PointerGesturesState::new::<Limen>(dh),
            touch_focus: Default::default(),
            lock_hint: None,
        }
    }
}

/// What the active constraint of the focused surface does to motion.
enum Active {
    None,
    Locked,
    /// Confined to the surface's rectangle on screen and, if it has one,
    /// the constraint's region (surface-local).
    Confined {
        rect: [f64; 4],
        logical: [f64; 2],
        region: Option<smithay::wayland::compositor::RegionAttributes>,
    },
}

impl Limen {
    fn pointer_handle(&self) -> Option<PointerHandle<Self>> {
        self.seat.get_pointer()
    }

    /// Whether a pointer constraint (lock or confinement) of `surface` is
    /// active.
    pub(crate) fn pointer_constrained(&self, surface: &WlSurface) -> bool {
        let Some(pointer) = self.pointer_handle() else {
            return false;
        };
        with_pointer_constraint(surface, &pointer, |c| c.is_some_and(|c| c.is_active()))
    }

    /// The constraint of the surface with pointer focus, if active.
    fn active_constraint(&self) -> Active {
        let (Some(pointer), Some(surface)) = (self.pointer_handle(), &self.input.pointer_focus)
        else {
            return Active::None;
        };
        let kind = with_pointer_constraint(surface, &pointer, |constraint| {
            let constraint = constraint?;
            if !constraint.is_active() {
                return None;
            }
            Some(match &*constraint {
                PointerConstraint::Locked(_) => None,
                PointerConstraint::Confined(confined) => Some(confined.region().cloned()),
            })
        });
        match kind {
            None => Active::None,
            Some(None) => Active::Locked,
            Some(Some(region)) => {
                let drawn = self
                    .scene
                    .visible_surfaces()
                    .into_iter()
                    .find(|s| &s.surface == surface);
                match drawn {
                    Some(s) => Active::Confined {
                        rect: s.dst,
                        logical: s.logical_size,
                        region,
                    },
                    None => Active::None,
                }
            }
        }
    }

    /// Activates the constraint of the surface under the pointer if the
    /// pointer is inside its region. Called after the pointer focus or
    /// position changed and when a constraint is made.
    pub(crate) fn update_pointer_constraint(&mut self) {
        // No constraint while locked (smithay released the session's when
        // the pointer left their surfaces).
        if self.scene.lock.is_locked() {
            return;
        }
        let (Some(pointer), Some(surface)) =
            (self.pointer_handle(), self.input.pointer_focus.clone())
        else {
            return;
        };
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        let local = self
            .scene
            .surface_under(point)
            .filter(|(s, _)| s.surface == surface)
            .map(|(_, local)| local);
        let Some(local) = local else {
            return;
        };
        // A look's part's (or a plugin's) surfaces never lock or confine
        // the pointer: a part could keep the person's pointer from every
        // other control. (A shell look's, a program's, may.)
        if smithay::reexports::wayland_server::Resource::client(&surface)
            .is_some_and(|c| crate::protocol::security::is_withheld(&c))
        {
            return;
        }
        with_pointer_constraint(&surface, &pointer, |constraint| {
            let Some(constraint) = constraint else {
                return;
            };
            if constraint.is_active() {
                return;
            }
            let inside = constraint.region().is_none_or(|region| {
                region.contains(Point::from((
                    local.x.floor() as i32,
                    local.y.floor() as i32,
                )))
            });
            if inside {
                constraint.activate();
            }
        });
    }

    /// The pointer moved by a delta (`delta_unaccel`: before acceleration).
    /// The relative motion is summed with what waits to be sent and the
    /// pointer moves, within its constraint; clients hear of both with the
    /// next motion told (`input::pointer`, coalescing).
    pub(crate) fn handle_pointer_relative(&mut self, delta: [f64; 2], delta_unaccel: [f64; 2]) {
        if self.pointer_handle().is_none() {
            return;
        }
        if self.input.pointer_op.is_none() {
            self.add_relative_motion(delta, delta_unaccel);
        }
        let constraint = self.active_constraint();
        if !matches!(constraint, Active::Locked)
            && let Some(hint) = self.clients.pointer.lock_hint.take()
        {
            // A lock ended: the pointer continues where the client drew it.
            self.handle_pointer_motion(hint[0], hint[1]);
            return;
        }
        let point: Point<f64, Logical> = (self.input.pointer[0], self.input.pointer[1]).into();
        // Within the layout: into another output where one is, else along
        // the edge of the nearest (no corner between outputs of different
        // sizes holds the pointer).
        let inside = self
            .scene
            .nearest_in_layout((point.x + delta[0], point.y + delta[1]).into());
        let mut next = [inside.x, inside.y];
        match constraint {
            // The relative motion still goes (with its frame).
            Active::Locked => return,
            Active::Confined {
                rect,
                logical,
                region,
            } => {
                let [x, y, w, h] = rect;
                next[0] = next[0].clamp(x, x + (w - 1.0).max(0.0));
                next[1] = next[1].clamp(y, y + (h - 1.0).max(0.0));
                if let Some(region) = region
                    && w > 0.0
                    && h > 0.0
                {
                    let local = Point::<i32, Logical>::from((
                        ((next[0] - x) * logical[0] / w).floor() as i32,
                        ((next[1] - y) * logical[1] / h).floor() as i32,
                    ));
                    if !region.contains(local) {
                        // Moving out of the region: stay.
                        return;
                    }
                }
            }
            Active::None => {}
        }
        self.handle_pointer_motion(next[0], next[1]);
    }

    /// A touchpad gesture: to the window manager's gesture binding that
    /// holds it (`input::gesture`), else to the surface with pointer focus.
    pub(crate) fn handle_gesture(&mut self, gesture: Gesture) {
        if self.gesture_for_bindings(gesture) {
            return;
        }
        let Some(pointer) = self.pointer_handle() else {
            return;
        };
        let time = self.input.time_ms();
        let serial = SERIAL_COUNTER.next_serial();
        match gesture {
            Gesture::SwipeBegin { fingers } => pointer.gesture_swipe_begin(
                self,
                &GestureSwipeBeginEvent {
                    serial,
                    time,
                    fingers,
                },
            ),
            Gesture::SwipeUpdate { dx, dy, .. } => pointer.gesture_swipe_update(
                self,
                &GestureSwipeUpdateEvent {
                    time,
                    delta: (dx, dy).into(),
                },
            ),
            Gesture::SwipeEnd { cancelled } => pointer.gesture_swipe_end(
                self,
                &GestureSwipeEndEvent {
                    serial,
                    time,
                    cancelled,
                },
            ),
            Gesture::PinchBegin { fingers } => pointer.gesture_pinch_begin(
                self,
                &GesturePinchBeginEvent {
                    serial,
                    time,
                    fingers,
                },
            ),
            Gesture::PinchUpdate {
                dx,
                dy,
                scale,
                rotation,
                ..
            } => pointer.gesture_pinch_update(
                self,
                &GesturePinchUpdateEvent {
                    time,
                    delta: (dx, dy).into(),
                    scale,
                    rotation,
                },
            ),
            Gesture::PinchEnd { cancelled } => pointer.gesture_pinch_end(
                self,
                &GesturePinchEndEvent {
                    serial,
                    time,
                    cancelled,
                },
            ),
            Gesture::HoldBegin { fingers } => pointer.gesture_hold_begin(
                self,
                &GestureHoldBeginEvent {
                    serial,
                    time,
                    fingers,
                },
            ),
            Gesture::HoldEnd { cancelled } => pointer.gesture_hold_end(
                self,
                &GestureHoldEndEvent {
                    serial,
                    time,
                    cancelled,
                },
            ),
        }
        pointer.frame(self);
    }

    /// Ends every touch point (the lock begins: a finger held on a
    /// session window must not go on drawing over the lock).
    pub(crate) fn cancel_touches(&mut self) {
        if self.clients.pointer.touch_focus.is_empty() {
            return;
        }
        self.clients.pointer.touch_focus.clear();
        if let Some(handle) = self.seat.get_touch() {
            handle.cancel(self);
        }
    }

    /// A touch event.
    pub(crate) fn handle_touch(&mut self, touch: Touch) {
        let Some(handle) = self.seat.get_touch() else {
            return;
        };
        let time = self.input.time_ms();
        match touch {
            Touch::Down { slot, x, y } => {
                let point: Point<f64, Logical> = (x, y).into();
                let Some((surface, local)) = self.scene.surface_under(point) else {
                    // A touch on nothing: the person turned away from what
                    // they touched before (`input::rights`).
                    self.rights.pressed(SERIAL_COUNTER.next_serial(), None);
                    return;
                };
                let origin = point - local;
                let serial = SERIAL_COUNTER.next_serial();
                if let Some(client) =
                    smithay::reexports::wayland_server::Resource::client(&surface.surface)
                {
                    self.clients.note_press(serial, client.id());
                }
                self.held_grab_press(Some(&surface.surface));
                self.rights.pressed(serial, Some(&surface.surface));
                self.clients
                    .pointer
                    .touch_focus
                    .insert(slot, (surface.surface.clone(), origin));
                handle.down(
                    self,
                    Some((surface.surface, origin)),
                    &DownEvent {
                        slot: Some(slot).into(),
                        location: point,
                        serial,
                        time,
                    },
                );
            }
            Touch::Motion { slot, x, y } => {
                let Some(focus) = self.clients.pointer.touch_focus.get(&slot).cloned() else {
                    return;
                };
                handle.motion(
                    self,
                    Some(focus),
                    &TouchMotionEvent {
                        slot: Some(slot).into(),
                        location: (x, y).into(),
                        time,
                    },
                );
            }
            Touch::Up { slot } => {
                if self.clients.pointer.touch_focus.remove(&slot).is_none() {
                    return;
                }
                handle.up(
                    self,
                    &UpEvent {
                        slot: Some(slot).into(),
                        serial: SERIAL_COUNTER.next_serial(),
                        time,
                    },
                );
            }
            Touch::Frame => handle.frame(self),
            Touch::Cancel => {
                self.clients.pointer.touch_focus.clear();
                handle.cancel(self);
            }
        }
    }
}

impl PointerConstraintsHandler for Limen {
    fn new_constraint(&mut self, _surface: &WlSurface, _pointer: &PointerHandle<Self>) {
        self.update_pointer_constraint();
    }

    fn cursor_position_hint(
        &mut self,
        surface: &WlSurface,
        pointer: &PointerHandle<Self>,
        location: Point<f64, Logical>,
    ) {
        // Where the client draws its own cursor while locked: when the lock
        // ends, the pointer goes there (`handle_pointer_relative`).
        let locked = with_pointer_constraint(surface, pointer, |c| {
            c.is_some_and(|c| c.is_active() && matches!(&*c, PointerConstraint::Locked(_)))
        });
        if !locked {
            return;
        }
        let drawn = self
            .scene
            .visible_surfaces()
            .into_iter()
            .find(|s| &s.surface == surface);
        if let Some(s) = drawn
            && s.logical_size[0] > 0.0
            && s.logical_size[1] > 0.0
        {
            let [x, y, w, h] = s.dst;
            self.clients.pointer.lock_hint = Some([
                x + location.x * w / s.logical_size[0],
                y + location.y * h / s.logical_size[1],
            ]);
        }
    }
}

delegate_pointer_constraints!(Limen);
delegate_relative_pointer!(Limen);
delegate_pointer_gestures!(Limen);
