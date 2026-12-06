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
//! A lost device (a GPU reset, a driver crash, a hung shader) is noted
//! ([`GpuDevice::is_lost`]: the device-lost callback, a poll that failed, a
//! test hook) and never a panic: wgpu 30 panics in `Device::poll` on a lost
//! device, so every poll goes through [`GpuDevice::poll`] or
//! [`wait_for_gpu`], which catch it. The compositor then renders nothing
//! with it and makes a new device (`crate::gpu_loss`, `docs/gpu-errors.md`).
//!
//! No wait for the GPU is unbounded, so that a stuck GPU or driver cannot
//! freeze the compositor forever: device creation
//! ([`GpuDevice::new_headless_bounded`], [`create_bounded`]), the frame
//! readbacks (`capture`, `backend::drm::readback`), the DRM backend's
//! waits before a commit and at exit, the sync-file semaphore's teardown
//! and the wait for the GPU's last work when the device is dropped each
//! have a timeout and an error path ([`wait_for_gpu`]).
//!
//! # Threads
//!
//! A device may be used from several threads at once (tests share one
//! among all compositors of a process, see `crate::Options::gpu`). wgpu
//! keeps Vulkan's external-synchronisation rules for what it does itself;
//! limen's own Vulkan calls through wgpu-hal only create, bind and destroy
//! objects they made themselves (images, memory, semaphores), query the
//! physical device, or record into command encoders wgpu hands out one at
//! a time, none of which needs a lock. The exception is the queue:
//! wgpu-hal keeps semaphores staged for signalling on the queue and adds
//! them to the next submission, whichever thread makes it, so every
//! submission limen makes holds [`GpuDevice::submission_lock`] (see
//! [`GpuDevice::submit`]) and a semaphore is staged only under it
//! (`backend::drm::sync`). limen never calls `vkQueueSubmit`,
//! `vkQueueWaitIdle` or `vkDeviceWaitIdle` itself.

use std::{
    ffi::CStr,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use ash::vk;
use wgpu::hal::{api::Vulkan, vulkan as hal_vk};

/// How long any wait for the GPU to finish submitted work may take. A
/// frame takes milliseconds; this is for a GPU or driver that stopped.
pub const GPU_WAIT: Duration = Duration::from_secs(10);

/// How long creating the device may take before limen gives up on it.
pub const DEVICE_CREATION: Duration = Duration::from_secs(60);

/// The size of the memory blocks wgpu's allocator (gpu-allocator) places
/// textures and buffers in: 16 MiB, then 32 MiB from the second block of a
/// memory type on; host blocks (the staging of uploads) half of that.
/// wgpu's default (`MemoryHints::Performance`) takes blocks of 128 MiB,
/// growing to 256, and host blocks of 64, the first of each kept for the
/// device's life: after the glass ladder and dark outputs were trimmed,
/// most of that was free space (164 MiB of it at rest in the two-output
/// walk of `docs/memory.md`). Allocations larger than a block get one of
/// their own, of their size, given back when they go.
///
/// Not smaller: wgpu stages every `write_texture` (a shm surface's upload)
/// in a host allocation of its own, and one larger than a host block is a
/// `vkAllocateMemory` of its own each time. With 4 MiB blocks a full
/// 1440p shm frame (14.7 MB) cost 14 to 18 ms of CPU against 3.6 to 5
/// with wgpu's default; with these blocks 3.9 to 6.5 (lavapipe, the perf
/// bench's `video-1440` painted in full, 2026-12-06). An upload larger than
/// 16 MiB (a whole 4K shm frame) still gets its own.
pub const MEMORY_HINTS: wgpu::MemoryHints = wgpu::MemoryHints::Manual {
    suballocated_device_memory_block_size: (16 << 20)..(32 << 20),
};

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
    /// Held around every submission limen makes on this device.
    submission: Mutex<()>,
    /// GPU errors that no error scope caught (see `render::errors`).
    uncaptured: std::sync::Arc<AtomicU64>,
    /// Unique among the devices of this process: what a texture was made
    /// on (a device made after a loss has another).
    pub id: u64,
    /// The device is lost: nothing it does takes effect any more.
    lost: std::sync::Arc<AtomicBool>,
    /// Test hook: the next submission finds the device lost.
    lose_on_submit: AtomicBool,
    /// GPU memory outside wgpu's allocator (`render::accounting`).
    pub external: std::sync::Arc<super::accounting::ExternalMemory>,
}

