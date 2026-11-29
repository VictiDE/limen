//! Attacks on the lock's keyboard, from a security review:
//! ordinary clients that try to get the keys typed into the
//! lock screen, the password.
//!
//! - An `xdg_popup` grab takes the keyboard. Held when the lock starts;
//!   asked for while locked with a stale serial or with serials guessed
//!   from the global counter; with the serial of another client's press.
//!   And the other requests that name a press: `wl_data_device.start_drag`.
//! - Keys typed at the black screen after the lock program died are not
//!   handed to whoever takes the lock over.
//! - An input method's keyboard grab hears nothing while locked.
//!
//! Every test types a password while locked and checks every key: the lock
//! surface gets each one, no other client gets any (nor a keyboard
//! `enter`). limen's own check (`input::focus`) panics in debug builds if a
//! key ever reaches its delivery point for a surface that may not have it,
//! so a test passing also says that no path got that far.

use limen::backend::TestInput;
use wayland_client::{
    Connection, Dispatch, QueueHandle, WEnum,
    protocol::{
        wl_data_device_manager::WlDataDeviceManager, wl_output::WlOutput, wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    ext::session_lock::v1::client::{
        ext_session_lock_manager_v1::ExtSessionLockManagerV1,
        ext_session_lock_surface_v1::ExtSessionLockSurfaceV1,
        ext_session_lock_v1::ExtSessionLockV1,
    },
    xdg::shell::client::xdg_wm_base::XdgWmBase,
};
use wayland_protocols_misc::zwp_input_method_v2::client::{
    zwp_input_method_keyboard_grab_v2::{self, ZwpInputMethodKeyboardGrabV2},
    zwp_input_method_manager_v2::ZwpInputMethodManagerV2,
};

use crate::{
    client::{ClientState, TestClient, Window, pid},
    harness::Compositor,
};

const BTN_LEFT: u32 = 0x110;
const KEY_Z: u32 = 44;
/// What the user types at the lock: "hunter2" and Enter, as evdev codes.
const PASSWORD: [u32; 8] = [35, 22, 49, 20, 18, 19, 3, 28];

/// A lock client with one lock surface drawn, told `locked`, with the
/// keyboard on its surface.
pub struct Locker {
    pub client: TestClient,
    pub lock: ExtSessionLockV1,
    pub surface: WlSurface,
    _role: ExtSessionLockSurfaceV1,
}

/// A connection for a lock program: the way the session launcher gives
/// one to victi-lock.
pub fn connect_locker(c: &mut Compositor) -> TestClient {
    if c.launched() {
        let stream = c.launch(limen::protocol::launcher::ROLE_LOCK);
        return TestClient::from_stream(c, stream);
    }
    TestClient::connect(c)
}

/// A compositor as the session runs it: with a launcher channel, the lock
/// program handed in over it; windows in columns, the newest focused.
fn start(name: &str) -> Compositor {
    Compositor::start_launched(name, |o| o.fallback_placement = true)
}

impl Locker {
    /// Locks, draws the lock surface and waits for `locked` and the
    /// keyboard.
    pub fn lock(c: &mut Compositor) -> Self {
        let client = connect_locker(c);
        Self::lock_with(c, client)
    }

    pub fn lock_with(c: &mut Compositor, mut client: TestClient) -> Self {
        let (_seat, _pointer, _keyboard) = client.seat();
        let output: WlOutput = client.bind(4);
        let manager: ExtSessionLockManagerV1 = client.bind(1);
        let lock = manager.lock(&client.qh, ());
        let surface = client.surface();
        let role = lock.get_lock_surface(&surface, &output, &client.qh, ());
        client.pump_until(c, "the lock surface's configure", |s, _| {
            s.values.contains_key("lock-configure")
        });
        let configure = client.state.values["lock-configure"].clone();
        let v: Vec<i32> = configure.split(' ').map(|v| v.parse().unwrap()).collect();
        role.ack_configure(v[0] as u32);
        let blue = client.solid(v[1], v[2], 0x0000ff);
        surface.attach(Some(&blue), 0, 0);
        surface.commit();
        let enter = format!("keyboard-enter {}", pid(&surface));
        client.pump_until(c, "locked and the keyboard", |s, _| {
            s.has("session-locked") && s.has(&enter)
        });
        Self {
            client,
            lock,
            surface,
            _role: role,
        }
    }

    pub fn unlock(mut self, c: &mut Compositor) {
        self.lock.unlock_and_destroy();
        self.client.roundtrip(c).unwrap();
    }
}

/// The key lines (`key N pressed|released`) of a log from `mark` on.
fn keys_since(state: &ClientState, mark: usize) -> Vec<String> {
    state.log[mark..]
        .iter()
        .filter(|l| l.starts_with("key ") || l.starts_with("im-key "))
        .cloned()
        .collect()
}

/// Types `keys` while locked and checks every one: the lock gets each
/// press and release in order; none of `others` gets a key or a keyboard
/// enter from `marks` on.
fn type_at_the_lock(
    c: &mut Compositor,
    locker: &mut Locker,
    others: &mut [(&mut TestClient, usize)],
    keys: &[u32],
) {
    let lock_mark = locker.client.state.log.len();
    for &key in keys {
        c.state.tap(key);
        // Each key through the whole loop, so that a grab some client asks
        // for between two keys could take effect.
        c.dispatch(std::time::Duration::ZERO);
        for (client, _) in others.iter_mut() {
            client.roundtrip(c).unwrap();
        }
    }
    locker.client.roundtrip(c).unwrap();
    for (client, _) in others.iter_mut() {
        client.roundtrip(c).unwrap();
    }
    c.run_for(std::time::Duration::from_millis(50));
    for (client, mark) in others.iter_mut() {
        client.roundtrip(c).unwrap();
        let keys = keys_since(&client.state, *mark);
        assert!(
            keys.is_empty(),
            "a client other than the lock got keys while locked: {keys:?}"
        );
        let enters: Vec<&String> = client.state.log[*mark..]
            .iter()
            .filter(|l| l.starts_with("keyboard-enter"))
            .collect();
        assert!(
            enters.is_empty(),
            "a client other than the lock got the keyboard while locked: {enters:?}"
        );
    }
    let expected: Vec<String> = keys
        .iter()
        .flat_map(|k| [format!("key {k} pressed"), format!("key {k} released")])
        .collect();
    assert_eq!(
        keys_since(&locker.client.state, lock_mark),
        expected,
        "the lock did not get every key"
    );
}

/// The serial of a button press on `window` (the pointer is moved there
/// first); the button is released again.
fn press_serial(c: &mut Compositor, client: &mut TestClient, app_id: &str) -> u32 {
    let g = c.window_geometry(app_id);
    c.state
        .pointer_to(f64::from(g.loc.x + 20), f64::from(g.loc.y + 20));
    let mark = client.state.log.len();
    c.state.button(BTN_LEFT, true);
    client.pump_until(c, "the press", |s, _| {
        s.log[mark..].iter().any(|l| l == "button 272 pressed")
    });
    let serial = client.state.input_serial;
    c.state.button(BTN_LEFT, false);
    client.roundtrip(c).unwrap();
    serial
}

/// An unmapped popup of `parent` that asks for a grab with `serial` before
/// its first commit, as the protocol wants it.
fn grabbing_popup(
    client: &mut TestClient,
    wm_base: &XdgWmBase,
    parent: &Window,
    seat: &WlSeat,
    serial: u32,
) {
    let surface = client.surface();
    let xdg = wm_base.get_xdg_surface(&surface, &client.qh, ());
    let positioner = client.positioner((40, 40), (0, 0, 10, 10));
    let popup = xdg.get_popup(Some(&parent.xdg), &positioner, &client.qh, ());
    popup.grab(seat, serial);
    surface.commit();
}

/// A client that holds a popup grab when the lock starts (it took it
/// with its own click, as menus do) hears none of the keys typed into the
/// lock, and no grab survives the lock's start.
#[test]
fn a_popup_grab_held_when_the_lock_starts_gets_no_keys() {
    let mut c = start("attack-held-grab");
    let mut attacker = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = attacker.seat();
    let window = attacker.window(&mut c, "attacker", 0x202020);
    let serial = press_serial(&mut c, &mut attacker, "attacker");
    let positioner = attacker.positioner((60, 40), (0, 0, 10, 10));
    let menu = attacker.popup(&mut c, Some(&window.xdg), &positioner, 0xffff00, |p| {
        p.grab(&seat, serial)
    });
    // Unlocked the grab works: the menu has the keyboard.
    c.state.tap(KEY_Z);
    attacker.roundtrip(&mut c).unwrap();
    assert!(
        attacker
            .state
            .has(&format!("keyboard-enter {}", pid(&menu.surface)))
            && attacker.state.has(&format!("key {KEY_Z} pressed")),
        "the menu's grab did not take the keyboard: {:?}",
        attacker.state.log
    );

    let mark = attacker.state.log.len();
    let mut locker = Locker::lock(&mut c);
    let keyboard = c.state.seat.get_keyboard().unwrap();
    let pointer = c.state.seat.get_pointer().unwrap();
    assert!(
        !keyboard.is_grabbed(),
        "a keyboard grab survived the lock's start"
    );
    assert!(
        !pointer.is_grabbed(),
        "a pointer grab survived the lock's start"
    );
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut attacker, mark)], &PASSWORD);
    locker.unlock(&mut c);
}

