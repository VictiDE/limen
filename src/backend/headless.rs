//! The headless backend: outputs that paint into offscreen textures.
//!
//! There is one output per [`OutputSpec`] (`--outputs`, `--output`; one of
//! `--size` by default), named `HEADLESS-1`, `HEADLESS-2`, ... unless the
//! spec names it. Tests add, remove and change outputs while limen runs
//! ([`Limen::headless_add_output`], [`Limen::headless_remove_output`],
//! [`Limen::headless_reconfigure`], [`Limen::headless_unplug`] and
//! [`Limen::headless_plug`]); the debug socket offers the same. A test can
//! also power an output off and on ([`Limen::headless_set_power`], the
//! same path as `zwlr_output_power_management_v1` and the debug socket's
//! `power`, `crate::output::power`), as DPMS does on DRM: it stays in the
//! layout, with its global, and makes no frames while off; input powers it
//! on again.
//!
//! Frames are produced on demand, per output. Something that changes the
//! picture asks for a frame; each output's timer then fires at its next
//! refresh slot (never earlier than one refresh interval after its previous
//! frame) and the compositor renders that output, if its damage tracker
//! finds that anything it shows changed.
//!
//! An output paints into one image, which always holds its last frame
//! (buffer age 1), unless a swapchain is simulated
//! (`LIMEN_TEST_SWAPCHAIN=3`, [`Limen::headless_swapchain`]): then frames go
//! round that many images as the DRM backend's scan-out images do, each
//! into the one drawn longest ago, with real buffer ages, so that partial
//! presents of older images are drawn, and with `LIMEN_VERIFY_DAMAGE`
//! checked against a full repaint, without a display.
//!
//! Motion time comes from [`HeadlessClock`]: real time, or a manual clock
//! that only tests move ([`Limen::advance_clock`]), so that a scenario can
//! step an animation frame by frame and get the same pictures every run.
//! Every output shows a frame the moment it is made, so motion is sampled
//! at that time. Input comes from tests through [`Limen::inject`]; see
//! [`TestInput`].

use std::time::{Duration, Instant};

use calloop::{
    LoopHandle, RegistrationToken,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    desktop::utils::OutputPresentationFeedback,
    output::{Mode, Output, PhysicalProperties, Scale, Subpixel},
    reexports::{
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
        wayland_server::{DisplayHandle, backend::GlobalId},
    },
    utils::{Monotonic, Time, Transform},
    wayland::presentation::Refresh,
};

use crate::{
    Limen,
    backend::{Backend, ModeRequest, OutputPins},
    input::InputEvent,
    output::{OutputSpec, gamma::GammaRamp},
    render::{
        GpuDevice, OutputEncoding, RenderTarget,
        capture::{RgbaImage, read_rgba_texture},
        frame::OutputRenderState,
    },
};

/// The pixel format of headless outputs: 8-bit sRGB, which is also what
/// a screenshot wants.
pub const HEADLESS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

/// The refresh rate of a headless output without one in its spec.
pub const DEFAULT_REFRESH_MHZ: u32 = 60_000;

/// The ramp size of the software gamma path: one entry per 8-bit value,
/// as legacy KMS gamma and X11 have it.
pub const SOFTWARE_GAMMA_SIZE: u32 = 256;

/// The images of a simulated swapchain from `LIMEN_TEST_SWAPCHAIN` (1, no
/// swapchain, if unset; at most 4).
pub fn swapchain_from_env() -> usize {
    std::env::var("LIMEN_TEST_SWAPCHAIN")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 4)
}

/// A simulated swapchain: the output's images, which one is shown, which
/// one is being drawn.
#[derive(Debug)]
struct Ring {
    images: Vec<(wgpu::Texture, wgpu::TextureView)>,
    chain: crate::backend::drm::swapchain::Swapchain<()>,
    shown: Option<usize>,
    drawing: Option<usize>,
    /// Test hook: the next present fails, as a DRM commit can.
    fail_next: bool,
    /// Test hook: the next frame is drawn into an image outside the
    /// swapchain, never shown (the DRM backend's off-screen fallback).
    offscreen_next: bool,
    offscreen: Option<(wgpu::Texture, wgpu::TextureView)>,
}

impl Ring {
    fn new(gpu: &GpuDevice, size: (u32, u32), images: usize) -> Self {
        Self {
            images: (0..images).map(|_| output_target(gpu, size)).collect(),
            chain: crate::backend::drm::swapchain::Swapchain::new(vec![(); images]),
            shown: None,
            drawing: None,
            fail_next: false,
            offscreen_next: false,
            offscreen: None,
        }
    }
}

/// Where motion time comes from.
#[derive(Debug, Clone, Copy)]
pub enum HeadlessClock {
    /// Time since the backend started.
    Real(Instant),
    /// Time that only [`HeadlessBackend::advance_clock`] moves.
    Manual(Duration),
}

