//! Lid and tablet-mode switches (libinput's switch devices), for the
//! compositor's own lid rule (`crate::output::power`) and for the window
//! manager (`limen_seat_v1.switch_toggled`, revision 5).
//!
//! A kind of switch is known once a device that has it was added (or, for
//! tests and devices that say nothing when added, once one reports it). It
//! is off until a device reports it on; with several devices of one kind it
//! is on while any of them is on. Every change of that combined state is
//! queued for the window manager in order, none merged
//! (`protocol::wm`); a device going away changes nothing that is reported.

use crate::Limen;

/// `limen_seat_v1.switch_kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SwitchKind {
    Lid,
    TabletMode,
}

impl SwitchKind {
    pub const ALL: [SwitchKind; 2] = [SwitchKind::Lid, SwitchKind::TabletMode];

    /// The protocol's value.
    pub fn wire(self) -> u32 {
        match self {
            Self::Lid => 1,
            Self::TabletMode => 2,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Lid => "lid",
            Self::TabletMode => "tablet-mode",
        }
    }
}

/// One switch device: the kinds it has and those it reports on.
#[derive(Debug)]
struct Device {
    name: String,
    kinds: Vec<SwitchKind>,
    on: Vec<SwitchKind>,
}

/// The seat's switches.
#[derive(Debug, Default)]
pub struct Switches {
    devices: Vec<Device>,
}

impl Switches {
    /// The combined state of each kind some device has (or had): on while
    /// any device of that kind is on.
    pub fn states(&self) -> Vec<(SwitchKind, bool)> {
        SwitchKind::ALL
            .into_iter()
            .filter(|kind| self.devices.iter().any(|d| d.kinds.contains(kind)))
            .map(|kind| (kind, self.is_on(kind)))
            .collect()
    }

    fn is_on(&self, kind: SwitchKind) -> bool {
        self.devices.iter().any(|d| d.on.contains(&kind))
    }

    fn known(&self, kind: SwitchKind) -> bool {
        self.devices.iter().any(|d| d.kinds.contains(&kind))
    }

    fn device(&mut self, name: &str) -> &mut Device {
        if let Some(i) = self.devices.iter().position(|d| d.name == name) {
            return &mut self.devices[i];
        }
        self.devices.push(Device {
            name: name.to_string(),
            kinds: Vec::new(),
            on: Vec::new(),
        });
        self.devices.last_mut().unwrap()
    }

    /// A device with `kinds` of switches was added. Returns the kinds the
    /// seat had no device of before (each a change: off).
    pub fn device_added(&mut self, name: &str, kinds: &[SwitchKind]) -> Vec<SwitchKind> {
        let new: Vec<SwitchKind> = kinds.iter().copied().filter(|k| !self.known(*k)).collect();
        let device = self.device(name);
        for kind in kinds {
            if !device.kinds.contains(kind) {
                device.kinds.push(*kind);
            }
        }
        new
    }

    /// The device went away: it is forgotten; nothing is reported.
    pub fn device_removed(&mut self, name: &str) {
        self.devices.retain(|d| d.name != name);
    }

    /// A device's switch of `kind` turned on or off. Returns the combined
    /// state's change: `Some(state)` when the kind is new or its combined
    /// state changed.
    pub fn toggled(&mut self, name: &str, kind: SwitchKind, on: bool) -> Option<bool> {
        let known = self.known(kind);
        let before = self.is_on(kind);
        let device = self.device(name);
        if !device.kinds.contains(&kind) {
            device.kinds.push(kind);
        }
        device.on.retain(|k| *k != kind);
        if on {
            device.on.push(kind);
        }
        let after = self.is_on(kind);
        (!known || before != after).then_some(after)
    }
}

impl Limen {
    /// A switch device was added (DRM: libinput's device with the switch
    /// capability; tests): kinds the seat had none of are told to the
    /// window manager, off.
    pub fn switch_device_added(&mut self, name: &str, kinds: &[SwitchKind]) {
        for kind in self.input.switches.device_added(name, kinds) {
            tracing::debug!(device = name, kind = kind.name(), "a switch device");
            self.wm_switch_changed(kind, false);
        }
    }

    pub fn switch_device_removed(&mut self, name: &str) {
        self.input.switches.device_removed(name);
    }

    /// A device's switch toggled (libinput's switch event; tests). The
    /// window manager hears each change of the combined state; the lid's
    /// goes to the lid rule too (`output::power`).
    pub fn switch_toggled(&mut self, device: &str, kind: SwitchKind, on: bool) {
        let Some(state) = self.input.switches.toggled(device, kind, on) else {
            return;
        };
        tracing::info!(kind = kind.name(), on = state, "switch");
        self.wm_switch_changed(kind, state);
        if kind == SwitchKind::Lid {
            self.apply_lid(state);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_combine_over_devices_and_report_every_change() {
        let mut s = Switches::default();
        assert!(s.states().is_empty(), "a desktop has no switch");
        assert_eq!(
            s.device_added("lid0", &[SwitchKind::Lid]),
            [SwitchKind::Lid]
        );
        assert_eq!(s.states(), [(SwitchKind::Lid, false)]);
        // A second lid device: nothing new.
        assert!(s.device_added("lid1", &[SwitchKind::Lid]).is_empty());
        assert_eq!(s.toggled("lid0", SwitchKind::Lid, true), Some(true));
        // On while any is on.
        assert_eq!(s.toggled("lid1", SwitchKind::Lid, true), None);
        assert_eq!(s.toggled("lid0", SwitchKind::Lid, false), None);
        assert_eq!(s.toggled("lid1", SwitchKind::Lid, false), Some(false));
        // A kind first heard of in an event is new: reported.
        assert_eq!(
            s.toggled("convertible", SwitchKind::TabletMode, false),
            Some(false)
        );
        assert_eq!(
            s.states(),
            [(SwitchKind::Lid, false), (SwitchKind::TabletMode, false)]
        );
        // Gone: forgotten, nothing reported.
        s.toggled("convertible", SwitchKind::TabletMode, true);
        s.device_removed("convertible");
        assert_eq!(s.states(), [(SwitchKind::Lid, false)]);
    }
}
