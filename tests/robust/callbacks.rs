//! Frame callbacks are answered whatever happens to their surface
//! (`protocol::frame_callbacks`), and registries can be destroyed
//! (`wl_fixes`). A `wl_callback` is destroyed only by its `done`, a
//! `wl_registry` before `wl_fixes` never: what is not answered stays in the
//! client's object map and in limen for the life of the connection. The
//! oracle is both sides' object tables: the fuzzing client's (an object is
//! gone once its destructor event or `delete_id` came) and limen's
//! (wayland-backend's objects of each client).

use std::time::{Duration, Instant};

use limen::protocol::limits;

use crate::{
    client::Fuzzer,
    harness::Compositor,
    regress::{mapped_toplevel, start, sync},
    wire::Val::{self, *},
};

fn new() -> Val {
    N(0)
}

/// limen's live objects of `interface`, over every client.
fn held(c: &Compositor, interface: &str) -> usize {
    let handle = c.state.display_handle.backend_handle();
    let mut clients = Vec::new();
    handle.with_all_clients(|id| clients.push(id));
    let mut n = 0;
    for id in clients {
        let _ = handle.with_all_objects_for(id, |o| {
            if o.interface().name == interface {
                n += 1;
            }
        });
    }
    n
}

/// A mapped layer surface (a bar on the top edge, on `output` or the one
/// limen chooses); returns its `wl_surface`.
fn mapped_layer(c: &mut Compositor, f: &mut Fuzzer, output: Option<u32>) -> u32 {
    let shell = f.global("zwlr_layer_shell_v1").unwrap();
    let surface = f.surface().unwrap();
    let output = output.map_or(O(0), O);
    let layer = f
        .req(
            shell,
            "get_layer_surface",
            vec![new(), O(surface), output, U(2), S(Some(b"bar".to_vec()))],
        )
        .unwrap();
    f.req(layer, "set_anchor", vec![U(1 | 4 | 8)]);
    f.req(layer, "set_size", vec![U(0), U(32)]);
    f.req(surface, "commit", vec![]);
    sync(c, f);
    let info = f.info(layer);
    let serial = info.configure.expect("a layer configure");
    let (w, h) = info.size.expect("a layer size");
    f.req(layer, "ack_configure", vec![U(serial)]);
    let buffer = f.shm_buffer(w.max(1), h.max(1), 0).unwrap();
    f.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    f.req(surface, "damage_buffer", vec![I(0), I(0), I(w), I(h)]);
    f.req(surface, "commit", vec![]);
    sync(c, f);
    surface
}

/// A client animating `surface`: a frame callback and a commit whenever
/// the last callback was answered, for `time`. Returns how many were
/// answered.
fn animate(c: &mut Compositor, f: &mut Fuzzer, surface: u32, time: Duration) -> usize {
    let started = Instant::now();
    let mut answered = 0;
    let mut outstanding: Option<u32> = None;
    while started.elapsed() < time {
        if outstanding.is_none_or(|cb| !f.alive(cb)) {
            if outstanding.is_some() {
                answered += 1;
            }
            outstanding = f.req(surface, "frame", vec![new()]);
            f.req(surface, "commit", vec![]);
        }
        f.pump(c);
        c.dispatch(Duration::from_millis(5));
        assert!(f.error.is_none(), "{:?}", f.error);
    }
    answered
}

