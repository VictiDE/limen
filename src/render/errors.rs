//! wgpu errors: caught where they happen, counted, and never mistaken for
//! work that was done.
//!
//! wgpu reports a validation or out-of-memory error to the innermost error
//! scope of the calling thread, else to the device's uncaptured-error
//! handler (`GpuDevice::from_adapter`). A rejected `Queue::submit` drops the
//! whole submission, so a frame whose encoding failed was never drawn: the
//! renderer must not believe it was (`render::frame` catches every frame in
//! a [`Scope`] and repaints, see `docs/gpu-errors.md`).
//!
//! Tests make every error fatal: the scenario harness wraps each turn of
//! its compositor's loop in a [`Scope`] and fails on anything caught, and
//! checks [`GpuErrors`] of its renderer; a compositor started as a child
//! process by a test gets `LIMEN_GPU_ERRORS_FATAL=1` and panics on its
//! first error ([`fatal_from_env`]).

use std::collections::VecDeque;

/// How many error messages a [`GpuErrors`] keeps.
const KEPT: usize = 16;

/// An error scope for validation, out-of-memory and internal errors on the
/// calling thread. Pop it with [`Scope::pop`]; dropped unpopped, what it
/// caught is lost.
#[must_use = "pop the scope to see what it caught"]
pub struct Scope {
    // Popped in reverse order of pushing.
    guards: Vec<wgpu::ErrorScopeGuard>,
}

impl Scope {
    pub fn push(device: &wgpu::Device) -> Self {
        Self {
            guards: vec![
                device.push_error_scope(wgpu::ErrorFilter::Internal),
                device.push_error_scope(wgpu::ErrorFilter::OutOfMemory),
                device.push_error_scope(wgpu::ErrorFilter::Validation),
            ],
        }
    }

    /// The errors caught since the push (at most one of each kind: wgpu
    /// keeps the first error of a scope).
    pub fn pop(mut self) -> Vec<wgpu::Error> {
        let mut errors = Vec::new();
        while let Some(guard) = self.guards.pop() {
            // wgpu-core resolves the future at once.
            if let Some(error) = pollster::block_on(guard.pop()) {
                errors.push(error);
            }
        }
        errors
    }
}

/// Runs `f` inside a [`Scope`]; returns its result and what was caught.
pub fn catch<R>(device: &wgpu::Device, f: impl FnOnce() -> R) -> (R, Vec<wgpu::Error>) {
    let scope = Scope::push(device);
    let result = f();
    (result, scope.pop())
}

/// Whether GPU errors end the process (`LIMEN_GPU_ERRORS_FATAL`, set by tests
/// that start limen as a child process).
pub fn fatal_from_env() -> bool {
    std::env::var_os("LIMEN_GPU_ERRORS_FATAL").is_some_and(|v| !v.is_empty() && v != "0")
}

/// The GPU errors one renderer met: how many, and the latest messages.
#[derive(Debug, Default)]
pub struct GpuErrors {
    /// Every error so far.
    pub total: u64,
    /// Frames whose submission was rejected (and repainted).
    pub rejected_frames: u64,
    /// Errors not yet taken by [`Self::take_new`] (tests look at these).
    new: Vec<String>,
    /// The latest messages, newest last.
    recent: VecDeque<String>,
    /// Panic on the first error (`LIMEN_GPU_ERRORS_FATAL`).
    pub fatal: bool,
}

impl GpuErrors {
    /// No errors yet; `fatal` from the environment.
    pub fn from_env() -> Self {
        Self {
            fatal: fatal_from_env(),
            ..Default::default()
        }
    }
}

impl GpuErrors {
    /// Records `errors`, met while doing `what`. The first error of a
    /// renderer is logged in full and loudly; later ones once per power of
    /// two, so that an error repeated every frame cannot flood the log.
    pub fn record(&mut self, what: &str, errors: &[wgpu::Error]) {
        for error in errors {
            self.total += 1;
            let message = format!("{what}: {error}");
            if self.fatal {
                panic!("GPU error (LIMEN_GPU_ERRORS_FATAL): {message}");
            }
            if self.total == 1 {
                tracing::error!(
                    "GPU ERROR (the first; the frame is repainted without what caused it, \
                     see docs/gpu-errors.md): {message}"
                );
            } else if self.total.is_power_of_two() {
                tracing::error!(total = self.total, "GPU error: {message}");
            } else {
                tracing::debug!(total = self.total, "GPU error: {message}");
            }
            self.note(message);
        }
    }

    /// Keeps `message` (an error already counted and logged) for
    /// [`Self::take_new`] and [`Self::recent`].
    pub fn note(&mut self, message: String) {
        if self.recent.len() == KEPT {
            self.recent.pop_front();
        }
        self.recent.push_back(message.clone());
        if self.new.len() < KEPT {
            self.new.push(message);
        }
    }

    /// The errors recorded since the last call.
    pub fn take_new(&mut self) -> Vec<String> {
        std::mem::take(&mut self.new)
    }

    /// The latest messages, newest last.
    pub fn recent(&self) -> impl Iterator<Item = &str> {
        self.recent.iter().map(String::as_str)
    }
}
