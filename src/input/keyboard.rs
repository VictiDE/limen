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
    let xkb = handle.xkb().lock().unwrap();
    // SAFETY: the references do not outlive the lock guard.
    let (state, keymap) = unsafe { (xkb.state(), xkb.keymap()) };
    match_key(bindings, keymap, state, handle.raw_code())
}

/// [`match_key_binding`] on a keymap and a state: a press of `keycode`.
fn match_key(
    bindings: &[KeyBindingSpec],
    keymap: &xkb::Keymap,
    state: &xkb::State,
    keycode: xkb::Keycode,
) -> Option<u64> {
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

#[cfg(test)]
mod tests {
    use super::*;

    const SHIFT: u32 = 1;
    const MOD1: u32 = 8;
    const MOD4: u32 = 64;
    const MOD5: u32 = 128;

    // Keysyms.
    const S: u32 = 0x73;
    const UPPER_S: u32 = 0x53;
    const ONE: u32 = 0x31;
    const EXCLAM: u32 = 0x21;
    const NUMBERSIGN: u32 = 0x23;
    const CYRILLIC_ES: u32 = 0x6d3;
    const KP_ENTER: u32 = 0xff8d;
    const PRINT: u32 = 0xff61;
    const SHIFT_L: u32 = 0xffe1;

    // Linux key codes.
    const KEY_1: u32 = 2;
    const KEY_3: u32 = 4;
    const KEY_S: u32 = 31;
    const KEY_SEMICOLON: u32 = 39;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_C: u32 = 46;
    const KEY_KPENTER: u32 = 96;
    const KEY_SYSRQ: u32 = 99;

    /// A keymap of `layout` (comma-separated layouts) and `variant`.
    fn keymap(layout: &str, variant: &str, options: &str) -> xkb::Keymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            layout,
            variant,
            Some(options.to_string()),
            xkb::COMPILE_NO_FLAGS,
        )
        .unwrap_or_else(|| panic!("compiling the keymap {layout:?} {variant:?}"))
    }

    /// Whether pressing the Linux key `code` with `mods` held in layout
    /// `group` fires a binding on `keysym` + `modifiers`.
    fn fires(
        keymap: &xkb::Keymap,
        group: u32,
        mods: u32,
        code: u32,
        keysym: u32,
        modifiers: u32,
    ) -> bool {
        let mut state = xkb::State::new(keymap);
        state.update_mask(mods, 0, 0, 0, 0, group);
        let binding = KeyBindingSpec {
            id: 1,
            keysym,
            modifiers,
        };
        match_key(&[binding], keymap, &state, xkb::Keycode::new(code + 8)) == Some(1)
    }

    /// A reported case: Super+Shift+S on the physical S key in both
    /// layouts of `us,ru`, nowhere else.
    #[test]
    fn a_latin_binding_fires_in_a_cyrillic_layout() {
        let km = keymap("us,ru", "", "grp:alt_shift_toggle");
        assert!(fires(&km, 0, MOD4 | SHIFT, KEY_S, S, MOD4 | SHIFT));
        assert!(fires(&km, 1, MOD4 | SHIFT, KEY_S, S, MOD4 | SHIFT));
        assert!(fires(&km, 1, MOD4, KEY_S, S, MOD4));
        assert!(!fires(&km, 1, MOD4 | SHIFT, KEY_C, S, MOD4 | SHIFT));
        // The modifiers still have to be the binding's.
        assert!(!fires(&km, 1, MOD4, KEY_S, S, MOD4 | SHIFT));
        assert!(!fires(&km, 1, MOD4 | SHIFT | MOD1, KEY_S, S, MOD4 | SHIFT));
        // AltGr held is a modifier the binding does not name.
        assert!(!fires(&km, 1, MOD4 | MOD5, KEY_S, S, MOD4));
    }

    /// The layout switch (Alt+Shift) is no binding's key. A binding that is
    /// the switch chord itself (Alt + Shift_L) matches it like any other
    /// key, as the protocol's rules say: the user's choice.
    #[test]
    fn the_layout_switch_fires_nothing() {
        let km = keymap("us,ru", "", "grp:alt_shift_toggle");
        for group in 0..2 {
            for keysym in [S, CYRILLIC_ES] {
                assert!(!fires(&km, group, MOD1, KEY_LEFTSHIFT, keysym, MOD1));
                assert!(!fires(
                    &km,
                    group,
                    MOD1,
                    KEY_LEFTSHIFT,
                    keysym,
                    MOD1 | SHIFT
                ));
            }
            assert!(fires(&km, group, MOD1, KEY_LEFTSHIFT, SHIFT_L, MOD1));
        }
    }

    /// Two Latin layouts: the current one says which key is S.
    #[test]
    fn the_current_layout_decides_between_latin_layouts() {
        let km = keymap("us,us", ",dvorak", "");
        assert!(fires(&km, 0, MOD4, KEY_S, S, MOD4));
        assert!(!fires(&km, 0, MOD4, KEY_SEMICOLON, S, MOD4));
        assert!(fires(&km, 1, MOD4, KEY_SEMICOLON, S, MOD4));
        assert!(!fires(&km, 1, MOD4, KEY_S, S, MOD4));
    }

    /// No Latin layout at all: the key that is S on a US keyboard.
    #[test]
    fn a_latin_binding_fires_without_a_latin_layout() {
        let km = keymap("ru", "", "");
        assert!(fires(&km, 0, MOD4 | SHIFT, KEY_S, S, MOD4 | SHIFT));
        assert!(fires(&km, 0, MOD4 | SHIFT, KEY_3, NUMBERSIGN, MOD4));
        assert!(!fires(&km, 0, MOD4 | SHIFT, KEY_C, S, MOD4 | SHIFT));
    }

    /// A keysym only the second layout has fires there while the first is
    /// active.
    #[test]
    fn a_binding_of_another_layout_fires() {
        let km = keymap("us,ru", "", "");
        assert!(fires(&km, 0, MOD4, KEY_C, CYRILLIC_ES, MOD4));
        assert!(fires(&km, 1, MOD4, KEY_C, CYRILLIC_ES, MOD4));
        assert!(!fires(&km, 0, MOD4, KEY_S, CYRILLIC_ES, MOD4));
    }

    /// Shift levels follow the protocol's two rules in whichever layout
    /// decides, the worked example included.
    #[test]
    fn shift_levels() {
        let us = keymap("us", "", "");
        // The worked example: Super+Shift+1 on a US layout.
        assert!(fires(&us, 0, MOD4 | SHIFT, KEY_1, EXCLAM, MOD4));
        assert!(fires(&us, 0, MOD4 | SHIFT, KEY_1, ONE, MOD4 | SHIFT));
        assert!(!fires(&us, 0, MOD4 | SHIFT, KEY_1, EXCLAM, MOD4 | SHIFT));
        // Letters: lowercase with shift, or uppercase without.
        assert!(fires(&us, 0, MOD4 | SHIFT, KEY_S, S, MOD4 | SHIFT));
        assert!(fires(&us, 0, MOD4 | SHIFT, KEY_S, UPPER_S, MOD4));
        assert!(!fires(&us, 0, MOD4 | SHIFT, KEY_S, S, MOD4));
        assert!(!fires(&us, 0, MOD4, KEY_S, UPPER_S, MOD4));

        let km = keymap("us,ru", "", "");
        // The same in the Russian layout, which has 1 and exclam on that
        // key too.
        assert!(fires(&km, 1, MOD4 | SHIFT, KEY_1, EXCLAM, MOD4));
        assert!(fires(&km, 1, MOD4 | SHIFT, KEY_1, ONE, MOD4 | SHIFT));
        assert!(!fires(&km, 1, MOD4 | SHIFT, KEY_1, EXCLAM, MOD4 | SHIFT));
        assert!(fires(&km, 1, MOD4 | SHIFT, KEY_S, UPPER_S, MOD4));
        assert!(!fires(&km, 1, MOD4 | SHIFT, KEY_S, S, MOD4));
        // numbersign is Shift+3 in us only: the shifted level of us.
        assert!(fires(&km, 1, MOD4 | SHIFT, KEY_3, NUMBERSIGN, MOD4));
        assert!(!fires(&km, 1, MOD4, KEY_3, NUMBERSIGN, MOD4));
    }

    /// Keys every layout shares.
    #[test]
    fn keypad_and_print() {
        let km = keymap("us,ru", "", "");
        for group in 0..2 {
            assert!(fires(&km, group, MOD4, KEY_KPENTER, KP_ENTER, MOD4));
            assert!(fires(&km, group, 0, KEY_SYSRQ, PRINT, 0));
        }
    }
}
