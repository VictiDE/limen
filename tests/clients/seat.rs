//! The seat: clipboard and primary selection between two clients (and the
//! source dying), data control for clipboard managers, drag and drop with
//! an icon, pointer lock and confinement with relative motion, gestures,
//! touch, the input method, the virtual keyboard, shortcut inhibitors.

use std::{
    io::Read,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    time::{Duration, Instant},
};

use limen::{
    backend::TestInput,
    input::InputEvent,
    protocol::pointer_ext::{Gesture, Touch},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_data_device::{self, WlDataDevice},
        wl_data_device_manager::{DndAction, WlDataDeviceManager},
        wl_data_offer::{self, WlDataOffer},
        wl_data_source::{self, WlDataSource},
        wl_keyboard::WlKeyboard,
        wl_pointer::WlPointer,
        wl_seat::WlSeat,
        wl_touch::{self, WlTouch},
    },
};
use wayland_protocols::wp::{
    keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        zwp_keyboard_shortcuts_inhibitor_v1::ZwpKeyboardShortcutsInhibitorV1,
    },
    pointer_constraints::zv1::client::{
        zwp_confined_pointer_v1::{self, ZwpConfinedPointerV1},
        zwp_locked_pointer_v1::{self, ZwpLockedPointerV1},
        zwp_pointer_constraints_v1::{Lifetime, ZwpPointerConstraintsV1},
    },
    pointer_gestures::zv1::client::{
        zwp_pointer_gesture_hold_v1::{self, ZwpPointerGestureHoldV1},
        zwp_pointer_gesture_pinch_v1::{self, ZwpPointerGesturePinchV1},
        zwp_pointer_gesture_swipe_v1::{self, ZwpPointerGestureSwipeV1},
        zwp_pointer_gestures_v1::ZwpPointerGesturesV1,
    },
    primary_selection::zv1::client::{
        zwp_primary_selection_device_manager_v1::ZwpPrimarySelectionDeviceManagerV1,
        zwp_primary_selection_device_v1::{self, ZwpPrimarySelectionDeviceV1},
        zwp_primary_selection_offer_v1::{self, ZwpPrimarySelectionOfferV1},
        zwp_primary_selection_source_v1::{self, ZwpPrimarySelectionSourceV1},
    },
    relative_pointer::zv1::client::{
        zwp_relative_pointer_manager_v1::ZwpRelativePointerManagerV1,
        zwp_relative_pointer_v1::{self, ZwpRelativePointerV1},
    },
    text_input::zv3::client::{
        zwp_text_input_manager_v3::ZwpTextInputManagerV3,
        zwp_text_input_v3::{self, ZwpTextInputV3},
    },
};
use wayland_protocols_misc::{
    zwp_input_method_v2::client::{
        zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
        zwp_input_method_v2::{self, ZwpInputMethodV2},
    },
    zwp_virtual_keyboard_v1::client::{
        zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
        zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
    },
};
use wayland_protocols_wlr::data_control::v1::client::{
    zwlr_data_control_device_v1::{self, ZwlrDataControlDeviceV1},
    zwlr_data_control_manager_v1::ZwlrDataControlManagerV1,
    zwlr_data_control_offer_v1::{self, ZwlrDataControlOfferV1},
    zwlr_data_control_source_v1::ZwlrDataControlSourceV1,
};

use crate::{
    client::{ClientState, TestClient, pid},
    harness::{Compositor, TIMEOUT, assert_pixel},
    rgb,
};

const BTN_LEFT: u32 = 0x110;
const TEXT: &str = "text/plain;charset=utf-8";

/// A pipe for `receive`: the end to hand over and the end to read.
fn pipe() -> (OwnedFd, UnixStream) {
    let (read, write) = UnixStream::pair().expect("socketpair");
    read.set_nonblocking(true).unwrap();
    (OwnedFd::from(write), read)
}

/// Reads `read` to its end while both clients and the compositor run.
fn read_all(c: &mut Compositor, clients: &mut [&mut TestClient], mut read: UnixStream) -> String {
    let mut out = Vec::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let mut chunk = [0u8; 256];
        match read.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("reading the transfer: {e}"),
        }
        assert!(Instant::now() < deadline, "the transfer never ended");
        for client in clients.iter_mut() {
            client.pump(c).expect("a client broke");
        }
    }
    String::from_utf8(out).unwrap()
}

/// The clipboard goes from the focused client that copied to the client
/// focused next; a clipboard manager sees it through data control; when the
/// owner disconnects, the selection is gone.
#[test]
fn clipboard_between_two_clients_and_the_source_dying() {
    let mut c = Compositor::start_fallback("clipboard");
    let mut a = TestClient::connect(&mut c);
    let mut b = TestClient::connect(&mut c);
    let mut manager_client = TestClient::connect(&mut c);
    let (seat_a, _pa, _ka) = a.seat();
    let dm_a: WlDataDeviceManager = a.bind(3);
    let device_a = dm_a.get_data_device(&seat_a, &a.qh, ());
    a.window(&mut c, "copy", 0x202020);
    a.roundtrip(&mut c).unwrap();
    assert!(a.state.log.iter().any(|l| l.starts_with("keyboard-enter")));

    // A clipboard manager watches through data control.
    let seat_m: WlSeat = manager_client.bind(9);
    let control: ZwlrDataControlManagerV1 = manager_client.bind(2);
    let _control_device = control.get_data_device(&seat_m, &manager_client.qh, ());

    let source = dm_a.create_data_source(&a.qh, ());
    source.offer(TEXT.into());
    a.state
        .offered
        .insert(source.id(), b"hello, clipboard".to_vec());
    device_a.set_selection(Some(&source), a.state.input_serial);
    a.roundtrip(&mut c).unwrap();
    manager_client.roundtrip(&mut c).unwrap();
    assert!(
        manager_client
            .state
            .has(&format!("control-selection {TEXT}")),
        "{:?}",
        manager_client.state.log
    );

    // B's window takes focus; B is offered the selection.
    let (seat_b, _pb, _kb) = b.seat();
    let dm_b: WlDataDeviceManager = b.bind(3);
    let _device_b = dm_b.get_data_device(&seat_b, &b.qh, ());
    b.window(&mut c, "paste", 0x404040);
    b.roundtrip(&mut c).unwrap();
    let offer = b
        .state
        .values
        .get("selection")
        .cloned()
        .unwrap_or_else(|| panic!("no selection offer: {:?}", b.state.log));
    assert_eq!(offer, TEXT);
    let offer: WlDataOffer = b.state.current_offer.clone().expect("the offer object");
    let (write, read) = pipe();
    offer.receive(TEXT.into(), write.as_fd());
    b.conn.flush().unwrap();
    drop(write);
    assert_eq!(
        read_all(&mut c, &mut [&mut a, &mut b], read),
        "hello, clipboard"
    );

    // The source's client goes away: the selection with it.
    // SAFETY: shuts down the connection's socket, which stays open.
    unsafe {
        libc::shutdown(
            std::os::fd::AsRawFd::as_raw_fd(&a.conn.backend().poll_fd()),
            libc::SHUT_RDWR,
        );
    }
    drop(a);
    b.pump_until(&mut c, "the selection to be cleared", |s, _| {
        s.has("selection none")
    });
    manager_client.roundtrip(&mut c).unwrap();
    assert!(
        manager_client.state.has("control-selection none"),
        "{:?}",
        manager_client.state.log
    );
}

