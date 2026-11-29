//! The per-client limits of `docs/limits.md`: a client that goes beyond
//! one is disconnected with `wl_display.no_memory` (or refused the way its
//! protocol allows), and other clients go on.

use limen::protocol::limits;

use crate::{
    client::Fuzzer,
    harness::Compositor,
    regress::{mapped_toplevel, start, sync},
    wire::Val::*,
};

/// The client was disconnected with `wl_display.no_memory`, and a new
/// client can still do what it did.
#[track_caller]
fn assert_ended_for_memory(c: &mut Compositor, f: &mut Fuzzer) {
    sync(c, f);
    let error = f.error.clone().expect("the client is disconnected");
    assert_eq!(
        (error.interface.as_str(), error.code),
        ("wl_display", 2),
        "{error:?}"
    );
    assert!(error.message.contains("limit"), "{error:?}");
    let runtime = c.runtime_dir().to_path_buf();
    let mut other = Fuzzer::connect(&c.state.socket_path, 9, "other", &runtime);
    other.get_registry();
    sync(c, &mut other);
    mapped_toplevel(c, &mut other, 40, 40);
    assert!(other.error.is_none());
}

/// Sends requests in batches, letting the compositor read them.
fn flush_some(c: &mut Compositor, f: &mut Fuzzer, i: usize) {
    if i % 256 == 255 {
        f.pump(c);
    }
}

#[test]
fn surfaces() {
    let (mut c, mut f) = start("limits-surfaces");
    for i in 0..=limits::MAX_SURFACES {
        f.surface();
        flush_some(&mut c, &mut f, i);
        if f.dead() {
            break;
        }
    }
    assert_ended_for_memory(&mut c, &mut f);
}

