//! `limen_pointer_position_v1`: the pointer's position on the whole desktop
//! for trusted clients (a shell's wallpaper parallax, a cursor trail on a
//! surface that takes no input: scaena's `cursor.x`).
//!
//! Cost: nothing while no watch exists (one check after a dispatch). With
//! watches, a position is sent only when the pointer moved since the last
//! one sent, at most once per frame period of the fastest output: a move
//! within the period arms one timer for its end, and only the latest
//! position goes. A still pointer sends nothing and arms nothing, so a
//! watch adds no wake-ups of its own. Nothing is sent while the session is
//! locked (the pointer is the lock's); after it, the position if it changed.
//!
//! Privacy: where the pointer is, all the time, says much about what a
//! person does in other programs (what they read, where they hesitate), so
//! the global is hidden from sandboxed clients (`security::may_see`), like
//! the capture and taskbar globals.

use std::time::{Duration, Instant};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use limen_protocols::pointer_position::server::{
    limen_pointer_position_manager_v1::{self, LimenPointerPositionManagerV1},
    limen_pointer_watch_v1::{self, LimenPointerWatchV1},
};
use smithay::reexports::wayland_server::{
    Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
    backend::{ClientId, GlobalId},
};

use crate::Limen;

/// The most watches limen keeps (a client making more gets inert ones).
const MAX_WATCHES: usize = 64;

/// The frame period when no output says its rate.
const DEFAULT_PERIOD: Duration = Duration::from_micros(16_667);

#[derive(Debug)]
struct Watch {
    object: LimenPointerWatchV1,
    /// The position last sent; `None` before the first.
    sent: Option<[f64; 2]>,
    /// The outputs were sent (as `PointerPositionState::outputs`).
    outputs_sent: bool,
}

/// The global, the watches and the pacing.
#[derive(Debug)]
pub struct PointerPositionState {
    _global: GlobalId,
    watches: Vec<Watch>,
    /// The outputs as told to watches: name and logical area.
    outputs: Vec<(String, [i32; 4])>,
    /// When positions were last sent.
    last_sent: Option<Instant>,
    /// The timer that sends a move held back by the pace.
    timer: Option<RegistrationToken>,
    /// Positions sent so far (debug state, tests).
    pub sent: u64,
}

impl PointerPositionState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            _global: dh.create_global::<Limen, LimenPointerPositionManagerV1, ()>(
                limen_protocols::pointer_position::VERSION,
                (),
            ),
            watches: Vec::new(),
            outputs: Vec::new(),
            last_sent: None,
            timer: None,
            sent: 0,
        }
    }

    /// Live watches (debug state).
    pub fn watches(&self) -> usize {
        self.watches.len()
    }
}

impl Limen {
    /// The frame period of the fastest output.
    fn pointer_position_period(&self) -> Duration {
        self.scene
            .outputs()
            .iter()
            .filter_map(|o| o.current_mode())
            .map(|m| m.refresh)
            .filter(|r| *r > 0)
            .max()
            .map_or(DEFAULT_PERIOD, |mhz| {
                Duration::from_nanos(1_000_000_000_000 / u64::from(mhz.unsigned_abs()))
            })
    }

    /// The output the pointer is on and the pointer relative to it.
    fn pointer_output(&self, at: [f64; 2]) -> (String, [f64; 2]) {
        for output in self.scene.outputs() {
            let a = crate::output::logical_area(output);
            let (x, y) = (f64::from(a.loc.x), f64::from(a.loc.y));
            if at[0] >= x
                && at[1] >= y
                && at[0] < x + f64::from(a.size.w)
                && at[1] < y + f64::from(a.size.h)
            {
                return (output.name(), [at[0] - x, at[1] - y]);
            }
        }
        (String::new(), [0.0, 0.0])
    }

    /// Sends what changed to the watches. Called after every dispatch (and
    /// by the pace timer); returns at once while there is no watch.
    pub(crate) fn pointer_position_after_dispatch(&mut self) {
        let state = &mut self.pointer_position;
        state.watches.retain(|w| w.object.is_alive());
        if state.watches.is_empty() {
            return;
        }
        // The outputs, when they changed (or for new watches).
        let outputs: Vec<(String, [i32; 4])> = self
            .scene
            .outputs()
            .iter()
            .map(|o| {
                let a = crate::output::logical_area(o);
                (o.name(), [a.loc.x, a.loc.y, a.size.w, a.size.h])
            })
            .collect();
        let state = &mut self.pointer_position;
        let outputs_changed = outputs != state.outputs;
        if outputs_changed {
            state.outputs = outputs;
        }
        for watch in &mut state.watches {
            if outputs_changed || !watch.outputs_sent {
                for (name, [x, y, w, h]) in &state.outputs {
                    watch.object.output(name.clone(), *x, *y, *w, *h);
                }
                watch.object.outputs_done();
                watch.outputs_sent = true;
            }
        }
        if self.scene.lock.is_locked() {
            return;
        }
        let at = self.input.pointer;
        let state = &self.pointer_position;
        if state.watches.iter().all(|w| w.sent == Some(at)) {
            return;
        }
        // A new watch hears the position at once; a move waits for the pace.
        let fresh = state.watches.iter().any(|w| w.sent.is_none());
        let period = self.pointer_position_period();
        let due = state
            .last_sent
            .map_or(Duration::ZERO, |t| period.saturating_sub(t.elapsed()));
        if !fresh && !due.is_zero() {
            if self.pointer_position.timer.is_none() {
                let timer = self
                    .loop_handle
                    .insert_source(Timer::from_duration(due), |_, _, state| {
                        crate::wakes::woke("pointer-position");
                        state.pointer_position.timer = None;
                        state.pointer_position_after_dispatch();
                        TimeoutAction::Drop
                    })
                    .ok();
                self.pointer_position.timer = timer;
            }
            return;
        }
        let (name, local) = self.pointer_output(at);
        let state = &mut self.pointer_position;
        for watch in &mut state.watches {
            if watch.sent != Some(at) {
                watch
                    .object
                    .position(at[0], at[1], name.clone(), local[0], local[1]);
                watch.sent = Some(at);
                if let Some(client) = watch.object.client() {
                    crate::wakes::pointer_sent_to(&client, 1);
                }
            }
        }
        state.last_sent = Some(Instant::now());
        state.sent += 1;
    }
}

impl GlobalDispatch<LimenPointerPositionManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<LimenPointerPositionManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "limen_pointer_position_manager_v1")
    }
}

impl Dispatch<LimenPointerPositionManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &LimenPointerPositionManagerV1,
        request: limen_pointer_position_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let limen_pointer_position_manager_v1::Request::GetWatch { id } = request {
            let object = data_init.init(id, ());
            let watches = &mut state.pointer_position.watches;
            watches.retain(|w| w.object.is_alive());
            if watches.len() < MAX_WATCHES {
                watches.push(Watch {
                    object,
                    sent: None,
                    outputs_sent: false,
                });
            } else {
                tracing::debug!("too many pointer watches: this one stays silent");
            }
        }
    }
}

impl Dispatch<LimenPointerWatchV1, ()> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &LimenPointerWatchV1,
        _: limen_pointer_watch_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        // Only `destroy`.
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &LimenPointerWatchV1, _: &()) {
        state
            .pointer_position
            .watches
            .retain(|w| &w.object != resource);
    }
}
