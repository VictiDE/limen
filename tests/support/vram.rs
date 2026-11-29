//! Creating GPU devices in tests while other processes hold the GPU's
//! video memory.
//!
//! Every Vulkan device on NVIDIA takes about 200 MiB up front and the GPU
//! fits about 37 of them across all processes; other test runs share the
//! machine. Past that, device creation fails with "Not enough memory left"
//! (sometimes "Parent device is lost"). Tests wait for memory to come back,
//! with a growing pause between tries, and then fail with a message that
//! says what happened. The compositor itself never retries.
//!
//! Also used by the stub client (`tools/stub-client`).

#![allow(dead_code)]

use std::time::{Duration, Instant};

/// How long a test process waits for video memory before it gives up on a
/// device. Shorter than the watchdog's limit (90 s).
pub const PATIENCE: Duration = Duration::from_secs(60);

/// Whether a device-creation error says the GPU's memory is full.
pub fn is_out_of_memory(message: &str) -> bool {
    let message = message.to_lowercase();
    [
        "not enough memory",
        "out of memory",
        "out_of_device_memory",
        "out_of_host_memory",
        "outofmemory",
        // What vkCreateDevice says on NVIDIA when the memory is full.
        "parent device is lost",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

/// Calls `create` until it succeeds, fails for another reason, or video
/// memory stayed full for `patience`. `what` names the device in messages.
pub fn retry_while_out_of_memory<T, E: std::fmt::Display>(
    what: &str,
    patience: Duration,
    mut create: impl FnMut() -> Result<T, E>,
) -> Result<T, String> {
    let start = Instant::now();
    let mut pause = Duration::from_millis(500);
    loop {
        let message = match create() {
            Ok(value) => return Ok(value),
            Err(err) => format!("{err:#}"),
        };
        if !is_out_of_memory(&message) {
            return Err(message);
        }
        if start.elapsed() + pause > patience {
            return Err(format!(
                "OUT OF VIDEO MEMORY: {what}: the GPU had no memory for another device for {}s \
                 (other processes hold it): {message}",
                start.elapsed().as_secs()
            ));
        }
        eprintln!("{what}: out of video memory ({message}); trying again in {pause:?}");
        std::thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_secs(8));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn out_of_memory_errors_are_retried_and_others_are_not() {
        assert!(is_out_of_memory(
            "opening the Vulkan device: Not enough memory left."
        ));
        assert!(!is_out_of_memory("no Vulkan adapter found"));
        let mut tries = 0;
        let result = retry_while_out_of_memory("a test device", Duration::from_secs(5), || {
            tries += 1;
            if tries < 3 {
                Err("Not enough memory left.")
            } else {
                Ok(tries)
            }
        });
        assert_eq!(result, Ok(3));
        let result: Result<(), String> =
            retry_while_out_of_memory("a test device", Duration::from_secs(5), || {
                Err("no Vulkan adapter found")
            });
        assert_eq!(result, Err("no Vulkan adapter found".to_string()));
        let result: Result<(), String> =
            retry_while_out_of_memory("a test device", Duration::ZERO, || {
                Err("Not enough memory left.")
            });
        assert!(result.unwrap_err().starts_with("OUT OF VIDEO MEMORY"));
    }
}