/// Ids of devices ([`GpuDevice::id`]).
static NEXT_DEVICE: AtomicU64 = AtomicU64::new(1);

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
            // dmabuf import (`texture_from_dmabuf_fd`), where the driver has
            // it; timestamps for benchmarks (`render::profile`).
            required_features: adapter.features()
                & (wgpu::Features::VULKAN_EXTERNAL_MEMORY_DMA_BUF
                    | wgpu::Features::TIMESTAMP_QUERY),
            required_limits: wgpu::Limits::default().using_resolution(adapter.limits()),
            memory_hints: MEMORY_HINTS,
            ..Default::default()
        };
        let (device, queue, extras) = open_device(&adapter, &descriptor)?;

        // Errors outside every error scope (limen catches its frames in
        // scopes of their own, `render::errors`): counted, the first logged
        // loudly, later ones once per power of two. Tests that start limen
        // as a process make them fatal.
        let uncaptured = std::sync::Arc::new(AtomicU64::new(0));
        let counter = std::sync::Arc::clone(&uncaptured);
        let fatal = super::errors::fatal_from_env();
        device.on_uncaptured_error(std::sync::Arc::new(move |error| {
            let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
            if fatal {
                panic!("uncaptured GPU error (LIMEN_GPU_ERRORS_FATAL): {error}");
            }
            if n == 1 {
                tracing::error!("GPU ERROR (uncaptured, the first): {error}");
            } else if n.is_power_of_two() {
                tracing::error!(total = n, "uncaptured GPU error: {error}");
            }
        }));
        let lost = std::sync::Arc::new(AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&lost);
        device.set_device_lost_callback(move |reason, message| {
            // Also when the device is dropped at exit, which is no news.
            if !flag.swap(true, Ordering::AcqRel) && reason != wgpu::DeviceLostReason::Destroyed {
                tracing::error!(?reason, "GPU device lost: {message}");
            }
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
            submission: Mutex::new(()),
            uncaptured,
            id: NEXT_DEVICE.fetch_add(1, Ordering::Relaxed),
            lost,
            lose_on_submit: AtomicBool::new(false),
            external: Default::default(),
        })
    }

    /// The wgpu-hal Vulkan device, for calls wgpu does not make.
    ///
    /// # Safety
    ///
    /// The caller must not destroy anything wgpu owns through it, and must
    /// keep Vulkan's external synchronisation rules: other threads may use
    /// the device at the same time (see the module documentation), so only
    /// objects the caller made itself may be used without a lock, and
    /// nothing may touch the queue but [`Self::submit`].
    pub unsafe fn hal_device(&self) -> impl std::ops::Deref<Target = hal_vk::Device> + '_ {
        // SAFETY: the device was created on the Vulkan backend (the only
        // backend limen enables), so the downcast succeeds; the caller keeps
        // the rules above.
        unsafe { self.device.as_hal::<Vulkan>() }.expect("the device runs on Vulkan")
    }

    /// Submits `buffers` to the queue, holding [`Self::submission_lock`].
    /// Every submission limen makes goes through here.
    pub fn submit<I: IntoIterator<Item = wgpu::CommandBuffer>>(
        &self,
        buffers: I,
    ) -> wgpu::SubmissionIndex {
        let _submitting = self.submission_lock();
        if self.lose_on_submit.swap(false, Ordering::Relaxed) {
            self.lose("test hook: the device is lost at this submission");
        }
        // On a lost device wgpu drops the submission (its error goes to
        // the device-lost callback, not to an error scope).
        self.queue.submit(buffers)
    }

    /// Whether the device is lost (see the module documentation).
    pub fn is_lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Polls for finished work without waiting. False when the device is
    /// lost (also if it was found lost now): nothing it was given will
    /// ever finish.
    pub fn poll(&self) -> bool {
        if self.is_lost() {
            return false;
        }
        match guarded(|| self.device.poll(wgpu::PollType::Poll)) {
            Ok(Ok(_)) => true,
            Ok(Err(err)) => {
                tracing::warn!("polling the GPU: {err}");
                true
            }
            Err(panic) => {
                self.mark_lost(&format!("polling the GPU failed: {panic}"));
                false
            }
        }
    }

    /// Test hook: the device is lost now (`Device::destroy`, which wgpu
    /// treats as a loss).
    pub fn lose_for_test(&self) {
        self.lose("test hook: the device is lost now");
    }

    /// Test hook: the next [`Self::submit`] finds the device lost.
    pub fn lose_on_next_submit(&self) {
        self.lose_on_submit.store(true, Ordering::Relaxed);
    }

    fn lose(&self, why: &str) {
        self.device.destroy();
        self.mark_lost(why);
    }

    fn mark_lost(&self, why: &str) {
        if !self.lost.swap(true, Ordering::AcqRel) {
            tracing::error!("GPU device lost: {why}");
        }
    }

    /// How many GPU errors no error scope caught so far (tests require none).
    pub fn uncaptured_errors(&self) -> u64 {
        self.uncaptured.load(Ordering::Relaxed)
    }

    /// Held while limen submits to the queue, or calls something that may
    /// (`Queue::on_submitted_work_done` flushes pending writes). wgpu-hal
    /// adds the semaphores staged on its queue to the next submission
    /// whichever thread makes it, so a caller that stages one holds this
    /// from the staging to its own `Queue::submit`, and no other thread's
    /// submission can take the semaphore. Not reentrant: do not call
    /// [`Self::submit`] while holding it.
    ///
    /// `Queue::submit` runs completed-work callbacks (`on_submitted_work_done`,
    /// `map_async`) before it returns, so they run under this lock:
    /// a callback must never submit or take this lock (it would
    /// deadlock); limen's only store atomics, mutexes of their own, or send
    /// on channels.
    pub fn submission_lock(&self) -> MutexGuard<'_, ()> {
        // The guarded data is `()`: a thread that panicked while holding
        // the lock left nothing half-done.
        self.submission.lock().unwrap_or_else(|e| e.into_inner())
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

