//! `limen_screen_colour_manager_v1`: each output's frame as eight by eight
//! average colours, for trusted clients (VictiDE's plugins' `screen_colour` grant,
//! served by the shell; an ambient light that follows the screen).
//!
//! What is sampled: the output's working image as the last frame left it
//! (`render::frame::OutputRenderState::sample_source`), the frame composed
//! anyway; the cursor is not in it. Before anything is averaged, these
//! count as neutral grey (sRGB 128): every surface of a window the window
//! manager marked secret (`limen_window_v1.set_secret`) or whose app id is a
//! protected prompt (`victi_config::plugin::keys::protected_app`), its
//! decorations and its views; every layer surface that takes the keyboard
//! exclusively (VictiDE's own prompts: polkit, portal pickers, the network
//! agent); the lock's surfaces; and glass whose blur or refraction reads
//! any of those. The secret marking is looked at when the sample is taken,
//! so a window marked after it was drawn is blanked from the next sample.
//!
//! When: never while the session is locked (the values freeze: nothing is
//! sent until frames after the unlock), never from a frame with an
//! animation that draws outside its window's surfaces where a neutral
//! window or a snapshot is concerned (`Limen::screen_colour_unsafe`: a
//! closing window's snapshot, the lock's fading picture, a secret window
//! moved by a shader are not where its surfaces are, so they could not be
//! blanked; the frame after it is sampled instead), at most once per
//! [`MIN_INTERVAL`] per
//! output however many watches there are. A frame drawn sooner arms one
//! timer for the end of the interval, which samples the frame then on
//! screen: the last frame is never missed, and nothing is drawn for it.
//!
//! Cost: nothing while no watch exists but one boolean noted per frame
//! drawn (so that a first watch knows whether the frame on screen may be
//! sampled). With watches, per sample, one pass reading the frame (one
//! filtered tap for each 2 × 2 pixels) into 64 × 64 blocks and a 64 KiB
//! readback that is waited for without blocking (`render::passes::sample`), then 4096 blocks summed
//! on the CPU. An idle screen draws no frames, so it is not sampled again:
//! the last values stand, no timer is armed and nothing wakes. Direct
//! scan-out is off while watches exist (it composes nothing to sample).
//!
//! Privacy: the hidden global of `security::may_see`, as the capture
//! globals; and what 8 × 8 colours tell is the grant's to explain
//! (victi-session's plugins.md).

