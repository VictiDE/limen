//! The client protocols while the session is locked: no selection is
//! offered to the lock client and one it sets is cleared, shortcut
//! inhibitors and pointer constraints are released, virtual keyboards do
//! not type into the lock, a session client's cursor surface is not drawn
//! over it, and everything comes back with the unlock.

use limen::backend::TestInput;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop,
    protocol::{wl_data_device_manager::WlDataDeviceManager, wl_output::WlOutput},
};
use wayland_protocols::{
    ext::session_lock::v1::client::{
        ext_session_lock_manager_v1::ExtSessionLockManagerV1,
        ext_session_lock_surface_v1::{self, ExtSessionLockSurfaceV1},
        ext_session_lock_v1::{self, ExtSessionLockV1},
    },
    wp::{
        keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        pointer_constraints::zv1::client::zwp_pointer_constraints_v1::{
            Lifetime, ZwpPointerConstraintsV1,
        },
    },
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_wlr::data_control::v1::client::zwlr_data_control_manager_v1::ZwlrDataControlManagerV1;

use crate::{
    client::{ClientState, TestClient},
    harness::{Compositor, assert_pixel},
    rgb,
};

const TEXT: &str = "text/plain;charset=utf-8";

#[test]
fn the_lock_gets_nothing_of_the_session_and_gives_nothing() {
    let mut c = Compositor::start_with("lock-clients", |o| {
        o.fallback_placement = true;
        o.clients.draw_cursor = true;
    });
    // The session client: a window with the clipboard, an inhibitor, a
    // pointer lock and its own cursor.
    let mut app = TestClient::connect(&mut c);
    let (seat, pointer, _keyboard) = app.seat();
    let dm: WlDataDeviceManager = app.bind(3);
    let device = dm.get_data_device(&seat, &app.qh, ());
    let window = app.window(&mut c, "session", 0x202020);
    let g = c.window_geometry("session");
    let at = (g.loc.x + 300, g.loc.y + 200);
    c.state.pointer_to(f64::from(at.0), f64::from(at.1));
    app.roundtrip(&mut c).unwrap();
    let source = dm.create_data_source(&app.qh, ());
    source.offer(TEXT.into());
    app.state
        .offered
        .insert(source.id(), b"session secret".to_vec());
    device.set_selection(Some(&source), app.state.input_serial);
    let inhibitors: ZwpKeyboardShortcutsInhibitManagerV1 = app.bind(1);
    let _inhibitor = inhibitors.inhibit_shortcuts(&window.surface, &seat, &app.qh, ());
    let constraints: ZwpPointerConstraintsV1 = app.bind(1);
    let _lock_pointer = constraints.lock_pointer(
        &window.surface,
        &pointer,
        None,
        Lifetime::Persistent,
        &app.qh,
        (),
    );
    let cursor = app.surface();
    let magenta = app.solid(16, 16, 0xff00ff);
    cursor.attach(Some(&magenta), 0, 0);
    cursor.commit();
    pointer.set_cursor(app.state.enter_serial, Some(&cursor), 0, 0);
    app.roundtrip(&mut c).unwrap();
    assert!(app.state.has("inhibitor-active"), "{:?}", app.state.log);
    assert!(app.state.has("locked"), "{:?}", app.state.log);
    c.settle();
    assert_pixel(
        &c.frame(),
        at.0 as u32 + 2,
        at.1 as u32 + 2,
        rgb(0xff00ff),
        1,
    );

    // A clipboard manager watches.
    let mut manager = TestClient::connect(&mut c);
    let manager_seat: wayland_client::protocol::wl_seat::WlSeat = manager.bind(9);
    let control: ZwlrDataControlManagerV1 = manager.bind(2);
    let _control_device = control.get_data_device(&manager_seat, &manager.qh, ());
    manager.roundtrip(&mut c).unwrap();
    assert!(manager.state.has(&format!("control-selection {TEXT}")));

    // The lock client, with a data device and a keyboard.
    let mut lock = TestClient::connect(&mut c);
    let (lock_seat, _lp, _lk) = lock.seat();
    let lock_dm: WlDataDeviceManager = lock.bind(3);
    let lock_device = lock_dm.get_data_device(&lock_seat, &lock.qh, ());
    let output: WlOutput = lock.bind(4);
    let manager_lock: ExtSessionLockManagerV1 = lock.bind(1);
    let session_lock = manager_lock.lock(&lock.qh, ());
    let lock_surface = lock.surface();
    let role = session_lock.get_lock_surface(&lock_surface, &output, &lock.qh, ());
    lock.pump_until(&mut c, "the lock surface's configure", |s, _| {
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
    lock_surface.attach(Some(&blue), 0, 0);
    lock_surface.commit();
    lock.pump_until(&mut c, "locked", |s, _| s.has("session-locked"));
    c.settle();
    app.roundtrip(&mut c).unwrap();
    lock.roundtrip(&mut c).unwrap();

    // The session client lost its inhibitor and its pointer lock.
    assert!(app.state.has("inhibitor-inactive"), "{:?}", app.state.log);
    assert!(app.state.has("unlocked"), "{:?}", app.state.log);
    // The lock has the keyboard but no clipboard.
    assert!(
        lock.state
            .log
            .iter()
            .any(|l| l.starts_with("keyboard-enter"))
    );
    assert!(
        !lock
            .state
            .log
            .iter()
            .any(|l| l.starts_with("selection text")),
        "the lock was offered the session's clipboard: {:?}",
        lock.state.log
    );
    // No session cursor over the lock.
    let frame = c.frame();
    c.save(&frame, "locked");
    let p = frame.pixel(at.0 as u32 + 2, at.1 as u32 + 2);
    assert_ne!(
        &p[..3],
        &rgb(0xff00ff),
        "a session cursor surface over the lock"
    );

    // A virtual keyboard does not type into the lock.
    let (fd, size) = lock.state.keymap.take().expect("a keymap");
    let vk_manager: ZwpVirtualKeyboardManagerV1 = manager.bind(1);
    let vk = vk_manager.create_virtual_keyboard(&manager_seat, &manager.qh, ());
    vk.keymap(1, std::os::fd::AsFd::as_fd(&fd), size);
    vk.key(10, 30, 1);
    vk.key(20, 30, 0);
    manager.roundtrip(&mut c).unwrap();
    lock.roundtrip(&mut c).unwrap();
    assert!(!lock.state.has("key 30 pressed"), "{:?}", lock.state.log);
    // Real keys do reach the lock.
    c.state.tap(30);
    lock.roundtrip(&mut c).unwrap();
    assert!(lock.state.has("key 30 pressed"), "{:?}", lock.state.log);

    // A selection the lock sets does not stay.
    let lock_source = lock_dm.create_data_source(&lock.qh, ());
    lock_source.offer(TEXT.into());
    lock.state
        .offered
        .insert(lock_source.id(), b"password".to_vec());
    lock_device.set_selection(Some(&lock_source), lock.state.input_serial);
    lock.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(50));
    manager.roundtrip(&mut c).unwrap();
    assert_eq!(
        manager
            .state
            .with_prefix("control-selection")
            .last()
            .map(String::as_str),
        Some("control-selection none"),
        "{:?}",
        manager.state.log
    );

    // Unlock: the session has its focus, inhibitor and pointer back.
    session_lock.unlock_and_destroy();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    app.roundtrip(&mut c).unwrap();
    let inhibitor_events = app.state.with_prefix("inhibitor");
    assert_eq!(
        inhibitor_events.last().map(String::as_str),
        Some("inhibitor-active")
    );
}

/// A popup grab when the lock begins: the lock ends the grab (keys go to
/// the lock, never to the popup), and after the unlock the keyboard is
/// not grabbed by the gone grab: it is the window's again.
#[test]
fn the_lock_ends_a_popup_grab_for_good() {
    const KEY_A: u32 = 30;
    let mut c = Compositor::start_fallback("lock-popup-grab");
    let mut app = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = app.seat();
    let window = app.window(&mut c, "session", 0x202020);
    let _popup = crate::popup::grabbing_popup(&mut app, &mut c, "session", &window.xdg, &seat);
    assert!(crate::popup::keyboard_state(&c).0, "not grabbed");

    let mut lock = TestClient::connect(&mut c);
    let (_lock_seat, _lp, _lk) = lock.seat();
    let output: WlOutput = lock.bind(4);
    let manager: ExtSessionLockManagerV1 = lock.bind(1);
    let session_lock = manager.lock(&lock.qh, ());
    let surface = lock.surface();
    let role = session_lock.get_lock_surface(&surface, &output, &lock.qh, ());
    lock.pump_until(&mut c, "the lock surface's configure", |s, _| {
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
    lock.pump_until(&mut c, "locked", |s, _| s.has("session-locked"));
    c.settle();
    let (grabbed, popup, consistent, _) = crate::popup::keyboard_state(&c);
    assert_eq!(
        (grabbed, popup, consistent),
        (false, false, true),
        "while locked"
    );
    let app_keys = app.state.with_prefix(&format!("key {KEY_A} ")).len();
    c.state.tap(KEY_A);
    app.roundtrip(&mut c).unwrap();
    lock.roundtrip(&mut c).unwrap();
    assert_eq!(
        app.state.with_prefix(&format!("key {KEY_A} ")).len(),
        app_keys
    );
    assert_eq!(lock.state.with_prefix(&format!("key {KEY_A} ")).len(), 2);

    session_lock.unlock_and_destroy();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    app.roundtrip(&mut c).unwrap();
    assert_eq!(
        crate::popup::keyboard_state(&c),
        (false, false, true, vec!["session".to_string()]),
        "after the unlock"
    );
    let app_keys = app.state.with_prefix(&format!("key {KEY_A} ")).len();
    c.state.tap(KEY_A);
    app.roundtrip(&mut c).unwrap();
    assert_eq!(
        app.state.with_prefix(&format!("key {KEY_A} ")).len(),
        app_keys + 2,
        "the window lost a key after the unlock"
    );
}

impl Dispatch<ExtSessionLockV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtSessionLockV1,
        event: ext_session_lock_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_session_lock_v1::Event::Locked => state.log.push("session-locked".into()),
            ext_session_lock_v1::Event::Finished => state.log.push("session-finished".into()),
            _ => {}
        }
    }
}

impl Dispatch<ExtSessionLockSurfaceV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtSessionLockSurfaceV1,
        event: ext_session_lock_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_session_lock_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            state.values.insert(
                "lock-configure".into(),
                format!("{serial} {width} {height}"),
            );
        }
    }
}

delegate_noop!(ClientState: ignore ExtSessionLockManagerV1);
