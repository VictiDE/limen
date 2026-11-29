//! What the fuzzer found, each reduced to the requests that showed it.
//! Every test runs a headless compositor with one raw client (and the
//! window manager or a second client where the finding needs one) and
//! checks that the compositor survives, answers, and says what the
//! protocol says.

use std::time::Duration;

use limen::backend::TestInput;

use crate::{
    client::Fuzzer,
    harness::Compositor,
    wire::Val::{self, *},
};

/// A compositor (windows placed in columns) and a raw client that has
/// read the registry.
pub fn start(name: &str) -> (Compositor, Fuzzer) {
    let mut c = Compositor::start_fallback(name);
    let runtime = c.runtime_dir().to_path_buf();
    let mut f = Fuzzer::connect(&c.state.socket_path, 0, name, &runtime);
    f.get_registry();
    assert!(f.roundtrip(&mut c, Duration::from_secs(30)));
    (c, f)
}

/// Lets the compositor handle everything and checks it answered.
#[track_caller]
pub fn sync(c: &mut Compositor, f: &mut Fuzzer) {
    assert!(
        f.roundtrip(c, Duration::from_secs(30)),
        "the compositor stopped answering\n{}",
        f.trace_text()
    );
}

/// A mapped toplevel of `w`x`h`: surface, xdg_surface, xdg_toplevel.
pub fn mapped_toplevel(c: &mut Compositor, f: &mut Fuzzer, w: i32, h: i32) -> (u32, u32, u32) {
    let (surface, xdg, toplevel) = f.toplevel("regress").unwrap();
    sync(c, f);
    let serial = f.info(xdg).configure.expect("a configure");
    f.req(xdg, "ack_configure", vec![U(serial)]);
    let buffer = f.shm_buffer(w, h, 1).unwrap();
    f.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    f.req(surface, "commit", vec![]);
    sync(c, f);
    c.run_until("the toplevel to be shown", |c| {
        c.state.scene.toplevels().any(|n| n.is_visible()) && c.state.frame_is_current()
    });
    (surface, xdg, toplevel)
}

fn new() -> Val {
    N(0)
}

/// smithay builds a rectangle of a region's numbers as they come; a
/// negative size is a debug assertion (`Size` of negative size), huge edges
/// overflow in hit testing. Found by the fuzzer (seed 1007):
/// `wl_region.add(1900, 434, -746, -670)`.
#[test]
fn regions_and_damage_with_negative_or_huge_sizes() {
    let (mut c, mut f) = start("regress-negative-rects");
    let compositor = f.global("wl_compositor").unwrap();
    let (surface, _, _) = mapped_toplevel(&mut c, &mut f, 100, 80);
    let region = f.req(compositor, "create_region", vec![new()]).unwrap();
    f.req(region, "add", vec![I(1900), I(434), I(-746), I(-670)]);
    f.req(
        region,
        "add",
        vec![I(i32::MAX - 1), I(i32::MAX - 1), I(i32::MAX), I(i32::MAX)],
    );
    f.req(
        region,
        "add",
        vec![I(i32::MIN), I(i32::MIN), I(i32::MAX), I(i32::MAX)],
    );
    f.req(region, "subtract", vec![I(0), I(0), I(-1), I(i32::MIN)]);
    f.req(surface, "set_input_region", vec![O(region)]);
    f.req(surface, "set_opaque_region", vec![O(region)]);
    f.req(surface, "damage", vec![I(0), I(0), I(-10), I(-10)]);
    f.req(
        surface,
        "damage",
        vec![I(i32::MAX), I(i32::MAX), I(i32::MAX), I(i32::MAX)],
    );
    f.req(
        surface,
        "damage_buffer",
        vec![I(i32::MIN), I(0), I(i32::MAX), I(i32::MAX)],
    );
    f.req(surface, "commit", vec![]);
    sync(&mut c, &mut f);
    // Hit testing reads the input region.
    for (x, y) in [(10.0, 10.0), (50.0, 40.0), (1000.0, 600.0)] {
        c.state.pointer_to(x, y);
        c.dispatch(Duration::from_millis(5));
    }
    sync(&mut c, &mut f);
    c.settle();
    assert!(!f.dead(), "{:?}", f.error);
}
