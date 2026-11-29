//! The headless backend: one output that paints into an offscreen texture.
//!
//! Frames are produced on demand. Something that changes the picture asks for
//! a frame; a timer then fires at the next refresh slot of the virtual output
//! (never earlier than one refresh interval after the previous frame) and the
//! compositor renders, if the damage tracker finds that anything changed.
//!
//! Motion time comes from [`HeadlessClock`]: real time, or a manual clock
//! that only tests move ([`Limen::advance_clock`]), so that a scenario can
//! step an animation frame by frame and get the same pictures every run.
//! Input comes from tests through [`Limen::inject`]; see [`TestInput`].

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
    backend::Backend,
    input::InputEvent,
    render::{
        GpuDevice, OutputEncoding, RenderTarget,
        capture::{RgbaImage, read_rgba_texture},
        frame::OutputRenderState,
    },
};

/// The pixel format of the headless output: 8-bit sRGB, which is also what
/// a screenshot wants.
pub const HEADLESS_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8UnormSrgb;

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

    fn pointer_to(&mut self, x: f64, y: f64) {
        self.inject(InputEvent::PointerMotion { x, y });
    }

    fn button(&mut self, button: u32, pressed: bool) {
        self.inject(InputEvent::PointerButton { button, pressed });
    }
}

#[derive(Debug)]
pub struct HeadlessBackend {
    output: Output,
    output_global: GlobalId,
    clock: HeadlessClock,
    size: (u32, u32),
    refresh: Duration,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    render_state: OutputRenderState,
    timer: Option<RegistrationToken>,
    last_frame_at: Option<Instant>,
    sequence: u64,
    /// Tests unplug the output ([`Limen::headless_unplug`]): it then has no
    /// global and makes no frames.
    connected: bool,
}

impl HeadlessBackend {
    /// Creates the output and its global.
    ///
    /// `refresh_mhz` is the refresh rate of the virtual output in millihertz.
    pub fn new(
        gpu: &GpuDevice,
        display: &DisplayHandle,
        size: (u32, u32),
        refresh_mhz: u32,
        manual_clock: bool,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(size.0 > 0 && size.1 > 0, "the output size must not be zero");
        let max = gpu.device.limits().max_texture_dimension_2d;
        anyhow::ensure!(
            size.0 <= max && size.1 <= max,
            "the output size {}x{} exceeds the GPU limit of {max}",
            size.0,
            size.1
        );

        let output = Output::new(
            "HEADLESS-1".to_string(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "VictiDE".to_string(),
                model: "limen headless".to_string(),
            },
        );
        let mode = Mode {
            size: (size.0 as i32, size.1 as i32).into(),
            refresh: refresh_mhz as i32,
        };
        output.change_current_state(
            Some(mode),
            Some(Transform::Normal),
            Some(Scale::Integer(1)),
            Some((0, 0).into()),
        );
        output.set_preferred(mode);
        let output_global = output.create_global::<Limen>(display);

        let (target, target_view) = output_target(gpu, size);

        Ok(Self {
            output,
            output_global,
            clock: if manual_clock {
                HeadlessClock::Manual(Duration::ZERO)
            } else {
                HeadlessClock::Real(Instant::now())
            },
            size,
            refresh: Duration::from_secs_f64(1000.0 / f64::from(refresh_mhz.max(1))),
            target,
            target_view,
            render_state: OutputRenderState::default(),
            timer: None,
            last_frame_at: None,
            sequence: 0,
            connected: true,
        })
    }

    /// Frames shown so far; a frame is shown when it is submitted.
    pub fn frames_submitted(&self) -> u64 {
        self.sequence
    }

    pub fn connected(&self) -> bool {
        self.connected
    }

    pub fn output(&self) -> &Output {
        &self.output
    }