impl HeadlessClock {
    pub fn now(&self) -> Duration {
        match self {
            Self::Real(start) => start.elapsed(),
            Self::Manual(now) => *now,
        }
    }
}

/// Input events a test feeds into the headless backend, by Linux code.
pub trait TestInput {
    fn key(&mut self, code: u32, pressed: bool);
    /// Press and release.
    fn tap(&mut self, code: u32) {
        self.key(code, true);
        self.key(code, false);
    }
    fn pointer_to(&mut self, x: f64, y: f64);
    fn button(&mut self, button: u32, pressed: bool);
}

impl TestInput for Limen {
    fn key(&mut self, code: u32, pressed: bool) {
        self.inject(InputEvent::Key { code, pressed });
    }

    /// A motion, told at once (`Limen::pointer_motion_now`): as the first
    /// motion after a pause is.
    fn pointer_to(&mut self, x: f64, y: f64) {
        self.inject(InputEvent::PointerMotion { x, y });
        self.pointer_motion_now();
    }

    fn button(&mut self, button: u32, pressed: bool) {
        self.inject(InputEvent::PointerButton { button, pressed });
    }
}

/// One headless output.
#[derive(Debug)]
struct HeadlessOutput {
    output: Output,
    /// While the output is plugged in and enabled.
    global: Option<GlobalId>,
    /// What it was made from: the spec's scale, transform and position win
    /// over `limen.toml`.
    spec: OutputSpec,
    size: (u32, u32),
    refresh: Duration,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    render_state: OutputRenderState,
    timer: Option<RegistrationToken>,
    last_frame_at: Option<Instant>,
    /// When the frame timer that started the last frame was due (the
    /// output's own pacing, before any delay in firing it).
    last_frame_due: Option<Instant>,
    sequence: u64,
    /// Tests unplug outputs ([`Limen::headless_unplug`]): an unplugged
    /// output has no global and makes no frames.
    connected: bool,
    /// `[[output]] enabled` or `wlr-output-management`: a disabled output
    /// has no global and makes no frames either, but is still a head.
    enabled: bool,
    /// Tests power outputs off ([`Limen::headless_set_power`]): a powered
    /// off output keeps its place and global and makes no frames.
    powered: bool,
    /// A simulated swapchain, when there is one (see the module docs).
    ring: Option<Ring>,
    /// The gamma ramp a client set (`zwlr_gamma_control_v1`), applied to
    /// what the output "shows" (`Limen::read_displayed_frame`), never to
    /// its frames.
    gamma: Option<GammaRamp>,
}

/// A made-up cursor plane for tests (`HeadlessBackend::set_fake_cursor_plane`):
/// what the compositor asks a real one to show, without a display. A
/// picture larger than its size, or any picture while `refuse` is set, is
/// refused, as a driver's `TEST_ONLY` would.
#[derive(Debug, Clone, Default)]
pub struct FakeCursorPlane {
    /// Refuse every picture with this reason.
    pub refuse: Option<crate::cursor_plane::Fallback>,
    /// What the next commit shows.
    pending: Option<crate::cursor_plane::PlaneCursor>,
    /// What the plane shows (committed alone or with a frame).
    pub shown: Option<crate::cursor_plane::PlaneCursor>,
    /// Commits of the plane alone, without a frame.
    pub commits: u64,
    /// Frames whose commit changed the plane too.
    pub with_frames: u64,
}

#[derive(Debug)]
pub struct HeadlessBackend {
    outputs: Vec<HeadlessOutput>,
    /// The buffer size of every output's made-up cursor plane, if tests
    /// asked for one; none otherwise (the cursor is composed).
    fake_cursor_plane: Option<(u32, u32)>,
    cursor_planes: std::collections::HashMap<String, FakeCursorPlane>,
    clock: HeadlessClock,
    /// The number of the next `HEADLESS-N`.
    next_number: u32,
    /// `--scale`: the scale of outputs whose spec has none.
    default_scale: Option<f64>,
    /// Images per output (1: no simulated swapchain).
    swapchain: usize,
    /// The software gamma path (`output::gamma`): the ramp size outputs
    /// offer, or `None` (no ramps; the default outside tests).
    software_gamma: Option<u32>,
}

impl HeadlessBackend {
    /// Creates the outputs (their globals come when they join the layout).
    pub fn new(
        gpu: &GpuDevice,
        specs: &[OutputSpec],
        default_scale: Option<f64>,
        manual_clock: bool,
    ) -> anyhow::Result<Self> {
        let mut backend = Self {
            outputs: Vec::new(),
            clock: if manual_clock {
                HeadlessClock::Manual(Duration::ZERO)
            } else {
                HeadlessClock::Real(Instant::now())
            },
            next_number: 1,
            fake_cursor_plane: None,
            cursor_planes: Default::default(),
            default_scale,
            swapchain: swapchain_from_env(),
            software_gamma: crate::debug::test_hooks().then_some(SOFTWARE_GAMMA_SIZE),
        };
        for spec in specs {
            backend.add(gpu, spec.clone())?;
        }
        Ok(backend)
    }

