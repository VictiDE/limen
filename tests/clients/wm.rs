//! Input between clients and the window manager's surfaces: a pointer
//! operation takes the pointer from the surface that had the press, popups
//! of the window manager's surfaces grab the keyboard and are dismissed by
//! a click elsewhere (the bare desktop too), and input regions of
//! decorations and shell surfaces let clicks through to what is below.

use std::{cell::RefCell, rc::Rc, time::Duration};

use limen::backend::TestInput;
use limen_protocols::window_management::client::limen_decoration_v1;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    protocol::{
        wl_keyboard::{self, WlKeyboard},
        wl_pointer::{self, WlPointer},
        wl_region::WlRegion,
        wl_seat::{self, WlSeat},
    },
};

use crate::{
    client::{TestClient, pid},
    harness::Compositor,
    support::wm::{Property, Tag, WmState},
};

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const KEY_ESC: u32 = 1;

/// User data of the window manager's own seat objects in these tests.
#[derive(Debug, Clone, Copy)]
pub struct WmInput;

/// The window manager's wl_seat with pointer and keyboard; their events go
/// to its log as `wm-pointer ...` and `wm-key ...` lines.
fn wm_seat(c: &mut Compositor, wm: usize) -> (WlSeat, WlPointer, WlKeyboard) {
    let qh = c.wm(wm).qh();
    let state = &c.wm(wm).state;
    let (name, version) = state
        .globals
        .iter()
        .find(|(_, i, _)| i == "wl_seat")
        .map(|(n, _, v)| (*n, *v))
        .expect("limen has a wl_seat");
    let seat: WlSeat = state.registry.bind(name, version.min(9), &qh, WmInput);
    let pointer = seat.get_pointer(&qh, WmInput);
    let keyboard = seat.get_keyboard(&qh, WmInput);
    let _ = c.wm(wm).queue.flush();
    (seat, pointer, keyboard)
}

/// The surface of the window manager's last keyboard enter (the popup).
fn popup_surface_id(state: &WmState) -> String {
    state
        .log
        .iter()
        .rev()
        .find_map(|l| l.strip_prefix("wm-key enter ").map(str::to_string))
        .expect("nothing of the window manager had the keyboard")
}

/// The serial of the window manager's last `wm-pointer button ... pressed`.
fn last_press_serial(state: &WmState) -> u32 {
    state
        .log
        .iter()
        .rev()
        .find_map(|l| {
            let rest = l.strip_prefix("wm-pointer button ")?;
            let mut parts = rest.split(' ');
            let serial = parts.next()?.parse().ok()?;
            (parts.nth(1) == Some("pressed")).then_some(serial)
        })
        .expect("the window manager saw no press")
}

fn lines_after(log: &[String], from: usize, prefix: &str) -> Vec<String> {
    log[from..]
        .iter()
        .filter(|l| l.starts_with(prefix))
        .cloned()
        .collect()
}

