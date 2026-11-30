//! Seat state the window manager is told (revision 5 of
//! `limen_window_management_v1`): `keyboard_locks` (Caps Lock, Num Lock)
//! after `keyboard_layout` in the first update and on every change, and
//! `switch_toggled` (lid, tablet mode) once per kind a device has in the
//! first update, then every change in order, none merged.

use std::time::Duration;

use limen::{backend::TestInput, input::switches::SwitchKind};

use crate::harness::Compositor;

const KEY_CAPSLOCK: u32 = 58;
const KEY_NUMLOCK: u32 = 69;
const KEY_A: u32 = 30;
const LID: u32 = 1;
const TABLET_MODE: u32 = 2;
const ON: u32 = 1;
const OFF: u32 = 0;

/// Where `prefix` first and last appears in the window manager's log.
fn positions(c: &mut Compositor, wm: usize, prefix: &str) -> Vec<usize> {
    c.wm(wm)
        .state
        .log
        .iter()
        .enumerate()
        .filter(|(_, l)| l.starts_with(prefix))
        .map(|(i, _)| i)
        .collect()
}

#[test]
fn keyboard_locks_follow_caps_lock_and_num_lock() {
    let mut c = Compositor::start("seat-locks");
    let wm = c.connect_wm();
    c.run_until("the first update", |c| c.wm(wm).state.updates > 0);
    assert_eq!(c.wm(wm).state.keyboard_locks, [0]);
    // After keyboard_layout, before the first update_start.
    let layout = positions(&mut c, wm, "seat KeyboardLayout ")[0];
    let locks = positions(&mut c, wm, "seat KeyboardLocks")[0];
    let first_update = positions(&mut c, wm, "update_start")[0];
    assert!(layout < locks && locks < first_update);

    let updates = c.wm(wm).state.updates;
    c.state.tap(KEY_CAPSLOCK);
    c.run_until("Caps Lock", |c| c.wm(wm).state.keyboard_locks == [0, 1]);
    assert!(
        c.wm(wm).state.updates > updates,
        "a change alone starts an update"
    );
    c.state.tap(KEY_NUMLOCK);
    c.run_until("Num Lock", |c| c.wm(wm).state.keyboard_locks == [0, 1, 3]);
    c.state.tap(KEY_CAPSLOCK);
    c.run_until("Caps Lock off", |c| {
        c.wm(wm).state.keyboard_locks == [0, 1, 3, 2]
    });
    // Other keys change nothing: nothing is sent.
    c.state.tap(KEY_A);
    c.run_for(Duration::from_millis(100));
    assert_eq!(c.wm(wm).state.keyboard_locks, [0, 1, 3, 2]);
    // A new window manager hears the state in its first update.
    c.disconnect_wm(wm);
    let second = c.connect_wm();
    c.run_until("the second's first update", |c| {
        c.wm(second).state.updates > 0
    });
    assert_eq!(c.wm(second).state.keyboard_locks, [2]);
}

#[test]
fn switches_are_told_in_order_and_none_merged() {
    let mut c = Compositor::start("seat-switches");
    let wm = c.connect_wm();
    c.run_until("the first update", |c| c.wm(wm).state.updates > 0);
    assert!(
        c.wm(wm).state.switches.is_empty(),
        "no switch device: no event"
    );

    // A lid device appears: off.
    c.state.switch_device_added("lid0", &[SwitchKind::Lid]);
    c.run_until("the new lid", |c| c.wm(wm).state.switches == [(LID, OFF)]);
    // Closed and opened again between two updates: both, in order, before
    // one update_start.
    c.state.switch_toggled("lid0", SwitchKind::Lid, true);
    c.state.switch_toggled("lid0", SwitchKind::Lid, false);
    c.run_until("both changes", |c| c.wm(wm).state.switches.len() == 3);
    assert_eq!(c.wm(wm).state.switches[1..], [(LID, ON), (LID, OFF)]);
    let told = positions(&mut c, wm, "seat SwitchToggled");
    let updates = positions(&mut c, wm, "update_start");
    let next = |at: usize| updates.iter().find(|u| **u > at).copied();
    assert_eq!(next(told[1]), next(told[2]), "one update for both");
    assert!(updates.iter().all(|u| *u < told[1] || *u > told[2]));

    // Two lid devices: on while any is on.
    c.state.switch_device_added("lid1", &[SwitchKind::Lid]);
    c.state.switch_toggled("lid1", SwitchKind::Lid, true);
    c.state.switch_toggled("lid0", SwitchKind::Lid, true);
    c.state.switch_toggled("lid1", SwitchKind::Lid, false);
    c.run_until("the combined lid", |c| c.wm(wm).state.switches.len() == 4);
    c.state.switch_toggled("lid0", SwitchKind::Lid, false);
    c.run_until("the combined lid open", |c| {
        c.wm(wm).state.switches.len() == 5
    });
    assert_eq!(c.wm(wm).state.switches[3..], [(LID, ON), (LID, OFF)]);

    // Tablet mode, first heard in an event: told with its state.
    c.state
        .switch_toggled("convertible", SwitchKind::TabletMode, true);
    c.run_until("tablet mode", |c| {
        c.wm(wm).state.switches.last() == Some(&(TABLET_MODE, ON))
    });
    // A device going away sends nothing.
    let count = c.wm(wm).state.switches.len();
    c.state.switch_device_removed("convertible");
    c.run_for(Duration::from_millis(100));
    assert_eq!(c.wm(wm).state.switches.len(), count);

    // A new window manager: each kind a device has, after keyboard_locks.
    c.disconnect_wm(wm);
    let second = c.connect_wm();
    c.run_until("the second's first update", |c| {
        c.wm(second).state.updates > 0
    });
    assert_eq!(c.wm(second).state.switches, [(LID, OFF)]);
    let locks = positions(&mut c, second, "seat KeyboardLocks")[0];
    let switch = positions(&mut c, second, "seat SwitchToggled")[0];
    let first_update = positions(&mut c, second, "update_start")[0];
    assert!(locks < switch && switch < first_update);
}
