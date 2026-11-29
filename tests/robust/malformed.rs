//! Malformed wire data: bad lengths, unknown objects and opcodes, missing
//! and extra fds, messages split across writes, garbage, a client that never
//! reads. The compositor must end (or keep) such a client and go on serving
//! everyone else; it never panics, blocks or keeps the client's fds.

use std::{
    os::fd::AsRawFd,
    time::{Duration, Instant},
};

use crate::{
    client::Fuzzer,
    harness::Compositor,
    regress::{mapped_toplevel, start, sync},
    rng::Rng,
    session::fds_named,
    wire::{self, Conn, Val::*},
};

/// A second client that must keep working.
fn other(c: &mut Compositor) -> Fuzzer {
    let runtime = c.runtime_dir().to_path_buf();
    let mut f = Fuzzer::connect(&c.state.socket_path, 1, "other", &runtime);
    f.get_registry();
    sync(c, &mut f);
    f
}

/// Writes `bytes` (with `fds`) raw, then runs the compositor until the
/// client is gone or `timeout` passes. Returns the client.
fn send_raw(c: &mut Compositor, f: &mut Fuzzer, bytes: &[u8], fds: &[i32], timeout: Duration) {
    f.conn.flush().unwrap();
    let mut at = 0;
    while at < bytes.len() {
        match f
            .conn
            .send_raw(&bytes[at..], if at == 0 { fds } else { &[] })
        {
            Ok(n) => at += n,
            Err(_) => break,
        }
        f.turn(c);
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && !f.dead() {
        f.pump(c);
    }
}

fn header(object: u32, opcode: u16, size: u16) -> Vec<u8> {
    let mut v = object.to_ne_bytes().to_vec();
    v.extend_from_slice(&((u32::from(size) << 16) | u32::from(opcode)).to_ne_bytes());
    v
}

#[track_caller]
fn assert_ended(f: &Fuzzer, what: &str) {
    assert!(f.dead(), "{what}: the client was not ended");
}

#[test]
fn bad_sizes_and_unknown_things() {
    let short = Duration::from_millis(500);
    // (what, bytes): each must end the client and nothing else.
    // (A message whose arguments end early is taken as not complete yet:
    // wayland-rs waits for the rest.)
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("size below a header", header(1, 0, 4)),
        ("size of zero", header(1, 0, 0)),
        ("size not a multiple of four", {
            let mut v = header(1, 0, 13);
            v.extend_from_slice(&[0; 5]);
            v
        }),
        ("unknown object", {
            let mut v = header(0x00ab_cdef, 0, 12);
            v.extend_from_slice(&[0; 4]);
            v
        }),
        ("unknown opcode", {
            let mut v = header(1, 77, 12);
            v.extend_from_slice(&[0; 4]);
            v
        }),
        ("a new id far ahead", {
            let mut v = header(1, 0, 12);
            v.extend_from_slice(&1000u32.to_ne_bytes());
            v
        }),
        ("a new id that exists", {
            let mut v = header(1, 0, 12);
            v.extend_from_slice(&1u32.to_ne_bytes());
            v
        }),
        ("a string without its NUL", {
            let mut v = header(2, 0, 28);
            v.extend_from_slice(&1u32.to_ne_bytes());
            v.extend_from_slice(&4u32.to_ne_bytes());
            v.extend_from_slice(b"wl_c");
            v.extend_from_slice(&1u32.to_ne_bytes());
            v.extend_from_slice(&9u32.to_ne_bytes());
            v
        }),
    ];
    let (mut c, _) = start("malformed-sizes");
    let mut bystander = other(&mut c);
    for (what, bytes) in cases {
        let runtime = c.runtime_dir().to_path_buf();
        let mut f = Fuzzer::connect(&c.state.socket_path, 2, what, &runtime);
        f.get_registry();
        sync(&mut c, &mut f);
        send_raw(&mut c, &mut f, &bytes, &[], short);
        assert_ended(&f, what);
        sync(&mut c, &mut bystander);
    }
    mapped_toplevel(&mut c, &mut bystander, 30, 30);
    assert!(bystander.error.is_none());
    assert_eq!(c.state.guard.caught, 0, "{:?}", c.state.guard.last);
}