    /// Makes an output from `spec`, not yet with a global.
    fn add(&mut self, gpu: &GpuDevice, mut spec: OutputSpec) -> anyhow::Result<Output> {
        check_size(gpu, spec.size)?;
        let name = match &spec.name {
            Some(name) => name.clone(),
            None => loop {
                let name = format!("HEADLESS-{}", self.next_number);
                self.next_number += 1;
                if !self.outputs.iter().any(|o| o.output.name() == name) {
                    break name;
                }
            },
        };
        anyhow::ensure!(
            !self.outputs.iter().any(|o| o.output.name() == name),
            "there is an output named {name} already"
        );
        spec.name = Some(name.clone());
        if spec.scale.is_none() {
            spec.scale = self.default_scale;
        }
        let output = Output::new(
            name,
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: spec.make.clone().unwrap_or_else(|| "VictiDE".to_string()),
                model: spec
                    .model
                    .clone()
                    .unwrap_or_else(|| "limen headless".to_string()),
            },
        );
        let refresh_mhz = spec.refresh_mhz.unwrap_or(DEFAULT_REFRESH_MHZ);
        let mode = Mode {
            size: (spec.size.0 as i32, spec.size.1 as i32).into(),
            refresh: refresh_mhz as i32,
        };
        output.change_current_state(
            Some(mode),
            Some(spec.transform.unwrap_or(Transform::Normal)),
            Some(Scale::Integer(1)),
            Some(spec.position.unwrap_or_default().into()),
        );
        if let Some(scale) = spec.scale {
            crate::protocol::clients::set_output_scale(&output, scale);
        }
        output.set_preferred(mode);
        let (target, target_view) = output_target(gpu, spec.size);
        let ring = (self.swapchain > 1).then(|| Ring::new(gpu, spec.size, self.swapchain));
        self.outputs.push(HeadlessOutput {
            output: output.clone(),
            global: None,
            size: spec.size,
            refresh: refresh_interval(refresh_mhz),
            spec,
            target,
            target_view,
            render_state: OutputRenderState::default(),
            timer: None,
            last_frame_at: None,
            last_frame_due: None,
            sequence: 0,
            connected: true,
            enabled: true,
            powered: true,
            ring,
            gamma: None,
        });
        Ok(output)
    }

    fn get(&self, output: &Output) -> Option<&HeadlessOutput> {
        self.outputs.iter().find(|o| &o.output == output)
    }

    fn get_mut(&mut self, output: &Output) -> Option<&mut HeadlessOutput> {
        self.outputs.iter_mut().find(|o| &o.output == output)
    }

    /// Every plugged-in output, enabled or not, in the order they were made.
    pub fn outputs(&self) -> Vec<Output> {
        self.outputs
            .iter()
            .filter(|o| o.connected)
            .map(|o| o.output.clone())
            .collect()
    }

    /// Whether `output` is plugged in and enabled: it has a global and
    /// makes frames.
    pub fn is_active(&self, output: &Output) -> bool {
        self.get(output).is_some_and(|o| o.connected && o.enabled)
    }

    pub fn is_enabled(&self, output: &Output) -> bool {
        self.get(output).is_some_and(|o| o.enabled)
    }

    /// Frames shown so far on `output`; a frame is shown when it is
    /// submitted.
    pub fn frames_submitted(&self, output: &Output) -> u64 {
        self.get(output).map_or(0, |o| o.sequence)
    }

    /// Whether the output can show anything: plugged in and enabled.
    pub fn connected(&self, output: &Output) -> bool {
        self.is_active(output)
    }

    /// Whether the output makes frames now: plugged in, enabled and
    /// powered on.
    pub fn presents(&self, output: &Output) -> bool {
        self.get(output)
            .is_some_and(|o| o.connected && o.enabled && o.powered)
    }

    pub fn output_global(&self, output: &Output) -> Option<&GlobalId> {
        self.get(output).and_then(|o| o.global.as_ref())
    }

    /// When the frame timer of `output`'s last frame was due: the output's
    /// own pacing (tests measure it; the wall time a frame was drawn at
    /// depends on the machine's load).
    pub fn last_frame_due(&self, output: &Output) -> Option<Instant> {
        self.get(output)?.last_frame_due
    }

    /// Powers `output` off or on (see `Backend::set_output_power`): off, a
    /// frame timer that is due makes no frame; on, the next frame paints in
    /// full. False for an output it does not have.
    pub fn set_power(&mut self, output: &Output, on: bool) -> bool {
        let Some(o) = self.get_mut(output) else {
            return false;
        };
        if o.powered != on {
            o.powered = on;
            if on {
                o.render_state.forget();
            } else {
                // Dark: none of its images is needed until it wakes
                // (`OutputRenderState::release`).
                o.render_state.release();
            }
        }
        true
    }

    /// The spec's settings, which win over `limen.toml`.
    pub fn pins(&self, output: &Output) -> OutputPins {
        let Some(o) = self.get(output) else {
            return OutputPins::default();
        };
        OutputPins {
            mode: None,
            scale: o.spec.scale,
            transform: o.spec.transform,
            position: o.spec.position,
        }
    }

    /// The serial number the spec gave.
    pub fn serial(&self, output: &Output) -> Option<String> {
        self.get(output).and_then(|o| o.spec.serial.clone())
    }

    /// Motion time.
    pub fn now(&self) -> Duration {
        self.clock.now()
    }

    pub fn clock_is_manual(&self) -> bool {
        matches!(self.clock, HeadlessClock::Manual(_))
    }

    /// Moves the manual clock forward; no effect on a real clock.
    pub fn advance_clock(&mut self, by: Duration) {
        if let HeadlessClock::Manual(now) = &mut self.clock {
            *now += by;
        }
    }

    /// The mode size of `output` in pixels.
    pub fn size(&self, output: &Output) -> (u32, u32) {
        self.get(output).map_or((0, 0), |o| o.size)
    }

    /// The refresh interval of `output`.
    pub fn refresh(&self, output: &Output) -> Duration {
        self.get(output)
            .map_or(refresh_interval(DEFAULT_REFRESH_MHZ), |o| o.refresh)
    }

    pub fn frame_pending(&self) -> bool {
        self.outputs.iter().any(|o| o.timer.is_some())
    }

    /// Asks every active output for a frame at its next refresh slot.
    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        for o in &mut self.outputs {
            schedule(o, handle);
        }
    }

    /// The output's render state, read only (`Backend::render_state`).
    pub fn render_state(&self, output: &Output) -> Option<&OutputRenderState> {
        self.outputs
            .iter()
            .find(|o| &o.output == output)
            .map(|o| &o.render_state)
    }

    pub fn frame_parts(
        &mut self,
        output: &Output,
    ) -> Option<(RenderTarget<'_>, &mut OutputRenderState)> {
        let o = self.outputs.iter_mut().find(|o| &o.output == output)?;
        if o.render_state.owner.is_empty() {
            // For the GPU memory report (`render::accounting`).
            o.render_state.owner = o.output.name();
        }
        if let Some(ring) = &mut o.ring {
            // A frame that drew nothing gave its image back unused.
            if let Some(slot) = ring.drawing.take() {
                ring.chain.release(slot);
            }
            if std::mem::take(&mut ring.offscreen_next) {
                let (texture, view) = ring.offscreen.as_ref()?;
                return Some((
                    RenderTarget {
                        view,
                        texture: Some(texture),
                        format: HEADLESS_FORMAT,
                        size: o.size,
                        encoding: OutputEncoding::default(),
                        age: 0,
                        chained: false,
                    },
                    &mut o.render_state,
                ));
            }
            let slot = ring.chain.acquire()?;
            ring.drawing = Some(slot);
            let (texture, view) = &ring.images[slot];
            return Some((
                RenderTarget {
                    view,
                    texture: Some(texture),
                    format: HEADLESS_FORMAT,
                    size: o.size,
                    encoding: OutputEncoding::default(),
                    age: ring.chain.age(slot).min(u64::from(u32::MAX)) as u32,
                    chained: true,
                },
                &mut o.render_state,
            ));
        }
        Some((
            RenderTarget {
                view: &o.target_view,
                texture: Some(&o.target),
                format: HEADLESS_FORMAT,
                size: o.size,
                encoding: OutputEncoding::default(),
                // One image, which holds the last frame.
                age: 1,
                chained: true,
            },
            &mut o.render_state,
        ))
    }

    /// Simulates a swapchain of `images` images on every output from now
    /// on (1: none); see the module documentation. Their ages start at 0.
    pub fn set_swapchain(&mut self, gpu: &GpuDevice, images: usize) {
        self.swapchain = images.clamp(1, 4);
        for o in &mut self.outputs {
            o.ring = (self.swapchain > 1).then(|| Ring::new(gpu, o.size, self.swapchain));
        }
    }

    /// Test hook: the next frame of `output` is drawn into an image outside
    /// its swapchain and not shown, as the DRM backend's off-screen
    /// fallback. Only with a simulated swapchain.
    pub fn draw_next_offscreen(&mut self, gpu: &GpuDevice, output: &Output) {
        if let Some(o) = self.get_mut(output) {
            let size = o.size;
            if let Some(ring) = o.ring.as_mut() {
                ring.offscreen_next = true;
                ring.offscreen = Some(output_target(gpu, size));
            }
        }
    }

    /// Test hook: the next frame of `output` is not shown, as a failed DRM
    /// commit: its image counts as drawn (the GPU did draw it) but stays
    /// free, and the next frame paints in full (what the DRM backend does).
    /// Only with a simulated swapchain.
    pub fn fail_next_present(&mut self, output: &Output) {
        if let Some(ring) = self.get_mut(output).and_then(|o| o.ring.as_mut()) {
            ring.fail_next = true;
        }
    }

    /// The renderer's state of every output (tests reset damage through
    /// it).
    pub fn render_states(&mut self) -> impl Iterator<Item = &mut OutputRenderState> {
        self.outputs.iter_mut().map(|o| &mut o.render_state)
    }

    /// The frame is "shown" at once.
    pub fn frame_submitted(
        &mut self,
        output: &Output,
        mut feedback: OutputPresentationFeedback,
        time: Time<Monotonic>,
        refresh: Refresh,
    ) {
        let Some(o) = self.get_mut(output) else {
            feedback.discarded();
            return;
        };
        if o.ring.as_ref().is_some_and(|r| r.drawing.is_none()) {
            // Drawn off screen (a test hook): not shown.
            feedback.discarded();
            return;
        }
        if let Some(ring) = &mut o.ring
            && let Some(slot) = ring.drawing.take()
        {
            if std::mem::take(&mut ring.fail_next) {
                ring.chain.commit_failed(slot);
                o.render_state.reset_damage();
                feedback.discarded();
                return;
            }
            ring.chain.queue(slot);
            ring.chain.flipped();
            ring.shown = Some(slot);
        }
        o.sequence += 1;
        feedback.presented(
            time,
            refresh,
            o.sequence,
            wp_presentation_feedback::Kind::empty(),
        );
        // The frame's commit carries the cursor plane's state.
        if let Some(plane) = self.cursor_planes.get_mut(&output.name())
            && plane.pending != plane.shown
        {
            plane.shown = plane.pending.clone();
            plane.with_frames += 1;
        }
    }

    /// Gives every output a made-up cursor plane of `size` (`None`: none),
    /// for tests of `crate::cursor_plane`.
    pub fn set_fake_cursor_plane(&mut self, size: Option<(u32, u32)>) {
        self.fake_cursor_plane = size;
        self.cursor_planes.clear();
    }

    /// The made-up cursor plane of the output named `name`.
    pub fn fake_cursor_plane(&self, name: &str) -> Option<&FakeCursorPlane> {
        self.cursor_planes.get(name)
    }

    pub fn fake_cursor_plane_mut(&mut self, name: &str) -> Option<&mut FakeCursorPlane> {
        self.cursor_planes.get_mut(name)
    }

    pub fn cursor_plane_available(&mut self, output: &Output) -> bool {
        if self.fake_cursor_plane.is_none() || self.get(output).is_none_or(|o| !o.connected) {
            return false;
        }
        self.cursor_planes.entry(output.name()).or_default();
        true
    }

    pub fn cursor_plane_show(
        &mut self,
        output: &Output,
        cursor: Option<&crate::cursor_plane::PlaneCursor>,
    ) -> Result<(), crate::cursor_plane::Fallback> {
        use crate::cursor_plane::Fallback;
        let size = self.fake_cursor_plane.ok_or(Fallback::NoPlane)?;
        let plane = self
            .cursor_planes
            .get_mut(&output.name())
            .ok_or(Fallback::NoPlane)?;
        let refusal = match cursor {
            None => None,
            Some(_) if plane.refuse.is_some() => plane.refuse,
            Some(c) if c.picture.size.0 > size.0 || c.picture.size.1 > size.1 => {
                Some(Fallback::TooLarge)
            }
            Some(_) => None,
        };
        if let Some(reason) = refusal {
            plane.pending = None;
            return Err(reason);
        }
        plane.pending = cursor.cloned();
        Ok(())
    }

    pub fn cursor_plane_commit(&mut self, output: &Output) {
        if let Some(plane) = self.cursor_planes.get_mut(&output.name())
            && plane.pending != plane.shown
        {
            plane.shown = plane.pending.clone();
            plane.commits += 1;
        }
    }

    /// Reads the last rendered frame of `output` back from the GPU.
    pub fn read_last_frame(&self, gpu: &GpuDevice, output: &Output) -> anyhow::Result<RgbaImage> {
        let o = self
            .get(output)
            .ok_or_else(|| anyhow::anyhow!("no headless output {}", output.name()))?;
        match o
            .ring
            .as_ref()
            .and_then(|r| r.shown.map(|s| &r.images[s].0))
        {
            Some(shown) => read_rgba_texture(gpu, shown),
            None => read_rgba_texture(gpu, &o.target),
        }
    }

    /// The ramp size of `output` with the software gamma path on, while
    /// it is plugged in and enabled.
    pub fn gamma_size(&self, output: &Output) -> Option<u32> {
        let o = self.get(output)?;
        (o.connected && o.enabled)
            .then_some(self.software_gamma)
            .flatten()
    }

    /// Sets the ramp `read_displayed_frame` applies (`None`: none).
    pub fn set_gamma(
        &mut self,
        output: &smithay::output::WeakOutput,
        ramp: Option<GammaRamp>,
    ) -> anyhow::Result<()> {
        let size = output.upgrade().and_then(|o| self.gamma_size(&o));
        let Some(o) = self.outputs.iter_mut().find(|o| *output == o.output) else {
            return Ok(());
        };
        if let Some(ramp) = &ramp {
            anyhow::ensure!(
                size == Some(ramp.size() as u32),
                "the output takes no ramp of {} entries",
                ramp.size()
            );
        }
        o.gamma = ramp;
        Ok(())
    }

    pub fn gamma_ramp(&self, output: &Output) -> Option<GammaRamp> {
        self.get(output)?.gamma.clone()
    }

    /// Changes the mode to the asked size (any size is a mode here) and
    /// refresh rate. Returns whether anything changed.
    pub fn set_mode(
        &mut self,
        gpu: &GpuDevice,
        output: &Output,
        request: ModeRequest,
    ) -> anyhow::Result<bool> {
        let Some(o) = self.get_mut(output) else {
            return Ok(false);
        };
        let (size, refresh_mhz) = match request {
            ModeRequest::Preferred => (
                o.spec.size,
                o.spec.refresh_mhz.unwrap_or(DEFAULT_REFRESH_MHZ),
            ),
            ModeRequest::Size {
                width,
                height,
                refresh_mhz,
            } => (
                (width, height),
                refresh_mhz.unwrap_or(o.spec.refresh_mhz.unwrap_or(DEFAULT_REFRESH_MHZ)),
            ),
        };
        check_size(gpu, size)?;
        let current = output.current_mode().map(|m| m.refresh as u32);
        if size == o.size && current == Some(refresh_mhz) {
            return Ok(false);
        }
        if size != o.size {
            let (target, view) = output_target(gpu, size);
            o.target = target;
            o.target_view = view;
            o.size = size;
            o.render_state.reset_damage();
            if let Some(ring) = &mut o.ring {
                *ring = Ring::new(gpu, size, ring.images.len());
            }
        }
        o.refresh = refresh_interval(refresh_mhz);
        let mode = Mode {
            size: (size.0 as i32, size.1 as i32).into(),
            refresh: refresh_mhz as i32,
        };
        o.output.change_current_state(Some(mode), None, None, None);
        Ok(true)
    }

    /// The modes `output` offers (`wlr-output-management`): the spec's,
    /// and the current one if it differs. Any other size may be asked for
    /// as a custom mode.
    pub fn modes(&self, output: &Output) -> Vec<Mode> {
        let Some(o) = self.get(output) else {
            return Vec::new();
        };
        let preferred = Mode {
            size: (o.spec.size.0 as i32, o.spec.size.1 as i32).into(),
            refresh: o.spec.refresh_mhz.unwrap_or(DEFAULT_REFRESH_MHZ) as i32,
        };
        let mut modes = vec![preferred];
        if let Some(current) = output.current_mode()
            && current != preferred
        {
            modes.push(current);
        }
        modes
    }

    /// Turns an output on or off: a global and frames, or neither. Returns
    /// whether anything changed.
    pub fn set_enabled(
        &mut self,
        display: &DisplayHandle,
        handle: &LoopHandle<'static, Limen>,
        output: &Output,
        enabled: bool,
    ) -> bool {
        let Some(o) = self.outputs.iter_mut().find(|o| &o.output == output) else {
            return false;
        };
        let changed = o.enabled != enabled;
        o.enabled = enabled;
        sync_global(o, display, handle);
        changed
    }

    /// The GPU device was replaced (`crate::gpu_loss`): new images on
    /// `gpu`, and nothing kept from the old device.
    pub fn replace_gpu(&mut self, gpu: &GpuDevice) {
        for o in &mut self.outputs {
            let (target, view) = output_target(gpu, o.size);
            o.target = target;
            o.target_view = view;
            o.render_state = OutputRenderState::default();
            if let Some(ring) = &mut o.ring {
                *ring = Ring::new(gpu, o.size, ring.images.len());
            }
        }
    }

    /// Makes the next frames paint in full and drops what the renderer
    /// keeps from earlier frames.
    pub fn forget_frames(&mut self) {
        for o in &mut self.outputs {
            o.render_state.forget();
        }
    }

    /// See [`super::Backend::trim`].
    pub fn trim(&mut self) {
        for o in &mut self.outputs {
            o.render_state.trim();
        }
    }
}

