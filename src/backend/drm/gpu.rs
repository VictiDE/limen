//! The GPU device of the DRM backend, and the raw Vulkan handles that
//! scan-out needs.
//!
//! wgpu cannot present to KMS. limen allocates the scan-out images itself
//! with raw Vulkan (`alloc.rs`) on the device wgpu renders with, so it needs
//! that device's `ash` handles and a few extensions:
//!
//! - `VK_KHR_external_memory_fd`, `VK_EXT_external_memory_dma_buf`,
//!   `VK_EXT_image_drm_format_modifier`: wgpu-hal enables them by itself
//!   when the device has them, and reports
//!   `Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF`;
//! - `VK_KHR_external_semaphore_fd` (sync files for `IN_FENCE_FD`): wgpu-hal
//!   does not, so the device is opened through
//!   `hal::vulkan::Adapter::open_with_callback`, which may add extensions;
//! - `VK_EXT_physical_device_drm` (a physical-device query, nothing to
//!   enable) tells which Vulkan device drives which DRM node.

use std::ffi::CStr;

use anyhow::Context;
use ash::{ext, khr, vk};
use wgpu::hal::api::Vulkan;

use crate::render::GpuDevice;

/// Major and minor numbers of a device's DRM nodes, from
/// `VK_EXT_physical_device_drm`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DrmNodes {
    pub primary: Option<(i64, i64)>,
    pub render: Option<(i64, i64)>,
}

impl DrmNodes {
    /// Whether `dev` (an `st_rdev`) is one of these nodes.
    pub fn contains(&self, dev: libc::dev_t) -> bool {
        let ids = (
            i64::from(libc::major(dev) as u32),
            i64::from(libc::minor(dev) as u32),
        );
        self.primary == Some(ids) || self.render == Some(ids)
    }
}

/// The DRM nodes of a wgpu adapter, if its driver says.
pub fn adapter_drm_nodes(adapter: &wgpu::Adapter) -> Option<DrmNodes> {
    // SAFETY: the guard is used only inside this function.
    let hal = unsafe { adapter.as_hal::<Vulkan>() }?;
    if !hal
        .physical_device_capabilities()
        .supports_extension(ext::physical_device_drm::NAME)
    {
        return None;
    }
    let instance = hal.shared_instance().raw_instance();
    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut props = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    // SAFETY: the physical device belongs to this instance; the extension
    // is supported, so the chained struct is valid.
    unsafe { instance.get_physical_device_properties2(hal.raw_physical_device(), &mut props) };
    Some(DrmNodes {
        primary: (drm.has_primary == vk::TRUE).then_some((drm.primary_major, drm.primary_minor)),
        render: (drm.has_render == vk::TRUE).then_some((drm.render_major, drm.render_minor)),
    })
}

/// Which adapter to take.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterChoice {
    /// The one that drives this DRM node (`st_rdev` of the card or render
    /// node); the first GPU if none says so.
    DrmNode(libc::dev_t),
    /// A CPU adapter (lavapipe), for tests.
    Software,
    /// The first GPU, for tests.
    Hardware,
}