use std::{
    collections::HashMap,
    time::{Duration, Instant},
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use limen_protocols::screen_colour::server::{
    limen_screen_colour_manager_v1::{self, LimenScreenColourManagerV1},
    limen_screen_colour_watch_v1::{self, LimenScreenColourWatchV1},
};
use smithay::{
    output::Output,
    reexports::wayland_server::{
        Client, DataInit, Dispatch, DisplayHandle, GlobalDispatch, New, Resource,
        backend::{ClientId, GlobalId, ObjectId},
    },
    wayland::shell::wlr_layer::KeyboardInteractivity,
};

use crate::{
    Limen,
    render::{
        damage::SurfaceKey,
        passes::sample::{self, Readback, SamplePass},
    },
    scene::Owner,
};

/// The most watches limen keeps (a client making more gets inert ones).
const MAX_WATCHES: usize = 64;

/// The shortest time between two samples of one output.
pub const MIN_INTERVAL: Duration =
    Duration::from_millis(limen_protocols::screen_colour::MIN_INTERVAL_MS);

/// How often a readback is looked for while one is on its way.
const POLL: Duration = Duration::from_millis(1);

#[derive(Debug)]
struct Watch {
    object: LimenScreenColourWatchV1,
    /// The outputs it was told the cells of (it hears each output's first
    /// values at once, from what was sampled before it came).
    heard: Vec<String>,
}

/// One output's sampling.
#[derive(Debug, Default)]
struct OutputColour {
    /// Frames rendered (noted while watches exist).
    generation: u64,
    /// The frame on screen may be sampled (see the module documentation).
    sampleable: bool,
    /// The generation of the frame last sampled.
    sampled: Option<u64>,
    /// When it was last sampled (kept with no watch, so that watches made
    /// and dropped in a loop do not sample more often).
    last: Option<Instant>,
    /// The timer for the end of the interval.
    timer: Option<RegistrationToken>,
    /// The sample on its way back, and its frame's generation.
    in_flight: Option<(Readback, u64)>,
    /// A newer frame waits for the sample on its way.
    again: bool,
    /// The cells last sampled.
    cells: Option<Vec<u8>>,
}

/// The global, the watches and each output's sampling.
#[derive(Debug)]
pub struct ScreenColourState {
    _global: GlobalId,
    watches: Vec<Watch>,
    outputs: HashMap<String, OutputColour>,
    /// The pass, while watches exist.
    pass: Option<SamplePass>,
    /// The readback poll, while a sample is on its way.
    poll: Option<RegistrationToken>,
    /// Samples taken and cells events sent (debug state, tests).
    pub samples: u64,
    pub sent: u64,
    /// Samples dropped because the session locked meanwhile.
    pub dropped: u64,
    /// The CPU time of recording the last sample, and of summing it, and
    /// the time from submitting it to its blocks being read, in µs.
    pub record_us: u64,
    pub sum_us: u64,
    pub latency_us: u64,
}

impl ScreenColourState {
    pub fn new(dh: &DisplayHandle) -> Self {
        Self {
            _global: dh.create_global::<Limen, LimenScreenColourManagerV1, ()>(
                limen_protocols::screen_colour::VERSION,
                (),
            ),
            watches: Vec::new(),
            outputs: HashMap::new(),
            pass: None,
            poll: None,
            samples: 0,
            sent: 0,
            dropped: 0,
            record_us: 0,
            sum_us: 0,
            latency_us: 0,
        }
    }

    /// Live watches.
    pub fn watches(&self) -> usize {
        self.watches.len()
    }

    /// Whether some watch wants the frames composed (no direct scan-out).
    pub fn watching(&self) -> bool {
        !self.watches.is_empty()
    }

    /// The debug state.
    pub fn json(&self) -> serde_json::Value {
        serde_json::json!({
            "watches": self.watches.len(),
            "samples": self.samples,
            "sent": self.sent,
            "dropped": self.dropped,
            "pass": self.pass.is_some(),
            "polling": self.poll.is_some(),
            "timers": self.outputs.values().filter(|o| o.timer.is_some()).count(),
            "record_us": self.record_us,
            "sum_us": self.sum_us,
            "latency_us": self.latency_us,
            "cells": self.outputs.iter()
                .filter_map(|(name, o)| Some((name.clone(), hex(o.cells.as_ref()?))))
                .collect::<HashMap<_, _>>(),
        })
    }
}

fn hex(cells: &[u8]) -> String {
    cells.iter().map(|b| format!("{b:02x}")).collect()
}

fn intersects(a: [f32; 4], b: [f32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

impl Limen {
    /// `output` is gone (`output::management`): its entry goes with its
    /// timer and any sample on its way, so that nothing is kept per output
    /// that ever was, watched or not; a watch that heard it is told.
    pub(crate) fn screen_colour_output_removed(&mut self, output: &Output) {
        let name = output.name();
        if let Some(o) = self.screen_colour.outputs.remove(&name)
            && let Some(t) = o.timer
        {
            self.loop_handle.remove(t);
        }
        for watch in &mut self.screen_colour.watches {
            if watch.heard.contains(&name) {
                watch.object.output_removed(name.clone());
                watch.heard.retain(|h| h != &name);
            }
        }
    }

    /// A frame of `output` was drawn (`Limen::output_due`): notes whether it
    /// may be sampled (not while locked, nor when `unsafe_frame`: see
    /// [`Self::screen_colour_unsafe`]), and samples it when watches exist.
    pub(crate) fn screen_colour_frame(&mut self, output: &Output, unsafe_frame: bool) {
        let sampleable = !unsafe_frame && !self.scene.lock.is_locked();
        let watching = self.screen_colour.watching();
        let o = self.screen_colour.outputs.entry(output.name()).or_default();
        o.sampleable = sampleable;
        if !watching {
            return;
        }
        o.generation += 1;
        if sampleable {
            self.screen_colour_try(output);
        }
    }

    /// Samples `output`'s frame if it has not been and may be, now or when
    /// the interval ends.
    fn screen_colour_try(&mut self, output: &Output) {
        if self.scene.lock.is_locked() || !self.screen_colour.watching() {
            return;
        }
        let name = output.name();
        let Some(o) = self.screen_colour.outputs.get_mut(&name) else {
            return;
        };
        if !o.sampleable || o.sampled == Some(o.generation) {
            return;
        }
        if o.in_flight.is_some() {
            o.again = true;
            return;
        }
        let wait = o
            .last
            .map_or(Duration::ZERO, |t| MIN_INTERVAL.saturating_sub(t.elapsed()));
        if !wait.is_zero() {
            if o.timer.is_none() {
                let output = output.clone();
                let token = self
                    .loop_handle
                    .insert_source(Timer::from_duration(wait), move |_, _, state| {
                        crate::wakes::woke("screen-colour");
                        if let Some(o) = state.screen_colour.outputs.get_mut(&output.name()) {
                            o.timer = None;
                        }
                        state.screen_colour_try(&output);
                        TimeoutAction::Drop
                    })
                    .ok();
                if let Some(o) = self.screen_colour.outputs.get_mut(&name) {
                    o.timer = token;
                }
            }
            return;
        }
        self.screen_colour_sample(output);
    }

    /// Whether a window counts as neutral: marked secret, or a protected
    /// prompt by its app id.
    fn screen_colour_blank_node(&self, id: crate::scene::NodeId) -> bool {
        self.scene.node(id).is_some_and(|n| {
            n.secret
                || n.app_id()
                    .is_some_and(|a| victi_config::plugin::keys::protected_app(&a))
        })
    }

    /// Whether what `owner` draws counts as neutral.
    fn screen_colour_blank_owner(&self, owner: Owner) -> bool {
        match owner {
            Owner::Window(id) | Owner::Decoration(id) => self.screen_colour_blank_node(id),
            Owner::View(view) => self
                .scene
                .view(view)
                .is_none_or(|v| self.screen_colour_blank_node(v.window)),
            Owner::Layer(id) => self.scene.layer(id).is_none_or(|l| {
                l.surface.cached_state().keyboard_interactivity == KeyboardInteractivity::Exclusive
            }),
            Owner::Lock => true,
            Owner::Shell(_) | Owner::Cursor => false,
        }
    }

    /// Whether a frame with these animations may not be sampled: what an
    /// animation draws outside its window's own surfaces (a snapshot, the
    /// lock's fading picture, a window moved by a shader across the output)
    /// cannot be blanked by them. Window shaders and the post-process draw
    /// inside the window and are blanked with it.
    pub(crate) fn screen_colour_unsafe(
        &self,
        surfaces: &[crate::scene::SceneSurface],
        effects: &[crate::render::effects::FrameEffect],
        veil: &[crate::render::effects::FrozenDraw],
    ) -> bool {
        use crate::render::effects::EffectKind;
        !veil.is_empty()
            || effects.iter().any(|e| {
                e.kind == EffectKind::Unlock
                    || !e.frozen.is_empty()
                    || !e.prev.is_empty()
                    || (!matches!(e.kind, EffectKind::Window | EffectKind::Post)
                        && surfaces.get(e.live.clone()).is_none_or(|live| {
                            live.iter().any(|s| self.screen_colour_blank_owner(s.owner))
                        }))
            })
    }

    /// The rectangles of the frame on `output` that count as neutral, in
    /// the frame's pixels: see the module documentation.
    fn screen_colour_blanks(
        &self,
        description: &crate::render::damage::FrameDescription,
        offset: (u32, u32),
    ) -> Vec<[f32; 4]> {
        let owners: HashMap<ObjectId, Owner> = self
            .scene
            .visible_surfaces()
            .into_iter()
            .map(|s| (s.surface.id(), s.owner))
            .collect();
        // Drawn but no longer in the scene: not known to be harmless.
        let blank = |surface: &ObjectId| {
            owners
                .get(surface)
                .is_none_or(|owner| self.screen_colour_blank_owner(*owner))
        };
        let (x, y) = (offset.0 as f32, offset.1 as f32);
        blank_rects(description, blank)
            .into_iter()
            .map(|r| [r[0] - x, r[1] - y, r[2] - x, r[3] - y])
            .collect()
    }

    /// Records a sample of the frame on `output` and starts reading it back.
    fn screen_colour_sample(&mut self, output: &Output) {
        let started = Instant::now();
        let name = output.name();
        let Some(render_state) = self.backend.render_state(output) else {
            return;
        };
        let Some((source, Some(description))) = render_state.sample_source() else {
            // Nothing drawn since a reset: the next frame is sampled.
            return;
        };
        let blanks = self.screen_colour_blanks(description, source.offset);
        let gpu = &self.renderer.gpu;
        if gpu.is_lost() {
            return;
        }
        let pass = self
            .screen_colour
            .pass
            .get_or_insert_with(|| SamplePass::new(&gpu.device));
        let readback = pass.sample(gpu, source, &blanks);
        gpu.poll();
        let state = &mut self.screen_colour;
        let Some(o) = state.outputs.get_mut(&name) else {
            return;
        };
        o.in_flight = Some((readback, o.generation));
        o.sampled = Some(o.generation);
        o.last = Some(Instant::now());
        o.again = false;
        state.samples += 1;
        state.record_us = started.elapsed().as_micros() as u64;
        self.screen_colour_poll();
    }

    /// Takes the samples that came back and sends their cells; polls again
    /// shortly while some are on their way.
    pub(crate) fn screen_colour_poll(&mut self) {
        self.renderer.gpu.poll();
        let locked = self.scene.lock.is_locked();
        let mut done = Vec::new();
        let mut waiting = false;
        for (name, o) in &mut self.screen_colour.outputs {
            let Some((readback, _)) = &o.in_flight else {
                continue;
            };
            match readback.take() {
                None => waiting = true,
                Some(result) => {
                    let (readback, _) = o.in_flight.take().unwrap();
                    done.push((name.clone(), readback.submitted, result));
                }
            }
        }
        for (name, submitted, result) in done {
            let state = &mut self.screen_colour;
            state.latency_us = submitted.elapsed().as_micros() as u64;
            match result {
                Err(err) => tracing::warn!("{err}"),
                Ok(_) if locked => state.dropped += 1,
                Ok(blocks) => {
                    let started = Instant::now();
                    let cells = sample::cells(&blocks);
                    state.sum_us = started.elapsed().as_micros() as u64;
                    let o = state.outputs.get_mut(&name).unwrap();
                    let changed = o.cells.as_ref() != Some(&cells);
                    o.cells = Some(cells);
                    if changed {
                        for watch in &mut state.watches {
                            watch.heard.retain(|h| h != &name);
                        }
                    }
                }
            }
            let again = self
                .screen_colour
                .outputs
                .get(&name)
                .is_some_and(|o| o.again);
            if again && let Some(output) = self.scene.output_named(&name).cloned() {
                self.screen_colour_try(&output);
            }
        }
        self.screen_colour_send();
        let waiting = waiting
            || self
                .screen_colour
                .outputs
                .values()
                .any(|o| o.in_flight.is_some());
        if !waiting || self.screen_colour.poll.is_some() {
            return;
        }
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(POLL), |_, _, state| {
                crate::wakes::woke("screen-colour-poll");
                state.screen_colour.poll = None;
                state.screen_colour_poll();
                if let Err(err) = state.display_handle.flush_clients() {
                    tracing::warn!("flushing clients: {err}");
                }
                TimeoutAction::Drop
            });
        match token {
            Ok(token) => self.screen_colour.poll = Some(token),
            Err(err) => tracing::error!("cannot insert the screen colour poll timer: {err}"),
        }
    }

    /// Sends each watch the cells it has not heard.
    fn screen_colour_send(&mut self) {
        if self.scene.lock.is_locked() {
            return;
        }
        let state = &mut self.screen_colour;
        let grid = sample::GRID as u32;
        for watch in &mut state.watches {
            for (name, o) in &state.outputs {
                let Some(cells) = &o.cells else {
                    continue;
                };
                if watch.heard.contains(name) {
                    continue;
                }
                watch.object.cells(name.clone(), grid, grid, cells.clone());
                watch.heard.push(name.clone());
                state.sent += 1;
            }
        }
    }

    /// After every dispatch: forgets dead watches (and with the last one,
    /// the pass, the timers and the cells), tells of outputs that went,
    /// and gives new watches their first values. Returns at once while
    /// there is nothing to do.
    pub(crate) fn screen_colour_after_dispatch(&mut self) {
        let state = &mut self.screen_colour;
        if state.watches.is_empty() && state.pass.is_none() {
            return;
        }
        state.watches.retain(|w| w.object.is_alive());
        if state.watches.is_empty() {
            self.screen_colour_stop();
            return;
        }
        // Outputs that went.
        let gone: Vec<String> = state
            .outputs
            .keys()
            .filter(|name| self.scene.output_named(name).is_none())
            .cloned()
            .collect();
        for name in gone {
            let state = &mut self.screen_colour;
            if let Some(o) = state.outputs.remove(&name)
                && let Some(t) = o.timer
            {
                self.loop_handle.remove(t);
            }
            for watch in &mut self.screen_colour.watches {
                if watch.heard.contains(&name) {
                    watch.object.output_removed(name.clone());
                    watch.heard.retain(|h| h != &name);
                }
            }
        }
        // New watches: the cells there are, and a sample where there are
        // none or the frame changed since.
        let fresh: Vec<Output> = self
            .scene
            .outputs()
            .iter()
            .filter(|output| {
                let state = &self.screen_colour;
                let o = state.outputs.get(&output.name());
                o.is_none_or(|o| o.cells.is_none())
                    && state
                        .watches
                        .iter()
                        .any(|w| !w.heard.contains(&output.name()))
            })
            .cloned()
            .collect();
        for output in fresh {
            let o = self.screen_colour.outputs.entry(output.name()).or_default();
            if o.sampled.is_none() {
                // The frame on screen counts as one not yet sampled.
                o.generation += 1;
            }
            self.screen_colour_try(&output);
        }
        self.screen_colour_send();
    }

    /// The last watch went: nothing is kept but when each output was last
    /// sampled.
    fn screen_colour_stop(&mut self) {
        let state = &mut self.screen_colour;
        state.pass = None;
        if let Some(t) = state.poll.take() {
            self.loop_handle.remove(t);
        }
        for o in self.screen_colour.outputs.values_mut() {
            if let Some(t) = o.timer.take() {
                self.loop_handle.remove(t);
            }
            o.in_flight = None;
            o.cells = None;
            o.sampled = None;
            o.again = false;
        }
    }

    /// The GPU device was replaced (`crate::gpu_loss`): the pass and what
    /// was on its way belonged to the old one. The next frame is sampled.
    pub(crate) fn screen_colour_device_replaced(&mut self) {
        self.screen_colour.pass = None;
        for o in self.screen_colour.outputs.values_mut() {
            o.in_flight = None;
            o.sampled = None;
            o.again = false;
        }
    }
}

impl GlobalDispatch<LimenScreenColourManagerV1, ()> for Limen {
    fn bind(
        _: &mut Self,
        _: &DisplayHandle,
        _: &Client,
        resource: New<LimenScreenColourManagerV1>,
        _: &(),
        data_init: &mut DataInit<'_, Self>,
    ) {
        data_init.init(resource, ());
    }

    fn can_view(client: Client, _: &()) -> bool {
        super::security::may_see(&client, "limen_screen_colour_manager_v1")
    }
}

impl Dispatch<LimenScreenColourManagerV1, ()> for Limen {
    fn request(
        state: &mut Self,
        _: &Client,
        _: &LimenScreenColourManagerV1,
        request: limen_screen_colour_manager_v1::Request,
        _: &(),
        _: &DisplayHandle,
        data_init: &mut DataInit<'_, Self>,
    ) {
        if let limen_screen_colour_manager_v1::Request::GetWatch { id } = request {
            let object = data_init.init(id, ());
            let watches = &mut state.screen_colour.watches;
            watches.retain(|w| w.object.is_alive());
            if watches.len() < MAX_WATCHES {
                watches.push(Watch {
                    object,
                    heard: Vec::new(),
                });
            } else {
                tracing::debug!("too many screen colour watches: this one stays silent");
            }
        }
    }
}

impl Dispatch<LimenScreenColourWatchV1, ()> for Limen {
    fn request(
        _: &mut Self,
        _: &Client,
        _: &LimenScreenColourWatchV1,
        _: limen_screen_colour_watch_v1::Request,
        _: &(),
        _: &DisplayHandle,
        _: &mut DataInit<'_, Self>,
    ) {
        // Only `destroy`.
    }

    fn destroyed(state: &mut Self, _: ClientId, resource: &LimenScreenColourWatchV1, _: &()) {
        state
            .screen_colour
            .watches
            .retain(|w| &w.object != resource);
    }
}

/// The rectangles of a frame (`description`, in the working image's
/// pixels) where a surface `blank` says yes to is drawn, and glass that
/// read one of them (or read such glass, and so on): what screen colour
/// takes as neutral and captures show as a plate.
pub(crate) fn blank_rects(
    description: &crate::render::damage::FrameDescription,
    blank: impl Fn(&ObjectId) -> bool,
) -> Vec<[f32; 4]> {
    let mut rects: Vec<[f32; 4]> = description
        .surfaces
        .iter()
        .filter(|d| matches!(&d.key, SurfaceKey::Surface(id, _) if blank(id)))
        .map(|d| [d.dst[0], d.dst[1], d.dst[0] + d.dst[2], d.dst[1] + d.dst[3]])
        .collect();
    let mut glass: Vec<([f32; 4], [f32; 4])> = description
        .surfaces
        .iter()
        .flat_map(|d| d.glass.iter())
        .map(|g| (g.dependency_area(), g.bounds))
        .collect();
    loop {
        let before = glass.len();
        glass.retain(|(reads, bounds)| {
            if rects.iter().any(|r| intersects(*r, *reads)) {
                rects.push(*bounds);
                false
            } else {
                true
            }
        });
        if glass.len() == before {
            break;
        }
    }
    rects
}
