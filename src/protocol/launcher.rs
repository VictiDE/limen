//! The launcher channel (`--launcher-fd N`): how the session launcher hands
//! limen the connections of the two programs it trusts, the window manager
//! and the lock program, so that no other process can become either.
//!
//! The launcher keeps one end of a Unix stream socket pair and passes the
//! other to limen as an inherited descriptor (`--launcher-fd N`; limen
//! marks it close-on-exec at once, so nothing limen starts inherits it).
//! To start a trusted program it makes a new socket pair, sends one end to
//! limen over the channel and gives the other to the program as
//! `WAYLAND_SOCKET` (which wayland-client's `connect_to_env` takes first).
//! Each message is one byte, the role, with exactly one descriptor
//! attached (`SCM_RIGHTS`):
//!
//! - `w`: the window manager. Like a client of the window-manager socket:
//!   it sees and may bind `limen_window_manager_v1` (one binding at a
//!   time, as always).
//! - `l`: the lock program. It sees `ext_session_lock_manager_v1` and may
//!   lock, and take over a lock whose program died (`protocol::lock`).
//! - `p`: the portal's process, with a pidfd of it (not a connection: the
//!   portal makes several, one per picker it shows). A connection whose
//!   process is that one, while it runs, is VictiDE's own and its consent
//!   dialog (`victi-portal`) is protected (`input::exclusive`). A later
//!   `p` (the portal restarted) replaces it. The pidfd names the process
//!   itself, never a later one with the same number.
//!
//! Anything else is refused (its descriptor closed). With the channel limen
//! binds no window-manager socket at all, so there is no path a process
//! could connect to early and wait on; it prints `LIMEN_WM_DISPLAY=` with
//! an empty value.
//!
//! **Replies.** limen answers on the same socket, one byte per reply
//! ([`REPLY_REFUSED`], [`REPLY_LOCKED`], [`REPLY_UNLOCKED`], or the role
//! byte of a client it took):
//!
//! - `w` / `l`: the client handed in with that role was added;
//! - `?`: a message was refused (an unknown role, no descriptor, or the
//!   client could not be added); replies come in the order of the messages;
//! - `L`: the session became locked (a lock began: from then on only lock
//!   surfaces are drawn); `U`: it was unlocked.
//!
//! A launcher that does not read them (one written before replies existed)
//! loses nothing: replies are sent without blocking and dropped when the
//! socket's buffer is full, so an unread reply can never hold limen up.
//! Whoever needs the lock state reliably, also after limen is gone, reads
//! the state file (`protocol::lock`, `--state-file`) instead.
//!
//! **When the channel breaks.** The launcher closing its end (end of file,
//! or `ECONNRESET`) means it is gone: no window manager and no lock
//! program can ever come again, so the session can neither be managed nor
//! locked any more. limen then stops with [`crate::EXIT_LAUNCHER_GONE`]
//! (4), unless the session is locked: the lock rules win
//! (`docs/lock-security.md`), the session stays locked, and limen stops
//! with that status once the lock program unlocks it. In kiosk mode the
//! kiosk program decides how long limen runs, and a closed channel is only
//! logged. Any other read error (`ENOMEM`, `ENOBUFS`, ...) is retried after
//! a back-off (250 ms, doubling up to 4 s); after [`MAX_READ_FAILURES`]
//! failures in a row the channel counts as gone. A message whose descriptor
//! did not fit (`MSG_CTRUNC`: limen was out of descriptors) is refused.
//!
//! Trusted clients do not count against the per-process connection limits
//! (`protocol::limits`): a restarted lock program must always get in.

use std::{
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::Arc,
    time::Duration,
};

use calloop::{
    Interest, Mode as PollMode, PostAction, RegistrationToken,
    generic::Generic,
    timer::{TimeoutAction, Timer},
};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::{Limen, state::ClientState};

/// The role byte of the window manager.
pub const ROLE_WM: u8 = b'w';
/// The role byte of the lock program.
pub const ROLE_LOCK: u8 = b'l';
/// The role byte of the portal's process (a pidfd).
pub const ROLE_PORTAL: u8 = b'p';
/// Reply: a message was refused.
pub const REPLY_REFUSED: u8 = b'?';
/// Reply: the session became locked.
pub const REPLY_LOCKED: u8 = b'L';
/// Reply: the session was unlocked.
pub const REPLY_UNLOCKED: u8 = b'U';

