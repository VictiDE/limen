//! The wgpu instance, adapter and device.
//!
//! Device-loss recovery is not handled yet: a lost device is logged.

use anyhow::Context;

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
            // dmabuf import (`texture_from_dmabuf_fd`), where the driver has it.
            required_features: adapter.features() & wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF,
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
