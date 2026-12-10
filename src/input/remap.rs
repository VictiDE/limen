//! Key remaps: a table of keys the window manager gives
//! (`limen_seat_v1.set_key_remaps`, capability `key_remaps`), applied to
//! the keys as the keyboard reports them, before xkb, bindings and clients.
//! VictiDE's plugins ask for such tables (victi-session's docs/plugins.md,
//! "Key remaps"); the shell hands the approved ones to metator, which gives
//! limen the table for the window that has focus.
//!
//! # Why on key codes, before xkb
//!
//! A Wayland client is sent key codes, never keysyms: it reads them with
//! the keymap itself. A remap can only change what a client sees by
//! changing the code it is sent, so remaps work on Linux input event codes
//! (the physical keys) and xkb runs on what they made. What follows for
//! layouts: a rule names keys by where they are on the keyboard (the plugin
//! writes them as a US keyboard names them), so a rule stays on the same
//! physical keys whatever layout is active, and what the key it becomes
//! types is what that key types in the layout active then (Caps Lock made
//! Escape is Escape everywhere; `j` made the key `h` types `р` in a Russian
//! layout).
//!
//! # The machine
//!
//! [`Remapper`] turns each key event into the events the seat gets:
//!
//! - A modifier key (Shift, Ctrl, Alt, Super, as [`modifier_bit`] lists)
//!   is never remapped; it is counted, so the rules and the reserved
//!   combinations look at the modifier keys really held.
//! - A press of another key looks for the rule of its key with exactly the
//!   modifiers held, else the rule of its key without modifiers (which keeps
//!   the held modifiers for the key it becomes). Not remapped: a press that
//!   is, or would become, a reserved combination (the caller's
//!   `reserved`).
//! - A rule's own modifiers are let go for its key (*suppressed*: Ctrl+H
//!   made BackSpace is BackSpace without Ctrl) and pressed again when its
//!   key is let go, if still held; the modifiers of its target are pressed
//!   for it (*synthetic*: `j` made Ctrl+Tab) and let go before any other
//!   key's press and with its release.
//! - What a press became is kept until its release: a release always lets
//!   go of what the press pressed, whatever happened to the table, the
//!   layer or the focus in between (no stuck key). A press of a key already
//!   down (a repeat a backend sends) repeats what it became.
//! - Two keys held that became the same key: the second press is told as a
//!   release and a press of it (a new stroke), and it is let go only when
//!   the last of them is.
//!
//! Applied ([`Limen::remap_applies`]) only while the session is not
//! locked, the keyboard is on a window (not on a layer surface such as a
//! dialog of the shell or the launcher, not on a surface of the window
//! manager), and that window is no password, polkit or secret prompt
//! (victi-config's `plugin::keys::protected_app`). When it stops applying,
//! the synthetic modifiers are let go and the suppressed ones pressed again
//! at once, so the lock never gets a modifier no key holds.
//!
//! # The panic combination
//!
//! Ctrl+Alt+Shift+Escape, as physical keys (either Ctrl, Alt and Shift),
//! while the session is not locked: the table is removed, the press and its
//! release reach no client, and the window manager hears `key_panic` (it
//! drops plugins' remaps and keyboard modes for the session). Matched on
//! the true keys before any rule, so no table can take it away or make it.
//!
//! # Cost
//!
//! With no table, a key costs what it did before plus the counting of the
//! modifier keys and one comparison for the panic combination.

use crate::Limen;

/// victi-config's modifier bits (`schema::metator::Modifiers`), which the
/// protocol uses for remaps.
pub const SUPER: u8 = 1;
pub const CTRL: u8 = 2;
pub const ALT: u8 = 4;
pub const SHIFT: u8 = 8;
const ALL_MODS: u8 = SUPER | CTRL | ALT | SHIFT;

/// The most rules a table holds (the protocol's limit).
pub const MAX_RULES: usize = 512;
/// The largest key code (`KEY_MAX`).
const KEY_MAX: u32 = 0x2ff;

/// Linux key codes this module names.
pub mod codes {
    pub const ESC: u32 = 1;
    pub const LEFTCTRL: u32 = 29;
    pub const LEFTSHIFT: u32 = 42;
    pub const RIGHTSHIFT: u32 = 54;
    pub const LEFTALT: u32 = 56;
    pub const NUMLOCK: u32 = 69;
    pub const RIGHTCTRL: u32 = 97;
    pub const RIGHTALT: u32 = 100;
    pub const LEFTMETA: u32 = 125;
    pub const RIGHTMETA: u32 = 126;
}

/// The modifier bit of a modifier key, or `None` for any other key. Right
/// Alt counts as Alt (AltGr in many layouts: never remapped either).
pub fn modifier_bit(code: u32) -> Option<u8> {
    use codes::*;
    match code {
        LEFTSHIFT | RIGHTSHIFT => Some(SHIFT),
        LEFTCTRL | RIGHTCTRL => Some(CTRL),
        LEFTALT | RIGHTALT => Some(ALT),
        LEFTMETA | RIGHTMETA => Some(SUPER),
        _ => None,
    }
}

