//! Keys: bindings are matched before anything reaches the focused client.
//!
//! Matching follows `limen_seat_v1.get_key_binding`: a press matches when
//! either the keysym the key produces equals the binding's and the active
//! modifiers without the ones xkb consumed to produce it equal the
//! binding's, or the key's level-1 keysym equals the binding's and the
//! active modifiers equal the binding's exactly. Locked modifiers (caps
//! lock, num lock) never count.
//!
//! Bindings do not depend on the keyboard layout: a binding stays on the
//! same physical key whatever layout is active. Both rules are applied in
//! the layout that decides for the binding's keysym, with the keyboard's
//! modifiers:
//!
//! 1. the first layout of the keymap, if any of its keys produces the
//!    keysym (at any level);
//! 2. otherwise the other layouts, in keymap order: the first that has it;
//! 3. otherwise a built-in `us` keymap.
//!
//! The current layout has no say, so the keys bindings sit on are those of
//! the first layout (a Dvorak user who wants Dvorak positions puts `dvorak`
//! first).
//!
//! | keymap, current layout | binding | fires on |
//! |---|---|---|
//! | `us,ru`, us or ru | Super+Shift+`s` | the S key (ru has no `s`) |
//! | `us,ru`, us or ru | Super+`period`, Super+`semicolon` | the US period and semicolon keys, although ru has those keysyms on other keys |
//! | `us,ru`, us or ru | Super+`Cyrillic_es` | the C key (only ru has it) |
//! | `us,dvorak`, us or dvorak | Super+`s` | the S key (US positions) |
//! | `dvorak,us`, either | Super+`s` | the key Dvorak puts `s` on (`;` on a US keyboard) |
//! | `ru` alone | Super+Shift+`s` | the S key (the built-in us decides) |
//! | `us,ru`, us or ru | Super+`exclam`, Super+Shift+`1` | Super+Shift+1 (the worked example of the protocol, in us) |
//! | `us,ru`, us or ru | Super+`numbersign` | Super+Shift+3 (us's shifted level) |
//! | any | keypad, function, `Print`, XF86 keys | the same key in every layout |
//!
//! A key that matches through a layout other than the current one is
//! withheld from the client like any bound key; one that matches nothing
//! goes to the client in the current layout. The layout switch (Alt+Shift
//! with `grp:alt_shift_toggle`) produces `ISO_Next_Group` on the Shift or
//! Alt key and matches no binding on a letter.
//!
//! # Which bindings are matched at all
//!
//! Each binding has two switches, which revision 4 of the window-management
//! protocol cannot set (its next revision is meant to; until then they keep
//! the values below and [`Limen::set_key_binding_switches`] sets them for
//! tests):
//!
//! - *when locked* (false): while the session is locked a binding is
//!   matched only if it has it **and** [`may_take_from_the_lock`] lets it:
//!   a chord with Ctrl, Alt or Super, or a key that types no character,
//!   edits no text and is no modifier (the media, volume and backlight keys,
//!   the function keys). The lock's password field gets every other key, so
//!   no binding can take a letter of a password, whatever the window
//!   manager asks (`docs/lock-security.md`, "Bindings at the lock screen").
//! - *inhibitable* (true): while the surface with keyboard focus has an
//!   active shortcuts inhibitor (a virtual machine, a remote desktop) only
//!   the bindings without it are matched; the client gets every other key.
//!
//! With the defaults, nothing is matched while locked or inhibited, as
//! before the switches existed.

use std::collections::HashSet;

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
    /// Also matched while the session is locked (if
    /// [`may_take_from_the_lock`] lets it).
    pub when_locked: bool,
    /// Not matched while a shortcuts inhibitor is active.
    pub inhibitable: bool,
}

/// The modifiers no text is typed with: a chord with one of them takes no
/// character from a password field.
const COMMAND_MODIFIERS: u32 = 4 | 8 | 64;