/// The primary selection works the same way, through its own protocol.
#[test]
fn primary_selection_between_two_clients() {
    let mut c = Compositor::start_fallback("primary");
    let mut a = TestClient::connect(&mut c);
    let mut b = TestClient::connect(&mut c);
    let (seat_a, _pa, _ka) = a.seat();
    let manager_a: ZwpPrimarySelectionDeviceManagerV1 = a.bind(1);
    let device_a = manager_a.get_device(&seat_a, &a.qh, ());
    a.window(&mut c, "select", 0x202020);
    a.roundtrip(&mut c).unwrap();
    let source = manager_a.create_source(&a.qh, ());
    source.offer(TEXT.into());
    a.state
        .offered
        .insert(source.id(), b"middle click".to_vec());
    device_a.set_selection(Some(&source), a.state.input_serial);
    a.roundtrip(&mut c).unwrap();

    let (seat_b, _pb, _kb) = b.seat();
    let manager_b: ZwpPrimarySelectionDeviceManagerV1 = b.bind(1);
    let _device_b = manager_b.get_device(&seat_b, &b.qh, ());
    b.window(&mut c, "paste", 0x404040);
    b.roundtrip(&mut c).unwrap();
    let offer = b
        .state
        .primary_offer
        .clone()
        .unwrap_or_else(|| panic!("no primary offer: {:?}", b.state.log));
    let (write, read) = pipe();
    offer.receive(TEXT.into(), write.as_fd());
    b.conn.flush().unwrap();
    drop(write);
    assert_eq!(
        read_all(&mut c, &mut [&mut a, &mut b], read),
        "middle click"
    );
}

/// Drag and drop from one client's window to another's: the target gets
/// enter, motion and drop with an offer it can read; the icon is drawn at
/// the pointer during the drag and goes away with the drop.
#[test]
fn drag_and_drop_with_an_icon() {
    let mut c = Compositor::start_fallback("dnd");
    let mut a = TestClient::connect(&mut c);
    let mut b = TestClient::connect(&mut c);
    let (seat_a, _pa, _ka) = a.seat();
    let dm_a: WlDataDeviceManager = a.bind(3);
    let device_a = dm_a.get_data_device(&seat_a, &a.qh, ());
    let (seat_b, _pb, _kb) = b.seat();
    let dm_b: WlDataDeviceManager = b.bind(3);
    let _device_b = dm_b.get_data_device(&seat_b, &b.qh, ());
    // Both toplevels first, so that both get their final column.
    let wa = a.toplevel(&mut c, "source");
    let wb = b.toplevel(&mut c, "target");
    a.roundtrip(&mut c).unwrap();
    for (client, window) in [(&mut a, &wa), (&mut b, &wb)] {
        client.ack(&window.xdg);
        let (w, h) = client.configured_size(&window.toplevel);
        let buffer = client.solid(w, h, 0x202020);
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.commit();
        client.roundtrip(&mut c).unwrap();
    }
    c.wait_for_windows(&["source", "target"]);
    let ga = c.window_geometry("source");
    let gb = c.window_geometry("target");

    // Press on the source window and start the drag with an icon whose
    // centre is at the pointer.
    c.state
        .pointer_to(f64::from(ga.loc.x + 100), f64::from(ga.loc.y + 100));
    c.state.button(BTN_LEFT, true);
    a.roundtrip(&mut c).unwrap();
    let source = dm_a.create_data_source(&a.qh, ());
    source.offer(TEXT.into());
    source.set_actions(DndAction::Copy | DndAction::Move);
    a.state
        .offered
        .insert(source.id(), b"dropped text".to_vec());
    let icon = a.surface();
    let icon_buffer = a.solid(32, 32, 0xff00ff);
    icon.attach(Some(&icon_buffer), 0, 0);
    icon.offset(-16, -16);
    icon.commit();
    device_a.start_drag(
        Some(&source),
        &wa.surface,
        Some(&icon),
        a.state.input_serial,
    );
    a.roundtrip(&mut c).unwrap();

    // Over the target: enter and motion with the offer.
    let (tx, ty) = (gb.loc.x + 200, gb.loc.y + 150);
    c.state.pointer_to(f64::from(tx - 20), f64::from(ty));
    c.state.pointer_to(f64::from(tx), f64::from(ty));
    b.roundtrip(&mut c).unwrap();
    assert!(
        b.state
            .has(&format!("dnd-enter {} 180 150", pid(&wb.surface))),
        "{:?}",
        b.state.log
    );
    assert!(b.state.has("dnd-motion 200 150"), "{:?}", b.state.log);
    let offer = b.state.current_offer.clone().expect("a drag offer");
    let serial: u32 = b.state.values["dnd-serial"].parse().unwrap();
    offer.accept(serial, Some(TEXT.into()));
    offer.set_actions(DndAction::Copy, DndAction::Copy);
    b.roundtrip(&mut c).unwrap();
    a.roundtrip(&mut c).unwrap();
    // smithay 0.7 sends no `target` event to the source on `accept`; the
    // negotiated action does arrive.
    assert!(a.state.has("source-action copy"), "{:?}", a.state.log);

    // The icon is at the pointer, centred.
    c.settle();
    let frame = c.frame();
    c.save(&frame, "dragging");
    assert_pixel(&frame, (tx - 15) as u32, (ty - 15) as u32, rgb(0xff00ff), 1);
    assert_pixel(&frame, (tx + 15) as u32, (ty + 15) as u32, rgb(0xff00ff), 1);
    assert_pixel(
        &frame,
        (tx + 17) as u32,
        (ty + 17) as u32,
        [0x20, 0x20, 0x20],
        1,
    );

    // Drop: the target reads the data and finishes.
    c.state.button(BTN_LEFT, false);
    b.roundtrip(&mut c).unwrap();
    assert!(b.state.has("dnd-drop"), "{:?}", b.state.log);
    let (write, read) = pipe();
    offer.receive(TEXT.into(), write.as_fd());
    b.conn.flush().unwrap();
    drop(write);
    assert_eq!(
        read_all(&mut c, &mut [&mut a, &mut b], read),
        "dropped text"
    );
    offer.finish();
    b.roundtrip(&mut c).unwrap();
    a.pump_until(&mut c, "the source to finish", |s, _| {
        s.has("source-finished")
    });
    assert!(a.state.has("source-dropped"), "{:?}", a.state.log);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "dropped");
    assert_pixel(
        &frame,
        (tx - 15) as u32,
        (ty - 15) as u32,
        [0x20, 0x20, 0x20],
        1,
    );
}