/// Gives an output its global while it is plugged in and enabled, and
/// takes it away (with its timer) otherwise.
fn sync_global(
    o: &mut HeadlessOutput,
    display: &DisplayHandle,
    handle: &LoopHandle<'static, Limen>,
) {
    let active = o.connected && o.enabled;
    if active && o.global.is_none() {
        o.global = Some(o.output.create_global::<Limen>(display));
    } else if !active {
        if let Some(global) = o.global.take() {
            crate::protocol::output::retire_global(display, handle, global);
        }
        if let Some(token) = o.timer.take() {
            handle.remove(token);
        }
    }
}

fn schedule(o: &mut HeadlessOutput, handle: &LoopHandle<'static, Limen>) {
    if o.timer.is_some() || !o.connected || !o.enabled || !o.powered {
        return;
    }
    let now = Instant::now();
    let deadline = match o.last_frame_at {
        Some(last) if last + o.refresh > now => last + o.refresh,
        _ => now,
    };
    let output = o.output.clone();
    let token = handle.insert_source(Timer::from_deadline(deadline), move |_, _, state| {
        crate::wakes::woke("output-frame");
        let Backend::Headless(backend) = &mut state.backend else {
            return TimeoutAction::Drop;
        };
        let Some(o) = backend.get_mut(&output) else {
            return TimeoutAction::Drop;
        };
        o.timer = None;
        if !o.powered {
            // Powered off since the frame was asked for.
            return TimeoutAction::Drop;
        }
        o.last_frame_at = Some(Instant::now());
        o.last_frame_due = Some(deadline);
        state.output_due(&output);
        TimeoutAction::Drop
    });
    match token {
        Ok(token) => o.timer = Some(token),
        Err(err) => tracing::error!("cannot insert the frame timer: {err}"),
    }
}