/// A key no rule may name: a modifier key, or Num Lock.
fn unmappable(code: u32) -> bool {
    modifier_bit(code).is_some() || code == codes::NUMLOCK
}

/// The key pressed for a synthetic modifier.
fn synthetic_key(bit: u8) -> u32 {
    match bit {
        SHIFT => codes::LEFTSHIFT,
        CTRL => codes::LEFTCTRL,
        ALT => codes::LEFTALT,
        _ => codes::LEFTMETA,
    }
}

/// One rule of a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    pub from: u32,
    pub from_mods: u8,
    pub to: u32,
    pub to_mods: u8,
}

/// The rules of `set_key_remaps`: four native-endian uint32 each. `None`
/// (the request is ignored) for a length that is not a multiple of 16
/// bytes, more than [`MAX_RULES`] rules, a key code over `KEY_MAX` or 0, a
/// modifier key as a source or a target, or unknown modifier bits.
pub fn parse_rules(bytes: &[u8]) -> Option<Vec<Rule>> {
    if !bytes.len().is_multiple_of(16) || bytes.len() / 16 > MAX_RULES {
        return None;
    }
    let int = |b: &[u8]| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
    let (chunks, _) = bytes.as_chunks::<16>();
    let mut rules = Vec::with_capacity(chunks.len());
    for c in chunks {
        let (from, from_mods, to, to_mods) = (
            int(&c[0..4]),
            int(&c[4..8]),
            int(&c[8..12]),
            int(&c[12..16]),
        );
        let key_ok = |k: u32| k != 0 && k <= KEY_MAX && !unmappable(k);
        let mods_ok = |m: u32| m & !u32::from(ALL_MODS) == 0;
        if !(key_ok(from) && key_ok(to) && mods_ok(from_mods) && mods_ok(to_mods)) {
            return None;
        }
        rules.push(Rule {
            from,
            from_mods: from_mods as u8,
            to,
            to_mods: to_mods as u8,
        });
    }
    Some(rules)
}

/// What one key's press became, kept until its release.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Held {
    /// The key pressed.
    code: u32,
    /// The key the seat was told.
    out: u32,
    /// Modifier keys (held) let go for it.
    suppressed: Vec<u32>,
}

/// What [`Remapper::key`] says of one key event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Outcome {
    /// What the seat gets, in order: key codes, pressed or released.
    pub events: Vec<(u32, bool)>,
    /// The panic combination was pressed: the table is gone.
    pub panic: bool,
}

/// The remap state of one keyboard (see the module documentation).
#[derive(Debug, Default)]
pub struct Remapper {
    rules: Vec<Rule>,
    /// Modifier keys held, as their codes.
    mods_held: Vec<u32>,
    /// Keys held whose presses were looked at with a table.
    held: Vec<Held>,
    /// Modifier keys the seat was told are down that no key holds.
    synthetic: Vec<u32>,
    /// Modifier keys held that the seat was told are up.
    suppressed: Vec<u32>,
    /// Keys whose press the panic combination took: their release too.
    eaten: Vec<u32>,
    /// The last decision of [`Limen::remap_applies`].
    applying: bool,
}

impl Remapper {
    /// Whether a table is set.
    pub fn has_table(&self) -> bool {
        !self.rules.is_empty()
    }

    /// Whether it applied at the last key or settle.
    pub fn is_applying(&self) -> bool {
        self.applying
    }

    pub fn rules(&self) -> &[Rule] {
        &self.rules
    }

    /// Keys whose press a table changed and that are still held.
    pub fn held_remapped(&self) -> usize {
        self.held.iter().filter(|h| h.out != h.code).count()
    }

    /// The modifier bits of the modifier keys held now.
    pub fn true_mods(&self) -> u8 {
        self.mods_held
            .iter()
            .filter_map(|c| modifier_bit(*c))
            .fold(0, |a, b| a | b)
    }

    /// A new table. Keys held now that were not looked at (pressed with no
    /// table: `pressed`, the seat's keys down) are noted as themselves, so a
    /// repeat of one is not remapped mid-stroke; a key down because a held
    /// key became it is already noted.
    pub fn set_rules(&mut self, rules: Vec<Rule>, pressed: &[u32]) {
        if self.rules.is_empty() && !rules.is_empty() {
            for &code in pressed {
                if modifier_bit(code).is_none()
                    && !self.held.iter().any(|h| h.code == code || h.out == code)
                {
                    self.held.push(Held {
                        code,
                        out: code,
                        suppressed: Vec::new(),
                    });
                }
            }
        }
        self.rules = rules;
    }

    /// The modifiers the seat was told are down: those held, less the
    /// suppressed ones, plus the synthetic ones.
    fn downstream_mods(&self) -> u8 {
        let held = self
            .mods_held
            .iter()
            .filter(|c| !self.suppressed.contains(c))
            .filter_map(|c| modifier_bit(*c))
            .fold(0, |a, b| a | b);
        self.synthetic
            .iter()
            .filter_map(|c| modifier_bit(*c))
            .fold(held, |a, b| a | b)
    }

    /// Lets go of the synthetic modifiers.
    fn release_synthetic(&mut self, out: &mut Vec<(u32, bool)>) {
        for code in self.synthetic.drain(..) {
            out.push((code, false));
        }
    }

