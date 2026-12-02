//! Frame callbacks (`wl_surface.frame`) that nothing else answers.
//!
//! A `wl_callback` has no destructor request: the compositor destroys it
//! by sending `done`. smithay answers the callbacks of the surfaces limen
//! draws (each output's frames, `Limen::render_output`) and drops the
//! others: those of a surface that is destroyed (pending, held behind a
//! blocker, committed and not yet answered) are never sent `done`, so the
//! object stayed in the client's object map and in limen for the life of
//! the connection (a layer surface of an unplugged monitor, a window
//! destroyed between its commit and the next frame), counting towards the
//! client's object limit (`limits::MAX_OBJECTS`). weston and wlroots
//! destroy a destroyed surface's callbacks.
//!
//! Here:
//!
//! - **Every callback is known.** limen makes the `wl_callback` itself (as
//!   smithay would: into the surface's pending state) and keeps it in the
//!   surface's data map ([`Outstanding`]) until it is destroyed.
//! - **A surface that goes answers all of them** (a destruction hook,
//!   [`surface_destroyed`]): pending ones, those of commits held behind a
//!   blocker (smithay keeps those in its private cache), committed ones.
//!   `done` carries the current time; the object is gone with it.
//! - **A committed callback nothing answers is answered after about a
//!   second** ([`Limen::frame_callbacks_sweep`]): a surface that is hidden
//!   (a window not placed or hidden, covered by opaque surfaces, behind the
//!   lock), on no output (its output unplugged, every output gone), with
//!   no role or no longer shown (a cursor surface replaced, an orphaned
//!   subsurface) keeps getting callbacks at most about once a second, and
//!   nothing piles up however long it keeps committing. The frames answer
//!   only what they show; this is the clock of everything else.
//!
//! A callback asked for and never committed stays pending (the protocol's
//! "takes effect on the next commit"; at most
//! `limits::MAX_PENDING_FRAME_CALLBACKS` per surface) until the surface
//! goes.

use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, New, Resource, Weak,
        backend::{ClientId, ObjectId},
        protocol::{
            wl_callback::{self, WlCallback},
            wl_surface::WlSurface,
        },
    },
    wayland::compositor::{SurfaceAttributes, with_states},
};

use crate::Limen;

/// How long a committed callback waits before the sweep answers it.
pub const OVERDUE: Duration = Duration::from_secs(1);
/// How often the sweep looks, while any surface has committed callbacks.
pub const SWEEP_EVERY: Duration = Duration::from_millis(250);

/// The surfaces whose committed callbacks the sweep looks at.
#[derive(Debug, Default)]
pub struct FrameCallbacks {
    watched: HashMap<ObjectId, Weak<WlSurface>>,
    timer: Option<RegistrationToken>,
    /// Callbacks answered by the sweep and by destroyed surfaces (tests).
    pub swept: u64,
    pub of_destroyed: u64,
}

impl FrameCallbacks {
    /// Surfaces the sweep looks at (tests).
    pub fn watched(&self) -> usize {
        self.watched.len()
    }

    /// Whether the sweep's timer is armed.
    pub fn sweeping(&self) -> bool {
        self.timer.is_some()
    }
}

/// A surface's callbacks not destroyed yet, with when the sweep first saw
/// each committed.
#[derive(Debug, Default)]
struct Outstanding(Mutex<HashMap<ObjectId, (WlCallback, Option<Instant>)>>);

/// The user data of a frame callback: its surface.
#[derive(Debug)]
pub struct FrameCallbackData {
    surface: Weak<WlSurface>,
}

/// `wl_surface.frame`: the callback into the surface's pending state, as
/// smithay makes it, and known to limen until it is destroyed.
pub fn frame_requested(
    surface: &WlSurface,
    callback: New<WlCallback>,
    data_init: &mut DataInit<'_, Limen>,
) {
    let callback = data_init.init(
        callback,
        FrameCallbackData {
            surface: surface.downgrade(),
        },
    );
    with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceAttributes>()
            .pending()
            .frame_callbacks
            .push(callback.clone());
        states
            .data_map
            .insert_if_missing_threadsafe(Outstanding::default);
        states
            .data_map
            .get::<Outstanding>()
            .expect("just inserted")
            .0
            .lock()
            .unwrap()
            .insert(callback.id(), (callback, None));
    });
}

/// `time` as a callback's `done` value (milliseconds, wrapping).
fn millis(time: smithay::utils::Time<smithay::utils::Monotonic>) -> u32 {
    Duration::from(time).as_millis() as u32
}

