//! Connectors coming and going.
//!
//! On a udev change event of the card (and when the session comes back)
//! limen re-reads its connectors and compares them with what it knew. The
//! plan is per connector: an output for each connected connector with
//! modes, so a monitor plugged in gets an output, one unplugged loses it,
//! and one whose modes changed is set up again; every other output is left
//! alone. Which outputs then get a CRTC is `assign.rs`.
//!
//! A connector with the `non-desktop` property (a VR headset) is never an
//! output: its picture is not a desktop's (niri skips them too and leases
//! them to VR runtimes; limen offers no DRM lease yet).

use super::{atomic::ObjectId, edid::Identity, mode::ModeInfo};

/// What limen knows about one connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorState {
    pub id: ObjectId,
    /// `HDMI-A-1`, `DP-2`, ...
    pub name: String,
    pub connected: bool,
    pub modes: Vec<ModeInfo>,
    /// Make, model and serial number from the EDID, if it could be read.
    pub identity: Option<Identity>,
    /// Its `non-desktop` property is set: a VR headset, not a monitor.
    pub non_desktop: bool,
}

impl ConnectorState {
    /// Connected and with modes (a connector whose EDID could not be read
    /// may say connected and list nothing), and not a VR headset.
    pub fn usable(&self) -> bool {
        self.connected && !self.modes.is_empty() && !self.non_desktop
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Connected(ObjectId),
    Disconnected(ObjectId),
    /// Still connected, other modes (another monitor on the same port, or
    /// the monitor's EDID changed).
    ModesChanged(ObjectId),
}

/// The differences between two readings. Connectors that appear in `new`
/// only (DP MST) count as connected if they are.
pub fn diff(old: &[ConnectorState], new: &[ConnectorState]) -> Vec<Change> {
    let mut changes = Vec::new();
    for n in new {
        match old.iter().find(|o| o.id == n.id) {
            Some(o) if o.connected && !n.connected => changes.push(Change::Disconnected(n.id)),
            Some(o) if !o.connected && n.connected => changes.push(Change::Connected(n.id)),
            Some(o) if o.connected && n.connected && o.modes != n.modes => {
                changes.push(Change::ModesChanged(n.id))
            }
            None if n.connected => changes.push(Change::Connected(n.id)),
            _ => {}
        }
    }
    for o in old {
        if o.connected && !new.iter().any(|n| n.id == o.id) {
            changes.push(Change::Disconnected(o.id));
        }
    }
    changes
}

/// The connectors limen makes outputs for, in the device's order: every
/// usable one, or with `only` (`--drm-connector`) just that one.
pub fn wanted<'a>(
    connectors: &'a [ConnectorState],
    only: Option<&'a str>,
) -> impl Iterator<Item = &'a ConnectorState> + 'a {
    connectors
        .iter()
        .filter(move |c| c.usable() && only.is_none_or(|name| c.name == name))
}

/// What happens to one connector after a reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// A monitor appeared: a new output (it gets a CRTC if one is free).
    Add(ObjectId),
    /// Its monitor went away (or lost its modes): the pipe is turned off,
    /// the output goes.
    Remove(ObjectId),
    /// Another monitor on the same port (another EDID identity): the old
    /// output goes and a new one comes, so the new monitor's settings
    /// apply.
    Replace(ObjectId),
    /// The same monitor with other modes: the output stays and is set up
    /// again (mode chosen again, buffers if the size changed, a modeset).
    Remodeset(ObjectId),
}

