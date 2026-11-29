//! Touchpad gestures for the window manager (`limen_gesture_binding_v1`).
//!
//! A gesture whose kind and number of fingers match an enabled gesture
//! binding, begun while exactly the binding's modifiers are held, belongs to
//! the binding from its begin to its end: no client sees any of it, and the
//! window manager gets `begin`, `update` (totals since begin, merged between
//! updates) and `end` (with a velocity estimate), delivered with updates as
//! pointer operations are. Gestures no binding takes go to the surface with
//! pointer focus as before (`protocol::pointer_ext`).

use std::collections::VecDeque;

use super::keyboard::BINDING_MODIFIERS;
use crate::{Limen, protocol::pointer_ext::Gesture};

/// How far back the end velocity of a gesture looks, in seconds.
const VELOCITY_WINDOW: f64 = 0.1;

/// The kind of a gesture, as `limen_seat_v1.gesture_kind` numbers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GestureKind {
    Swipe = 0,
    Pinch = 1,
    Hold = 2,
}

impl GestureKind {
    pub fn from_wire(kind: u32) -> Option<Self> {
        match kind {
            0 => Some(Self::Swipe),
            1 => Some(Self::Pinch),
            2 => Some(Self::Hold),
            _ => None,
        }
    }
}

/// An enabled gesture binding, as the matcher sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GestureBindingSpec {
    pub id: u64,
    pub kind: GestureKind,
    pub fingers: u32,
    pub modifiers: u32,
}

/// A gesture's state since its begin, as `limen_gesture_binding_v1.update`
/// reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GestureTotals {
    /// Accelerated motion of the fingers' centre.
    pub delta: [f64; 2],
    /// The same without acceleration.
    pub delta_unaccelerated: [f64; 2],
    /// Relative to begin (libinput's scale is already absolute).
    pub scale: f64,
    /// Degrees, clockwise, summed.
    pub rotation: f64,
}

impl Default for GestureTotals {
    fn default() -> Self {
        Self {
            delta: [0.0; 2],
            delta_unaccelerated: [0.0; 2],
            scale: 1.0,
            rotation: 0.0,
        }
    }
}

/// A gesture a binding holds.
#[derive(Debug, Clone)]
pub struct HeldGesture {
    /// The binding; `None` once it was destroyed (the rest of the gesture is
    /// still withheld, without events).
    pub binding: Option<u64>,
    pub kind: GestureKind,
    pub totals: GestureTotals,
    /// Recent totals with their time in seconds, for the end velocity.
    trail: VecDeque<(f64, [f64; 2])>,
}

/// The binding (the one created last, if several) that a gesture of `kind`
/// with `fingers` matches under `modifiers`.
pub fn match_gesture_binding(
    bindings: &[GestureBindingSpec],
    kind: GestureKind,
    fingers: u32,
    modifiers: u32,
) -> Option<u64> {
    bindings
        .iter()
        .rev()
        .find(|b| b.kind == kind && b.fingers == fingers && b.modifiers == modifiers)
        .map(|b| b.id)
}

/// The velocity of a trail of positions over its time span.
fn trail_velocity(trail: &VecDeque<(f64, [f64; 2])>) -> [f64; 2] {
    match (trail.front(), trail.back()) {
        (Some((t0, p0)), Some((t1, p1))) if t1 > t0 => {
            let dt = t1 - t0;
            [(p1[0] - p0[0]) / dt, (p1[1] - p0[1]) / dt]
        }
        _ => [0.0, 0.0],
    }
}