/// Grabs asked for while locked with the attacker's own press from
/// before the lock (a stale serial, still among the latest presses). Not
/// granted; no key reaches the attacker.
#[test]
fn a_popup_grab_with_a_stale_serial_while_locked_gets_no_keys() {
    let mut c = start("attack-stale-grab");
    let mut attacker = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = attacker.seat();
    let window = attacker.window(&mut c, "attacker", 0x202020);
    let wm_base: XdgWmBase = attacker.bind(6);
    let own_press = press_serial(&mut c, &mut attacker, "attacker");
    let mark = attacker.state.log.len();
    let mut locker = Locker::lock(&mut c);
    grabbing_popup(&mut attacker, &wm_base, &window, &seat, own_press);
    attacker.roundtrip(&mut c).unwrap();
    assert!(
        attacker.state.log[mark..]
            .iter()
            .any(|l| l.starts_with("popup-done")),
        "a popup grab with a stale serial was granted while locked"
    );
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut attacker, mark)], &PASSWORD);
    locker.unlock(&mut c);
}

/// Grabs asked for while locked with every serial a little ahead of
/// the last one the attacker saw, so that one of them is a key typed into
/// the lock (the counter is global, and a refused grab costs only a
/// `popup_done`). None is granted; no key reaches the attacker, also with
/// grabs asked for between the keys.
#[test]
fn popup_grabs_with_guessed_serials_while_locked_get_no_keys() {
    let mut c = start("attack-guessed-grab");
    let mut attacker = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = attacker.seat();
    let window = attacker.window(&mut c, "attacker", 0x202020);
    let wm_base: XdgWmBase = attacker.bind(6);
    let mark = attacker.state.log.len();
    let mut locker = Locker::lock(&mut c);
    // A key typed into the lock: its serial is one the attacker never saw.
    c.state.tap(KEY_Z);
    locker.client.roundtrip(&mut c).unwrap();
    let last_seen = attacker.state.input_serial;
    let mut granted = None;
    for serial in last_seen + 1..=last_seen + 1500 {
        let done = attacker.state.log.len();
        grabbing_popup(&mut attacker, &wm_base, &window, &seat, serial);
        attacker.roundtrip(&mut c).unwrap();
        if !attacker.state.log[done..]
            .iter()
            .any(|l| l.starts_with("popup-done"))
        {
            granted = Some(serial);
            break;
        }
    }
    // Typing shows what a granted grab gets.
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut attacker, mark)], &PASSWORD);
    assert_eq!(
        granted, None,
        "a popup grab with a guessed serial was granted while locked"
    );
    // Grabs asked for between the keys.
    for i in 0..8 {
        grabbing_popup(
            &mut attacker,
            &wm_base,
            &window,
            &seat,
            last_seen + 1501 + i,
        );
        type_at_the_lock(&mut c, &mut locker, &mut [(&mut attacker, mark)], &[KEY_Z]);
    }
    locker.unlock(&mut c);
}

