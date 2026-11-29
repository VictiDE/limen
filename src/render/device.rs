//! The wgpu instance, adapter and device.
//!
//! The device is opened through wgpu-hal (`open_with_callback`) so that limen
//! can enable Vulkan extensions wgpu does not ask for itself:
//! `VK_EXT_queue_family_foreign`, for handing client dmabufs back and forth
//! between the client's driver and ours (see `render::dmabuf`), and
//! `VK_KHR_external_semaphore_fd`, for the sync files the DRM backend hands
//! KMS (see `backend::drm::sync`). The DRM nodes
//! of the device come from `VK_EXT_physical_device_drm`; a device without
//! them (lavapipe) cannot take part in dmabuf sharing.
//!
//! Device-loss recovery is not handled yet: a lost device is logged.
//!
//! No wait for the GPU is unbounded, so that a stuck GPU or driver cannot
//! freeze the compositor forever: device creation
//! ([`GpuDevice::new_headless_bounded`]), the frame readback in `capture`
//! and the wait for the GPU's last work when the device is dropped each
//! have a timeout and an error path.

use std::time::Duration;

use std::ffi::CStr;

use anyhow::Context;
use ash::vk;
use wgpu::hal::{api::Vulkan, vulkan as hal_vk};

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
    /// The DRM device nodes of the GPU, if the driver names them.
    pub drm: Option<DrmNodes>,
    /// `VK_EXT_queue_family_foreign` is enabled: ownership of external
    /// images moves to and from `VK_QUEUE_FAMILY_FOREIGN_EXT`; otherwise
    /// `VK_QUEUE_FAMILY_EXTERNAL` is used.
    pub foreign_queue_family: bool,
}

/// `major:minor` numbers of a GPU's DRM nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DrmNodes {
    pub primary: Option<(u32, u32)>,
    pub render: Option<(u32, u32)>,
}

impl DrmNodes {
    /// Whether `dev` (an `st_rdev`) is one of these nodes.
    pub fn contains(&self, dev: libc::dev_t) -> bool {
        let ids = (libc::major(dev) as u32, libc::minor(dev) as u32);
        self.primary == Some(ids) || self.render == Some(ids)
    }

    /// The render node, as a device number (`dev_t`).
    pub fn render_dev(&self) -> Option<libc::dev_t> {
        self.render
            .map(|(major, minor)| libc::makedev(major, minor))
    }

    /// The render node's path in `/dev/dri`.
    pub fn render_path(&self) -> Option<std::path::PathBuf> {
        // Render nodes are /dev/dri/renderD<minor>; the minor number is the
        // name, by the kernel's convention.
        self.render
            .map(|(_, minor)| format!("/dev/dri/renderD{minor}").into())
    }
}

/// Extensions limen enables when the device supports them.
const OPTIONAL_EXTENSIONS: &[&CStr] = &[
    ash::ext::queue_family_foreign::NAME,
    ash::khr::external_semaphore_fd::NAME,
];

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
        Self::from_adapter(instance, adapter)
    }

    /// Opens a device on `adapter` (the DRM backend picks the adapter that
    /// drives its card).
    pub fn from_adapter(instance: wgpu::Instance, adapter: wgpu::Adapter) -> anyhow::Result<Self> {
        let info = adapter.get_info();
        tracing::info!(
            adapter = %info.name,
            driver = %info.driver,
            driver_info = %info.driver_info,
            kind = ?info.device_type,
            "using GPU"
        );

        let descriptor = wgpu::DeviceDescriptor {
            label: Some("limen"),
            // dmabuf import (`texture_from_dmabuf_fd`), where the driver has it.
            required_features: adapter.features() & wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF,
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            ..Default::default()
        };
        let (device, queue, extras) = open_device(&adapter, &descriptor)?;

        device.on_uncaptured_error(std::sync::Arc::new(|error| {
            tracing::error!("GPU error: {error}");
        }));
        device.set_device_lost_callback(|reason, message| {
            tracing::error!(?reason, "GPU device lost: {message}");
        });
        tracing::info!(drm = ?extras.drm, foreign_queue_family = extras.foreign, "GPU device opened");

        Ok(Self {
            instance,
            adapter,
            device,
            queue,
            info,
            drm: extras.drm,
            foreign_queue_family: extras.foreign,
        })
    }

    /// The wgpu-hal Vulkan device, for calls wgpu does not make.
    ///
    /// # Safety
    ///
    /// The caller must not destroy anything wgpu owns through it, and must
    /// keep Vulkan's external synchronisation rules (limen calls Vulkan from
    /// one thread only).
    pub unsafe fn hal_device(&self) -> impl std::ops::Deref<Target = hal_vk::Device> + '_ {
        // SAFETY: the device was created on the Vulkan backend (the only
        // backend limen enables), so the downcast succeeds; the caller keeps
        // the rules above.
        unsafe { self.device.as_hal::<Vulkan>() }.expect("the device runs on Vulkan")
    }
}

