//! Input: keyboard focus, key and pointer bindings, pointer focus and
//! pointer operations, on smithay's seat (xkbcommon keymaps).
//!
//! Events come from a backend through [`Limen::inject`]: the headless
//! backend's from tests, the DRM backend's from libinput devices; the nested
//! backend will forward its host's.
//!
//! After a binding triggers, the seat's further input is queued until the
//! window manager has finished the update that reported the binding (or a
//! timeout passes), so that the window manager can change focus or bindings
//! without racing later input.

pub mod feed;
pub mod focus;
pub mod gesture;
pub mod keyboard;
pub mod pointer;
pub mod remap;
pub mod seat;
pub mod switches;
pub mod wheel;

use std::collections::{HashMap, VecDeque};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface};

use crate::{Limen, scene::NodeId};

/// One input event from a backend.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// A key, by Linux evdev code (`KEY_A` = 30).
    Key { code: u32, pressed: bool },
    /// The pointer moved to a global position.
    PointerMotion { x: f64, y: f64 },
    /// A pointer button, by Linux code (`BTN_LEFT` = 0x110).
    PointerButton { button: u32, pressed: bool },
    /// Scrolling: continuous amounts in logical pixels, wheel steps in
    /// 1/120 of a detent; `stop` ends a finger scroll (kinetic scrolling).
    PointerAxis {
        source: smithay::backend::input::AxisSource,
        horizontal: f64,
        vertical: f64,
        v120: (Option<i32>, Option<i32>),
        stop: bool,
    },
    /// The pointer moved by a delta in logical pixels (mice, touchpads),
    /// accelerated and raw; constraints apply (`protocol::pointer_ext`).
    PointerRelative {
        dx: f64,
        dy: f64,
        dx_unaccel: f64,
        dy_unaccel: f64,
    },
    /// A touchpad gesture.
    Gesture(crate::protocol::pointer_ext::Gesture),
    /// A touch screen event.
    Touch(crate::protocol::pointer_ext::Touch),
}

/// Pointer motion, absolute or relative: coalesced (`pointer`).
fn is_motion(event: &InputEvent) -> bool {
    matches!(
        event,
        InputEvent::PointerMotion { .. } | InputEvent::PointerRelative { .. }
    )
}

/// What the window manager gave keyboard focus to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FocusTarget {
    #[default]
    None,
    Window(NodeId),
    Shell(NodeId),
    Layer(NodeId),
}

/// Input queued behind a triggered binding.
#[derive(Debug)]
pub struct InputHold {
    /// The update that reported the binding, once it started.
    pub reported_in: Option<u64>,
    timer: Option<RegistrationToken>,
}

/// A pointer operation (interactive move or resize) in progress.
#[derive(Debug, Clone, Copy, Default)]
pub struct PointerOp {
    /// Where the operation starts, as reported with `pointer_op_started`:
    /// the press of the held button, or the pointer if none was held.
    pub start: [f64; 2],
    /// Total motion since the start.
    pub delta: [f64; 2],
    /// The motion has changed since it was last reported.
    pub moved: bool,
    pub released: bool,
}

