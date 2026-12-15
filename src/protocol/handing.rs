//! The shell channel (`--shell-fd N`): how the program that starts
//! VictiDE's scenes (victi-shell's supervisor) hands limen their
//! connections, so that "VictiDE's own" is a property of a connection limen
//! made itself, and never of what a client says.
//!
//! Who starts limen (the session launcher, or a test playing it) makes a
//! Unix stream socket pair, passes one end to limen (`--shell-fd N`; limen
//! marks it close-on-exec at once) and gives the other to the shell
//! (victi-shell's `--shell-fd`), which keeps it close-on-exec too: nothing
//! the shell starts inherits it. For each scene process it starts, the
//! shell makes a new socket pair, sends one end to limen over the channel
//! and gives the other to the scene as `WAYLAND_SOCKET`. A program that was
//! not handed a connection so connects to the Wayland socket like any
//! other, and is a stranger, whatever its file name, its arguments or its
//! environment say: a program that leaves the shell's ancestry and runs
//! `scaena --own-scene --answer-as victi-polkit` gains nothing by it.
//!
//! **Messages.** Five bytes each: a role byte, then a number (`u32`,
//! little-endian) the shell chooses; a role that hands a connection comes
//! with exactly one descriptor (`SCM_RIGHTS`) on its first byte:
//!
//! - [`ROLE_OWN`] (`o`) + descriptor: one of VictiDE's own scene processes
//!   (its scene hosts, a scene of its own in a process of its own). Its
//!   surfaces are VictiDE's (no band while they hold the keyboard), and its
//!   password dialogs (the namespaces of `input::exclusive`) are protected.
//! - [`ROLE_LOOK`] (`h`) + descriptor: a look's scene process (the host of a
//!   look's parts, a part's own process, a shell look's scene): held as a
//!   look's is (`input::program::Program::Look`), known by the number for
//!   the summons below.
//! - [`ROLE_SYSTEM_LOOK`] (`v`) + descriptor: the same, for a look the
//!   shell runs from the system's looks folder, VictiDE's own package's
//!   (the shell decides it from where it found the look, and only a look
//!   of parts whose every file root alone may change passes): held exactly
//!   as a look's is, for the keyboard and everything else, but VictiDE's
//!   own for the band (`input::exclusive`), which is not drawn while it
//!   has the keys. Nothing the look says or does gives it this: only the
//!   shell's choice of role, on this channel, for a connection it made.
//! - [`ROLE_SUMMON`] (`s`), no descriptor: the person opened a look's scene
//!   on the connection handed in with this number (a key of theirs, a
//!   press on one of VictiDE's scenes that opens it): it may take the
//!   keyboard as if pressed (`input::rights`).
//!
//! Anything else is refused (its descriptor closed). limen answers each
//! message on the same socket with one byte, the role, or
//! [`REPLY_REFUSED`] (`?`), sent without blocking and dropped when the
//! shell does not read them. The channel closing (the shell and the
//! launcher both gone) ends nothing: connections handed in keep what they
//! were given.

use std::{
    io::{IoSlice, IoSliceMut},
    mem::MaybeUninit,
    os::{fd::OwnedFd, unix::net::UnixStream},
    sync::Arc,
};

use calloop::{Interest, Mode as PollMode, PostAction, generic::Generic};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};

use crate::{Limen, state::ClientState};

/// The role byte of one of VictiDE's own scene processes.
pub const ROLE_OWN: u8 = b'o';
/// The role byte of a look's scene process.
pub const ROLE_LOOK: u8 = b'h';
/// The role byte of a look's scene process, of a look the shell runs from
/// the system's looks folder.
pub const ROLE_SYSTEM_LOOK: u8 = b'v';
/// The role byte of a summon (no descriptor).
pub const ROLE_SUMMON: u8 = b's';
/// Reply: a message was refused.
pub const REPLY_REFUSED: u8 = b'?';

/// The length of a message.
pub const MESSAGE: usize = 5;

/// What a connection handed in over the shell channel is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Handed {
    /// Not handed in: connected to the socket like any program.
    #[default]
    No,
    /// One of VictiDE's own scene processes.
    Own,
    /// A look's scene process, with the shell's number for it.
    Look(u32),
    /// A look's scene process of a look from the system's looks folder,
    /// with the shell's number for it: a look's in every way but the band.
    SystemLook(u32),
}

impl Handed {
    /// The shell's number for a look's scene process, of either standing.
    pub fn look_number(self) -> Option<u32> {
        match self {
            Handed::Look(n) | Handed::SystemLook(n) => Some(n),
            Handed::No | Handed::Own => None,
        }
    }
}

