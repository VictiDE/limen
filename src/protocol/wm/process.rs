//! Which process the window manager is, for the CPU time that tells a slow
//! window manager from a stuck one (see the module documentation of
//! `protocol::wm`).
//!
//! A client's credentials (`SO_PEERCRED`) name the process that made the
//! connection, which for a socket pair is the one that made the pair. The
//! session launcher makes the pair of a window manager it starts, hands one
//! end to limen and the other to the window manager (`protocol::launcher`):
//! the credentials are the launcher's. limen used to read the launcher's
//! CPU time as the window manager's; the launcher hardly uses any, so a
//! window manager that was busy (drawing its frames on a software renderer)
//! looked stuck, and was ended at the first look, 10 s into an update (found in
//! a soak run: `waited=10.000101577s`).
//!
//! For a client handed in by the launcher, the window manager is found by
//! its end of the pair instead: the kernel says which socket is the peer of
//! limen's end (`sock_diag`, `UNIX_DIAG_PEER`), and the process holding it
//! is looked for among the launcher's children first, then among every
//! process limen may look into. Found once, when the window manager binds.

use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};

/// The inode of a socket: what `/proc/PID/fd/N` names it by (`socket:[N]`)
/// and what `sock_diag` takes.
#[allow(
    clippy::unnecessary_cast,
    reason = "an inode number is not 64 bits on every target"
)]
pub(crate) fn socket_inode(fd: BorrowedFd<'_>) -> Option<u64> {
    rustix::fs::fstat(fd).ok().map(|st| st.st_ino as u64)
}

/// The inode of the other end of a Unix stream socket, from the kernel's
/// socket diagnostics (needs `unix_diag`, which the kernel loads itself).
pub(crate) fn peer_inode(inode: u64) -> Option<u64> {
    const SOCK_DIAG_BY_FAMILY: u16 = 20;
    const UDIAG_SHOW_PEER: u32 = 0x4;
    const UNIX_DIAG_PEER: u16 = 2;
    const NLMSG_ERROR: u16 = 2;
    const HEADER: usize = 16;
    const MESSAGE: usize = 16;

    let inode = u32::try_from(inode).ok()?;
    // SAFETY: a plain socket(2); the descriptor is owned from here on.
    let raw = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_DGRAM | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        )
    };
    if raw < 0 {
        return None;
    }
    // SAFETY: just made, owned by nothing else.
    let socket = unsafe { OwnedFd::from_raw_fd(raw) };
    // nlmsghdr (16 bytes), then unix_diag_req (24 bytes).
    let mut request = [0u8; HEADER + 24];
    let length = request.len() as u32;
    request[0..4].copy_from_slice(&length.to_ne_bytes());
    request[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request[6..8].copy_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
    request[8..12].copy_from_slice(&1u32.to_ne_bytes());
    request[HEADER] = libc::AF_UNIX as u8;
    // udiag_states: every state.
    request[HEADER + 4..HEADER + 8].copy_from_slice(&u32::MAX.to_ne_bytes());
    request[HEADER + 8..HEADER + 12].copy_from_slice(&inode.to_ne_bytes());
    request[HEADER + 12..HEADER + 16].copy_from_slice(&UDIAG_SHOW_PEER.to_ne_bytes());
    // udiag_cookie: none (INET_DIAG_NOCOOKIE).
    request[HEADER + 16..HEADER + 24].copy_from_slice(&[0xff; 8]);
    // SAFETY: the buffer is ours and its length is given.
    let sent = unsafe {
        libc::send(
            socket.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
        )
    };
    if sent != request.len() as isize {
        return None;
    }
    let mut reply = [0u8; 1024];
    // A reply that does not come at once never comes: not waited for.
    let mut poll = libc::pollfd {
        fd: socket.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one pollfd of ours.
    if unsafe { libc::poll(&mut poll, 1, 200) } != 1 {
        return None;
    }
    // SAFETY: the buffer is ours and its length is given.
    let n = unsafe {
        libc::recv(
            socket.as_raw_fd(),
            reply.as_mut_ptr().cast(),
            reply.len(),
            0,
        )
    };
    let reply = reply.get(..usize::try_from(n).ok()?)?;
    let u16_at = |o: usize| {
        reply
            .get(o..o + 2)
            .map(|b| u16::from_ne_bytes([b[0], b[1]]))
    };
    let u32_at = |o: usize| {
        reply
            .get(o..o + 4)
            .map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]))
    };
    let length = u32_at(0)? as usize;
    if u16_at(4)? == NLMSG_ERROR || length > reply.len() || u32_at(HEADER + 4)? != inode {
        return None;
    }
    // The attributes after unix_diag_msg, each aligned to 4 bytes.
    let mut at = HEADER + MESSAGE;
    while at + 4 <= length {
        let (len, kind) = (u16_at(at)? as usize, u16_at(at + 2)?);
        if len < 4 {
            return None;
        }
        if kind == UNIX_DIAG_PEER {
            return u32_at(at + 4).map(u64::from);
        }
        at += (len + 3) & !3;
    }
    None
}

