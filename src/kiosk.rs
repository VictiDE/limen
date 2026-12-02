//! Kiosk mode (`--kiosk -- COMMAND...`): one client program and nothing
//! else, for the login greeter and for single-application use.
//!
//! - **The program.** limen starts it once its sockets exist, with
//!   `WAYLAND_DISPLAY` (and `DISPLAY` with `--xwayland`) set and
//!   `WAYLAND_SOCKET` removed, in a process group of its own, dying with
//!   limen (`PR_SET_PDEATHSIG`). When it exits, limen exits with its
//!   status (128 + the signal if a signal ended it). SIGTERM, SIGINT and
//!   SIGHUP sent to limen are passed on to it and limen keeps running until
//!   it has exited; if it is still there 10 s later, it is killed.
//! - **Placement, without a window manager.** Every toplevel is made
//!   full-screen (the `fullscreen` state, the primary output's size) on the
//!   primary output, the newest on top and with the keyboard; every other
//!   output shows the newest toplevel again (a view of it, scaled to fit,
//!   centred), so each monitor has the program. Layer surfaces are arranged
//!   as they ask, as always (the greeter is an overlay layer surface per
//!   output); with no toplevel, the newest layer surface that takes the
//!   keyboard has it. A window manager that binds anyway takes over, as
//!   from the fallback placement.

use std::{
    os::fd::{FromRawFd, OwnedFd},
    process::{Child, Command, Stdio},
    time::Duration,
};