/// A client asks to be moved from a press on its surface (its title bar);
/// the window manager starts a pointer operation. The surface gets
/// `wl_pointer.leave` at once, and neither the motion nor the release of the
/// drag reach it; once the operation ends, the pointer is the surface's
/// under it again and clicks go where they are, not to the surface that had
/// the press. The window manager learns where the drag started, both with
/// `move_requested` and with `pointer_op_started`, and measures motion from
/// there.
#[test]
fn a_pointer_operation_takes_the_pointer_from_the_pressed_surface() {
    let mut c = Compositor::start("wm-pointer-op");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("drag", qh, (100, 100, 400, 300));
        wm.place("other", qh, (600, 100, 300, 300));
        let seat = wm.seats[0].object.clone();
        let requested = wm
            .log
            .iter()
            .filter(|l| l.contains("MoveRequested"))
            .count();
        let started = wm
            .log
            .iter()
            .filter(|l| l.starts_with("started-op"))
            .count();
        if requested > started {
            seat.start_pointer_op();
            wm.log.push("started-op".into());
        }
        let released = wm
            .log
            .iter()
            .filter(|l| l.contains("PointerOpRelease"))
            .count();
        let ended = wm.log.iter().filter(|l| l.starts_with("ended-op")).count();
        if released > ended {
            seat.end_pointer_op();
            wm.log.push("ended-op".into());
        }
    }));
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let drag = client.window(&mut c, "drag", 0x3060c0);
    let other = client.window(&mut c, "other", 0x30c060);

    c.state.pointer_to(200.0, 150.0);
    client.pump_until(&mut c, "the pointer over drag", |s, _| {
        s.has(&format!("pointer-enter {} 100 50", pid(&drag.surface)))
    });
    c.state.button(BTN_LEFT, true);
    client.pump_until(&mut c, "the press", |s, _| s.has("button 272 pressed"));
    // The pointer moves a little before the client asks; the drag still
    // starts at the press.
    c.state.pointer_to(205.0, 152.0);
    client.roundtrip(&mut c).unwrap();
    let serial = client.state.input_serial;
    let mark = client.state.log.len();
    drag.toplevel._move(&seat, serial);
    client.roundtrip(&mut c).unwrap();
    c.run_until("the pointer operation", |c| {
        c.wm(wm)
            .state
            .log
            .iter()
            .any(|l| l.contains("PointerOpStarted"))
    });
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("pointer-leave {}", pid(&drag.surface))),
        "the pressed surface kept the pointer: {:?}",
        &client.state.log[mark..]
    );
    let log = c.wm(wm).state.log.clone();
    assert!(
        log.iter()
            .any(|l| l.contains("MoveRequested") && l.contains("x: 200.0, y: 150.0")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l.contains("PointerOpStarted { x: 200.0, y: 150.0 }")),
        "{log:?}"
    );

    // The drag: motion from the press, no client hears it.
    let mark = client.state.log.len();
    c.state.pointer_to(700.0, 200.0);
    c.run_until("the motion", |c| {
        c.wm(wm).state.pointer_op_motion == Some((500.0, 50.0))
    });
    c.state.button(BTN_LEFT, false);
    c.run_until("the operation to end", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "ended-op")
    });
    c.run_for(Duration::from_millis(50));
    client.roundtrip(&mut c).unwrap();
    // After it, the window under the pointer has it, at its own
    // coordinates; before that, nothing of the drag reached a client.
    let entered = format!("pointer-enter {} 100 100", pid(&other.surface));
    let during = &client.state.log[mark..];
    let Some(end) = during.iter().position(|l| *l == entered) else {
        panic!("the pointer did not go to the window under it: {during:?}");
    };
    assert!(
        !during[..end]
            .iter()
            .any(|l| l.starts_with("pointer-motion") || l.starts_with("button")),
        "the drag reached a client: {during:?}"
    );

    // A click now goes to that window, press and release.
    let mark = client.state.log.len();
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    c.state.pointer_to(710.0, 210.0);
    client.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(20));
    client.roundtrip(&mut c).unwrap();
    let after = &client.state.log[mark..];
    assert!(
        after.iter().any(|l| l == "button 272 pressed")
            && after.iter().any(|l| l == "button 272 released")
            && after.iter().any(|l| l == "pointer-motion 110 110"),
        "the click after the drag went astray: {after:?}"
    );
    assert!(
        !after
            .iter()
            .any(|l| *l == format!("pointer-enter {} 600 100", pid(&drag.surface))),
        "{after:?}"
    );
}