    /// The table stops applying (or applies again): the synthetic
    /// modifiers are let go and the suppressed ones pressed again, so the
    /// seat's modifiers are the keys held. Returns the events for the seat.
    pub fn settle(&mut self, applying: bool) -> Vec<(u32, bool)> {
        let mut out = Vec::new();
        if self.applying && !applying {
            self.release_synthetic(&mut out);
            for code in std::mem::take(&mut self.suppressed) {
                if self.mods_held.contains(&code) {
                    out.push((code, true));
                }
            }
            for h in &mut self.held {
                h.suppressed.clear();
            }
        }
        self.applying = applying;
        out
    }

    /// The rule a press of `code` with `mods` held uses: exactly those
    /// modifiers, else the key's rule without modifiers; the first given.
    fn rule_for(&self, code: u32, mods: u8) -> Option<Rule> {
        let exact = self
            .rules
            .iter()
            .find(|r| r.from == code && r.from_mods == mods);
        exact
            .or_else(|| {
                self.rules
                    .iter()
                    .find(|r| r.from == code && r.from_mods == 0)
            })
            .copied()
    }

    /// How many keys held were told to the seat as `out`.
    fn holding(&self, out: u32) -> usize {
        self.held.iter().filter(|h| h.out == out).count()
    }

    /// One key event. `applying`: whether the table applies now
    /// ([`Limen::remap_applies`]); `locked`: the session is locked (no
    /// panic then: the lock gets every key). `reserved(code, mods)`: whether
    /// that combination is one the session keeps (no rule touches it).
    pub fn key(
        &mut self,
        code: u32,
        pressed: bool,
        applying: bool,
        locked: bool,
        reserved: &mut dyn FnMut(u32, u8) -> bool,
    ) -> Outcome {
        let mut out = Outcome {
            events: self.settle(applying),
            panic: false,
        };
        if let Some(bit) = modifier_bit(code) {
            self.modifier(code, bit, pressed, &mut out.events);
            return out;
        }
        if !pressed {
            if let Some(i) = self.eaten.iter().position(|c| *c == code) {
                self.eaten.swap_remove(i);
                return out;
            }
            self.release(code, &mut out.events);
            return out;
        }
        // The panic combination, on the keys really held.
        if code == codes::ESC && !locked && self.true_mods() == CTRL | ALT | SHIFT {
            out.events.extend(self.panic());
            self.eaten.push(code);
            out.panic = true;
            return out;
        }
        if let Some(h) = self.held.iter().find(|h| h.code == code) {
            // A repeat: what the press became.
            out.events.push((h.out, true));
            return out;
        }
        if self.rules.is_empty() && self.held.is_empty() {
            // No table and nothing it made still held: the key itself.
            self.release_synthetic(&mut out.events);
            out.events.push((code, true));
            return out;
        }
        self.release_synthetic(&mut out.events);
        let mods = self.true_mods();
        let rule = (applying && !reserved(code, mods))
            .then(|| self.rule_for(code, mods))
            .flatten()
            .filter(|r| !reserved(r.to, (mods & !r.from_mods) | r.to_mods));
        let Some(rule) = rule else {
            self.press_as(code, code, Vec::new(), &mut out.events);
            return out;
        };
        // The source's modifiers that the target does not have are let go.
        let drop = rule.from_mods & !rule.to_mods;
        let mut suppressed = Vec::new();
        for &m in &self.mods_held {
            if modifier_bit(m).is_some_and(|b| b & drop != 0) && !self.suppressed.contains(&m) {
                suppressed.push(m);
            }
        }
        for &m in &suppressed {
            out.events.push((m, false));
            self.suppressed.push(m);
        }
        // The target's modifiers the seat does not have are pressed.
        let down = self.downstream_mods();
        for bit in [SUPER, CTRL, ALT, SHIFT] {
            if rule.to_mods & bit != 0 && down & bit == 0 {
                let k = synthetic_key(bit);
                out.events.push((k, true));
                self.synthetic.push(k);
            }
        }
        self.press_as(code, rule.to, suppressed, &mut out.events);
        out
    }

    /// Tells the seat `out` is pressed for the key `code`.
    fn press_as(
        &mut self,
        code: u32,
        out: u32,
        suppressed: Vec<u32>,
        events: &mut Vec<(u32, bool)>,
    ) {
        if self.holding(out) > 0 {
            // Another key holds it: a new stroke of it.
            events.push((out, false));
        }
        events.push((out, true));
        self.held.push(Held {
            code,
            out,
            suppressed,
        });
    }

    fn release(&mut self, code: u32, events: &mut Vec<(u32, bool)>) {
        let Some(i) = self.held.iter().position(|h| h.code == code) else {
            // Pressed while no table was looked at: itself.
            events.push((code, false));
            return;
        };
        let h = self.held.swap_remove(i);
        if self.holding(h.out) == 0 {
            events.push((h.out, false));
        }
        if h.out != h.code {
            self.release_synthetic(events);
        }
        for m in h.suppressed {
            if let Some(j) = self.suppressed.iter().position(|s| *s == m) {
                self.suppressed.swap_remove(j);
                if self.mods_held.contains(&m) {
                    events.push((m, true));
                }
            }
        }
    }

