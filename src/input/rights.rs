//! Who may have the keyboard: the one rule for the surfaces of a look's
//! and a plugin's clients (`input::program::Program::is_held`), whatever
//! path tried to give them the keys.
//!
//! **The paths.** A client hears keys only on the surface that has the
//! seat's keyboard focus, and every `wl_keyboard.enter`, `key` and
//! `modifiers` goes through [`Limen::allowed_keyboard_target`]
//! (`input::focus`), which asks [`Limen::keyboard_right`]. The focus gets
//! to a surface by one of these, and no other:
//!
//! | path | where it is decided | a held client's surface |
//! |---|---|---|
//! | the window manager focuses a window | `update_keyboard_focus` | a toplevel the window manager chose, as any program's |
//! | the window manager focuses a layer surface | `update_keyboard_focus` | only with a grant (below) |
//! | a layer surface asks for the keyboard exclusively | `exclusive_keyboard_layer` | only with a grant (below) |
//! | a popup grab (`xdg_popup.grab`, of a toplevel's, a layer surface's or a popup's popup) | `protocol::popup` | only as [`Limen::held_popup_grab`] says |
//! | a grab ends and smithay gives the keyboard back where it was | smithay | put right before the next key (`held_guard_keyboard`) |
//! | the window manager's shell surfaces and decorations | `update_keyboard_focus` | never a held client's |
//! | the session lock | `protocol::lock` | only the lock program's (launcher-handed) |
//! | xdg-activation, a taskbar's activate | the window manager decides | as the window manager's focus |
//!
//! What follows the keyboard focus needs no rule of its own: text input
//! (`zwp_text_input_v3` enters the focused surface only), the clipboard
//! offered to the focused client, a shortcut inhibitor (active only while
//! its surface has the keyboard, and never a look's part's or a plugin's,
//! `protocol::keyboard_ext`). An input method, a virtual keyboard and
//! clipboard control are not offered to a look's part's or a plugin's
//! clients at all (`protocol::security::LOOK_WITHHELD`). Dragging gives no
//! keys.
//!
//! **Grants.** A held client's layer surface has the keyboard only with a
//! grant, given when it starts to ask for it (exclusively, or by the
//! window manager's focus) while the person has just turned to that client:
//! the seat's latest press (a button or a touch on a surface; never a key)
//! went to one of its surfaces at most [`SUMMON_LASTS`] ago, or the shell
//! summoned its connection (`protocol::handing`: a key of the person's that
//! opens it) at most as long ago, with no press since. Keys neither give
//! nor take a grant (typing on while a launcher opens loses nothing). A
//! grant ends when the surface stops asking, unmaps, may not hold the
//! keyboard any more (`input::exclusive`'s `exclusive_unfit`), or the
//! person presses on another client's surface or on nothing: then the
//! keyboard goes back where the window manager put it, and only a new
//! press or summon gives it again.
//!
//! **Popups** of a held client inherit exactly their parent's right: the
//! first popup of a chain may grab only with the serial of a button or
//! touch press at most [`GRAB_PRESS_LASTS`] old, delivered to that popup's
//! own parent; a popup of a layer surface that takes no keyboard
//! (`keyboard_interactivity` none) never; a nested popup only while its
//! parent popup holds the grab. A key's serial never lets a held client
//! grab, so a popup cannot grab again with what is typed into it after
//! the person dismissed it. Escape and a press outside always dismiss a
//! held client's grab (limen does, whatever the client does with them).
//!
//! **The band.** While a surface of a program that is not VictiDE's own
//! (`crate::state::ClientState::own`) has the keys by any path but a
//! window's (an exclusive or focused layer surface, a popup of a layer
//! surface, a held client's popup grab of any parent) and is not one of
//! VictiDE's protected dialogs, limen draws the amber band along the edges
//! of every output (`input::exclusive`). A window is a window: framed,
//! titled and listed by the window manager, which chose it. A look's scene
//! the shell handed in as one of a look from the system's looks folder
//! ([`system_look`]: VictiDE's own package's built-in looks) is held to
//! every rule here as any look's is, and only the band is not drawn for
//! it; a look installed in the person's folder, a plugin's program and a
//! shell look's processes always show it.
//!
//! **A shell look** (`input::program::Program::ShellLook`) is a program the
//! person approved as one, and its processes are offered what any program
//! is; for the keyboard they are one client together, held to the same
//! rule with two differences. Its layer surface is given a grant also when
//! the person just pressed one of the window manager's key bindings (a
//! shell look's launcher and menus open from its bindings, through
//! programs of its own), or pressed any surface of the look's; a press on
//! another of the look's surfaces does not take a grant. A binding counts
//! for [`BINDING_LASTS`], longer than a press: what it opens comes through
//! the window manager and the look's own programs. What has the keys may
//! hand them on within the look: while a surface of the look's holds a
//! grant, or for [`SUMMON_LASTS`] after one stopped asking (the person
//! chose an entry of its launcher, which closed and opened a menu), another
//! of its surfaces is given one too; a press outside the look, or Escape,
//! ends that. Its popups grab as
//! any program's (with the serial the protocol asks for), and Escape is its
//! own to handle; while one of its grabs holds, the band shows. It never
//! has VictiDE's standing, and an exclusive layer surface of its never takes
//! the keyboard without a press or a binding just before.

