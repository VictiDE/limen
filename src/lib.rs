//! limen, the VictiDE compositor.
//!
//! The binary in `main.rs` only parses arguments; everything else lives in this
//! library so that the scenario tests can run a compositor inside the test
//! process and look at its state and its frames directly.

pub mod backend;
pub mod capture;
pub mod config;
pub mod cursor;
pub mod cursor_plane;
pub mod debug;
pub mod gpu_loss;
pub mod guard;
pub mod heap;
pub mod input;
pub mod kiosk;
pub mod motion;
pub mod output;
pub mod protocol;
pub mod render;
pub mod scene;
// The same file in every VictiDE part: never reformatted here (see its head).
#[rustfmt::skip]
pub mod sockpath;
pub mod state;
pub mod wakes;
pub mod window_effects;
pub mod xwayland;

pub use backend::BackendKind;
pub use state::{Limen, Options};

use std::path::PathBuf;

use anyhow::Context;
use calloop::{
    EventLoop,
    signals::{Signal, Signals},
};

/// `run` ended while the session was locked (the binary exits with
/// [`EXIT_WHILE_LOCKED`]); the session launcher must end the login session
/// rather than leave the VT to whatever started it.
#[derive(Debug, thiserror::Error)]
#[error("stopped while the session was locked")]
pub struct ExitedWhileLocked;

/// The exit status of a limen that stopped while the session was locked.
pub const EXIT_WHILE_LOCKED: u8 = 3;

/// `run` ended because the session launcher is gone (its channel closed or
/// broke for good, `protocol::launcher`): without it no window manager and
/// no lock program can ever come again. The binary exits with
/// [`EXIT_LAUNCHER_GONE`].
#[derive(Debug, thiserror::Error)]
#[error("the session launcher is gone")]
pub struct LauncherGone;

/// The exit status of a limen that stopped because its launcher is gone.
pub const EXIT_LAUNCHER_GONE: u8 = 4;

/// Whether a session lock holds now (the last lock state of any compositor
/// of this process). The binary reads it when `run` panics: a panic while
/// locked exits with [`EXIT_WHILE_LOCKED`] too.
pub static SESSION_LOCKED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// What `run` does besides compositing.
#[derive(Debug, Default, Clone)]
pub struct RunExtras {
    /// Save the last rendered frame as PNG here when the compositor stops.
    pub screenshot_on_exit: Option<PathBuf>,
    /// Serve the debug socket (see [`debug`]) under this name.
    pub debug_socket: Option<String>,
    /// Kiosk mode: the one program to run (see [`kiosk`]); limen exits with
    /// its status.
    pub kiosk: Option<Vec<String>>,
}

/// Runs the compositor until SIGINT, SIGTERM or SIGHUP (the console
/// session ended).
pub fn run(options: Options, extras: RunExtras) -> anyhow::Result<()> {
    run_to_exit(options, extras).map(|_| ())
}

/// [`run`], returning the exit status limen should have: in kiosk mode the
/// program's (`None` otherwise).
pub fn run_to_exit(options: Options, extras: RunExtras) -> anyhow::Result<Option<i32>> {
    let mut event_loop: EventLoop<'static, Limen> =
        EventLoop::try_new().context("creating the event loop")?;
    // Block the signals before any other thread exists (the GPU driver starts
    // some), so that they all inherit the mask and the signals reach the loop.
    // SIGHUP would otherwise kill limen without its teardown.
    // SIGUSR2 writes the GPU memory report (`render::accounting`).
    let signals = Signals::new(&[
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGUSR2,
    ])
    .context("blocking signals")?;
    // More descriptors before anything opens one;
    // programs limen starts get the original limit back.
    if let Some(original) = protocol::limits::raise_fd_limit() {
        let _ = protocol::limits::ORIGINAL_FD_LIMIT.set(original);
    }
    let mut state = Limen::new(&event_loop, options)?;
    let _debug = extras
        .debug_socket
        .as_deref()
        .map(|name| debug::listen(&event_loop.handle(), name))
        .transpose()?;

    event_loop
        .handle()
        .insert_source(signals, |event, _, state| {
            crate::wakes::woke("signal");
            if event.signal() == Signal::SIGUSR2 {
                match render::accounting::write_report(&state.renderer.gpu, &state.socket_path) {
                    Ok(path) => {
                        tracing::info!(path = %path.display(), "wrote the GPU memory report")
                    }
                    Err(err) => tracing::warn!("writing the GPU memory report: {err}"),
                }
                return;
            }
            // In kiosk mode the program gets it, and limen exits with it.
            if state.kiosk_forward_signal(event.signal() as i32) {
                return;
            }
            tracing::info!(signal = ?event.signal(), "stopping");
            state.loop_signal.stop();
        })
        .map_err(|e| anyhow::anyhow!("inserting the signal source: {e}"))?;

    tracing::info!(
        socket = %state.socket_path.display(),
        wm_socket = %state.wm_socket_path.display(),
        "limen is running"
    );
    // Tell whoever started us where clients connect; one line each, easy to
    // parse. The window manager connects to the second socket.
    println!("WAYLAND_DISPLAY={}", state.socket_name);
    // Empty with a launcher channel: the window manager is handed in over
    // it (`protocol::launcher`), and no window-manager socket exists.
    println!("LIMEN_WM_DISPLAY={}", state.wm_socket_name);
    if let Some(satellite) = &state.clients.xwayland {
        println!("DISPLAY=:{}", satellite.display());
    }
    // Where the lock state is written (`protocol::lock::StateFile`).
    if let Some(file) = &state.state_file {
        println!("LIMEN_STATE_FILE={}", file.path().display());
    }
    if let Some(command) = &extras.kiosk {
        state.start_kiosk(command)?;
    }

    event_loop
        .run(None, &mut state, |state| state.after_dispatch())
        .context("running the event loop")?;

    if let Some(path) = extras.screenshot_on_exit {
        let image = state.read_last_frame()?;
        image.save_png(&path)?;
        tracing::info!(path = %path.display(), "saved the last frame");
    }
    if let Some(error) = state.backend.exit_error() {
        anyhow::bail!("{error}");
    }
    if state.scene.lock.is_locked() {
        // The launcher must not leave a logged-in console behind a session
        // that was locked (docs/lock-security.md): this status says so.
        return Err(ExitedWhileLocked.into());
    }
    if state.launcher_lost() {
        return Err(LauncherGone.into());
    }
    Ok(state.kiosk_status())
}