/// Keys a password field needs although they type no character: editing,
/// moving the text cursor, submitting, and the modifier and level keys
/// characters are typed with.
fn edits_or_modifies(keysym: u32) -> bool {
    matches!(
        keysym,
        // BackSpace, Tab, Linefeed, Clear, Return, Escape.
        0xff08..=0xff0b | 0xff0d | 0xff1b
        // Home, Left, Up, Right, Down, Prior, Next, End, Begin; Insert.
        | 0xff50..=0xff58 | 0xff63
        // Mode_switch, Num_Lock; KP_Tab, KP_Enter; KP_Home to KP_Delete.
        | 0xff7e | 0xff7f | 0xff89 | 0xff8d | 0xff95..=0xff9f
        // Shift_L to Hyper_R (Caps_Lock, Shift_Lock included); Delete.
        | 0xffe1..=0xffee | 0xffff
        // ISO_Lock to ISO_Last_Group_Lock (AltGr, latches, groups);
        // ISO_Left_Tab.
        | 0xfe01..=0xfe0f | 0xfe20
    )
}

/// Whether a binding may take its key while the session is locked, if the
/// window manager asks: never a key the lock's password field may need. A
/// chord with Ctrl, Alt or Super types no text; without them only a key
/// that types no character and is neither an editing key nor a modifier
/// (the media, volume and backlight keys, the function keys, Print).
pub fn may_take_from_the_lock(binding: &KeyBindingSpec) -> bool {
    if binding.modifiers & COMMAND_MODIFIERS != 0 {
        return true;
    }
    xkb::keysym_to_utf32(xkb::Keysym::new(binding.keysym)) == 0
        && !edits_or_modifies(binding.keysym)
}

/// The bindings matched now: while locked, those that work at the lock
/// screen and may take its keys; while a shortcuts inhibitor is active,
/// those it cannot take; otherwise all.
fn matched_now(
    bindings: Vec<KeyBindingSpec>,
    locked: bool,
    inhibited: bool,
) -> Vec<KeyBindingSpec> {
    if locked {
        bindings
            .into_iter()
            .filter(|b| b.when_locked && may_take_from_the_lock(b))
            .collect()
    } else if inhibited {
        bindings.into_iter().filter(|b| !b.inhibitable).collect()
    } else {
        bindings
    }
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
    let current = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
    let mut layouts = Layouts {
        keymap,
        state,
        keycode,
        current,
        views: (0..keymap.num_layouts().max(current + 1))
            .map(|_| None)
            .collect(),
        us: None,
    };
    bindings
        .iter()
        .rev()
        .find(|b| layouts.matches(b))
        .map(|b| b.id)
}

/// A press of one key in one layout: what the protocol's two rules compare.
struct Press {
    /// The keysym the key produces.
    produced: u32,
    /// The key's keysym at its first shift level.
    level1: Option<u32>,
    /// Effective modifiers without lock and mod2.
    active: u32,
    /// The modifiers xkb consumed to produce `produced` (`XKB_CONSUMED_MODE_XKB`).
    consumed: u32,
}

impl Press {
    fn new(keymap: &xkb::Keymap, state: &xkb::State, keycode: xkb::Keycode) -> Self {
        let layout = state.key_get_layout(keycode);
        Self {
            produced: state.key_get_one_sym(keycode).raw(),
            level1: keymap
                .key_get_syms_by_level(keycode, layout, 0)
                .first()
                .map(|s| s.raw()),
            active: state.serialize_mods(xkb::STATE_MODS_EFFECTIVE) & BINDING_MODIFIERS,
            consumed: state.key_get_consumed_mods(keycode) & BINDING_MODIFIERS,
        }
    }

    /// The protocol's rules: the produced keysym with the consumed modifiers
    /// left out, or the level-1 keysym with the modifiers exactly.
    fn matches(&self, b: &KeyBindingSpec) -> bool {
        (self.produced == b.keysym && self.active & !self.consumed == b.modifiers)
            || (self.level1 == Some(b.keysym) && self.active == b.modifiers)
    }
}

