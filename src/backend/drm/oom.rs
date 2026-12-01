//! Scan-out buffers the card has no memory for (`docs/gpu-errors.md`, "The
//! card out of memory"): what the DRM backend frees before trying again,
//! and when it tries again an output that stayed without buffers.
//!
//! Making an output's buffers (`alloc::allocate_vulkan`, `allocate_gbm`, the
//! framebuffers of `kms::add_framebuffer`) can fail because the card's
//! memory is full: a game holds it, or the GPU's own images of limen (the
//! glass captures of every output) take what is left. Before, such an
//! output was left undriven until the next rescan of the outputs (a
//! hotplug, a mode change): dark for good on a machine where nothing is
//! plugged in. Now:
//!
//! - an allocation refused for memory ([`is_out_of_memory`]) is tried once
//!   more after limen let go of what it can make again ([`with_memory_freed`];
//!   the backend frees every output's glass images and polls the device, so
//!   that what was dropped is destroyed);
//! - an output still without buffers for memory is tried again later, with
//!   back-off ([`MemoryRetry`], [`RETRY_AFTER`]), until it is driven or no
//!   longer wants a pipe.
//!
//! **Not proven on hardware**: no card was run out of memory for this (the
//! one at hand is a desktop's; filling it froze a game during a soak run).
//! The retry logic is tested in isolation (`tests` below), with made-up
//! errors of each kind the allocators return.

use std::time::Duration;

use ash::vk;

/// The waits before trying again an output left without buffers for
/// memory; the last one repeats.
pub const RETRY_AFTER: [Duration; 5] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
    Duration::from_secs(10),
    Duration::from_secs(30),
];

/// Whether making scan-out buffers failed because memory ran out: a Vulkan
/// `ERROR_OUT_OF_DEVICE_MEMORY` or `ERROR_OUT_OF_HOST_MEMORY`, wgpu-hal's
/// `DeviceError::OutOfMemory` (a dmabuf import), or `ENOMEM` from GBM or
/// the kernel (`ADDFB2`), anywhere in the error's chain.
pub fn is_out_of_memory(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        if let Some(result) = cause.downcast_ref::<vk::Result>() {
            return matches!(
                *result,
                vk::Result::ERROR_OUT_OF_DEVICE_MEMORY | vk::Result::ERROR_OUT_OF_HOST_MEMORY
            );
        }
        if let Some(e) = cause.downcast_ref::<wgpu::hal::DeviceError>() {
            return matches!(e, wgpu::hal::DeviceError::OutOfMemory);
        }
        if let Some(e) = cause.downcast_ref::<std::io::Error>() {
            return e.raw_os_error() == Some(libc::ENOMEM)
                || e.kind() == std::io::ErrorKind::OutOfMemory;
        }
        false
    })
}

/// Runs `attempt`; if it failed for memory, `free` lets go of what can be
/// made again and `attempt` runs once more. Any other error is returned at
/// once, without freeing anything.
pub fn with_memory_freed<C, T>(
    context: &mut C,
    mut attempt: impl FnMut(&mut C) -> anyhow::Result<T>,
    free: impl FnOnce(&mut C),
) -> anyhow::Result<T> {
    match attempt(context) {
        Err(e) if is_out_of_memory(&e) => {
            tracing::warn!(
                "no memory for scan-out buffers ({e:#}): freeing what can be made again"
            );
            free(context);
            attempt(context)
        }
        other => other,
    }
}

/// The error of an output for which no format and allocator gave buffers
/// (`errors`, one line each): it keeps the first refusal for memory in its
/// chain, if there was one, so that [`is_out_of_memory`] still says so.
pub fn no_buffers(errors: &[String], memory_error: Option<anyhow::Error>) -> anyhow::Error {
    let what = format!("no scan-out buffers: {}", errors.join("; "));
    match memory_error {
        Some(e) => e.context(what),
        None => anyhow::anyhow!(what),
    }
}

/// When to try again the outputs left without buffers for memory: the
/// waits of [`RETRY_AFTER`] in turn, from the first again once one was
/// driven.
#[derive(Debug, Default, Clone)]
pub struct MemoryRetry {
    tries: usize,
}

impl MemoryRetry {
    /// The wait before the next try (and counts it).
    pub fn next_wait(&mut self) -> Duration {
        let wait = RETRY_AFTER[self.tries.min(RETRY_AFTER.len() - 1)];
        self.tries += 1;
        wait
    }

    /// The outputs have memory again: the next episode starts with the
    /// shortest wait.
    pub fn reset(&mut self) {
        self.tries = 0;
    }

