//! limen, the VictiDE compositor.
//!
//! The binary in `main.rs` only parses arguments; everything else lives in this
//! library so that the scenario tests can run a compositor inside the test
//! process and look at its state and its frames directly.

pub mod backend;
pub mod capture;
pub mod config;
pub mod cursor;
pub mod debug;
pub mod guard;
pub mod input;
pub mod motion;
pub mod output;
pub mod protocol;
pub mod render;
pub mod scene;
pub mod state;
pub mod xwayland;

pub use backend::BackendKind;
pub use state::{Limen, Options};

use std::path::PathBuf;

use anyhow::Context;
use calloop::{
    EventLoop,
    signals::{Signal, Signals},
};

/// What `run` does besides compositing.
#[derive(Debug, Default, Clone)]
pub struct RunExtras {
    /// Save the last rendered frame as PNG here when the compositor stops.
    pub screenshot_on_exit: Option<PathBuf>,
    /// Serve the debug socket (see [`debug`]) under this name.
    pub debug_socket: Option<String>,
}

/// Runs the compositor until SIGINT, SIGTERM or SIGHUP (the console
/// session ended).
pub fn run(options: Options, extras: RunExtras) -> anyhow::Result<()> {
    let mut event_loop: EventLoop<'static, Limen> =
        EventLoop::try_new().context("creating the event loop")?;
    // Block the signals before any other thread exists (the GPU driver starts
    // some), so that they all inherit the mask and the signals reach the loop.
    // SIGHUP would otherwise kill limen without its teardown.
    let signals = Signals::new(&[Signal::SIGINT, Signal::SIGTERM, Signal::SIGHUP])
        .context("blocking signals")?;
    raise_fd_limit();
    let mut state = Limen::new(&event_loop, options)?;
    let _debug = extras
        .debug_socket
        .as_deref()
        .map(|name| debug::listen(&event_loop.handle(), name))
        .transpose()?;

    event_loop
        .handle()
        .insert_source(signals, |event, _, state| {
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
    println!("LIMEN_WM_DISPLAY={}", state.wm_socket_name);
    if let Some(satellite) = &state.clients.xwayland {
        println!("DISPLAY=:{}", satellite.display());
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
    Ok(())
}

/// Raises the soft limit of open files to the hard one. Clients' shm pools,
/// dmabufs and security-context listeners are fds limen holds; with the
/// usual soft limit of 1024 one client could use them all up and leave none
/// for other clients and the GPU driver. Per-client limits
/// (`docs/limits.md`) keep each client far below the hard limit.
fn raise_fd_limit() {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: plain system calls with a valid pointer to a local.
    unsafe {
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) == 0 && limit.rlim_cur < limit.rlim_max
        {
            let wanted = libc::rlimit {
                rlim_cur: limit.rlim_max,
                rlim_max: limit.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &wanted) != 0 {
                tracing::warn!("cannot raise the limit of open files");
            }
        }
    }
}
