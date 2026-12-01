//! Which proposal of the window manager a committed size answers: the serial
//! of `limen_window_v1.dimensions` (the sixth revision).
//!
//! The window manager gives each `propose_size` a serial of its own. limen
//! keeps, per toplevel (in its surface's data, so the places that send
//! configures need nothing but the toplevel):
//!
//! - the newest proposal's serial (`newest`, 0 before this window manager
//!   proposed anything);
//! - for each configure sent and not yet answered by a commit, the newest
//!   proposal at the moment it went out (`sent`): the size it carries is that
//!   proposal's;
//! - the configure serial the window had acknowledged at its previous commit
//!   of a buffer (`acked_seen`).
//!
//! On a commit with a new buffer, the configure acknowledged since that
//! previous commit (smithay's `configure_serial`, the newest acked) gives the
//! serial; none acked since then, or a configure sent before this window
//! manager's first proposal, gives 0. A proposal that sends no configure
//! (the window's pending state did not change: it was told that size
//! already) stands for the last configure sent, if the window has not
//! acknowledged that one yet.
//!
//! Every toplevel configure limen sends goes through [`send_configure`] or
//! [`send_pending_configure`], so the records are complete.

use std::sync::Mutex;

use smithay::{
    reexports::wayland_server::protocol::wl_surface::WlSurface,
    utils::Serial,
    wayland::{
        compositor::with_states,
        shell::xdg::{ToplevelSurface, XdgToplevelSurfaceData},
    },
};

/// At most this many configures are remembered per window (smithay limits
/// the unacked ones too, `limits::MAX_PENDING_CONFIGURES`).
const MAX_SENT: usize = 64;

#[derive(Debug, Default)]
struct Proposals {
    /// The newest proposal's serial, 0 for none of this window manager.
    newest: u32,
    /// `newest` was made and no configure carried it yet.
    unsent: bool,
    /// Configures sent and not yet answered: their serial and the proposal
    /// they carry, oldest first.
    sent: Vec<(Serial, u32)>,
    /// What the window had acknowledged at its previous commit of a buffer.
    acked_seen: Option<Serial>,
}

fn with_log<T>(surface: &WlSurface, f: impl FnOnce(&mut Proposals) -> T) -> T {
    with_states(surface, |states| {
        states
            .data_map
            .insert_if_missing_threadsafe(|| Mutex::new(Proposals::default()));
        let mut log = states
            .data_map
            .get::<Mutex<Proposals>>()
            .unwrap()
            .lock()
            .unwrap();
        f(&mut log)
    })
}

/// The serial of the newest configure the window acknowledged.
fn acked(surface: &WlSurface) -> Option<Serial> {
    with_states(surface, |states| {
        states
            .data_map
            .get::<XdgToplevelSurfaceData>()
            .and_then(|d| d.lock().unwrap().configure_serial)
    })
}

fn note_sent(surface: &WlSurface, serial: Serial) {
    with_log(surface, |log| {
        log.sent.push((serial, log.newest));
        log.unsent = false;
        if log.sent.len() > MAX_SENT {
            log.sent.remove(0);
        }
    });
}

/// `ToplevelSurface::send_configure`, recorded.
pub(crate) fn send_configure(toplevel: &ToplevelSurface) -> Serial {
    let serial = toplevel.send_configure();
    note_sent(toplevel.wl_surface(), serial);
    serial
}

/// `ToplevelSurface::send_pending_configure`, recorded. When nothing is
/// sent and a proposal is waiting for a configure, the proposal stands for
/// the last configure sent if that is not acknowledged yet (it carries the
/// same size).
pub(crate) fn send_pending_configure(toplevel: &ToplevelSurface) -> Option<Serial> {
    let surface = toplevel.wl_surface();
    match toplevel.send_pending_configure() {
        Some(serial) => {
            note_sent(surface, serial);
            Some(serial)
        }
        None => {
            let acked = acked(surface);
            with_log(surface, |log| {
                if !log.unsent {
                    return;
                }
                log.unsent = false;
                let newest = log.newest;
                if let Some(last) = log.sent.last_mut()
                    && acked.is_none_or(|a| last.0 > a)
                {
                    last.1 = newest;
                }
            });
            None
        }
    }
}

/// The window manager proposed a size with `serial`; the next configure
/// carries it.
pub(crate) fn proposed(surface: &WlSurface, serial: u32) {
    with_log(surface, |log| {
        log.newest = serial;
        log.unsent = true;
    });
}

/// A new window manager: proposals of the earlier one count as none.
pub(crate) fn forget(surface: &WlSurface) {
    with_log(surface, |log| {
        log.newest = 0;
        log.unsent = false;
        for entry in &mut log.sent {
            entry.1 = 0;
        }
    });
}

/// A commit with a new buffer is about to apply: the serial of the proposal
/// it answers (0 for none). Called once per such commit.
pub(crate) fn answered(surface: &WlSurface) -> u32 {
    let acked = acked(surface);
    with_log(surface, |log| {
        let Some(acked) = acked.filter(|a| Some(*a) != log.acked_seen) else {
            return 0;
        };
        log.acked_seen = Some(acked);
        // The acknowledged configure (smithay drops the older ones as acked
        // too), else the newest sent before it.
        let serial = log
            .sent
            .iter()
            .rev()
            .find(|(s, _)| *s <= acked)
            .map_or(0, |(_, p)| *p);
        log.sent.retain(|(s, _)| *s > acked);
        serial
    })
}