use calloop::{
    Interest, Mode as PollMode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use smithay::{
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
    utils::{Logical, Rectangle},
};

use crate::{
    Limen,
    input::FocusTarget,
    motion::{Motion, property},
    scene::{NodeId, Placement},
};

/// How long the program has to exit after a signal was passed on.
const KILL_AFTER: Duration = Duration::from_secs(10);

/// The kiosk's program.
#[derive(Debug)]
pub struct KioskChild {
    child: Child,
    /// limen's exit status, once the program has exited.
    status: Option<i32>,
    kill_timer: Option<RegistrationToken>,
}

/// What kiosk placement keeps: the views showing the newest toplevel on
/// the outputs other than the primary one, by output name.
#[derive(Debug, Default)]
pub struct KioskPlacement {
    views: Vec<(String, NodeId)>,
}

/// The exit status of a process as a shell reports it.
fn shell_status(status: std::process::ExitStatus) -> i32 {
    use std::os::unix::process::ExitStatusExt;
    status
        .code()
        .or_else(|| status.signal().map(|s| 128 + s))
        .unwrap_or(1)
}

/// The largest rectangle of `content`'s aspect that fits `area`, centred.
pub fn fit_centred(
    area: Rectangle<i32, Logical>,
    content: smithay::utils::Size<i32, Logical>,
) -> Rectangle<i32, Logical> {
    if content.w <= 0 || content.h <= 0 {
        return area;
    }
    let scale = (f64::from(area.size.w) / f64::from(content.w))
        .min(f64::from(area.size.h) / f64::from(content.h));
    let w = (f64::from(content.w) * scale).round() as i32;
    let h = (f64::from(content.h) * scale).round() as i32;
    Rectangle::new(
        (
            area.loc.x + (area.size.w - w) / 2,
            area.loc.y + (area.size.h - h) / 2,
        )
            .into(),
        (w, h).into(),
    )
}

impl Limen {
    /// Starts the kiosk's program (see the module documentation).
    pub fn start_kiosk(&mut self, command: &[String]) -> anyhow::Result<()> {
        let (program, args) = command
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("--kiosk needs a program after --"))?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env("WAYLAND_DISPLAY", &self.socket_name)
            .env_remove("WAYLAND_SOCKET")
            .env_remove("LIMEN_WM_DISPLAY")
            .stdin(Stdio::null());
        if let Some(dir) = self.socket_path.parent() {
            cmd.env("XDG_RUNTIME_DIR", dir);
        }
        if let Some(satellite) = &self.clients.xwayland {
            cmd.env("DISPLAY", format!(":{}", satellite.display()));
        }
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
            // SAFETY: only prctl and the signal mask calls, which are
            // async-signal-safe, run between fork and exec.
            unsafe {
                cmd.pre_exec(|| {
                    crate::xwayland::unblock_signals();
                    #[cfg(target_os = "linux")]
                    libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                    Ok(())
                });
            }
        }
        let child = cmd
            .spawn()
            .map_err(|e| anyhow::anyhow!("cannot start the kiosk program {program:?}: {e}"))?;
        let pid = child.id() as i32;
        tracing::info!(pid, program, "kiosk program started");
        self.kiosk_child = Some(KioskChild {
            child,
            status: None,
            kill_timer: None,
        });
        self.watch_kiosk_child(pid);
        Ok(())
    }

    /// Watches the program: a pidfd becomes readable when it exits; where
    /// there is none, a timer looks.
    fn watch_kiosk_child(&mut self, pid: i32) {
        #[cfg(target_os = "linux")]
        {
            // SAFETY: pidfd_open takes a pid and flags and returns a new fd.
            let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
            if fd >= 0 {
                // SAFETY: the fd was just opened and nothing else owns it.
                let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
                let inserted = self.loop_handle.insert_source(
                    Generic::new(fd, Interest::READ, PollMode::Level),
                    |_, _, state| {
                        crate::wakes::woke("kiosk-child");
                        Ok(if state.kiosk_reap() {
                            PostAction::Remove
                        } else {
                            PostAction::Continue
                        })
                    },
                );
                if inserted.is_ok() {
                    return;
                }
            }
        }
        let _ = pid;
        let _ = self.loop_handle.insert_source(
            Timer::from_duration(Duration::from_millis(50)),
            |_, _, state| {
                crate::wakes::woke("kiosk-reap");
                if state.kiosk_reap() {
                    TimeoutAction::Drop
                } else {
                    TimeoutAction::ToDuration(Duration::from_millis(50))
                }
            },
        );
    }

    /// Whether the program has exited; if so, limen stops with its status.
    fn kiosk_reap(&mut self) -> bool {
        let Some(kiosk) = &mut self.kiosk_child else {
            return true;
        };
        match kiosk.child.try_wait() {
            Ok(Some(status)) => {
                let code = shell_status(status);
                tracing::info!(status = code, "the kiosk program exited; stopping");
                kiosk.status = Some(code);
                if let Some(timer) = kiosk.kill_timer.take() {
                    self.loop_handle.remove(timer);
                }
                self.loop_signal.stop();
                true
            }
            Ok(None) => false,
            Err(err) => {
                tracing::error!("cannot wait for the kiosk program: {err}");
                kiosk.status = Some(1);
                self.loop_signal.stop();
                true
            }
        }
    }

    /// A stopping signal reached limen: in kiosk mode it goes to the
    /// program and limen waits for it to exit (returns true); otherwise
    /// limen stops (false).
    pub fn kiosk_forward_signal(&mut self, signal: i32) -> bool {
        let Some(kiosk) = &mut self.kiosk_child else {
            return false;
        };
        if kiosk.status.is_some() {
            return false;
        }
        let pid = kiosk.child.id() as i32;
        tracing::info!(pid, signal, "passing the signal on to the kiosk program");
        // SAFETY: kill with a pid and a signal number.
        unsafe {
            libc::kill(pid, signal);
        }
        if kiosk.kill_timer.is_none() {
            kiosk.kill_timer = self
                .loop_handle
                .insert_source(Timer::from_duration(KILL_AFTER), |_, _, state| {
                    crate::wakes::woke("kiosk-kill");
                    if let Some(kiosk) = &mut state.kiosk_child
                        && kiosk.status.is_none()
                    {
                        tracing::warn!("the kiosk program did not exit in time; killing it");
                        kiosk.kill_timer = None;
                        let _ = kiosk.child.kill();
                    }
                    TimeoutAction::Drop
                })
                .ok();
        }
        true
    }

    /// limen's exit status in kiosk mode: the program's, once it exited.
    pub fn kiosk_status(&self) -> Option<i32> {
        self.kiosk_child.as_ref().and_then(|k| k.status)
    }

    /// A window manager bound: the views kiosk placement made go.
    pub(crate) fn kiosk_release_views(&mut self) {
        for (_, view) in std::mem::take(&mut self.kiosk_placement.views) {
            self.scene.remove_view(view);
        }
    }

    /// The kiosk program's process id.
    pub fn kiosk_pid(&self) -> Option<u32> {
        self.kiosk_child.as_ref().map(|k| k.child.id())
    }

    /// Kiosk placement: every toplevel full-screen on the primary output,
    /// the newest on top with the keyboard, and on the other outputs a
    /// view of the newest. Called from `Limen::windows_changed` (windows
    /// coming and going, outputs changing) while no window manager is
    /// bound.
    pub(crate) fn kiosk_arrange(&mut self) {
        let Some(primary) = self.scene.primary_output().cloned() else {
            return;
        };
        let area = crate::output::logical_area(&primary);
        let windows: Vec<NodeId> = self
            .scene
            .toplevels()
            .filter(|n| n.toplevel().alive())
            .map(|n| n.id)
            .collect();
        for id in &windows {
            let fresh = self
                .scene
                .node(*id)
                .is_some_and(|n| n.placement == Placement::None);
            if let Some(node) = self.scene.node(*id) {
                node.toplevel().with_pending_state(|state| {
                    state.states.set(xdg_toplevel::State::Fullscreen);
                });
            }
            self.set_window_geometry(*id, area);
            if fresh {
                self.scene.place_top(*id);
            }
        }
        let newest = windows.iter().copied().max();

        // Views of the newest toplevel on the other outputs.
        let others: Vec<smithay::output::Output> =
            self.scene.outputs().iter().skip(1).cloned().collect();
        let content = newest
            .and_then(|id| self.scene.node(id))
            .map(|n| n.committed_size())
            .filter(|s| s.w > 0 && s.h > 0)
            .unwrap_or(area.size);
        let mut keep = Vec::new();
        let old = std::mem::take(&mut self.kiosk_placement.views);
        for (name, view) in old {
            let wanted = newest
                .is_some_and(|w| self.scene.view(view).is_some_and(|v| v.window == w))
                && others.iter().any(|o| o.name() == name);
            if wanted {
                keep.push((name, view));
            } else {
                self.scene.remove_view(view);
            }
        }
        if let Some(window) = newest {
            let now = self.backend.now();
            for output in &others {
                let name = output.name();
                let view = match keep.iter().find(|(n, _)| *n == name) {
                    Some((_, view)) => *view,
                    None => {
                        let view = self.scene.add_view(window);
                        keep.push((name.clone(), view));
                        view
                    }
                };
                let rect = fit_centred(crate::output::logical_area(output), content);
                if let Some(v) = self.scene.view_mut(view) {
                    v.placed = true;
                    v.props.set_motion(property::ALL, Motion::Instant);
                    v.props
                        .position
                        .set_target([f64::from(rect.loc.x), f64::from(rect.loc.y)], now);
                    v.props.explicit_size = [rect.size.w, rect.size.h];
                    v.props.retarget_size(content, now);
                }
            }
        }
        self.kiosk_placement.views = keep;

        // The keyboard: the newest toplevel, else the newest layer surface
        // that takes it.
        let focus = match newest {
            Some(id) => FocusTarget::Window(id),
            None => self
                .scene
                .layers()
                .rev()
                .find(|l| {
                    l.surface.cached_state().keyboard_interactivity
                        != smithay::wayland::shell::wlr_layer::KeyboardInteractivity::None
                })
                .map_or(FocusTarget::None, |l| FocusTarget::Layer(l.id)),
        };
        if self.input.wm_focus != focus {
            self.input.wm_focus = focus;
            if let FocusTarget::Window(id) = focus {
                self.scene.place_top(id);
            }
            self.refresh_keyboard_focus();
        }
        self.mark_changed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_fits_centred_keeping_its_shape() {
        let area = Rectangle::new((1920, 0).into(), (2560, 1440).into());
        // 16:9 into 16:9: all of it.
        assert_eq!(fit_centred(area, (1920, 1080).into()), area);
        // 4:3 into 16:9: bars left and right.
        assert_eq!(
            fit_centred(area, (1024, 768).into()),
            Rectangle::new((1920 + 320, 0).into(), (1920, 1440).into())
        );
        // Nothing yet: the whole area.
        assert_eq!(fit_centred(area, (0, 0).into()), area);
    }

    #[test]
    fn statuses_read_as_a_shell_reads_them() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(shell_status(std::process::ExitStatus::from_raw(7 << 8)), 7);
        // Killed by SIGTERM (15).
        assert_eq!(shell_status(std::process::ExitStatus::from_raw(15)), 143);
    }
}