/// A surface that maps under a pointer held still does not take it from a
/// window whose pointer is locked (a game): the window keeps the pointer
/// and its lock; once the lock goes, the bar over it gets the pointer.
#[test]
fn a_locked_pointer_stays_with_its_window_when_a_surface_maps_over_it() {
    let mut c = Compositor::start_fallback("pointer-lock-still");
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    let constraints: ZwpPointerConstraintsV1 = client.bind(1);
    let window = client.window(&mut c, "game", 0x102030);
    let g = c.window_geometry("game");
    let (x, y) = (g.loc.x + 300, g.loc.y + 200);
    c.state.pointer_to(f64::from(x), f64::from(y));
    client.roundtrip(&mut c).unwrap();
    let lock = constraints.lock_pointer(
        &window.surface,
        &pointer,
        None,
        Lifetime::Persistent,
        &client.qh,
        (),
    );
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("locked"), "{:?}", client.state.log);
    client.state.log.clear();
    let bar = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,bottom,left,right",
        "--layer-layer",
        "overlay",
    ]);
    c.run_until("the bar", |c| {
        c.client(bar).has_line("layer-configure bar 1280 720")
    });
    c.settle();
    c.run_for(Duration::from_millis(100));
    client.roundtrip(&mut c).unwrap();
    assert!(
        !c.client(bar)
            .lines()
            .iter()
            .any(|l| l.starts_with("pointer-")),
        "{:?}",
        c.client(bar).lines()
    );
    assert!(
        !client
            .state
            .log
            .iter()
            .any(|l| l.starts_with("pointer-leave") || l == "unlocked"),
        "{:?}",
        client.state.log
    );
    // The lock goes: the bar over the pointer has it now.
    lock.destroy();
    client.roundtrip(&mut c).unwrap();
    let entered = format!("pointer-enter bar {x} {y}");
    c.run_until("the bar to get the pointer", |c| {
        c.client(bar).has_line(&entered)
    });
}

/// A locked pointer stays where it is and the client gets relative motion
/// only; a confined one cannot leave the region.
#[test]
fn pointer_lock_and_confinement_with_relative_motion() {
    let mut c = Compositor::start_fallback("pointer-lock");
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    let constraints: ZwpPointerConstraintsV1 = client.bind(1);
    let relative: ZwpRelativePointerManagerV1 = client.bind(1);
    let _relative_pointer = relative.get_relative_pointer(&pointer, &client.qh, ());
    let window = client.window(&mut c, "game", 0x102030);
    let g = c.window_geometry("game");
    let start = (f64::from(g.loc.x + 300), f64::from(g.loc.y + 200));
    c.state.pointer_to(start.0, start.1);
    client.roundtrip(&mut c).unwrap();

    let lock = constraints.lock_pointer(
        &window.surface,
        &pointer,
        None,
        Lifetime::Persistent,
        &client.qh,
        (),
    );
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("locked"), "{:?}", client.state.log);
    client.state.log.clear();
    c.state.inject(InputEvent::PointerRelative {
        dx: 25.0,
        dy: -10.0,
        dx_unaccel: 20.0,
        dy_unaccel: -8.0,
    });
    c.state.pointer_motion_now();
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        c.state.input.pointer,
        [start.0, start.1],
        "the locked pointer moved"
    );
    assert!(
        client.state.has("relative 25 -10 20 -8"),
        "{:?}",
        client.state.log
    );
    assert!(
        !client
            .state
            .log
            .iter()
            .any(|l| l.starts_with("pointer-motion")),
        "{:?}",
        client.state.log
    );
    lock.destroy();
    client.roundtrip(&mut c).unwrap();

    // Without the lock the pointer moves again.
    c.state.inject(InputEvent::PointerRelative {
        dx: 10.0,
        dy: 0.0,
        dx_unaccel: 10.0,
        dy_unaccel: 0.0,
    });
    client.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.input.pointer, [start.0 + 10.0, start.1]);

    // Confined to a 100x100 region at (250, 150): motion stops at its edge.
    let region = client.region(&[(250, 150, 100, 100)]);
    let _confine = constraints.confine_pointer(
        &window.surface,
        &pointer,
        Some(&region),
        Lifetime::Persistent,
        &client.qh,
        (),
    );
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("confined"), "{:?}", client.state.log);
    c.state.inject(InputEvent::PointerRelative {
        dx: 500.0,
        dy: 0.0,
        dx_unaccel: 500.0,
        dy_unaccel: 0.0,
    });
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        c.state.input.pointer,
        [start.0 + 10.0, start.1],
        "left the region"
    );
    c.state.inject(InputEvent::PointerRelative {
        dx: 30.0,
        dy: 20.0,
        dx_unaccel: 30.0,
        dy_unaccel: 20.0,
    });
    client.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.input.pointer, [start.0 + 40.0, start.1 + 20.0]);
}

/// Touchpad gestures reach the surface under the pointer.
#[test]
fn gestures_pass_through() {
    let mut c = Compositor::start_fallback("gestures");
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    let gestures: ZwpPointerGesturesV1 = client.bind(3);
    let _swipe = gestures.get_swipe_gesture(&pointer, &client.qh, ());
    let _pinch = gestures.get_pinch_gesture(&pointer, &client.qh, ());
    let _hold = gestures.get_hold_gesture(&pointer, &client.qh, ());
    client.window(&mut c, "touchpad", 0x102030);
    let g = c.window_geometry("touchpad");
    c.state
        .pointer_to(f64::from(g.loc.x + 100), f64::from(g.loc.y + 100));
    for gesture in [
        Gesture::SwipeBegin { fingers: 3 },
        Gesture::SwipeUpdate {
            dx: 12.0,
            dy: 0.0,
            dx_unaccel: 8.0,
            dy_unaccel: 0.0,
        },
        Gesture::SwipeEnd { cancelled: false },
        Gesture::PinchBegin { fingers: 2 },
        Gesture::PinchUpdate {
            dx: 0.0,
            dy: 0.0,
            dx_unaccel: 0.0,
            dy_unaccel: 0.0,
            scale: 1.5,
            rotation: 10.0,
        },
        Gesture::PinchEnd { cancelled: true },
        Gesture::HoldBegin { fingers: 1 },
        Gesture::HoldEnd { cancelled: false },
    ] {
        c.state.inject(InputEvent::Gesture(gesture));
    }
    client.roundtrip(&mut c).unwrap();
    let got: Vec<String> = client.state.with_prefix("gesture");
    assert_eq!(
        got,
        [
            "gesture swipe-begin 3",
            "gesture swipe-update 12 0",
            "gesture swipe-end 0",
            "gesture pinch-begin 2",
            "gesture pinch-update 1.5 10",
            "gesture pinch-end 1",
            "gesture hold-begin 1",
            "gesture hold-end 0",
        ]
    );
}

