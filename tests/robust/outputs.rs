//! Outputs that come and go: once an output is unplugged, nothing of it is
//! held. The "after X goes, nothing of it is held" oracle of `session.rs`,
//! for outputs: no entry of limen's names it (`Limen::output_residue`), the
//! `Output` itself is dropped although a client still holds objects of it,
//! the renderer's GPU objects do not grow from cycle to cycle, and after the
//! clients go the compositor holds what it held before they came.

use std::time::{Duration, Instant};

use smithay::output::WeakOutput;

use crate::{
    client::Fuzzer,
    regress::sync,
    session::{ONE_AT_A_TIME, Session},
    wire::Val::{self, *},
};

fn new() -> Val {
    N(0)
}

/// Binds the global named `name` (registry name) as `interface` at
/// `version`.
fn bind_name(f: &mut Fuzzer, name: u32, interface: &str, version: u32) -> u32 {
    let registry = f.get_registry();
    f.req(
        registry,
        "bind",
        vec![
            U(name),
            S(Some(interface.as_bytes().to_vec())),
            U(version),
            new(),
        ],
    )
    .unwrap()
}

/// The registry name of the newest global of `interface`: an output
/// plugged in gets a name never used before (`protocol::output`), the
/// highest.
fn newest(f: &Fuzzer, interface: &str) -> u32 {
    f.globals
        .iter()
        .filter(|g| g.1 == interface)
        .map(|g| g.0)
        .max()
        .unwrap_or_else(|| panic!("no {interface} global"))
}

/// What the tidy client made on one output, to destroy once it is gone.
struct OnOutput {
    wl_output: u32,
    xdg_output: u32,
    surface: u32,
    layer: u32,
    effect: u32,
    buffer: u32,
    source: u32,
    session: u32,
    screencopy: u32,
    heads: Vec<u32>,
    modes: Vec<u32>,
}

/// A client that uses everything an output offers: the output and its
/// xdg-output, a glass layer surface on it, a capture session and a
/// screencopy frame of it, the output-management head.
fn use_output(
    s: &mut Session,
    f: &mut Fuzzer,
    heads_before: &[u32],
    modes_before: &[u32],
) -> OnOutput {
    let name = newest(f, "wl_output");
    let wl_output = bind_name(f, name, "wl_output", 4);
    let xdg_manager = f.global("zxdg_output_manager_v1").unwrap();
    let xdg_output = f
        .req(xdg_manager, "get_xdg_output", vec![new(), O(wl_output)])
        .unwrap();
    let shell = f.global("zwlr_layer_shell_v1").unwrap();
    let surface = f.surface().unwrap();
    let layer = f
        .req(
            shell,
            "get_layer_surface",
            vec![
                new(),
                O(surface),
                O(wl_output),
                U(2),
                S(Some(b"bar".to_vec())),
            ],
        )
        .unwrap();
    // Top, left and right; 32 high; an exclusive zone.
    f.req(layer, "set_anchor", vec![U(1 | 4 | 8)]);
    f.req(layer, "set_size", vec![U(0), U(32)]);
    f.req(layer, "set_exclusive_zone", vec![I(32)]);
    let effects = f.global("ext_background_effect_manager_v1").unwrap();
    let effect = f
        .req(effects, "get_background_effect", vec![new(), O(surface)])
        .unwrap();
    let compositor = f.global("wl_compositor").unwrap();
    let region = f.req(compositor, "create_region", vec![new()]).unwrap();
    f.req(region, "add", vec![I(0), I(0), I(4000), I(32)]);
    f.req(effect, "set_blur_region", vec![O(region)]);
    f.req(region, "destroy", vec![]);
    f.req(surface, "commit", vec![]);
    sync(&mut s.c, f);
    let info = f.info(layer);
    let serial = info.configure.expect("a layer configure");
    let (w, h) = info.size.expect("a layer size");
    f.req(layer, "ack_configure", vec![U(serial)]);
    let buffer = f.shm_buffer(w.max(1), h.max(1), 0).unwrap();
    f.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    f.req(surface, "damage_buffer", vec![I(0), I(0), I(w), I(h)]);
    f.req(surface, "commit", vec![]);
    let sources = f
        .global("ext_output_image_capture_source_manager_v1")
        .unwrap();
    let source = f
        .req(sources, "create_source", vec![new(), O(wl_output)])
        .unwrap();
    let copy = f.global("ext_image_copy_capture_manager_v1").unwrap();
    let session = f
        .req(copy, "create_session", vec![new(), O(source), U(0)])
        .unwrap();
    let screencopy_manager = f.global("zwlr_screencopy_manager_v1").unwrap();
    let screencopy = f
        .req(
            screencopy_manager,
            "capture_output",
            vec![new(), I(0), O(wl_output)],
        )
        .unwrap();
    sync(&mut s.c, f);
    let fresh = |all: Vec<u32>, before: &[u32]| -> Vec<u32> {
        all.into_iter().filter(|id| !before.contains(id)).collect()
    };
    OnOutput {
        wl_output,
        xdg_output,
        surface,
        layer,
        effect,
        buffer,
        source,
        session,
        screencopy,
        heads: fresh(f.live("zwlr_output_head_v1"), heads_before),
        modes: fresh(f.live("zwlr_output_mode_v1"), modes_before),
    }
}