fn refresh_interval(refresh_mhz: u32) -> Duration {
    Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz.max(1)))
}

fn check_size(gpu: &GpuDevice, size: (u32, u32)) -> anyhow::Result<()> {
    anyhow::ensure!(size.0 > 0 && size.1 > 0, "the output size must not be zero");
    let max = gpu.device.limits().max_texture_dimension_2d;
    anyhow::ensure!(
        size.0 <= max && size.1 <= max,
        "the output size {}x{} exceeds the GPU limit of {max}",
        size.0,
        size.1
    );
    Ok(())
}

fn output_target(gpu: &GpuDevice, size: (u32, u32)) -> (wgpu::Texture, wgpu::TextureView) {
    let target = crate::render::accounting::texture(
        &gpu.device,
        crate::render::accounting::Kind::Output,
        "headless backend",
        "headless output",
        &wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: HEADLESS_FORMAT,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        },
    );
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    (target, view)
}

/// Monitors coming and going, for tests and the debug socket.
///
/// - [`Limen::headless_unplug`] and [`Limen::headless_plug`]: the first
///   output is unplugged (its `wl_output` global goes, no frames are made)
///   and plugged in again, with a new global and possibly another size, as
///   a monitor swapped on the same port (the same `Output`).
/// - [`Limen::headless_add_output`] and [`Limen::headless_remove_output`]:
///   a monitor plugged into a new port, and one unplugged for good; one
///   added again later is a new `Output` with the same name, as the DRM
///   backend makes on hotplug.
/// - [`Limen::headless_reconfigure`]: the spec of an output changes (a new
///   mode, scale, transform or position), as a user would set it.
impl Limen {
    /// Simulates a swapchain of `images` images on every headless output
    /// (see the module documentation).
    pub fn headless_swapchain(&mut self, images: usize) {
        let gpu = std::sync::Arc::clone(&self.renderer.gpu);
        if let Backend::Headless(b) = &mut self.backend {
            b.set_swapchain(&gpu, images);
            b.forget_frames();
        }
        self.mark_changed();
    }