/// A touch point goes to the surface under it and stays with it.
#[test]
fn touch_goes_to_the_surface_under_it() {
    let mut c = Compositor::start_fallback("touch");
    let mut client = TestClient::connect(&mut c);
    let seat: WlSeat = client.bind(9);
    let _touch = seat.get_touch(&client.qh, ());
    let window = client.window(&mut c, "tablet", 0x102030);
    let g = c.window_geometry("tablet");
    let (x, y) = (f64::from(g.loc.x + 40), f64::from(g.loc.y + 30));
    c.state
        .inject(InputEvent::Touch(Touch::Down { slot: 0, x, y }));
    c.state.inject(InputEvent::Touch(Touch::Frame));
    c.state.inject(InputEvent::Touch(Touch::Motion {
        slot: 0,
        x: x + 5.0,
        y,
    }));
    c.state.inject(InputEvent::Touch(Touch::Frame));
    c.state.inject(InputEvent::Touch(Touch::Up { slot: 0 }));
    c.state.inject(InputEvent::Touch(Touch::Frame));
    client.roundtrip(&mut c).unwrap();
    let got = client.state.with_prefix("touch");
    assert_eq!(
        got,
        [
            format!("touch-down {} 0 40 30", pid(&window.surface)),
            "touch-frame".into(),
            "touch-motion 0 45 30".into(),
            "touch-frame".into(),
            "touch-up 0".into(),
            "touch-frame".into(),
        ]
    );
}

/// An input method (fcitx5's protocol) is activated when the focused client
/// enables its text input, and its committed string reaches that client.
#[test]
fn input_method_commits_text_to_the_focused_client() {
    let mut c = Compositor::start_fallback("ime");
    let mut ime = TestClient::connect(&mut c);
    let mut app = TestClient::connect(&mut c);
    let ime_seat: WlSeat = ime.bind(9);
    let im_manager: ZwpInputMethodManagerV2 = ime.bind(1);
    let input_method = im_manager.get_input_method(&ime_seat, &ime.qh, ());
    ime.roundtrip(&mut c).unwrap();

    let (seat, _pointer, _keyboard) = app.seat();
    let ti_manager: ZwpTextInputManagerV3 = app.bind(1);
    let text_input = ti_manager.get_text_input(&seat, &app.qh, ());
    let window = app.window(&mut c, "editor", 0xffffff);
    app.roundtrip(&mut c).unwrap();
    assert!(
        app.state
            .has(&format!("text-input-enter {}", pid(&window.surface))),
        "{:?}",
        app.state.log
    );
    text_input.enable();
    text_input.set_content_type(
        zwp_text_input_v3::ContentHint::None,
        zwp_text_input_v3::ContentPurpose::Normal,
    );
    text_input.set_cursor_rectangle(10, 10, 2, 16);
    text_input.commit();
    app.roundtrip(&mut c).unwrap();
    ime.roundtrip(&mut c).unwrap();
    assert!(ime.state.has("im-activate"), "{:?}", ime.state.log);
    let done: u32 = ime.state.values["im-done"].parse().unwrap();

    input_method.set_preedit_string("ni".into(), 0, 2);
    input_method.commit(done);
    ime.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert!(app.state.has("preedit ni"), "{:?}", app.state.log);
    input_method.commit_string("你好".into());
    input_method.commit(done);
    ime.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert!(app.state.has("commit-string 你好"), "{:?}", app.state.log);
    assert!(app.state.has("text-input-done"), "{:?}", app.state.log);

    // Disabling deactivates the input method.
    text_input.disable();
    text_input.commit();
    app.roundtrip(&mut c).unwrap();
    ime.roundtrip(&mut c).unwrap();
    assert!(ime.state.has("im-deactivate"), "{:?}", ime.state.log);
}

/// Keys of a virtual keyboard reach the focused client.
#[test]
fn virtual_keyboard_types_into_the_focused_client() {
    let mut c = Compositor::start_fallback("virtual-keyboard");
    let mut typist = TestClient::connect(&mut c);
    let mut app = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = app.seat();
    app.window(&mut c, "target", 0xffffff);
    app.roundtrip(&mut c).unwrap();

    // The virtual keyboard uses the seat's own keymap, which it reads from
    // its wl_keyboard.
    let (seat, _p, _k) = typist.seat();
    typist.roundtrip(&mut c).unwrap();
    let (fd, size) = typist.state.keymap.take().expect("a keymap");
    let manager: ZwpVirtualKeyboardManagerV1 = typist.bind(1);
    let keyboard = manager.create_virtual_keyboard(&seat, &typist.qh, ());
    keyboard.keymap(1, fd.as_fd(), size);
    keyboard.key(100, 30, 1);
    keyboard.key(110, 30, 0);
    typist.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert!(app.state.has("key 30 pressed"), "{:?}", app.state.log);
    assert!(app.state.has("key 30 released"), "{:?}", app.state.log);
}

/// A client inhibiting shortcuts gets the key of a window manager binding.
#[test]
fn shortcut_inhibitors_get_bound_keys() {
    use crate::support::wm::{Tag, WmKeyBinding};
    use limen_protocols::window_management::client::limen_seat_v1;
    let mut c = Compositor::start("inhibit");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("vm", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("vm") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            let object =
                wm.seats[0]
                    .object
                    .get_key_binding(0x61, limen_seat_v1::Modifiers::Mod4, qh, Tag);
            object.enable();
            wm.key_bindings.push(WmKeyBinding {
                object,
                pressed: 0,
                released: 0,
            });
        }
    }));
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "vm", 0x000000);
    client.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.has("inhibitor-active"),
        "{:?}",
        client.state.log
    );

    const KEY_LEFTMETA: u32 = 125;
    const KEY_A: u32 = 30;
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    client.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(50));
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("key 30 pressed"), "{:?}", client.state.log);
    assert_eq!(
        c.wm(wm).state.key_bindings[0].pressed,
        0,
        "the binding fired"
    );
}

/// A window manager that focuses the window named in `focus` and has key
/// bindings on Super+`a` and Super+`l`.
fn inhibit_session(
    name: &str,
    focus: std::sync::Arc<std::sync::Mutex<String>>,
) -> (Compositor, usize) {
    use crate::support::wm::{Tag, WmKeyBinding};
    use limen_protocols::window_management::client::{limen_key_binding_v1, limen_seat_v1};
    let mut c = Compositor::start(name);
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        for (i, app_id) in ["vm", "other"].iter().enumerate() {
            wm.place(app_id, qh, (i as i32 * 200, 0, 200, 300));
        }
        let wanted = focus.lock().unwrap().clone();
        if let Some(index) = wm.window_index(&wanted) {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
        if wm.key_bindings.is_empty() {
            for keysym in [0x61, 0x6c] {
                let object = wm.seats[0].object.get_key_binding(
                    keysym,
                    limen_seat_v1::Modifiers::Mod4,
                    qh,
                    Tag,
                );
                object.enable();
                // Super+L (the lock's) cannot be taken by an inhibitor.
                if keysym == 0x6c {
                    object.set_switches(limen_key_binding_v1::Switches::NotInhibitable);
                }
                wm.key_bindings.push(WmKeyBinding {
                    object,
                    pressed: 0,
                    released: 0,
                });
            }
        }
    }));
    (c, wm)
}

