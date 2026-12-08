//! Monitors powered off and on (DPMS), and the laptop lid.
//!
//! **Powering off.** An output limen powers off stays what it was in the
//! layout: its `wl_output` global, its windows, layer surfaces and lock
//! surface, its place; the window manager hears nothing. The backend stops
//! making frames for it (DRM: one commit turns the CRTC and its planes off;
//! headless: its frame timer stops), so nothing is rendered and its surfaces'
//! frame callbacks are answered by the sweep about once a second
//! (`protocol::frame_callbacks`), as a hidden window's are. What powers
//! outputs off:
//!
//! - `zwlr_output_power_management_v1` (`protocol::output_power`): the
//!   lock daemon when the seat has been idle for `[lock] monitors_off_after`
//!   of `shell.toml`, `wlopm --off '*'` from a key binding;
//! - the debug socket's `power off [OUTPUT]`.
//!
//! **Waking.** Any input that shows a person is there (a key or button
//! pressed, the pointer moved or scrolled, a touch, a gesture begun; not a
//! release) powers every output limen powered off on again, before the
//! event goes where it would have gone: the event that wakes the monitors is
//! delivered (as niri and sway deliver it), so a key pressed to wake them is
//! typed into the focused window, or into the lock's password field. The
//! next frame of each output is drawn anew and in full (DRM: a modeset).
//! The lock daemon's idle notification hears `resumed` as for any input.
//! A session that becomes active again (a VT switch back) wakes them too.
//!
//! **The session lock.** An output powered off shows nothing: once its
//! power-off commit is made it counts as covered for `locked`
//! (`Backend::frame_shown`), so a lock asked for while the monitors are off
//! is confirmed; powered on again it shows a frame drawn from the scene as it
//! is then, which, while locked, is a lock frame. So the first frame after
//! waking a locked session is the lock, never the desktop.
//!
//! **Asleep.** When every output was powered off (all at once, or the last
//! one), the monitors are asleep: an output that joins the layout meanwhile
//! (a monitor plugged in, or one that comes back after it disconnected
//! itself when it powered off, which some do) starts powered off too, so
//! such a monitor does not wake itself (niri's rule).
//!
//! **The lid.** A laptop's internal panel (`eDP-*`, `LVDS*`, `DSI-*`) is
//! disabled while the lid is closed and another monitor is enabled: it
//! leaves the layout, and the window manager moves its windows as for any
//! output disabled. Opening the lid enables it again. With no other
//! monitor, the lid is left to logind (which suspends by default; it
//! ignores the lid while docked) and the panel stays as it is.
//! `LIMEN_LID_KEEP_PANEL=1` keeps the panel whatever the lid does. Lid
//! events come from libinput's switch devices (DRM backend); tests inject
//! them ([`Limen::lid_switch`], the debug socket's `switch lid closed|open`
//! under `LIMEN_TEST_HOOKS=1`).

use serde_json::{Value, json};
use smithay::output::Output;

use crate::{Limen, input::InputEvent};

/// The power and lid state of the compositor.
#[derive(Debug, Default)]
pub struct PowerState {
    /// Outputs limen powered off; any input powers them on again.
    off: Vec<Output>,
    /// Every output was powered off: one that joins starts off.
    asleep: bool,
    /// The laptop's lid, as its switch last said (`None`: never heard).
    pub lid_closed: Option<bool>,
    /// `LIMEN_LID_KEEP_PANEL=1`: the lid never disables the panel.
    keep_panel: bool,
    /// Times outputs were powered off and woken (debug state, tests).
    pub offs: u64,
    pub wakes: u64,
}

impl PowerState {
    pub fn new() -> Self {
        Self {
            keep_panel: std::env::var_os("LIMEN_LID_KEEP_PANEL").is_some_and(|v| v == "1"),
            ..Self::default()
        }
    }

    /// Whether limen powered `output` off.
    /// Whether limen powered any output off (input powers it on again).
    pub fn any_off(&self) -> bool {
        !self.off.is_empty()
    }

    pub fn is_off(&self, output: &Output) -> bool {
        self.off.contains(output)
    }

    /// Whether every output was powered off.
    pub fn asleep(&self) -> bool {
        self.asleep
    }
}

