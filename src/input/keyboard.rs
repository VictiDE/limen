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
//! Each binding has two switches, set by the window manager with
//! `limen_key_binding_v1.set_switches` (revision 5; none until it does):
//!
//! - *when locked*: while the session is locked a binding is matched only
//!   if it has it **and** the press passes the lock rule
//!   ([`passes_lock_rule`], decided per press on the keysyms the key
//!   produces now, what the lock would receive): the binding names Ctrl,
//!   Alt or Super and the key is not a modifier key, or the key types no
//!   character and is neither an editing key nor a modifier key (the media,
//!   volume and backlight keys, the function keys, Print). The lock's
//!   password field gets every other key, so no binding can take a letter
//!   of a password, whatever the window manager asks
//!   (`docs/lock-security.md`, "Bindings at the lock screen"). Such a
//!   binding triggers also while the lock surface cannot take keys yet and
//!   after the lock client died, and limen does not hold input for the
//!   window manager's update then.
//! - *not inhibitable*: while the surface with keyboard focus has an active
//!   shortcuts inhibitor (a virtual machine, a remote desktop) only the
//!   bindings with it are matched; the client gets every other key.
//!
//! Without switches nothing is matched while locked or inhibited. A key a
//! binding took stays the binding's until it is released, whatever happens
//! in between (lock, unlock, switches, disable): the release reaches no
//! client.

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
    /// Also matched while the session is locked (if the press passes
    /// [`passes_lock_rule`]).
    pub when_locked: bool,
    /// Not matched while a shortcuts inhibitor is active.
    pub inhibitable: bool,
}

/// The modifiers no text is typed with: a chord with one of them takes no
/// character from a password field.
const COMMAND_MODIFIERS: u32 = 4 | 8 | 64;

/// An editing key (the protocol's list): BackSpace, Tab, Linefeed, Clear,
/// Return, Escape, Home to Begin (the arrows, Page Up and Down), Insert,
/// Delete, ISO_Left_Tab, and their keypad forms.
pub fn is_editing_key(keysym: u32) -> bool {
    matches!(
        keysym,
        0xff08..=0xff0b
            | 0xff0d
            | 0xff1b
            | 0xff50..=0xff58
            | 0xff63
            | 0xffff
            | 0xfe20
            | 0xff89
            | 0xff8d
            | 0xff95..=0xff9f
    )
}

/// A modifier key (the protocol's list): Shift_L to Hyper_R (Shift,
/// Control, Caps_Lock, Shift_Lock, Meta, Alt, Super, Hyper), ISO_Lock to
/// ISO_Level5_Lock (AltGr, latches, the layout switches), Mode_switch,
/// Num_Lock.
pub fn is_modifier_key(keysym: u32) -> bool {
    matches!(keysym, 0xffe1..=0xffee | 0xfe01..=0xfe13 | 0xff7e | 0xff7f)
}

/// What the lock rule needs to know of one press: the keysyms the key
/// produces in the keyboard's state at the press.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockKey {
    /// One of them has a Unicode value.
    pub types_character: bool,
    pub editing: bool,
    pub modifier: bool,
}

impl LockKey {
    pub fn from_keysyms(keysyms: &[u32]) -> Self {
        Self {
            types_character: keysyms
                .iter()
                .any(|k| xkb::keysym_to_utf32(xkb::Keysym::new(*k)) != 0),
            editing: keysyms.iter().any(|k| is_editing_key(*k)),
            modifier: keysyms.iter().any(|k| is_modifier_key(*k)),
        }
    }

    fn of_press(state: &xkb::State, keycode: xkb::Keycode) -> Self {
        let syms: Vec<u32> = state
            .key_get_syms(keycode)
            .iter()
            .map(|k| k.raw())
            .collect();
        Self::from_keysyms(&syms)
    }
}

/// The lock rule (`limen_key_binding_v1.set_switches`): whether a press of
/// `key` may trigger a `when_locked` binding of `modifiers` while the
/// session is locked. Never a modifier key; a chord with Ctrl, Alt or
/// Super; or a key that types no character and edits no text.
pub fn passes_lock_rule(modifiers: u32, key: &LockKey) -> bool {
    if key.modifier {
        return false;
    }
    modifiers & COMMAND_MODIFIERS != 0 || (!key.types_character && !key.editing)
}