/// Read errors in a row after which the channel counts as gone.
pub const MAX_READ_FAILURES: u32 = 8;
/// The wait after the first read error; it doubles up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_millis(250);
const MAX_BACKOFF: Duration = Duration::from_secs(4);

/// Sends `client_end` (one end of a connected socket pair) over the
/// launcher channel as a client of `role`. What the launcher does; tests
/// use it too.
pub fn send_client(channel: &UnixStream, role: u8, client_end: impl AsFd) -> std::io::Result<()> {
    let fds = [client_end.as_fd()];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    control.push(SendAncillaryMessage::ScmRights(&fds));
    sendmsg(
        channel,
        &[IoSlice::new(&[role])],
        &mut control,
        SendFlags::empty(),
    )?;
    Ok(())
}

/// One message read from the channel.
enum Received {
    /// A role byte with its descriptor; `None` if none came (or it did not
    /// fit).
    Client(u8, Option<OwnedFd>),
    WouldBlock,
    /// The launcher closed its end.
    Closed,
}

fn receive(channel: &UnixStream) -> std::io::Result<Received> {
    let mut role = [0u8; 1];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = match recvmsg(
        channel,
        &mut [IoSliceMut::new(&mut role)],
        &mut control,
        RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
    ) {
        Ok(message) => message,
        Err(rustix::io::Errno::AGAIN) => return Ok(Received::WouldBlock),
        Err(rustix::io::Errno::INTR) => return Ok(Received::WouldBlock),
        Err(rustix::io::Errno::CONNRESET) => return Ok(Received::Closed),
        Err(err) => return Err(err.into()),
    };
    if message.bytes == 0 {
        return Ok(Received::Closed);
    }
    // At most one descriptor fits the buffer; more are closed by the kernel.
    let mut fd = None;
    for message in control.drain() {
        if let RecvAncillaryMessage::ScmRights(fds) = message {
            for received in fds {
                if fd.is_none() {
                    fd = Some(received);
                }
            }
        }
    }
    if message.flags.contains(rustix::net::ReturnFlags::CTRUNC) {
        tracing::warn!("a launcher message's descriptor did not fit (out of descriptors?)");
    }
    Ok(Received::Client(role[0], fd))
}

/// The launcher channel as limen holds it.
#[derive(Debug)]
pub struct Launcher {
    /// limen's end, for the replies (the source reads a duplicate).
    reply: UnixStream,
    /// The source reading the channel, while it is read.
    token: Option<RegistrationToken>,
    /// Read errors in a row.
    pub failures: u32,
    /// The launcher is gone (or the channel broke for good).
    pub gone: bool,
    /// limen stops because the launcher is gone.
    pub stopping: bool,
    /// Replies dropped because the launcher did not read them.
    pub dropped_replies: u64,
    /// Tests: the next this many reads fail as if with `ENOBUFS`.
    pub fail_reads: u32,
}

impl Launcher {
    /// Sends one reply byte without blocking; dropped if the launcher's
    /// buffer is full or the launcher is gone.
    fn reply(&mut self, byte: u8) {
        if self.gone {
            return;
        }
        match rustix::net::send(
            &self.reply,
            &[byte],
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) {
            Ok(_) => {}
            Err(rustix::io::Errno::AGAIN) => {
                self.dropped_replies += 1;
                if self.dropped_replies.is_power_of_two() {
                    tracing::debug!(
                        dropped = self.dropped_replies,
                        "the launcher reads no replies; dropping them"
                    );
                }
            }
            Err(err) => tracing::debug!("a reply to the launcher was not sent: {err}"),
        }
    }
}

/// The back-off after `failures` read errors in a row.
fn backoff(failures: u32) -> Duration {
    FIRST_BACKOFF
        .saturating_mul(1 << failures.saturating_sub(1).min(4))
        .min(MAX_BACKOFF)
}