/// A destruction hook: every callback the surface still holds gets `done`.
pub fn surface_destroyed(state: &mut Limen, surface: &WlSurface) {
    let callbacks: Vec<WlCallback> = with_states(surface, |states| {
        states
            .data_map
            .get::<Outstanding>()
            .map(|o| o.0.lock().unwrap().drain().map(|(_, (cb, _))| cb).collect())
            .unwrap_or_default()
    });
    if callbacks.is_empty() {
        return;
    }
    let time = millis(state.clock.now());
    for callback in callbacks {
        if callback.is_alive() {
            state.frame_callbacks.of_destroyed += 1;
            callback.done(time);
        }
    }
    state.frame_callbacks.watched.remove(&surface.id());
}

impl Limen {
    /// After `surface` committed: if it now has committed callbacks, the
    /// sweep looks at it.
    pub(crate) fn frame_callbacks_committed(&mut self, surface: &WlSurface) {
        let committed = with_states(surface, |states| {
            !states
                .cached_state
                .get::<SurfaceAttributes>()
                .current()
                .frame_callbacks
                .is_empty()
        });
        // Who commits, and asks for frames (`crate::wakes`).
        if let Some(client) = surface.client()
            && let Some(data) = client.get_data::<crate::state::ClientState>()
        {
            let role = match smithay::wayland::compositor::get_role(surface) {
                Some("subsurface") if smithay::wayland::compositor::is_sync_subsurface(surface) => {
                    "subsurface (sync)"
                }
                Some(role) => role,
                None => "none",
            };
            data.activity.committed(committed, role);
        }
        if !committed {
            return;
        }
        self.frame_callbacks
            .watched
            .entry(surface.id())
            .or_insert_with(|| surface.downgrade());
        if self.frame_callbacks.timer.is_some() {
            return;
        }
        let timer = Timer::from_duration(SWEEP_EVERY);
        let inserted = self.loop_handle.insert_source(timer, |_, _, state| {
            crate::wakes::woke("frame-sweep");
            if state.frame_callbacks_sweep() {
                TimeoutAction::ToDuration(SWEEP_EVERY)
            } else {
                state.frame_callbacks.timer = None;
                TimeoutAction::Drop
            }
        });
        match inserted {
            Ok(token) => self.frame_callbacks.timer = Some(token),
            Err(err) => tracing::error!("cannot insert the frame callback timer: {err}"),
        }
    }

    /// Answers every committed callback that has waited [`OVERDUE`] or
    /// longer; forgets surfaces that are gone or have none left. Returns
    /// whether any surface is still watched.
    pub fn frame_callbacks_sweep(&mut self) -> bool {
        let now = Instant::now();
        let time = millis(self.clock.now());
        let mut answered = 0u64;
        self.frame_callbacks.watched.retain(|_, weak| {
            let Ok(surface) = weak.upgrade() else {
                return false;
            };
            let fire: Vec<WlCallback> = with_states(&surface, |states| {
                let mut attributes = states.cached_state.get::<SurfaceAttributes>();
                let current = &mut attributes.current().frame_callbacks;
                let Some(outstanding) = states.data_map.get::<Outstanding>() else {
                    // Callbacks limen did not make: none of a client.
                    current.clear();
                    return Vec::new();
                };
                let mut outstanding = outstanding.0.lock().unwrap();
                let mut fire = Vec::new();
                current.retain(|callback| match outstanding.get_mut(&callback.id()) {
                    Some((_, seen @ None)) => {
                        *seen = Some(now);
                        true
                    }
                    Some((_, Some(seen))) if now.duration_since(*seen) >= OVERDUE => {
                        fire.push(callback.clone());
                        false
                    }
                    Some(_) => true,
                    // Not known (made before limen knew them): answered
                    // now, if still there.
                    None => {
                        if callback.is_alive() {
                            fire.push(callback.clone());
                        }
                        false
                    }
                });
                for callback in &fire {
                    outstanding.remove(&callback.id());
                }
                fire
            });
            for callback in &fire {
                callback.done(time);
            }
            answered += fire.len() as u64;
            with_states(&surface, |states| {
                !states
                    .cached_state
                    .get::<SurfaceAttributes>()
                    .current()
                    .frame_callbacks
                    .is_empty()
            })
        });
        self.frame_callbacks.swept += answered;
        !self.frame_callbacks.watched.is_empty()
    }
}

impl Dispatch<WlCallback, FrameCallbackData> for Limen {
    fn request(
        _state: &mut Self,
        _client: &Client,
        _resource: &WlCallback,
        _request: wl_callback::Request,
        _data: &FrameCallbackData,
        _dh: &DisplayHandle,
        _data_init: &mut DataInit<'_, Self>,
    ) {
        // wl_callback has no requests.
    }

    fn destroyed(
        _state: &mut Self,
        _client: ClientId,
        resource: &WlCallback,
        data: &FrameCallbackData,
    ) {
        if let Ok(surface) = data.surface.upgrade() {
            with_states(&surface, |states| {
                if let Some(outstanding) = states.data_map.get::<Outstanding>() {
                    outstanding.0.lock().unwrap().remove(&resource.id());
                }
            });
        }
    }
}