/// One layout of the keymap, for one press.
struct LayoutView {
    press: Press,
    /// Every keysym some key of the layout produces, at any level.
    keysyms: HashSet<u32>,
}

impl LayoutView {
    fn new(keymap: &xkb::Keymap, state: &xkb::State, keycode: xkb::Keycode) -> Self {
        let mut keysyms = HashSet::new();
        keymap.key_for_each(|keymap, key| {
            // The key's own layout index for this group (a key with fewer
            // layouts, such as Escape, wraps to one it has).
            let layout = state.key_get_layout(key);
            for level in 0..keymap.num_levels_for_key(key, layout) {
                let syms = keymap.key_get_syms_by_level(key, layout, level);
                keysyms.extend(syms.iter().map(|s| s.raw()));
            }
        });
        Self {
            press: Press::new(keymap, state, keycode),
            keysyms,
        }
    }
}

/// The layouts one press is looked at in, each worked out on first use (most
/// bindings are decided by the first).
struct Layouts<'a> {
    keymap: &'a xkb::Keymap,
    /// The keyboard's state: the current layout and modifiers.
    state: &'a xkb::State,
    keycode: xkb::Keycode,
    /// The current layout, whose view is `state` itself.
    current: u32,
    views: Vec<Option<LayoutView>>,
    /// The press in the built-in `us` keymap (`None` until needed).
    us: Option<Option<Press>>,
}

impl Layouts<'_> {
    /// Whether the press matches `b`, in the layout that decides for its
    /// keysym: the first layout of the keymap that has it (the current
    /// layout has no priority), else the built-in `us` keymap.
    fn matches(&mut self, b: &KeyBindingSpec) -> bool {
        for layout in 0..self.keymap.num_layouts() {
            let view = self.view(layout);
            if view.keysyms.contains(&b.keysym) {
                return view.press.matches(b);
            }
        }
        self.us().is_some_and(|press| press.matches(b))
    }

    /// The press in `layout`, with the keyboard's modifiers.
    fn view(&mut self, layout: u32) -> &LayoutView {
        let (keymap, state, keycode) = (self.keymap, self.state, self.keycode);
        let current = layout == self.current;
        self.views[layout as usize].get_or_insert_with(|| {
            if current {
                LayoutView::new(keymap, state, keycode)
            } else {
                let other = with_modifiers_of(keymap, state, layout, !0);
                LayoutView::new(keymap, &other, keycode)
            }
        })
    }

    /// The press in the built-in `us` keymap, with the keyboard's modifiers.
    fn us(&mut self) -> Option<&Press> {
        let (state, keycode) = (self.state, self.keycode);
        self.us
            .get_or_insert_with(|| {
                US_KEYMAP.with(|us| {
                    let us = us.as_ref()?;
                    // Only the eight real modifiers: they are the same
                    // bits in every keymap.
                    let other = with_modifiers_of(us, state, 0, 0xff);
                    Some(Press::new(us, &other, keycode))
                })
            })
            .as_ref()
    }
}

/// A state of `keymap` in `layout` with the modifiers of `state` that are in
/// `mask`.
fn with_modifiers_of(
    keymap: &xkb::Keymap,
    state: &xkb::State,
    layout: u32,
    mask: u32,
) -> xkb::State {
    let mods = |component| state.serialize_mods(component) & mask;
    let mut other = xkb::State::new(keymap);
    other.update_mask(
        mods(xkb::STATE_MODS_DEPRESSED),
        mods(xkb::STATE_MODS_LATCHED),
        mods(xkb::STATE_MODS_LOCKED),
        0,
        0,
        layout,
    );
    other
}

thread_local! {
    /// The keymap that decides for keysyms no layout of the keyboard's
    /// keymap has: plain `us` on evdev key codes, compiled on first use
    /// (`None` if it cannot be).
    static US_KEYMAP: Option<xkb::Keymap> = xkb::Keymap::new_from_names(
        &xkb::Context::new(xkb::CONTEXT_NO_FLAGS),
        "evdev",
        "pc105",
        "us",
        "",
        Some(String::new()),
        xkb::COMPILE_NO_FLAGS,
    );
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
    /// Not forwarded: the keyboard was not as the lock wants it.
    Dropped,
}