impl Limen {
    /// Offers a gesture to the window manager's gesture bindings. Returns
    /// true when a binding holds it (the gesture is not for clients).
    pub(crate) fn gesture_for_bindings(&mut self, gesture: Gesture) -> bool {
        // While locked the window manager hears nothing of the touchpad: a
        // gesture a binding held when the lock began goes on being withheld
        // without events, and its `end` (cancelled) comes after the unlock.
        if self.scene.lock.is_locked()
            && let Some(held) = &mut self.input.gesture
            && let Some(id) = held.binding.take()
        {
            self.input.gesture_cancelled_by_lock = Some(id);
        }
        let begin = match gesture {
            Gesture::SwipeBegin { fingers } => Some((GestureKind::Swipe, fingers)),
            Gesture::PinchBegin { fingers } => Some((GestureKind::Pinch, fingers)),
            Gesture::HoldBegin { fingers } => Some((GestureKind::Hold, fingers)),
            _ => None,
        };
        if let Some((kind, fingers)) = begin {
            // libinput ends a gesture before the next begins; a held one
            // that did not end counts as cancelled.
            if self.input.gesture.is_some() {
                self.end_held_gesture(true);
            }
            let bindings = if self.scene.lock.is_locked() {
                Vec::new()
            } else {
                self.wm_enabled_gesture_bindings()
            };
            let modifiers = self.active_modifiers() & BINDING_MODIFIERS;
            let Some(id) = match_gesture_binding(&bindings, kind, fingers, modifiers) else {
                return false;
            };
            self.input.gesture = Some(HeldGesture {
                binding: Some(id),
                kind,
                totals: GestureTotals::default(),
                trail: VecDeque::new(),
            });
            let window = self.window_under_pointer();
            let at = self.input.pointer;
            self.wm_gesture_begin(id, window, at);
            return true;
        }
        let Some(held) = &mut self.input.gesture else {
            return false;
        };
        match gesture {
            Gesture::SwipeUpdate {
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            } => {
                held.totals.delta[0] += dx;
                held.totals.delta[1] += dy;
                held.totals.delta_unaccelerated[0] += dx_unaccel;
                held.totals.delta_unaccelerated[1] += dy_unaccel;
            }
            Gesture::PinchUpdate {
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
                scale,
                rotation,
            } => {
                held.totals.delta[0] += dx;
                held.totals.delta[1] += dy;
                held.totals.delta_unaccelerated[0] += dx_unaccel;
                held.totals.delta_unaccelerated[1] += dy_unaccel;
                held.totals.scale = scale;
                held.totals.rotation += rotation;
            }
            Gesture::SwipeEnd { cancelled }
            | Gesture::PinchEnd { cancelled }
            | Gesture::HoldEnd { cancelled } => {
                self.end_held_gesture(cancelled);
                return true;
            }
            _ => return true,
        }
        let now = self.backend.now().as_secs_f64();
        held.trail.push_back((now, held.totals.delta));
        while held
            .trail
            .front()
            .is_some_and(|(t, _)| now - t > VELOCITY_WINDOW)
        {
            held.trail.pop_front();
        }
        if let Some(id) = held.binding {
            let totals = held.totals;
            self.wm_gesture_update(id, totals);
        }
        true
    }

    /// After an unlock: the end of a gesture the lock cut off.
    pub(crate) fn gesture_after_unlock(&mut self) {
        if self.scene.lock.is_locked() {
            return;
        }
        if let Some(id) = self.input.gesture_cancelled_by_lock.take() {
            self.wm_gesture_end(id, true, [0.0, 0.0]);
        }
    }

    /// The held gesture ends: `end` with the velocity of its last moments.
    fn end_held_gesture(&mut self, cancelled: bool) {
        let Some(held) = self.input.gesture.take() else {
            return;
        };
        // A gesture that has not moved for a while is at rest.
        let now = self.backend.now().as_secs_f64();
        let recent = held
            .trail
            .back()
            .is_some_and(|(t, _)| now - t <= VELOCITY_WINDOW);
        let velocity = if recent {
            trail_velocity(&held.trail)
        } else {
            [0.0, 0.0]
        };
        if let Some(id) = held.binding {
            self.wm_gesture_end(id, cancelled, velocity);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_newest_matching_binding_takes_the_gesture() {
        let bindings = [
            GestureBindingSpec {
                id: 1,
                kind: GestureKind::Swipe,
                fingers: 3,
                modifiers: 0,
            },
            GestureBindingSpec {
                id: 2,
                kind: GestureKind::Swipe,
                fingers: 3,
                modifiers: 0,
            },
            GestureBindingSpec {
                id: 3,
                kind: GestureKind::Pinch,
                fingers: 4,
                modifiers: 64,
            },
        ];
        assert_eq!(
            match_gesture_binding(&bindings, GestureKind::Swipe, 3, 0),
            Some(2)
        );
        assert_eq!(
            match_gesture_binding(&bindings, GestureKind::Swipe, 4, 0),
            None
        );
        assert_eq!(
            match_gesture_binding(&bindings, GestureKind::Pinch, 4, 64),
            Some(3)
        );
        assert_eq!(
            match_gesture_binding(&bindings, GestureKind::Pinch, 4, 0),
            None,
            "the modifiers must match exactly"
        );
        assert_eq!(GestureKind::from_wire(2), Some(GestureKind::Hold));
        assert_eq!(GestureKind::from_wire(3), None);
    }

    #[test]
    fn the_end_velocity_comes_from_the_trail() {
        let trail: VecDeque<(f64, [f64; 2])> = [
            (1.0, [0.0, 0.0]),
            (1.05, [30.0, -5.0]),
            (1.1, [60.0, -10.0]),
        ]
        .into();
        let v = trail_velocity(&trail);
        assert!((v[0] - 600.0).abs() < 1e-6 && (v[1] + 100.0).abs() < 1e-6);
        assert_eq!(trail_velocity(&VecDeque::new()), [0.0, 0.0]);
    }
}