/// The serial of a press another client got grabs nothing, unlocked
/// (that would steal the focused application's keyboard) and locked (the
/// lock's key presses).
#[test]
fn a_serial_of_another_clients_press_grabs_nothing() {
    let mut c = start("attack-foreign-serial");
    let mut attacker = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = attacker.seat();
    let window = attacker.window(&mut c, "attacker", 0x202020);
    let wm_base: XdgWmBase = attacker.bind(6);
    // The victim is the newest window: it has the keyboard.
    let mut victim = TestClient::connect(&mut c);
    let (_vseat, _vpointer, _vkeyboard) = victim.seat();
    let victim_window = victim.window(&mut c, "victim", 0x404040);
    victim.pump_until(&mut c, "the victim's keyboard", |s, _| {
        s.has(&format!("keyboard-enter {}", pid(&victim_window.surface)))
    });
    let vmark = victim.state.log.len();
    c.state.key(KEY_Z, true);
    victim.pump_until(&mut c, "the victim's key", |s, _| {
        s.has(&format!("key {KEY_Z} pressed"))
    });
    let victim_serial = victim.state.input_serial;
    c.state.key(KEY_Z, false);
    victim.roundtrip(&mut c).unwrap();

    let mark = attacker.state.log.len();
    grabbing_popup(&mut attacker, &wm_base, &window, &seat, victim_serial);
    attacker.roundtrip(&mut c).unwrap();
    assert!(
        attacker.state.log[mark..]
            .iter()
            .any(|l| l.starts_with("popup-done")),
        "a grab with another client's serial was granted: {:?}",
        &attacker.state.log[mark..]
    );
    for &key in &PASSWORD {
        c.state.tap(key);
    }
    attacker.roundtrip(&mut c).unwrap();
    victim.roundtrip(&mut c).unwrap();
    assert!(keys_since(&attacker.state, mark).is_empty());
    assert_eq!(
        keys_since(&victim.state, vmark).len(),
        2 + 2 * PASSWORD.len()
    );

    // Locked: the serial of a key the lock got.
    let mut locker = Locker::lock(&mut c);
    let lmark = locker.client.state.log.len();
    c.state.key(KEY_Z, true);
    locker.client.pump_until(&mut c, "the lock's key", |s, _| {
        s.log[lmark..]
            .iter()
            .any(|l| l == &format!("key {KEY_Z} pressed"))
    });
    let lock_serial = locker.client.state.input_serial;
    c.state.key(KEY_Z, false);
    locker.client.roundtrip(&mut c).unwrap();
    let mark = attacker.state.log.len();
    grabbing_popup(&mut attacker, &wm_base, &window, &seat, lock_serial);
    attacker.roundtrip(&mut c).unwrap();
    let vmark = victim.state.log.len();
    type_at_the_lock(
        &mut c,
        &mut locker,
        &mut [(&mut attacker, mark), (&mut victim, vmark)],
        &PASSWORD,
    );
    locker.unlock(&mut c);
}