/// Whether `event` shows that a person is at the machine: what wakes the
/// monitors. Releases and ends do not (a key released after the monitors
/// were powered off by its press must not wake them again).
pub fn wakes(event: &InputEvent) -> bool {
    use crate::protocol::pointer_ext::{Gesture, Touch};
    match event {
        InputEvent::Key { pressed, .. } | InputEvent::PointerButton { pressed, .. } => *pressed,
        InputEvent::PointerMotion { .. }
        | InputEvent::PointerRelative { .. }
        | InputEvent::PointerAxis { .. } => true,
        InputEvent::Gesture(g) => matches!(
            g,
            Gesture::SwipeBegin { .. } | Gesture::PinchBegin { .. } | Gesture::HoldBegin { .. }
        ),
        InputEvent::Touch(t) => matches!(t, Touch::Down { .. } | Touch::Motion { .. }),
    }
}

/// Whether a connector is a laptop's internal panel.
pub fn is_laptop_panel(connector: &str) -> bool {
    ["eDP-", "LVDS", "DSI-"]
        .iter()
        .any(|p| connector.starts_with(p))
}

/// Whether the lid rule disables the panel `name`: the lid is closed and
/// another monitor (not a panel) is enabled. `others` are the other
/// outputs' names with whether their settings enable them.
pub fn lid_disables(
    lid_closed: bool,
    keep_panel: bool,
    name: &str,
    others: impl IntoIterator<Item = (String, bool)>,
) -> bool {
    lid_closed
        && !keep_panel
        && is_laptop_panel(name)
        && others
            .into_iter()
            .any(|(other, enabled)| enabled && !is_laptop_panel(&other))
}

impl Limen {
    /// Powers `output` off or on; `why` goes to the log. False where it
    /// cannot be done: an output not in the layout, a backend without power
    /// control (nested).
    pub fn set_output_power(&mut self, output: &Output, on: bool, why: &str) -> bool {
        if !self.scene.has_output(output) {
            return false;
        }
        if self.power.is_off(output) != on {
            // Already so.
            return true;
        }
        if !self.backend.set_output_power(output, on) {
            return false;
        }
        tracing::info!(output = output.name(), on, why, "output power");
        if on {
            self.power.off.retain(|o| o != output);
            self.power.wakes += 1;
            if self.power.off.is_empty() {
                self.power.asleep = false;
            }
            self.mark_changed();
        } else {
            self.power.off.push(output.clone());
            self.power.offs += 1;
            if self
                .scene
                .outputs()
                .iter()
                .all(|o| self.power.off.contains(o))
            {
                self.power.asleep = true;
            }
        }
        self.output_power_changed(output, on);
        true
    }

    /// Powers every output of the layout off until the next input.
    pub fn power_off_monitors(&mut self, why: &str) {
        for output in self.scene.outputs().to_vec() {
            self.set_output_power(&output, false, why);
        }
    }

    /// Powers on every output limen powered off.
    pub fn power_on_monitors(&mut self, why: &str) {
        for output in self.power.off.clone() {
            self.set_output_power(&output, true, why);
        }
        self.power.asleep = false;
    }

    /// Before an input event goes anywhere: it wakes the monitors if it
    /// shows someone is there (see the module documentation).
    pub(crate) fn power_wake(&mut self, event: &InputEvent) {
        if !self.power.off.is_empty() && wakes(event) {
            self.power_on_monitors("input");
        }
    }

    /// An output joined the layout: while the monitors are asleep it
    /// starts powered off.
    pub(crate) fn power_output_joined(&mut self, output: &Output) {
        if self.power.asleep {
            self.set_output_power(output, false, "it joined while the monitors are off");
        }
    }

    /// An output left the layout (unplugged, disabled): it is no longer
    /// limen's to wake, and the backend's switch is reset, so that it is on
    /// when it comes back.
    pub(crate) fn power_output_left(&mut self, output: &Output) {
        if self.power.is_off(output) {
            self.power.off.retain(|o| o != output);
            self.backend.set_output_power(output, true);
        }
        self.output_power_gone(output);
    }

    /// Tests and the debug socket: the lid switch of a device named `lid`
    /// closed or opened, as libinput reports one (`input::switches`: the
    /// window manager hears it, and the lid rule follows).
    pub fn lid_switch(&mut self, closed: bool) {
        self.switch_toggled("lid", crate::input::switches::SwitchKind::Lid, closed);
    }