impl Limen {
    /// Serves the launcher channel `fd` (`--launcher-fd`).
    pub(crate) fn listen_launcher(&mut self, fd: OwnedFd) -> anyhow::Result<()> {
        // Nothing limen starts (xwayland-satellite) may inherit it.
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)
            .map_err(|e| anyhow::anyhow!("--launcher-fd: {e}"))?;
        let mode = rustix::fs::fstat(&fd)?.st_mode;
        anyhow::ensure!(
            rustix::fs::FileType::from_raw_mode(mode) == rustix::fs::FileType::Socket,
            "--launcher-fd is not a socket"
        );
        let channel = UnixStream::from(fd);
        channel.set_nonblocking(true)?;
        let reply = channel.try_clone()?;
        let token = self
            .loop_handle
            .insert_source(
                Generic::new(channel, Interest::READ, PollMode::Level),
                |_, channel, state| {
                    crate::wakes::woke("launcher");
                    Ok(state.launcher_readable(channel))
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the launcher channel: {e}"))?;
        self.launcher = Some(Launcher {
            reply,
            token: Some(token),
            failures: 0,
            gone: false,
            stopping: false,
            dropped_replies: 0,
            fail_reads: 0,
        });
        Ok(())
    }

    /// Reads every message waiting on the channel.
    fn launcher_readable(&mut self, channel: &UnixStream) -> PostAction {
        loop {
            let result = match self.launcher.as_mut() {
                Some(l) if l.fail_reads > 0 => {
                    l.fail_reads -= 1;
                    Err(std::io::Error::from_raw_os_error(libc::ENOBUFS))
                }
                _ => receive(channel),
            };
            match result {
                Ok(Received::Client(role, fd)) => {
                    if let Some(l) = self.launcher.as_mut() {
                        l.failures = 0;
                    }
                    self.launcher_client(role, fd);
                }
                Ok(Received::WouldBlock) => return PostAction::Continue,
                Ok(Received::Closed) => {
                    self.launcher_gone("the launcher closed its channel");
                    return PostAction::Remove;
                }
                Err(err) => return self.launcher_read_failed(err),
            }
        }
    }

    /// A read error: never fatal at once. The channel
    /// pauses and is read again after a back-off; after
    /// [`MAX_READ_FAILURES`] in a row it counts as gone.
    fn launcher_read_failed(&mut self, err: std::io::Error) -> PostAction {
        let Some(l) = self.launcher.as_mut() else {
            return PostAction::Remove;
        };
        l.failures += 1;
        if l.failures >= MAX_READ_FAILURES {
            let failures = l.failures;
            self.launcher_gone(&format!(
                "reading the launcher channel failed {failures} times in a row ({err})"
            ));
            return PostAction::Remove;
        }
        let wait = backoff(l.failures);
        tracing::error!(
            failures = l.failures,
            "reading the launcher channel: {err}; trying again in {wait:?}"
        );
        let Some(token) = l.token else {
            return PostAction::Remove;
        };
        let timer =
            self.loop_handle
                .insert_source(Timer::from_duration(wait), move |_, _, state| {
                    crate::wakes::woke("launcher-retry");
                    if let Err(e) = state.loop_handle.enable(&token) {
                        tracing::error!("cannot read the launcher channel again: {e}");
                    }
                    TimeoutAction::Drop
                });
        match timer {
            Ok(_) => PostAction::Disable,
            Err(e) => {
                tracing::error!("cannot insert the launcher channel's back-off timer: {e}");
                PostAction::Continue
            }
        }
    }

    /// The launcher is gone: no window manager or lock program can come any
    /// more.
    fn launcher_gone(&mut self, why: &str) {
        let Some(l) = self.launcher.as_mut() else {
            return;
        };
        l.gone = true;
        l.token = None;
        if self.kiosk {
            tracing::warn!("{why}: no more trusted clients (kiosk mode goes on)");
            return;
        }
        tracing::error!("{why}: no window manager or lock program can come any more");
        self.launcher_stop_if_gone();
    }

    /// Stops limen when the launcher is gone, unless the session is locked:
    /// the lock stays until its program unlocks (`docs/lock-security.md`),
    /// and this is called again then.
    pub(crate) fn launcher_stop_if_gone(&mut self) {
        let kiosk = self.kiosk;
        let locked = self.scene.lock.is_locked();
        let Some(l) = self.launcher.as_mut() else {
            return;
        };
        if !l.gone || l.stopping || kiosk {
            return;
        }
        if locked {
            tracing::warn!(
                "the launcher is gone while the session is locked: it stays locked; \
                 limen stops when the lock program unlocks"
            );
            return;
        }
        tracing::error!(
            status = crate::EXIT_LAUNCHER_GONE,
            "the session launcher is gone; stopping"
        );
        l.stopping = true;
        self.loop_signal.stop();
    }

    /// Whether limen stops (or stopped) because the launcher is gone.
    pub fn launcher_lost(&self) -> bool {
        self.launcher.as_ref().is_some_and(|l| l.stopping)
    }

    /// Sends `byte` to the launcher, if there is one (see the module
    /// documentation).
    pub(crate) fn launcher_reply(&mut self, byte: u8) {
        if let Some(l) = self.launcher.as_mut() {
            l.reply(byte);
        }
    }

    /// The portal's process the launcher handed in, as a pidfd.
    fn launcher_portal(&mut self, fd: OwnedFd) {
        match pidfd_pid(&fd) {
            Some(pid) if !crate::input::program::ended(&fd) => {
                tracing::info!(pid, "the portal's process from the launcher");
                self.portal_process = Some(fd);
                self.launcher_reply(ROLE_PORTAL);
            }
            _ => {
                tracing::warn!("a portal message without a running process's pidfd: refused");
                self.launcher_reply(REPLY_REFUSED);
            }
        }
    }

    /// Whether `stream`'s peer is the portal's process the launcher handed
    /// in: that process still runs (so its number is not another's), the
    /// connection's credentials name it, and the process that connected
    /// still runs too (one that connected and died before the portal took
    /// its number is not the portal).
    pub(crate) fn portal_connection(&self, stream: &UnixStream) -> bool {
        let Some(portal) = &self.portal_process else {
            return false;
        };
        if crate::input::program::ended(portal) {
            return false;
        }
        let Some(pid) = pidfd_pid(portal) else {
            return false;
        };
        let named = rustix::net::sockopt::socket_peercred(stream)
            .is_ok_and(|c| c.pid.as_raw_nonzero().get() == pid);
        named
            && crate::input::program::peer_pidfd(stream)
                .is_none_or(|peer| !crate::input::program::ended(&peer))
    }

    /// A client the launcher handed over.
    fn launcher_client(&mut self, role: u8, fd: Option<OwnedFd>) {
        let Some(fd) = fd else {
            tracing::warn!(role, "a launcher message without a descriptor: refused");
            self.launcher_reply(REPLY_REFUSED);
            return;
        };
        if role == ROLE_PORTAL {
            self.launcher_portal(fd);
            return;
        }
        let (privileged, locker) = match role {
            ROLE_WM => (true, false),
            ROLE_LOCK => (false, true),
            _ => {
                tracing::warn!(role, "a launcher message of an unknown role: refused");
                self.launcher_reply(REPLY_REFUSED);
                return;
            }
        };
        let data = ClientState {
            privileged,
            locker,
            trusted: true,
            socket: crate::protocol::wm::socket_inode(fd.as_fd()),
            gone: Some(Arc::clone(&self.clients.selection.client_gone)),
            withheld: Arc::clone(&self.withheld_globals),
            material_shaders: Some(self.material_shaders_allowed()),
            ..ClientState::default()
        };
        match self
            .display_handle
            .insert_client(UnixStream::from(fd), Arc::new(data))
        {
            Ok(_) => {
                tracing::info!(
                    role = if locker { "lock" } else { "window manager" },
                    "a trusted client from the launcher"
                );
                self.launcher_reply(role);
            }
            Err(err) => {
                tracing::warn!("cannot add the launcher's client: {err}");
                self.launcher_reply(REPLY_REFUSED);
            }
        }
    }
}

/// The process number a pidfd names (`/proc/self/fdinfo`), if it is one
/// of a process that has not been reaped.
fn pidfd_pid(fd: &OwnedFd) -> Option<i32> {
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", fd.as_raw_fd())).ok()?;
    let pid: i32 = info
        .lines()
        .find_map(|l| l.strip_prefix("Pid:"))?
        .trim()
        .parse()
        .ok()?;
    (pid > 0).then_some(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_back_off_doubles_up_to_four_seconds() {
        let waits: Vec<u64> = (1..=MAX_READ_FAILURES)
            .map(|n| backoff(n).as_millis() as u64)
            .collect();
        assert_eq!(waits, [250, 500, 1000, 2000, 4000, 4000, 4000, 4000]);
    }

    /// An unread reply never blocks: the socket fills, the rest is dropped.
    #[test]
    fn replies_a_launcher_never_reads_are_dropped() {
        let (ours, _theirs) = UnixStream::pair().unwrap();
        ours.set_nonblocking(true).unwrap();
        let mut launcher = Launcher {
            reply: ours,
            token: None,
            failures: 0,
            gone: false,
            stopping: false,
            dropped_replies: 0,
            fail_reads: 0,
        };
        let start = std::time::Instant::now();
        for _ in 0..1_000_000 {
            launcher.reply(REPLY_LOCKED);
            if launcher.dropped_replies > 10 {
                break;
            }
        }
        assert!(launcher.dropped_replies > 10, "the buffer never filled");
        assert!(start.elapsed() < Duration::from_secs(10));
    }
}
