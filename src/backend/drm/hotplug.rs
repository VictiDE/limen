//! Connectors coming and going.
//!
//! On a udev change event of the card limen re-reads its connectors and
//! compares them with what it knew. limen drives one output for now; the
//! comparison says whether that output keeps its connector, loses it, or
//! moves to another connected one.

use super::{atomic::ObjectId, mode::ModeInfo};

/// What limen knows about one connector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectorState {
    pub id: ObjectId,
    /// `HDMI-A-1`, `DP-2`, ...
    pub name: String,
    pub connected: bool,
    pub modes: Vec<ModeInfo>,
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

/// The connector to drive: the requested one (by name) if it is connected,
/// else the first connected one.
pub fn pick_connector(connectors: &[ConnectorState], requested: Option<&str>) -> Option<ObjectId> {
    let usable = |c: &&ConnectorState| c.connected && !c.modes.is_empty();
    if let Some(name) = requested {
        if let Some(c) = connectors.iter().filter(usable).find(|c| c.name == name) {
            return Some(c.id);
        }
        tracing::warn!("connector {name} is not connected; taking the first connected one");
    }
    connectors.iter().find(usable).map(|c| c.id)
}

/// What the output does after a reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputPlan {
    /// Nothing changed for it.
    Keep,
    /// Same connector, but it needs a modeset (its modes changed).
    Remodeset,
    /// Drive this connector (first one, or the old one went away and this
    /// one is connected).
    Move(ObjectId),
    /// No connector is connected: the output shows nothing until one is.
    Disable,
}

pub fn plan(
    current: Option<ObjectId>,
    new: &[ConnectorState],
    changes: &[Change],
    requested: Option<&str>,
) -> OutputPlan {
    let still_there = current.is_some_and(|id| new.iter().any(|c| c.id == id && c.connected));
    match current {
        Some(id) if still_there => {
            // The requested connector came back while another is driven.
            if let Some(name) = requested
                && let Some(wanted) = new.iter().find(|c| c.name == name && c.connected)
                && wanted.id != id
                && changes.contains(&Change::Connected(wanted.id))
            {
                return OutputPlan::Move(wanted.id);
            }
            if changes.contains(&Change::ModesChanged(id)) {
                OutputPlan::Remodeset
            } else {
                OutputPlan::Keep
            }
        }
        _ => match pick_connector(new, requested) {
            Some(id) => OutputPlan::Move(id),
            None if current.is_some() => OutputPlan::Disable,
            None => OutputPlan::Keep,
        },
    }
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
        }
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
    fn picks_connectors() {
        let list = [
            conn(1, "DP-1", false, 0),
            conn(2, "HDMI-A-1", true, 1920),
            conn(3, "DP-2", true, 2560),
        ];
        assert_eq!(pick_connector(&list, None), Some(2));
        assert_eq!(pick_connector(&list, Some("DP-2")), Some(3));
        assert_eq!(pick_connector(&list, Some("DP-1")), Some(2));
        // Connected but no modes (a broken EDID read): not usable.
        let mut broken = conn(4, "DP-3", true, 1920);
        broken.modes.clear();
        assert_eq!(pick_connector(&[broken], None), None);
    }

    #[test]
    fn plans_the_output() {
        let both = [conn(1, "HDMI-A-1", true, 1920), conn(2, "DP-1", true, 2560)];
        let only_dp = [conn(1, "HDMI-A-1", false, 0), conn(2, "DP-1", true, 2560)];
        let none = [conn(1, "HDMI-A-1", false, 0), conn(2, "DP-1", false, 0)];

        // Unplug the driven monitor while another is connected: move.
        let changes = diff(&both, &only_dp);
        assert_eq!(plan(Some(1), &only_dp, &changes, None), OutputPlan::Move(2));
        // Unplug the last one: disable; plug it back: move to it.
        let changes = diff(&only_dp, &none);
        assert_eq!(plan(Some(2), &none, &changes, None), OutputPlan::Disable);
        let changes = diff(&none, &only_dp);
        assert_eq!(plan(None, &only_dp, &changes, None), OutputPlan::Move(2));
        // Another monitor appears: keep the driven one.
        let changes = diff(&only_dp, &both);
        assert_eq!(plan(Some(2), &both, &changes, None), OutputPlan::Keep);
        // ...unless it is the requested one.
        assert_eq!(
            plan(Some(2), &both, &changes, Some("HDMI-A-1")),
            OutputPlan::Move(1)
        );
        // A different monitor on the same port.
        let swapped = [conn(1, "HDMI-A-1", true, 3840), conn(2, "DP-1", true, 2560)];
        let changes = diff(&both, &swapped);
        assert_eq!(
            plan(Some(1), &swapped, &changes, None),
            OutputPlan::Remodeset
        );
        // Nothing at all, nothing driven.
        assert_eq!(plan(None, &none, &[], None), OutputPlan::Keep);
    }
}