use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

use smithay::{
    reexports::wayland_server::{
        Resource,
        backend::{ClientId, ObjectId},
        protocol::wl_surface::WlSurface,
    },
    utils::{SERIAL_COUNTER, Serial},
    wayland::{
        compositor::{get_parent, get_role},
        shell::{
            wlr_layer::{KeyboardInteractivity, Layer},
            xdg::XDG_POPUP_ROLE,
        },
    },
};

use crate::{Limen, input::FocusTarget, protocol::handing::Handed, state::ClientState};

/// How long after a press on a held client, or a summon of it, one of its
/// surfaces may begin to hold the keyboard (scaena's summon lasts as long).
pub const SUMMON_LASTS: Duration = Duration::from_secs(5);

/// How long after one of the window manager's key bindings a shell look's
/// surface may begin to hold the keyboard: its launcher comes through the
/// window manager, a program of the look's and its scene, which on a busy
/// machine takes many seconds. Any press since ends it.
pub const BINDING_LASTS: Duration = Duration::from_secs(30);

/// How old the press a held client's popup grabs with may be.
pub const GRAB_PRESS_LASTS: Duration = Duration::from_secs(1);

/// The presses remembered for popup grabs.
const PRESSES: usize = 16;

/// The evdev code of Escape.
pub const KEY_ESC: u32 = 1;

/// What the person last turned to.
#[derive(Debug, Clone, PartialEq)]
enum Intent {
    /// A press on a surface of this client (`None`: on nothing), and
    /// whether the client is a shell look's.
    Press(Option<ClientId>, bool),
    /// The shell's summon of the connection it handed in with this number.
    Summon(u32),
    /// A key that one of the window manager's key bindings took.
    Binding,
}

/// A button or touch press delivered to a surface.
#[derive(Debug, Clone)]
struct Press {
    serial: Serial,
    surface: WlSurface,
    at: Instant,
}

/// The state of the rule (see the module documentation).
#[derive(Debug, Default)]
pub struct Rights {
    /// The latest press or summon, with when.
    last: Option<(Intent, Instant)>,
    /// The latest button and touch presses (never keys).
    presses: VecDeque<Press>,
    /// Held clients' layer surfaces that may have the keyboard, with when
    /// the grant was given and whether the surface is a shell look's.
    grants: HashMap<ObjectId, (Instant, bool)>,
    /// When a shell look's grant last ended without a press outside the
    /// look or Escape: the look may hand the keys on until
    /// [`SUMMON_LASTS`] later.
    handed_on: Option<Instant>,
    /// When the person last pressed Escape or pressed outside a shell look:
    /// a shell look's grant that ends after that hands nothing on.
    turned_away: Option<Instant>,
    /// The root of the popup grab limen let a held client begin, while it
    /// may last.
    grab_root: Option<WlSurface>,
    /// Whether the band was drawn at the last look (a change asks for a
    /// frame of every output).
    sign: bool,
}