/// Sends one message over the shell channel: `role`, `number`, and
/// `client_end` (one end of a connected socket pair) when the role hands a
/// connection. What the shell does; tests use it too.
pub fn send(
    channel: &UnixStream,
    role: u8,
    number: u32,
    client_end: Option<std::os::fd::BorrowedFd<'_>>,
) -> std::io::Result<()> {
    let mut bytes = [0u8; MESSAGE];
    bytes[0] = role;
    bytes[1..].copy_from_slice(&number.to_le_bytes());
    let fds: Vec<_> = client_end.into_iter().collect();
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = SendAncillaryBuffer::new(&mut space);
    if !fds.is_empty() {
        control.push(SendAncillaryMessage::ScmRights(&fds));
    }
    let sent = sendmsg(
        channel,
        &[IoSlice::new(&bytes)],
        &mut control,
        SendFlags::NOSIGNAL,
    )?;
    if sent != MESSAGE {
        // A stream socket that took part of it: the rest without the
        // descriptor, which went with the first byte.
        let mut rest = &bytes[sent..];
        while !rest.is_empty() {
            let n = rustix::net::send(channel, rest, SendFlags::NOSIGNAL)?;
            rest = &rest[n..];
        }
    }
    Ok(())
}

/// The shell channel as limen holds it: a message read in part, with the
/// descriptor that came with its first byte.
#[derive(Debug)]
pub struct ShellChannel {
    /// limen's end, for the replies (the source reads a duplicate).
    reply: UnixStream,
    partial: Vec<u8>,
    fd: Option<OwnedFd>,
    /// The channel is closed.
    pub gone: bool,
}

impl ShellChannel {
    fn reply(&self, byte: u8) {
        if self.gone {
            return;
        }
        if let Err(err) = rustix::net::send(
            &self.reply,
            &[byte],
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        ) && err != rustix::io::Errno::AGAIN
        {
            tracing::debug!("a reply on the shell channel was not sent: {err}");
        }
    }
}

/// One read: bytes, with a descriptor if one came.
enum Read {
    Bytes(Vec<u8>, Option<OwnedFd>),
    WouldBlock,
    Closed,
}

fn read(channel: &UnixStream, want: usize) -> std::io::Result<Read> {
    let mut bytes = vec![0u8; want];
    let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
    let mut control = RecvAncillaryBuffer::new(&mut space);
    let message = match recvmsg(
        channel,
        &mut [IoSliceMut::new(&mut bytes)],
        &mut control,
        RecvFlags::DONTWAIT | RecvFlags::CMSG_CLOEXEC,
    ) {
        Ok(message) => message,
        Err(rustix::io::Errno::AGAIN | rustix::io::Errno::INTR) => return Ok(Read::WouldBlock),
        Err(rustix::io::Errno::CONNRESET) => return Ok(Read::Closed),
        Err(err) => return Err(err.into()),
    };
    if message.bytes == 0 {
        return Ok(Read::Closed);
    }
    bytes.truncate(message.bytes);
    // At most one descriptor fits; more are closed by the kernel.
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
    Ok(Read::Bytes(bytes, fd))
}

impl Limen {
    /// Serves the shell channel `fd` (`--shell-fd`).
    pub(crate) fn listen_shell_channel(&mut self, fd: OwnedFd) -> anyhow::Result<()> {
        rustix::io::fcntl_setfd(&fd, rustix::io::FdFlags::CLOEXEC)
            .map_err(|e| anyhow::anyhow!("--shell-fd: {e}"))?;
        let mode = rustix::fs::fstat(&fd)?.st_mode;
        anyhow::ensure!(
            rustix::fs::FileType::from_raw_mode(mode) == rustix::fs::FileType::Socket,
            "--shell-fd is not a socket"
        );
        let channel = UnixStream::from(fd);
        channel.set_nonblocking(true)?;
        let reply = channel.try_clone()?;
        self.loop_handle
            .insert_source(
                Generic::new(channel, Interest::READ, PollMode::Level),
                |_, channel, state| {
                    crate::wakes::woke("shell-channel");
                    Ok(state.shell_channel_readable(channel))
                },
            )
            .map_err(|e| anyhow::anyhow!("inserting the shell channel: {e}"))?;
        self.shell_channel = Some(ShellChannel {
            reply,
            partial: Vec::new(),
            fd: None,
            gone: false,
        });
        Ok(())
    }