#[derive(Debug, Default)]
pub struct InputState {
    /// Focus as the window manager set it (or the fallback).
    pub wm_focus: FocusTarget,
    /// The surface that has keyboard focus now.
    pub keyboard_focus: Option<WlSurface>,
    /// The popup grab that holds the keyboard (and the pointer), if any
    /// (`protocol::popup`): ended by limen as soon as its popups are gone.
    pub popup_grab: Option<smithay::desktop::PopupGrab<crate::Limen>>,
    /// The popup grab invariant (`Limen::popup_grab_consistent`) was found
    /// broken after a dispatch and said; said again only after it held.
    pub grab_invariant_said: bool,
    /// The window shown as activated: the focused one, mapped or not.
    pub activated: Option<NodeId>,
    /// Keys whose press went to a binding: the release goes there too. The
    /// value is the binding, `None` when it was destroyed since.
    pub swallowed_keys: HashMap<u32, Option<u64>>,
    pub swallowed_buttons: HashMap<u32, Option<u64>>,
    pub hold: Option<InputHold>,
    pub queue: VecDeque<InputEvent>,
    /// Global pointer position.
    pub pointer: [f64; 2],
    /// The pointer position last told to the window manager.
    pub reported_pointer: Option<[f64; 2]>,
    pub pointer_focus: Option<WlSurface>,
    /// The surface and its origin limen last gave the pointer (smithay's
    /// pointer keeps them to itself).
    pub pointer_focus_at: Option<(
        WlSurface,
        smithay::utils::Point<f64, smithay::utils::Logical>,
    )>,
    /// The scene's generation when the pointer's surface was last picked
    /// again without input (`Limen::repick_pointer_if_due`), whether
    /// anything moved at the last frame, and whether something asks for a
    /// pick anyway (a frame of motion, a button let go, a constraint that
    /// held it).
    pub repicked_generation: u64,
    pub repick_moving: bool,
    pub repick_due: bool,
    pub pressed_buttons: Vec<u32>,
    /// Where the pointer was at the latest button press: where a drag
    /// started by that press begins.
    pub press_position: [f64; 2],
    pub pointer_op: Option<PointerOp>,
    /// Recent pointer positions with their time in seconds, for the release
    /// velocity of a pointer operation.
    pub pointer_trail: VecDeque<(f64, [f64; 2])>,
    /// The touchpad gesture a gesture binding holds (`input::gesture`).
    pub gesture: Option<gesture::HeldGesture>,
    /// The binding of a gesture the lock cut off: its `end` comes after
    /// the unlock.
    pub gesture_cancelled_by_lock: Option<u64>,
    /// The keymap's layout names, as last read (`Limen::refresh_keyboard_layouts`).
    pub layout_names: Vec<String>,
    /// Caps Lock (1) and Num Lock (2) as the keyboard's indicators show
    /// them, as last read (`Limen::refresh_keyboard_locks`).
    pub keyboard_locks: u32,
    /// Lid and tablet-mode switches (`input::switches`).
    pub switches: switches::Switches,
    /// Key remaps (`input::remap`).
    pub remap: remap::Remapper,
    /// A test's pointer at a mouse's report rate (`feed`).
    pub feed: feed::Feed,
    /// Pointer motion not yet told to clients (`pointer`).
    pub motion: pointer::PendingMotion,
    /// Scrolling added up towards the window manager's wheel bindings
    /// (`input::wheel`).
    pub wheel: wheel::WheelSteps,
    /// An input event other than pointer motion came in this dispatch.
    pub other_input: bool,
    /// The window under the pointer when the surface under it was last
    /// picked: what the window manager is told (`pointer_window`).
    pub pointer_window: Option<NodeId>,
    /// Milliseconds for input event timestamps.
    start: Option<std::time::Instant>,
}

impl InputState {
    pub fn time_ms(&mut self) -> u32 {
        let start = *self.start.get_or_insert_with(std::time::Instant::now);
        start.elapsed().as_millis() as u32
    }
}

impl Limen {
    /// Feeds one input event into the seat, as a backend would. While input
    /// is held behind a triggered binding, the event is queued.
    pub fn inject(&mut self, event: InputEvent) {
        // Monitors powered off come on again; the event then goes where it
        // would have gone (`output::power`).
        crate::wakes::count("input-events", 1);
        let _timed = crate::wakes::timed("input");
        self.power_wake(&event);
        if is_motion(&event) && !self.power.any_off() {
            self.idle_activity_from_motion();
        } else {
            // Anything but motion may change anything: the whole of
            // `after_dispatch` runs after it.
            self.input.other_input = true;
            self.idle_activity_now();
        }
        if self.input.hold.is_some() {
            self.input.queue.push_back(event);
            return;
        }
        self.process_input(event);
    }