/// The plan for a new reading: `known` are the connectors limen has an
/// output for (driven, waiting for a CRTC, or disabled), `old` the reading
/// before, `new` this one. Connectors not named in the plan stay as they
/// are. Removals come first, so that the CRTCs they free are there for the
/// additions.
pub fn plan(
    known: &[ObjectId],
    old: &[ConnectorState],
    new: &[ConnectorState],
    only: Option<&str>,
) -> Vec<Action> {
    let mut removes = Vec::new();
    let mut others = Vec::new();
    for &id in known {
        let now = new.iter().find(|c| c.id == id);
        let Some(now) = now.filter(|c| c.usable()) else {
            removes.push(Action::Remove(id));
            continue;
        };
        let before = old.iter().find(|c| c.id == id);
        if let Some(before) = before {
            // A missing identity (an EDID read that failed once) is not
            // another monitor.
            if let (Some(a), Some(b)) = (&before.identity, &now.identity)
                && a != b
            {
                removes.push(Action::Replace(id));
                continue;
            }
            if before.modes != now.modes {
                others.push(Action::Remodeset(id));
            }
        }
    }
    for c in wanted(new, only) {
        if !known.contains(&c.id) {
            others.push(Action::Add(c.id));
        }
    }
    removes.extend(others);
    removes
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn(id: ObjectId, name: &str, connected: bool, w: u16) -> ConnectorState {
        ConnectorState {
            id,
            name: name.to_string(),
            connected,
            modes: if connected {
                vec![ModeInfo {
                    size: (w, 1080),
                    refresh_mhz: 60_000,
                    preferred: true,
                    interlaced: false,
                }]
            } else {
                vec![]
            },
            identity: connected.then(|| Identity {
                make: Some("DEL".into()),
                model: Some(format!("{name} monitor")),
                serial: None,
            }),
            non_desktop: false,
        }
    }

    /// A VR headset on DP-2 is no output, at start or plugged in later, and
    /// not even when named by `--drm-connector`; a monitor next to it is.
    #[test]
    fn a_vr_headset_is_not_an_output() {
        let mut headset = conn(3, "DP-2", true, 2880);
        headset.non_desktop = true;
        let list = [conn(2, "HDMI-A-1", true, 1920), headset.clone()];
        let ids = |only| wanted(&list, only).map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(None), vec![2]);
        assert_eq!(ids(Some("DP-2")), Vec::<ObjectId>::new());
        assert_eq!(plan(&[], &[], &list, None), vec![Action::Add(2)]);
        let before = [conn(2, "HDMI-A-1", true, 1920), conn(3, "DP-2", false, 0)];
        assert_eq!(plan(&[2], &before, &list, None), vec![]);
        // Known as an output before (a property that came late): it goes.
        assert_eq!(plan(&[2, 3], &list, &list, None), vec![Action::Remove(3)]);
    }

    #[test]
    fn diffs_readings() {
        let old = [conn(1, "HDMI-A-1", true, 1920), conn(2, "DP-1", false, 0)];
        let new = [conn(1, "HDMI-A-1", false, 0), conn(2, "DP-1", true, 2560)];
        assert_eq!(
            diff(&old, &new),
            vec![Change::Disconnected(1), Change::Connected(2)]
        );
        let new = [conn(1, "HDMI-A-1", true, 2560), conn(2, "DP-1", false, 0)];
        assert_eq!(diff(&old, &new), vec![Change::ModesChanged(1)]);
        assert_eq!(diff(&old, &old), vec![]);
        // An MST connector appears and the old one vanishes.
        let new = [conn(3, "DP-2", true, 1920)];
        assert_eq!(
            diff(&old, &new),
            vec![Change::Connected(3), Change::Disconnected(1)]
        );
    }

    #[test]
    fn wants_every_usable_connector_or_the_named_one() {
        let list = [
            conn(1, "DP-1", false, 0),
            conn(2, "HDMI-A-1", true, 1920),
            conn(3, "DP-2", true, 2560),
        ];
        let ids = |only| wanted(&list, only).map(|c| c.id).collect::<Vec<_>>();
        assert_eq!(ids(None), vec![2, 3]);
        assert_eq!(ids(Some("DP-2")), vec![3]);
        // Named but not connected: nothing (it is driven once it is).
        assert_eq!(ids(Some("DP-1")), Vec::<ObjectId>::new());
        // Connected but no modes (a broken EDID read): not usable.
        let mut broken = conn(4, "DP-3", true, 1920);
        broken.modes.clear();
        assert!(!broken.usable());
        assert_eq!(wanted(&[broken], None).count(), 0);
    }

    #[test]
    fn plans_per_connector() {
        let both = [conn(1, "HDMI-A-1", true, 1920), conn(2, "DP-1", true, 2560)];
        let only_dp = [conn(1, "HDMI-A-1", false, 0), conn(2, "DP-1", true, 2560)];
        let none = [conn(1, "HDMI-A-1", false, 0), conn(2, "DP-1", false, 0)];

        // Start: an output for every connected monitor.
        assert_eq!(
            plan(&[], &[], &both, None),
            vec![Action::Add(1), Action::Add(2)]
        );
        // Unplug one of two: only it goes; the other is not touched.
        assert_eq!(
            plan(&[1, 2], &both, &only_dp, None),
            vec![Action::Remove(1)]
        );
        // Unplug the last one, plug it back.
        assert_eq!(plan(&[2], &only_dp, &none, None), vec![Action::Remove(2)]);
        assert_eq!(plan(&[], &none, &only_dp, None), vec![Action::Add(2)]);
        // Another monitor appears: added, the driven one stays.
        assert_eq!(plan(&[2], &only_dp, &both, None), vec![Action::Add(1)]);
        // ...unless only another connector is to be driven.
        assert_eq!(plan(&[2], &only_dp, &both, Some("DP-1")), vec![]);
        assert_eq!(
            plan(&[], &only_dp, &both, Some("HDMI-A-1")),
            vec![Action::Add(1)]
        );
        // Nothing changed.
        assert_eq!(plan(&[1, 2], &both, &both, None), vec![]);
        // Nothing at all.
        assert_eq!(plan(&[], &none, &none, None), vec![]);
    }

    #[test]
    fn new_modes_and_other_monitors() {
        let both = [conn(1, "HDMI-A-1", true, 1920), conn(2, "DP-1", true, 2560)];
        // The same monitor with other modes: set up again.
        let mut remoded = both.clone();
        remoded[0].modes[0].size = (3840, 2160);
        assert_eq!(
            plan(&[1, 2], &both, &remoded, None),
            vec![Action::Remodeset(1)]
        );
        // Another monitor on the same port (other EDID): a new output.
        let mut swapped = remoded.clone();
        swapped[0].identity.as_mut().unwrap().serial = Some("2".into());
        assert_eq!(
            plan(&[1, 2], &both, &swapped, None),
            vec![Action::Replace(1)]
        );
        // An EDID that could not be read this time is not another monitor.
        let mut unread = both.clone();
        unread[1].identity = None;
        assert_eq!(plan(&[1, 2], &both, &unread, None), vec![]);
        // Connected but its modes are gone: removed. The connector
        // vanishing (DP MST) too. Removals come before additions.
        let mut gone = both.clone();
        gone[1].modes.clear();
        assert_eq!(plan(&[1, 2], &both, &gone, None), vec![Action::Remove(2)]);
        let mst = [conn(3, "DP-1-1", true, 1920), both[1].clone()];
        assert_eq!(
            plan(&[1, 2], &both, &mst, None),
            vec![Action::Remove(1), Action::Add(3)]
        );
    }
}
