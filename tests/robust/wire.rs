//! The Wayland wire format, spoken over a raw socket: messages are encoded
//! and decoded by hand (from [`crate::proto`]), so that the fuzzer can send
//! anything, well-formed or not, and see every event, including the error
//! that ends the connection.

use std::{
    collections::VecDeque,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    path::Path,
};

use crate::proto::{Msg, Ty};

/// A value of one argument.
#[derive(Debug)]
pub enum Val {
    I(i32),
    U(u32),
    /// Raw 24.8 fixed point.
    F(i32),
    S(Option<Vec<u8>>),
    O(u32),
    N(u32),
    A(Vec<u8>),
    H(OwnedFd),
}

impl Val {
    pub fn short(&self) -> String {
        match self {
            Val::I(v) => v.to_string(),
            Val::U(v) => format!("{v}u"),
            Val::F(v) => format!("{:.3}f", f64::from(*v) / 256.0),
            Val::S(None) => "null".into(),
            Val::S(Some(s)) if s.len() > 24 => format!("\"{}…\"({})", lossy(&s[..24]), s.len()),
            Val::S(Some(s)) => format!("{:?}", lossy(s)),
            Val::O(0) => "null".into(),
            Val::O(id) => format!("@{id}"),
            Val::N(id) => format!("new@{id}"),
            Val::A(a) => format!("[{} bytes]", a.len()),
            Val::H(fd) => format!("fd{}", fd.as_raw_fd()),
        }
    }

    pub fn as_u32(&self) -> Option<u32> {
        match self {
            Val::U(v) | Val::O(v) | Val::N(v) => Some(*v),
            Val::I(v) | Val::F(v) => Some(*v as u32),
            _ => None,
        }
    }

    pub fn as_i32(&self) -> Option<i32> {
        self.as_u32().map(|v| v as i32)
    }

    pub fn as_str(&self) -> Option<String> {
        match self {
            Val::S(Some(s)) => Some(lossy(s)),
            _ => None,
        }
    }
}

fn lossy(s: &[u8]) -> String {
    String::from_utf8_lossy(s).into_owned()
}

/// Encodes a message; the fds go separately.
pub fn encode(object: u32, opcode: u16, args: Vec<Val>) -> (Vec<u8>, Vec<OwnedFd>) {
    let mut body = Vec::new();
    let mut fds = Vec::new();
    for arg in args {
        match arg {
            Val::I(v) => body.extend_from_slice(&v.to_ne_bytes()),
            Val::U(v) | Val::O(v) | Val::N(v) => body.extend_from_slice(&v.to_ne_bytes()),
            Val::F(v) => body.extend_from_slice(&v.to_ne_bytes()),
            Val::S(None) => body.extend_from_slice(&0u32.to_ne_bytes()),
            Val::S(Some(s)) => {
                body.extend_from_slice(&(s.len() as u32 + 1).to_ne_bytes());
                body.extend_from_slice(&s);
                body.push(0);
                pad(&mut body);
            }
            Val::A(a) => {
                body.extend_from_slice(&(a.len() as u32).to_ne_bytes());
                body.extend_from_slice(&a);
                pad(&mut body);
            }
            Val::H(fd) => fds.push(fd),
        }
    }
    let mut msg = Vec::with_capacity(body.len() + 8);
    msg.extend_from_slice(&object.to_ne_bytes());
    let size = (body.len() + 8) as u32;
    msg.extend_from_slice(&((size << 16) | u32::from(opcode)).to_ne_bytes());
    msg.extend_from_slice(&body);
    (msg, fds)
}

fn pad(v: &mut Vec<u8>) {
    while !v.len().is_multiple_of(4) {
        v.push(0);
    }
}

