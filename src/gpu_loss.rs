//! A lost GPU device: the session goes on, and a new device takes over.
//!
//! A device is lost when the GPU resets (an NVIDIA Xid, a hung shader, a
//! reset at resume) or its driver fails; wgpu then drops every submission
//! and panics in `Device::poll`. limen notices it
//! (`render::device::GpuDevice::is_lost`: the device-lost callback, a poll
//! that failed) and, after the dispatch that noticed:
//!
//! - renders nothing with the lost device: every output still runs its
//!   frames without drawing (a tick of [`TICK`] while the device is
//!   lost), so frame callbacks and presentation feedback keep flowing and
//!   clients never stall; buffers waiting for the GPU go back to their
//!   clients at once (the GPU will never read them again);
//! - makes a new device and everything that lives on it: the renderer
//!   (pipelines, the dmabuf importer), the backend's images (headless
//!   targets; DRM scan-out buffers, each output with a modeset; the nested
//!   backend's Vulkan surfaces and swapchains, or its shm staging buffer),
//!   the cursor images, the capture pipelines; every
//!   output paints its next frame in full, and each surface's buffer is
//!   imported again from what the surface holds (shm contents, dmabufs) at
//!   its next draw. Clients are told nothing.
//! - tries at most [`MAX_ATTEMPTS`] times, waiting longer between tries; a
//!   device lost again within [`STABLE`] of the last recovery counts as the
//!   same trouble. Then it gives up and says so: the session keeps running
//!   (input, clients, the lock) without drawing.
//!
//! See `docs/gpu-errors.md`.

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use calloop::{
    RegistrationToken,
    timer::{TimeoutAction, Timer},
};

use crate::{Limen, render::Renderer};

/// New devices tried for one loss (and for losses in quick succession).
pub const MAX_ATTEMPTS: u32 = 5;
/// The wait before the second try; each next one waits twice as long.
const FIRST_RETRY: Duration = Duration::from_millis(250);
/// A device that lasted this long after a recovery starts the count again.
const STABLE: Duration = Duration::from_secs(60);
/// While no device draws: how often every output runs a frame (without
/// drawing) for the frame callbacks.
const TICK: Duration = Duration::from_millis(16);

/// Where recovery from a lost device stands.
#[derive(Debug, Default)]
pub struct GpuRecovery {
    /// Tries since the trouble began.
    pub attempts: u32,
    /// Devices replaced so far.
    pub recoveries: u64,
    /// No more tries: the session goes on without drawing.
    pub given_up: bool,
    /// Test hook: this many of the next device creations fail.
    pub fail_next: u32,
    last_recovery: Option<Instant>,
    retry: Option<RegistrationToken>,
    tick: Option<RegistrationToken>,
}

impl Limen {
    /// Called after every dispatch: when the device is lost, frames go on
    /// without drawing and a new device is tried (at once the first time).
    pub(crate) fn gpu_loss_check(&mut self) {
        if !self.renderer.gpu.is_lost() {
            return;
        }
        self.gpu_tick_start();
        let r = &mut self.gpu_recovery;
        if r.retry.is_some() || r.given_up {
            return;
        }
        if r.attempts == 0 || r.last_recovery.is_some_and(|t| t.elapsed() > STABLE) {
            r.attempts = 0;
            tracing::error!(
                adapter = %self.renderer.gpu.info.name,
                "the GPU device is lost; making a new one (the session goes on)"
            );
        }
        // Their buffers go back to the clients now.
        self.renderer.retirement.collect(&self.renderer.gpu);
        self.gpu_try_recover();
    }