/// The bindings matched now: while locked (`locked` is the press's key),
/// those that work at the lock screen and that the press passes the lock
/// rule for; while a shortcuts inhibitor is active, those it cannot take;
/// otherwise all.
fn matched_now(
    bindings: Vec<KeyBindingSpec>,
    locked: Option<&LockKey>,
    inhibited: bool,
) -> Vec<KeyBindingSpec> {
    if let Some(key) = locked {
        bindings
            .into_iter()
            .filter(|b| b.when_locked && passes_lock_rule(b.modifiers, key))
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

/// Whether a press of the key `code` (Linux code) with exactly the
/// modifiers `mods` (victi-config's bits: `input::remap`) held, in the
/// keyboard's current layout, matches one of `bindings`.
pub(crate) fn binding_with_mods(
    bindings: &[KeyBindingSpec],
    keymap: &xkb::Keymap,
    state: &xkb::State,
    code: u32,
    mods: u8,
) -> bool {
    use super::remap::{ALT, CTRL, SHIFT, SUPER};
    let mut mask = 0;
    for (bit, xkb_bit) in [(SHIFT, 1), (CTRL, 4), (ALT, 8), (SUPER, 64)] {
        if mods & bit != 0 {
            mask |= xkb_bit;
        }
    }
    let layout = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
    let mut other = xkb::State::new(keymap);
    other.update_mask(mask, 0, 0, 0, 0, layout);
    match_key(bindings, keymap, &other, xkb::Keycode::new(code + 8)).is_some()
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
        self.refresh_keyboard_locks();
    }

    /// Reads Caps Lock and Num Lock from the keyboard state's indicators
    /// (`limen_seat_v1.keyboard_locks`: 1 Caps Lock, 2 Num Lock); a keymap
    /// without such an indicator has it off.
    pub fn refresh_keyboard_locks(&mut self) {
        let Some(keyboard) = self.seat.get_keyboard() else {
            return;
        };
        let locks = keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: the reference does not outlive the lock guard.
            keyboard_locks(unsafe { xkb.state() })
        });
        self.input.keyboard_locks = locks;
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

/// `limen_seat_v1.keyboard_locks` of a keyboard state: Caps Lock (1) and
/// Num Lock (2) as its indicators show them; a keymap without such an
/// indicator has it off, whatever the modifiers.
pub fn keyboard_locks(state: &xkb::State) -> u32 {
    // Not `led_name_is_active`: xkbcommon answers -1 for an indicator the
    // keymap lacks, which the crate turns into `true`.
    let keymap = state.get_keymap();
    let on = |name: &str| {
        let index = keymap.led_get_index(name);
        index != xkb::LED_INVALID && state.led_index_is_active(index)
    };
    u32::from(on(xkb::LED_NAME_CAPS)) | (u32::from(on(xkb::LED_NAME_NUM)) << 1)
}

enum KeyAction {
    Pressed(u64),
    Released(Option<u64>),
    /// Not forwarded: the keyboard was not as the lock wants it.
    Dropped,
}

impl Limen {
    /// One key event (Linux evdev code) for the seat, after the remap
    /// table (`input::remap`): bindings, the lock, the focused client.
    pub(crate) fn deliver_key(&mut self, code: u32, pressed: bool) {
        let locked = self.scene.lock.is_locked();
        // A key a binding took stays the binding's until its release,
        // whatever happened since (the lock began or ended, the binding's
        // switches changed): the release and repeats reach no client.
        let swallowed = self.input.swallowed_keys.get(&code).copied();
        // While locked, a press that a `when_locked` binding takes within
        // the lock rule, decided before anything keeps the key for the lock:
        // it triggers whether the lock surface can take keys yet or not, and
        // after the lock client died.
        let locked_binding = if locked && pressed && swallowed.is_none() {
            self.locked_key_binding(code)
        } else {
            None
        };
        // Typed at a lock that cannot take keys yet: kept for it.
        if swallowed.is_none() && locked_binding.is_none() && self.lock_holds_key(code, pressed) {
            return;
        }
        // While locked: no grab, and the focus only on the lock holder's
        // surface (the invariant `input::focus` checks again per event).
        self.lock_guard_keyboard();
        self.exclusive_guard_keyboard();
        self.popups.cleanup();
        self.popup_grab_check();
        // Escape dismisses a look's or a plugin's popup grab, whatever the
        // popup does with it (`input::rights`): no client hears it, nor its
        // release.
        if pressed && code == crate::input::rights::KEY_ESC {
            self.rights.escaped();
        }
        let escape = !locked && pressed && swallowed.is_none() && self.held_grab_escape(code);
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
        // Unlocked: a client that inhibits shortcuts gets every key but those
        // of the bindings it cannot take. (Locked, `locked_binding` decided.)
        let bindings = if locked {
            Vec::new()
        } else {
            matched_now(
                self.wm_enabled_key_bindings(),
                None,
                self.shortcuts_inhibited(),
            )
        };
        let action = keyboard.input(self, keycode, state, serial, time, |state, _, handle| {
            if !pressed && let Some(binding) = swallowed {
                return FilterResult::Intercept(KeyAction::Released(binding));
            }
            if pressed && swallowed.is_some() {
                // A repeat of a bound key: still the binding's, no new event.
                return FilterResult::Intercept(KeyAction::Released(None));
            }
            if let Some(id) = locked_binding {
                return FilterResult::Intercept(KeyAction::Pressed(id));
            }
            if escape {
                return FilterResult::Intercept(KeyAction::Dropped);
            }
            if locked {
                if !state.lock_keyboard_clear() {
                    return FilterResult::Intercept(KeyAction::Dropped);
                }
                return FilterResult::Forward;
            }
            // A release that no binding took goes where its press went: a
            // binding that matches it now (Super pressed since, or enabled
            // since, as when a keyboard mode ends on this key's press) is
            // not pressed by it.
            if !pressed {
                return FilterResult::Forward;
            }
            match match_key_binding(&bindings, &handle) {
                Some(id) => FilterResult::Intercept(KeyAction::Pressed(id)),
                None => FilterResult::Forward,
            }
        });
        if escape {
            self.input.swallowed_keys.insert(code, None);
        }
        match action {
            Some(KeyAction::Pressed(id)) => {
                self.input.swallowed_keys.insert(code, Some(id));
                // The person turned to what the binding opens
                // (`input::rights`: a shell look's).
                if !locked {
                    self.rights.bound();
                }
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
        self.refresh_keyboard_locks();
    }

    /// While locked: the `when_locked` binding (the one created last) that
    /// a press of `code` triggers, if the press passes the lock rule for it;
    /// decided on the keyboard's state before the press, which is what the
    /// lock would receive.
    fn locked_key_binding(&mut self, code: u32) -> Option<u64> {
        let candidates: Vec<KeyBindingSpec> = self
            .wm_enabled_key_bindings()
            .into_iter()
            .filter(|b| b.when_locked)
            .collect();
        if candidates.is_empty() {
            return None;
        }
        let keyboard = self.seat.get_keyboard()?;
        let keycode = xkb::Keycode::new(code + 8);
        keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: the references do not outlive the lock guard.
            let (state, keymap) = unsafe { (xkb.state(), xkb.keymap()) };
            let key = LockKey::of_press(state, keycode);
            let allowed = matched_now(candidates.clone(), Some(&key), false);
            match_key(&allowed, keymap, state, keycode)
        })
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

    /// The locks are the indicators': with the usual keymap Caps Lock and
    /// Num Lock light them; a keymap without the indicators reports both
    /// off although the lock modifiers are locked.
    #[test]
    fn keyboard_locks_are_the_indicators() {
        const KEY_CAPSLOCK: u32 = 58;
        const KEY_NUMLOCK: u32 = 69;
        let tap = |state: &mut xkb::State, code: u32| {
            let key = xkb::Keycode::new(code + 8);
            state.update_key(key, xkb::KeyDirection::Down);
            state.update_key(key, xkb::KeyDirection::Up);
        };
        let km = keymap("us", "", "");
        let mut state = xkb::State::new(&km);
        assert_eq!(keyboard_locks(&state), 0);
        tap(&mut state, KEY_CAPSLOCK);
        assert_eq!(keyboard_locks(&state), 1);
        tap(&mut state, KEY_NUMLOCK);
        assert_eq!(keyboard_locks(&state), 3);
        tap(&mut state, KEY_CAPSLOCK);
        assert_eq!(keyboard_locks(&state), 2);

        // The same keymap without its indicators.
        let text = strip_indicator_blocks(&km.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1));
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let bare = xkb::Keymap::new_from_string(
            &context,
            text,
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::COMPILE_NO_FLAGS,
        )
        .expect("the keymap without indicators");
        assert!(bare.led_get_index(xkb::LED_NAME_CAPS) == xkb::LED_INVALID);
        let mut state = xkb::State::new(&bare);
        tap(&mut state, KEY_CAPSLOCK);
        tap(&mut state, KEY_NUMLOCK);
        assert_ne!(
            state.serialize_mods(xkb::STATE_MODS_LOCKED) & 2,
            0,
            "Caps Lock locked"
        );
        assert_eq!(keyboard_locks(&state), 0);
    }

    /// Removes the `indicator "..." { ... };` blocks of a keymap's text
    /// (the compat section's and the keycodes' `indicator N = "...";`).
    fn strip_indicator_blocks(text: &str) -> String {
        let mut out = String::new();
        let mut depth = 0usize;
        for line in text.lines() {
            let t = line.trim_start();
            if depth > 0 {
                depth += t.matches('{').count();
                depth -= t.matches('}').count().min(depth);
                continue;
            }
            if t.starts_with("indicator ") {
                if t.contains('{') && !t.contains('}') {
                    depth = 1;
                }
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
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

    /// The lock rule on keysyms: a binding the window manager lets work at
    /// the lock screen takes no key a password needs, and never a modifier
    /// key, whatever the chord.
    #[test]
    fn only_keys_a_password_does_not_need_pass_the_lock_rule() {
        const CTRL: u32 = 4;
        const VOLUME_UP: u32 = 0x1008_ff13;
        const AUDIO_PLAY: u32 = 0x1008_ff14;
        const BRIGHTNESS_UP: u32 = 0x1008_ff02;
        const F5: u32 = 0xffc2;
        const SPACE: u32 = 0x20;
        let passes =
            |keysym: u32, modifiers| passes_lock_rule(modifiers, &LockKey::from_keysyms(&[keysym]));
        // Media, volume, backlight and function keys, Print: alone or not.
        for keysym in [VOLUME_UP, AUDIO_PLAY, BRIGHTNESS_UP, F5, PRINT] {
            assert!(passes(keysym, 0), "{keysym:#x}");
            assert!(passes(keysym, SHIFT), "{keysym:#x}");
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
                assert!(!passes(keysym, modifiers), "{keysym:#x} with {modifiers}");
            }
        }
        // Editing keys: not alone, but with Ctrl, Alt or Super.
        for keysym in [
            0xff08, // BackSpace
            0xff09, // Tab
            0xff0d, // Return
            0xff1b, // Escape
            0xff51, // Left
            0xff57, // End
            0xffff, // Delete
            0xfe20, // ISO_Left_Tab
            0xff9f, // KP_Delete
        ] {
            assert!(!passes(keysym, 0), "{keysym:#x}");
            assert!(!passes(keysym, SHIFT), "{keysym:#x}");
            assert!(passes(keysym, CTRL | MOD1), "{keysym:#x}");
        }
        // Modifier keys: never, not even in a chord with Ctrl, Alt, Super.
        for keysym in [
            SHIFT_L, 0xffe3, // Control_L
            0xffe5, // Caps_Lock
            0xffe9, // Alt_L
            0xffeb, // Super_L
            0xfe03, // ISO_Level3_Shift (AltGr)
            0xfe08, // ISO_Next_Group
            0xfe13, // ISO_Level5_Lock
            0xff7e, // Mode_switch
            0xff7f, // Num_Lock
        ] {
            for modifiers in [0, CTRL, MOD1, MOD4, CTRL | MOD1 | MOD4] {
                assert!(!passes(keysym, modifiers), "{keysym:#x} with {modifiers}");
            }
        }
        // Chords no text is typed with: Super, Ctrl, Alt.
        assert!(passes(S, MOD4));
        assert!(passes(SPACE, MOD4));
        assert!(passes(S, CTRL));
        assert!(passes(S, MOD4 | SHIFT));
        // Several keysyms: one character or one editing keysym decides.
        assert!(!passes_lock_rule(0, &LockKey::from_keysyms(&[F5, S])));
        assert!(!passes_lock_rule(0, &LockKey::from_keysyms(&[F5, 0xff08])));
        // A key that produces nothing passes (the lock would get nothing).
        assert!(passes_lock_rule(0, &LockKey::from_keysyms(&[])));
    }

    /// The rule is decided on what the key produces now, not on the
    /// binding's keysym: the keypad's 4 types `4` with Num Lock on (does
    /// not pass alone) and is KP_Left, an editing key, without it (does not
    /// pass either); the `s` key in a Cyrillic layout types `ы`.
    #[test]
    fn the_lock_rule_looks_at_what_the_key_produces() {
        const KEY_KP4: u32 = 75;
        const KEY_NUMLOCK: u32 = 69;
        let km = keymap("us,ru", "", "");
        let mut state = xkb::State::new(&km);
        let key =
            |state: &xkb::State, code: u32| LockKey::of_press(state, xkb::Keycode::new(code + 8));
        let kp4 = key(&state, KEY_KP4);
        assert!(kp4.editing && !kp4.types_character, "{kp4:?}");
        state.update_key(xkb::Keycode::new(KEY_NUMLOCK + 8), xkb::KeyDirection::Down);
        state.update_key(xkb::Keycode::new(KEY_NUMLOCK + 8), xkb::KeyDirection::Up);
        let kp4 = key(&state, KEY_KP4);
        assert!(kp4.types_character && !kp4.editing, "{kp4:?}");
        assert!(!passes_lock_rule(0, &kp4));
        assert!(key(&state, KEY_NUMLOCK).modifier);
        // The Russian layout: the key of `s` types a character there too.
        state.update_mask(0, 0, 0, 0, 0, 1);
        let s_key = key(&state, KEY_S);
        assert!(s_key.types_character);
        assert!(!passes_lock_rule(0, &s_key));
        assert!(passes_lock_rule(MOD4, &s_key));
    }

    /// While locked only the bindings that work there and that the press
    /// passes the rule for; while inhibited only those an inhibitor cannot
    /// take; without switches nothing in either case.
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
        let volume = LockKey::from_keysyms(&[VOLUME_UP]);
        let letter = LockKey::from_keysyms(&[S]);
        let shift = LockKey::from_keysyms(&[SHIFT_L]);
        // Locked, the press decides: the volume key passes for every marked
        // binding (matching then picks by keysym); a letter only for chords.
        assert_eq!(
            ids(matched_now(all.clone(), Some(&volume), false)),
            [1, 2, 5]
        );
        assert_eq!(ids(matched_now(all.clone(), Some(&letter), true)), [5]);
        assert!(matched_now(all.clone(), Some(&shift), false).is_empty());
        assert_eq!(ids(matched_now(all.clone(), None, true)), [3, 5]);
        assert_eq!(ids(matched_now(all.clone(), None, false)), [1, 2, 3, 4, 5]);
        let defaults: Vec<KeyBindingSpec> = all
            .iter()
            .map(|b| spec(b.id, b.keysym, b.modifiers, false, true))
            .collect();
        assert!(matched_now(defaults.clone(), Some(&volume), false).is_empty());
        assert!(matched_now(defaults, None, true).is_empty());
    }
}