/// `wl_data_device.start_drag` with the serial of a press on the lock
/// surface (the implicit grab's serial, which smithay alone checks) starts
/// no drag: the lock keeps its pointer, and gets the release.
#[test]
fn a_drag_needs_a_press_of_its_own_client() {
    let mut c = start("attack-drag");
    let mut attacker = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = attacker.seat();
    let window = attacker.window(&mut c, "attacker", 0x202020);
    let manager: WlDataDeviceManager = attacker.bind(3);
    let device = manager.get_data_device(&seat, &attacker.qh, ());
    let mut locker = Locker::lock(&mut c);
    c.state.pointer_to(100.0, 100.0);
    let lmark = locker.client.state.log.len();
    c.state.button(BTN_LEFT, true);
    locker
        .client
        .pump_until(&mut c, "the lock's press", |s, _| {
            s.log[lmark..].iter().any(|l| l == "button 272 pressed")
        });
    let lock_serial = locker.client.state.input_serial;
    let source = manager.create_data_source(&attacker.qh, ());
    source.offer("text/plain".into());
    device.start_drag(Some(&source), &window.surface, None, lock_serial);
    attacker.roundtrip(&mut c).unwrap();
    c.state.pointer_to(120.0, 110.0);
    c.state.button(BTN_LEFT, false);
    locker.client.roundtrip(&mut c).unwrap();
    assert!(
        locker.client.state.log[lmark..]
            .iter()
            .any(|l| l == "button 272 released"),
        "a drag took the lock's pointer: {:?}",
        &locker.client.state.log[lmark..]
    );
    assert!(!c.state.seat.get_pointer().unwrap().is_grabbed());
    let mark = attacker.state.log.len();
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut attacker, mark)], &PASSWORD);
    locker.unlock(&mut c);
}

