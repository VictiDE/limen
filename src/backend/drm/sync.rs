//! Sync files: a fence that KMS waits on (`IN_FENCE_FD`) before it scans
//! out a buffer the GPU may still be drawing.
//!
//! The fence comes from a binary `VkSemaphore` created exportable as a
//! sync file (`VK_KHR_external_semaphore_fd`, `SYNC_FD`). wgpu-hal can add a
//! semaphore to the signal list of its next submission
//! (`hal::vulkan::Queue::add_signal_semaphore`); limen stages it right
//! before the frame's last `Queue::submit` and exports it with
//! `vkGetSemaphoreFdKHR` after ([`SyncFdExporter::submit`]). A semaphore
//! signal covers all work submitted to the queue before it, so the fence
//! signals when the whole frame is drawn. Exporting a sync file resets the
//! semaphore (copy transference), so one semaphore serves every frame.
//!
//! wgpu-hal hands a staged semaphore to the next submission on the queue,
//! made by whichever thread: staging and submitting happen under the
//! device's submission lock (`GpuDevice::submission_lock`), which every
//! submission limen makes holds, so the semaphore lands in the frame's own
//! submission even when other threads use the device (tests do).
//!
//! When the driver cannot export sync files, limen waits on the CPU for
//! the submission before committing.

use std::{
    os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd},
    time::Duration,
};

use anyhow::Context;
use ash::vk;
use wgpu::hal::api::Vulkan;

use super::gpu::VulkanCtx;
use crate::render::{
    GpuDevice,
    device::{GPU_WAIT, wait_for_gpu},
};

/// A binary semaphore that can be exported as a sync file.
fn create_semaphore(ctx: &VulkanCtx) -> anyhow::Result<vk::Semaphore> {
    let mut export = vk::ExportSemaphoreCreateInfo::default()
        .handle_types(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let info = vk::SemaphoreCreateInfo::default().push_next(&mut export);
    // SAFETY: valid create info; destroyed by its exporter.
    unsafe { ctx.device.create_semaphore(&info, None) }.context("vkCreateSemaphore")
}

/// When the fences of a sync file signalled (`CLOCK_MONOTONIC`, the
/// kernel's stamp, `SYNC_IOC_FILE_INFO`): the moment the GPU finished the
/// frame it covers. `None` if it has not signalled (or the kernel does not
/// say).
pub fn signal_time(fd: BorrowedFd<'_>) -> Option<Duration> {
    /// `struct sync_fence_info` from `<linux/sync_file.h>`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct FenceInfo {
        obj_name: [u8; 32],
        driver_name: [u8; 32],
        status: i32,
        flags: u32,
        timestamp_ns: u64,
    }
    let empty = || SyncFileInfo {
        name: [0; 32],
        status: 0,
        flags: 0,
        num_fences: 0,
        pad: 0,
        sync_fence_info: 0,
    };
    let mut info = empty();
    // SAFETY: a valid sync_file_info for the kernel to fill (num_fences 0
    // asks for the count only).
    if unsafe { libc::ioctl(fd.as_raw_fd(), SYNC_IOC_FILE_INFO as _, &mut info) } != 0 {
        return None;
    }
    let count = info.num_fences.min(64) as usize;
    if count == 0 {
        return None;
    }
    let mut fences = vec![
        FenceInfo {
            obj_name: [0; 32],
            driver_name: [0; 32],
            status: 0,
            flags: 0,
            timestamp_ns: 0,
        };
        count
    ];
    let mut info = SyncFileInfo {
        num_fences: count as u32,
        sync_fence_info: fences.as_mut_ptr() as u64,
        ..empty()
    };
    // SAFETY: `sync_fence_info` points at `num_fences` entries the kernel
    // fills; they outlive the call.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), SYNC_IOC_FILE_INFO as _, &mut info) };
    if r != 0 || info.status != 1 {
        return None;
    }
    fences
        .iter()
        .filter(|f| f.status == 1)
        .map(|f| f.timestamp_ns)
        .max()
        .filter(|ns| *ns > 0)
        .map(Duration::from_nanos)
}