#[test]
fn surfaces_destroyed_count_no_more() {
    let (mut c, mut f) = start("limits-surfaces-reused");
    for i in 0..limits::MAX_SURFACES * 2 {
        let s = f.surface().unwrap();
        f.req(s, "destroy", vec![]);
        flush_some(&mut c, &mut f, i);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// main's cap (`SHM_OBJECTS_PER_CLIENT`, pools and buffers together):
/// beyond it the client gets `wl_shm.invalid_fd` on the object that went
/// over.
#[test]
fn shm_pools_and_buffers() {
    let cap = limits::SHM_OBJECTS_PER_CLIENT as usize;
    for buffers in [false, true] {
        let (mut c, mut f) = start("limits-shm");
        let shm = f.global("wl_shm").unwrap();
        let fd = f.memfd(4096);
        let pool = f
            .req(
                shm,
                "create_pool",
                vec![N(0), H(fd.try_clone().unwrap()), I(4096)],
            )
            .unwrap();
        for i in 0..cap {
            if buffers {
                f.req(
                    pool,
                    "create_buffer",
                    vec![N(0), I(0), I(4), I(4), I(16), U(0)],
                );
            } else {
                f.req(
                    shm,
                    "create_pool",
                    vec![N(0), H(fd.try_clone().unwrap()), I(4096)],
                );
            }
            flush_some(&mut c, &mut f, i);
            if f.dead() {
                break;
            }
        }
        sync(&mut c, &mut f);
        let error = f.error.clone().expect("the client is disconnected");
        assert_eq!(error.code, 2, "{error:?}");
        assert!(
            matches!(error.interface.as_str(), "wl_shm" | "wl_shm_pool"),
            "{error:?}"
        );
    }
}

#[test]
fn region_rectangles() {
    let (mut c, mut f) = start("limits-region");
    let compositor = f.global("wl_compositor").unwrap();
    let region = f.req(compositor, "create_region", vec![N(0)]).unwrap();
    for i in 0..=limits::MAX_REGION_RECTS {
        f.req(region, "add", vec![I(i as i32), I(0), I(1), I(1)]);
        flush_some(&mut c, &mut f, i);
    }
    assert_ended_for_memory(&mut c, &mut f);
    // A region destroyed gives its count back.
    let (mut c, mut f) = start("limits-region-reused");
    let compositor = f.global("wl_compositor").unwrap();
    for _ in 0..3 {
        let region = f.req(compositor, "create_region", vec![N(0)]).unwrap();
        for i in 0..limits::MAX_REGION_RECTS {
            f.req(region, "add", vec![I(i as i32), I(0), I(1), I(1)]);
            flush_some(&mut c, &mut f, i);
        }
        f.req(region, "destroy", vec![]);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
}

#[test]
fn frame_callbacks_before_a_commit() {
    let (mut c, mut f) = start("limits-frames");
    let (s, _, _) = mapped_toplevel(&mut c, &mut f, 40, 40);
    // Committed ones count no more.
    for _ in 0..3 {
        for _ in 0..limits::MAX_PENDING_FRAME_CALLBACKS {
            f.req(s, "frame", vec![N(0)]);
        }
        f.req(s, "commit", vec![]);
        sync(&mut c, &mut f);
    }
    assert!(f.error.is_none(), "{:?}", f.error);
    for _ in 0..=limits::MAX_PENDING_FRAME_CALLBACKS {
        f.req(s, "frame", vec![N(0)]);
    }
    assert_ended_for_memory(&mut c, &mut f);
}

#[test]
fn damage_beyond_the_limit_damages_everything() {
    let (mut c, mut f) = start("limits-damage");
    let (s, _, _) = mapped_toplevel(&mut c, &mut f, 40, 40);
    for i in 0..10_000 {
        f.req(s, "damage_buffer", vec![I(i % 40), I(0), I(1), I(1)]);
        flush_some(&mut c, &mut f, i as usize);
    }
    f.req(s, "commit", vec![]);
    sync(&mut c, &mut f);
    c.settle();
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// main's icon limits (`shell_ext::ICON_MAX_EDGE`, `ICON_MAX_IMAGES`).
#[test]
fn toplevel_icons() {
    use limen::protocol::shell_ext::{ICON_MAX_EDGE, ICON_MAX_IMAGES};
    let (mut c, mut f) = start("limits-icon");
    let (s, _, toplevel) = mapped_toplevel(&mut c, &mut f, 40, 40);
    let manager = f.global("xdg_toplevel_icon_manager_v1").unwrap();
    let icon = f.req(manager, "create_icon", vec![N(0)]).unwrap();
    // Many scales: the first ones kept.
    let small = f.shm_buffer(16, 16, 0).unwrap();
    for scale in 1..=(ICON_MAX_IMAGES as i32 + 10) {
        f.req(icon, "add_buffer", vec![O(small), I(scale)]);
    }
    f.req(manager, "set_icon", vec![O(toplevel), O(icon)]);
    f.req(s, "commit", vec![]);
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    let node = c.state.scene.toplevels().next().unwrap();
    let kept = limen::protocol::shell_ext::window_icon(node.wl_surface()).expect("an icon");
    assert_eq!(kept.images.len(), ICON_MAX_IMAGES);
    // Too large: the buffer is refused.
    let icon = f.req(manager, "create_icon", vec![N(0)]).unwrap();
    let side = ICON_MAX_EDGE + 1;
    let big = f.shm_buffer(side, side, 0).unwrap();
    f.req(icon, "add_buffer", vec![O(big), I(1)]);
    sync(&mut c, &mut f);
    assert_eq!(
        f.error.as_ref().and_then(|e| e.name),
        Some("invalid_buffer")
    );
}

#[test]
fn capture_sessions_and_screencopy_frames() {
    let (mut c, mut f) = start("limits-capture");
    let manager = f.global("ext_image_copy_capture_manager_v1").unwrap();
    let sources = f
        .global("ext_output_image_capture_source_manager_v1")
        .unwrap();
    let output = f.global("wl_output").unwrap();
    let source = f
        .req(sources, "create_source", vec![N(0), O(output)])
        .unwrap();
    let mut sessions = Vec::new();
    for _ in 0..=limits::MAX_CAPTURE_SESSIONS {
        sessions.push(
            f.req(manager, "create_session", vec![N(0), O(source), U(0)])
                .unwrap(),
        );
    }
    sync(&mut c, &mut f);
    assert_eq!(
        f.seen
            .get(&("ext_image_copy_capture_session_v1", "stopped")),
        Some(&1),
        "one session beyond the limit is stopped"
    );
    // A session destroyed makes room.
    f.req(sessions[0], "destroy", vec![]);
    f.req(manager, "create_session", vec![N(0), O(source), U(0)]);
    sync(&mut c, &mut f);
    assert_eq!(
        f.seen
            .get(&("ext_image_copy_capture_session_v1", "stopped")),
        Some(&1)
    );

    let screencopy = f.global("zwlr_screencopy_manager_v1").unwrap();
    for _ in 0..=limits::MAX_CAPTURE_SESSIONS {
        f.req(screencopy, "capture_output", vec![N(0), I(0), O(output)]);
    }
    sync(&mut c, &mut f);
    assert_eq!(
        f.seen.get(&("zwlr_screencopy_frame_v1", "failed")),
        Some(&1)
    );
    assert!(f.error.is_none(), "{:?}", f.error);
}

#[test]
fn idle_inhibitors() {
    let (mut c, mut f) = start("limits-inhibitors");
    let (s, _, _) = mapped_toplevel(&mut c, &mut f, 40, 40);
    let manager = f.global("zwp_idle_inhibit_manager_v1").unwrap();
    for _ in 0..=limits::MAX_IDLE_INHIBITORS {
        f.req(manager, "create_inhibitor", vec![N(0), O(s)]);
    }
    assert_ended_for_memory(&mut c, &mut f);
}

#[test]
fn activation_tokens() {
    let (mut c, mut f) = start("limits-activation");
    let activation = f.global("xdg_activation_v1").unwrap();
    for _ in 0..(limits::MAX_ACTIVATION_TOKENS + 20) {
        let token = f
            .req(activation, "get_activation_token", vec![N(0)])
            .unwrap();
        f.req(token, "set_app_id", vec![S(Some(vec![b'x'; 2000]))]);
        f.req(token, "commit", vec![]);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    assert_eq!(
        c.state.activation_state.tokens().count(),
        limits::MAX_ACTIVATION_TOKENS
    );
}

/// A surface given the toplevel role again and again (its xdg_toplevel
/// and xdg_surface destroyed each time): limen added a pre-commit hook
/// every time, which smithay never removes; every commit then ran all of
/// them.
#[test]
fn toplevel_role_given_again_and_again() {
    let (mut c, mut f) = start("limits-toplevel-again");
    let wm = f.global("xdg_wm_base").unwrap();
    let s = f.surface().unwrap();
    for i in 0..2000 {
        let x = f.req(wm, "get_xdg_surface", vec![N(0), O(s)]).unwrap();
        let t = f.req(x, "get_toplevel", vec![N(0)]).unwrap();
        f.req(t, "destroy", vec![]);
        f.req(x, "destroy", vec![]);
        flush_some(&mut c, &mut f, i);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    let x = f.req(wm, "get_xdg_surface", vec![N(0), O(s)]).unwrap();
    f.req(x, "get_toplevel", vec![N(0)]);
    f.req(s, "commit", vec![]);
    sync(&mut c, &mut f);
    let serial = f.info(x).configure.unwrap();
    f.req(x, "ack_configure", vec![U(serial)]);
    let b = f.shm_buffer(40, 40, 1).unwrap();
    f.req(s, "attach", vec![O(b), I(0), I(0)]);
    let started = std::time::Instant::now();
    for _ in 0..200 {
        f.req(s, "commit", vec![]);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    eprintln!("200 commits took {:?}", started.elapsed());
}

#[test]
fn configures_a_toplevel_never_acks() {
    let (mut c, mut f) = start("limits-configures");
    let (_, _, toplevel) = mapped_toplevel(&mut c, &mut f, 40, 40);
    let before = f
        .seen
        .get(&("xdg_toplevel", "configure"))
        .copied()
        .unwrap_or(0);
    for i in 0..2000 {
        let what = if i % 2 == 0 {
            "set_maximized"
        } else {
            "unset_maximized"
        };
        f.req(toplevel, what, vec![]);
        flush_some(&mut c, &mut f, i);
    }
    sync(&mut c, &mut f);
    let sent = f
        .seen
        .get(&("xdg_toplevel", "configure"))
        .copied()
        .unwrap_or(0)
        - before;
    assert!(
        sent <= limits::MAX_PENDING_CONFIGURES as u64,
        "{sent} configures for a client that acks none"
    );
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// Subsurfaces nested thousands deep: smithay walks the tree on every
/// commit of a member, so a chain of 1000 cost 6 s of compositor time and
/// one of 4000 minutes. Nesting is limited; a wide tree is fine.
#[test]
fn subsurface_nesting() {
    use limen::protocol::compositor::MAX_SUBSURFACE_DEPTH;
    for build_bottom_up in [false, true] {
        let (mut c, mut f) = start("limits-subsurface-depth");
        let (root, _, _) = mapped_toplevel(&mut c, &mut f, 50, 50);
        let sub = f.global("wl_subcompositor").unwrap();
        let mut chain = vec![root];
        for _ in 0..MAX_SUBSURFACE_DEPTH + 1 {
            chain.push(f.surface().unwrap());
        }
        let pairs: Vec<usize> = if build_bottom_up {
            (0..chain.len() - 1).rev().collect()
        } else {
            (0..chain.len() - 1).collect()
        };
        for (n, i) in pairs.into_iter().enumerate() {
            f.req(
                sub,
                "get_subsurface",
                vec![N(0), O(chain[i + 1]), O(chain[i])],
            );
            if n + 1 < MAX_SUBSURFACE_DEPTH {
                sync(&mut c, &mut f);
                assert!(f.error.is_none(), "depth {n}: {:?}", f.error);
            }
        }
        assert_ended_for_memory(&mut c, &mut f);
    }
    // Two thousand siblings, each committed.
    let (mut c, mut f) = start("limits-subsurface-wide");
    let (root, _, _) = mapped_toplevel(&mut c, &mut f, 50, 50);
    let sub = f.global("wl_subcompositor").unwrap();
    let buffer = f.shm_buffer(4, 4, 1).unwrap();
    let started = std::time::Instant::now();
    for i in 0..2000 {
        let s = f.surface().unwrap();
        f.req(sub, "get_subsurface", vec![N(0), O(s), O(root)]);
        f.req(s, "attach", vec![O(buffer), I(0), I(0)]);
        f.req(s, "commit", vec![]);
        flush_some(&mut c, &mut f, i);
    }
    f.req(root, "commit", vec![]);
    sync(&mut c, &mut f);
    c.settle();
    assert!(f.error.is_none(), "{:?}", f.error);
    eprintln!("2000 subsurfaces committed in {:?}", started.elapsed());
}

/// Objects of any kind (here `xdg_positioner`s, which nothing else
/// counts): every `OBJECT_COUNT_EVERY` requests the client's objects are
/// counted, and beyond `MAX_OBJECTS` it is disconnected.
#[test]
fn objects_of_any_kind() {
    let (mut c, mut f) = start("limits-objects");
    let wm_base = f.global("xdg_wm_base").unwrap();
    let mut slowest = std::time::Duration::ZERO;
    for i in 0..limits::MAX_OBJECTS + 2 * limits::OBJECT_COUNT_EVERY {
        f.req(wm_base, "create_positioner", vec![N(0)]);
        if i % 1024 == 1023 {
            let started = std::time::Instant::now();
            f.pump(&mut c);
            slowest = slowest.max(started.elapsed());
        }
        if f.dead() {
            break;
        }
    }
    assert_ended_for_memory(&mut c, &mut f);
    assert!(
        slowest < std::time::Duration::from_secs(1),
        "a turn took {slowest:?}"
    );
}

/// A client with a thousand windows going away (or creating them in one
/// go) under the fallback placement: arranged once per turn, not once per
/// window (that was cubic: five seconds for a thousand).
#[test]
fn a_thousand_windows_come_and_go_in_bounded_turns() {
    let (mut c, mut f) = start("limits-many-windows");
    let wm_base = f.global("xdg_wm_base").unwrap();
    let mut slowest = std::time::Duration::ZERO;
    let mut last = 0;
    for i in 0..1000 {
        let s = f.surface().unwrap();
        last = s;
        let x = f.req(wm_base, "get_xdg_surface", vec![N(0), O(s)]).unwrap();
        f.req(x, "get_toplevel", vec![N(0)]);
        f.req(s, "commit", vec![]);
        if i % 250 == 249 {
            let started = std::time::Instant::now();
            f.pump(&mut c);
            slowest = slowest.max(started.elapsed());
        }
    }
    sync(&mut c, &mut f);
    assert_eq!(c.state.scene.toplevels().count(), 1000);
    // A protocol error ends the client: its windows go in one turn.
    let started = std::time::Instant::now();
    f.req(last, "set_buffer_scale", vec![I(0)]);
    f.pump(&mut c);
    slowest = slowest.max(started.elapsed());
    assert!(f.dead());
    c.dispatch(std::time::Duration::from_millis(10));
    assert_eq!(c.state.scene.toplevels().count(), 0);
    assert!(
        slowest < std::time::Duration::from_secs(1),
        "a turn took {slowest:?}"
    );
}

/// A client with as many surfaces as it may have goes away: smithay walks
/// its list of every client's surfaces for each one destroyed
/// (`docs/limits.md`, Work that grows with what a client holds), which
/// `MAX_SURFACES` bounds. Measured on the test machine: about 15 ms in a release
/// build (the package's tests), 0.2 to 0.7 s in a debug build.
#[test]
fn a_client_at_the_surface_limit_goes_in_a_bounded_turn() {
    let (mut c, mut f) = start("limits-surfaces-go");
    let n = limits::MAX_SURFACES - 16;
    for i in 0..n {
        f.surface();
        flush_some(&mut c, &mut f, i);
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    let clients = |c: &Compositor| {
        let mut n = 0;
        c.state
            .display_handle
            .backend_handle()
            .with_all_clients(|_| n += 1);
        n
    };
    let before = clients(&c);
    drop(f);
    let started = std::time::Instant::now();
    let mut slowest = std::time::Duration::ZERO;
    while clients(&c) == before {
        let turn = std::time::Instant::now();
        c.dispatch(std::time::Duration::from_millis(1));
        slowest = slowest.max(turn.elapsed());
        assert!(
            started.elapsed() < std::time::Duration::from_secs(30),
            "the client never went"
        );
    }
    eprintln!("{n} surfaces went in a turn of {slowest:?}");
    let bound = if cfg!(debug_assertions) {
        std::time::Duration::from_secs(3)
    } else {
        std::time::Duration::from_millis(150)
    };
    assert!(
        slowest < bound,
        "{n} surfaces went in a turn of {slowest:?}"
    );
}