const KEY_LEFTMETA: u32 = 125;
const KEY_A: u32 = 30;
const KEY_L: u32 = 38;

fn super_tap(c: &mut Compositor, key: u32) {
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(key);
    c.state.key(KEY_LEFTMETA, false);
}

/// A binding an inhibitor cannot take (the lock's Super+L) triggers over a
/// window that inhibits shortcuts; the others still go to the window.
#[test]
fn bindings_an_inhibitor_cannot_take_still_trigger() {
    let focus = std::sync::Arc::new(std::sync::Mutex::new("vm".to_owned()));
    let (mut c, wm) = inhibit_session("inhibit-cannot-take", focus);
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "vm", 0x000000);
    client.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.has("inhibitor-active"),
        "{:?}",
        client.state.log
    );

    super_tap(&mut c, KEY_A);
    super_tap(&mut c, KEY_L);
    client.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(50));
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("key 30 pressed"), "{:?}", client.state.log);
    assert!(
        !client.state.has("key 38 pressed"),
        "{:?}",
        client.state.log
    );
    assert!(
        !client.state.has("key 38 released"),
        "{:?}",
        client.state.log
    );
    let bindings = &c.wm(wm).state.key_bindings;
    assert_eq!((bindings[0].pressed, bindings[1].pressed), (0, 1));
    assert_eq!(bindings[1].released, 1);
}

/// The way out: toggled, the inhibitor lets go (the window is told) and the
/// bindings trigger again, also after the focus went elsewhere and came
/// back; toggled again, it takes effect again.
#[test]
fn a_toggled_inhibitor_lets_go_until_it_is_toggled_again() {
    let focus = std::sync::Arc::new(std::sync::Mutex::new("vm".to_owned()));
    let (mut c, wm) = inhibit_session("inhibit-toggle", focus.clone());
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "vm", 0x000000);
    client.window(&mut c, "other", 0x000000);
    *focus.lock().unwrap() = "vm".to_owned();
    c.wm(wm).request_update();
    client.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.has("inhibitor-active"),
        "{:?}",
        client.state.log
    );
    assert!(c.state.shortcuts_inhibited());

    assert!(!c.state.toggle_shortcuts_inhibitor(), "let go");
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.has("inhibitor-inactive"),
        "{:?}",
        client.state.log
    );
    super_tap(&mut c, KEY_A);
    c.run_until("the binding", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 1
    });

    // Away and back: still let go.
    *focus.lock().unwrap() = "other".to_owned();
    c.wm(wm).request_update();
    let enters = |s: &ClientState| {
        s.log
            .iter()
            .filter(|l| l.starts_with("keyboard-enter"))
            .count()
    };
    let before = enters(&client.state);
    client.pump_until(&mut c, "the other window focused", |s, _| {
        enters(s) > before
    });
    assert!(
        !c.state.toggle_shortcuts_inhibitor(),
        "nothing to toggle on the other window"
    );
    *focus.lock().unwrap() = "vm".to_owned();
    c.wm(wm).request_update();
    let before = enters(&client.state);
    client.pump_until(&mut c, "the window focused again", |s, _| {
        enters(s) > before
    });
    assert!(!c.state.shortcuts_inhibited());
    super_tap(&mut c, KEY_A);
    c.run_until("the binding again", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 2
    });

    // Toggled again: the window takes the keys.
    let active = client
        .state
        .log
        .iter()
        .filter(|l| *l == "inhibitor-active")
        .count();
    assert!(c.state.toggle_shortcuts_inhibitor(), "in effect again");
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        client
            .state
            .log
            .iter()
            .filter(|l| *l == "inhibitor-active")
            .count(),
        active + 1
    );
    let lines = client.state.log.len();
    super_tap(&mut c, KEY_A);
    client.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(50));
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.log[lines..]
            .iter()
            .any(|l| l == "key 30 pressed"),
        "{:?}",
        &client.state.log[lines..]
    );
    assert_eq!(c.wm(wm).state.key_bindings[0].pressed, 2);
}

/// What the window manager of [`toggle_session`] is asked to do.
#[derive(Default)]
struct ToggleWm {
    /// The window to focus.
    focus: String,
    /// Toggles to send with the next update, before its focus request.
    toggles: u32,
    /// Super+L presses already answered with a toggle.
    answered: u32,
}

/// A session whose window manager has Super+A (inhibitable) and Super+L
/// (`not_inhibitable`, running `toggle_shortcuts_inhibitor` as its action),
/// focuses what [`ToggleWm::focus`] says and sends the toggles asked for
/// before its focus request in the same update (the toggle acts on the
/// surface focused once the update is applied).
fn toggle_session(
    name: &str,
    wanted: std::sync::Arc<std::sync::Mutex<ToggleWm>>,
) -> (Compositor, usize) {
    let mut c = Compositor::start(name);
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(toggle_policy(wanted));
    (c, wm)
}