/// Whether the device can export a binary semaphore as a sync file.
pub fn can_export_sync_fd(ctx: &VulkanCtx) -> bool {
    if ctx.semaphore_fd.is_none() {
        return false;
    }
    let info = vk::PhysicalDeviceExternalSemaphoreInfo::default()
        .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
    let mut props = vk::ExternalSemaphoreProperties::default();
    // SAFETY: plain query (core in Vulkan 1.1).
    unsafe {
        ctx.instance
            .get_physical_device_external_semaphore_properties(ctx.physical, &info, &mut props)
    };
    props
        .external_semaphore_features
        .contains(vk::ExternalSemaphoreFeatureFlags::EXPORTABLE)
}

/// One exportable semaphore.
pub struct SyncFdExporter {
    ctx: VulkanCtx,
    semaphore: vk::Semaphore,
    /// The last submission that signals the semaphore: it must be done
    /// before the semaphore is destroyed.
    last_signal: Option<wgpu::SubmissionIndex>,
    /// Test hook: the next export fails.
    fail_next_export: bool,
    /// Semaphores replaced after a failed export.
    pub renewals: u64,
}

impl std::fmt::Debug for SyncFdExporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncFdExporter")
            .field("semaphore", &self.semaphore)
            .finish_non_exhaustive()
    }
}

impl SyncFdExporter {
    pub fn new(ctx: &VulkanCtx) -> anyhow::Result<Self> {
        anyhow::ensure!(
            can_export_sync_fd(ctx),
            "the Vulkan device cannot export semaphores as sync files"
        );
        Ok(Self {
            ctx: ctx.clone(),
            semaphore: create_semaphore(ctx)?,
            last_signal: None,
            fail_next_export: false,
            renewals: 0,
        })
    }

    /// Test hook: the next export fails (as `vkGetSemaphoreFdKHR` can, out
    /// of fds or memory).
    pub fn fail_next_export(&mut self) {
        self.fail_next_export = true;
    }

    /// After a failed export the semaphore keeps its pending signal (only
    /// an export waits on it); signalling it again would be undefined
    /// (VUID-vkQueueSubmit-pSignalSemaphores-00067). It is
    /// replaced: the old one destroyed once its signal is done (waited for
    /// at most `GPU_WAIT`, else leaked), a new one made.
    fn renew(&mut self) -> anyhow::Result<()> {
        let fresh = create_semaphore(&self.ctx)?;
        let old = std::mem::replace(&mut self.semaphore, fresh);
        self.renewals += 1;
        match self.last_signal.take() {
            Some(index) => match wait_for_gpu(self.ctx.wgpu_device(), Some(index), GPU_WAIT) {
                // SAFETY: its last signal is done; nothing else uses it.
                Ok(()) => unsafe { self.ctx.device.destroy_semaphore(old, None) },
                Err(e) => tracing::error!("{e:#}; leaking the old sync file semaphore"),
            },
            // SAFETY: never signalled.
            None => unsafe { self.ctx.device.destroy_semaphore(old, None) },
        }
        Ok(())
    }

    /// Submits `buffers` with the semaphore in the submission's signal list
    /// and returns the submission and its sync file: a fence that signals
    /// when this submission and everything submitted before it is done.
    /// The sync file is `Ok(None)` when there is none to wait for (the
    /// submission did not take the semaphore, or the driver says it is
    /// signalled already). `gpu` must be the device the exporter was made
    /// for.
    pub fn submit<I: IntoIterator<Item = wgpu::CommandBuffer>>(
        &mut self,
        gpu: &GpuDevice,
        buffers: I,
    ) -> (wgpu::SubmissionIndex, anyhow::Result<Option<OwnedFd>>) {
        debug_assert!(
            &gpu.device == self.ctx.wgpu_device(),
            "a sync file exporter used with another device"
        );
        let (index, taken) = {
            // No other submission of limen's between staging and our own:
            // it would take the semaphore (see the module documentation).
            let _submitting = gpu.submission_lock();
            // SAFETY: the guard is used only here; the semaphore lives as
            // long as `self` and is unsignalled (it was exported after its
            // last signal, or never used).
            let hal = unsafe { gpu.queue.as_hal::<Vulkan>() };
            if let Some(hal) = &hal {
                hal.add_signal_semaphore(self.semaphore, None);
            }
            let index = gpu.queue.submit(buffers);
            // Still staged if the submission failed: take it off the list.
            let taken = hal.is_some_and(|hal| !hal.remove_signal_semaphore(self.semaphore));
            (index, taken)
        };
        if !taken {
            return (index, Ok(None));
        }
        self.last_signal = Some(index.clone());
        let exported = if std::mem::take(&mut self.fail_next_export) {
            Err(anyhow::anyhow!("test hook: the export fails"))
        } else {
            self.export()
        };
        if let Err(e) = &exported {
            tracing::warn!("exporting a sync file failed ({e:#}); the semaphore is replaced");
            if let Err(e) = self.renew() {
                tracing::error!("cannot make a new sync file semaphore: {e:#}");
            }
        }
        (index, exported)
    }

