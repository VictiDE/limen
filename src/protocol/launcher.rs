//! The launcher channel (`--launcher-fd N`): how the session launcher hands
//! limen the connections of the two programs it trusts, the window manager
//! and the lock program, so that no other process can become either
//!.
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
//!
//! Anything else is ignored (its descriptor closed). With the channel limen
//! binds no window-manager socket at all, so there is no path a process
//! could connect to early and wait on; it prints `LIMEN_WM_DISPLAY=` with
//! an empty value. When the launcher closes its end, limen goes on; it just
//! gets no new trusted clients.
//!
//! Trusted clients do not count against the per-process connection limits
//! (`protocol::limits`): a restarted lock program must always get in.

use std::{
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    sync::Arc,
};

use calloop::{Interest, Mode as PollMode, PostAction, generic::Generic};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::{Limen, state::ClientState};

/// The role byte of the window manager.
pub const ROLE_WM: u8 = b'w';
/// The role byte of the lock program.
pub const ROLE_LOCK: u8 = b'l';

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
    Client(u8, Option<OwnedFd>),
    WouldBlock,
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
    Ok(Received::Client(role[0], fd))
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
        self.loop_handle
            .insert_source(
                Generic::new(channel, Interest::READ, PollMode::Level),
                |_, channel, state| {
                    loop {
                        match receive(channel) {
                            Ok(Received::Client(role, fd)) => state.launcher_client(role, fd),
                            Ok(Received::WouldBlock) => return Ok(PostAction::Continue),
                            Ok(Received::Closed) => {
                                tracing::warn!(
                                    "the launcher closed its channel: no more trusted clients"
                                );
                                return Ok(PostAction::Remove);
                            }
                            Err(err) => {
                                // Never fatal (security review).
                                tracing::error!("reading the launcher channel: {err}");
                                return Ok(PostAction::Remove);
                            }
                        }
                    }
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the launcher channel: {e}"))?;
        Ok(())
    }

    /// A client the launcher handed over.
    fn launcher_client(&mut self, role: u8, fd: Option<OwnedFd>) {
        let Some(fd) = fd else {
            tracing::warn!(role, "a launcher message without a descriptor: ignored");
            return;
        };
        let (privileged, locker) = match role {
            ROLE_WM => (true, false),
            ROLE_LOCK => (false, true),
            _ => {
                tracing::warn!(role, "a launcher message of an unknown role: ignored");
                return;
            }
        };
        let data = ClientState {
            privileged,
            locker,
            trusted: true,
            gone: Some(Arc::clone(&self.clients.selection.client_gone)),
            ..ClientState::default()
        };
        match self
            .display_handle
            .insert_client(UnixStream::from(fd), Arc::new(data))
        {
            Ok(_) => tracing::info!(
                role = if locker { "lock" } else { "window manager" },
                "a trusted client from the launcher"
            ),
            Err(err) => tracing::warn!("cannot add the launcher's client: {err}"),
        }
    }
}