/// A popup of a decoration with `xdg_popup.grab` (the window menu, opened
/// by a right click on the frame) gets the keyboard; Escape reaches it, and
/// a click on the bare desktop dismisses it with `popup_done`, and the
/// keyboard goes back to what the window manager focused, not to the
/// decoration.
#[test]
fn window_manager_popups_grab_and_are_dismissed() {
    let mut c = Compositor::start("wm-popup-grab");
    let wm = c.connect_wm();
    let keep: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::new(RefCell::new(Vec::new()));
    let decoration = Rc::new(RefCell::new(None));
    let (policy_keep, policy_decoration) = (keep.clone(), decoration.clone());
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("framed", qh, (100, 100, 300, 200));
        let Some(index) = wm.window_index("framed") else {
            return;
        };
        if policy_decoration.borrow().is_some() || wm.windows[index].dimensions.is_none() {
            return;
        }
        // A frame 20 px round the window.
        let (surface, buffer) = wm.solid_surface(qh, (340, 240), [40, 40, 200]);
        let object = wm.windows[index].object.get_decoration(
            &surface,
            limen_decoration_v1::Placement::Below,
            qh,
            Tag,
        );
        object.set_offset(-20, -20);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 340, 240);
        surface.commit();
        *policy_decoration.borrow_mut() = Some(object);
        policy_keep.borrow_mut().push(Box::new(surface));
    }));
    let (seat, _pointer, _keyboard) = wm_seat(&mut c, wm);
    let mut client = TestClient::connect(&mut c);
    let (_cseat, _cpointer, _ckeyboard) = client.seat();
    client.window(&mut c, "framed", 0xc03030);
    c.run_until("the decoration", |_| decoration.borrow().is_some());
    c.settle();

    // A right click on the frame's top edge (outside the window).
    c.state.pointer_to(200.0, 90.0);
    c.state.button(BTN_RIGHT, true);
    c.state.button(BTN_RIGHT, false);
    c.run_until("the window manager to see the press", |c| {
        c.wm(wm)
            .state
            .log
            .iter()
            .any(|l| l.starts_with("wm-pointer button") && l.ends_with("pressed"))
    });
    let serial = last_press_serial(&c.wm(wm).state);
    let qh = c.wm(wm).qh();
    let deco = decoration.borrow().clone().unwrap();
    let popup = c
        .wm(wm)
        .state
        .popup(&qh, (120, 80), (100, 10), [250, 250, 250], |p| {
            deco.get_popup(p);
            p.grab(&seat, serial);
        });
    let _ = c.wm(wm).queue.flush();
    c.run_until("the popup drawn", |c| {
        c.wm(wm).state.popups_pending.is_empty()
    });
    c.settle();
    c.run_until("the popup to get the keyboard", |c| {
        c.wm(wm)
            .state
            .log
            .iter()
            .any(|l| l.starts_with("wm-key enter"))
    });
    c.state.tap(KEY_ESC);
    c.run_until("Escape on the popup", |c| {
        c.wm(wm).state.log.iter().any(|l| l == "wm-key 1 pressed")
    });
    assert!(
        !c.wm(wm).state.log.iter().any(|l| l.contains("PopupDone")),
        "dismissed too early"
    );

    // A click on the bare desktop dismisses it (`popup_done`, which ends
    // the grab: the popup loses the keyboard), and the keyboard goes back
    // to where the window manager had it (nowhere here), not to the
    // decoration.
    let popup_surface = popup_surface_id(&c.wm(wm).state);
    let mark = c.wm(wm).state.log.len();
    c.state.pointer_to(900.0, 600.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    c.run_until("the popup dismissed", |c| {
        c.wm(wm).state.log[mark..]
            .iter()
            .any(|l| *l == format!("wm-key leave {popup_surface}"))
    });
    c.run_for(Duration::from_millis(50));
    let keyboard = c.state.seat.get_keyboard().unwrap();
    assert!(!keyboard.is_grabbed());
    assert_eq!(
        keyboard.current_focus(),
        None,
        "the keyboard stayed with the window manager: {:?}",
        lines_after(&c.wm(wm).state.log, mark, "wm-key")
    );
    keep.borrow_mut().push(Box::new(popup));
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

/// A decoration whose input region is only its frame (not the 8 px of
/// reach the window manager leaves around it for resizing) lets a click in
/// the reach through to the window below; a shell surface with an empty
/// input region takes no clicks at all.
#[test]
fn input_regions_of_window_manager_surfaces_let_clicks_through() {
    let mut c = Compositor::start("wm-input-regions");
    let wm = c.connect_wm();
    let made = Rc::new(RefCell::new(false));
    let keep: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::new(RefCell::new(Vec::new()));
    let (policy_made, policy_keep) = (made.clone(), keep.clone());
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("below", qh, (100, 100, 300, 300));
        // The frame's reach (x 396 .. 404) overlaps "below" (100 .. 400).
        wm.place("framed", qh, (414, 100, 300, 200));
        let Some(index) = wm.window_index("framed") else {
            return;
        };
        if *policy_made.borrow() || wm.windows[index].dimensions.is_none() {
            return;
        }
        *policy_made.borrow_mut() = true;
        // The frame: 10 px round the window, plus a reach of 8 px beyond
        // it that only its input region leaves out.
        let (surface, buffer) = wm.solid_surface(qh, (336, 236), [40, 40, 200]);
        let compositor = wm.compositor.clone().unwrap();
        let region: WlRegion = compositor.create_region(qh, WmInput);
        region.add(8, 8, 320, 220);
        surface.set_input_region(Some(&region));
        let object = wm.windows[index].object.get_decoration(
            &surface,
            limen_decoration_v1::Placement::Below,
            qh,
            Tag,
        );
        object.set_offset(-18, -18);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 336, 236);
        surface.commit();
        // A shell surface over "below" that takes no input.
        let (shell_surface, shell_buffer) = wm.solid_surface(qh, (100, 100), [200, 200, 40]);
        let empty: WlRegion = compositor.create_region(qh, WmInput);
        shell_surface.set_input_region(Some(&empty));
        let shell = wm.manager().get_shell_surface(&shell_surface, qh, Tag);
        let node = shell.get_node(qh, Tag);
        node.set_position(150, 150);
        node.set_motion_instant(Property::all());
        shell_surface.attach(Some(&shell_buffer), 0, 0);
        shell_surface.damage_buffer(0, 0, 100, 100);
        shell_surface.commit();
        let mut keep = policy_keep.borrow_mut();
        keep.push(Box::new((surface, object, region)));
        keep.push(Box::new((shell_surface, shell, node, empty)));
    }));
    let (_seat, _pointer, _keyboard) = wm_seat(&mut c, wm);
    let mut client = TestClient::connect(&mut c);
    let (_cseat, _cpointer, _ckeyboard) = client.seat();
    let below = client.window(&mut c, "below", 0x30c060);
    client.window(&mut c, "framed", 0xc03030);
    c.run_until("the frame", |_| *made.borrow());
    c.settle();

    // x 398 is in the reach of the frame (414 - 18 = 396 .. 404 is reach,
    // 404 .. is frame), and inside "below" (100 .. 400).
    let mark = client.state.log.len();
    c.state.pointer_to(398.0, 200.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    let after = &client.state.log[mark..];
    assert!(
        after
            .iter()
            .any(|l| *l == format!("pointer-enter {} 298 100", pid(&below.surface)))
            && after.iter().any(|l| l == "button 272 pressed"),
        "the reach took the click: {after:?}; window manager: {:?}",
        lines_after(&c.wm(wm).state.log, 0, "wm-pointer")
    );
    // In the frame proper, the window manager gets it.
    c.state.pointer_to(406.0, 200.0);
    c.run_until("the frame to get the pointer", |c| {
        c.wm(wm)
            .state
            .log
            .iter()
            .any(|l| l.starts_with("wm-pointer enter"))
    });

    // Over the shell surface without input, "below" gets the pointer.
    let mark = client.state.log.len();
    c.state.pointer_to(200.0, 200.0);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.log[mark..]
            .iter()
            .any(|l| *l == format!("pointer-enter {} 100 100", pid(&below.surface))),
        "{:?}",
        &client.state.log[mark..]
    );
}