    /// Gives every headless output a made-up cursor plane of `size`
    /// (`None`: takes them away), as a DRM CRTC's (see
    /// [`FakeCursorPlane`]); the next frames put the cursor there.
    pub fn headless_fake_cursor_plane(&mut self, size: Option<(u32, u32)>) {
        if let Backend::Headless(b) = &mut self.backend {
            b.set_fake_cursor_plane(size);
        }
        self.mark_changed();
    }

    pub fn headless_unplug(&mut self) {
        let Backend::Headless(b) = &mut self.backend else {
            return;
        };
        let Some(o) = b.outputs.first_mut() else {
            return;
        };
        if !o.connected {
            return;
        }
        o.connected = false;
        sync_global(o, &self.display_handle, &self.loop_handle);
        self.outputs_changed();
    }

    pub fn headless_plug(&mut self, size: (u32, u32)) {
        let gpu = std::sync::Arc::clone(&self.renderer.gpu);
        let Backend::Headless(b) = &mut self.backend else {
            return;
        };
        let Some(o) = b.outputs.first_mut() else {
            return;
        };
        if o.connected {
            return;
        }
        o.spec.size = size;
        let output = o.output.clone();
        o.connected = true;
        if let Err(err) = b.set_mode(&gpu, &output, ModeRequest::Preferred) {
            tracing::error!("plugging the output in: {err:#}");
        }
        let o = b.outputs.first_mut().unwrap();
        o.output.set_preferred(o.output.current_mode().unwrap());
        sync_global(o, &self.display_handle, &self.loop_handle);
        self.outputs_changed();
    }