    fn process_input(&mut self, event: InputEvent) {
        if is_motion(&event) {
            // Coalesced: told to clients after the dispatch (`pointer`).
            match event {
                InputEvent::PointerMotion { x, y } => self.handle_pointer_motion(x, y),
                InputEvent::PointerRelative {
                    dx,
                    dy,
                    dx_unaccel,
                    dy_unaccel,
                } => self.handle_pointer_relative([dx, dy], [dx_unaccel, dy_unaccel]),
                _ => {}
            }
            return;
        }
        // Motion before this event reaches clients before it.
        self.flush_pointer_motion();
        match event {
            InputEvent::Key { code, pressed } => self.handle_key(code, pressed),
            InputEvent::PointerMotion { x, y } => self.handle_pointer_motion(x, y),
            InputEvent::PointerButton { button, pressed } => {
                self.handle_pointer_button(button, pressed)
            }
            InputEvent::PointerAxis {
                source,
                horizontal,
                vertical,
                v120,
                stop,
            } => self.handle_pointer_axis(source, [horizontal, vertical], v120, stop),
            InputEvent::PointerRelative {
                dx,
                dy,
                dx_unaccel,
                dy_unaccel,
            } => self.handle_pointer_relative([dx, dy], [dx_unaccel, dy_unaccel]),
            InputEvent::Gesture(gesture) => self.handle_gesture(gesture),
            InputEvent::Touch(touch) => self.handle_touch(touch),
        }
        // A press outside a grab's popups dismisses them (smithay's pointer
        // grab): the grab ends with the event, not after the dispatch.
        self.popup_gone();
    }

    /// Queues the seat's further input until the update that reports the
    /// binding that just triggered is finished, for at most the input hold
    /// timeout.
    pub(crate) fn hold_input(&mut self) {
        if self.input.hold.is_some() {
            return;
        }
        let timeout = self.wm.timeouts.input;
        let timer = self
            .loop_handle
            .insert_source(Timer::from_duration(timeout), |_, _, state| {
                crate::wakes::woke("input-hold");
                tracing::debug!("input hold timed out");
                if let Some(hold) = &mut state.input.hold {
                    hold.timer = None;
                }
                state.release_input();
                TimeoutAction::Drop
            })
            .ok();
        self.input.hold = Some(InputHold {
            reported_in: None,
            timer,
        });
    }

    /// Ends the input hold and processes queued input, until a binding
    /// holds input again.
    pub(crate) fn release_input(&mut self) {
        let Some(hold) = self.input.hold.take() else {
            return;
        };
        if let Some(timer) = hold.timer {
            self.loop_handle.remove(timer);
        }
        while self.input.hold.is_none() {
            let Some(event) = self.input.queue.pop_front() else {
                break;
            };
            self.process_input(event);
        }
    }

    /// Works out which surface gets keyboard focus and tells the seat.
    /// Returns the windows whose activated state changed (they need a
    /// configure).
    ///
    /// A window the window manager focuses is activated at once (so its
    /// initial configure already says so), but it gets the keyboard only
    /// once it is mapped: `wl_keyboard.enter` never goes to a surface that
    /// has not shown a buffer yet. [`Limen::refresh_keyboard_focus`] is
    /// called again when it maps.
    pub(crate) fn update_keyboard_focus(&mut self) -> Vec<NodeId> {
        if self.scene.lock.is_locked() {
            // While locked only a lock surface has the keyboard; what the
            // window manager asks for is kept for the unlock.
            let pointer = (self.input.pointer[0], self.input.pointer[1]).into();
            // Only one the invariant allows (`allowed_keyboard_target`): a
            // lock client going away loses its lock object before its lock
            // surfaces, and a toplevel of it destroyed in between asked
            // for focus here.
            let surface = self
                .scene
                .lock
                .keyboard_target(
                    self.scene.outputs(),
                    self.scene.output_at(pointer),
                    self.session_lock.focus.as_ref(),
                )
                .filter(|s| self.allowed_keyboard_target(s));
            if surface != self.input.keyboard_focus {
                self.input.keyboard_focus = surface.clone();
                if let Some(keyboard) = self.seat.get_keyboard() {
                    let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                    keyboard.set_focus(self, surface.map(Into::into), serial);
                }
            }
            return Vec::new();
        }
        let (surface, activated) = if let Some(layer) = self.exclusive_keyboard_layer() {
            (Some(layer), None)
        } else {
            match self.input.wm_focus {
                FocusTarget::None => (None, None),
                FocusTarget::Window(id) => match self.scene.node(id) {
                    Some(n) => (n.mapped.then(|| n.wl_surface().clone()), Some(id)),
                    None => (None, None),
                },
                FocusTarget::Shell(id) => (self.scene.shell(id).map(|s| s.surface.clone()), None),
                FocusTarget::Layer(id) => (
                    self.scene.layer(id).and_then(|l| {
                        l.surface
                            .can_receive_keyboard_focus()
                            .then(|| l.surface.wl_surface().clone())
                    }),
                    None,
                ),
            }
        };
        let surface = surface.filter(|s| s.is_alive());
        if surface != self.input.keyboard_focus {
            self.input.keyboard_focus = surface.clone();
            if let Some(keyboard) = self.seat.get_keyboard() {
                let serial = smithay::utils::SERIAL_COUNTER.next_serial();
                keyboard.set_focus(self, surface.map(Into::into), serial);
            }
        }
        // A window that gets the keyboard has the user's attention.
        if self.input.keyboard_focus.is_some()
            && let Some(node) = activated.and_then(|id| self.scene.node_mut(id))
        {
            node.urgent = false;
        }
        // The activated state follows the focused window.
        if activated == self.input.activated {
            return Vec::new();
        }
        // The focus hook's highlight, and `anim.focused`.
        self.effect_focus(activated);
        let old = std::mem::replace(&mut self.input.activated, activated);
        use smithay::reexports::wayland_protocols::xdg::shell::server::xdg_toplevel::State;
        let mut changed = Vec::new();
        for (target, on) in [(old, false), (activated, true)] {
            let Some(node) = target.and_then(|id| self.scene.node(id)) else {
                continue;
            };
            node.toplevel().with_pending_state(|state| {
                if on {
                    state.states.set(State::Activated);
                } else {
                    state.states.unset(State::Activated);
                }
            });
            changed.push(node.id);
        }
        changed
    }

