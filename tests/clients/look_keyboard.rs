//! The keyboard of a look's and a plugin's clients (`input::rights`), by
//! attack: a layer surface of theirs that asks for the keyboard has it
//! only after the person pressed it or the shell summoned it; a popup of
//! theirs grabs only with a fresh button press on its own parent, never
//! with a key, and Escape ends its grab; the band shows on every output
//! while they have the keys by anything but a window, but for the scenes of
//! a look the shell runs from the system's looks folder, which it hands in
//! as such. Their clients are connections the shell handed in as a look's
//! (`protocol::handing`).

use std::time::Duration;

use limen::{
    backend::TestInput,
    protocol::handing::{ROLE_LOOK, ROLE_SYSTEM_LOOK},
};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{
    client::{TestClient, pid},
    harness::Compositor,
};

const KEY_ESC: u32 = 1;
const KEY_A: u32 = 30;
const BTN_LEFT: u32 = 0x110;
const AMBER: [u8; 3] = [0xff, 0xb0, 0x00];

/// A layer surface of `size`, anchored to `anchor` (centred when empty),
/// taking the keyboard as `keyboard` says, mapped in `colour`.
fn layer(
    client: &mut TestClient,
    c: &mut Compositor,
    namespace: &str,
    size: (u32, u32),
    anchor: Anchor,
    keyboard: KeyboardInteractivity,
    colour: u32,
) -> (WlSurface, ZwlrLayerSurfaceV1) {
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let surface = client.surface();
    let layer = shell.get_layer_surface(
        &surface,
        None,
        Layer::Overlay,
        namespace.into(),
        &client.qh,
        (),
    );
    layer.set_size(size.0, size.1);
    layer.set_anchor(anchor);
    layer.set_keyboard_interactivity(keyboard);
    surface.commit();
    let key = format!("layer-configure {}", pid(&layer));
    client.pump_until(c, "the layer's configure", |s, _| {
        s.values.contains_key(&key)
    });
    let serial: u32 = client.state.values[&key].parse().unwrap();
    layer.ack_configure(serial);
    let buffer = client.solid(size.0 as i32, size.1 as i32, colour);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip(c).unwrap();
    c.settle();
    (surface, layer)
}

fn keys(client: &TestClient, code: u32) -> usize {
    client.state.with_prefix(&format!("key {code} ")).len()
}