    /// Powers the output named `name` off or on, as DPMS does: while off
    /// it stays in the layout (with its global, windows and layer surfaces)
    /// and makes no frames; back on, it draws its next frame in full. The
    /// path of `zwlr_output_power_management_v1` (`crate::output::power`):
    /// input powers it on again.
    pub fn headless_set_power(&mut self, name: &str, on: bool) -> anyhow::Result<()> {
        anyhow::ensure!(
            matches!(self.backend, Backend::Headless(_)),
            "only headless outputs can be powered off this way"
        );
        let output = self
            .scene
            .output_named(name)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no output named {name} in the layout"))?;
        anyhow::ensure!(
            self.set_output_power(&output, on, "a test"),
            "{name} cannot be powered {}",
            if on { "on" } else { "off" }
        );
        Ok(())
    }

    /// Turns the software gamma path on with ramps of `size` entries, or
    /// off (`None`): headless outputs then take `zwlr_gamma_control_v1`
    /// ramps and [`Limen::read_displayed_frame`] applies them. On with
    /// `LIMEN_TEST_HOOKS=1` (256 entries).
    pub fn headless_software_gamma(&mut self, size: Option<u32>) {
        if let Backend::Headless(b) = &mut self.backend {
            b.software_gamma = size.map(|s| s.clamp(2, crate::output::gamma::MAX_SIZE));
        }
    }

