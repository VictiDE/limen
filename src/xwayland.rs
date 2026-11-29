//! X11 programs through `xwayland-satellite`: it listens on an X display,
//! starts Xwayland when the first X client connects, and shows X windows to
//! limen as ordinary Wayland toplevels (xdg-shell, viewporter, dmabuf or
//! shm, the seat with relative pointer and pointer constraints, data device
//! and primary selection for the clipboard). limen needs nothing
//! X-specific: no xwayland_shell, no X window manager.
//!
//! With `--xwayland` (and `[xwayland] enabled` in the settings) limen starts
//! the satellite (`[xwayland] command`, default `xwayland-satellite`) on the
//! first free display `:N` (no `/tmp/.X11-unix/XN` socket and no
//! `/tmp/.XN-lock`), with `WAYLAND_DISPLAY` set to limen's socket, and prints
//! `DISPLAY=:N` after its other start-up lines for whoever starts the
//! programs. If it exits it is started again on the same display, up to five
//! times in a row within ten seconds each, with growing delays. It dies with
//! limen (and, through `PR_SET_PDEATHSIG`, if limen is killed).

use std::{
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use calloop::timer::{TimeoutAction, Timer};

use crate::Limen;

/// How limen starts the satellite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XwaylandOptions {
    /// The program; it is given the display (`:N`) as its only argument.
    pub command: String,
    /// The display number; `None` takes the first free one.
    pub display: Option<u32>,
}

impl Default for XwaylandOptions {
    fn default() -> Self {
        Self {
            command: "xwayland-satellite".into(),
            display: None,
        }
    }
}

/// The running satellite.
#[derive(Debug)]
pub struct Satellite {
    options: XwaylandOptions,
    display: u32,
    socket: PathBuf,
    child: Option<Child>,
    started: Instant,
    /// Quick exits in a row.
    failures: u32,
}

/// The first display number from `first` with no X socket and no lock file
/// in `tmp` (normally `/tmp`).
pub fn free_display(tmp: &Path, first: u32) -> Option<u32> {
    (first..first + 64).find(|n| {
        !tmp.join(format!(".X11-unix/X{n}")).exists() && !tmp.join(format!(".X{n}-lock")).exists()
    })
}

/// Unblocks every signal, in a child between fork and exec: limen blocks
/// SIGINT, SIGTERM and SIGHUP in every thread (they reach its event loop
/// through a signalfd) and a child inherits the mask, so without this the
/// satellite's `PR_SET_PDEATHSIG` and a kiosk program's SIGTERM would wait
/// forever. Only async-signal-safe calls.
pub(crate) fn unblock_signals() {
    // SAFETY: sigemptyset and pthread_sigmask on a local set.
    unsafe {
        let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
        libc::sigemptyset(set.as_mut_ptr());
        libc::pthread_sigmask(libc::SIG_SETMASK, set.as_ptr(), std::ptr::null_mut());
    }
}

impl Satellite {
    fn spawn(&mut self) -> std::io::Result<()> {
        let mut command = Command::new(&self.options.command);
        command
            .arg(format!(":{}", self.display))
            .env("WAYLAND_DISPLAY", &self.socket)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null());
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: only prctl and the signal mask calls, which are
            // async-signal-safe, run between fork and exec.
            unsafe {
                command.pre_exec(|| {
                    unblock_signals();
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
        }
        let child = command.spawn()?;
        tracing::info!(
            command = self.options.command,
            display = self.display,
            pid = child.id(),
            "started xwayland-satellite"
        );
        self.child = Some(child);
        self.started = Instant::now();
        Ok(())
    }

    /// The X display (`N` of `:N`).
    pub fn display(&self) -> u32 {
        self.display
    }

    /// Whether the satellite runs.
    pub fn running(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// The satellite's process id, while it runs.
    pub fn pid(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SAFETY: plain kill(2) on our own child.
            unsafe {
                libc::kill(child.id() as i32, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Satellite {
    fn drop(&mut self) {
        self.stop();
    }
}

impl Limen {
    /// Starts the satellite; returns the display number.
    pub fn start_xwayland(&mut self, options: XwaylandOptions) -> anyhow::Result<u32> {
        let display = match options.display {
            Some(n) => n,
            None => free_display(Path::new("/tmp"), 0)
                .ok_or_else(|| anyhow::anyhow!("no free X display"))?,
        };
        let mut satellite = Satellite {
            options,
            display,
            socket: self.socket_path.clone(),
            child: None,
            started: Instant::now(),
            failures: 0,
        };
        satellite
            .spawn()
            .map_err(|e| anyhow::anyhow!("cannot start {}: {e}", satellite.options.command))?;
        self.clients.xwayland = Some(satellite);
        // Look after it: restart it when it exits.
        let timer = Timer::from_duration(Duration::from_millis(500));
        self.loop_handle
            .insert_source(timer, |_, _, state| state.watch_xwayland())
            .map_err(|e| anyhow::anyhow!("inserting the xwayland timer: {e}"))?;
        Ok(display)
    }

    fn watch_xwayland(&mut self) -> TimeoutAction {
        let Some(satellite) = self.clients.xwayland.as_mut() else {
            return TimeoutAction::Drop;
        };
        let exited = match satellite.child.as_mut().map(Child::try_wait) {
            Some(Ok(Some(status))) => Some(status),
            Some(Ok(None)) => return TimeoutAction::ToDuration(Duration::from_millis(500)),
            _ => None,
        };
        satellite.child = None;
        if satellite.started.elapsed() < Duration::from_secs(10) {
            satellite.failures += 1;
        } else {
            satellite.failures = 1;
        }
        if satellite.failures > 5 {
            tracing::error!(?exited, "xwayland-satellite keeps exiting; giving up");
            return TimeoutAction::Drop;
        }
        let delay = Duration::from_millis(500 << (satellite.failures - 1).min(6));
        tracing::warn!(
            ?exited,
            ?delay,
            "xwayland-satellite exited; starting it again"
        );
        if let Err(err) = satellite.spawn() {
            tracing::error!("cannot start xwayland-satellite again: {err}");
        }
        TimeoutAction::ToDuration(delay.max(Duration::from_millis(500)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_first_display_without_socket_or_lock() {
        let dir = std::env::temp_dir().join(format!("limen-xdisplay-{}", std::process::id()));
        std::fs::create_dir_all(dir.join(".X11-unix")).unwrap();
        std::fs::write(dir.join(".X11-unix/X0"), b"").unwrap();
        std::fs::write(dir.join(".X1-lock"), b"").unwrap();
        assert_eq!(free_display(&dir, 0), Some(2));
        assert_eq!(free_display(&dir, 5), Some(5));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
