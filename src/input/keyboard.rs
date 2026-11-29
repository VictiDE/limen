//! Keys: bindings are matched before anything reaches the focused client.
//!
//! Matching follows `limen_seat_v1.get_key_binding`: a press matches when
//! either the keysym the key produces equals the binding's and the active
//! modifiers without the ones xkb consumed to produce it equal the
//! binding's, or the key's level-1 keysym in the current layout equals the
//! binding's and the active modifiers equal the binding's exactly. Locked
//! modifiers (caps lock, num lock) never count.

use smithay::{
    backend::input::KeyState,
    input::keyboard::{FilterResult, KeysymHandle, xkb},
    utils::SERIAL_COUNTER,
};

use crate::Limen;

/// Modifier bits that bindings can name: the usual xkb masks without lock
/// (caps lock, 2) and mod2 (num lock, 16).
pub const BINDING_MODIFIERS: u32 = 0xff & !2 & !16;

/// An enabled key binding, as the matcher sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyBindingSpec {
    pub id: u64,
    pub keysym: u32,
    pub modifiers: u32,
}

/// The binding (the one created last, if several) that a press of the key
/// in `handle` matches under the current keyboard state.
pub fn match_key_binding(bindings: &[KeyBindingSpec], handle: &KeysymHandle<'_>) -> Option<u64> {
    let keycode = handle.raw_code();
    let xkb = handle.xkb().lock().unwrap();
    // SAFETY: the references do not outlive the lock guard.
    let (state, keymap) = unsafe { (xkb.state(), xkb.keymap()) };
    let active = state.serialize_mods(xkb::STATE_MODS_EFFECTIVE) & BINDING_MODIFIERS;
    let consumed = state.key_get_consumed_mods(keycode) & BINDING_MODIFIERS;
    let produced = state.key_get_one_sym(keycode).raw();
    let layout = state.key_get_layout(keycode);
    let level1 = keymap
        .key_get_syms_by_level(keycode, layout, 0)
        .first()
        .map(|s| s.raw());
    bindings
        .iter()
        .rev()
        .find(|b| {
            (produced == b.keysym && active & !consumed == b.modifiers)
                || (level1 == Some(b.keysym) && active == b.modifiers)
        })
        .map(|b| b.id)
}

impl Limen {
    /// Reads the keymap's layout names again (after a new keymap).
    pub fn refresh_keyboard_layouts(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let names = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            xkb.layouts()
                .map(|l| xkb.layout_name(l).to_string())
                .collect::<Vec<_>>()
        });
        self.input.layout_names = names;
    }

    /// The keymap's layouts and the active one (`limen_seat_v1`'s
    /// `keyboard_layouts`, the debug state).
    pub fn keyboard_layouts(&self) -> (Vec<String>, u32) {
        let active = self
            .seat
            .get_keyboard()
            .map(|k| k.modifier_state().serialized.layout_effective)
            .unwrap_or(0);
        (self.input.layout_names.clone(), active)
    }

    /// Makes layout `index` the active one; an index beyond the last is
    /// ignored. The focused client hears it with `wl_keyboard.modifiers`.
    pub fn set_keyboard_layout(&mut self, index: u32) {
        if index as usize >= self.input.layout_names.len() {
            return;
        }
        if let Some(keyboard) = self.seat.get_keyboard() {
            keyboard.with_xkb_state(self, |mut context| {
                context.set_layout(smithay::input::keyboard::Layout(index));
            });
        }
    }
}

enum KeyAction {
    Pressed(u64),
    Released(Option<u64>),
}

impl Limen {
    /// One key event (Linux evdev code).
    pub(crate) fn handle_key(&mut self, code: u32, pressed: bool) {
        // Typed at a lock that cannot take keys yet: kept for it.
        if self.lock_holds_key(code, pressed) {
            return;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let keycode = xkb::Keycode::new(code + 8);
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        let serial = SERIAL_COUNTER.next_serial();
        if pressed {
            self.clients.note_press(serial);
        }
        let time = self.input.time_ms();
        // No binding triggers while the session is locked; a client that
        // inhibits shortcuts gets every key.
        let bindings = if self.scene.lock.is_locked() || self.shortcuts_inhibited() {
            Vec::new()
        } else {
            self.wm_enabled_key_bindings()
        };
        let swallowed = self.input.swallowed_keys.get(&code).copied();
        let action = keyboard.input(self, keycode, state, serial, time, |_, _, handle| {
            if !pressed {
                return match swallowed {
                    Some(binding) => FilterResult::Intercept(KeyAction::Released(binding)),
                    None => FilterResult::Forward,
                };
            }
            if swallowed.is_some() {
                // A repeat of a bound key: still the binding's, no new event.
                return FilterResult::Intercept(KeyAction::Released(None));
            }
            match match_key_binding(&bindings, &handle) {
                Some(id) => FilterResult::Intercept(KeyAction::Pressed(id)),
                None => FilterResult::Forward,
            }
        });
        match action {
            Some(KeyAction::Pressed(id)) => {
                self.input.swallowed_keys.insert(code, Some(id));
                self.wm_key_binding_pressed(id);
                self.hold_input();
            }
            Some(KeyAction::Released(binding)) if !pressed => {
                self.input.swallowed_keys.remove(&code);
                if let Some(id) = binding {
                    self.wm_key_binding_released(id);
                }
            }
            _ => {}
        }
    }
}