struct DeviceExtras {
    drm: Option<DrmNodes>,
    foreign: bool,
}

/// Opens the device through wgpu-hal with the optional extensions added.
fn open_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> anyhow::Result<(wgpu::Device, wgpu::Queue, DeviceExtras)> {
    // SAFETY: the adapter is a Vulkan adapter (only that backend is
    // enabled); nothing is destroyed through the hal handle.
    let hal_adapter =
        unsafe { adapter.as_hal::<Vulkan>() }.context("the adapter is not a Vulkan adapter")?;
    let capabilities = hal_adapter.physical_device_capabilities();
    let extra: Vec<&'static CStr> = OPTIONAL_EXTENSIONS
        .iter()
        .copied()
        .filter(|name| capabilities.supports_extension(name))
        .collect();
    let foreign = extra.contains(&ash::ext::queue_family_foreign::NAME);
    let drm = if capabilities.supports_extension(ash::ext::physical_device_drm::NAME) {
        drm_nodes(&hal_adapter)
    } else {
        None
    };

    let callback = {
        let extra = extra.clone();
        Box::new(move |args: hal_vk::CreateDeviceCallbackArgs<'_, '_, '_>| {
            for name in extra {
                if !args.extensions.contains(&name) {
                    args.extensions.push(name);
                }
            }
        })
    };
    // SAFETY: the callback only adds extensions the physical device
    // supports; the features and limits are the ones `descriptor` asks for.
    let open = unsafe {
        hal_adapter.open_with_callback(
            descriptor.required_features,
            &descriptor.required_limits,
            &descriptor.memory_hints,
            Some(callback),
        )
    }
    .map_err(|e| anyhow::anyhow!("opening the Vulkan device: {e}"))?;
    drop(hal_adapter);
    // SAFETY: `open` was created from this adapter's hal adapter with the
    // features `descriptor` asks for.
    let (device, queue) = unsafe { adapter.create_device_from_hal(open, descriptor) }
        .context("creating the GPU device")?;
    Ok((device, queue, DeviceExtras { drm, foreign }))
}

/// The DRM nodes of an adapter, if its driver names them.
pub fn adapter_drm_nodes(adapter: &wgpu::Adapter) -> Option<DrmNodes> {
    // SAFETY: only queries are made through the hal adapter.
    let hal_adapter = unsafe { adapter.as_hal::<Vulkan>() }?;
    if !hal_adapter
        .physical_device_capabilities()
        .supports_extension(ash::ext::physical_device_drm::NAME)
    {
        return None;
    }
    drm_nodes(&hal_adapter)
}

/// Reads `VkPhysicalDeviceDrmPropertiesEXT`.
fn drm_nodes(adapter: &hal_vk::Adapter) -> Option<DrmNodes> {
    let instance = adapter.shared_instance().raw_instance();
    let mut drm = vk::PhysicalDeviceDrmPropertiesEXT::default();
    let mut properties = vk::PhysicalDeviceProperties2::default().push_next(&mut drm);
    // SAFETY: the physical device belongs to this instance and supports
    // VK_EXT_physical_device_drm, so the structure may be chained.
    unsafe {
        instance.get_physical_device_properties2(adapter.raw_physical_device(), &mut properties)
    };
    let node = |has: vk::Bool32, major: i64, minor: i64| {
        (has == vk::TRUE).then_some((major as u32, minor as u32))
    };
    let nodes = DrmNodes {
        primary: node(drm.has_primary, drm.primary_major, drm.primary_minor),
        render: node(drm.has_render, drm.render_major, drm.render_minor),
    };
    (nodes.primary.is_some() || nodes.render.is_some()).then_some(nodes)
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
