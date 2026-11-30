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
/// the fuzzer (seed 1007): `keymap(1, <memfd of 0 bytes>, 4096)`. (main's
/// fix refuses such a keymap with `no_keymap`.)
#[test]
fn virtual_keyboard_keymap_shorter_than_its_size() {
    for (file, size) in [
        (0u64, 4096u32),
        (1, 4096),
        (4096, 1 << 20),
        (4096, u32::MAX),
        (0, 0),
    ] {
        let (mut c, mut f) = start("regress-keymap-sigbus");
        let manager = f.global("zwp_virtual_keyboard_manager_v1").unwrap();
        let seat = f.global("wl_seat").unwrap();
        mapped_toplevel(&mut c, &mut f, 100, 80);
        let keyboard = f
            .req(manager, "create_virtual_keyboard", vec![O(seat), new()])
            .unwrap();
        let fd = f.memfd(file);
        f.req(keyboard, "keymap", vec![U(1), H(fd), U(size)]);
        f.req(keyboard, "key", vec![U(0), U(30), U(1)]);
        sync(&mut c, &mut f);
        // The compositor lives; the client is told it has no keymap.
        assert_eq!(
            f.error.as_ref().and_then(|e| e.name),
            Some("no_keymap"),
            "{file} {size}"
        );
        c.settle();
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

/// A layer surface (300x40 at the top), not mapped: its popups are placed
/// against its output all the same.
fn panel(f: &mut Fuzzer) -> u32 {
    let shell = f.global("zwlr_layer_shell_v1").unwrap();
    let surface = f.surface().unwrap();
    let layer = f
        .req(
            shell,
            "get_layer_surface",
            vec![new(), O(surface), O(0), U(2), S(Some(b"panel".to_vec()))],
        )
        .unwrap();
    f.req(layer, "set_size", vec![U(300), U(40)]);
    f.req(layer, "set_anchor", vec![U(1)]);
    f.req(surface, "commit", vec![]);
    layer
}

/// A popup of `parent` (0: none yet): its surface, xdg_surface, xdg_popup.
fn chain_popup(f: &mut Fuzzer, parent: u32) -> (u32, u32, u32) {
    let wm = f.global("xdg_wm_base").unwrap();
    let s = f.surface().unwrap();
    let x = f.req(wm, "get_xdg_surface", vec![new(), O(s)]).unwrap();
    let p = positioner(f);
    let popup = f.req(x, "get_popup", vec![new(), O(parent), O(p)]).unwrap();
    (s, x, popup)
}

/// The protocol error the client got, as (interface, name).
fn error_of(f: &Fuzzer) -> Option<(String, Option<&'static str>)> {
    f.error.as_ref().map(|e| (e.interface.clone(), e.name))
}

/// Popups of popups of a layer surface (a panel's submenus, which scaena
/// makes): limen refused them with `invalid_popup_parent` because the
/// chain had to end in a toplevel. A submenu made on the panel's menu
/// before `get_popup` gives the menu its parent, or after, is placed and
/// configured once its menu is mapped; one whose chain still leads nowhere
/// at its first commit, a second `get_popup` of the same popup and a menu
/// destroyed before its submenu are the protocol's errors.
#[test]
fn popups_nested_on_layer_surfaces() {
    for order in ["before", "between", "after"] {
        let (mut c, mut f) = start("regress-layer-chain");
        let layer = panel(&mut f);
        let (menu, menu_xdg, menu_popup) = chain_popup(&mut f, 0);
        let mut child = None;
        if order == "before" {
            child = Some(chain_popup(&mut f, menu_xdg));
        }
        f.req(layer, "get_popup", vec![O(menu_popup)]);
        if order == "between" {
            child = Some(chain_popup(&mut f, menu_xdg));
        }
        f.req(menu, "commit", vec![]);
        if order == "after" {
            child = Some(chain_popup(&mut f, menu_xdg));
        }
        let (sub, sub_xdg, sub_popup) = child.unwrap();
        f.req(sub, "commit", vec![]);
        sync(&mut c, &mut f);
        assert_eq!(error_of(&f), None, "{order}");
        // The submenu waits for its menu to be mapped.
        assert!(f.info(sub_xdg).configure.is_none(), "{order}");
        let serial = f.info(menu_xdg).configure.expect("the menu's configure");
        f.req(menu_xdg, "ack_configure", vec![U(serial)]);
        let buffer = f.shm_buffer(10, 10, 1).unwrap();
        f.req(menu, "attach", vec![O(buffer), I(0), I(0)]);
        f.req(menu, "commit", vec![]);
        sync(&mut c, &mut f);
        let serial = f.info(sub_xdg).configure.expect("the submenu's configure");
        f.req(sub_xdg, "ack_configure", vec![U(serial)]);
        let buffer = f.shm_buffer(10, 10, 1).unwrap();
        f.req(sub, "attach", vec![O(buffer), I(0), I(0)]);
        f.req(sub, "commit", vec![]);
        sync(&mut c, &mut f);
        let root = c
            .state
            .scene
            .layers()
            .next()
            .unwrap()
            .surface
            .wl_surface()
            .clone();
        assert_eq!(
            smithay::desktop::PopupManager::popups_for_surface(&root).count(),
            2,
            "{order}"
        );
        // Taken down children first: no error.
        for (s, x, p) in [(sub, sub_xdg, sub_popup), (menu, menu_xdg, menu_popup)] {
            f.req(p, "destroy", vec![]);
            f.req(x, "destroy", vec![]);
            f.req(s, "destroy", vec![]);
        }
        sync(&mut c, &mut f);
        assert_eq!(error_of(&f), None, "{order}");
        c.settle();
    }

    let errors: [(&str, &str); 3] = [
        (
            "a submenu committed before its menu has a parent",
            "invalid_popup_parent",
        ),
        ("get_popup of a popup with a parent", "invalid_popup_parent"),
        (
            "the menu destroyed before its submenu",
            "not_the_topmost_popup",
        ),
    ];
    for (case, expected) in errors {
        let (mut c, mut f) = start("regress-layer-chain-error");
        let layer = panel(&mut f);
        let (menu, menu_xdg, menu_popup) = chain_popup(&mut f, 0);
        let (sub, _, _) = chain_popup(&mut f, menu_xdg);
        match case {
            "a submenu committed before its menu has a parent" => {
                f.req(sub, "commit", vec![]);
            }
            "get_popup of a popup with a parent" => {
                f.req(layer, "get_popup", vec![O(menu_popup)]);
                f.req(layer, "get_popup", vec![O(menu_popup)]);
            }
            _ => {
                f.req(layer, "get_popup", vec![O(menu_popup)]);
                f.req(menu, "commit", vec![]);
                f.req(sub, "commit", vec![]);
                f.req(menu_popup, "destroy", vec![]);
            }
        }
        sync(&mut c, &mut f);
        assert_eq!(
            error_of(&f),
            Some(("xdg_wm_base".to_string(), Some(expected))),
            "{case}"
        );
        c.settle();
    }
}

/// Positioner values, the window geometry and size limits near the ends
/// of i32, or negative: smithay builds `Size`s of them (a debug assertion
/// when negative) and adds anchor rectangle, offset and size up when it
/// places a popup (`get_anchor_point` overflows). Negative sizes where the
/// protocol forbids them are its errors; the rest is placed somewhere.
#[test]
fn xdg_shell_numbers_at_the_ends_of_i32() {
    let (mut c, mut f) = start("regress-xdg-numbers");
    let wm = f.global("xdg_wm_base").unwrap();
    let (surface, xdg, toplevel) = mapped_toplevel(&mut c, &mut f, 200, 200);
    for (rect, offset, parent) in [
        ((0, i32::MAX, 2, 2), (0, 0), (100, 100)),
        ((0, 0, 1, 1), (i32::MAX, 0), (100, 100)),
        (
            (i32::MIN, i32::MIN, i32::MAX, i32::MAX),
            (i32::MIN, i32::MIN),
            (-1, -5),
        ),
        ((10, 10, 0, 0), (0, 0), (i32::MAX, i32::MAX)),
    ] {
        let p = f.req(wm, "create_positioner", vec![new()]).unwrap();
        f.req(p, "set_size", vec![I(i32::MAX), I(1)]);
        f.req(
            p,
            "set_anchor_rect",
            vec![I(rect.0), I(rect.1), I(rect.2), I(rect.3)],
        );
        f.req(p, "set_offset", vec![I(offset.0), I(offset.1)]);
        f.req(p, "set_parent_size", vec![I(parent.0), I(parent.1)]);
        f.req(p, "set_constraint_adjustment", vec![U(63)]);
        let s = f.surface().unwrap();
        let x = f.req(wm, "get_xdg_surface", vec![new(), O(s)]).unwrap();
        let popup = f.req(x, "get_popup", vec![new(), O(xdg), O(p)]).unwrap();
        f.req(s, "commit", vec![]);
        f.req(popup, "reposition", vec![O(p), U(1)]);
        sync(&mut c, &mut f);
        assert!(f.error.is_none(), "{rect:?} {offset:?}: {:?}", f.error);
    }
    f.req(
        xdg,
        "set_window_geometry",
        vec![I(i32::MIN), I(i32::MAX), I(i32::MAX), I(i32::MAX)],
    );
    f.req(toplevel, "set_max_size", vec![I(i32::MAX), I(i32::MAX)]);
    f.req(toplevel, "set_min_size", vec![I(i32::MAX), I(i32::MAX)]);
    f.req(surface, "commit", vec![]);
    sync(&mut c, &mut f);
    c.settle();
    assert!(f.error.is_none(), "{:?}", f.error);
    // What the protocol forbids is its error.
    for (request, args, interface, name) in [
        (
            "set_window_geometry",
            vec![I(0), I(0), I(-1), I(10)],
            "xdg_surface",
            "invalid_size",
        ),
        (
            "set_max_size",
            vec![I(-1), I(0)],
            "xdg_toplevel",
            "invalid_size",
        ),
        (
            "set_min_size",
            vec![I(0), I(i32::MIN)],
            "xdg_toplevel",
            "invalid_size",
        ),
    ] {
        let (mut c, mut f) = start("regress-xdg-numbers-errors");
        let (_, xdg, toplevel) = mapped_toplevel(&mut c, &mut f, 50, 50);
        let target = if interface == "xdg_surface" {
            xdg
        } else {
            toplevel
        };
        f.req(target, request, args);
        sync(&mut c, &mut f);
        let error = f.error.clone().expect("an error");
        assert_eq!(
            (error.interface.as_str(), error.name),
            (interface, Some(name))
        );
    }
    // A zero-sized anchor rectangle is allowed.
    let (mut c, mut f) = start("regress-xdg-zero-anchor");
    let (_, xdg, _) = mapped_toplevel(&mut c, &mut f, 50, 50);
    let wm = f.global("xdg_wm_base").unwrap();
    let p = f.req(wm, "create_positioner", vec![new()]).unwrap();
    f.req(p, "set_size", vec![I(10), I(10)]);
    f.req(p, "set_anchor_rect", vec![I(5), I(5), I(0), I(0)]);
    let s = f.surface().unwrap();
    let x = f.req(wm, "get_xdg_surface", vec![new(), O(s)]).unwrap();
    f.req(x, "get_popup", vec![new(), O(xdg), O(p)]);
    f.req(s, "commit", vec![]);
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "a zero anchor rectangle: {:?}", f.error);
}

/// A security context whose listen fd is no listening socket: smithay
/// accepts on it when it is readable, the accept fails, and smithay returns
/// that error from its event source, which ends the compositor's event
/// loop (the session). Each must be `invalid_listen_fd`, and a real listener
/// still works.
#[test]
fn security_context_listeners_that_do_not_listen() {
    let kinds = [
        "socketpair",
        "unbound socket",
        "eventfd",
        "pipe",
        "memfd",
        "datagram",
    ];
    for kind in kinds {
        let (mut c, mut f) = start("regress-security-listener");
        let manager = f.global("wp_security_context_manager_v1").unwrap();
        let listen: std::os::fd::OwnedFd = match kind {
            "socketpair" => {
                let (a, b) = std::os::unix::net::UnixStream::pair().unwrap();
                std::io::Write::write_all(&mut &b, b"readable").unwrap();
                f.kept.push(b.into());
                a.into()
            }
            "unbound socket" => rustix::net::socket(
                rustix::net::AddressFamily::UNIX,
                rustix::net::SocketType::STREAM,
                None,
            )
            .unwrap(),
            "eventfd" => rustix::event::eventfd(1, rustix::event::EventfdFlags::empty()).unwrap(),
            "pipe" => {
                let (r, w) = rustix::pipe::pipe().unwrap();
                rustix::io::write(&w, b"readable").unwrap();
                f.kept.push(w);
                r
            }
            "memfd" => f.memfd(4096),
            _ => {
                let path = c.runtime_dir().join("fuzz-datagram");
                let s = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
                let _ = std::fs::remove_file(&path);
                s.into()
            }
        };
        let (close_r, close_w) = rustix::pipe::pipe().unwrap();
        f.kept.push(close_w);
        let context = f
            .req(
                manager,
                "create_listener",
                vec![new(), H(listen), H(close_r)],
            )
            .unwrap();
        f.req(context, "commit", vec![]);
        sync(&mut c, &mut f);
        // The compositor goes on (the harness fails on an event loop error).
        for _ in 0..5 {
            c.dispatch(Duration::from_millis(2));
        }
        let error = f
            .error
            .clone()
            .unwrap_or_else(|| panic!("{kind}: no error"));
        assert_eq!(
            (error.interface.as_str(), error.name),
            ("wp_security_context_manager_v1", Some("invalid_listen_fd")),
            "{kind}"
        );
    }
    // A real listener: a client connecting there is sandboxed.
    let (mut c, mut f) = start("regress-security-listener-ok");
    let manager = f.global("wp_security_context_manager_v1").unwrap();
    let path = c.runtime_dir().join("sandbox");
    let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
    let (close_r, close_w) = rustix::pipe::pipe().unwrap();
    let context = f
        .req(
            manager,
            "create_listener",
            vec![new(), H(listener.into()), H(close_r)],
        )
        .unwrap();
    f.req(
        context,
        "set_app_id",
        vec![S(Some(b"org.example.Sandboxed".to_vec()))],
    );
    f.req(context, "commit", vec![]);
    sync(&mut c, &mut f);
    let runtime = c.runtime_dir().to_path_buf();
    let mut sandboxed = Fuzzer::connect(&path, 1, "sandboxed", &runtime);
    sandboxed.get_registry();
    sync(&mut c, &mut sandboxed);
    assert!(!sandboxed.globals.is_empty());
    assert!(
        !sandboxed
            .globals
            .iter()
            .any(|g| g.1 == "wp_security_context_manager_v1"),
        "a sandboxed client sees the security context manager"
    );
    drop(close_w);
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// An input method that takes the keyboard grab while the session is
/// locked: smithay grants `grab_keyboard` at any time, and the lock ended
/// grabs only when it began, so every key typed into the lock (the
/// password) went to that client.
#[test]
fn input_method_keyboard_grab_while_locked() {
    use limen::backend::TestInput;
    let (mut c, mut ime) = start("regress-ime-lock");
    mapped_toplevel(&mut c, &mut ime, 100, 100);
    let runtime = c.runtime_dir().to_path_buf();
    let mut lock = Fuzzer::connect(&c.state.socket_path, 2, "lock", &runtime);
    lock.get_registry();
    sync(&mut c, &mut lock);
    let manager = lock.global("ext_session_lock_manager_v1").unwrap();
    let output = lock.global("wl_output").unwrap();
    let seat = lock.global("wl_seat").unwrap();
    lock.req(seat, "get_keyboard", vec![new()]);
    let l = lock.req(manager, "lock", vec![new()]).unwrap();
    let surface = lock.surface().unwrap();
    let lock_surface = lock
        .req(l, "get_lock_surface", vec![new(), O(surface), O(output)])
        .unwrap();
    sync(&mut c, &mut lock);
    let serial = lock.info(lock_surface).configure.unwrap();
    let (w, h) = lock.info(lock_surface).size.unwrap();
    lock.req(lock_surface, "ack_configure", vec![U(serial)]);
    let buffer = lock.shm_buffer(w, h, 1).unwrap();
    lock.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    lock.req(surface, "commit", vec![]);
    sync(&mut c, &mut lock);
    c.run_until("the lock to be confirmed", |c| {
        c.state.scene.lock.is_locked()
    });
    while !lock.seen.contains_key(&("ext_session_lock_v1", "locked")) {
        lock.pump(&mut c);
    }
    // The input method grabs the keyboard after the lock began.
    let manager = ime.global("zwp_input_method_manager_v2").unwrap();
    let seat = ime.global("wl_seat").unwrap();
    let im = ime
        .req(manager, "get_input_method", vec![O(seat), new()])
        .unwrap();
    ime.req(im, "grab_keyboard", vec![new()]);
    sync(&mut c, &mut ime);
    for key in [30, 31, 32] {
        c.state.key(key, true);
        c.state.key(key, false);
    }
    sync(&mut c, &mut ime);
    sync(&mut c, &mut lock);
    assert_eq!(
        ime.seen.get(&("zwp_input_method_keyboard_grab_v2", "key")),
        None,
        "the input method got keys typed into the lock"
    );
    assert_eq!(
        lock.seen.get(&("wl_keyboard", "key")),
        Some(&6),
        "the lock got the keys"
    );
}

/// A popup of a background client grabbing with the serial of a press
/// another client got (serials count up for everyone, so the latest is
/// easy to guess): limen took any recent press, so the background client's
/// popup got the keyboard, and kept it under a session lock too.
#[test]
fn popup_grab_with_another_clients_press() {
    use limen::backend::TestInput;
    let (mut c, mut b) = start("regress-popup-steal");
    let runtime = c.runtime_dir().to_path_buf();
    let (_, b_xdg, _) = mapped_toplevel(&mut c, &mut b, 100, 100);
    let b_seat = b.global("wl_seat").unwrap();
    b.req(b_seat, "get_keyboard", vec![new()]);
    let mut a = Fuzzer::connect(&c.state.socket_path, 3, "a", &runtime);
    a.get_registry();
    sync(&mut c, &mut a);
    let (_, a_xdg, _) = mapped_toplevel(&mut c, &mut a, 100, 100);
    let a_seat = a.global("wl_seat").unwrap();
    a.req(a_seat, "get_keyboard", vec![new()]);
    sync(&mut c, &mut a);
    sync(&mut c, &mut b);
    // The newest window has the keyboard: a press for A.
    c.state.key(30, true);
    c.state.key(30, false);
    sync(&mut c, &mut a);
    let serial = u32::from(c.state.clients.press_serials.back().unwrap().0);
    let popup = |f: &mut Fuzzer, parent: u32| {
        let wm = f.global("xdg_wm_base").unwrap();
        let s = f.surface().unwrap();
        let x = f.req(wm, "get_xdg_surface", vec![new(), O(s)]).unwrap();
        let p = positioner(f);
        let popup = f.req(x, "get_popup", vec![new(), O(parent), O(p)]).unwrap();
        (s, popup)
    };
    let (_, b_popup) = popup(&mut b, b_xdg);
    b.req(b_popup, "grab", vec![O(b_seat), U(serial)]);
    sync(&mut c, &mut b);
    assert!(
        b.seen.contains_key(&("xdg_popup", "popup_done")),
        "a popup grabbed with another client's press"
    );
    c.state.key(31, true);
    c.state.key(31, false);
    sync(&mut c, &mut b);
    assert_eq!(b.seen.get(&("wl_keyboard", "key")), None, "B got keys");
    // The client that got the press may grab with it.
    let (_, a_popup) = popup(&mut a, a_xdg);
    a.req(a_popup, "grab", vec![O(a_seat), U(serial)]);
    sync(&mut c, &mut a);
    assert!(!a.seen.contains_key(&("xdg_popup", "popup_done")));
    assert!(a.error.is_none() && b.error.is_none());
}

/// Layer surfaces with margins and sizes at the ends of their types:
/// smithay makes a negative `Size` of a width from 2^31 (a debug
/// assertion), limen's arrangement added `i32::MIN` margins to positions
/// (overflow), and a negative margin on the edge of an exclusive zone made
/// the usable area larger than the output.
#[test]
fn layer_surfaces_with_absurd_margins_and_sizes() {
    let (mut c, mut f) = start("regress-layer-numbers");
    // Anchor, size, margins, exclusive zone.
    type Case = (u32, (u32, u32), [i32; 4], i32);
    let cases: [Case; 6] = [
        (4, (1, 1), [0, 0, 0, i32::MIN], 30),
        (2 | 1 | 8, (0x8000_0000, 0), [0, 0, 0, 0], 30),
        (1, (0, 30), [i32::MIN, 0, 0, 0], 30),
        (1 | 4 | 8, (0, 30), [-100_000, 0, 0, 0], 30),
        (2, (u32::MAX, u32::MAX), [i32::MAX; 4], i32::MAX),
        (1 | 2 | 4 | 8, (0, 0), [i32::MIN; 4], -1),
    ];
    for (anchor, size, margin, zone) in cases {
        let shell = f.global("zwlr_layer_shell_v1").unwrap();
        let s = f.surface().unwrap();
        let ls = f
            .req(
                shell,
                "get_layer_surface",
                vec![new(), O(s), O(0), U(2), S(Some(b"x".to_vec()))],
            )
            .unwrap();
        f.req(ls, "set_anchor", vec![U(anchor)]);
        f.req(ls, "set_size", vec![U(size.0), U(size.1)]);
        f.req(ls, "set_exclusive_zone", vec![I(zone)]);
        f.req(
            ls,
            "set_margin",
            vec![I(margin[0]), I(margin[1]), I(margin[2]), I(margin[3])],
        );
        f.req(s, "commit", vec![]);
        sync(&mut c, &mut f);
        if f.dead() {
            // A size the protocol forbids (zero without both anchors).
            assert_eq!(
                f.error.as_ref().and_then(|e| e.name),
                Some("invalid_size"),
                "{anchor} {size:?}: {:?}",
                f.error
            );
            let (c2, f2) = start("regress-layer-numbers");
            (c, f) = (c2, f2);
            continue;
        }
        if let Some(serial) = f.info(ls).configure {
            f.req(ls, "ack_configure", vec![U(serial)]);
            let b = f.shm_buffer(10, 10, 1).unwrap();
            f.req(s, "attach", vec![O(b), I(0), I(0)]);
            f.req(s, "commit", vec![]);
            sync(&mut c, &mut f);
        }
        c.settle();
        let output = c.state.scene.primary_output().cloned().unwrap();
        let area = limen::output::logical_area(&output);
        let usable = c.state.scene.usable_area_of(&output);
        assert!(
            area.contains_rect(usable),
            "{anchor} {size:?} {margin:?}: usable area {usable:?} beyond the output {area:?}"
        );
    }
}

/// A cursor surface whose hotspot is at the ends of i32: limen subtracted
/// it from the pointer position for every frame (overflow).
#[test]
fn cursor_hotspot_at_the_ends_of_i32() {
    use limen::backend::TestInput;
    let (mut c, mut f) = start("regress-cursor-hotspot");
    mapped_toplevel(&mut c, &mut f, 200, 200);
    let seat = f.global("wl_seat").unwrap();
    let pointer = f.req(seat, "get_pointer", vec![new()]).unwrap();
    sync(&mut c, &mut f);
    c.state.pointer_to(50.0, 50.0);
    sync(&mut c, &mut f);
    let enter = f.serials.back().copied().unwrap_or(0);
    let cursor = f.surface().unwrap();
    let b = f.shm_buffer(16, 16, 0).unwrap();
    f.req(cursor, "attach", vec![O(b), I(0), I(0)]);
    f.req(cursor, "commit", vec![]);
    for (x, y) in [(i32::MIN, i32::MAX), (i32::MAX, i32::MIN), (-1, -1)] {
        f.req(pointer, "set_cursor", vec![U(enter), O(cursor), I(x), I(y)]);
        sync(&mut c, &mut f);
        c.state.pointer_to(60.0, 70.0);
        c.settle();
        c.state.pointer_to(50.0, 50.0);
        c.settle();
    }
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// xdg-foreign: smithay exported any surface; when another client
/// imported the handle and called `set_parent_of`, that client (a portal,
/// say) got `invalid_surface` and was disconnected for the exporter's
/// mistake. The exporter must get it.
#[test]
fn foreign_export_of_a_surface_without_a_toplevel() {
    let (mut c, mut a) = start("regress-foreign");
    let runtime = c.runtime_dir().to_path_buf();
    let mut b = Fuzzer::connect(&c.state.socket_path, 1, "b", &runtime);
    b.get_registry();
    sync(&mut c, &mut b);
    let (b_surface, _, _) = mapped_toplevel(&mut c, &mut b, 100, 100);
    // A good export first: B's dialog gets A's window as parent.
    let (a_surface, _, _) = mapped_toplevel(&mut c, &mut a, 100, 100);
    let exporter = a.global("zxdg_exporter_v2").unwrap();
    a.req(exporter, "export_toplevel", vec![new(), O(a_surface)]);
    sync(&mut c, &mut a);
    let handle = a
        .strings
        .get("handle")
        .and_then(|h| h.last().cloned())
        .unwrap();
    let importer = b.global("zxdg_importer_v2").unwrap();
    let imported = b
        .req(importer, "import_toplevel", vec![new(), S(Some(handle))])
        .unwrap();
    b.req(imported, "set_parent_of", vec![O(b_surface)]);
    sync(&mut c, &mut b);
    assert!(b.error.is_none(), "{:?}", b.error);
    // A surface without a role.
    let bare = a.surface().unwrap();
    a.req(exporter, "export_toplevel", vec![new(), O(bare)]);
    sync(&mut c, &mut a);
    let error = a.error.clone().expect("an error for the exporter");
    assert_eq!(
        (error.interface.as_str(), error.name),
        ("zxdg_exporter_v2", Some("invalid_surface"))
    );
    sync(&mut c, &mut b);
    assert!(
        b.error.is_none(),
        "the importer was disconnected: {:?}",
        b.error
    );
}

/// A second tearing control object for a surface: limen posted
/// `tearing_control_exists` on the wl_surface, where its code reads as
/// `wl_surface.invalid_scale`.
#[test]
fn second_tearing_control_is_the_managers_error() {
    let (mut c, mut f) = start("regress-tearing");
    let manager = f.global("wp_tearing_control_manager_v1").unwrap();
    let s = f.surface().unwrap();
    let first = f
        .req(manager, "get_tearing_control", vec![new(), O(s)])
        .unwrap();
    // Destroyed, a new one is fine.
    f.req(first, "destroy", vec![]);
    f.req(manager, "get_tearing_control", vec![new(), O(s)]);
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    f.req(manager, "get_tearing_control", vec![new(), O(s)]);
    sync(&mut c, &mut f);
    let error = f.error.clone().expect("an error");
    assert_eq!(
        (error.interface.as_str(), error.name),
        (
            "wp_tearing_control_manager_v1",
            Some("tearing_control_exists")
        )
    );
}

/// A null string where the protocol allows none: wayland-rs passes it on
/// and its generated parsing code unwraps it, so the compositor panicked
/// (release builds too) before any of limen's code saw the request. Found
/// by the fuzzer (seed 5036): `wl_data_source.offer(null)`. limen
/// dispatches each client inside a guard that disconnects it instead.
#[test]
fn null_string_where_none_is_allowed() {
    let (mut c, mut f) = start("regress-null-string");
    let runtime = c.runtime_dir().to_path_buf();
    let mut other = Fuzzer::connect(&c.state.socket_path, 1, "other", &runtime);
    other.get_registry();
    sync(&mut c, &mut other);
    let manager = f.global("wl_data_device_manager").unwrap();
    let source = f.req(manager, "create_data_source", vec![new()]).unwrap();
    f.req(source, "offer", vec![S(None)]);
    sync(&mut c, &mut f);
    let error = f.error.clone().expect("the client is disconnected");
    assert_eq!(
        (error.interface.as_str(), error.code),
        ("wl_display", 3),
        "{error:?}"
    );
    assert_eq!(c.state.guard.caught, 1);
    // Everyone else goes on.
    sync(&mut c, &mut other);
    mapped_toplevel(&mut c, &mut other, 50, 50);
    assert!(other.error.is_none());
    // And so does a client with a null string in another request.
    let (mut c, mut f) = start("regress-null-string-2");
    let (_, _, toplevel) = mapped_toplevel(&mut c, &mut f, 50, 50);
    f.req(toplevel, "set_title", vec![S(None)]);
    sync(&mut c, &mut f);
    assert_eq!(f.error.as_ref().map(|e| e.code), Some(3));
    c.settle();
}

/// xdg-activation: a token was accepted when its serial was no older than
/// the last keyboard enter, whichever client got that event. Serials count
/// up for everyone, so a client in the background could name the latest
/// and have the window manager raise its window over the one in use.
#[test]
fn activation_token_with_another_clients_serial() {
    use limen::backend::TestInput;
    let (mut c, mut background) = start("regress-activation");
    let runtime = c.runtime_dir().to_path_buf();
    let (bg_surface, _, _) = mapped_toplevel(&mut c, &mut background, 60, 60);
    let mut focused = Fuzzer::connect(&c.state.socket_path, 1, "focused", &runtime);
    focused.get_registry();
    sync(&mut c, &mut focused);
    mapped_toplevel(&mut c, &mut focused, 60, 60);
    let seat = focused.global("wl_seat").unwrap();
    focused.req(seat, "get_keyboard", vec![new()]);
    sync(&mut c, &mut focused);
    c.state.key(30, true);
    c.state.key(30, false);
    sync(&mut c, &mut focused);
    let serial = u32::from(c.state.clients.press_serials.back().unwrap().0);
    let token_of = |f: &mut Fuzzer, c: &mut Compositor, serial: u32| {
        let activation = f.global("xdg_activation_v1").unwrap();
        let seat = f.global("wl_seat").unwrap();
        let token = f
            .req(activation, "get_activation_token", vec![new()])
            .unwrap();
        f.req(token, "set_serial", vec![U(serial), O(seat)]);
        f.req(token, "commit", vec![]);
        sync(c, f);
        f.strings
            .get("token")
            .and_then(|t| t.last().cloned())
            .unwrap()
    };
    // The background client names the focused client's press.
    let stolen = token_of(&mut background, &mut c, serial);
    let activation = background.global("xdg_activation_v1").unwrap();
    background.req(activation, "activate", vec![S(Some(stolen)), O(bg_surface)]);
    sync(&mut c, &mut background);
    let bg = c.state.scene.toplevels().next().unwrap();
    assert!(
        bg.urgent,
        "the background window's activation was accepted with another client's serial"
    );
}

/// smithay's `xdg_dialog_v1` holds its toplevel, and the toplevel's data
/// holds the dialog: a reference cycle only the dialog's `destroy`
/// request breaks. A client that went without destroying it left its
/// toplevel's surface state behind for good, and with it a commit the
/// window manager still held (a new window's first buffer), with the shm
/// pool's fd and mapping. Found by the fuzzer (seed 5148): a toplevel with
/// a dialog object, a buffer committed, then a wrong `ack_configure`.
#[test]
fn dialog_of_a_client_that_goes_holds_nothing() {
    use crate::session::{Session, fds_named};
    let _one = crate::session::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut s = Session::start("regress-dialog-leak");
    let base = fds_named(&format!("memfd:{}", s.memfds));
    let runtime = s.c.runtime_dir().to_path_buf();
    let mut f = Fuzzer::connect(&s.c.state.socket_path, 0, "dialog", &runtime);
    f.memfd_name = s.memfds;
    let memfds = s.memfds;
    f.get_registry();
    sync(&mut s.c, &mut f);
    let (surface, xdg, toplevel) = f.toplevel("dialog").unwrap();
    let dialogs = f.global("xdg_wm_dialog_v1").unwrap();
    f.req(dialogs, "get_xdg_dialog", vec![new(), O(toplevel)]);
    sync(&mut s.c, &mut f);
    let serial = f.info(xdg).configure.unwrap();
    f.req(xdg, "ack_configure", vec![U(serial)]);
    let buffer = f.shm_buffer(120, 80, 0).unwrap();
    f.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    f.req(surface, "commit", vec![]);
    // A protocol error ends the client.
    f.req(xdg, "ack_configure", vec![U(serial)]);
    sync(&mut s.c, &mut f);
    assert!(f.error.is_some());
    drop(std::mem::take(&mut f.memfds));
    drop(f);
    s.c.run_until("the client's pools to be closed", |c| {
        c.dispatch(Duration::from_millis(5));
        fds_named(&format!("memfd:{memfds}")) == base
    });
    // Modality still works, and a second dialog object is refused.
    let (mut c, mut f) = start("regress-dialog-modal");
    let (_, _, toplevel) = mapped_toplevel(&mut c, &mut f, 50, 50);
    let dialogs = f.global("xdg_wm_dialog_v1").unwrap();
    let dialog = f
        .req(dialogs, "get_xdg_dialog", vec![new(), O(toplevel)])
        .unwrap();
    f.req(dialog, "set_modal", vec![]);
    sync(&mut c, &mut f);
    let modal = |c: &Compositor| {
        let node = c.state.scene.toplevels().next().unwrap();
        limen::protocol::shell_ext::window_extras(node.wl_surface()).modal
    };
    assert!(modal(&c));
    f.req(dialog, "destroy", vec![]);
    sync(&mut c, &mut f);
    assert!(!modal(&c));
    let again = f
        .req(dialogs, "get_xdg_dialog", vec![new(), O(toplevel)])
        .unwrap();
    f.req(again, "set_modal", vec![]);
    sync(&mut c, &mut f);
    assert!(modal(&c));
    f.req(dialogs, "get_xdg_dialog", vec![new(), O(toplevel)]);
    sync(&mut c, &mut f);
    assert_eq!(f.error.as_ref().and_then(|e| e.name), Some("already_used"));
}

/// An activation token names a surface; smithay keeps tokens (and with
/// them the surface) until one is used, also after the client went. A
/// window manager's hold of the client's first buffer, released after the
/// surface was cleaned up, put the buffer back into the kept surface's
/// state: its shm pool (fd and mapping) stayed for good. Found by the
/// window-manager fuzzer (seed 7000).
#[test]
fn activation_token_of_a_client_that_goes_holds_nothing() {
    use crate::session::{Session, fds_named};
    let _one = crate::session::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut s = Session::start("regress-token-leak");
    let base = fds_named(&format!("memfd:{}", s.memfds));
    let runtime = s.c.runtime_dir().to_path_buf();
    let mut f = Fuzzer::connect(&s.c.state.socket_path, 0, "token", &runtime);
    f.memfd_name = s.memfds;
    let memfds = s.memfds;
    f.get_registry();
    sync(&mut s.c, &mut f);
    let (surface, xdg, _) = f.toplevel("token").unwrap();
    sync(&mut s.c, &mut f);
    let serial = f.info(xdg).configure.unwrap();
    f.req(xdg, "ack_configure", vec![U(serial)]);
    let buffer = f.shm_buffer(120, 80, 0).unwrap();
    f.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    f.req(surface, "commit", vec![]);
    let activation = f.global("xdg_activation_v1").unwrap();
    let token = f
        .req(activation, "get_activation_token", vec![new()])
        .unwrap();
    f.req(token, "set_surface", vec![O(surface)]);
    f.req(token, "commit", vec![]);
    // A protocol error ends the client before the window manager's update.
    f.req(xdg, "ack_configure", vec![U(serial)]);
    sync(&mut s.c, &mut f);
    assert!(f.error.is_some());
    drop(std::mem::take(&mut f.memfds));
    drop(f);
    s.c.run_until("the client's pools to be closed", |c| {
        c.dispatch(Duration::from_millis(5));
        fds_named(&format!("memfd:{memfds}")) == base
    });
    assert_eq!(s.c.state.activation_state.tokens().count(), 0);
}

/// `wl_shm_pool.resize(0)`: smithay posts its error, then goes on and
/// unwraps the size as a `NonZeroUsize`: a panic (release builds too; the
/// guard caught it). Found by the fuzzer (seed 1426).
#[test]
fn shm_pool_resized_to_nothing() {
    for size in [0, -1, i32::MIN] {
        let (mut c, mut f) = start("regress-pool-resize");
        let shm = f.global("wl_shm").unwrap();
        let fd = f.memfd(4096);
        let pool = f
            .req(shm, "create_pool", vec![new(), H(fd), I(4096)])
            .unwrap();
        f.req(pool, "resize", vec![I(size)]);
        sync(&mut c, &mut f);
        assert_eq!(c.state.guard.caught, 0, "{:?}", c.state.guard.last);
        let error = f.error.clone().expect("an error");
        assert_eq!((error.interface.as_str(), error.code), ("wl_shm_pool", 2));
    }
}

/// wlr-output-management: an output placed near the ends of i32
/// (`set_position(-2147483647, -2)`): the layout and every frame subtract
/// margins from it (overflow). Such a configuration `failed`s. Found by
/// the window-manager fuzzer (seed 7182).
#[test]
fn output_placed_at_the_ends_of_i32() {
    let (mut c, mut f) = start("regress-output-position");
    let manager = f.global("zwlr_output_manager_v1").unwrap();
    sync(&mut c, &mut f);
    let serial = f.serials.back().copied().unwrap();
    let head = f.live("zwlr_output_head_v1")[0];
    let config = f
        .req(manager, "create_configuration", vec![new(), U(serial)])
        .unwrap();
    let ch = f.req(config, "enable_head", vec![new(), O(head)]).unwrap();
    f.req(ch, "set_position", vec![I(-2147483647), I(-2)]);
    f.req(config, "apply", vec![]);
    sync(&mut c, &mut f);
    c.settle();
    assert_eq!(
        f.seen.get(&("zwlr_output_configuration_v1", "failed")),
        Some(&1)
    );
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// Coordinates at the ends of i32 wherever a client gives one: the
/// surface offset (`wl_surface.offset`, `attach` with a delta, adding up
/// over commits), subsurface positions, the drag icon's offset, a glass
/// region the size of the type (the backdrop it reads). Each was added to
/// positions without a bound (a debug build panicked on the overflow).
#[test]
fn extreme_coordinates_everywhere() {
    use limen::backend::TestInput;
    let (mut c, mut f) = start("regress-extreme-coordinates");
    let (root, _, _) = mapped_toplevel(&mut c, &mut f, 200, 200);
    let sub = f.global("wl_subcompositor").unwrap();
    let extremes = [
        (i32::MAX, i32::MIN),
        (i32::MIN, i32::MAX),
        (i32::MAX, i32::MAX),
    ];
    // Subsurfaces at the ends, offsets adding up over commits.
    let child = f.surface().unwrap();
    let ss = f
        .req(sub, "get_subsurface", vec![new(), O(child), O(root)])
        .unwrap();
    f.req(ss, "set_desync", vec![]);
    let buffer = f.shm_buffer(20, 20, 0).unwrap();
    for (x, y) in extremes {
        f.req(ss, "set_position", vec![I(x), I(y)]);
        for _ in 0..3 {
            f.req(child, "attach", vec![O(buffer), I(0), I(0)]);
            f.req(child, "offset", vec![I(x), I(y)]);
            f.req(child, "commit", vec![]);
        }
        f.req(root, "offset", vec![I(x), I(y)]);
        f.req(root, "commit", vec![]);
        sync(&mut c, &mut f);
        c.settle();
    }
    // Glass the size of the type.
    if let Some(materials) = f.global("limen_material_manager_v1") {
        let m = f
            .req(materials, "get_surface_materials", vec![new(), O(root)])
            .unwrap();
        let region = f.req(m, "get_region", vec![new()]).unwrap();
        let big = i32::MAX;
        f.req(
            region,
            "set_rounded_rect",
            vec![F(-big), F(-big), F(big), F(big), F(0), F(0), F(0), F(0)],
        );
        f.req(region, "set_blur", vec![F(big)]);
        f.req(root, "commit", vec![]);
        sync(&mut c, &mut f);
        c.settle();
    }
    // A drag with an icon offset to the ends.
    let seat = f.global("wl_seat").unwrap();
    f.req(seat, "get_pointer", vec![new()]);
    sync(&mut c, &mut f);
    c.state.pointer_to(50.0, 50.0);
    c.state.button(0x110, true);
    sync(&mut c, &mut f);
    let serial = f.serials.back().copied().unwrap();
    let manager = f.global("wl_data_device_manager").unwrap();
    let device = f
        .req(manager, "get_data_device", vec![new(), O(seat)])
        .unwrap();
    let source = f.req(manager, "create_data_source", vec![new()]).unwrap();
    f.req(source, "offer", vec![S(Some(b"text/plain".to_vec()))]);
    let icon = f.surface().unwrap();
    f.req(
        device,
        "start_drag",
        vec![O(source), O(root), O(icon), U(serial)],
    );
    for (x, y) in extremes {
        f.req(icon, "attach", vec![O(buffer), I(0), I(0)]);
        f.req(icon, "offset", vec![I(x), I(y)]);
        f.req(icon, "commit", vec![]);
        sync(&mut c, &mut f);
        c.state.pointer_to(60.0, 70.0);
        c.settle();
    }
    c.state.button(0x110, false);
    sync(&mut c, &mut f);
    c.settle();
    // Hit testing over everything, and a cursor surface offset to the ends.
    let pointer = f.live("wl_pointer")[0];
    let cursor = f.surface().unwrap();
    for (x, y) in extremes {
        let enter = f.serials.back().copied().unwrap();
        f.req(pointer, "set_cursor", vec![U(enter), O(cursor), I(x), I(y)]);
        f.req(cursor, "attach", vec![O(buffer), I(0), I(0)]);
        f.req(cursor, "offset", vec![I(x), I(y)]);
        f.req(cursor, "commit", vec![]);
        sync(&mut c, &mut f);
        for (px, py) in [(1.0, 1.0), (100.0, 100.0), (1279.0, 719.0), (640.0, 10.0)] {
            c.state.pointer_to(px, py);
            c.dispatch(Duration::from_millis(1));
        }
        c.settle();
    }
    // The window captured alone (its own geometry and damage).
    if let (Some(list), Some(sources), Some(capture)) = (
        f.global("ext_foreign_toplevel_list_v1"),
        f.global("ext_foreign_toplevel_image_capture_source_manager_v1"),
        f.global("ext_image_copy_capture_manager_v1"),
    ) {
        let _ = list;
        sync(&mut c, &mut f);
        if let Some(handle) = f.live("ext_foreign_toplevel_handle_v1").first().copied() {
            let source = f
                .req(sources, "create_source", vec![new(), O(handle)])
                .unwrap();
            let session = f
                .req(capture, "create_session", vec![new(), O(source), U(1)])
                .unwrap();
            sync(&mut c, &mut f);
            let frame = f.req(session, "create_frame", vec![new()]).unwrap();
            let (w, h) = f.info(session).size.unwrap();
            // No larger than an image the device can make.
            assert!(
                w as u32 <= limen::capture::MAX_CAPTURE_EDGE
                    && h as u32 <= limen::capture::MAX_CAPTURE_EDGE,
                "a window capture of {w}x{h}"
            );
            if i64::from(w) * i64::from(h) <= 1 << 26 {
                let b = f.shm_buffer(w, h, 0).unwrap();
                f.req(frame, "attach_buffer", vec![O(b)]);
                f.req(frame, "capture", vec![]);
            }
            sync(&mut c, &mut f);
            c.settle();
            sync(&mut c, &mut f);
        }
    }
    // A client of wl_compositor version 4: offsets come with attach.
    let runtime = c.runtime_dir().to_path_buf();
    let mut old = Fuzzer::connect(&c.state.socket_path, 4, "v4", &runtime);
    let registry = old.get_registry();
    sync(&mut c, &mut old);
    let (name, _, _) = old
        .globals
        .iter()
        .find(|g| g.1 == "wl_compositor")
        .cloned()
        .unwrap();
    let comp = old
        .req(
            registry,
            "bind",
            vec![U(name), S(Some(b"wl_compositor".to_vec())), U(4), new()],
        )
        .unwrap();
    let wm = old.global("xdg_wm_base").unwrap();
    let s4 = old.req(comp, "create_surface", vec![new()]).unwrap();
    let x4 = old.req(wm, "get_xdg_surface", vec![new(), O(s4)]).unwrap();
    old.req(x4, "get_toplevel", vec![new()]);
    old.req(s4, "commit", vec![]);
    sync(&mut c, &mut old);
    let serial = old.info(x4).configure.unwrap();
    old.req(x4, "ack_configure", vec![U(serial)]);
    let b4 = old.shm_buffer(30, 30, 0).unwrap();
    for (x, y) in extremes {
        old.req(s4, "attach", vec![O(b4), I(x), I(y)]);
        old.req(s4, "commit", vec![]);
        sync(&mut c, &mut old);
        c.settle();
    }
    assert!(old.error.is_none(), "{:?}", old.error);
    assert_eq!(c.state.guard.caught, 0, "{:?}", c.state.guard.last);
    assert!(f.error.is_none(), "{:?}", f.error);
}

/// `wl_subsurface.place_above(itself)`: smithay removes the subsurface from
/// its parent's list and inserts it one past where it was, beyond the end
/// of the list: a panic (release builds too; the guard caught it). The
/// protocol's answer is `bad_surface`. Found by the fuzzer (seed 1612).
#[test]
fn subsurface_placed_above_itself() {
    for request in ["place_above", "place_below"] {
        let (mut c, mut f) = start("regress-place-above-itself");
        let (root, _, _) = mapped_toplevel(&mut c, &mut f, 50, 50);
        let sub = f.global("wl_subcompositor").unwrap();
        let child = f.surface().unwrap();
        let ss = f
            .req(sub, "get_subsurface", vec![new(), O(child), O(root)])
            .unwrap();
        f.req(ss, request, vec![O(child)]);
        sync(&mut c, &mut f);
        assert_eq!(c.state.guard.caught, 0, "{:?}", c.state.guard.last);
        let error = f.error.clone().expect("an error");
        assert_eq!(
            (error.interface.as_str(), error.name),
            ("wl_subsurface", Some("bad_surface"))
        );
    }
}

/// xdg-foreign: `set_parent_of` with the exported surface itself as the
/// child. smithay checked the relationship while holding the child's state
/// lock, and the check takes the parent's lock: the same one, so the
/// compositor deadlocked for good on one request (release builds too).
/// Found by the soak (both on software Vulkan and on the GPU).
#[test]
fn foreign_parent_of_itself() {
    let (mut c, mut f) = start("regress-foreign-itself");
    let (surface, _, _) = mapped_toplevel(&mut c, &mut f, 60, 60);
    let exporter = f.global("zxdg_exporter_v2").unwrap();
    let importer = f.global("zxdg_importer_v2").unwrap();
    f.req(exporter, "export_toplevel", vec![new(), O(surface)]);
    sync(&mut c, &mut f);
    let handle = f
        .strings
        .get("handle")
        .and_then(|h| h.last().cloned())
        .unwrap();
    let imported = f
        .req(importer, "import_toplevel", vec![new(), S(Some(handle))])
        .unwrap();
    f.req(imported, "set_parent_of", vec![O(surface)]);
    sync(&mut c, &mut f);
    let error = f.error.clone().expect("an error");
    assert_eq!(
        (error.interface.as_str(), error.name),
        ("zxdg_imported_v2", Some("invalid_surface"))
    );
    // A real parent works, and goes with its export.
    let (mut c, mut f) = start("regress-foreign-parent");
    let (parent, _, _) = mapped_toplevel(&mut c, &mut f, 60, 60);
    let (child, _, _) = mapped_toplevel(&mut c, &mut f, 40, 40);
    let exporter = f.global("zxdg_exporter_v2").unwrap();
    let importer = f.global("zxdg_importer_v2").unwrap();
    let exported = f
        .req(exporter, "export_toplevel", vec![new(), O(parent)])
        .unwrap();
    sync(&mut c, &mut f);
    let handle = f
        .strings
        .get("handle")
        .and_then(|h| h.last().cloned())
        .unwrap();
    let imported = f
        .req(importer, "import_toplevel", vec![new(), S(Some(handle))])
        .unwrap();
    f.req(imported, "set_parent_of", vec![O(child)]);
    sync(&mut c, &mut f);
    assert!(f.error.is_none(), "{:?}", f.error);
    let has_parent = |c: &Compositor| {
        c.state
            .scene
            .toplevels()
            .any(|n| n.toplevel().parent().is_some())
    };
    assert!(has_parent(&c));
    f.req(exported, "destroy", vec![]);
    sync(&mut c, &mut f);
    assert!(!has_parent(&c), "the parent stayed after its export went");
    assert!(f.seen.contains_key(&("zxdg_imported_v2", "destroyed")));
}

/// Gamma tables that lie about themselves (`zwlr_gamma_control_v1`; no
/// finding, the reads are bounded from the start): the compositor reads a
/// regular file of exactly the size it asked for, never maps it and never
/// reads where a read could block. Short, long, empty, huge, shrunk after
/// sending: `invalid_gamma`; a pipe (its writer open or closed): `failed`.
#[test]
fn gamma_tables_that_lie() {
    let size = u64::from(limen::backend::headless::SOFTWARE_GAMMA_SIZE);
    let right = size * 6;
    for case in [
        "short",
        "long",
        "empty",
        "huge",
        "shrunk",
        "pipe-open",
        "pipe-closed",
        "right",
    ] {
        let (mut c, mut f) = start("regress-gamma");
        c.state
            .headless_software_gamma(Some(limen::backend::headless::SOFTWARE_GAMMA_SIZE));
        let manager = f.global("zwlr_gamma_control_manager_v1").unwrap();
        let output = f.global("wl_output").unwrap();
        let control = f
            .req(manager, "get_gamma_control", vec![new(), O(output)])
            .unwrap();
        sync(&mut c, &mut f);
        assert_eq!(
            f.seen.get(&("zwlr_gamma_control_v1", "gamma_size")),
            Some(&1),
            "{case}"
        );
        let mut shrink = None;
        let fd = match case {
            "short" => f.memfd(right - 1),
            "long" => f.memfd(right + 2),
            "empty" => f.memfd(0),
            "huge" => f.memfd(1 << 32),
            "shrunk" => {
                let fd = f.memfd(right);
                shrink = Some(fd.try_clone().unwrap());
                fd
            }
            "pipe-open" | "pipe-closed" => {
                let (r, w) = rustix::pipe::pipe().unwrap();
                rustix::io::write(&w, &[1u8; 100]).unwrap();
                if case == "pipe-open" {
                    f.kept.push(w);
                }
                r
            }
            _ => f.memfd(right),
        };
        f.req(control, "set_gamma", vec![H(fd)]);
        if let Some(fd) = shrink {
            rustix::fs::ftruncate(&fd, right / 2).unwrap();
        }
        sync(&mut c, &mut f);
        let output = c.state.backend.outputs()[0].clone();
        match case {
            "pipe-open" | "pipe-closed" => {
                assert!(f.error.is_none(), "{case}: {:?}", f.error);
                assert_eq!(
                    f.seen.get(&("zwlr_gamma_control_v1", "failed")),
                    Some(&1),
                    "{case}"
                );
                assert!(c.state.backend.gamma_ramp(&output).is_none(), "{case}");
            }
            "right" => {
                assert!(f.error.is_none(), "{case}: {:?}", f.error);
                assert!(c.state.backend.gamma_ramp(&output).is_some(), "{case}");
            }
            _ => {
                assert_eq!(
                    f.error.as_ref().and_then(|e| e.name),
                    Some("invalid_gamma"),
                    "{case}"
                );
            }
        }
        drop(f);
        c.run_until("the ramp gone with the client", |c| {
            c.state.backend.gamma_ramp(&output).is_none()
        });
        c.settle();
    }
}

/// The lock client draws its lock surface and is cut off (a protocol
/// error) in the same dispatch, a window of its own still there: cleaning
/// up its connection destroys its lock object before its window and lock
/// surface, and the window destroyed in between asked for the keyboard's
/// focus while locked, which took the lock surface (drawn, live) of a lock
/// no longer held: the lock's keyboard invariant (a debug assertion, a
/// panic the guard caught). Found by the fuzzer on the GPU (seed 1000).
#[test]
fn a_lock_client_cut_off_with_a_window_hands_the_keyboard_to_no_one() {
    let (mut c, mut lock) = start("regress-lock-goes-with-window");
    let manager = lock.global("ext_session_lock_manager_v1").unwrap();
    let output = lock.global("wl_output").unwrap();
    let seat = lock.global("wl_seat").unwrap();
    let wm = lock.global("xdg_wm_base").unwrap();
    lock.req(seat, "get_keyboard", vec![new()]);
    mapped_toplevel(&mut c, &mut lock, 100, 100);
    let l = lock.req(manager, "lock", vec![new()]).unwrap();
    let surface = lock.surface().unwrap();
    let lock_surface = lock
        .req(l, "get_lock_surface", vec![new(), O(surface), O(output)])
        .unwrap();
    sync(&mut c, &mut lock);
    let serial = lock.info(lock_surface).configure.unwrap();
    let (w, h) = lock.info(lock_surface).size.unwrap();
    let caught = c.state.guard.caught;
    // In one go: the lock surface drawn, then a popup that is its own
    // parent (xdg_wm_base.invalid_popup_parent).
    lock.req(lock_surface, "ack_configure", vec![U(serial)]);
    let buffer = lock.shm_buffer(w, h, 1).unwrap();
    lock.req(surface, "attach", vec![O(buffer), I(0), I(0)]);
    lock.req(surface, "commit", vec![]);
    let s = lock.surface().unwrap();
    let x = lock.req(wm, "get_xdg_surface", vec![new(), O(s)]).unwrap();
    let p = positioner(&mut lock);
    lock.req(x, "get_popup", vec![new(), O(x), O(p)]);
    lock.roundtrip(&mut c, std::time::Duration::from_secs(30));
    c.run_until("the lock client to go", |c| {
        c.state.scene.toplevels().count() == 0
    });
    c.settle();
    assert_eq!(
        c.state.guard.caught, caught,
        "a panic while the lock client went ({:?})",
        c.state.guard.last
    );
    assert!(c.state.scene.lock.is_locked(), "the session unlocked");
    assert!(
        c.state.input.keyboard_focus.is_none(),
        "a surface has the keyboard with no lock holding the session"
    );
}