/// The lock program dies, the user types the password again at the
/// black screen; whoever takes the lock over gets none of those keys, only
/// what is typed once its own surface has the keyboard.
#[test]
fn keys_typed_after_the_lock_program_died_reach_no_one() {
    let mut c = start("attack-takeover-keys");
    let mut session = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = session.seat();
    session.window(&mut c, "session", 0x202020);
    let first = Locker::lock(&mut c);
    first.client.die();
    c.run_until("the lock program gone", |c| {
        !c.state.session_lock.client_alive()
    });
    let mark = session.state.log.len();
    for &key in &PASSWORD {
        c.state.tap(key);
    }
    c.run_for(std::time::Duration::from_millis(50));
    let mut second = Locker::lock(&mut c);
    second.client.roundtrip(&mut c).unwrap();
    assert!(
        keys_since(&second.client.state, 0).is_empty(),
        "keys typed before this lock existed reached it: {:?}",
        keys_since(&second.client.state, 0)
    );
    type_at_the_lock(&mut c, &mut second, &mut [(&mut session, mark)], &[KEY_Z]);
    second.unlock(&mut c);
}

/// An input method's keyboard grab, taken before the lock or asked
/// for while locked, hears no key typed into the lock.
#[test]
fn an_input_method_hears_no_key_while_locked() {
    let mut c = start("attack-input-method");
    let mut ime = TestClient::connect(&mut c);
    let ime_seat: WlSeat = ime.bind(9);
    let manager: ZwpInputMethodManagerV2 = ime.bind(1);
    let input_method = manager.get_input_method(&ime_seat, &ime.qh, ());
    let _grab = input_method.grab_keyboard(&ime.qh, ());
    let mut app = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = app.seat();
    app.window(&mut c, "app", 0x202020);
    ime.roundtrip(&mut c).unwrap();
    // Unlocked the grab hears keys.
    c.state.tap(KEY_Z);
    ime.roundtrip(&mut c).unwrap();
    assert!(
        ime.state.has(&format!("im-key {KEY_Z} pressed")),
        "{:?}",
        ime.state.log
    );

    let mark = ime.state.log.len();
    let mut locker = Locker::lock(&mut c);
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut ime, mark)], &PASSWORD);
    // A grab asked for while locked.
    let _again = input_method.grab_keyboard(&ime.qh, ());
    ime.roundtrip(&mut c).unwrap();
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut ime, mark)], &PASSWORD);
    locker.unlock(&mut c);
}

