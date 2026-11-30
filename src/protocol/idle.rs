//! `ext-idle-notify-v1` and `zwp_idle_inhibit_manager_v1`: telling clients
//! (the lock program's idle mode) when the seat has been idle for a while,
//! unless a visible surface asks that it is not.
//!
//! Every input event from a backend counts as activity
//! ([`Limen::inject`](crate::Limen::inject)). An inhibitor counts while its
//! surface is drawn: one on a window hidden behind the lock or not shown
//! does not keep the screen awake. Whether any counts is looked at after
//! every frame and when inhibitors come and go.

use smithay::{
    delegate_idle_inhibit, delegate_idle_notify,
    reexports::wayland_server::{DisplayHandle, Resource, protocol::wl_surface::WlSurface},
    wayland::{
        idle_inhibit::{IdleInhibitHandler, IdleInhibitManagerState},
        idle_notify::{IdleNotifierHandler, IdleNotifierState},
    },
};

use crate::Limen;

pub struct Idle {
    pub notifier: IdleNotifierState<Limen>,
    _inhibit: IdleInhibitManagerState,
    /// Surfaces with an inhibitor.
    inhibitors: Vec<WlSurface>,
}

impl std::fmt::Debug for Idle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Idle")
            .field("inhibitors", &self.inhibitors.len())
            .finish_non_exhaustive()
    }
}

impl Idle {
    pub fn new(display: &DisplayHandle, loop_handle: calloop::LoopHandle<'static, Limen>) -> Self {
        Self {
            notifier: IdleNotifierState::new(display, loop_handle),
            _inhibit: IdleInhibitManagerState::new::<Limen>(display),
            inhibitors: Vec::new(),
        }
    }
}

impl Limen {
    /// The seat was used.
    pub(crate) fn idle_activity(&mut self) {
        self.idle.notifier.notify_activity(&self.seat);
    }

    /// Whether an inhibitor holds idleness off: some inhibiting surface is
    /// drawn in the current scene.
    pub(crate) fn idle_refresh_inhibit(&mut self) {
        self.idle.inhibitors.retain(|s| s.is_alive());
        let inhibited = !self.idle.inhibitors.is_empty() && {
            let drawn: std::collections::HashSet<_> = self
                .scene
                .visible_surfaces()
                .into_iter()
                .map(|d| d.surface.id())
                .collect();
            self.idle.inhibitors.iter().any(|i| drawn.contains(&i.id()))
        };
        self.idle.notifier.set_is_inhibited(inhibited);
    }

    /// Forgets the inhibitors of surfaces that are gone (their client
    /// went away without destroying them: no `uninhibit` comes).
    pub(crate) fn idle_forget_dead(&mut self) {
        if self.idle.inhibitors.iter().any(|s| !s.is_alive()) {
            self.idle_refresh_inhibit();
        }
    }

    /// Whether idleness is inhibited now (tests).
    pub fn idle_inhibited(&mut self) -> bool {
        self.idle.notifier.is_inhibited()
    }
}

impl IdleNotifierHandler for Limen {
    fn idle_notifier_state(&mut self) -> &mut IdleNotifierState<Self> {
        &mut self.idle.notifier
    }
}

impl IdleInhibitHandler for Limen {
    fn inhibit(&mut self, surface: WlSurface) {
        // A client has a limited number (`protocol::limits`): each one is
        // looked at after every frame.
        if let Some(client) = surface.client() {
            let mine = self
                .idle
                .inhibitors
                .iter()
                .filter(|s| s.client().is_some_and(|c| c.id() == client.id()))
                .count();
            if mine >= super::limits::MAX_IDLE_INHIBITORS {
                let what = format!(
                    "more than {} idle inhibitors",
                    super::limits::MAX_IDLE_INHIBITORS
                );
                super::limits::exceeded(&self.display_handle, &client, &what);
                return;
            }
        }
        self.idle.inhibitors.push(surface);
        self.idle_refresh_inhibit();
    }

    fn uninhibit(&mut self, surface: WlSurface) {
        if let Some(i) = self.idle.inhibitors.iter().position(|s| *s == surface) {
            self.idle.inhibitors.swap_remove(i);
        }
        self.idle_refresh_inhibit();
    }
}

delegate_idle_notify!(Limen);
delegate_idle_inhibit!(Limen);