    fn modifier(&mut self, code: u32, _bit: u8, pressed: bool, events: &mut Vec<(u32, bool)>) {
        if pressed {
            let repeat = self.mods_held.contains(&code);
            if !repeat {
                // A new press: an earlier target's modifiers go first.
                self.release_synthetic(events);
                self.mods_held.push(code);
            }
            if !self.suppressed.contains(&code) {
                events.push((code, true));
            }
        } else {
            self.mods_held.retain(|c| *c != code);
            if let Some(j) = self.suppressed.iter().position(|s| *s == code) {
                // The seat had it up already.
                self.suppressed.swap_remove(j);
                for h in &mut self.held {
                    h.suppressed.retain(|s| *s != code);
                }
            } else {
                events.push((code, false));
            }
        }
    }

    /// The panic combination: the table goes, the seat's modifiers become
    /// the keys held again. The keys held keep what they became until
    /// released.
    fn panic(&mut self) -> Vec<(u32, bool)> {
        self.rules.clear();
        let mut events = Vec::new();
        self.release_synthetic(&mut events);
        for code in std::mem::take(&mut self.suppressed) {
            if self.mods_held.contains(&code) {
                events.push((code, true));
            }
        }
        for h in &mut self.held {
            h.suppressed.clear();
        }
        events
    }

    /// The session is paused (or the keyboard is gone): nothing is held.
    pub fn reset(&mut self) {
        let rules = std::mem::take(&mut self.rules);
        *self = Remapper::default();
        self.rules = rules;
    }
}

/// The combinations the session keeps for itself, on key codes and the
/// modifier keys held (victi-config's `plugin::remap::reserved_combo`):
/// Escape with any modifier, Ctrl+Alt with F1 to F12, Delete or BackSpace,
/// Alt+SysRq, Super+L, and the panic combination.
pub fn reserved_codes(code: u32, mods: u8) -> bool {
    victi_config::plugin::remap::reserved_combo(code as u16, mods).is_some()
}

impl Limen {
    /// Whether the remap table applies to the next key: the session is
    /// not locked, the keyboard is on a window the window manager focused
    /// (or a popup of its client; no exclusive layer surface over it, no
    /// grab of another client), and that window is no password, polkit or
    /// secret prompt.
    pub(crate) fn remap_applies(&self) -> bool {
        use smithay::reexports::wayland_server::Resource;
        if !self.input.remap.has_table() || self.scene.lock.is_locked() {
            return false;
        }
        let crate::input::FocusTarget::Window(id) = self.input.wm_focus else {
            return false;
        };
        if self.exclusive_keyboard_layer().is_some() {
            return false;
        }
        let Some(node) = self.scene.node(id) else {
            return false;
        };
        let window_client = node.wl_surface().client().map(|c| c.id());
        let focus_client = self
            .input
            .keyboard_focus
            .as_ref()
            .and_then(|s| s.client())
            .map(|c| c.id());
        if window_client.is_none() || focus_client != window_client {
            return false;
        }
        let app = node.app_id().unwrap_or_default();
        !victi_config::plugin::keys::protected_app(&app)
    }

    /// Whether the combination `code` + `mods` is one no remap may take or
    /// make: [`reserved_codes`], or what a key binding of the window manager
    /// that cannot be inhibited or works at the lock screen would take.
    pub(crate) fn remap_reserved(&mut self, code: u32, mods: u8) -> bool {
        if reserved_codes(code, mods) {
            return true;
        }
        let bindings: Vec<_> = self
            .wm_enabled_key_bindings()
            .into_iter()
            .filter(|b| b.when_locked || !b.inhibitable)
            .collect();
        if bindings.is_empty() {
            return false;
        }
        let Some(keyboard) = self.seat.get_keyboard() else {
            return false;
        };
        keyboard.with_xkb_state(self, |context| {
            let xkb = context.xkb().lock().unwrap();
            // SAFETY: the references do not outlive the lock guard.
            let (state, keymap) = unsafe { (xkb.state(), xkb.keymap()) };
            super::keyboard::binding_with_mods(&bindings, keymap, state, code, mods)
        })
    }

    /// A key from a backend: through the remap table, then to the seat.
    pub(crate) fn handle_key(&mut self, code: u32, pressed: bool) {
        let applying = self.remap_applies();
        let locked = self.scene.lock.is_locked();
        let mut remap = std::mem::take(&mut self.input.remap);
        let outcome = remap.key(code, pressed, applying, locked, &mut |c, m| {
            self.remap_reserved(c, m)
        });
        self.input.remap = remap;
        for (c, p) in outcome.events {
            self.deliver_key(c, p);
        }
        if outcome.panic {
            tracing::info!("the panic combination: key remaps removed");
            self.wm_key_panic();
        }
    }

    /// The table stops (or starts) applying without a key: the seat's
    /// modifiers are put right at once (after a focus change, the lock).
    pub(crate) fn remap_settle(&mut self) {
        let applying = self.remap_applies();
        let events = self.input.remap.settle(applying);
        for (c, p) in events {
            self.deliver_key(c, p);
        }
    }