impl Dispatch<WlSeat, WmInput> for WmState {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        _: &WmInput,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlRegion, WmInput> for WmState {
    fn event(
        _: &mut Self,
        _: &WlRegion,
        _: <WlRegion as Proxy>::Event,
        _: &WmInput,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlPointer, WmInput> for WmState {
    fn event(
        state: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &WmInput,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => state.log.push(format!(
                "wm-pointer enter {} {} {}",
                pid(&surface),
                surface_x.round(),
                surface_y.round()
            )),
            wl_pointer::Event::Leave { surface, .. } => state
                .log
                .push(format!("wm-pointer leave {}", pid(&surface))),
            wl_pointer::Event::Button {
                serial,
                button,
                state: s,
                ..
            } => {
                let pressed = s == WEnum::Value(wl_pointer::ButtonState::Pressed);
                state.log.push(format!(
                    "wm-pointer button {serial} {button} {}",
                    if pressed { "pressed" } else { "released" }
                ));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, WmInput> for WmState {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &WmInput,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                state.log.push(format!("wm-key enter {}", pid(&surface)))
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                state.log.push(format!("wm-key leave {}", pid(&surface)))
            }
            wl_keyboard::Event::Key { key, state: s, .. } => {
                let pressed = s == WEnum::Value(wl_keyboard::KeyState::Pressed);
                state.log.push(format!(
                    "wm-key {key} {}",
                    if pressed { "pressed" } else { "released" }
                ));
            }
            _ => {}
        }
    }
}

/// A touchpad gesture the window manager has bound reaches no client (not
/// even through `zwp_pointer_gestures_v1`), while one it has not bound still
/// does.
#[test]
fn a_bound_gesture_reaches_no_client() {
    use limen::{input::InputEvent, protocol::pointer_ext::Gesture};
    use limen_protocols::window_management::client::limen_seat_v1;
    use wayland_protocols::wp::pointer_gestures::zv1::client::zwp_pointer_gestures_v1::ZwpPointerGesturesV1;

    let mut c = Compositor::start("wm-gesture-clients");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("touchpad", qh, (100, 100, 400, 300));
        if wm.gesture_bindings.is_empty() {
            let object = wm.seats[0].object.get_gesture_binding(
                limen_seat_v1::GestureKind::Swipe,
                3,
                limen_seat_v1::Modifiers::None,
                qh,
                Tag,
            );
            object.enable();
            wm.gesture_bindings
                .push(crate::support::wm::WmGestureBinding {
                    object,
                    begins: Vec::new(),
                    updates: Vec::new(),
                    ends: Vec::new(),
                });
        }
    }));
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    let gestures: ZwpPointerGesturesV1 = client.bind(3);
    let _swipe = gestures.get_swipe_gesture(&pointer, &client.qh, ());
    let _pinch = gestures.get_pinch_gesture(&pointer, &client.qh, ());
    client.window(&mut c, "touchpad", 0x102030);
    c.run_until("the binding", |c| {
        !c.wm(wm).state.gesture_bindings.is_empty()
    });
    c.settle();
    c.state.pointer_to(200.0, 200.0);
    for gesture in [
        Gesture::SwipeBegin { fingers: 3 },
        Gesture::SwipeUpdate {
            dx: 12.0,
            dy: 0.0,
            dx_unaccel: 12.0,
            dy_unaccel: 0.0,
        },
        Gesture::SwipeEnd { cancelled: false },
        Gesture::PinchBegin { fingers: 2 },
        Gesture::PinchEnd { cancelled: false },
        Gesture::SwipeBegin { fingers: 4 },
        Gesture::SwipeEnd { cancelled: false },
    ] {
        c.state.inject(InputEvent::Gesture(gesture));
    }
    client.roundtrip(&mut c).unwrap();
    c.run_until("the end of the bound swipe", |c| {
        !c.wm(wm).state.gesture_bindings[0].ends.is_empty()
    });
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        client.state.with_prefix("gesture"),
        [
            "gesture pinch-begin 2",
            "gesture pinch-end 0",
            "gesture swipe-begin 4",
            "gesture swipe-end 0",
        ]
    );
    let binding = &c.wm(wm).state.gesture_bindings[0];
    assert_eq!(binding.begins.len(), 1);
    assert_eq!(binding.updates.last().map(|u| u[0]), Some(12.0));
}