fn data<T>(surface: &WlSurface, f: impl FnOnce(&ClientState) -> T) -> Option<T> {
    surface
        .client()
        .and_then(|c| c.get_data::<ClientState>().map(f))
}

/// Whether `surface` is a look's or a plugin's (read when its client
/// connected, or given by the shell's hand).
pub fn held(surface: &WlSurface) -> bool {
    data(surface, |d| d.program.is_held()).unwrap_or(false)
}

/// Whether `surface` is a shell look's process's
/// (`input::program::Program::ShellLook`).
pub fn shell_look(surface: &WlSurface) -> bool {
    data(surface, |d| {
        d.program == crate::input::program::Program::ShellLook
    })
    .unwrap_or(false)
}

/// Whether `surface`'s client is VictiDE's own
/// (`crate::state::ClientState::own`).
pub fn own(surface: &WlSurface) -> bool {
    data(surface, ClientState::own).unwrap_or(false)
}

/// The number the shell handed `surface`'s connection in with, if it was a
/// look's scene.
fn handed_number(surface: &WlSurface) -> Option<u32> {
    data(surface, |d| d.handed)?.look_number()
}

/// Whether `surface`'s client is a look's scene process the shell handed
/// in as one of a look from the system's looks folder
/// (`protocol::handing::ROLE_SYSTEM_LOOK`): held as any look's, but no band
/// is drawn while it has the keys.
pub fn system_look(surface: &WlSurface) -> bool {
    data(surface, |d| matches!(d.handed, Handed::SystemLook(_))).unwrap_or(false)
}

/// The surface whose role decides for `surface`: a popup's root (a
/// toplevel, a layer surface, the window manager's), a subsurface's
/// parent's, else itself.
pub(crate) fn keyboard_root(surface: &WlSurface) -> WlSurface {
    let mut at = surface.clone();
    for _ in 0..=crate::protocol::popup::MAX_POPUP_DEPTH {
        if get_role(&at) == Some(XDG_POPUP_ROLE) {
            match crate::protocol::popup::popup_root(&at) {
                Some(root) => at = root,
                None => return at,
            }
            continue;
        }
        match get_parent(&at) {
            Some(parent) => at = parent,
            None => return at,
        }
    }
    at
}

/// Whether `surface` is `parent` or a subsurface below it.
fn within(surface: &WlSurface, parent: &WlSurface) -> bool {
    let mut at = Some(surface.clone());
    for _ in 0..64 {
        match at {
            Some(s) if &s == parent => return true,
            Some(s) => at = get_parent(&s),
            None => return false,
        }
    }
    false
}

impl Rights {
    /// A button or touch press delivered to `surface` (`None`: on
    /// nothing): the person turned to its client.
    pub(crate) fn pressed(&mut self, serial: Serial, surface: Option<&WlSurface>) {
        let now = Instant::now();
        let client = surface.and_then(Resource::client).map(|c| c.id());
        let shell = surface.is_some_and(shell_look);
        if !shell {
            self.handed_on = None;
            self.turned_away = Some(now);
        }
        self.last = Some((Intent::Press(client, shell), now));
        if let Some(surface) = surface {
            if self.presses.len() >= PRESSES {
                self.presses.pop_front();
            }
            self.presses.push_back(Press {
                serial,
                surface: surface.clone(),
                at: now,
            });
        }
    }

    /// The shell summoned the connection it handed in with `number`.
    pub fn summoned(&mut self, number: u32) {
        self.last = Some((Intent::Summon(number), Instant::now()));
    }

    /// The person pressed Escape: a shell look may not hand the keys on.
    pub(crate) fn escaped(&mut self) {
        self.handed_on = None;
        self.turned_away = Some(Instant::now());
    }

    /// The person pressed a key one of the window manager's bindings took.
    pub(crate) fn bound(&mut self) {
        self.last = Some((Intent::Binding, Instant::now()));
    }