fn toggle_policy(wanted: std::sync::Arc<std::sync::Mutex<ToggleWm>>) -> crate::support::wm::Policy {
    use crate::support::wm::{Tag, WmKeyBinding};
    use limen_protocols::window_management::client::{limen_key_binding_v1, limen_seat_v1};
    Box::new(move |wm, qh| {
        for (i, app_id) in ["vm", "other"].iter().enumerate() {
            wm.place(app_id, qh, (i as i32 * 200, 0, 200, 300));
        }
        if wm.key_bindings.is_empty() {
            for keysym in [0x61, 0x6c] {
                let object = wm.seats[0].object.get_key_binding(
                    keysym,
                    limen_seat_v1::Modifiers::Mod4,
                    qh,
                    Tag,
                );
                object.enable();
                if keysym == 0x6c {
                    object.set_switches(limen_key_binding_v1::Switches::NotInhibitable);
                }
                wm.key_bindings.push(WmKeyBinding {
                    object,
                    pressed: 0,
                    released: 0,
                });
            }
        }
        let mut w = wanted.lock().unwrap();
        let presses = wm.key_bindings[1].pressed;
        w.toggles += presses - w.answered;
        w.answered = presses;
        for _ in 0..std::mem::take(&mut w.toggles) {
            wm.seats[0].object.toggle_shortcuts_inhibitor();
        }
        if let Some(index) = wm.window_index(&w.focus) {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    })
}

fn count(client: &TestClient, line: &str) -> usize {
    client.state.log.iter().filter(|l| *l == line).count()
}

/// The window manager's toggle (revision 5): a binding with
/// `not_inhibitable` triggers past the inhibitor and runs it; the inhibitor
/// lets go (its client hears `inactive`) and every binding triggers again.
/// The release belongs to the surface: it lasts across focus leaving and
/// coming back, the client making a new inhibitor, and a new window
/// manager; that one's toggle, sent in an update before the same update's
/// focus request, acts on the surface that request focuses.
#[test]
fn the_window_managers_toggle_and_how_long_a_release_lasts() {
    let wanted = std::sync::Arc::new(std::sync::Mutex::new(ToggleWm {
        focus: "vm".into(),
        ..Default::default()
    }));
    let (mut c, wm) = toggle_session("inhibit-wm-toggle", wanted.clone());
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "vm", 0x000000);
    client.window(&mut c, "other", 0x000000);
    c.wm(wm).request_update();
    client.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(1);
    let inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert_eq!(count(&client, "inhibitor-active"), 1);

    // Super+A goes to the window; Super+L triggers and toggles.
    super_tap(&mut c, KEY_A);
    super_tap(&mut c, KEY_L);
    client.pump_until(&mut c, "let go", |s, _| {
        s.log.iter().any(|l| l == "inhibitor-inactive")
    });
    assert!(client.state.has("key 30 pressed"));
    assert!(!client.state.has("key 38 pressed"));
    assert!(!c.state.shortcuts_inhibited());
    super_tap(&mut c, KEY_A);
    c.run_until("Super+A again a binding", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 1
    });

    // Focus away and back: still let go.
    let enters = |s: &ClientState| {
        s.log
            .iter()
            .filter(|l| l.starts_with("keyboard-enter"))
            .count()
    };
    for app in ["other", "vm"] {
        wanted.lock().unwrap().focus = app.into();
        c.wm(wm).request_update();
        let before = enters(&client.state);
        client.pump_until(&mut c, "focus moved", |s, _| enters(s) > before);
    }
    assert!(!c.state.shortcuts_inhibited());
    // A new inhibitor of the surface starts let go.
    inhibitor.destroy();
    let inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(50));
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        count(&client, "inhibitor-active"),
        1,
        "{:?}",
        client.state.log
    );
    assert!(!c.state.shortcuts_inhibited());

    // A new window manager: still let go. Its toggle, with the focus moved
    // from `other` to `vm` in the same update, acts on `vm`.
    {
        let mut w = wanted.lock().unwrap();
        w.focus = "other".into();
        w.answered = 0;
    }
    c.disconnect_wm(wm);
    let second = c.connect_wm();
    c.wm(second).state.policy = Some(toggle_policy(wanted.clone()));
    c.settle();
    let before = enters(&client.state);
    client.pump_until(&mut c, "focus on other", |s, _| enters(s) > before);
    assert!(!c.state.shortcuts_inhibited());
    {
        let mut w = wanted.lock().unwrap();
        w.focus = "vm".into();
        w.toggles = 1;
    }
    c.wm(second).request_update();
    client.pump_until(&mut c, "in effect again", |s, _| {
        s.log.iter().filter(|l| *l == "inhibitor-active").count() == 2
    });
    assert!(c.state.shortcuts_inhibited());
    drop(inhibitor);
}

/// A popup of an inhibiting window holding the keyboard grab (a virtual
/// machine's menu): the inhibitor is active only while its own surface has
/// the keyboard (as the protocol says, and as sway does), so it is inactive
/// while the popup has it (the client hears `inactive`) and Super+A is the
/// window manager's; dismissed, the window has the keyboard and the
/// inhibitor is active again (not a toggle's release).
#[test]
fn a_popup_grab_of_an_inhibiting_window() {
    let wanted = std::sync::Arc::new(std::sync::Mutex::new(ToggleWm {
        focus: "vm".into(),
        ..Default::default()
    }));
    let (mut c, wm) = toggle_session("inhibit-popup", wanted);
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "vm", 0x000000);
    c.wm(wm).request_update();
    client.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert_eq!(count(&client, "inhibitor-active"), 1);
    let popup = crate::popup::grabbing_popup(&mut client, &mut c, "vm", &window.xdg, &seat);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        count(&client, "inhibitor-inactive"),
        1,
        "{:?}",
        client.state.log
    );
    assert!(!c.state.shortcuts_inhibited());
    super_tap(&mut c, KEY_A);
    c.run_until("Super+A the window manager's", |c| {
        c.wm(wm).state.key_bindings[0].pressed == 1
    });

    popup.popup.destroy();
    popup.xdg.destroy();
    popup.surface.destroy();
    client.pump_until(&mut c, "the inhibitor active again", |s, _| {
        s.log.iter().filter(|l| *l == "inhibitor-active").count() == 2
    });
    assert!(c.state.shortcuts_inhibited());
    let lines = client.state.log.len();
    super_tap(&mut c, KEY_A);
    client.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(50));
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.log[lines..]
            .iter()
            .any(|l| l == "key 30 pressed"),
        "{:?}",
        &client.state.log[lines..]
    );
    assert_eq!(c.wm(wm).state.key_bindings[0].pressed, 1);
}

/// Locks the session with a lock client of its own that draws its lock
/// surface; returns the client and the lock.
fn lock_session(
    c: &mut Compositor,
) -> (
    TestClient,
    wayland_protocols::ext::session_lock::v1::client::ext_session_lock_v1::ExtSessionLockV1,
) {
    use wayland_client::protocol::wl_output::WlOutput;
    use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_manager_v1::ExtSessionLockManagerV1;
    let mut lock = TestClient::connect(c);
    let (_seat, _pointer, _keyboard) = lock.seat();
    let output: WlOutput = lock.bind(4);
    let manager: ExtSessionLockManagerV1 = lock.bind(1);
    let session_lock = manager.lock(&lock.qh, ());
    let surface = lock.surface();
    let role = session_lock.get_lock_surface(&surface, &output, &lock.qh, ());
    lock.pump_until(c, "the lock surface's configure", |s, _| {
        s.values.contains_key("lock-configure")
    });
    let configure = lock.state.values["lock-configure"].clone();
    let mut parts = configure.split(' ').map(|v| v.parse::<i32>().unwrap());
    let (serial, w, h) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    role.ack_configure(serial as u32);
    let blue = lock.solid(w, h, 0x0000ff);
    surface.attach(Some(&blue), 0, 0);
    surface.commit();
    lock.pump_until(c, "locked", |s, _| s.has("session-locked"));
    (lock, session_lock)
}

