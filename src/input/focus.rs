//! The keyboard focus as smithay's seat holds it, and the one place where
//! key events reach a client.
//!
//! Every `wl_keyboard.enter`, `key` and `modifiers` event limen sends goes
//! through [`KeyboardFocus`]'s [`KeyboardTarget`] implementation, whatever
//! put the surface there: limen's own focus, smithay's popup grab, a grab
//! ending and restoring its root. That implementation asks
//! [`Limen::allowed_keyboard_target`] first, so while the session is
//! locked no surface but a lock surface of the lock holder ever hears a key,
//! whichever path tried. A refused key or enter is a
//! bug upstream of this point: debug builds panic on it, release builds
//! drop the event and log it. Then it asks [`Limen::keyboard_right`]
//! (`input::rights`), so a look's or a plugin's surface hears a key only
//! where the one rule for them allows, whichever path put the focus there;
//! a focus a grab's end left on one is moved before the next key
//! (`held_guard_keyboard`), and an event refused meanwhile is dropped.
//!
//! The input method's keyboard grab is the one path that does not go
//! through a focus (smithay sends its keys to the input method's grab
//! object); `Limen::lock_guard_keyboard` ends every keyboard grab while
//! locked, before each key, so it never gets one.
//!
//! A key press delivered here is also what makes its serial usable by that
//! client for requests "in response to user input" (`xdg_popup.grab`,
//! `wl_data_device.start_drag`, ...): see `ClientProtocols::note_press`.

use std::borrow::Cow;

use smithay::{
    backend::input::KeyState,
    desktop::PopupKind,
    input::{
        Seat,
        keyboard::{KeyboardTarget, KeysymHandle, ModifiersState},
    },
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{IsAlive, Serial},
    wayland::seat::WaylandFocus,
};

use crate::Limen;

/// A surface with keyboard focus (smithay's `SeatHandler::KeyboardFocus`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardFocus(pub WlSurface);

impl From<WlSurface> for KeyboardFocus {
    fn from(surface: WlSurface) -> Self {
        Self(surface)
    }
}

impl From<PopupKind> for KeyboardFocus {
    fn from(popup: PopupKind) -> Self {
        Self(popup.wl_surface().clone())
    }
}

impl From<KeyboardFocus> for WlSurface {
    fn from(focus: KeyboardFocus) -> Self {
        focus.0
    }
}

impl IsAlive for KeyboardFocus {
    fn alive(&self) -> bool {
        self.0.alive()
    }
}

impl WaylandFocus for KeyboardFocus {
    fn wl_surface(&self) -> Option<Cow<'_, WlSurface>> {
        Some(Cow::Borrowed(&self.0))
    }

    fn same_client_as(&self, object_id: &ObjectId) -> bool {
        self.0.id().same_client_as(object_id)
    }
}

impl Limen {
    /// Whether `surface` may be sent this keyboard event now; logs (and in
    /// debug builds panics on) a refusal, which only a bug before this point
    /// can cause.
    fn keyboard_delivery_allowed(&self, surface: &WlSurface, what: &str) -> bool {
        if self.allowed_keyboard_target(surface) {
            if self.keyboard_right(surface) {
                return true;
            }
            tracing::debug!(
                surface = ?surface.id(),
                "a keyboard {what} for a look's or a plugin's surface that may not have the keyboard: dropped"
            );
            return false;
        }
        tracing::error!(
            surface = ?surface.id(),
            "a keyboard {what} for a surface that may not have the keyboard while locked: dropped"
        );
        debug_assert!(
            false,
            "keyboard {what} to {:?} while locked: the lock's keyboard invariant was broken upstream",
            surface.id()
        );
        false
    }
}

impl KeyboardTarget<Limen> for KeyboardFocus {
    fn enter(
        &self,
        seat: &Seat<Limen>,
        data: &mut Limen,
        keys: Vec<KeysymHandle<'_>>,
        serial: Serial,
    ) {
        if data.keyboard_delivery_allowed(&self.0, "enter") {
            KeyboardTarget::enter(&self.0, seat, data, keys, serial);
        }
    }

    fn leave(&self, seat: &Seat<Limen>, data: &mut Limen, serial: Serial) {
        // A leave tells nothing; a surface that had the keyboard before the
        // lock must hear it.
        KeyboardTarget::leave(&self.0, seat, data, serial);
    }

    fn key(
        &self,
        seat: &Seat<Limen>,
        data: &mut Limen,
        key: KeysymHandle<'_>,
        state: KeyState,
        serial: Serial,
        time: u32,
    ) {
        if !data.keyboard_delivery_allowed(&self.0, "key") {
            return;
        }
        if state == KeyState::Pressed
            && let Some(client) = self.0.client()
        {
            data.clients.note_press(serial, client.id());
        }
        if data.scene.lock.is_locked() {
            // Allowed while locked: a surface of the current lock.
            data.session_lock.key_delivered();
        }
        KeyboardTarget::key(&self.0, seat, data, key, state, serial, time);
    }

    fn modifiers(
        &self,
        seat: &Seat<Limen>,
        data: &mut Limen,
        modifiers: ModifiersState,
        serial: Serial,
    ) {
        // Modifiers follow every focus change and keymap update; a surface
        // that may not have the keyboard does not hear them, silently (the
        // focus left on it by smithay is moved before the next key).
        if data.allowed_keyboard_target(&self.0) && data.keyboard_right(&self.0) {
            KeyboardTarget::modifiers(&self.0, seat, data, modifiers, serial);
        }
    }
}