    fn shell_channel_readable(&mut self, channel: &UnixStream) -> PostAction {
        loop {
            let want = self
                .shell_channel
                .as_ref()
                .map_or(MESSAGE, |c| MESSAGE - c.partial.len());
            match read(channel, want) {
                Ok(Read::Bytes(bytes, fd)) => {
                    let Some(c) = self.shell_channel.as_mut() else {
                        return PostAction::Remove;
                    };
                    if let Some(fd) = fd {
                        if c.partial.is_empty() && c.fd.is_none() {
                            c.fd = Some(fd);
                        } else {
                            // A descriptor that does not start a message:
                            // closed (dropped here).
                            tracing::warn!("a descriptor in the middle of a shell channel message");
                        }
                    }
                    c.partial.extend_from_slice(&bytes);
                    if c.partial.len() == MESSAGE {
                        let message = std::mem::take(&mut c.partial);
                        let fd = c.fd.take();
                        let role = message[0];
                        let number =
                            u32::from_le_bytes([message[1], message[2], message[3], message[4]]);
                        self.shell_message(role, number, fd);
                    }
                }
                Ok(Read::WouldBlock) => return PostAction::Continue,
                Ok(Read::Closed) => {
                    tracing::info!("the shell channel closed");
                    if let Some(c) = self.shell_channel.as_mut() {
                        c.gone = true;
                    }
                    return PostAction::Remove;
                }
                Err(err) => {
                    tracing::warn!("reading the shell channel: {err}; it is not read any more");
                    if let Some(c) = self.shell_channel.as_mut() {
                        c.gone = true;
                    }
                    return PostAction::Remove;
                }
            }
        }
    }

    fn shell_reply(&self, byte: u8) {
        if let Some(c) = &self.shell_channel {
            c.reply(byte);
        }
    }

    /// One message of the shell channel (see the module documentation).
    fn shell_message(&mut self, role: u8, number: u32, fd: Option<OwnedFd>) {
        let handed = match (role, &fd) {
            (ROLE_OWN, Some(_)) => Handed::Own,
            (ROLE_LOOK, Some(_)) => Handed::Look(number),
            (ROLE_SYSTEM_LOOK, Some(_)) => Handed::SystemLook(number),
            (ROLE_SUMMON, None) => {
                self.rights.summoned(number);
                self.shell_reply(ROLE_SUMMON);
                return;
            }
            _ => {
                tracing::warn!(
                    role,
                    "a shell channel message of an unknown role, or with a descriptor it should not have, or without one: refused"
                );
                self.shell_reply(REPLY_REFUSED);
                return;
            }
        };
        let Some(fd) = fd else { return };
        // Only a socket can be a connection.
        let socket = rustix::fs::fstat(&fd).is_ok_and(|s| {
            rustix::fs::FileType::from_raw_mode(s.st_mode) == rustix::fs::FileType::Socket
        });
        if !socket {
            tracing::warn!(
                role,
                "a shell channel descriptor that is not a socket: refused"
            );
            self.shell_reply(REPLY_REFUSED);
            return;
        }
        let program = match handed {
            Handed::Look(_) | Handed::SystemLook(_) => crate::input::program::Program::Look,
            _ => crate::input::program::Program::Other,
        };
        let data = ClientState {
            handed,
            program,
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
                tracing::info!(?handed, "a scene's connection from the shell");
                self.shell_reply(role);
            }
            Err(err) => {
                tracing::warn!("cannot add the shell's client: {err}");
                self.shell_reply(REPLY_REFUSED);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::AsFd;

    /// A message arrives whole whichever way the stream cut it, and the
    /// descriptor stays with its first byte.
    #[test]
    fn a_message_is_five_bytes_and_its_descriptor() {
        let (a, b) = UnixStream::pair().unwrap();
        b.set_nonblocking(true).unwrap();
        let (end, _other) = UnixStream::pair().unwrap();
        send(&a, ROLE_LOOK, 0x0102_0304, Some(end.as_fd())).unwrap();
        let Read::Bytes(bytes, fd) = read(&b, MESSAGE).unwrap() else {
            panic!("nothing read");
        };
        assert_eq!(bytes, [b'h', 4, 3, 2, 1]);
        assert!(fd.is_some());
        send(&a, ROLE_SUMMON, 7, None).unwrap();
        let Read::Bytes(bytes, fd) = read(&b, MESSAGE).unwrap() else {
            panic!("nothing read");
        };
        assert_eq!(bytes, [b's', 7, 0, 0, 0]);
        assert!(fd.is_none());
        assert!(matches!(read(&b, MESSAGE).unwrap(), Read::WouldBlock));
        drop(a);
        assert!(matches!(read(&b, MESSAGE).unwrap(), Read::Closed));
    }

    /// A look's scene of either standing is known by its number for the
    /// summons; the roles are told apart by their byte alone.
    #[test]
    fn a_system_looks_scene_is_a_looks_by_its_number() {
        assert_eq!(Handed::Look(3).look_number(), Some(3));
        assert_eq!(Handed::SystemLook(4).look_number(), Some(4));
        assert_eq!(Handed::Own.look_number(), None);
        assert_eq!(Handed::No.look_number(), None);
        let roles = [
            ROLE_OWN,
            ROLE_LOOK,
            ROLE_SYSTEM_LOOK,
            ROLE_SUMMON,
            REPLY_REFUSED,
        ];
        for (i, a) in roles.iter().enumerate() {
            assert!(roles[i + 1..].iter().all(|b| b != a), "{}", *a as char);
        }
    }
}