/// The toggle is ignored while the session is locked: the inhibitor,
/// inactive while locked, is active again after the unlock (a toggle that
/// had acted would have left it released).
#[test]
fn the_toggle_is_ignored_while_locked() {
    let wanted = std::sync::Arc::new(std::sync::Mutex::new(ToggleWm {
        focus: "vm".into(),
        ..Default::default()
    }));
    let (mut c, wm) = toggle_session("inhibit-toggle-locked", wanted.clone());
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "vm", 0x000000);
    c.wm(wm).request_update();
    client.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = client.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert_eq!(count(&client, "inhibitor-active"), 1);

    let (mut lock, session_lock) = lock_session(&mut c);
    client.pump_until(&mut c, "inactive while locked", |s, _| {
        s.log.iter().any(|l| l == "inhibitor-inactive")
    });
    let updates = c.wm(wm).state.updates;
    wanted.lock().unwrap().toggles = 1;
    c.wm(wm).request_update();
    c.run_until("the toggle's update", |c| c.wm(wm).state.updates > updates);
    c.run_for(Duration::from_millis(50));
    assert_eq!(wanted.lock().unwrap().toggles, 0, "the toggle was sent");

    session_lock.unlock_and_destroy();
    lock.roundtrip(&mut c).unwrap();
    client.pump_until(&mut c, "active again after the unlock", |s, _| {
        s.log.iter().filter(|l| *l == "inhibitor-active").count() == 2
    });
    assert!(c.state.shortcuts_inhibited());
}

/// A sandboxed client's inhibitor is never active,
/// and the window manager's toggle changes nothing for it: no event, and
/// every binding triggers over its window before and after.
#[test]
fn the_toggle_leaves_a_sandboxed_clients_inhibitor_alone() {
    let wanted = std::sync::Arc::new(std::sync::Mutex::new(ToggleWm {
        focus: "vm".into(),
        ..Default::default()
    }));
    let (mut c, wm) = toggle_session("inhibit-toggle-sandboxed", wanted.clone());
    let mut ordinary = TestClient::connect(&mut c);
    let (mut app, _close) = crate::shell::sandboxed_client(&mut c, &mut ordinary);
    let (seat, _pointer, _keyboard) = app.seat();
    let window = app.window(&mut c, "vm", 0x000000);
    c.wm(wm).request_update();
    app.pump_until(&mut c, "keyboard focus", |s, _| {
        s.log.iter().any(|l| l.starts_with("keyboard-enter"))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = app.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &app.qh, ());
    app.roundtrip(&mut c).unwrap();
    assert!(!c.state.shortcuts_inhibited());
    for round in 1..=2u32 {
        let updates = c.wm(wm).state.updates;
        wanted.lock().unwrap().toggles = 1;
        c.wm(wm).request_update();
        c.run_until("the toggle's update", |c| c.wm(wm).state.updates > updates);
        app.roundtrip(&mut c).unwrap();
        assert!(!c.state.shortcuts_inhibited());
        super_tap(&mut c, KEY_A);
        c.run_until("Super+A the window manager's", |c| {
            c.wm(wm).state.key_bindings[0].pressed == round
        });
    }
    app.roundtrip(&mut c).unwrap();
    assert!(
        !app.state.log.iter().any(|l| l.starts_with("inhibitor-")),
        "{:?}",
        app.state.log
    );
}

// Client sides of the protocols.

impl Dispatch<WlDataDevice, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlDataDevice,
        event: wl_data_device::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
                state.current_offer = Some(id);
            }
            wl_data_device::Event::Selection { id } => match id {
                Some(offer) => {
                    let mimes = state.offers.get(&offer.id()).cloned().unwrap_or_default();
                    state.values.insert("selection".into(), mimes.join(","));
                    state.log.push(format!("selection {}", mimes.join(",")));
                }
                None => {
                    state.values.remove("selection");
                    state.log.push("selection none".into());
                }
            },
            wl_data_device::Event::Enter {
                serial,
                surface,
                x,
                y,
                ..
            } => {
                state.values.insert("dnd-serial".into(), serial.to_string());
                state.log.push(format!(
                    "dnd-enter {} {} {}",
                    pid(&surface),
                    x.round(),
                    y.round()
                ));
            }
            wl_data_device::Event::Motion { x, y, .. } => {
                state
                    .log
                    .push(format!("dnd-motion {} {}", x.round(), y.round()))
            }
            wl_data_device::Event::Drop => state.log.push("dnd-drop".into()),
            wl_data_device::Event::Leave => state.log.push("dnd-leave".into()),
            _ => {}
        }
    }

    event_created_child!(ClientState, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for ClientState {
    fn event(
        state: &mut Self,
        offer: &WlDataOffer,
        event: wl_data_offer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_data_offer::Event::Offer { mime_type } = event {
            state.offers.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

/// Writes the data this client offers for `source` into `fd`.
fn send_offered(state: &ClientState, source: &impl Proxy, fd: OwnedFd) {
    use std::io::Write;
    let data = state.offered.get(&source.id()).cloned().unwrap_or_default();
    let mut file = std::fs::File::from(fd);
    let _ = file.write_all(&data);
}

impl Dispatch<WlDataSource, ()> for ClientState {
    fn event(
        state: &mut Self,
        source: &WlDataSource,
        event: wl_data_source::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_data_source::Event::Send { fd, .. } => send_offered(state, source, fd),
            wl_data_source::Event::Target { mime_type } => state
                .log
                .push(format!("source-target {}", mime_type.unwrap_or_default())),
            wl_data_source::Event::Action { dnd_action } => {
                let name = match dnd_action {
                    WEnum::Value(a) if a == DndAction::Copy => "copy",
                    WEnum::Value(a) if a == DndAction::Move => "move",
                    _ => "none",
                };
                state.log.push(format!("source-action {name}"));
            }
            wl_data_source::Event::DndDropPerformed => state.log.push("source-dropped".into()),
            wl_data_source::Event::DndFinished => state.log.push("source-finished".into()),
            wl_data_source::Event::Cancelled => state.log.push("source-cancelled".into()),
            _ => {}
        }
    }
}

impl Dispatch<ZwpPrimarySelectionDeviceV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpPrimarySelectionDeviceV1,
        event: zwp_primary_selection_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_primary_selection_device_v1::Event::Selection { id } => {
                state.primary_offer = id;
                state
                    .log
                    .push(format!("primary {}", state.primary_offer.is_some()));
            }
            zwp_primary_selection_device_v1::Event::DataOffer { .. } => {}
            _ => {}
        }
    }

    event_created_child!(ClientState, ZwpPrimarySelectionDeviceV1, [
        zwp_primary_selection_device_v1::EVT_DATA_OFFER_OPCODE => (ZwpPrimarySelectionOfferV1, ()),
    ]);
}

impl Dispatch<ZwpPrimarySelectionOfferV1, ()> for ClientState {
    fn event(
        _: &mut Self,
        _: &ZwpPrimarySelectionOfferV1,
        _: zwp_primary_selection_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpPrimarySelectionSourceV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        source: &ZwpPrimarySelectionSourceV1,
        event: zwp_primary_selection_source_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_primary_selection_source_v1::Event::Send { fd, .. } = event {
            send_offered(state, source, fd);
        }
    }
}