    /// Whether `serial` is a button or touch press at most `lasts` old,
    /// delivered to `parent` or to a subsurface of it.
    fn press_on(&self, serial: Serial, parent: &WlSurface, lasts: Duration) -> bool {
        self.presses
            .iter()
            .any(|p| p.serial == serial && p.at.elapsed() <= lasts && within(&p.surface, parent))
    }

    /// Whether the person just turned to `surface`'s client: the latest
    /// press went to it, or the latest summon was of its connection, at
    /// most [`SUMMON_LASTS`] ago.
    fn fresh(&self, surface: &WlSurface) -> bool {
        if shell_look(surface)
            && (self
                .grants
                .values()
                .any(|(since, shell)| *shell && self.turned_away.is_none_or(|t| t < *since))
                || self
                    .handed_on
                    .is_some_and(|at| at.elapsed() <= SUMMON_LASTS))
        {
            return true;
        }
        let Some((intent, at)) = &self.last else {
            return false;
        };
        let lasts = if *intent == Intent::Binding {
            BINDING_LASTS
        } else {
            SUMMON_LASTS
        };
        if at.elapsed() > lasts {
            return false;
        }
        let shell = shell_look(surface);
        match intent {
            Intent::Press(Some(client), on_shell) => {
                surface.client().is_some_and(|c| &c.id() == client) || (shell && *on_shell)
            }
            Intent::Press(None, _) => false,
            Intent::Summon(n) => handed_number(surface) == Some(*n),
            Intent::Binding => shell,
        }
    }

    /// Whether a press since `since` went elsewhere than `surface`'s
    /// client.
    fn pressed_elsewhere(&self, surface: &WlSurface, since: Instant) -> bool {
        match &self.last {
            Some((Intent::Press(client, on_shell), at)) if *at > since => {
                client.as_ref() != surface.client().map(|c| c.id()).as_ref()
                    && !(*on_shell && shell_look(surface))
            }
            _ => false,
        }
    }

    /// The root of the held client's popup grab limen let begin, while it
    /// may last.
    pub(crate) fn grab_root(&self) -> Option<&WlSurface> {
        self.grab_root.as_ref()
    }

    /// Whether the held layer surface `surface` has a grant.
    pub(crate) fn granted(&self, surface: &WlSurface) -> bool {
        self.grants.contains_key(&surface.id())
    }
}

impl Limen {
    /// Whether `surface` may hear keys now, as far as the rule for held
    /// clients goes (see the module documentation; the lock's rule is
    /// `protocol::lock`'s). Any surface of a client that is not held may.
    pub(crate) fn keyboard_right(&self, surface: &WlSurface) -> bool {
        if !held(surface) {
            return true;
        }
        let root = keyboard_root(surface);
        // A popup of the grab limen let it begin, while the grab holds.
        if &root != surface
            && self.rights.grab_root.as_ref() == Some(&root)
            && self.input.popup_grab.is_some()
        {
            return true;
        }
        if let Some(id) = self.scene.node_for_surface(&root) {
            // A window: the window manager's focus.
            return self.input.wm_focus == FocusTarget::Window(id) && &root == surface;
        }
        if self.scene.layer_for_surface(&root).is_some() {
            return self.rights.granted(&root) && &root == surface;
        }
        false
    }