/// A surface that goes answers every callback it holds: one committed and
/// not drawn yet (a surface with no role, never drawn), one asked for and
/// never committed, one in a commit held back (a synchronized subsurface's,
/// held until its parent commits, which smithay keeps in a cache of its
/// own). Before, smithay dropped them unanswered.
#[test]
fn a_destroyed_surface_answers_its_frame_callbacks() {
    let (mut c, mut f) = start("callbacks-destroyed");
    let (root, _, _) = mapped_toplevel(&mut c, &mut f, 64, 48);
    sync(&mut c, &mut f);
    let before = held(&c, "wl_callback");
    let destroyed_before = c.state.frame_callbacks.of_destroyed;

    let lone = f.surface().unwrap();
    let committed = f.req(lone, "frame", vec![new()]).unwrap();
    f.req(lone, "commit", vec![]);
    let pending = f.req(lone, "frame", vec![new()]).unwrap();

    let subcompositor = f.global("wl_subcompositor").unwrap();
    let child = f.surface().unwrap();
    let subsurface = f
        .req(
            subcompositor,
            "get_subsurface",
            vec![new(), O(child), O(root)],
        )
        .unwrap();
    let buffer = f.shm_buffer(8, 8, 0).unwrap();
    f.req(child, "attach", vec![O(buffer), I(0), I(0)]);
    let held_back = f.req(child, "frame", vec![new()]).unwrap();
    f.req(child, "commit", vec![]);
    sync(&mut c, &mut f);
    let ours = [committed, pending, held_back];
    assert!(
        ours.iter().all(|&cb| f.alive(cb)),
        "a callback was answered before its surface went"
    );
    assert_eq!(held(&c, "wl_callback"), before + 3);

    f.req(lone, "destroy", vec![]);
    f.req(subsurface, "destroy", vec![]);
    f.req(child, "destroy", vec![]);
    sync(&mut c, &mut f);
    for cb in ours {
        assert!(!f.alive(cb), "callback {cb} was never answered");
    }
    assert_eq!(
        held(&c, "wl_callback"),
        before,
        "limen still holds callbacks"
    );
    assert!(c.state.frame_callbacks.of_destroyed >= destroyed_before + 3);
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// A surface nothing shows that keeps committing with frame callbacks gets
/// them answered about once a second, and nothing piles up: not one at a
/// time, not hundreds per commit.
#[test]
fn a_surface_never_shown_gets_callbacks_about_once_a_second() {
    let (mut c, mut f) = start("callbacks-hidden");
    let lone = f.surface().unwrap();
    let answered = animate(&mut c, &mut f, lone, Duration::from_millis(3600));
    assert!(
        (2..=4).contains(&answered),
        "{answered} callbacks answered in 3.6 s"
    );

    // Many per commit, many commits: all answered within about a second
    // and a quarter of the last commit.
    let mut asked = Vec::new();
    for _ in 0..8 {
        for _ in 0..200 {
            asked.push(f.req(lone, "frame", vec![new()]).unwrap());
        }
        f.req(lone, "commit", vec![]);
        f.pump(&mut c);
    }
    sync(&mut c, &mut f);
    assert!(held(&c, "wl_callback") >= 1600);
    let started = Instant::now();
    while asked.iter().any(|&cb| f.alive(cb)) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{} of {} callbacks still unanswered",
            asked.iter().filter(|&&cb| f.alive(cb)).count(),
            asked.len()
        );
        f.pump(&mut c);
        c.dispatch(Duration::from_millis(10));
    }
    // Nothing committed is left: limen holds no callback, and the sweep
    // has nothing to look at.
    c.run_until("no callback held, nothing watched", |c| {
        held(c, "wl_callback") == 0 && c.state.frame_callbacks.watched() == 0
    });
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// A shown layer surface gets a callback every frame; behind the lock about
/// once a second (it is not shown), and every frame again once unlocked.
#[test]
fn callbacks_behind_the_lock_come_about_once_a_second() {
    let (mut c, mut f) = start("callbacks-lock");
    let bar = mapped_layer(&mut c, &mut f, None);
    let shown = animate(&mut c, &mut f, bar, Duration::from_millis(1000));
    assert!(shown >= 10, "{shown} callbacks in a second while shown");

    let runtime = c.runtime_dir().to_path_buf();
    let mut locker = Fuzzer::connect(&c.state.socket_path, 1, "callbacks-locker", &runtime);
    locker.get_registry();
    sync(&mut c, &mut locker);
    let manager = locker.global("ext_session_lock_manager_v1").unwrap();
    locker.req(manager, "lock", vec![new()]).unwrap();
    sync(&mut c, &mut locker);
    assert!(c.state.scene.lock.is_locked());
    let locked = animate(&mut c, &mut f, bar, Duration::from_millis(3600));
    assert!(
        locked <= 4,
        "{locked} callbacks in 3.6 s behind the lock (it is not shown)"
    );
    assert!(
        locked >= 2,
        "only {locked} callbacks in 3.6 s behind the lock"
    );
    assert!(locker.error.is_none(), "{:?}", locker.error);
}