/// Decodes the arguments of an event of `msg` from `body`, taking fds from
/// `fds`. `None` if the body does not fit the signature.
pub fn decode(msg: &Msg, body: &[u8], fds: &mut VecDeque<OwnedFd>) -> Option<Vec<Val>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    let word = |at: &mut usize| -> Option<u32> {
        let b = body.get(*at..*at + 4)?;
        *at += 4;
        Some(u32::from_ne_bytes(b.try_into().unwrap()))
    };
    for arg in &msg.args {
        let v = match arg.ty {
            Ty::Int => Val::I(word(&mut at)? as i32),
            Ty::Uint => Val::U(word(&mut at)?),
            Ty::Fixed => Val::F(word(&mut at)? as i32),
            Ty::Obj => Val::O(word(&mut at)?),
            Ty::New => Val::N(word(&mut at)?),
            Ty::Str => {
                let len = word(&mut at)? as usize;
                if len == 0 {
                    Val::S(None)
                } else {
                    let s = body.get(at..at + len - 1)?.to_vec();
                    at += len.div_ceil(4) * 4;
                    Val::S(Some(s))
                }
            }
            Ty::Arr => {
                let len = word(&mut at)? as usize;
                let a = body.get(at..at + len)?.to_vec();
                at += len.div_ceil(4) * 4;
                Val::A(a)
            }
            Ty::Fd => Val::H(fds.pop_front()?),
        };
        out.push(v);
    }
    (at == body.len()).then_some(out)
}

/// The most fds one `sendmsg` carries (libwayland's limit).
pub const MAX_FDS: usize = 28;
/// The most bytes one `sendmsg` carries, so that a message's fds arrive
/// with its first byte.
const CHUNK: usize = 4096;

/// A raw client connection.
pub struct Conn {
    pub stream: UnixStream,
    /// Messages not sent yet, each with its fds.
    out: VecDeque<(Vec<u8>, Vec<OwnedFd>)>,
    inbuf: Vec<u8>,
    pub in_fds: VecDeque<OwnedFd>,
    /// The compositor closed the connection.
    pub eof: bool,
    pub bytes_sent: u64,
}

impl Conn {
    pub fn connect(path: &Path) -> io::Result<Self> {
        let stream = UnixStream::connect(path)?;
        stream.set_nonblocking(true)?;
        Ok(Self::from_stream(stream))
    }

    pub fn from_stream(stream: UnixStream) -> Self {
        Self {
            stream,
            out: VecDeque::new(),
            inbuf: Vec::new(),
            in_fds: VecDeque::new(),
            eof: false,
            bytes_sent: 0,
        }
    }

    pub fn queue(&mut self, bytes: Vec<u8>, fds: Vec<OwnedFd>) {
        self.out.push_back((bytes, fds));
    }

    /// Bytes waiting to be sent.
    pub fn pending(&self) -> usize {
        self.out.iter().map(|(b, _)| b.len()).sum()
    }