/// Whether a process has the socket of that inode open.
fn holds(pid: i32, socket: &str) -> bool {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
        return false;
    };
    fds.filter_map(Result::ok)
        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|p| p.as_os_str() == socket))
}

/// A process's children (every thread's), as `/proc` lists them.
fn children(pid: i32) -> Vec<i32> {
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    tasks
        .filter_map(Result::ok)
        .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
        .flat_map(|list| {
            list.split_whitespace()
                .filter_map(|p| p.parse().ok())
                .collect::<Vec<i32>>()
        })
        .collect()
}

/// The process holding the socket of inode `socket` (the window manager's
/// end), but the one that made the pair (`maker`, which may still hold a
/// copy) and limen itself: the maker's children first, then any process.
pub(crate) fn holding(socket: u64, maker: i32) -> Option<i32> {
    let name = format!("socket:[{socket}]");
    let me = std::process::id() as i32;
    let near = children(maker);
    if let Some(pid) = near.iter().copied().find(|&p| p != me && holds(p, &name)) {
        return Some(pid);
    }
    let all = std::fs::read_dir("/proc").ok()?;
    all.filter_map(Result::ok)
        .filter_map(|e| e.file_name().to_str()?.parse::<i32>().ok())
        .filter(|&p| p != me && p != maker && !near.contains(&p))
        .find(|&p| holds(p, &name))
}

/// The CPU time a process has used (user and system), in clock ticks.
pub(crate) fn cpu_time(pid: i32) -> Option<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // The command name (field 2) may hold spaces; the fields after its
    // closing parenthesis are fixed: utime and stime are the 12th and 13th.
    let rest = &stat[stat.rfind(')')? + 1..];
    let mut fields = rest.split_whitespace().skip(11);
    let utime: u64 = fields.next()?.parse().ok()?;
    let stime: u64 = fields.next()?.parse().ok()?;
    Some(utime + stime)
}

/// Clock ticks as milliseconds.
pub(crate) fn ticks_ms(ticks: u64) -> u64 {
    // SAFETY: sysconf only reads a constant of the system.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hz = u64::try_from(hz).ok().filter(|&h| h > 0).unwrap_or(100);
    ticks * 1000 / hz
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsFd;
    use std::os::unix::net::UnixStream;

    use super::*;

    /// The pair's ends are each other's peers, and the process holding the
    /// other end is found: here this one (the search leaves limen out, so
    /// it is asked for its children's and every process's but its own).
    #[test]
    fn the_other_end_of_a_pair_is_found() {
        let (ours, theirs) = UnixStream::pair().unwrap();
        let (a, b) = (
            socket_inode(ours.as_fd()).unwrap(),
            socket_inode(theirs.as_fd()).unwrap(),
        );
        let Some(peer) = peer_inode(a) else {
            eprintln!("no unix_diag here: skipped");
            return;
        };
        assert_eq!(peer, b);
        assert_eq!(peer_inode(b), Some(a));
        assert!(holds(std::process::id() as i32, &format!("socket:[{b}]")));
        // A child holding the other end is found from its parent.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::from(OwnedFd::from(theirs)))
            .spawn()
            .unwrap();
        let found = holding(b, std::process::id() as i32);
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(found, Some(child.id() as i32));
    }

    #[test]
    fn cpu_time_is_read() {
        assert!(cpu_time(std::process::id() as i32).is_some());
        assert_eq!(ticks_ms(0), 0);
    }
}