/// The tidy client lets go of everything of a gone output.
fn let_go(f: &mut Fuzzer, o: OnOutput) {
    for (object, request) in [
        (o.screencopy, "destroy"),
        (o.session, "destroy"),
        (o.source, "destroy"),
        (o.effect, "destroy"),
        (o.layer, "destroy"),
        (o.surface, "destroy"),
        (o.buffer, "destroy"),
        (o.xdg_output, "destroy"),
        (o.wl_output, "release"),
    ] {
        f.req(object, request, vec![]);
    }
    for mode in o.modes {
        f.req(mode, "release", vec![]);
    }
    for head in o.heads {
        f.req(head, "release", vec![]);
    }
}

/// Outputs plugged in and unplugged again and again, each used by a tidy
/// client (the output, xdg-output, a glass layer surface, capture, the
/// output-management head; all let go once the output is gone) and by a
/// lazy one (the output, xdg-output and an output manager of version 2,
/// whose heads cannot be released; never let go): nothing of an unplugged
/// output stays, the `Output` itself is dropped while the lazy client
/// still holds its objects, and the GPU objects do not grow.
#[test]
fn an_unplugged_output_leaves_nothing_behind() {
    let _one = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = Session::start("outputs-cycle");
    let runtime = s.c.runtime_dir().to_path_buf();
    let mut tidy = Fuzzer::connect(&s.c.state.socket_path, 0, "tidy", &runtime);
    tidy.memfd_name = s.memfds;
    tidy.get_registry();
    sync(&mut s.c, &mut tidy);
    let mut lazy = Fuzzer::connect(&s.c.state.socket_path, 0, "lazy", &runtime);
    lazy.memfd_name = s.memfds;
    lazy.get_registry();
    sync(&mut s.c, &mut lazy);
    tidy.global("zwlr_output_manager_v1").unwrap();
    let manager = newest(&lazy, "zwlr_output_manager_v1");
    bind_name(&mut lazy, manager, "zwlr_output_manager_v1", 2);
    sync(&mut s.c, &mut tidy);
    sync(&mut s.c, &mut lazy);
    s.c.settle();
    let residue_before = s.c.state.output_residue();

    let specs = [
        "800x600@1.5+1024+0",
        "1280x720@2+1024+0:transform=90",
        "1024x768+1024+0",
        "1600x900@1.25+1024+0:transform=flipped",
    ];
    const CYCLES: usize = 12;
    let mut gone: Vec<(String, WeakOutput)> = Vec::new();
    let mut gpu_after_first = None;
    for cycle in 0..CYCLES {
        let name = format!("CYCLE-{cycle}");
        let spec = format!("{}:name={name}", specs[cycle % specs.len()]);
        let heads_before = tidy.live("zwlr_output_head_v1");
        let modes_before = tidy.live("zwlr_output_mode_v1");
        let output =
            s.c.state
                .headless_add_output(spec.parse().unwrap())
                .unwrap();
        gone.push((name.clone(), output.downgrade()));
        drop(output);
        sync(&mut s.c, &mut tidy);
        sync(&mut s.c, &mut lazy);
        let on = use_output(&mut s, &mut tidy, &heads_before, &modes_before);
        let name_of_output = newest(&lazy, "wl_output");
        let wl_output = bind_name(&mut lazy, name_of_output, "wl_output", 4);
        let xdg_manager = lazy.global("zxdg_output_manager_v1").unwrap();
        lazy.req(xdg_manager, "get_xdg_output", vec![new(), O(wl_output)]);
        sync(&mut s.c, &mut lazy);
        s.c.settle();
        assert!(
            s.c.state.scene.layers().any(|l| l.output.name() == name),
            "no layer surface on {name}"
        );

        s.c.state.headless_remove_output(&name).unwrap();
        sync(&mut s.c, &mut tidy);
        sync(&mut s.c, &mut lazy);
        let_go(&mut tidy, on);
        sync(&mut s.c, &mut tidy);
        s.c.settle();
        assert!(
            tidy.error.is_none(),
            "{:?}\n{}",
            tidy.error,
            tidy.trace_text()
        );
        assert!(
            lazy.error.is_none(),
            "{:?}\n{}",
            lazy.error,
            lazy.trace_text()
        );
        // Every kind of output seen once (caches of the renderer filled):
        // from now on nothing may grow.
        if cycle == specs.len() - 1 {
            s.wait_quiet();
            gpu_after_first = Some(crate::session::Snapshot::take(&s.c, s.memfds).gpu);
        }
    }

    // The retired globals are removed (`protocol::output::REMOVE_AFTER`).
    let until = Instant::now() + limen::protocol::output::REMOVE_AFTER + Duration::from_secs(1);
    while Instant::now() < until {
        s.c.dispatch(Duration::from_millis(10));
    }
    sync(&mut s.c, &mut tidy);
    sync(&mut s.c, &mut lazy);
    s.wait_quiet();

    let names: Vec<&String> = gone.iter().map(|(n, _)| n).collect();
    let residue = s.c.state.output_residue();
    let left: Vec<_> = residue
        .iter()
        .filter(|(_, output)| names.contains(&output))
        .collect();
    assert!(left.is_empty(), "kept for unplugged outputs: {left:?}");
    assert_eq!(residue, residue_before, "the outputs' entries changed");
    let alive: Vec<&String> = gone
        .iter()
        .filter(|(_, w)| w.is_alive())
        .map(|(n, _)| n)
        .collect();
    assert!(
        alive.is_empty(),
        "unplugged outputs still alive (the lazy client holds their wl_output, xdg_output and \
         heads): {alive:?}"
    );
    if crate::harness::software_gpu() {
        let first = gpu_after_first.unwrap();
        let now = crate::session::Snapshot::take(&s.c, s.memfds).gpu;
        assert!(
            now.iter().zip(first).all(|(n, f)| *n <= f),
            "the renderer's GPU objects grew over {CYCLES} outputs: {first:?} after the first \
             four, {now:?} after the last"
        );
    }

    // The clients go: everything is as before they came.
    let trace = format!("{}\n{}", tidy.trace_text(), lazy.trace_text());
    drop(std::mem::take(&mut tidy.memfds));
    drop(std::mem::take(&mut lazy.memfds));
    drop(tidy);
    drop(lazy);
    s.check_baseline("the output clients went", &trace);
}