/// Runs `create` (which opens a device) on a helper thread and waits at
/// most [`DEVICE_CREATION`] for it. Driver calls cannot be interrupted, but
/// the caller gets an error instead of blocking forever; a device that
/// comes later is dropped by the helper.
pub fn create_bounded(
    create: impl FnOnce() -> anyhow::Result<GpuDevice> + Send + 'static,
) -> anyhow::Result<GpuDevice> {
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("gpu device creation".into())
        .spawn(move || {
            let _ = sender.send(create());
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

/// Waits at most `timeout` for `submission` on `device` (all submitted
/// work if `None`) to finish. A lost device is an error, not a panic.
pub fn wait_for_gpu(
    device: &wgpu::Device,
    submission: Option<wgpu::SubmissionIndex>,
    timeout: Duration,
) -> anyhow::Result<()> {
    // wgpu panics on a device error in `poll` (a lost device); make it an
    // error. (The device-lost callback has marked the device lost then.)
    let result = guarded(|| {
        device.poll(wgpu::PollType::Wait {
            submission_index: submission,
            timeout: Some(timeout),
        })
    });
    match result {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(wgpu::PollError::Timeout)) => anyhow::bail!(
            "the GPU did not finish its work within {:.1}s",
            timeout.as_secs_f32()
        ),
        Ok(Err(err)) => Err(err).context("waiting for the GPU"),
        Err(panic) => anyhow::bail!("waiting for the GPU failed (the device is lost: {panic})"),
    }
}

/// Runs `f`, turning a panic into an error with its message: wgpu 30
/// panics (`handle_error_fatal`) where a device error leaves it no result,
/// as in `Device::poll` on a lost device.
pub fn guarded<R>(f: impl FnOnce() -> R) -> Result<R, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|payload| {
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| (*s).to_string()))
            .unwrap_or_else(|| "a panic without a message".to_string())
    })
}