    /// Gives and takes held clients' grants (see the module
    /// documentation). Called after every dispatch and before every key
    /// (`exclusive_guard_keyboard`), and when the keyboard focus is worked
    /// out. Returns whether a grant was given or taken.
    pub(crate) fn refresh_grants(&mut self) -> bool {
        let mut asking: Vec<(WlSurface, bool)> = Vec::new();
        for layer in self.scene.layers() {
            let surface = layer.surface.wl_surface();
            if !held(surface) {
                continue;
            }
            let state = layer.surface.cached_state();
            let exclusive = matches!(layer.surface.layer(), Layer::Top | Layer::Overlay)
                && state.keyboard_interactivity == KeyboardInteractivity::Exclusive;
            let focused = self.input.wm_focus == FocusTarget::Layer(layer.id)
                && state.keyboard_interactivity != KeyboardInteractivity::None;
            let fit = if exclusive {
                self.exclusive_unfit(layer).is_none()
            } else {
                layer.mapped && !layer.hidden
            };
            asking.push((surface.clone(), (exclusive || focused) && fit));
        }
        let rights = &mut self.rights;
        let before: Vec<ObjectId> = rights.grants.keys().cloned().collect();
        let mut ended_shell = false;
        let turned_away = rights.turned_away;
        rights.grants.retain(|id, (since, shell)| {
            let keep = asking.iter().any(|(s, a)| *a && &s.id() == id);
            // A shell look's surface that stopped asking while the person
            // stayed with the look (chose an entry, say) may hand on.
            ended_shell |= !keep && *shell && turned_away.is_none_or(|t| t < *since);
            keep
        });
        if ended_shell {
            rights.handed_on = Some(Instant::now());
        }
        // Grants a press elsewhere ended go first, so that none of them
        // lets a shell look hand the keys on.
        for (surface, asks) in &asking {
            if let (true, Some((since, _))) = (*asks, rights.grants.get(&surface.id()).copied())
                && rights.pressed_elsewhere(surface, since)
            {
                tracing::debug!(surface = ?surface.id(), "a press elsewhere: a look's or plugin's surface lets go of the keyboard");
                rights.grants.remove(&surface.id());
            }
        }
        for (surface, asks) in &asking {
            if *asks && !rights.grants.contains_key(&surface.id()) && rights.fresh(surface) {
                tracing::debug!(surface = ?surface.id(), "a look's or plugin's surface may have the keyboard: the person just turned to it");
                rights
                    .grants
                    .insert(surface.id(), (Instant::now(), shell_look(surface)));
            }
        }
        if let Some(root) = &self.rights.grab_root
            && (self.input.popup_grab.is_none() || !root.is_alive())
        {
            self.rights.grab_root = None;
        }
        self.rights.grants.len() != before.len()
            || before.iter().any(|id| !self.rights.grants.contains_key(id))
    }