impl Dispatch<ZwlrDataControlDeviceV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwlrDataControlDeviceV1,
        event: zwlr_data_control_device_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_data_control_device_v1::Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            zwlr_data_control_device_v1::Event::Selection { id } => match id {
                Some(offer) => {
                    let mimes = state.offers.get(&offer.id()).cloned().unwrap_or_default();
                    state
                        .log
                        .push(format!("control-selection {}", mimes.join(",")));
                }
                None => state.log.push("control-selection none".into()),
            },
            _ => {}
        }
    }

    event_created_child!(ClientState, ZwlrDataControlDeviceV1, [
        zwlr_data_control_device_v1::EVT_DATA_OFFER_OPCODE => (ZwlrDataControlOfferV1, ()),
    ]);
}

impl Dispatch<ZwlrDataControlOfferV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        offer: &ZwlrDataControlOfferV1,
        event: zwlr_data_control_offer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_data_control_offer_v1::Event::Offer { mime_type } = event {
            state.offers.entry(offer.id()).or_default().push(mime_type);
        }
    }
}

impl Dispatch<ZwpLockedPointerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpLockedPointerV1,
        event: zwp_locked_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_locked_pointer_v1::Event::Locked => state.log.push("locked".into()),
            zwp_locked_pointer_v1::Event::Unlocked => state.log.push("unlocked".into()),
            _ => {}
        }
    }
}

impl Dispatch<ZwpConfinedPointerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpConfinedPointerV1,
        event: zwp_confined_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_confined_pointer_v1::Event::Confined => state.log.push("confined".into()),
            zwp_confined_pointer_v1::Event::Unconfined => state.log.push("unconfined".into()),
            _ => {}
        }
    }
}

impl Dispatch<ZwpRelativePointerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpRelativePointerV1,
        event: zwp_relative_pointer_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_relative_pointer_v1::Event::RelativeMotion {
            dx,
            dy,
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            state
                .log
                .push(format!("relative {dx} {dy} {dx_unaccel} {dy_unaccel}"));
        }
    }
}

impl Dispatch<ZwpPointerGestureSwipeV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGestureSwipeV1,
        event: zwp_pointer_gesture_swipe_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(match event {
            zwp_pointer_gesture_swipe_v1::Event::Begin { fingers, .. } => {
                format!("gesture swipe-begin {fingers}")
            }
            zwp_pointer_gesture_swipe_v1::Event::Update { dx, dy, .. } => {
                format!("gesture swipe-update {dx} {dy}")
            }
            zwp_pointer_gesture_swipe_v1::Event::End { cancelled, .. } => {
                format!("gesture swipe-end {cancelled}")
            }
            _ => return,
        });
    }
}

impl Dispatch<ZwpPointerGesturePinchV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGesturePinchV1,
        event: zwp_pointer_gesture_pinch_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(match event {
            zwp_pointer_gesture_pinch_v1::Event::Begin { fingers, .. } => {
                format!("gesture pinch-begin {fingers}")
            }
            zwp_pointer_gesture_pinch_v1::Event::Update {
                scale, rotation, ..
            } => format!("gesture pinch-update {scale} {rotation}"),
            zwp_pointer_gesture_pinch_v1::Event::End { cancelled, .. } => {
                format!("gesture pinch-end {cancelled}")
            }
            _ => return,
        });
    }
}

impl Dispatch<ZwpPointerGestureHoldV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpPointerGestureHoldV1,
        event: zwp_pointer_gesture_hold_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(match event {
            zwp_pointer_gesture_hold_v1::Event::Begin { fingers, .. } => {
                format!("gesture hold-begin {fingers}")
            }
            zwp_pointer_gesture_hold_v1::Event::End { cancelled, .. } => {
                format!("gesture hold-end {cancelled}")
            }
            _ => return,
        });
    }
}

impl Dispatch<WlTouch, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &WlTouch,
        event: wl_touch::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(match event {
            wl_touch::Event::Down {
                surface, id, x, y, ..
            } => format!(
                "touch-down {} {id} {} {}",
                pid(&surface),
                x.round(),
                y.round()
            ),
            wl_touch::Event::Motion { id, x, y, .. } => {
                format!("touch-motion {id} {} {}", x.round(), y.round())
            }
            wl_touch::Event::Up { id, .. } => format!("touch-up {id}"),
            wl_touch::Event::Frame => "touch-frame".into(),
            wl_touch::Event::Cancel => "touch-cancel".into(),
            _ => return,
        });
    }
}

impl Dispatch<ZwpTextInputV3, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpTextInputV3,
        event: zwp_text_input_v3::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.log.push(match event {
            zwp_text_input_v3::Event::Enter { surface } => {
                format!("text-input-enter {}", pid(&surface))
            }
            zwp_text_input_v3::Event::Leave { .. } => "text-input-leave".into(),
            zwp_text_input_v3::Event::PreeditString { text, .. } => {
                format!("preedit {}", text.unwrap_or_default())
            }
            zwp_text_input_v3::Event::CommitString { text } => {
                format!("commit-string {}", text.unwrap_or_default())
            }
            zwp_text_input_v3::Event::Done { .. } => "text-input-done".into(),
            _ => return,
        });
    }
}

impl Dispatch<ZwpInputMethodV2, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodV2,
        event: zwp_input_method_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwp_input_method_v2::Event::Activate => state.log.push("im-activate".into()),
            zwp_input_method_v2::Event::Deactivate => state.log.push("im-deactivate".into()),
            zwp_input_method_v2::Event::Done => {
                let n: u32 = state
                    .values
                    .get("im-done")
                    .map(|v| v.parse().unwrap())
                    .unwrap_or(0);
                state.values.insert("im-done".into(), (n + 1).to_string());
            }
            zwp_input_method_v2::Event::Unavailable => state.log.push("im-unavailable".into()),
            _ => {}
        }
    }
}

impl Dispatch<ZwpKeyboardShortcutsInhibitorV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpKeyboardShortcutsInhibitorV1,
        event: wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibitor_v1::Event;
        match event {
            Event::Active => state.log.push("inhibitor-active".into()),
            Event::Inactive => state.log.push("inhibitor-inactive".into()),
            _ => {}
        }
    }
}

delegate_noop!(ClientState: ignore WlDataDeviceManager);
delegate_noop!(ClientState: ignore ZwpPrimarySelectionDeviceManagerV1);
delegate_noop!(ClientState: ignore ZwlrDataControlManagerV1);
delegate_noop!(ClientState: ignore ZwlrDataControlSourceV1);
delegate_noop!(ClientState: ignore ZwpPointerConstraintsV1);
delegate_noop!(ClientState: ignore ZwpRelativePointerManagerV1);
delegate_noop!(ClientState: ignore ZwpPointerGesturesV1);
delegate_noop!(ClientState: ignore ZwpTextInputManagerV3);
delegate_noop!(ClientState: ignore ZwpInputMethodManagerV2);
delegate_noop!(ClientState: ignore ZwpVirtualKeyboardManagerV1);
delegate_noop!(ClientState: ignore ZwpVirtualKeyboardV1);
delegate_noop!(ClientState: ignore ZwpKeyboardShortcutsInhibitManagerV1);

// Keep the imports of objects only created through others in use.
#[allow(unused)]
fn _types(_: WlPointer, _: WlKeyboard) {}