impl GpuDevice {
    /// [`Self::new_headless`], bounded by [`create_bounded`].
    pub fn new_headless_bounded(software: bool) -> anyhow::Result<Self> {
        create_bounded(move || Self::new_headless(software))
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
        wait_for_gpu(&self.device, submission, timeout)
    }
}

impl Drop for GpuDevice {
    /// Dropping the queue makes wgpu wait for the GPU without a bound
    /// (`vkQueueWaitIdle`). Wait with a bound first; if the GPU does not
    /// finish (or the device is lost), keep the queue and the device alive
    /// instead: leaking them is better than freezing at shutdown.
    fn drop(&mut self) {
        if self.is_lost() {
            // Its queue's teardown may wait on a device that will never
            // answer; leaked once per loss (bounded, see `crate::gpu_loss`).
            tracing::debug!("leaking a lost GPU device");
            std::mem::forget(self.queue.clone());
            std::mem::forget(self.device.clone());
            return;
        }
        if let Err(err) = self.wait_idle(GPU_WAIT) {
            tracing::error!("{err:#}; leaking the GPU device instead of waiting for it");
            std::mem::forget(self.queue.clone());
            std::mem::forget(self.device.clone());
        }
    }
}

impl GpuDevice {
    /// limen's own GPU objects and their memory, and the allocator's
    /// blocks (the debug state's `gpu.objects`): what limen holds, told
    /// apart from what the driver keeps (found in a soak run). Object
    /// counts and bytes come from wgpu's counters; `allocated` is what
    /// limen's objects take of the allocator's blocks, `reserved` the
    /// blocks themselves (memory the driver was asked for). Imported
    /// dmabufs are the clients' memory and not in these bytes.
    pub fn objects_json(&self) -> serde_json::Value {
        let hal = self.device.get_internal_counters().hal;
        let report = self.device.generate_allocator_report();
        // No count of textures: wgpu-hal 30's Vulkan device takes one off
        // at every destroyed texture but adds one only for some (its
        // `add_raw_texture`), so the count falls below zero by itself (by
        // about 4.5 a window manager restart); their bytes are counted at
        // both ends.
        serde_json::json!({
            "texture_views": hal.texture_views.read(),
            "buffers": hal.buffers.read(),
            "bind_groups": hal.bind_groups.read(),
            "samplers": hal.samplers.read(),
            "render_pipelines": hal.render_pipelines.read(),
            "shader_modules": hal.shader_modules.read(),
            "command_encoders": hal.command_encoders.read(),
            "fences": hal.fences.read(),
            "texture_bytes": hal.texture_memory.read(),
            "buffer_bytes": hal.buffer_memory.read(),
            "memory_allocations": hal.memory_allocations.read(),
            "allocated_bytes": report.as_ref().map(|r| r.total_allocated_bytes),
            "reserved_bytes": report.as_ref().map(|r| r.total_reserved_bytes),
            "blocks": report.as_ref().map(|r| r.blocks.len()),
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_panic_in_a_guarded_call_is_an_error_with_its_message() {
        assert_eq!(super::guarded(|| 7), Ok(7));
        let err =
            super::guarded(|| -> u32 { panic!("Error in Device::poll: Parent device is lost") })
                .unwrap_err();
        assert!(err.contains("device is lost"), "{err}");
    }
}