    /// Sends what it can without blocking. `Ok(true)` when everything went.
    pub fn flush(&mut self) -> io::Result<bool> {
        while !self.out.is_empty() {
            // Gather whole messages up to the chunk and fd limits.
            let mut bytes = Vec::new();
            let mut fds: Vec<RawFd> = Vec::new();
            for (n, (b, f)) in self.out.iter().enumerate() {
                if n > 0 && (bytes.len() + b.len() > CHUNK || fds.len() + f.len() > MAX_FDS) {
                    break;
                }
                bytes.extend_from_slice(b);
                fds.extend(f.iter().map(|f| f.as_raw_fd()));
            }
            match send_with_fds(self.stream.as_raw_fd(), &bytes, &fds) {
                Ok(sent) => {
                    self.bytes_sent += sent as u64;
                    let mut left = sent;
                    // Drop the messages sent in full; keep the rest of a
                    // partly sent one (its fds went with its first byte).
                    while left > 0 {
                        let (b, f) = self.out.front_mut().unwrap();
                        if left >= b.len() {
                            left -= b.len();
                            self.out.pop_front();
                        } else {
                            b.drain(..left);
                            f.clear();
                            left = 0;
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    /// Writes raw bytes with fds in one `sendmsg`, bypassing the queue
    /// (malformed data). Returns how much went.
    pub fn send_raw(&mut self, bytes: &[u8], fds: &[RawFd]) -> io::Result<usize> {
        send_with_fds(self.stream.as_raw_fd(), bytes, fds)
    }

    /// Reads what has arrived. Returns whether anything did.
    pub fn read(&mut self) -> io::Result<bool> {
        let mut any = false;
        loop {
            let mut buf = vec![0u8; 65536];
            match recv_with_fds(self.stream.as_raw_fd(), &mut buf, &mut self.in_fds) {
                Ok(0) => {
                    self.eof = true;
                    return Ok(any);
                }
                Ok(n) => {
                    any = true;
                    self.inbuf.extend_from_slice(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(any),
                Err(e) if e.kind() == io::ErrorKind::ConnectionReset => {
                    self.eof = true;
                    return Ok(any);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The next whole message: sender, opcode, body.
    pub fn next_message(&mut self) -> Option<(u32, u16, Vec<u8>)> {
        if self.inbuf.len() < 8 {
            return None;
        }
        let id = u32::from_ne_bytes(self.inbuf[0..4].try_into().unwrap());
        let word = u32::from_ne_bytes(self.inbuf[4..8].try_into().unwrap());
        let size = (word >> 16) as usize;
        let opcode = (word & 0xffff) as u16;
        if size < 8 {
            // Garbage from the compositor: drop everything.
            self.inbuf.clear();
            return Some((id, opcode, Vec::new()));
        }
        if self.inbuf.len() < size {
            return None;
        }
        let body = self.inbuf[8..size].to_vec();
        self.inbuf.drain(..size);
        Some((id, opcode, body))
    }
}

fn send_with_fds(sock: RawFd, bytes: &[u8], fds: &[RawFd]) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: bytes.as_ptr() as *mut libc::c_void,
        iov_len: bytes.len(),
    };
    let space = if fds.is_empty() {
        0
    } else {
        // SAFETY: CMSG_SPACE only computes a size.
        unsafe { libc::CMSG_SPACE(std::mem::size_of_val(fds) as u32) as usize }
    };
    let mut cbuf = vec![0u64; space.div_ceil(8)];
    // SAFETY: a zeroed msghdr is valid; the pointers set below outlive the
    // call.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    if !fds.is_empty() {
        msg.msg_control = cbuf.as_mut_ptr().cast();
        msg.msg_controllen = space as _;
        // SAFETY: the control buffer has room for one header with the fds.
        unsafe {
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(
                fds.as_ptr(),
                libc::CMSG_DATA(c).cast::<RawFd>(),
                fds.len(),
            );
        }
    }
    // SAFETY: msg points at valid buffers.
    let n = unsafe { libc::sendmsg(sock, &msg, libc::MSG_NOSIGNAL | libc::MSG_DONTWAIT) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

fn recv_with_fds(sock: RawFd, buf: &mut [u8], fds: &mut VecDeque<OwnedFd>) -> io::Result<usize> {
    let mut iov = libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    };
    let mut cbuf = vec![0u64; 256];
    // SAFETY: as in `send_with_fds`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cbuf.as_mut_ptr().cast();
    msg.msg_controllen = (cbuf.len() * 8) as _;
    // SAFETY: msg points at valid buffers.
    let n = unsafe { libc::recvmsg(sock, &mut msg, libc::MSG_DONTWAIT | libc::MSG_CMSG_CLOEXEC) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: walking the control messages the kernel wrote.
    unsafe {
        let mut c = libc::CMSG_FIRSTHDR(&msg);
        while !c.is_null() {
            if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(c).cast::<RawFd>();
                let len = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                for i in 0..len / std::mem::size_of::<RawFd>() {
                    fds.push_back(OwnedFd::from_raw_fd(*data.add(i)));
                }
            }
            c = libc::CMSG_NXTHDR(&msg, c);
        }
    }
    Ok(n as usize)
}
