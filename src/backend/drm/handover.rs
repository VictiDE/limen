//! Handing the screen from one compositor to the next without a blank
//! frame (the login screen's limen to the session's, and back).
//!
//! - **At exit** (`--drm-keep-frame-on-exit`, on by default in kiosk mode):
//!   the framebuffer each primary plane shows is closed with
//!   `DRM_IOCTL_MODE_CLOSEFB` (Linux 6.9) instead of removed: the kernel
//!   then keeps it on the plane, and the CRTC active, past limen's exit,
//!   until the next master commits. Every other framebuffer is removed as
//!   before. Where `CLOSEFB` is missing (an older kernel) the framebuffer
//!   is removed, which turns its plane off: the old behaviour.
//! - **At start**: an output whose CRTC already drives its connector, is
//!   active and shows exactly the mode limen chose (the same timings)
//!   takes the pipe over without a modeset: its first commit sets only
//!   the plane (and turns off what else is on its CRTC), leaving `MODE_ID`,
//!   `ACTIVE` and the connector's `CRTC_ID` as they are, so the monitor
//!   does not resynchronize. If the driver refuses that, a full modeset
//!   follows, as without.

use smithay::reexports::drm::control::{self, ModeFlags};

use super::atomic::{ObjectId, Pipe, PropTable};

/// A mode's timings, for telling whether two modes are the same picture
/// to the monitor (names, types and the rounded refresh rate aside).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timings {
    pub clock: u32,
    pub size: (u16, u16),
    pub hsync: (u16, u16, u16),
    pub vsync: (u16, u16, u16),
    pub hskew: u16,
    pub vscan: u16,
    pub flags: ModeFlags,
}

impl Timings {
    pub fn of(mode: &control::Mode) -> Self {
        Self {
            clock: mode.clock(),
            size: mode.size(),
            hsync: mode.hsync(),
            vsync: mode.vsync(),
            hskew: mode.hskew(),
            vscan: mode.vscan(),
            flags: mode.flags(),
        }
    }
}

/// Whether `pipe` can take its CRTC over as another master left it: the
/// connector is on the CRTC, the CRTC is active and shows `current`, which
/// has the timings of `wanted`.
pub fn adoptable(table: &PropTable, pipe: Pipe, current: Option<Timings>, wanted: Timings) -> bool {
    table.value(pipe.connector, "CRTC_ID") == Some(u64::from(pipe.crtc))
        && table.value(pipe.crtc, "ACTIVE") == Some(1)
        && table.value(pipe.crtc, "MODE_ID").unwrap_or(0) != 0
        && current == Some(wanted)
}

/// What becomes of a framebuffer when limen exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AtExit {
    /// `CLOSEFB`: it stays on its plane until the next master commits.
    Close,
    /// `RMFB`: gone, and so is its plane's picture.
    Remove,
}

/// What to do with each of `framebuffers` at exit: with `keep`, those the
/// primary planes `primaries` show now are closed, the rest removed.
pub fn exit_plan(
    table: &PropTable,
    primaries: &[ObjectId],
    framebuffers: &[u32],
    keep: bool,
) -> Vec<(u32, AtExit)> {
    let shown: Vec<u64> = primaries
        .iter()
        .filter_map(|p| table.value(*p, "FB_ID"))
        .filter(|fb| *fb != 0)
        .collect();
    framebuffers
        .iter()
        .map(|&fb| {
            let at_exit = if keep && shown.contains(&u64::from(fb)) {
                AtExit::Close
            } else {
                AtExit::Remove
            };
            (fb, at_exit)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONN: ObjectId = 100;
    const CRTC: ObjectId = 200;
    const PLANE: ObjectId = 300;
    const PLANE2: ObjectId = 301;

    fn pipe() -> Pipe {
        Pipe {
            connector: CONN,
            crtc: CRTC,
            plane: PLANE,
        }
    }

    fn timings(clock: u32, w: u16) -> Timings {
        Timings {
            clock,
            size: (w, 1080),
            hsync: (2008, 2052, 2200),
            vsync: (1084, 1089, 1125),
            hskew: 0,
            vscan: 0,
            flags: ModeFlags::PHSYNC | ModeFlags::PVSYNC,
        }
    }

    /// The previous master's pipe: connector on the CRTC, active, a mode.
    fn left_by_another(active: u64, on: ObjectId) -> PropTable {
        let mut t = PropTable::default();
        t.insert(CONN, "CRTC_ID", 1, u64::from(on));
        t.insert(CRTC, "ACTIVE", 2, active);
        t.insert(CRTC, "MODE_ID", 3, 77);
        t.insert(PLANE, "FB_ID", 4, 41);
        t.insert(PLANE2, "FB_ID", 5, 0);
        t
    }

    #[test]
    fn a_pipe_in_the_wanted_mode_is_taken_over() {
        let wanted = timings(148_500, 1920);
        let t = left_by_another(1, CRTC);
        assert!(adoptable(&t, pipe(), Some(wanted), wanted));
        // Another mode, another clock (a 59.94 Hz timing), none, inactive,
        // on another CRTC: a modeset.
        assert!(!adoptable(&t, pipe(), Some(timings(148_500, 1680)), wanted));
        assert!(!adoptable(&t, pipe(), Some(timings(148_352, 1920)), wanted));
        assert!(!adoptable(&t, pipe(), None, wanted));
        assert!(!adoptable(
            &left_by_another(0, CRTC),
            pipe(),
            Some(wanted),
            wanted
        ));
        assert!(!adoptable(
            &left_by_another(1, 201),
            pipe(),
            Some(wanted),
            wanted
        ));
        let mut unmoded = left_by_another(1, CRTC);
        unmoded.insert(CRTC, "MODE_ID", 3, 0);
        assert!(!adoptable(&unmoded, pipe(), Some(wanted), wanted));
    }

    #[test]
    fn the_shown_framebuffer_is_kept_and_the_rest_go() {
        let t = left_by_another(1, CRTC);
        assert_eq!(
            exit_plan(&t, &[PLANE, PLANE2], &[40, 41, 42], true),
            [
                (40, AtExit::Remove),
                (41, AtExit::Close),
                (42, AtExit::Remove)
            ]
        );
        assert_eq!(
            exit_plan(&t, &[PLANE, PLANE2], &[40, 41, 42], false),
            [
                (40, AtExit::Remove),
                (41, AtExit::Remove),
                (42, AtExit::Remove)
            ]
        );
    }
}