    fn gpu_try_recover(&mut self) {
        let r = &mut self.gpu_recovery;
        if r.attempts >= MAX_ATTEMPTS {
            r.given_up = true;
            tracing::error!(
                attempts = r.attempts,
                "GIVING UP on the GPU: no new device works. The session keeps running \
                 without drawing; restart limen to draw again"
            );
            return;
        }
        r.attempts += 1;
        let attempt = r.attempts;
        match self.gpu_replace() {
            Ok(()) => {
                let r = &mut self.gpu_recovery;
                r.recoveries += 1;
                r.last_recovery = Some(Instant::now());
                tracing::warn!(
                    attempt,
                    adapter = %self.renderer.gpu.info.name,
                    "the GPU device was replaced; drawing again"
                );
                self.mark_changed();
            }
            Err(err) => {
                let wait = FIRST_RETRY * 2u32.saturating_pow(attempt - 1);
                tracing::error!(
                    attempt,
                    "making a new GPU device failed: {err:#}; next try in {wait:?}"
                );
                let token =
                    self.loop_handle
                        .insert_source(Timer::from_duration(wait), |_, _, state| {
                            crate::wakes::woke("gpu-recovery");
                            state.gpu_recovery.retry = None;
                            state.gpu_try_recover();
                            TimeoutAction::Drop
                        });
                match token {
                    Ok(token) => self.gpu_recovery.retry = Some(token),
                    Err(err) => {
                        tracing::error!("cannot insert the GPU recovery timer: {err}");
                        self.gpu_recovery.given_up = true;
                    }
                }
            }
        }
    }

    /// A new device, and everything that lives on one made again on it.
    fn gpu_replace(&mut self) -> anyhow::Result<()> {
        if self.gpu_recovery.fail_next > 0 {
            self.gpu_recovery.fail_next -= 1;
            anyhow::bail!("test hook: the new device fails too");
        }
        let old = Arc::clone(&self.renderer.gpu);
        let gpu = self.backend.recreate_gpu(&old)?;
        let mut renderer = Renderer::new(gpu, self.renderer.dmabuf.is_some());
        renderer.material.high_contrast = self.renderer.material.high_contrast;
        renderer.material.watch.budget = self.renderer.material.watch.budget;
        renderer.max_blur_sigma = self.renderer.max_blur_sigma;
        renderer.verify_damage = self.renderer.verify_damage;
        renderer.gpu_errors = std::mem::take(&mut self.renderer.gpu_errors);
        let old_renderer = std::mem::replace(&mut self.renderer, renderer);
        // Window animation shaders: made again on the new device.
        let sources = old_renderer.effects.sources();
        // Window shaders (`protocol::wm::effects`) too.
        let window_sources = old_renderer.effects.window_sources();
        // Client material shaders too, but those drawn in the last frame.
        let programs = old_renderer.material.program_sources();
        let suspects = std::mem::take(&mut self.materials.last_drawn);
        // Clients' masks (version 7): their fields, made into textures again.
        let masks = old_renderer.material.mask_fields();
        // Buffers the old renderer still held for the GPU go back now.
        drop(old_renderer);
        self.effects_device_replaced(sources);
        self.window_shaders_device_replaced(window_sources);
        self.material_shaders_device_replaced(programs, suspects);
        self.masks_device_replaced(masks);
        self.clients.cursor.forget_uploads();
        self.capture_device_replaced();
        self.screen_colour_device_replaced();
        self.backend.forget_frames();
        Ok(())
    }

    /// While the device is lost: every output runs a frame (without
    /// drawing) every [`TICK`], so that clients get their frame callbacks.
    fn gpu_tick_start(&mut self) {
        if self.gpu_recovery.tick.is_some() {
            return;
        }
        let token = self
            .loop_handle
            .insert_source(Timer::from_duration(TICK), |_, _, state| {
                crate::wakes::woke("gpu-lost-tick");
                if !state.renderer.gpu.is_lost() {
                    state.gpu_recovery.tick = None;
                    return TimeoutAction::Drop;
                }
                for output in state.scene.outputs().to_vec() {
                    state.output_due(&output);
                }
                TimeoutAction::ToDuration(TICK)
            });
        match token {
            Ok(token) => self.gpu_recovery.tick = Some(token),
            Err(err) => tracing::error!("cannot insert the frame tick: {err}"),
        }
    }
}
