//! The session lock, as the scene sees it.
//!
//! While the session is locked, [`Scene::visible_surfaces`] lists only lock
//! surfaces: for each output, the newest live lock surface made for it (and
//! its subsurfaces), at the output's origin and clipped to the output. No
//! window, shell surface, layer surface or popup is in the list, so no other
//! code path (compose, glass captures, hit testing, screenshots) can show or
//! reach one. An output without a lock surface, or whose lock surface has no
//! buffer yet, shows only the frame's background, which is black while
//! locked. The rule lives here and not in the protocol handler
//! (`protocol::lock`): the handler only adds surfaces and switches the state.
//!
//! [`Scene::visible_surfaces`]: super::Scene::visible_surfaces

use smithay::{
    output::Output, reexports::wayland_server::protocol::wl_surface::WlSurface,
    wayland::session_lock::LockSurface,
};

use crate::render::color::Srgb8;

/// The background while locked: black, so that nothing of the session's
/// colours shows either.
pub const LOCKED_BACKGROUND: Srgb8 = Srgb8::new(0, 0, 0);

/// A lock surface and the output it was made for.
#[derive(Debug, Clone)]
pub struct LockEntry {
    pub surface: LockSurface,
    pub output: Output,
    /// The size last sent in a configure (logical pixels).
    pub configured: Option<(u32, u32)>,
}

/// Whether the session is locked and which lock surfaces it has.
#[derive(Debug, Default)]
pub struct SceneLock {
    locked: bool,
    entries: Vec<LockEntry>,
}

impl SceneLock {
    /// True from the moment a lock is asked for until a valid unlock,
    /// whether or not the lock client is still there.
    pub fn is_locked(&self) -> bool {
        self.locked
    }

    pub fn lock(&mut self) {
        self.locked = true;
    }

    /// Back to the normal scene; the lock surfaces are forgotten.
    pub fn unlock(&mut self) {
        self.locked = false;
        self.entries.clear();
    }

    pub fn add(&mut self, surface: LockSurface, output: Output) {
        self.entries.push(LockEntry {
            surface,
            output,
            configured: None,
        });
    }

    /// Forgets lock surfaces whose client destroyed them or went away.
    /// Returns whether any went.
    pub fn prune(&mut self) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| e.surface.alive());
        self.entries.len() != before
    }

    pub fn entries(&self) -> &[LockEntry] {
        &self.entries
    }

    pub fn entries_mut(&mut self) -> &mut [LockEntry] {
        &mut self.entries
    }

    /// The lock surface shown on `output`: the newest live one made for it.
    pub fn surface_for(&self, output: &Output) -> Option<&LockSurface> {
        self.entries
            .iter()
            .rev()
            .find(|e| &e.output == output && e.surface.alive())
            .map(|e| &e.surface)
    }

    /// The surface that has the keyboard while locked: a lock surface of
    /// one of `outputs` that shows a buffer: the one that has it now
    /// (`current`) while it can keep it, else the one of `preferred` (the
    /// output under the pointer), else the first; none before any shows a
    /// buffer.
    pub fn keyboard_target(
        &self,
        outputs: &[Output],
        preferred: Option<&Output>,
        current: Option<&WlSurface>,
    ) -> Option<WlSurface> {
        if !self.locked {
            return None;
        }
        let drawn = |output: &Output| {
            let surface = self.surface_for(output)?.wl_surface();
            (super::tree::surface_size(surface).w > 0).then(|| surface.clone())
        };
        let candidates: Vec<WlSurface> = outputs.iter().filter_map(drawn).collect();
        if let Some(current) = current.filter(|c| candidates.contains(c)) {
            return Some(current.clone());
        }
        preferred
            .filter(|p| outputs.contains(p))
            .and_then(drawn)
            .or_else(|| candidates.into_iter().next())
    }
}