impl Dispatch<ZwpInputMethodKeyboardGrabV2, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwpInputMethodKeyboardGrabV2,
        event: zwp_input_method_keyboard_grab_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_input_method_keyboard_grab_v2::Event::Key { key, state: s, .. } = event {
            let pressed =
                s == WEnum::Value(wayland_client::protocol::wl_keyboard::KeyState::Pressed);
            state.log.push(format!(
                "im-key {key} {}",
                if pressed { "pressed" } else { "released" }
            ));
        }
    }
}

const LOCK_MANAGER: &str = "ext_session_lock_manager_v1";

/// With a launcher channel only the lock program the launcher handed
/// in sees the lock manager and may lock. An ordinary client, connected
/// before and waiting for the lock program to die, still cannot lock (it
/// never sees the global); the launcher's next lock program takes over.
/// With `--allow-any-lock-client` an ordinary client may lock again.
#[test]
fn only_the_launchers_lock_program_may_lock() {
    let mut c = start("attack-lock-trust");
    let mut waiting = TestClient::connect(&mut c);
    assert!(
        !waiting.has_global(LOCK_MANAGER),
        "an ordinary client sees the lock manager"
    );
    let first = Locker::lock(&mut c);
    first.client.die();
    c.run_until("the lock program gone", |c| {
        !c.state.session_lock.client_alive()
    });
    waiting.roundtrip(&mut c).unwrap();
    assert!(!waiting.has_global(LOCK_MANAGER));
    let late = TestClient::connect(&mut c);
    assert!(!late.has_global(LOCK_MANAGER));
    assert!(c.state.scene.lock.is_locked());
    let mut second = Locker::lock(&mut c);
    let mark = waiting.state.log.len();
    type_at_the_lock(&mut c, &mut second, &mut [(&mut waiting, mark)], &PASSWORD);
    second.unlock(&mut c);
    assert!(!c.state.scene.lock.is_locked());
    assert_eq!(c.state.session_lock.takeovers, 1);

    let mut any = Compositor::start_launched("attack-lock-any", |o| {
        o.fallback_placement = true;
        o.allow_any_lock_client = true;
    });
    let ordinary = TestClient::connect(&mut any);
    assert!(ordinary.has_global(LOCK_MANAGER));
}

/// A client that takes over a lock whose program died may unlock only
/// once a key was typed into its surface: one that was waiting for the
/// lock program to die cannot lock and unlock at once. (Standalone, where
/// any unsandboxed client may lock.)
#[test]
fn a_takeover_may_unlock_only_after_a_key() {
    let mut c = Compositor::start_fallback("attack-takeover-unlock");
    let first = Locker::lock(&mut c);
    first.client.die();
    c.run_until("the lock program gone", |c| {
        !c.state.session_lock.client_alive()
    });
    let mut intruder = Locker::lock(&mut c);
    intruder.lock.unlock_and_destroy();
    assert!(
        intruder.client.roundtrip(&mut c).is_err(),
        "a lock that took over unlocked without a key"
    );
    c.settle();
    assert!(
        c.state.scene.lock.is_locked(),
        "the take-over unlocked the session"
    );
    // A take-over the user typed into unlocks.
    let mut rescue = Locker::lock(&mut c);
    type_at_the_lock(&mut c, &mut rescue, &mut [], &PASSWORD);
    rescue.unlock(&mut c);
    assert!(!c.state.scene.lock.is_locked());
}