/// Why the layer of `namespace` asks for the keyboard in vain, if it does.
fn refused(c: &Compositor, namespace: &str) -> Option<String> {
    let state = c.state.debug_state();
    state["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["namespace"] == namespace)
        .unwrap_or_else(|| panic!("no layer {namespace}: {state}"))["exclusive_refused"]
        .as_str()
        .map(str::to_owned)
}

/// A press and release of the left button at (x, y); the serial of the
/// press as `client` got it.
fn press(c: &mut Compositor, client: &mut TestClient, x: f64, y: f64) -> u32 {
    c.state.pointer_to(x, y);
    c.state.button(BTN_LEFT, true);
    client.roundtrip(c).unwrap();
    let serial = client.state.input_serial;
    c.state.button(BTN_LEFT, false);
    client.roundtrip(c).unwrap();
    serial
}

/// Whether every output's frame shows the band at the middle of its top
/// edge.
fn band_on_every_output(c: &mut Compositor) -> Vec<(String, bool)> {
    c.settle();
    let names: Vec<String> = c.state.scene.outputs().iter().map(|o| o.name()).collect();
    names
        .into_iter()
        .map(|name| {
            let frame = c.output_frame(&name);
            let p = frame.pixel(frame.width / 2, 1);
            let amber = [p[0], p[1], p[2]]
                .iter()
                .zip(AMBER)
                .all(|(a, e)| a.abs_diff(e) <= 3);
            (name, amber)
        })
        .collect()
}

/// A look's launcher that asks for the keyboard exclusively has it only
/// after the shell summoned it or the person pressed it: made when nobody
/// pressed anything, or by a summon of another of the look's scenes, or
/// more than five seconds after its summon, it gets no key, the window
/// keeps them. A press on another program's window takes the keyboard
/// back from it; a press on it gives it again. While it has the keys the
/// band shows on both outputs.
#[test]
fn a_looks_layer_takes_the_keyboard_only_after_a_press_or_a_summon() {
    let mut c = Compositor::start_shelled("look-keyboard-layer", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("1280x720,1280x720").unwrap();
    });
    let mut app = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = app.seat();
    app.window(&mut c, "editor", 0x303030);
    let g = c.window_geometry("editor");
    let window_middle = (
        f64::from(g.loc.x + g.size.w / 2),
        f64::from(g.loc.y + g.size.h / 2),
    );
    let end = c.hand(ROLE_LOOK, 7);
    let mut look = TestClient::from_stream(&mut c, end);
    let (_lseat, _lpointer, _lkeyboard) = look.seat();

    // Nobody pressed it or opened it.
    let (launcher, launcher_layer) = layer(
        &mut look,
        &mut c,
        "victi-launcher",
        (200, 100),
        Anchor::Top | Anchor::Left,
        KeyboardInteractivity::Exclusive,
        0x4040a0,
    );
    assert_eq!(
        refused(&c, "victi-launcher").as_deref(),
        Some("a look's or a plugin's, and the person did not just press or open it")
    );
    let typed = |c: &mut Compositor, look: &mut TestClient, app: &mut TestClient| {
        let before = (keys(look, KEY_A), keys(app, KEY_A));
        c.state.tap(KEY_A);
        look.roundtrip(c).unwrap();
        app.roundtrip(c).unwrap();
        (keys(look, KEY_A) - before.0, keys(app, KEY_A) - before.1)
    };
    assert_eq!(typed(&mut c, &mut look, &mut app), (0, 2), "unpressed");
    assert!(!c.state.keyboard_sign());

    // The shell summons another of the look's scenes: nothing.
    c.summon(8);
    assert_eq!(
        typed(&mut c, &mut look, &mut app),
        (0, 2),
        "another's summon"
    );

    // The shell summons this one: the keys are the launcher's, the band
    // is on both outputs.
    c.summon(7);
    look.roundtrip(&mut c).unwrap();
    assert!(
        look.state
            .has(&format!("keyboard-enter {}", pid(&launcher))),
        "{:?}",
        look.state.log
    );
    assert_eq!(typed(&mut c, &mut look, &mut app), (2, 0), "summoned");
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| *b), "{bands:?}");

    // A press on the window takes the keyboard from it.
    press(&mut c, &mut app, window_middle.0, window_middle.1);
    assert!(refused(&c, "victi-launcher").is_some());
    assert_eq!(
        typed(&mut c, &mut look, &mut app),
        (0, 2),
        "pressed elsewhere"
    );
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| !*b), "{bands:?}");

    // A press on the launcher gives it back.
    press(&mut c, &mut look, 50.0, 50.0);
    assert_eq!(refused(&c, "victi-launcher"), None);
    assert_eq!(typed(&mut c, &mut look, &mut app), (2, 0), "pressed");

    // Summoned, but made more than five seconds later: refused.
    press(&mut c, &mut app, window_middle.0, window_middle.1);
    launcher_layer.destroy();
    launcher.destroy();
    look.roundtrip(&mut c).unwrap();
    c.summon(7);
    c.run_for(Duration::from_millis(5300));
    layer(
        &mut look,
        &mut c,
        "victi-launcher-late",
        (200, 100),
        Anchor::Top | Anchor::Left,
        KeyboardInteractivity::Exclusive,
        0x4040a0,
    );
    assert!(refused(&c, "victi-launcher-late").is_some());
    assert_eq!(typed(&mut c, &mut look, &mut app), (0, 2), "a stale summon");
}