    /// The lid (every lid switch device combined, `input::switches`) closed
    /// or opened: the internal panel follows (see the module documentation).
    pub(crate) fn apply_lid(&mut self, closed: bool) {
        if self.power.lid_closed == Some(closed) {
            return;
        }
        tracing::info!(closed, "lid switch");
        self.power.lid_closed = Some(closed);
        self.outputs_changed();
    }

    /// Whether the lid rule disables `output` now.
    pub(crate) fn lid_disables(&self, output: &Output) -> bool {
        let name = output.name();
        if self.power.lid_closed != Some(true) || !is_laptop_panel(&name) {
            return false;
        }
        let others: Vec<(String, bool)> = self
            .backend
            .outputs()
            .iter()
            .filter(|o| *o != output)
            .map(|o| (o.name(), self.configured_enabled(o)))
            .collect();
        lid_disables(true, self.power.keep_panel, &name, others)
    }

    /// The power state for the debug socket.
    pub fn power_debug_state(&self) -> Value {
        let outputs: serde_json::Map<String, Value> = self
            .scene
            .outputs()
            .iter()
            .map(|o| {
                let on = !self.power.is_off(o);
                (o.name(), json!(if on { "on" } else { "off" }))
            })
            .collect();
        json!({
            "outputs": outputs,
            "asleep": self.power.asleep,
            "lid": self.power.lid_closed.map(|c| if c { "closed" } else { "open" }),
            "keep_panel": self.power.keep_panel,
            "offs": self.power.offs,
            "wakes": self.power.wakes,
            "controls": self.output_power_controls(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::pointer_ext::{Gesture, Touch};

    #[test]
    fn presses_and_motion_wake_releases_do_not() {
        assert!(wakes(&InputEvent::Key {
            code: 30,
            pressed: true
        }));
        assert!(!wakes(&InputEvent::Key {
            code: 30,
            pressed: false
        }));
        assert!(wakes(&InputEvent::PointerButton {
            button: 0x110,
            pressed: true
        }));
        assert!(!wakes(&InputEvent::PointerButton {
            button: 0x110,
            pressed: false
        }));
        assert!(wakes(&InputEvent::PointerMotion { x: 1.0, y: 2.0 }));
        assert!(wakes(&InputEvent::PointerRelative {
            dx: 1.0,
            dy: 0.0,
            dx_unaccel: 1.0,
            dy_unaccel: 0.0
        }));
        assert!(wakes(&InputEvent::Gesture(Gesture::SwipeBegin {
            fingers: 3
        })));
        assert!(!wakes(&InputEvent::Gesture(Gesture::SwipeEnd {
            cancelled: false
        })));
        assert!(wakes(&InputEvent::Touch(Touch::Down {
            slot: 0,
            x: 1.0,
            y: 1.0
        })));
        assert!(!wakes(&InputEvent::Touch(Touch::Up { slot: 0 })));
        assert!(!wakes(&InputEvent::Touch(Touch::Frame)));
    }

    #[test]
    fn the_lid_disables_the_panel_only_with_another_monitor() {
        let ext = |enabled| vec![("HDMI-A-1".to_string(), enabled)];
        assert!(lid_disables(true, false, "eDP-1", ext(true)));
        // Open lid, no other monitor, the other one disabled, or another
        // panel only: the panel stays.
        assert!(!lid_disables(false, false, "eDP-1", ext(true)));
        assert!(!lid_disables(true, false, "eDP-1", vec![]));
        assert!(!lid_disables(true, false, "eDP-1", ext(false)));
        assert!(!lid_disables(
            true,
            false,
            "eDP-1",
            vec![("eDP-2".to_string(), true)]
        ));
        // Never an external monitor; kept on by the switch.
        assert!(!lid_disables(true, false, "DP-1", ext(true)));
        assert!(!lid_disables(true, true, "eDP-1", ext(true)));
        for panel in ["eDP-1", "LVDS-1", "LVDS1", "DSI-1"] {
            assert!(is_laptop_panel(panel), "{panel}");
        }
        for external in ["DP-1", "HDMI-A-1", "DVI-D-1", "HEADLESS-1", "Virtual-1"] {
            assert!(!is_laptop_panel(external), "{external}");
        }
    }
}
