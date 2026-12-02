//! X11 programs through `xwayland-satellite`: it listens on an X display,
//! starts Xwayland when the first X client connects, and shows X windows to
//! limen as ordinary Wayland toplevels (xdg-shell, viewporter, dmabuf or
//! shm, the seat with relative pointer and pointer constraints, data device
//! and primary selection for the clipboard). limen needs nothing
//! X-specific: no xwayland_shell, no X window manager.
//!
//! With `--xwayland` (and `[xwayland] enabled` in the settings) limen starts
//! the satellite (`[xwayland] command`, default `xwayland-satellite`) on the
//! first display `:N` whose sockets limen can make itself ([`XSockets`]),
//! with `WAYLAND_DISPLAY` set to limen's socket and the listening socket
//! handed over as `-listenfd FD` (the satellite then binds none of its own;
//! xwayland-satellite 0.8.3 takes it), and prints `DISPLAY=:N` after its
//! other start-up lines for whoever starts the programs.
//!
//! The display's sockets are limen's: the lock file
//! `/tmp/.XN-lock` (made exclusively), the abstract socket
//! `@/tmp/.X11-unix/XN`, bound but never listening, so that no other user
//! can bind it and X clients (libxcb tries it first) fall back to the path,
//! and the path socket `/tmp/.X11-unix/XN`, mode 0700 before it listens, so
//! only the user can connect. A display where any of the three exists
//! already is skipped. Before, the satellite bound its own sockets: the
//! path socket world-connectable, and with the abstract name taken by
//! another user, the satellite exited without a word while `DISPLAY=:N`
//! had been announced, so the session's X programs connected to that
//! user's server. The sockets and the lock file go when limen stops. If it exits it is started again on the same display, up to five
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

/// An X display's sockets and lock file, made and held by limen.
#[derive(Debug)]
pub struct XSockets {
    display: u32,
    /// The path socket, listening; handed to the satellite.
    listener: std::os::fd::OwnedFd,
    /// The abstract socket, bound and never listening.
    _abstract: std::os::fd::OwnedFd,
    path: PathBuf,
    lock: PathBuf,
}

impl XSockets {
    /// Makes display `n`'s lock file and sockets under `tmp` (normally
    /// `/tmp`); fails if any of them exists already.
    pub fn bind(tmp: &Path, n: u32) -> std::io::Result<Self> {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketFlags, SocketType};
        use std::{io::Write, os::unix::fs::OpenOptionsExt};
        let lock = tmp.join(format!(".X{n}-lock"));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o444)
            .open(&lock)?;
        let made =
            (|| -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd, PathBuf)> {
                writeln!(file, "{:>10}", std::process::id())?;
                let new_socket = || {
                    rustix::net::socket_with(
                        AddressFamily::UNIX,
                        SocketType::STREAM,
                        SocketFlags::CLOEXEC,
                        None,
                    )
                };
                let path = tmp.join(format!(".X11-unix/X{n}"));
                let name = path.as_os_str().as_encoded_bytes();
                let abstract_socket = new_socket()?;
                rustix::net::bind(&abstract_socket, &SocketAddrUnix::new_abstract_name(name)?)?;
                let listener = new_socket()?;
                rustix::net::bind(&listener, &SocketAddrUnix::new(&path)?)?;
                // Before it listens: nobody else connects in between.
                let restricted = rustix::fs::chmod(&path, rustix::fs::Mode::from_raw_mode(0o700))
                    .and_then(|()| rustix::net::listen(&listener, 128));
                if let Err(err) = restricted {
                    let _ = std::fs::remove_file(&path);
                    return Err(err.into());
                }
                Ok((listener, abstract_socket, path))
            })();
        match made {
            Ok((listener, abstract_socket, path)) => Ok(Self {
                display: n,
                listener,
                _abstract: abstract_socket,
                path,
                lock,
            }),
            Err(err) => {
                let _ = std::fs::remove_file(&lock);
                Err(err)
            }
        }
    }

    /// The first display from `first` whose sockets limen could make.
    pub fn first_free(tmp: &Path, first: u32) -> Option<Self> {
        (first..first + 64).find_map(|n| Self::bind(tmp, n).ok())
    }

    pub fn display(&self) -> u32 {
        self.display
    }
}

impl Drop for XSockets {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(&self.lock);
    }
}

/// The running satellite.
#[derive(Debug)]
pub struct Satellite {
    options: XwaylandOptions,
    display: u32,
    /// The display's sockets (dropped after the satellite is stopped).
    sockets: XSockets,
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
        use std::os::fd::AsRawFd;
        let listener = self.sockets.listener.as_raw_fd();
        let mut command = Command::new(&self.options.command);
        command
            .arg(format!(":{}", self.display))
            .args(["-listenfd", &listener.to_string()])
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
                command.pre_exec(move || {
                    unblock_signals();
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    // The listening socket is the satellite's to keep.
                    libc::fcntl(listener, libc::F_SETFD, 0);
                    // The descriptor limit limen raised for itself.
                    crate::protocol::limits::restore_fd_limit_in_child();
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
        let tmp = Path::new("/tmp");
        let sockets = match options.display {
            Some(n) => XSockets::bind(tmp, n)
                .map_err(|e| anyhow::anyhow!("cannot make the sockets of X display :{n}: {e}"))?,
            None => {
                XSockets::first_free(tmp, 0).ok_or_else(|| anyhow::anyhow!("no free X display"))?
            }
        };
        let display = sockets.display();
        let mut satellite = Satellite {
            options,
            display,
            sockets,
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
        crate::wakes::woke("xwayland-watch");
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
