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
//!   does not; `render::device` adds it through
//!   `hal::vulkan::Adapter::open_with_callback`;
//! - `VK_EXT_physical_device_drm` (a physical-device query, nothing to
//!   enable) tells which Vulkan device drives which DRM node.

use anyhow::Context;
use ash::{ext, khr, vk};
use wgpu::hal::api::Vulkan;

use crate::render::{
    GpuDevice,
    device::{DrmNodes, adapter_drm_nodes, create_bounded},
};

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

/// Creates the GPU device for the DRM backend (and for the scan-out tests):
/// Vulkan only, opened like the headless device (`GpuDevice::from_adapter`)
/// on the adapter `choice` names. Gives up after `DEVICE_CREATION`
/// (`render::device::create_bounded`).
pub fn create_gpu(choice: AdapterChoice) -> anyhow::Result<GpuDevice> {
    create_bounded(move || open_gpu(choice))
}

fn open_gpu(choice: AdapterChoice) -> anyhow::Result<GpuDevice> {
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
    GpuDevice::from_adapter(instance, adapter)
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
    /// The queue family wgpu submits to.
    pub queue_family: u32,
    /// Where scan-out images go between frames: `VK_QUEUE_FAMILY_FOREIGN_EXT`
    /// (KMS is no Vulkan queue), or `VK_QUEUE_FAMILY_EXTERNAL` without
    /// `VK_EXT_queue_family_foreign`.
    pub foreign_family: u32,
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
            drm_nodes: gpu.drm,
            queue_family: hal.queue_family_index(),
            foreign_family: if gpu.foreign_queue_family {
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            },
            instance,
            device,
            wgpu_device: gpu.device.clone(),
        })
    }

    pub fn wgpu_device(&self) -> &wgpu::Device {
        &self.wgpu_device
    }
}