    /// Whether a held client's popup may grab with `serial` (see the
    /// module documentation): `parent` is its parent, `root` its chain's
    /// root.
    pub(crate) fn held_popup_grab(
        &self,
        parent: &WlSurface,
        root: &WlSurface,
        serial: Serial,
    ) -> Result<(), &'static str> {
        // A shell look's: as any program's (the band shows while it holds).
        if shell_look(root) {
            return Ok(());
        }
        // A popup of a layer surface that takes no keyboard: never.
        if let Some(layer) = self
            .scene
            .layer_for_surface(root)
            .and_then(|id| self.scene.layer(id))
            && layer.surface.cached_state().keyboard_interactivity == KeyboardInteractivity::None
        {
            return Err("its layer surface takes no keyboard");
        }
        // A nested popup of the grab limen let begin: it inherits it.
        if parent != root
            && self.rights.grab_root.as_ref() == Some(root)
            && self
                .input
                .popup_grab
                .as_ref()
                .is_some_and(|g| !g.has_ended() && g.current_grab().is_some_and(|f| &f.0 == parent))
        {
            return Ok(());
        }
        if self.rights.press_on(serial, parent, GRAB_PRESS_LASTS) {
            return Ok(());
        }
        Err("not a press on its parent within a second")
    }

    /// A popup grab began: a held client's on `root`, or another's.
    pub(crate) fn grab_began(&mut self, held_root: Option<&WlSurface>) {
        self.rights.grab_root = held_root.cloned();
    }

    /// Escape while a held client's popup grab holds the keyboard: the
    /// grab and its popups are dismissed, and the key is the person's (no
    /// client hears it or its release). Returns whether it was taken.
    pub(crate) fn held_grab_escape(&mut self, code: u32) -> bool {
        if code != KEY_ESC || self.rights.grab_root.as_ref().is_none_or(shell_look) {
            return false;
        }
        let Some(grab) = self.input.popup_grab.clone() else {
            return false;
        };
        if grab.has_ended() {
            return false;
        }
        tracing::debug!("Escape dismisses a look's or plugin's popup grab");
        let mut grab = grab;
        grab.ungrab(smithay::desktop::PopupUngrabStrategy::All);
        self.popup_gone();
        self.rights.grab_root = None;
        true
    }

    /// A button or touch press on `surface` while a held client's popup
    /// grab holds: one on another surface of the same client than the
    /// grab's popups and their parent (its wallpaper, another part's bar)
    /// ends the grab before the press is delivered. smithay ends a grab on
    /// a press on another client or on nothing; a press outside always
    /// dismisses a held grab.
    pub(crate) fn held_grab_press(&mut self, surface: Option<&WlSurface>) {
        let (Some(root), Some(surface)) = (self.rights.grab_root.clone(), surface) else {
            return;
        };
        if surface.client().map(|c| c.id()) != root.client().map(|c| c.id())
            || keyboard_root(surface) == root
        {
            return;
        }
        let Some(mut grab) = self.input.popup_grab.clone() else {
            return;
        };
        if grab.has_ended() {
            return;
        }
        tracing::debug!("a press outside a look's or plugin's popups dismisses its grab");
        grab.ungrab(smithay::desktop::PopupUngrabStrategy::All);
        self.popup_gone();
        self.rights.grab_root = None;
    }

    /// Grants given and taken (`refresh_grants`), and the focus worked
    /// out again if what should have the keyboard may not any more (a
    /// press elsewhere took a grant). Before every key and after every
    /// dispatch, ahead of the exclusive holder's guard.
    pub(crate) fn refresh_grants_and_focus(&mut self) {
        let changed = self.refresh_grants();
        let wanted_wrong = self
            .input
            .keyboard_focus
            .as_ref()
            .is_some_and(|s| !self.keyboard_right(s));
        if changed || wanted_wrong {
            self.refresh_keyboard_focus();
        }
    }

    /// Keeps the keyboard where the rule allows, after every dispatch and
    /// before every key: a focus smithay or a grab left on a held surface
    /// that may not have it (a grab's end gives the keyboard back to where
    /// it was) moves to what should have it; and the band is drawn, or
    /// not, from the next frame of every output.
    pub(crate) fn held_guard_keyboard(&mut self) {
        if let Some(keyboard) = self.seat.get_keyboard()
            && let Some(focus) = keyboard.current_focus().map(|f| f.0)
            && !self.keyboard_right(&focus)
        {
            if let Some(mut grab) = self.input.popup_grab.clone() {
                tracing::debug!(
                    "a popup grab on a look's or plugin's surface that may not have the keyboard: dismissed"
                );
                grab.ungrab(smithay::desktop::PopupUngrabStrategy::All);
                self.popup_gone();
            } else if keyboard.is_grabbed() {
                keyboard.unset_grab(self);
            }
            let wanted = self.input.keyboard_focus.clone().filter(|s| s.is_alive());
            if keyboard.current_focus().map(|f| f.0) != wanted {
                keyboard.set_focus(self, wanted.map(Into::into), SERIAL_COUNTER.next_serial());
            }
        }
        let sign = self.keyboard_sign();
        if sign != self.rights.sign {
            self.rights.sign = sign;
            self.mark_changed();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_summon_and_a_press_last_five_seconds_a_grab_press_one() {
        assert_eq!(SUMMON_LASTS, Duration::from_secs(5));
        assert_eq!(GRAB_PRESS_LASTS, Duration::from_secs(1));
        let mut r = Rights::default();
        r.summoned(3);
        assert_eq!(
            r.last.as_ref().map(|l| l.0.clone()),
            Some(Intent::Summon(3))
        );
        r.pressed(SERIAL_COUNTER.next_serial(), None);
        assert_eq!(
            r.last.as_ref().map(|l| l.0.clone()),
            Some(Intent::Press(None, false))
        );
        assert!(r.presses.is_empty(), "a press on nothing is no grab's");
    }
}