    /// Plugs in a new output; returns it.
    pub fn headless_add_output(&mut self, spec: OutputSpec) -> anyhow::Result<Output> {
        let gpu = std::sync::Arc::clone(&self.renderer.gpu);
        let Backend::Headless(b) = &mut self.backend else {
            anyhow::bail!("outputs can be added only to the headless backend");
        };
        let output = b.add(&gpu, spec)?;
        self.outputs_changed();
        Ok(output)
    }

    /// Unplugs the output named `name` for good.
    pub fn headless_remove_output(&mut self, name: &str) -> anyhow::Result<()> {
        let Backend::Headless(b) = &mut self.backend else {
            anyhow::bail!("outputs can be removed only from the headless backend");
        };
        let index = b
            .outputs
            .iter()
            .position(|o| o.output.name() == name)
            .ok_or_else(|| anyhow::anyhow!("no output named {name}"))?;
        let mut o = b.outputs.remove(index);
        o.connected = false;
        sync_global(&mut o, &self.display_handle, &self.loop_handle);
        self.outputs_changed();
        Ok(())
    }

    /// Gives the output named `name` a new spec (its name is kept): a new
    /// mode, scale, transform or position.
    pub fn headless_reconfigure(&mut self, name: &str, mut spec: OutputSpec) -> anyhow::Result<()> {
        let gpu = std::sync::Arc::clone(&self.renderer.gpu);
        let Backend::Headless(b) = &mut self.backend else {
            anyhow::bail!("only headless outputs can be reconfigured this way");
        };
        let default_scale = b.default_scale;
        let o = b
            .outputs
            .iter_mut()
            .find(|o| o.output.name() == name)
            .ok_or_else(|| anyhow::anyhow!("no output named {name}"))?;
        spec.name = Some(name.to_string());
        if spec.scale.is_none() {
            spec.scale = default_scale;
        }
        // Make, model and serial are the monitor's; they stay.
        spec.make = o.spec.make.clone();
        spec.model = o.spec.model.clone();
        spec.serial = o.spec.serial.clone();
        o.spec = spec;
        let output = o.output.clone();
        b.set_mode(&gpu, &output, ModeRequest::Preferred)?;
        if let Some(mode) = output.current_mode() {
            output.set_preferred(mode);
        }
        self.outputs_changed();
        Ok(())
    }
}