    /// The topmost mapped layer surface on the top or overlay layer with
    /// exclusive keyboard interactivity: while there is one, it has the
    /// keyboard, whatever the window manager focuses and whatever grabs.
    pub(crate) fn exclusive_keyboard_layer(&self) -> Option<WlSurface> {
        use smithay::wayland::shell::wlr_layer::{KeyboardInteractivity, Layer};
        self.scene
            .layers()
            .rev()
            .find(|l| {
                l.mapped
                    && matches!(l.surface.layer(), Layer::Top | Layer::Overlay)
                    && l.surface.cached_state().keyboard_interactivity
                        == KeyboardInteractivity::Exclusive
            })
            .map(|l| l.surface.wl_surface().clone())
            .filter(|s| s.is_alive())
    }

    /// While a layer surface has the keyboard exclusively, nothing else
    /// does: a keyboard grab made before it mapped (a popup's) ends, and a
    /// focus smithay moved on its own (a popup grab that ended hands the
    /// keyboard back to the popup's root) goes back to it. Its own popups
    /// may grab (the session menu's submenus): their grab keeps the
    /// keyboard on its topmost popup. Called after every dispatch and
    /// before every key, like the lock's guard.
    pub(crate) fn exclusive_guard_keyboard(&mut self) {
        if self.scene.lock.is_locked() {
            return;
        }
        let Some(layer) = self.exclusive_keyboard_layer() else {
            return;
        };
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let own_grab = self.input.popup_grab.as_ref().is_some_and(|grab| {
            let previous = grab.previous_serial().unwrap_or(grab.serial());
            !grab.has_ended()
                && grab.keyboard_grab_start_data().focus.as_ref().map(|f| &f.0) == Some(&layer)
                && keyboard.is_grabbed()
                && (keyboard.has_grab(grab.serial()) || keyboard.has_grab(previous))
        });
        if own_grab {
            return;
        }
        if keyboard.is_grabbed() {
            tracing::debug!("a keyboard grab while a layer surface has the keyboard: ended");
            keyboard.unset_grab(self);
        }
        if keyboard.current_focus().map(|f| f.0).as_ref() != Some(&layer) {
            self.input.keyboard_focus = Some(layer.clone());
            let serial = smithay::utils::SERIAL_COUNTER.next_serial();
            keyboard.set_focus(self, Some(layer.into()), serial);
        }
    }

    /// Keyboard focus may have to move because a surface went away or a
    /// layer surface changed; sends the configures that needs.
    pub(crate) fn refresh_keyboard_focus(&mut self) {
        for id in self.update_keyboard_focus() {
            if let Some(node) = self.scene.node(id) {
                let toplevel = node.toplevel();
                if toplevel.is_initial_configure_sent() && toplevel.alive() {
                    crate::protocol::wm::proposals::send_pending_configure(toplevel);
                }
            }
        }
    }
}
