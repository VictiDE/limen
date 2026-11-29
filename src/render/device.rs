//! The wgpu instance, adapter and device.
//!
//! Device-loss recovery is not handled yet: a lost device is logged.
//!
//! No wait for the GPU is unbounded, so that a stuck GPU or driver cannot
//! freeze the compositor forever: device creation
//! ([`GpuDevice::new_headless_bounded`]), the frame readback in `capture`
//! and the wait for the GPU's last work when the device is dropped each
//! have a timeout and an error path.

use std::time::Duration;

use anyhow::Context;

/// How long any wait for the GPU to finish submitted work may take. A
/// frame takes milliseconds; this is for a GPU or driver that stopped.
pub const GPU_WAIT: Duration = Duration::from_secs(10);

/// How long creating the device may take before limen gives up on it.
pub const DEVICE_CREATION: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub struct GpuDevice {
    pub instance: wgpu::Instance,
    pub adapter: wgpu::Adapter,
    pub device: wgpu::Device,
    pub queue: wgpu::Queue,
    pub info: wgpu::AdapterInfo,
}

impl GpuDevice {
    /// Creates a device without any surface. `software` asks for a CPU
    /// adapter (lavapipe); otherwise the high-performance adapter is taken.
    /// `VK_ICD_FILENAMES` limits what the Vulkan loader offers at all.
    pub fn new_headless(software: bool) -> anyhow::Result<Self> {
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
        descriptor.backends = wgpu::Backends::VULKAN;
        let instance = wgpu::Instance::new(descriptor);

        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            force_fallback_adapter: software,
            compatible_surface: None,
            ..Default::default()
        }))
        .with_context(|| {
            if software {
                "no software Vulkan adapter (lavapipe) found"
            } else {
                "no Vulkan adapter found"
            }
        })?;
        let info = adapter.get_info();
        tracing::info!(
            adapter = %info.name,
            driver = %info.driver,
            driver_info = %info.driver_info,
            kind = ?info.device_type,
            "using GPU"
        );

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("limen"),
            required_features: wgpu::Features::empty(),
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .context("creating the GPU device")?;

        device.on_uncaptured_error(std::sync::Arc::new(|error| {
            tracing::error!("GPU error: {error}");
        }));
        device.set_device_lost_callback(|reason, message| {
            tracing::error!(?reason, "GPU device lost: {message}");
        });

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            info,
        })
    }
}

impl GpuDevice {
    /// [`Self::new_headless`] on a helper thread; the caller waits at most
    /// [`DEVICE_CREATION`]. Driver calls cannot be interrupted, but the
    /// caller gets an error instead of blocking forever; a device that
    /// comes later is dropped by the helper.
    pub fn new_headless_bounded(software: bool) -> anyhow::Result<Self> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("gpu device creation".into())
            .spawn(move || {
                let _ = sender.send(Self::new_headless(software));
            })
            .context("starting the GPU device creation thread")?;
        match receiver.recv_timeout(DEVICE_CREATION) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => anyhow::bail!(
                "creating the GPU device did not finish within {}s (the driver is stuck)",
                DEVICE_CREATION.as_secs()
            ),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                anyhow::bail!("creating the GPU device panicked")
            }
        }
    }

    /// Waits at most `timeout` for all submitted work to finish.
    pub fn wait_idle(&self, timeout: Duration) -> anyhow::Result<()> {
        self.wait_for(None, timeout)
    }

    /// Waits at most `timeout` for `submission` (all submitted work if
    /// `None`) to finish.
    pub fn wait_for(
        &self,
        submission: Option<wgpu::SubmissionIndex>,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        // wgpu panics on a device error in `poll` (a lost device); make it
        // an error.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.device.poll(wgpu::PollType::Wait {
                submission_index: submission,
                timeout: Some(timeout),
            })
        }));
        match result {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(wgpu::PollError::Timeout)) => anyhow::bail!(
                "the GPU did not finish its work within {:.1}s",
                timeout.as_secs_f32()
            ),
            Ok(Err(err)) => Err(err).context("waiting for the GPU"),
            Err(_) => anyhow::bail!("waiting for the GPU failed (the device is lost)"),
        }
    }
}

impl Drop for GpuDevice {
    /// Dropping the queue makes wgpu wait for the GPU without a bound
    /// (`vkQueueWaitIdle`). Wait with a bound first; if the GPU does not
    /// finish (or the device is lost), keep the queue and the device alive
    /// instead: leaking them is better than freezing at shutdown.
    fn drop(&mut self) {
        if let Err(err) = self.wait_idle(GPU_WAIT) {
            tracing::error!("{err:#}; leaking the GPU device instead of waiting for it");
            std::mem::forget(self.queue.clone());
            std::mem::forget(self.device.clone());
        }
    }
}