impl Limen {
    /// One key event (Linux evdev code).
    pub(crate) fn handle_key(&mut self, code: u32, pressed: bool) {
        // Typed at a lock that cannot take keys yet: kept for it.
        if self.lock_holds_key(code, pressed) {
            return;
        }
        // While locked: no grab, and the focus only on the lock holder's
        // surface (the invariant `input::focus` checks again per event).
        self.lock_guard_keyboard();
        self.exclusive_guard_keyboard();
        self.popups.cleanup();
        self.popup_grab_check();
        let locked = self.scene.lock.is_locked();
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
        // The serial is noted for the client that gets the press, where it
        // is delivered (`input::focus`).
        let time = self.input.time_ms();
        // While locked only the bindings that work at the lock screen and
        // take no key its password field needs; a client that inhibits
        // shortcuts gets every key but those of the bindings it cannot take.
        let bindings = matched_now(
            self.wm_enabled_key_bindings(),
            locked,
            !locked && self.shortcuts_inhibited(),
        );
        let swallowed = self.input.swallowed_keys.get(&code).copied();
        let action = keyboard.input(self, keycode, state, serial, time, |state, _, handle| {
            if locked && !state.lock_keyboard_clear() {
                return FilterResult::Intercept(KeyAction::Dropped);
            }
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
                // What the window manager does with it cannot change where
                // the lock's keys go: they are not held back for it.
                if !locked {
                    self.hold_input();
                }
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
    const PERIOD: u32 = 0x2e;
    const SEMICOLON: u32 = 0x3b;

    // Linux key codes.
    const KEY_1: u32 = 2;
    const KEY_3: u32 = 4;
    const KEY_4: u32 = 5;
    const KEY_S: u32 = 31;
    const KEY_SEMICOLON: u32 = 39;
    const KEY_LEFTSHIFT: u32 = 42;
    const KEY_C: u32 = 46;
    const KEY_DOT: u32 = 52;
    const KEY_SLASH: u32 = 53;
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
            when_locked: false,
            inhibitable: true,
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

    /// A binding stays on its physical key whatever layout is active: the
    /// first layout of the keymap that has the keysym says which key.
    #[test]
    fn the_first_layout_decides_between_latin_layouts() {
        let km = keymap("us,us", ",dvorak", "");
        for group in 0..2 {
            assert!(fires(&km, group, MOD4, KEY_S, S, MOD4));
            assert!(!fires(&km, group, MOD4, KEY_SEMICOLON, S, MOD4));
        }
        // Dvorak first: Dvorak positions in both layouts.
        let km = keymap("us,us", "dvorak,", "");
        for group in 0..2 {
            assert!(fires(&km, group, MOD4, KEY_SEMICOLON, S, MOD4));
            assert!(!fires(&km, group, MOD4, KEY_S, S, MOD4));
        }
    }

    /// Punctuation the Russian layout has elsewhere stays on its US key.
    #[test]
    fn punctuation_stays_on_its_key() {
        let km = keymap("us,ru", "", "");
        for group in 0..2 {
            // ru has period on the key that is slash in us.
            assert!(fires(&km, group, MOD4, KEY_DOT, PERIOD, MOD4));
            assert!(!fires(&km, group, MOD4, KEY_SLASH, PERIOD, MOD4));
            // ru has semicolon on Shift+4.
            assert!(fires(&km, group, MOD4, KEY_SEMICOLON, SEMICOLON, MOD4));
            assert!(!fires(&km, group, MOD4 | SHIFT, KEY_4, SEMICOLON, MOD4));
        }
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

    fn spec(
        id: u64,
        keysym: u32,
        modifiers: u32,
        when_locked: bool,
        inhibitable: bool,
    ) -> KeyBindingSpec {
        KeyBindingSpec {
            id,
            keysym,
            modifiers,
            when_locked,
            inhibitable,
        }
    }

    /// The lock screen's rule: a binding the window manager lets work there
    /// takes no key a password needs.
    #[test]
    fn only_keys_a_password_does_not_need_may_be_taken_from_the_lock() {
        const CTRL: u32 = 4;
        const VOLUME_UP: u32 = 0x1008_ff13;
        const AUDIO_PLAY: u32 = 0x1008_ff14;
        const BRIGHTNESS_UP: u32 = 0x1008_ff02;
        const F5: u32 = 0xffc2;
        const SPACE: u32 = 0x20;
        let may =
            |keysym, modifiers| may_take_from_the_lock(&spec(1, keysym, modifiers, true, true));
        // Media, volume, backlight and function keys, Print: alone or not.
        for keysym in [VOLUME_UP, AUDIO_PLAY, BRIGHTNESS_UP, F5, PRINT] {
            assert!(may(keysym, 0), "{keysym:#x}");
            assert!(may(keysym, SHIFT), "{keysym:#x}");
        }
        // A character, with no modifier, Shift or AltGr: never.
        for keysym in [
            S,
            UPPER_S,
            ONE,
            EXCLAM,
            SPACE,
            CYRILLIC_ES,
            PERIOD,
            KP_ENTER,
        ] {
            for modifiers in [0, SHIFT, MOD5, SHIFT | MOD5] {
                assert!(!may(keysym, modifiers), "{keysym:#x} with {modifiers}");
            }
        }
        // Editing keys and the keys characters are typed with.
        for keysym in [
            0xff08, // BackSpace
            0xff09, // Tab
            0xff0d, // Return
            0xff1b, // Escape
            0xff51, // Left
            0xff57, // End
            0xffff, // Delete
            SHIFT_L, 0xffe5, // Caps_Lock
            0xfe03, // ISO_Level3_Shift (AltGr)
            0xfe08, // ISO_Next_Group
            0xfe20, // ISO_Left_Tab
        ] {
            assert!(!may(keysym, 0), "{keysym:#x}");
            assert!(!may(keysym, SHIFT), "{keysym:#x}");
        }
        // Chords no text is typed with: Super, Ctrl, Alt.
        assert!(may(S, MOD4));
        assert!(may(SPACE, MOD4));
        assert!(may(S, CTRL));
        assert!(may(SHIFT_L, MOD1));
        assert!(may(S, MOD4 | SHIFT));
    }

    /// While locked only the bindings that work there and pass the rule;
    /// while inhibited only those an inhibitor cannot take; with the
    /// switches' defaults (what revision 4 gives) nothing in either case.
    #[test]
    fn the_switches_choose_what_is_matched() {
        const VOLUME_UP: u32 = 0x1008_ff13;
        let all = vec![
            spec(1, VOLUME_UP, 0, true, true),
            spec(2, S, 0, true, true),
            spec(3, S, MOD4, false, false),
            spec(4, PRINT, 0, false, true),
            spec(5, S, MOD4 | SHIFT, true, false),
        ];
        let ids = |v: Vec<KeyBindingSpec>| v.iter().map(|b| b.id).collect::<Vec<_>>();
        assert_eq!(ids(matched_now(all.clone(), true, false)), [1, 5]);
        assert_eq!(ids(matched_now(all.clone(), true, true)), [1, 5]);
        assert_eq!(ids(matched_now(all.clone(), false, true)), [3, 5]);
        assert_eq!(ids(matched_now(all.clone(), false, false)), [1, 2, 3, 4, 5]);
        let defaults: Vec<KeyBindingSpec> = all
            .iter()
            .map(|b| spec(b.id, b.keysym, b.modifiers, false, true))
            .collect();
        assert!(matched_now(defaults.clone(), true, false).is_empty());
        assert!(matched_now(defaults, false, true).is_empty());
    }
}