    /// The sync file of the semaphore's pending signal.
    fn export(&self) -> anyhow::Result<Option<OwnedFd>> {
        let fns = self.ctx.semaphore_fd.as_ref().expect("checked in new");
        let info = vk::SemaphoreGetFdInfoKHR::default()
            .semaphore(self.semaphore)
            .handle_type(vk::ExternalSemaphoreHandleTypeFlags::SYNC_FD);
        // SAFETY: the semaphore has a pending signal operation (the
        // submission that took it), as SYNC_FD export requires; only this
        // exporter uses it.
        let fd = unsafe { fns.get_semaphore_fd(&info) }.context("vkGetSemaphoreFdKHR")?;
        if fd < 0 {
            // -1 means "already signalled" for sync files.
            return Ok(None);
        }
        // SAFETY: a new fd we own.
        Ok(Some(unsafe { OwnedFd::from_raw_fd(fd) }))
    }
}

impl Drop for SyncFdExporter {
    /// Destroys the semaphore once the last submission that signals it is
    /// done, waiting at most `GPU_WAIT`; leaks it if the GPU does not
    /// finish. (Not `vkDeviceWaitIdle`: that has no bound, and needs every
    /// queue of the device to be left alone by other threads meanwhile.)
    fn drop(&mut self) {
        if let Some(index) = self.last_signal.take()
            && let Err(e) = wait_for_gpu(self.ctx.wgpu_device(), Some(index), GPU_WAIT)
        {
            tracing::error!("{e:#}; leaking the sync file semaphore instead of destroying it");
            return;
        }
        // SAFETY: no submission that uses the semaphore is pending.
        unsafe { self.ctx.device.destroy_semaphore(self.semaphore, None) };
    }
}

/// `struct sync_file_info` from `<linux/sync_file.h>`.
#[repr(C)]
struct SyncFileInfo {
    name: [u8; 32],
    status: i32,
    flags: u32,
    num_fences: u32,
    pad: u32,
    sync_fence_info: u64,
}

/// `SYNC_IOC_FILE_INFO = _IOWR('>', 4, struct sync_file_info)`.
const SYNC_IOC_FILE_INFO: libc::c_ulong = (3 << 30) | (56 << 16) | (0x3e << 8) | 4;

/// What the kernel says about a sync file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncFileStatus {
    /// The timeline's driver name.
    pub name: String,
    /// 1 signalled, 0 active, negative an error.
    pub status: i32,
    pub fences: u32,
}

/// Asks the kernel about a sync file (fails with ENOTTY if `fd` is not one).
pub fn sync_file_status(fd: BorrowedFd<'_>) -> std::io::Result<SyncFileStatus> {
    const _: () = assert!(std::mem::size_of::<SyncFileInfo>() == 56);
    let mut info = SyncFileInfo {
        name: [0; 32],
        status: 0,
        flags: 0,
        num_fences: 0,
        pad: 0,
        sync_fence_info: 0,
    };
    // SAFETY: the ioctl fills `info`, whose layout matches the kernel's.
    let r = unsafe { libc::ioctl(fd.as_raw_fd(), SYNC_IOC_FILE_INFO as _, &mut info) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let end = info.name.iter().position(|&b| b == 0).unwrap_or(32);
    Ok(SyncFileStatus {
        name: String::from_utf8_lossy(&info.name[..end]).into_owned(),
        status: info.status,
        fences: info.num_fences,
    })
}

/// Waits until a sync file signals (it becomes readable). Returns false on
/// timeout.
pub fn wait_sync_file(fd: BorrowedFd<'_>, timeout: Duration) -> std::io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd: fd.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let ms = timeout.as_millis().min(i32::MAX as u128) as i32;
    loop {
        // SAFETY: one valid pollfd.
        let r = unsafe { libc::poll(&mut pfd, 1, ms) };
        if r < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        return Ok(r > 0 && pfd.revents & libc::POLLIN != 0);
    }
}