/// A bar on a monitor that is unplugged, drawing frame after
/// frame (one callback always outstanding), destroys its surface when it
/// hears `closed`. Its outstanding callback used to stay in the client and
/// in limen for good. With the stub client (`--layer-frames`), counted by
/// limen's per-client object counts (`limits::client_objects`, the debug
/// state's `clients`).
#[test]
fn a_bar_on_an_unplugged_output_leaves_no_callback() {
    let mut c = Compositor::start_with("callbacks-unplugged", |o| {
        o.fallback_placement = true;
        o.outputs = vec![
            "1280x720".parse().unwrap(),
            "800x600:name=GONE".parse().unwrap(),
        ];
    });
    let stub = c.spawn_client(&[
        "--window",
        "keep=0000ff",
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x32",
        "--layer-output",
        "GONE",
        "--layer-frames",
    ]);
    c.run_until("the window drawn and the bar drawing frames", |c| {
        c.client(stub).has_line("frame keep") && c.client(stub).has_line("layer-frame bar")
    });
    let pid = c.client(stub).pid().as_raw_nonzero().get();
    let callbacks_of_stub = |c: &Compositor| {
        let handle = c.state.display_handle.backend_handle();
        let mut n = 0;
        for client in limits::client_objects(&c.state.display_handle) {
            if client.pid == Some(pid) {
                let _ = handle.with_all_objects_for(client.client.clone(), |o| {
                    if o.interface().name == "wl_callback" {
                        n += 1;
                    }
                });
            }
        }
        n
    };
    // The bar's, always one; the window's, while a frame of it is due.
    c.run_until(
        "the bar's callback outstanding, the window's answered",
        |c| callbacks_of_stub(c) == 1,
    );
    let destroyed_before = c.state.frame_callbacks.of_destroyed;

    c.state.headless_remove_output("GONE").unwrap();
    c.run_until("the bar closed", |c| {
        c.client(stub).has_line("layer-closed bar")
    });
    c.settle();
    c.run_until("the stub client to hold no callback", |c| {
        callbacks_of_stub(c) == 0
    });
    assert!(
        c.state.frame_callbacks.of_destroyed > destroyed_before,
        "the bar's outstanding callback was not answered when it went"
    );
    // The debug state says the same.
    let state = c.state.debug_state();
    let entry = state["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["pid"] == pid)
        .expect("the stub client in the debug state")
        .clone();
    assert!(entry["objects"].as_u64().unwrap() > 0, "{entry}");
    assert!(
        !entry["interfaces"]
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i[0] == "wl_callback"),
        "{entry}"
    );
    assert!(c.client(stub).try_wait().is_none(), "the stub client ended");
}

/// `wl_fixes.destroy_registry`: the registry is gone on both sides
/// (`delete_id`), and globals that come later are not sent to it.
#[test]
fn wl_fixes_destroys_a_registry() {
    let (mut c, mut f) = start("callbacks-fixes");
    let fixes = f.global("wl_fixes").expect("wl_fixes is offered");
    let registries = held(&c, "wl_registry");
    let registry = f.req(1, "get_registry", vec![new()]).unwrap();
    sync(&mut c, &mut f);
    assert_eq!(held(&c, "wl_registry"), registries + 1);
    f.req(fixes, "destroy_registry", vec![O(registry)]);
    sync(&mut c, &mut f);
    assert!(!f.alive(registry), "no delete_id for the registry");
    assert_eq!(held(&c, "wl_registry"), registries);
    // A global that comes now goes to the first registry only (an event
    // for the destroyed one would be one from an unknown object).
    let outputs = |f: &Fuzzer| f.globals.iter().filter(|g| g.1 == "wl_output").count();
    let outputs_before = outputs(&f);
    c.state
        .headless_add_output("640x480:name=LATER".parse().unwrap())
        .unwrap();
    sync(&mut c, &mut f);
    assert_eq!(outputs(&f), outputs_before + 1);
    assert!(f.bad_events.is_empty(), "{:?}", f.bad_events);
    f.req(fixes, "destroy", vec![]);
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
}