    pub fn output_global(&self) -> &GlobalId {
        &self.output_global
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

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The refresh interval of the virtual output.
    pub fn refresh(&self) -> Duration {
        self.refresh
    }

    pub fn frame_pending(&self) -> bool {
        self.timer.is_some()
    }

    pub fn schedule_frame(&mut self, handle: &LoopHandle<'static, Limen>) {
        if self.timer.is_some() || !self.connected {
            return;
        }
        let now = Instant::now();
        let deadline = match self.last_frame_at {
            Some(last) if last + self.refresh > now => last + self.refresh,
            _ => now,
        };
        let token = handle.insert_source(Timer::from_deadline(deadline), |_, _, state| {
            let Backend::Headless(backend) = &mut state.backend else {
                return TimeoutAction::Drop;
            };
            backend.timer = None;
            backend.last_frame_at = Some(Instant::now());
            state.output_due();
            TimeoutAction::Drop
        });
        match token {
            Ok(token) => self.timer = Some(token),
            Err(err) => tracing::error!("cannot insert the frame timer: {err}"),
        }
    }

    pub fn frame_parts(&mut self) -> (RenderTarget<'_>, &mut OutputRenderState) {
        (
            RenderTarget {
                view: &self.target_view,
                format: HEADLESS_FORMAT,
                size: self.size,
                encoding: OutputEncoding::default(),
            },
            &mut self.render_state,
        )
    }

    /// The frame is "shown" at once.
    pub fn frame_submitted(
        &mut self,
        mut feedback: OutputPresentationFeedback,
        time: Time<Monotonic>,
        refresh: Refresh,
    ) {
        self.sequence += 1;
        feedback.presented(
            time,
            refresh,
            self.sequence,
            wp_presentation_feedback::Kind::empty(),
        );
    }

    /// Reads the last rendered frame back from the GPU.
    pub fn read_last_frame(&self, gpu: &GpuDevice) -> anyhow::Result<RgbaImage> {
        read_rgba_texture(gpu, &self.target)
    }
}

fn output_target(gpu: &GpuDevice, size: (u32, u32)) -> (wgpu::Texture, wgpu::TextureView) {
    let target = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("headless output"),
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
    });
    let view = target.create_view(&wgpu::TextureViewDescriptor::default());
    (target, view)
}

/// Monitors coming and going, for tests: the one output is unplugged (its
/// `wl_output` global goes, no frames are made) and plugged in again, with a
/// new global and possibly another size, as a monitor swapped on the same
/// port. This is what the DRM backend's hotplug does to the output, plus the
/// global, which it keeps.
impl Limen {
    pub fn headless_unplug(&mut self) {
        let Backend::Headless(b) = &mut self.backend else {
            return;
        };
        if !b.connected {
            return;
        }
        b.connected = false;
        if let Some(token) = b.timer.take() {
            self.loop_handle.remove(token);
        }
        self.display_handle
            .remove_global::<Limen>(b.output_global.clone());
    }

    pub fn headless_plug(&mut self, size: (u32, u32)) {
        let gpu = &self.renderer.gpu;
        let Backend::Headless(b) = &mut self.backend else {
            return;
        };
        if b.connected {
            return;
        }
        if size != b.size {
            let (target, view) = output_target(gpu, size);
            b.target = target;
            b.target_view = view;
            b.size = size;
            let mode = Mode {
                size: (size.0 as i32, size.1 as i32).into(),
                refresh: b.output.current_mode().map_or(60_000, |m| m.refresh),
            };
            b.output.change_current_state(Some(mode), None, None, None);
            b.output.set_preferred(mode);
        }
        b.output_global = b.output.create_global::<Limen>(&self.display_handle);
        b.connected = true;
        let output = b.output.clone();
        self.scene.output_area = smithay::utils::Rectangle::new(
            output.current_location(),
            (size.0 as i32, size.1 as i32).into(),
        );
        smithay::desktop::layer_map_for_output(&output).arrange();
        self.mark_changed();
    }
}