#[test]
fn fds_missing_extra_and_too_many() {
    let (mut c, _) = start("malformed-fds");
    let mut bystander = other(&mut c);
    let name = crate::session::memfd_name("malformed");
    let runtime = c.runtime_dir().to_path_buf();
    // wl_shm.create_pool(id, fd, size) without its fd.
    let mut f = Fuzzer::connect(&c.state.socket_path, 2, "no fd", &runtime);
    f.get_registry();
    sync(&mut c, &mut f);
    let shm = f.global("wl_shm").unwrap();
    sync(&mut c, &mut f);
    let id = f.alloc_id();
    let (bytes, _) = wire::encode(shm, 0, vec![N(id), I(4096)]);
    // wayland-rs waits for an fd that has not come yet; the client is
    // stuck, not the compositor.
    send_raw(&mut c, &mut f, &bytes, &[], Duration::from_millis(500));
    drop(f);
    // Extra fds with a request that takes none, then a clean close: the
    // compositor keeps none of them.
    let mut f = Fuzzer::connect(&c.state.socket_path, 3, "extra fds", &runtime);
    f.memfd_name = name;
    f.get_registry();
    sync(&mut c, &mut f);
    let memfds: Vec<_> = (0..wire::MAX_FDS).map(|_| f.memfd(4096)).collect();
    let raw: Vec<i32> = memfds.iter().map(|m| m.as_raw_fd()).collect();
    let cb = f.alloc_id();
    let (bytes, _) = wire::encode(1, 0, vec![N(cb)]);
    send_raw(&mut c, &mut f, &bytes, &raw, Duration::from_millis(200));
    // More fds than one message can carry: the kernel truncates them.
    let many: Vec<_> = (0..200).map(|_| f.memfd(4096)).collect();
    let raw: Vec<i32> = many.iter().map(|m| m.as_raw_fd()).collect();
    let cb = f.alloc_id();
    let (bytes, _) = wire::encode(1, 0, vec![N(cb)]);
    send_raw(&mut c, &mut f, &bytes, &raw, Duration::from_millis(200));
    drop((memfds, many));
    drop(f);
    c.run_until("the client's fds to be closed", |c| {
        c.dispatch(Duration::from_millis(5));
        fds_named(&format!("memfd:{name}")) == 0
    });
    sync(&mut c, &mut bystander);
    assert_eq!(c.state.guard.caught, 0, "{:?}", c.state.guard.last);
}

#[test]
fn messages_split_across_writes() {
    let (mut c, mut f) = start("malformed-split");
    let compositor = f.global("wl_compositor").unwrap();
    sync(&mut c, &mut f);
    // Twenty requests, written a byte at a time with a turn in between.
    let mut bytes = Vec::new();
    for _ in 0..20 {
        let id = f.alloc_id();
        let (b, _) = wire::encode(compositor, 0, vec![N(id)]);
        bytes.extend(b);
        f.objects.insert(
            id,
            crate::client::Obj {
                iface: crate::proto::protocols().get("wl_surface").unwrap(),
                version: 6,
                alive: true,
                info: Default::default(),
            },
        );
    }
    f.conn.flush().unwrap();
    for b in bytes.chunks(1) {
        f.conn.send_raw(b, &[]).unwrap();
        f.turn(&mut c);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    assert_eq!(f.live("wl_surface").len(), 20);
}

#[test]
fn garbage() {
    let (mut c, _) = start("malformed-garbage");
    let mut bystander = other(&mut c);
    let mut rng = Rng::new(42);
    let runtime = c.runtime_dir().to_path_buf();
    for i in 0..50 {
        let mut f = Fuzzer::connect(&c.state.socket_path, i, "garbage", &runtime);
        if i % 2 == 0 {
            f.get_registry();
            sync(&mut c, &mut f);
            f.bind_all();
            sync(&mut c, &mut f);
        }
        let len = rng.range(1, 4000) as usize;
        let mut bytes: Vec<u8> = (0..len).map(|_| rng.u32() as u8).collect();
        if i % 3 == 0 {
            // A plausible header in front.
            let object = rng.range(1, 60) as u32;
            let mut h = header(object, rng.range(0, 8) as u16, (len as u16 + 8) & !3);
            h.extend(bytes);
            bytes = h;
        }
        send_raw(&mut c, &mut f, &bytes, &[], Duration::from_millis(100));
        drop(f);
        if i % 10 == 9 {
            sync(&mut c, &mut bystander);
        }
    }
    sync(&mut c, &mut bystander);
    assert!(bystander.error.is_none());
    assert_eq!(c.state.guard.caught, 0, "{:?}", c.state.guard.last);
}

/// A client that sends and never reads: the compositor's buffer for it
/// fills. It must not block (every turn stays short), nor hold more and
/// more memory; it may end the client.
#[test]
fn client_that_never_reads() {
    let (mut c, mut f) = start("malformed-never-reads");
    let mut bystander = other(&mut c);
    let (surface, _, _) = mapped_toplevel(&mut c, &mut f, 30, 30);
    let mut raw = Conn::from_stream(f.conn.stream.try_clone().unwrap());
    let started = Instant::now();
    let mut slowest = Duration::ZERO;
    let mut sent = 0u64;
    // Each sync gets a callback.done and a delete_id back: about 24 bytes.
    while started.elapsed() < Duration::from_secs(5) && !f.conn.eof {
        let mut bytes = Vec::new();
        for _ in 0..256 {
            let id = f.alloc_id();
            bytes.extend(wire::encode(1, 0, vec![N(id)]).0);
            // Never read: the id is never given back; keep allocating.
        }
        let _ = raw.send_raw(&bytes, &[]);
        sent += 256;
        let t = Instant::now();
        c.dispatch(Duration::ZERO);
        slowest = slowest.max(t.elapsed());
        // The surface goes on committing.
        if sent.is_multiple_of(4096) {
            f.req(surface, "commit", vec![]);
            let _ = f.conn.flush();
        }
        if sent > 2_000_000 {
            break;
        }
    }
    assert!(slowest < Duration::from_secs(2), "a turn took {slowest:?}");
    sync(&mut c, &mut bystander);
    assert!(bystander.error.is_none());
    eprintln!("a client that never reads: {sent} requests, slowest turn {slowest:?}");
}