/// A finger held on a session window when the lock starts is cancelled
/// for that window; moving it over the lock tells the window nothing.
#[test]
fn a_touch_held_across_the_lock_goes_no_further() {
    use limen::{input::InputEvent, protocol::pointer_ext::Touch};
    let mut c = start("attack-touch");
    let mut app = TestClient::connect(&mut c);
    let seat: WlSeat = app.bind(9);
    let _touch = seat.get_touch(&app.qh, ());
    app.window(&mut c, "pad", 0x202020);
    let g = c.window_geometry("pad");
    let (x, y) = (f64::from(g.loc.x + 40), f64::from(g.loc.y + 30));
    c.state
        .inject(InputEvent::Touch(Touch::Down { slot: 0, x, y }));
    c.state.inject(InputEvent::Touch(Touch::Frame));
    app.roundtrip(&mut c).unwrap();
    assert!(app.state.log.iter().any(|l| l.starts_with("touch-down")));
    let mut locker = Locker::lock(&mut c);
    app.roundtrip(&mut c).unwrap();
    let mark = app.state.log.len();
    for step in 1..10 {
        c.state.inject(InputEvent::Touch(Touch::Motion {
            slot: 0,
            x: x + f64::from(step) * 10.0,
            y,
        }));
        c.state.inject(InputEvent::Touch(Touch::Frame));
    }
    c.state.inject(InputEvent::Touch(Touch::Up { slot: 0 }));
    c.state.inject(InputEvent::Touch(Touch::Frame));
    app.roundtrip(&mut c).unwrap();
    let after: Vec<&String> = app.state.log[mark..]
        .iter()
        .filter(|l| l.starts_with("touch-motion") || l.starts_with("touch-up"))
        .collect();
    assert!(
        after.is_empty(),
        "the window followed a finger over the lock: {after:?}"
    );
    type_at_the_lock(&mut c, &mut locker, &mut [(&mut app, mark)], &[KEY_Z]);
    locker.unlock(&mut c);
}

/// A sandboxed client's shortcut inhibitor is never activated: the
/// window manager's bindings cannot be taken away from inside a sandbox.
#[test]
fn a_sandboxed_client_cannot_inhibit_shortcuts() {
    use wayland_protocols::wp::keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1;
    let mut c = start("attack-inhibit");
    let mut shell = TestClient::connect(&mut c);
    let (mut app, _context) = crate::shell::sandboxed_client(&mut c, &mut shell);
    let (seat, _pointer, _keyboard) = app.seat();
    let window = app.window(&mut c, "sandboxed", 0x00ff00);
    app.pump_until(&mut c, "the keyboard", |s, _| {
        s.has(&format!("keyboard-enter {}", pid(&window.surface)))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = app.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &app.qh, ());
    app.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(50));
    app.roundtrip(&mut c).unwrap();
    assert!(!app.state.has("inhibitor-active"), "{:?}", app.state.log);
}

/// A virtual keyboard's keymap of size 0, or larger than its file,
/// is a protocol error for that client; limen goes on.
#[test]
fn a_virtual_keyboard_keymap_larger_than_its_file_is_refused() {
    use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
    let mut c = start("attack-keymap");
    for size in [0u32, 1 << 16] {
        let mut typist = TestClient::connect(&mut c);
        let seat: WlSeat = typist.bind(9);
        let manager: ZwpVirtualKeyboardManagerV1 = typist.bind(1);
        let keyboard = manager.create_virtual_keyboard(&seat, &typist.qh, ());
        let fd = rustix::fs::memfd_create("short", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
        rustix::fs::ftruncate(&fd, 16).unwrap();
        keyboard.keymap(1, std::os::fd::AsFd::as_fd(&fd), size);
        keyboard.key(1, 30, 1);
        assert!(
            typist.roundtrip(&mut c).is_err(),
            "a keymap of {size} bytes in a 16-byte file was taken"
        );
    }
    let mut other = TestClient::connect(&mut c);
    other.window(&mut c, "still-served", 0x00ff00);
}