/// A look's part (a widgets panel that may take the keyboard) and its
/// popup: a grab with the serial of a press 4.5 s old is dismissed; with a
/// fresh press on the panel it holds, the band shows on both outputs, and
/// a nested menu opened by a key of the grab inherits it; Escape ends the
/// grab and reaches no client; the popup cannot grab again with the
/// serial of a key typed into it. A panel that takes no keyboard never
/// grabs. A press on another surface of the same client ends a grab.
#[test]
fn a_looks_popup_grabs_only_with_a_fresh_press_on_its_parent() {
    let mut c = Compositor::start_shelled("look-keyboard-popup", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("1280x720,1280x720").unwrap();
    });
    let mut app = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = app.seat();
    app.window(&mut c, "editor", 0x303030);
    let end = c.hand(ROLE_LOOK, 3);
    let mut look = TestClient::from_stream(&mut c, end);
    let (seat, _lpointer, _lkeyboard) = look.seat();
    let (_widgets, widgets) = layer(
        &mut look,
        &mut c,
        "victi-widgets",
        (400, 100),
        Anchor::Top | Anchor::Left,
        KeyboardInteractivity::OnDemand,
        0x406040,
    );
    let done = |look: &TestClient,
                popup: &wayland_protocols::xdg::shell::client::xdg_popup::XdgPopup| {
        look.state.has(&format!("popup-done {}", pid(popup)))
    };

    // A grab long after the press (4.5 s): a menu that opens itself later.
    let old = press(&mut c, &mut look, 50.0, 50.0);
    c.run_for(Duration::from_millis(4500));
    let positioner = look.positioner((160, 120), (20, 90, 1, 1));
    let stale = look.popup(&mut c, None, &positioner, 0xa0a000, |p| {
        widgets.get_popup(p);
        p.grab(&seat, old);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(done(&look, &stale.popup), "{:?}", look.state.log);
    assert!(
        !look
            .state
            .has(&format!("keyboard-enter {}", pid(&stale.surface)))
    );
    // A dismissed popup goes, as a client does with one.
    stale.popup.destroy();
    stale.xdg.destroy();
    stale.surface.destroy();
    look.roundtrip(&mut c).unwrap();

    // A fresh press: the grab holds, the keys are the popup's, the band is
    // on both outputs.
    let fresh = press(&mut c, &mut look, 50.0, 50.0);
    let menu = look.popup(&mut c, None, &positioner, 0xa0a000, |p| {
        widgets.get_popup(p);
        p.grab(&seat, fresh);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(!done(&look, &menu.popup), "{:?}", look.state.log);
    assert!(
        look.state
            .has(&format!("keyboard-enter {}", pid(&menu.surface))),
        "{:?}",
        look.state.log
    );
    let before = (keys(&look, KEY_A), keys(&app, KEY_A));
    c.state.key(KEY_A, true);
    look.roundtrip(&mut c).unwrap();
    // The serial of the key's press, which the compositor knows as one of
    // this client's.
    let key_serial = look.state.input_serial;
    c.state.key(KEY_A, false);
    look.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert_eq!(
        (keys(&look, KEY_A), keys(&app, KEY_A)),
        (before.0 + 2, before.1)
    );
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| *b), "{bands:?}");

    // A nested menu opened by that key: it inherits the grab.
    let sub_positioner = look.positioner((120, 80), (150, 10, 1, 1));
    let submenu = look.popup(&mut c, Some(&menu.xdg), &sub_positioner, 0x00a0a0, |p| {
        p.grab(&seat, key_serial);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(!done(&look, &submenu.popup), "{:?}", look.state.log);

    // Escape: the grab and its popups end, no client hears it.
    let esc = (keys(&look, KEY_ESC), keys(&app, KEY_ESC));
    c.state.tap(KEY_ESC);
    look.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert!(done(&look, &menu.popup) && done(&look, &submenu.popup));
    assert_eq!((keys(&look, KEY_ESC), keys(&app, KEY_ESC)), esc);
    let before = (keys(&look, KEY_A), keys(&app, KEY_A));
    c.state.tap(KEY_A);
    look.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert_eq!(
        (keys(&look, KEY_A), keys(&app, KEY_A)),
        (before.0, before.1 + 2),
        "the window has the keys again"
    );
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| !*b), "{bands:?}");

    // The popup grabs again with the serial of the key typed into it:
    // dismissed.
    let again = look.popup(&mut c, None, &positioner, 0xa0a000, |p| {
        widgets.get_popup(p);
        p.grab(&seat, key_serial);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(done(&look, &again.popup), "{:?}", look.state.log);

    // A panel that takes no keyboard: its popup never grabs.
    let (_bar, bar) = layer(
        &mut look,
        &mut c,
        "victi-bar",
        (400, 40),
        Anchor::Bottom | Anchor::Left,
        KeyboardInteractivity::None,
        0x202020,
    );
    let bar_press = press(&mut c, &mut look, 50.0, 700.0);
    let bar_positioner = look.positioner((160, 120), (20, 0, 1, 1));
    let bar_menu = look.popup(&mut c, None, &bar_positioner, 0xa0a000, |p| {
        bar.get_popup(p);
        p.grab(&seat, bar_press);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(done(&look, &bar_menu.popup), "{:?}", look.state.log);
    bar_menu.popup.destroy();
    bar_menu.xdg.destroy();
    bar_menu.surface.destroy();
    look.roundtrip(&mut c).unwrap();

    // A press on another surface of the same client (its bar) ends a grab,
    // as one on another client's does. (The menus dismissed above still
    // cover the panel's left end.)
    let fresh = press(&mut c, &mut look, 300.0, 50.0);
    let menu = look.popup(&mut c, None, &positioner, 0xa0a000, |p| {
        widgets.get_popup(p);
        p.grab(&seat, fresh);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(!done(&look, &menu.popup), "{:?}", look.state.log);
    press(&mut c, &mut look, 50.0, 700.0);
    look.roundtrip(&mut c).unwrap();
    assert!(done(&look, &menu.popup), "{:?}", look.state.log);
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| !*b), "{bands:?}");
}

/// The debug state of the layer surface `namespace`, if there is one.
fn layer_state(c: &Compositor, namespace: &str) -> Option<serde_json::Value> {
    c.state.debug_state()["layers"]
        .as_array()
        .and_then(|l| l.iter().find(|l| l["namespace"] == namespace).cloned())
}

/// A shell look's process (its token and its run folder in its
/// environment), a program the person approved as one: its exclusive
/// launcher waits for the person, and takes the keyboard once they press
/// one of the window manager's key bindings (a shell look opens its
/// launcher from its bindings, through a program of its own), with the band
/// on. The same binding gives a look's part's overlay nothing: a part has
/// the keyboard only after a press on it or the shell's summon.
#[test]
fn a_shell_looks_launcher_takes_the_keyboard_after_a_binding_and_a_part_does_not() {
    use limen_protocols::window_management::client::limen_seat_v1;

    use crate::support::wm::{Tag, WmKeyBinding};
    const KEY_LEFTMETA: u32 = 125;
    let mut c = Compositor::start_shelled("shell-look-keyboard", |_| {});
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("editor", qh, (0, 0, 400, 300));
        if let Some(index) = wm.window_index("editor") {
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
    c.spawn_client(&["--window", "editor=303030"]);
    c.wait_for_windows(&["editor"]);
    let run = c.runtime_dir().to_str().unwrap().to_owned();
    let overlay = |namespace: &'static str, colour: &'static str| -> Vec<String> {
        [
            "--layer",
            &format!("{namespace}={colour}"),
            "--layer-layer",
            "overlay",
            "--layer-keyboard",
            "exclusive",
            "--layer-size",
            "400x300",
            "--duration",
            "30",
        ]
        .map(str::to_owned)
        .to_vec()
    };
    let launcher = overlay("vlauncher", "#0000ff");
    let look_env = [("VICTI_LOOK_TOKEN", "t1"), ("VICTI_LOOK_DIR", run.as_str())];
    let launcher_index = c.spawn_client_env(
        &launcher.iter().map(String::as_str).collect::<Vec<_>>(),
        &look_env,
    );
    let part = overlay("vpart", "#00ff00");
    let part_index = c.spawn_client_handed(
        ROLE_LOOK,
        5,
        &part.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    c.run_until("both overlays", |c| {
        ["vlauncher", "vpart"]
            .iter()
            .all(|n| layer_state(c, n).is_some_and(|l| l["mapped"] == true))
    });
    c.settle();
    for n in ["vlauncher", "vpart"] {
        let l = layer_state(&c, n).unwrap();
        assert_eq!(l["client"], "held", "{n}: {l}");
        assert!(
            l["focused"] != true && !l["exclusive_refused"].is_null(),
            "{n}: {l}"
        );
    }
    assert!(!c.state.keyboard_sign());

    // The person presses the binding: the shell look's launcher has the
    // keys, the part's overlay not; the band shows.
    c.state.key(KEY_LEFTMETA, true);
    c.state.tap(KEY_A);
    c.state.key(KEY_LEFTMETA, false);
    c.run_until("the binding", |c| {
        c.wm(wm)
            .state
            .key_bindings
            .first()
            .is_some_and(|b| b.pressed == 1)
    });
    c.settle();
    let l = layer_state(&c, "vlauncher").unwrap();
    assert!(
        l["focused"] == true && l["exclusive_refused"].is_null(),
        "{l}"
    );
    let l = layer_state(&c, "vpart").unwrap();
    assert!(
        l["focused"] != true && !l["exclusive_refused"].is_null(),
        "{l}"
    );
    assert!(
        c.state.keyboard_sign(),
        "the band while a shell look has the keys"
    );

    // What has the keys hands them on within the look: the person presses
    // the launcher and waits past every window of the press and the
    // binding; a menu the look opens meanwhile has the keys, the part's
    // overlay gone.
    c.client(part_index).terminate();
    c.run_until("the part's overlay to go", |c| {
        layer_state(c, "vpart").is_none()
    });
    let frame = c.frame();
    c.state
        .pointer_to(f64::from(frame.width / 2), f64::from(frame.height / 2));
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    let past =
        std::time::Instant::now() + limen::input::rights::SUMMON_LASTS + Duration::from_millis(500);
    while std::time::Instant::now() < past {
        c.dispatch(Duration::from_millis(100));
    }
    let menu = overlay("vmenu", "#ff00ff");
    let menu_index = c.spawn_client_env(
        &menu.iter().map(String::as_str).collect::<Vec<_>>(),
        &look_env,
    );
    c.run_until("the look's menu", |c| {
        layer_state(c, "vmenu").is_some_and(|l| l["mapped"] == true)
    });
    c.settle();
    let l = layer_state(&c, "vmenu").unwrap();
    assert!(
        l["focused"] == true && l["exclusive_refused"].is_null(),
        "the look's menu, opened while its launcher had the keys: {l}"
    );

    // Escape: the person turned away; the look's next surface gets nothing.
    c.state.tap(KEY_ESC);
    c.client(launcher_index).terminate();
    c.client(menu_index).terminate();
    c.run_until("the launcher and the menu to go", |c| {
        layer_state(c, "vlauncher").is_none() && layer_state(c, "vmenu").is_none()
    });
    let again = overlay("vagain", "#ffff00");
    c.spawn_client_env(
        &again.iter().map(String::as_str).collect::<Vec<_>>(),
        &look_env,
    );
    c.run_until("the look's next surface", |c| {
        layer_state(c, "vagain").is_some_and(|l| l["mapped"] == true)
    });
    c.settle();
    let l = layer_state(&c, "vagain").unwrap();
    assert!(
        l["focused"] != true && !l["exclusive_refused"].is_null(),
        "a shell look's surface after Escape: {l}"
    );
}

/// A look's scene the shell handed in as one of a look from the system's
/// looks folder (`ROLE_SYSTEM_LOOK`: VictiDE's built-in looks) is held to
/// the same rule as any look's: unpressed and unsummoned its launcher gets
/// no key, a summon of another scene gives it none, its popup grabs only
/// with a fresh press on its parent, a press on a window takes the keys
/// back. Only the band differs: none on either output while it has the
/// keys, by an exclusive surface or a popup grab. A look's handed in plainly
/// (an installed one), a plugin's program and a look's own program (its
/// token in the environment) show it, whatever they call their surfaces.
#[test]
fn a_system_looks_scene_holds_the_keys_without_the_band_and_no_other_does() {
    let mut c = Compositor::start_shelled("look-keyboard-system", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("1280x720,1280x720").unwrap();
    });
    let mut app = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = app.seat();
    app.window(&mut c, "editor", 0x303030);
    let g = c.window_geometry("editor");
    let window_middle = (
        f64::from(g.loc.x + g.size.w / 2),
        f64::from(g.loc.y + g.size.h / 2),
    );
    let typed = |c: &mut Compositor, look: &mut TestClient, app: &mut TestClient| {
        let before = (keys(look, KEY_A), keys(app, KEY_A));
        c.state.tap(KEY_A);
        look.roundtrip(c).unwrap();
        app.roundtrip(c).unwrap();
        (keys(look, KEY_A) - before.0, keys(app, KEY_A) - before.1)
    };

    // ── the system's look ──
    let end = c.hand(ROLE_SYSTEM_LOOK, 7);
    let mut look = TestClient::from_stream(&mut c, end);
    let (seat, _lpointer, _lkeyboard) = look.seat();
    let (launcher, launcher_layer) = layer(
        &mut look,
        &mut c,
        "victi-launcher",
        (200, 100),
        Anchor::Top | Anchor::Left,
        KeyboardInteractivity::Exclusive,
        0x4040a0,
    );
    let state = layer_state(&c, "victi-launcher").unwrap();
    assert!(
        state["client"] == "held" && state["system_look"] == true,
        "{state}"
    );
    assert_eq!(
        refused(&c, "victi-launcher").as_deref(),
        Some("a look's or a plugin's, and the person did not just press or open it")
    );
    assert_eq!(typed(&mut c, &mut look, &mut app), (0, 2), "unpressed");
    c.summon(8);
    assert_eq!(
        typed(&mut c, &mut look, &mut app),
        (0, 2),
        "another's summon"
    );
    c.summon(7);
    look.roundtrip(&mut c).unwrap();
    assert!(
        look.state
            .has(&format!("keyboard-enter {}", pid(&launcher))),
        "{:?}",
        look.state.log
    );
    assert_eq!(typed(&mut c, &mut look, &mut app), (2, 0), "summoned");
    assert!(!c.state.keyboard_sign(), "no band for the system's look");
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| !*b), "{bands:?}");
    // A press on the window: the keys are the window's again.
    press(&mut c, &mut app, window_middle.0, window_middle.1);
    assert_eq!(
        typed(&mut c, &mut look, &mut app),
        (0, 2),
        "pressed elsewhere"
    );
    launcher_layer.destroy();
    launcher.destroy();
    look.roundtrip(&mut c).unwrap();

    // Its widgets' popup: a grab only with a fresh press on the panel; then
    // the popup has the keys, with no band; Escape ends it.
    let (_widgets, widgets) = layer(
        &mut look,
        &mut c,
        "victi-widgets",
        (400, 100),
        Anchor::Top | Anchor::Left,
        KeyboardInteractivity::OnDemand,
        0x406040,
    );
    let done = |look: &TestClient,
                popup: &wayland_protocols::xdg::shell::client::xdg_popup::XdgPopup| {
        look.state.has(&format!("popup-done {}", pid(popup)))
    };
    let old = press(&mut c, &mut look, 50.0, 50.0);
    c.run_for(Duration::from_millis(4500));
    let positioner = look.positioner((160, 120), (20, 90, 1, 1));
    let stale = look.popup(&mut c, None, &positioner, 0xa0a000, |p| {
        widgets.get_popup(p);
        p.grab(&seat, old);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(
        done(&look, &stale.popup),
        "a stale press: {:?}",
        look.state.log
    );
    stale.popup.destroy();
    stale.xdg.destroy();
    stale.surface.destroy();
    look.roundtrip(&mut c).unwrap();
    let fresh = press(&mut c, &mut look, 50.0, 50.0);
    let menu = look.popup(&mut c, None, &positioner, 0xa0a000, |p| {
        widgets.get_popup(p);
        p.grab(&seat, fresh);
    });
    look.roundtrip(&mut c).unwrap();
    assert!(!done(&look, &menu.popup), "{:?}", look.state.log);
    assert_eq!(
        typed(&mut c, &mut look, &mut app),
        (2, 0),
        "the popup's grab"
    );
    assert!(!c.state.keyboard_sign());
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| !*b), "{bands:?}");
    c.state.tap(KEY_ESC);
    look.roundtrip(&mut c).unwrap();
    assert!(done(&look, &menu.popup));
    assert_eq!(typed(&mut c, &mut look, &mut app), (0, 2), "after Escape");
    drop(look);
    c.settle();

    // ── an installed look's, handed in plainly: the band ──
    let end = c.hand(ROLE_LOOK, 9);
    let mut installed = TestClient::from_stream(&mut c, end);
    let (_iseat, _ipointer, _ikeyboard) = installed.seat();
    let (_ilauncher, ilayer) = layer(
        &mut installed,
        &mut c,
        "victi-launcher",
        (200, 100),
        Anchor::Top | Anchor::Left,
        KeyboardInteractivity::Exclusive,
        0x4040a0,
    );
    c.summon(9);
    installed.roundtrip(&mut c).unwrap();
    assert_eq!(
        typed(&mut c, &mut installed, &mut app),
        (2, 0),
        "an installed look's, summoned"
    );
    let bands = band_on_every_output(&mut c);
    assert!(
        bands.iter().all(|(_, b)| *b),
        "an installed look's: {bands:?}"
    );
    ilayer.destroy();
    installed.roundtrip(&mut c).unwrap();
    press(&mut c, &mut app, window_middle.0, window_middle.1);
    let bands = band_on_every_output(&mut c);
    assert!(bands.iter().all(|(_, b)| !*b), "{bands:?}");

    // ── a plugin's program and a look's own program, pressed: the band ──
    for (what, env) in [
        ("a plugin's", ("VICTI_PLUGIN_ID", "e2e-plugin")),
        ("a look's program", ("VICTI_LOOK_TOKEN", "e2e")),
    ] {
        let index = c.spawn_client_env(
            &[
                "--layer",
                "victi-launcher=#ff00ff",
                "--layer-layer",
                "overlay",
                "--layer-keyboard",
                "exclusive",
                "--layer-size",
                "400x300",
                "--duration",
                "30",
            ],
            &[env],
        );
        c.run_until(&format!("{what} overlay"), |c| {
            layer_state(c, "victi-launcher").is_some_and(|l| l["mapped"] == true)
        });
        c.settle();
        let l = layer_state(&c, "victi-launcher").unwrap();
        assert!(
            l["client"] == "held" && l["system_look"] == false,
            "{what}: {l}"
        );
        assert!(l["focused"] != true, "{what}, unpressed: {l}");
        let r = &l["rect"];
        let at = |i: usize| r[i].as_f64().unwrap_or_else(|| panic!("{what}: {l}"));
        c.state.pointer_to(at(0) + at(2) / 2.0, at(1) + at(3) / 2.0);
        c.state.button(BTN_LEFT, true);
        c.state.button(BTN_LEFT, false);
        c.run_until(&format!("{what} overlay to have the keys"), |c| {
            layer_state(c, "victi-launcher").is_some_and(|l| l["focused"] == true)
        });
        assert!(c.state.keyboard_sign(), "{what}: the band");
        let bands = band_on_every_output(&mut c);
        assert!(bands.iter().all(|(_, b)| *b), "{what}: {bands:?}");
        c.client(index).terminate();
        c.run_until(&format!("{what} overlay to go"), |c| {
            layer_state(c, "victi-launcher").is_none()
        });
        c.settle();
        assert!(!c.state.keyboard_sign(), "{what} gone: no band");
    }
}