    /// How many tries were scheduled in this episode.
    pub fn tries(&self) -> usize {
        self.tries
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, io};

    use anyhow::Context;

    use super::*;

    fn vk_error(result: vk::Result) -> anyhow::Error {
        Err::<(), _>(result)
            .context("vkAllocateMemory")
            .unwrap_err()
    }

    #[test]
    fn memory_errors_of_every_allocator_are_told_apart() {
        assert!(is_out_of_memory(&vk_error(
            vk::Result::ERROR_OUT_OF_DEVICE_MEMORY
        )));
        assert!(is_out_of_memory(&vk_error(
            vk::Result::ERROR_OUT_OF_HOST_MEMORY
        )));
        assert!(!is_out_of_memory(&vk_error(
            vk::Result::ERROR_INITIALIZATION_FAILED
        )));
        let gbm = Err::<(), _>(io::Error::from_raw_os_error(libc::ENOMEM))
            .context("gbm_bo_create")
            .unwrap_err();
        assert!(is_out_of_memory(&gbm));
        let addfb = Err::<(), _>(io::Error::from_raw_os_error(libc::EINVAL))
            .context("ADDFB2")
            .unwrap_err();
        assert!(!is_out_of_memory(&addfb));
        let import = anyhow::Error::new(wgpu::hal::DeviceError::OutOfMemory)
            .context("importing the dmabuf into Vulkan")
            .context("allocating a scan-out image");
        assert!(is_out_of_memory(&import));
        let lost = anyhow::Error::new(wgpu::hal::DeviceError::Lost);
        assert!(!is_out_of_memory(&lost));
        assert!(!is_out_of_memory(&anyhow::anyhow!(
            "no modifier to allocate with"
        )));
    }

    #[test]
    fn a_memory_error_frees_and_tries_once_more() {
        let mut tries = 0;
        let freed = Cell::new(0);
        let result = with_memory_freed(
            &mut tries,
            |tries| {
                *tries += 1;
                if *tries == 1 {
                    Err(vk_error(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY))
                } else {
                    Ok("buffers")
                }
            },
            |_| freed.set(freed.get() + 1),
        );
        assert_eq!(result.unwrap(), "buffers");
        assert_eq!((tries, freed.get()), (2, 1));
    }

    #[test]
    fn success_or_another_error_frees_nothing() {
        let freed = Cell::new(false);
        let ok = with_memory_freed(&mut (), |_| Ok(1), |_| freed.set(true));
        assert_eq!(ok.unwrap(), 1);
        let mut tries = 0;
        let err = with_memory_freed(
            &mut tries,
            |tries| -> anyhow::Result<()> {
                *tries += 1;
                Err(vk_error(vk::Result::ERROR_FORMAT_NOT_SUPPORTED))
            },
            |_| freed.set(true),
        );
        assert!(err.is_err());
        assert_eq!(tries, 1);
        assert!(!freed.get());
    }

    #[test]
    fn still_no_memory_after_freeing_is_the_error_given_back() {
        let mut tries = 0;
        let err = with_memory_freed(
            &mut tries,
            |tries| -> anyhow::Result<()> {
                *tries += 1;
                Err(io::Error::from_raw_os_error(libc::ENOMEM)).context("gbm_bo_create")
            },
            |_| {},
        )
        .unwrap_err();
        assert_eq!(tries, 2, "tried once more, not again and again");
        assert!(is_out_of_memory(&err));
    }

    #[test]
    fn an_output_without_buffers_says_whether_memory_was_short() {
        let errors = vec![
            "XR30 Vulkan: vkAllocateMemory: ERROR_OUT_OF_DEVICE_MEMORY".to_string(),
            "XR24 Gbm: ADDFB2: Invalid argument".to_string(),
        ];
        let short = no_buffers(
            &errors,
            Some(vk_error(vk::Result::ERROR_OUT_OF_DEVICE_MEMORY)),
        );
        assert!(is_out_of_memory(&short));
        assert!(format!("{short:#}").contains("ADDFB2: Invalid argument"));
        assert!(!is_out_of_memory(&no_buffers(&errors[1..], None)));
    }

    #[test]
    fn retries_back_off_and_start_over_once_driven() {
        let mut retry = MemoryRetry::default();
        let waits: Vec<u64> = (0..7).map(|_| retry.next_wait().as_secs()).collect();
        assert_eq!(waits, [1, 2, 5, 10, 30, 30, 30]);
        assert_eq!(retry.tries(), 7);
        retry.reset();
        assert_eq!(retry.next_wait(), Duration::from_secs(1));
    }
}