/// Creates the GPU device for the DRM backend (and for the scan-out
/// tests): Vulkan only, the extensions for dmabuf export and sync files.
pub fn create_gpu(choice: AdapterChoice) -> anyhow::Result<GpuDevice> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle_from_env();
    descriptor.backends = wgpu::Backends::VULKAN;
    let instance = wgpu::Instance::new(descriptor);
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
    anyhow::ensure!(!adapters.is_empty(), "no Vulkan adapter found");
    let is_cpu = |a: &wgpu::Adapter| a.get_info().device_type == wgpu::DeviceType::Cpu;

    let adapter = match choice {
        AdapterChoice::DrmNode(dev) => {
            let matching = adapters
                .iter()
                .find(|a| adapter_drm_nodes(a).is_some_and(|n| n.contains(dev)));
            match matching {
                Some(a) => a.clone(),
                None => {
                    let fallback = adapters
                        .iter()
                        .find(|a| !is_cpu(a))
                        .context("no Vulkan GPU found")?;
                    tracing::warn!(
                        adapter = %fallback.get_info().name,
                        "no Vulkan device says it drives the DRM device \
                         (VK_EXT_physical_device_drm); taking the first GPU"
                    );
                    fallback.clone()
                }
            }
        }
        AdapterChoice::Software => adapters
            .iter()
            .find(|a| is_cpu(a))
            .context("no software Vulkan adapter (lavapipe) found")?
            .clone(),
        AdapterChoice::Hardware => adapters
            .iter()
            .find(|a| !is_cpu(a))
            .context("no Vulkan GPU found")?
            .clone(),
    };
    let info = adapter.get_info();
    tracing::info!(
        adapter = %info.name,
        driver = %info.driver,
        driver_info = %info.driver_info,
        kind = ?info.device_type,
        drm_nodes = ?adapter_drm_nodes(&adapter),
        "using GPU"
    );

    let mut features = wgpu::Features::empty();
    if adapter
        .features()
        .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF)
    {
        features |= wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF;
    }
    let limits = wgpu::Limits::default().using_resolution(adapter.limits());
    let memory_hints = wgpu::MemoryHints::default();

    let open = {
        // SAFETY: the guard lives only for this block.
        let hal = unsafe { adapter.as_hal::<Vulkan>() }.context("not a Vulkan adapter")?;
        let extra: Vec<&'static CStr> = [khr::external_semaphore_fd::NAME]
            .into_iter()
            .filter(|e| hal.physical_device_capabilities().supports_extension(e))
            .collect();
        let callback = Box::new(
            move |args: wgpu::hal::vulkan::CreateDeviceCallbackArgs<'_, '_, '_>| {
                for e in extra {
                    if !args.extensions.contains(&e) {
                        args.extensions.push(e);
                    }
                }
            },
        );
        // SAFETY: the callback only adds extensions the device supports.
        unsafe { hal.open_with_callback(features, &limits, &memory_hints, Some(callback)) }
            .context("opening the Vulkan device")?
    };
    // SAFETY: `open` was created from this adapter with these features and
    // limits.
    let (device, queue) = unsafe {
        adapter.create_device_from_hal::<Vulkan>(
            open,
            &wgpu::DeviceDescriptor {
                label: Some("limen"),
                required_features: features,
                required_limits: limits,
                memory_hints,
                ..Default::default()
            },
        )
    }
    .context("creating the GPU device")?;

    device.on_uncaptured_error(std::sync::Arc::new(|error| {
        tracing::error!("GPU error: {error}");
    }));
    device.set_device_lost_callback(|reason, message| {
        tracing::error!(?reason, "GPU device lost: {message}");
    });
    Ok(GpuDevice {
        instance,
        adapter,
        device,
        queue,
        info,
    })
}

/// Raw Vulkan handles of a wgpu device, and the extension functions
/// scan-out uses.
#[derive(Clone)]
pub struct VulkanCtx {
    pub instance: ash::Instance,
    pub device: ash::Device,
    pub physical: vk::PhysicalDevice,
    pub memory_fd: khr::external_memory_fd::Device,
    pub modifiers: ext::image_drm_format_modifier::Device,
    /// `None` without `VK_KHR_external_semaphore_fd`.
    pub semaphore_fd: Option<khr::external_semaphore_fd::Device>,
    /// The device can import dmabufs (`texture_from_dmabuf_fd`).
    pub dmabuf_import: bool,
    pub drm_nodes: Option<DrmNodes>,
    /// Keeps the Vulkan device alive as long as these handles.
    wgpu_device: wgpu::Device,
}

impl std::fmt::Debug for VulkanCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VulkanCtx")
            .field("physical", &self.physical)
            .field("semaphore_fd", &self.semaphore_fd.is_some())
            .field("dmabuf_import", &self.dmabuf_import)
            .field("drm_nodes", &self.drm_nodes)
            .finish_non_exhaustive()
    }
}

impl VulkanCtx {
    pub fn new(gpu: &GpuDevice) -> anyhow::Result<Self> {
        // SAFETY: handles are cloned out; `wgpu_device` keeps them valid.
        let hal = unsafe { gpu.device.as_hal::<Vulkan>() }.context("not a Vulkan device")?;
        let enabled = hal.enabled_device_extensions();
        for needed in [
            khr::external_memory_fd::NAME,
            ext::external_memory_dma_buf::NAME,
            ext::image_drm_format_modifier::NAME,
        ] {
            anyhow::ensure!(
                enabled.contains(&needed),
                "the Vulkan device cannot export dmabufs: {} is not enabled",
                needed.to_string_lossy()
            );
        }
        let instance = hal.shared_instance().raw_instance().clone();
        let device = hal.raw_device().clone();
        let semaphore_fd = enabled
            .contains(&khr::external_semaphore_fd::NAME)
            .then(|| khr::external_semaphore_fd::Device::new(&instance, &device));
        Ok(Self {
            memory_fd: khr::external_memory_fd::Device::new(&instance, &device),
            modifiers: ext::image_drm_format_modifier::Device::new(&instance, &device),
            semaphore_fd,
            physical: hal.raw_physical_device(),
            dmabuf_import: gpu
                .device
                .features()
                .contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF),
            drm_nodes: adapter_drm_nodes(&gpu.adapter),
            instance,
            device,
            wgpu_device: gpu.device.clone(),
        })
    }

    pub fn wgpu_device(&self) -> &wgpu::Device {
        &self.wgpu_device
    }
}