    /// `set_key_remaps`, applied.
    pub(crate) fn set_key_remaps(&mut self, rules: Vec<Rule>) {
        let pressed: Vec<u32> = self
            .seat
            .get_keyboard()
            .map(|k| {
                k.pressed_keys()
                    .iter()
                    .map(|k| k.raw().saturating_sub(8))
                    .collect()
            })
            .unwrap_or_default();
        tracing::debug!("key remaps: {} rules", rules.len());
        self.input.remap.set_rules(rules, &pressed);
        self.remap_settle();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u32 = 30;
    const B: u32 = 48;
    const H: u32 = 35;
    const J: u32 = 36;
    const L: u32 = 38;
    const X: u32 = 45;
    const TAB: u32 = 15;
    const BACKSPACE: u32 = 14;
    const CAPS: u32 = 58;
    const DELETE: u32 = 111;
    const ESC: u32 = codes::ESC;
    const LCTRL: u32 = codes::LEFTCTRL;
    const RCTRL: u32 = codes::RIGHTCTRL;
    const LSHIFT: u32 = codes::LEFTSHIFT;
    const LALT: u32 = codes::LEFTALT;

    fn rule(from: u32, from_mods: u8, to: u32, to_mods: u8) -> Rule {
        Rule {
            from,
            from_mods,
            to,
            to_mods,
        }
    }

    fn table(rules: &[Rule]) -> Remapper {
        let mut r = Remapper::default();
        r.set_rules(rules.to_vec(), &[]);
        r
    }

    /// One key event, applying, unlocked, nothing reserved but the fixed
    /// combinations.
    fn key(r: &mut Remapper, code: u32, pressed: bool) -> Vec<(u32, bool)> {
        r.key(code, pressed, true, false, &mut |c, m| reserved_codes(c, m))
            .events
    }

    fn down(c: u32) -> (u32, bool) {
        (c, true)
    }
    fn up(c: u32) -> (u32, bool) {
        (c, false)
    }

    #[test]
    fn a_key_becomes_another_and_its_release_follows_its_press() {
        let mut r = table(&[rule(CAPS, 0, ESC, 0), rule(A, 0, B, 0)]);
        assert_eq!(key(&mut r, CAPS, true), [down(ESC)]);
        assert_eq!(key(&mut r, CAPS, false), [up(ESC)]);
        assert_eq!(key(&mut r, A, true), [down(B)]);
        // A repeat from a backend repeats what it became.
        assert_eq!(key(&mut r, A, true), [down(B)]);
        assert_eq!(key(&mut r, A, false), [up(B)]);
        // Not in the table: itself.
        assert_eq!(key(&mut r, X, true), [down(X)]);
        assert_eq!(key(&mut r, X, false), [up(X)]);
        assert_eq!(r.held_remapped(), 0);
    }

    /// Press A (made B), the table changes (another layer, another window,
    /// removed), release A: B is let go, never A.
    #[test]
    fn a_release_lets_go_of_what_the_press_became_whatever_the_table_is_now() {
        let mut r = table(&[rule(A, 0, B, 0)]);
        assert_eq!(key(&mut r, A, true), [down(B)]);
        r.set_rules(vec![rule(A, 0, X, 0)], &[]);
        assert_eq!(key(&mut r, A, false), [up(B)]);
        assert_eq!(key(&mut r, A, true), [down(X)]);
        r.set_rules(Vec::new(), &[]);
        assert_eq!(key(&mut r, A, false), [up(X)]);
        // Removed while held, then pressed with no table: itself.
        assert_eq!(key(&mut r, A, true), [down(A)]);
        assert_eq!(key(&mut r, A, false), [up(A)]);
    }

    /// A key held as itself when a table comes is not remapped mid-stroke.
    #[test]
    fn a_key_held_when_the_table_comes_stays_itself() {
        let mut r = Remapper::default();
        assert_eq!(key(&mut r, A, true), [down(A)]);
        r.set_rules(vec![rule(A, 0, B, 0)], &[A]);
        assert_eq!(key(&mut r, A, true), [down(A)]);
        assert_eq!(key(&mut r, A, false), [up(A)]);
        assert_eq!(key(&mut r, A, true), [down(B)]);
        assert_eq!(key(&mut r, A, false), [up(B)]);
    }

    /// Ctrl+H made BackSpace: Ctrl is let go for it and pressed again with
    /// its release while still held.
    #[test]
    fn a_combination_s_modifiers_are_let_go_for_its_target() {
        let mut r = table(&[rule(H, CTRL, BACKSPACE, 0)]);
        assert_eq!(key(&mut r, LCTRL, true), [down(LCTRL)]);
        assert_eq!(key(&mut r, H, true), [up(LCTRL), down(BACKSPACE)]);
        assert_eq!(key(&mut r, H, false), [up(BACKSPACE), down(LCTRL)]);
        assert_eq!(key(&mut r, LCTRL, false), [up(LCTRL)]);
        // Ctrl let go first: nothing pressed again.
        assert_eq!(key(&mut r, RCTRL, true), [down(RCTRL)]);
        assert_eq!(key(&mut r, H, true), [up(RCTRL), down(BACKSPACE)]);
        assert_eq!(key(&mut r, RCTRL, false), []);
        assert_eq!(key(&mut r, H, false), [up(BACKSPACE)]);
        // Without Ctrl, h is h; with Ctrl and Shift, no rule either.
        assert_eq!(key(&mut r, H, true), [down(H)]);
        assert_eq!(key(&mut r, H, false), [up(H)]);
        key(&mut r, LCTRL, true);
        key(&mut r, LSHIFT, true);
        assert_eq!(key(&mut r, H, true), [down(H)]);
        assert_eq!(r.true_mods(), CTRL | SHIFT);
    }

    /// j made Ctrl+Tab: Ctrl pressed for it, let go with it, and before any
    /// other key's press.
    #[test]
    fn a_target_s_modifiers_are_pressed_for_it_and_never_outlive_it() {
        let mut r = table(&[rule(J, 0, TAB, CTRL)]);
        assert_eq!(key(&mut r, J, true), [down(LCTRL), down(TAB)]);
        assert_eq!(key(&mut r, J, false), [up(TAB), up(LCTRL)]);
        // Another key while j is held: Ctrl goes first.
        key(&mut r, J, true);
        assert_eq!(key(&mut r, X, true), [up(LCTRL), down(X)]);
        assert_eq!(key(&mut r, J, false), [up(TAB)]);
        assert_eq!(key(&mut r, X, false), [up(X)]);
        // Ctrl held already: not pressed twice, and kept at the release.
        key(&mut r, LCTRL, true);
        assert_eq!(key(&mut r, J, true), [down(TAB)]);
        assert_eq!(key(&mut r, J, false), [up(TAB)]);
        assert_eq!(key(&mut r, LCTRL, false), [up(LCTRL)]);
        // A modifier pressed while j holds a synthetic Ctrl: Ctrl goes first.
        key(&mut r, J, true);
        assert_eq!(key(&mut r, LSHIFT, true), [up(LCTRL), down(LSHIFT)]);
        assert_eq!(key(&mut r, J, false), [up(TAB)]);
    }

    /// A plain rule keeps the held modifiers: Shift+CapsLock is Shift+Escape.
    #[test]
    fn a_plain_rule_keeps_the_modifiers_held() {
        let mut r = table(&[rule(A, 0, B, 0), rule(A, SHIFT, X, 0)]);
        key(&mut r, LSHIFT, true);
        // The exact rule wins (Shift let go for it).
        assert_eq!(key(&mut r, A, true), [up(LSHIFT), down(X)]);
        assert_eq!(key(&mut r, A, false), [up(X), down(LSHIFT)]);
        key(&mut r, LCTRL, true);
        // Ctrl+Shift: no exact rule; the plain one, with both kept.
        assert_eq!(key(&mut r, A, true), [down(B)]);
        assert_eq!(key(&mut r, A, false), [up(B)]);
    }

    /// Two keys made one: the second press is a new stroke, and it is let
    /// go only with the last.
    #[test]
    fn two_keys_made_one() {
        let mut r = table(&[rule(A, 0, X, 0), rule(B, 0, X, 0)]);
        assert_eq!(key(&mut r, A, true), [down(X)]);
        assert_eq!(key(&mut r, B, true), [up(X), down(X)]);
        assert_eq!(key(&mut r, A, false), []);
        assert_eq!(key(&mut r, B, false), [up(X)]);
        // The same with the key itself held.
        assert_eq!(key(&mut r, X, true), [down(X)]);
        assert_eq!(key(&mut r, A, true), [up(X), down(X)]);
        assert_eq!(key(&mut r, X, false), []);
        assert_eq!(key(&mut r, A, false), [up(X)]);
    }

    /// The table removed while keys are held: each is let go as what it
    /// became, the synthetic and suppressed modifiers at once.
    #[test]
    fn the_table_removed_while_keys_are_held() {
        let mut r = table(&[
            rule(J, 0, TAB, CTRL),
            rule(H, ALT, BACKSPACE, 0),
            rule(A, 0, B, 0),
        ]);
        key(&mut r, LALT, true);
        assert_eq!(key(&mut r, H, true), [up(LALT), down(BACKSPACE)]);
        assert_eq!(key(&mut r, A, true), [down(B)]);
        r.set_rules(Vec::new(), &[]);
        // Not applying any more: Alt pressed again at once.
        assert_eq!(r.settle(false), [down(LALT)]);
        assert_eq!(key(&mut r, H, false), [up(BACKSPACE)]);
        assert_eq!(key(&mut r, A, false), [up(B)]);
        assert_eq!(key(&mut r, LALT, false), [up(LALT)]);
        // Nothing left held.
        assert_eq!(r.held_remapped(), 0);
        assert_eq!(r.true_mods(), 0);
        let mut r = table(&[rule(J, 0, TAB, CTRL)]);
        key(&mut r, J, true);
        assert_eq!(r.settle(false), [up(LCTRL)]);
        assert_eq!(key(&mut r, J, false), [up(TAB)]);
        // A key pressed after the table went that a held key had become: a
        // new stroke of it, let go only when both are.
        let mut r = table(&[rule(A, 0, B, 0)]);
        assert_eq!(key(&mut r, A, true), [down(B)]);
        r.set_rules(Vec::new(), &[]);
        assert_eq!(key(&mut r, B, true), [up(B), down(B)]);
        assert_eq!(key(&mut r, B, false), []);
        assert_eq!(key(&mut r, A, false), [up(B)]);
        // Nothing held and no table: a key is itself, and nothing is kept.
        assert_eq!(key(&mut r, B, true), [down(B)]);
        assert_eq!(key(&mut r, B, false), [up(B)]);
        assert_eq!(r.held_remapped(), 0);
    }

    /// The table stops applying (the lock, a prompt, a layer): no rule for
    /// new presses; the keys held let go as they were pressed.
    #[test]
    fn nothing_is_remapped_while_the_table_does_not_apply() {
        let mut r = table(&[rule(A, 0, X, 0), rule(H, CTRL, BACKSPACE, 0)]);
        let mut locked = |c, p| {
            r.key(c, p, false, true, &mut |c, m| reserved_codes(c, m))
                .events
        };
        assert_eq!(locked(A, true), [down(A)]);
        assert_eq!(locked(A, false), [up(A)]);
        assert_eq!(locked(LCTRL, true), [down(LCTRL)]);
        assert_eq!(locked(H, true), [down(H)]);
        assert_eq!(locked(H, false), [up(H)]);
        assert_eq!(locked(LCTRL, false), [up(LCTRL)]);
        // Pressed while it applied, released after: what it became.
        assert_eq!(key(&mut r, A, true), [down(X)]);
        let events = r
            .key(A, false, false, true, &mut |c, m| reserved_codes(c, m))
            .events;
        assert_eq!(events, [up(X)]);
    }

    /// The session's combinations are never remapped, nor made by a rule.
    #[test]
    fn reserved_combinations_are_neither_remapped_nor_made() {
        // Delete made x: Ctrl+Alt+Delete stays itself.
        let mut r = table(&[
            rule(DELETE, 0, X, 0),
            rule(A, 0, DELETE, 0),
            rule(L, 0, J, 0),
            rule(J, 0, L, 0),
        ]);
        key(&mut r, LCTRL, true);
        key(&mut r, LALT, true);
        assert_eq!(key(&mut r, DELETE, true), [down(DELETE)]);
        key(&mut r, DELETE, false);
        // a made Delete with Ctrl+Alt held would be Ctrl+Alt+Delete: a stays a.
        assert_eq!(key(&mut r, A, true), [down(A)]);
        key(&mut r, A, false);
        key(&mut r, LCTRL, false);
        key(&mut r, LALT, false);
        // Super+L: never taken, never made.
        key(&mut r, codes::LEFTMETA, true);
        assert_eq!(key(&mut r, L, true), [down(L)]);
        key(&mut r, L, false);
        assert_eq!(key(&mut r, J, true), [down(J)]);
        key(&mut r, J, false);
        key(&mut r, codes::LEFTMETA, false);
        // Alone, both rules work.
        assert_eq!(key(&mut r, L, true), [down(J)]);
        assert_eq!(key(&mut r, J, true), [down(L)]);
        // Escape with a modifier cannot be made either.
        let mut r = table(&[rule(CAPS, 0, ESC, 0)]);
        assert_eq!(key(&mut r, CAPS, true), [down(ESC)]);
        key(&mut r, CAPS, false);
        key(&mut r, LSHIFT, true);
        assert_eq!(key(&mut r, CAPS, true), [down(CAPS)]);
        // The caller's own reserved combinations (bindings that cannot be
        // inhibited) are asked for both the press and its target.
        let mut r = table(&[rule(A, 0, B, 0)]);
        let mut asked = Vec::new();
        let events = r
            .key(A, true, true, false, &mut |c, m| {
                asked.push((c, m));
                c == B
            })
            .events;
        assert_eq!(events, [down(A)]);
        assert_eq!(asked, [(A, 0), (B, 0)]);
    }

    /// Ctrl+Alt+Shift+Escape on the keys held: the table goes, the press and
    /// its release reach nobody; not at the lock; not made by a rule.
    #[test]
    fn the_panic_combination_drops_the_table() {
        let mut r = table(&[
            rule(A, 0, B, 0),
            rule(J, 0, TAB, CTRL),
            rule(CAPS, 0, ESC, 0),
        ]);
        key(&mut r, J, true);
        key(&mut r, LALT, true);
        key(&mut r, LSHIFT, true);
        key(&mut r, RCTRL, true);
        // Caps Lock made Escape with Ctrl+Alt+Shift: no panic (and no remap:
        // Escape with modifiers is reserved).
        let o = r.key(CAPS, true, true, false, &mut |c, m| reserved_codes(c, m));
        assert!(!o.panic);
        assert_eq!(o.events, [down(CAPS)]);
        key(&mut r, CAPS, false);
        let o = r.key(ESC, true, true, false, &mut |c, m| reserved_codes(c, m));
        assert!(o.panic);
        assert!(o.events.is_empty(), "{:?}", o.events);
        assert!(!r.has_table());
        assert_eq!(key(&mut r, ESC, false), []);
        // The key held keeps what it became.
        assert_eq!(key(&mut r, J, false), [up(TAB)]);
        assert_eq!(key(&mut r, A, true), [down(A)]);
        // Locked: the lock gets it.
        let mut r = table(&[rule(A, 0, B, 0)]);
        for m in [LCTRL, LALT, LSHIFT] {
            r.key(m, true, false, true, &mut |_, _| false);
        }
        let o = r.key(ESC, true, false, true, &mut |_, _| false);
        assert!(!o.panic);
        assert_eq!(o.events, [down(ESC)]);
        assert!(r.has_table());
        // With no table too (it ends a keyboard mode).
        let mut r = Remapper::default();
        for m in [LCTRL, LALT, LSHIFT] {
            key(&mut r, m, true);
        }
        let o = r.key(ESC, true, true, false, &mut |_, _| false);
        assert!(o.panic && o.events.is_empty());
        // Ctrl+Alt+Escape (no Shift) is not it.
        let mut r = Remapper::default();
        key(&mut r, LCTRL, true);
        key(&mut r, LALT, true);
        assert!(!r.key(ESC, true, true, false, &mut |_, _| false).panic);
    }

    /// Stuck-key attempts: every press and release in any order, the table
    /// changing between them, ends with nothing held downstream.
    #[test]
    fn no_stuck_keys_whatever_the_order() {
        let tables = [
            vec![
                rule(A, 0, B, 0),
                rule(J, 0, TAB, CTRL),
                rule(H, CTRL, BACKSPACE, 0),
            ],
            vec![rule(A, 0, X, SHIFT), rule(B, 0, X, 0), rule(H, 0, A, 0)],
            Vec::new(),
        ];
        let keys = [A, B, J, H, X, LCTRL, LSHIFT, LALT];
        // A small deterministic generator.
        let mut seed: u64 = 0x5eed;
        let mut next = |n: usize| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) as usize) % n
        };
        for _round in 0..200 {
            let mut r = table(&tables[0]);
            let mut down_now: std::collections::BTreeMap<u32, i32> = Default::default();
            let mut physical: Vec<u32> = Vec::new();
            for _ in 0..40 {
                match next(10) {
                    0 => {
                        let t = tables[next(tables.len())].clone();
                        r.set_rules(t, &physical);
                    }
                    1 => {
                        for (c, p) in r.settle(next(2) == 0) {
                            let d = down_now.entry(c).or_default();
                            assert!(
                                !p || *d == 0 || modifier_bit(c).is_some(),
                                "{c} pressed twice"
                            );
                            *d = i32::from(p);
                        }
                    }
                    _ => {
                        let k = keys[next(keys.len())];
                        let pressed = !physical.contains(&k);
                        if pressed {
                            physical.push(k);
                        } else {
                            physical.retain(|c| *c != k);
                        }
                        let applying = next(4) != 0;
                        for (c, p) in r
                            .key(k, pressed, applying, false, &mut |c, m| {
                                reserved_codes(c, m)
                            })
                            .events
                        {
                            let d = down_now.entry(c).or_default();
                            if p {
                                *d = 1;
                            } else {
                                assert_eq!(*d, 1, "{c} released while not down");
                                *d = 0;
                            }
                        }
                    }
                }
            }
            for k in physical.clone() {
                for (c, p) in r
                    .key(k, false, next(2) == 0, false, &mut |c, m| {
                        reserved_codes(c, m)
                    })
                    .events
                {
                    *down_now.entry(c).or_default() = i32::from(p);
                }
            }
            for (c, p) in r.settle(false) {
                *down_now.entry(c).or_default() = i32::from(p);
            }
            assert!(
                down_now.values().all(|d| *d == 0),
                "held downstream: {down_now:?}"
            );
        }
    }

    #[test]
    fn a_table_is_checked_whole() {
        let bytes = |v: &[u32]| v.iter().flat_map(|x| x.to_ne_bytes()).collect::<Vec<u8>>();
        assert_eq!(
            parse_rules(&bytes(&[CAPS, 0, ESC, 0, H, 2, BACKSPACE, 0])),
            Some(vec![rule(CAPS, 0, ESC, 0), rule(H, CTRL, BACKSPACE, 0)])
        );
        assert_eq!(parse_rules(&[]), Some(Vec::new()));
        for bad in [
            bytes(&[CAPS, 0, ESC]),
            bytes(&[LCTRL, 0, CAPS, 0]),
            bytes(&[CAPS, 0, LSHIFT, 0]),
            bytes(&[CAPS, 0, codes::NUMLOCK, 0]),
            bytes(&[CAPS, 16, ESC, 0]),
            bytes(&[CAPS, 0, 0, 0]),
            bytes(&[CAPS, 0, 0x300, 0]),
        ] {
            assert_eq!(parse_rules(&bad), None, "{bad:?}");
        }
        let many: Vec<u32> = (0..=MAX_RULES).flat_map(|_| [A, 0, B, 0]).collect();
        assert_eq!(parse_rules(&bytes(&many)), None);
    }
}
