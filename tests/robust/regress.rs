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

/// A virtual keyboard's keymap fd shorter than the size it gives: smithay
/// passes it to xkbcommon, which maps `size` bytes and reads past the end
/// of the file: SIGBUS, the compositor dies (release builds too). Found by
/// the fuzzer (seed 1007): `keymap(1, <memfd of 0 bytes>, 4096)`.
#[test]
fn virtual_keyboard_keymap_shorter_than_its_size() {
    let (mut c, mut f) = start("regress-keymap-sigbus");
    let manager = f.global("zwp_virtual_keyboard_manager_v1").unwrap();
    let seat = f.global("wl_seat").unwrap();
    mapped_toplevel(&mut c, &mut f, 100, 80);
    for (file, size) in [
        (0u64, 4096u32),
        (1, 4096),
        (4096, 1 << 20),
        (4096, u32::MAX),
        (0, 0),
    ] {
        let keyboard = f
            .req(manager, "create_virtual_keyboard", vec![O(seat), new()])
            .unwrap();
        let fd = f.memfd(file);
        f.req(keyboard, "keymap", vec![U(1), H(fd), U(size)]);
        // Before any keymap was taken, a key is `no_keymap`; this one
        // must not have been taken.
        sync(&mut c, &mut f);
        assert!(!f.dead(), "{:?}", f.error);
    }
    // A real keymap still works.
    let keyboard = f
        .req(manager, "create_virtual_keyboard", vec![O(seat), new()])
        .unwrap();
    let text = smithay::input::keyboard::xkb::Keymap::new_from_names(
        &smithay::input::keyboard::xkb::Context::new(0),
        "",
        "",
        "us",
        "",
        None,
        0,
    )
    .map(|k| k.get_as_string(smithay::input::keyboard::xkb::KEYMAP_FORMAT_TEXT_V1));
    if let Some(text) = text {
        let mut bytes = text.into_bytes();
        bytes.push(0);
        let fd = f.memfd(bytes.len() as u64);
        rustix::io::pwrite(&fd, &bytes, 0).unwrap();
        f.req(keyboard, "keymap", vec![U(1), H(fd), U(bytes.len() as u32)]);
        f.req(keyboard, "key", vec![U(0), U(30), U(1)]);
        f.req(keyboard, "key", vec![U(0), U(30), U(0)]);
        sync(&mut c, &mut f);
        assert!(!f.dead(), "a real keymap: {:?}", f.error);
    }
}

fn positioner(f: &mut Fuzzer) -> u32 {
    let wm = f.global("xdg_wm_base").unwrap();
    let p = f.req(wm, "create_positioner", vec![new()]).unwrap();
    f.req(p, "set_size", vec![I(10), I(10)]);
    f.req(p, "set_anchor_rect", vec![I(0), I(0), I(1), I(1)]);
    p
}

/// A popup whose parent is its own xdg_surface, or one with no role that
/// then becomes a popup of it: smithay takes the parent as it comes, and
/// walking up to the root (limen places every new popup against its root's
/// output) never ends: the compositor hangs. Each must be
/// `xdg_wm_base.invalid_popup_parent` instead.
#[test]
fn popups_whose_parents_lead_nowhere() {
    let cases: [&str; 3] = ["itself", "a loop of two", "a parent without a role"];
    for case in cases {
        let (mut c, mut f) = start("regress-popup-parent");
        let wm = f.global("xdg_wm_base").unwrap();
        let a = f.surface().unwrap();
        let xa = f.req(wm, "get_xdg_surface", vec![new(), O(a)]).unwrap();
        let p = positioner(&mut f);
        match case {
            "itself" => {
                f.req(xa, "get_popup", vec![new(), O(xa), O(p)]);
            }
            "a loop of two" => {
                let b = f.surface().unwrap();
                let xb = f.req(wm, "get_xdg_surface", vec![new(), O(b)]).unwrap();
                f.req(xa, "get_popup", vec![new(), O(xb), O(p)]);
                f.req(xb, "get_popup", vec![new(), O(xa), O(p)]);
            }
            _ => {
                let b = f.surface().unwrap();
                let xb = f.req(wm, "get_xdg_surface", vec![new(), O(b)]).unwrap();
                f.req(xa, "get_popup", vec![new(), O(xb), O(p)]);
            }
        }
        f.req(a, "commit", vec![]);
        sync(&mut c, &mut f);
        let error = f
            .error
            .clone()
            .unwrap_or_else(|| panic!("{case}: no error"));
        assert_eq!(
            (error.interface.as_str(), error.name),
            ("xdg_wm_base", Some("invalid_popup_parent")),
            "{case}: {error:?}"
        );
        c.settle();
    }
    // Nested popups of a toplevel are fine.
    let (mut c, mut f) = start("regress-popup-parent-ok");
    let wm = f.global("xdg_wm_base").unwrap();
    let (_, top, _) = mapped_toplevel(&mut c, &mut f, 200, 200);
    let mut parent = top;
    for _ in 0..5 {
        let s = f.surface().unwrap();
        let x = f.req(wm, "get_xdg_surface", vec![new(), O(s)]).unwrap();
        let p = positioner(&mut f);
        f.req(x, "get_popup", vec![new(), O(parent), O(p)]);
        f.req(s, "commit", vec![]);
        parent = x;
    }
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
}
