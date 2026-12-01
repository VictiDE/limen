//! Popups: placement against the constraint rectangle (flip, slide),
//! grabs with keyboard focus, nested popups, dismissal by a press outside,
//! reposition, popups of layer surfaces.

use limen::backend::TestInput;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, protocol::wl_surface::WlSurface};
use wayland_protocols::xdg::shell::client::{
    xdg_popup::XdgPopup,
    xdg_positioner::{Anchor, ConstraintAdjustment, Gravity, XdgPositioner},
    xdg_surface::XdgSurface,
    xdg_wm_base::XdgWmBase,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor as LayerAnchor, ZwlrLayerSurfaceV1},
};

use crate::{
    client::{ClientState, TestClient, pid},
    harness::{Compositor, assert_pixel},
    rgb,
};

const BTN_LEFT: u32 = 0x110;
const KEY_A: u32 = 30;

/// A popup of `parent` (or of nothing yet, for a layer surface to adopt),
/// configured, acked and drawn in `rgb_colour`.
pub struct Popup {
    pub surface: WlSurface,
    pub xdg: XdgSurface,
    pub popup: XdgPopup,
}

impl TestClient {
    /// Creates a popup; `before_commit` runs before the initial commit (a
    /// grab, `get_popup` of a layer surface).
    pub fn popup(
        &mut self,
        c: &mut Compositor,
        parent: Option<&XdgSurface>,
        positioner: &XdgPositioner,
        colour: u32,
        before_commit: impl FnOnce(&XdgPopup),
    ) -> Popup {
        let wm_base: XdgWmBase = self.bind(6);
        let surface = self.surface();
        let xdg = wm_base.get_xdg_surface(&surface, &self.qh, ());
        let popup = xdg.get_popup(parent, positioner, &self.qh, ());
        before_commit(&popup);
        surface.commit();
        let id = popup.id();
        self.pump_until(c, "the popup's configure", |s, _| {
            s.configure.contains_key(&id)
        });
        self.ack(&xdg);
        let (w, h) = {
            let c = &self.state.configure[&id];
            (c[2], c[3])
        };
        let buffer = self.solid(w, h, colour);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        self.roundtrip(c).unwrap();
        c.settle();
        Popup {
            surface,
            xdg,
            popup,
        }
    }

    /// x, y, width, height of a popup's last configure.
    pub fn popup_configure(&self, popup: &XdgPopup) -> [i32; 4] {
        let c = &self.state.configure[&popup.id()];
        [c[0], c[1], c[2], c[3]]
    }
}

/// Near the bottom of the usable area a popup that may flip opens upwards,
/// so it does not cover the bar's exclusive zone; at the right edge one that
/// may slide moves left to stay on the screen.
#[test]
fn popups_stay_in_the_usable_area() {
    let mut c = Compositor::start_fallback("popup-constraints");
    c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "bottom,left,right",
        "--layer-size",
        "0x100",
        "--layer-exclusive",
        "100",
    ]);
    c.run_until("the bar's exclusive zone", |c| {
        c.state.scene.usable_area().size.h == 620
    });
    let mut client = TestClient::connect(&mut c);
    let window = client.window(&mut c, "menus", 0x303030);
    let g = c.window_geometry("menus");
    let usable = c.state.scene.usable_area();
    assert!(
        g.loc.y + g.size.h <= usable.loc.y + usable.size.h,
        "{g:?} {usable:?}"
    );

    // Anchored 20 px above the window's bottom edge, 300 tall, may flip.
    let positioner = client.positioner((200, 300), (10, g.size.h - 20, 1, 1));
    positioner.set_anchor(Anchor::BottomLeft);
    positioner.set_gravity(Gravity::BottomRight);
    positioner.set_constraint_adjustment(ConstraintAdjustment::FlipY);
    let flipped = client.popup(&mut c, Some(&window.xdg), &positioner, 0xff0000, |_| {});
    let [x, y, w, h] = client.popup_configure(&flipped.popup);
    assert_eq!((x, w, h), (10, 200, 300));
    assert_eq!(y, g.size.h - 20 - 300, "the popup did not flip upwards");

    // Anchored 10 px left of the right edge, may slide.
    let positioner = client.positioner((200, 100), (g.size.w - 10, 10, 1, 1));
    positioner.set_anchor(Anchor::TopRight);
    positioner.set_gravity(Gravity::BottomRight);
    positioner.set_constraint_adjustment(ConstraintAdjustment::SlideX);
    let slid = client.popup(&mut c, Some(&window.xdg), &positioner, 0x0000ff, |_| {});
    let [x, y, _, _] = client.popup_configure(&slid.popup);
    let right = usable.loc.x + usable.size.w;
    assert_eq!(
        g.loc.x + x + 200,
        right,
        "the popup did not slide to the edge"
    );
    assert_eq!(y, 10);

    // Both are drawn where they were put.
    let frame = c.frame();
    c.save(&frame, "frame");
    let (fx, fy) = (g.loc.x + 10 + 100, g.loc.y + g.size.h - 20 - 150);
    assert_pixel(&frame, fx as u32, fy as u32, rgb(0xff0000), 1);
    let (sx, sy) = (right - 100, g.loc.y + 60);
    assert_pixel(&frame, sx as u32, sy as u32, rgb(0x0000ff), 1);
}

/// A grabbing popup gets the keyboard; a nested popup grabs on top of it;
/// a press outside the client dismisses both, innermost first, and the
/// keyboard goes back to the window.
#[test]
fn grabs_nested_popups_and_dismissal() {
    let mut c = Compositor::start_fallback("popup-grab");
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "grabby", 0x303030);
    let g = c.window_geometry("grabby");
    // The fallback placement focuses the newest window.
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("keyboard-enter {}", pid(&window.surface)))
    );

    // A press on the window opens a menu with a grab.
    c.state
        .pointer_to(f64::from(g.loc.x + 50), f64::from(g.loc.y + 50));
    c.state.button(BTN_LEFT, true);
    client.roundtrip(&mut c).unwrap();
    let serial = client.state.input_serial;
    let positioner = client.positioner((150, 200), (50, 50, 1, 1));
    positioner.set_anchor(Anchor::BottomRight);
    positioner.set_gravity(Gravity::BottomRight);
    let menu = client.popup(&mut c, Some(&window.xdg), &positioner, 0xff0000, |p| {
        p.grab(&seat, serial)
    });
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("keyboard-enter {}", pid(&menu.surface))),
        "{:?}",
        client.state.log
    );
    c.state.tap(KEY_A);
    client.roundtrip(&mut c).unwrap();

    // A press in the menu opens a submenu with a grab.
    let (mx, my) = (g.loc.x + 50 + 75, g.loc.y + 50 + 20);
    c.state.pointer_to(f64::from(mx), f64::from(my));
    c.state.button(BTN_LEFT, true);
    client.roundtrip(&mut c).unwrap();
    let serial = client.state.input_serial;
    let positioner = client.positioner((120, 80), (150, 20, 1, 1));
    positioner.set_anchor(Anchor::TopRight);
    positioner.set_gravity(Gravity::BottomRight);
    let submenu = client.popup(&mut c, Some(&menu.xdg), &positioner, 0x00ff00, |p| {
        p.grab(&seat, serial)
    });
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("keyboard-enter {}", pid(&submenu.surface))),
        "{:?}",
        client.state.log
    );
    // The submenu is drawn next to the menu, relative to it.
    let frame = c.frame();
    c.save(&frame, "nested");
    let (sx, sy) = (g.loc.x + 50 + 150 + 60, g.loc.y + 50 + 20 + 40);
    assert_pixel(&frame, sx as u32, sy as u32, rgb(0x00ff00), 1);

    // A press where no surface is: both popups are done.
    c.state.pointer_to(2.0, 2.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    let done: Vec<String> = client.state.with_prefix("popup-done");
    assert_eq!(
        done,
        [
            format!("popup-done {}", pid(&submenu.popup)),
            format!("popup-done {}", pid(&menu.popup))
        ],
        "{:?}",
        client.state.log
    );
    // The keyboard is back with the window.
    let enters = client.state.with_prefix("keyboard-enter");
    assert_eq!(
        enters.last().unwrap(),
        &format!("keyboard-enter {}", pid(&window.surface)),
        "{:?}",
        client.state.log
    );
}

/// A submenu that grabs with the serial of the press that opened its menu
/// (a submenu opened by a rest of the pointer, with no press of its own:
/// what scaena does for a panel's submenu where limen says it takes nested
/// popups). It gets the keyboard and the grab holds; when it goes, the
/// menu has the keyboard again under the same grab. Before, setting the
/// pointer's grab after the keyboard's let the parent's pointer grab, as it
/// was replaced, let go of the new keyboard grab of the same serial: the
/// chain stayed open with no grab at all.
#[test]
fn a_nested_grab_with_its_menus_serial_keeps_the_keyboard() {
    let mut c = Compositor::start_fallback("popup-same-serial");
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "hovery", 0x303030);
    let g = c.window_geometry("hovery");
    client.roundtrip(&mut c).unwrap();

    c.state
        .pointer_to(f64::from(g.loc.x + 50), f64::from(g.loc.y + 50));
    c.state.button(BTN_LEFT, true);
    client.roundtrip(&mut c).unwrap();
    let serial = client.state.input_serial;
    let positioner = client.positioner((150, 200), (50, 50, 1, 1));
    positioner.set_anchor(Anchor::BottomRight);
    positioner.set_gravity(Gravity::BottomRight);
    let menu = client.popup(&mut c, Some(&window.xdg), &positioner, 0xff0000, |p| {
        p.grab(&seat, serial)
    });
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    let (grabbed, popup, consistent, _) = keyboard_state(&c);
    assert!(
        grabbed && popup && consistent,
        "the menu: {:?}",
        client.state.log
    );

    // The pointer rests on the menu; the submenu opens with the same serial.
    c.state
        .pointer_to(f64::from(g.loc.x + 50 + 75), f64::from(g.loc.y + 50 + 20));
    client.roundtrip(&mut c).unwrap();
    let positioner = client.positioner((120, 80), (150, 20, 1, 1));
    positioner.set_anchor(Anchor::TopRight);
    positioner.set_gravity(Gravity::BottomRight);
    let submenu = client.popup(&mut c, Some(&menu.xdg), &positioner, 0x00ff00, |p| {
        p.grab(&seat, serial)
    });
    client.roundtrip(&mut c).unwrap();
    assert!(
        !client
            .state
            .has(&format!("popup-done {}", pid(&submenu.popup))),
        "{:?}",
        client.state.log
    );
    assert_eq!(
        client.state.with_prefix("keyboard-enter").last().unwrap(),
        &format!("keyboard-enter {}", pid(&submenu.surface)),
        "{:?}",
        client.state.log
    );
    let (grabbed, popup, consistent, _) = keyboard_state(&c);
    assert!(
        grabbed && popup && consistent,
        "the submenu's grab: grabbed {grabbed}, popup {popup}, consistent {consistent}"
    );

    // The submenu goes: the menu has the keyboard, still grabbed.
    submenu.popup.destroy();
    submenu.xdg.destroy();
    submenu.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    c.state.tap(KEY_A);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        client.state.with_prefix("keyboard-enter").last().unwrap(),
        &format!("keyboard-enter {}", pid(&menu.surface)),
        "{:?}",
        client.state.log
    );
    let (grabbed, popup, consistent, _) = keyboard_state(&c);
    assert!(
        grabbed && popup && consistent,
        "the menu again: grabbed {grabbed}, popup {popup}"
    );
}

/// A grab with a serial that matches no press is refused: the popup is
/// dismissed at once.
#[test]
fn a_grab_without_a_press_is_dismissed() {
    let mut c = Compositor::start_fallback("popup-bad-grab");
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "stale", 0x303030);
    let positioner = client.positioner((100, 100), (10, 10, 1, 1));
    let menu = client.popup(&mut c, Some(&window.xdg), &positioner, 0xff0000, |p| {
        p.grab(&seat, 12345)
    });
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("popup-done {}", pid(&menu.popup))),
        "{:?}",
        client.state.log
    );
}

/// `reposition` places the popup again and says so with its token.
#[test]
fn reposition_moves_the_popup() {
    let mut c = Compositor::start_fallback("popup-reposition");
    let mut client = TestClient::connect(&mut c);
    let window = client.window(&mut c, "moving", 0x303030);
    let positioner = client.positioner((100, 100), (10, 10, 1, 1));
    positioner.set_anchor(Anchor::BottomRight);
    positioner.set_gravity(Gravity::BottomRight);
    let menu = client.popup(&mut c, Some(&window.xdg), &positioner, 0xff0000, |_| {});
    assert_eq!(client.popup_configure(&menu.popup), [11, 11, 100, 100]);
    let positioner = client.positioner((120, 60), (200, 100, 1, 1));
    positioner.set_anchor(Anchor::BottomRight);
    positioner.set_gravity(Gravity::BottomRight);
    menu.popup.reposition(&positioner, 7);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("popup-repositioned {} 7", pid(&menu.popup))),
        "{:?}",
        client.state.log
    );
    assert_eq!(client.popup_configure(&menu.popup), [201, 101, 120, 60]);
}

/// A layer surface's popup (`get_popup`) is placed relative to the layer
/// surface, kept on the output, and drawn above it.
#[test]
fn layer_surfaces_have_popups() {
    let mut c = Compositor::start_fallback("popup-layer");
    let mut client = TestClient::connect(&mut c);
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let bar_surface = client.surface();
    let bar = shell.get_layer_surface(&bar_surface, None, Layer::Top, "bar".into(), &client.qh, ());
    bar.set_anchor(LayerAnchor::Top | LayerAnchor::Left | LayerAnchor::Right);
    bar.set_size(0, 40);
    bar.set_exclusive_zone(40);
    bar_surface.commit();
    let id = bar.id();
    client.pump_until(&mut c, "the bar's configure", |s, _| {
        s.values
            .contains_key(&format!("layer-configure {}", id.protocol_id()))
    });
    let serial: u32 = client.state.values[&format!("layer-configure {}", id.protocol_id())]
        .parse()
        .unwrap();
    bar.ack_configure(serial);
    let buffer = client.solid(1280, 40, 0x202020);
    bar_surface.attach(Some(&buffer), 0, 0);
    bar_surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();

    // A menu under the right end of the bar: it slides back onto the output.
    let positioner = client.positioner((300, 200), (1250, 30, 20, 10));
    positioner.set_anchor(Anchor::BottomLeft);
    positioner.set_gravity(Gravity::BottomRight);
    positioner.set_constraint_adjustment(ConstraintAdjustment::SlideX);
    let menu = client.popup(&mut c, None, &positioner, 0xffff00, |p| bar.get_popup(p));
    assert_eq!(client.popup_configure(&menu.popup), [980, 40, 300, 200]);
    let frame = c.frame();
    c.save(&frame, "frame");
    assert_pixel(&frame, 1100, 140, rgb(0xffff00), 1);
    assert_pixel(
        &frame,
        900,
        140,
        limen::state::DEFAULT_BACKGROUND.to_array(),
        1,
    );
}

/// A layer surface's input region decides where it takes the pointer: a
/// transparent overlay over the whole output that takes input only in a
/// corner lets the pointer and clicks elsewhere through to the window
/// below.
#[test]
fn layer_input_regions_let_clicks_through() {
    let mut c = Compositor::start_fallback("layer-input-region");
    let mut client = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "below", 0x3060c0);
    let g = c.window_geometry("below");
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let surface = client.surface();
    let layer = shell.get_layer_surface(
        &surface,
        None,
        Layer::Overlay,
        "panel".into(),
        &client.qh,
        (),
    );
    layer.set_anchor(
        LayerAnchor::Top | LayerAnchor::Left | LayerAnchor::Right | LayerAnchor::Bottom,
    );
    surface.commit();
    let id = layer.id();
    client.pump_until(&mut c, "the layer's configure", |s, _| {
        s.values
            .contains_key(&format!("layer-configure {}", id.protocol_id()))
    });
    let serial: u32 = client.state.values[&format!("layer-configure {}", id.protocol_id())]
        .parse()
        .unwrap();
    layer.ack_configure(serial);
    let buffer = client.buffer(1280, 720, |_, _| [0, 0, 0, 0]);
    surface.set_input_region(Some(&client.region(&[(1080, 0, 200, 200)])));
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();

    // Over the window, outside the panel's region: the window.
    let (x, y) = (g.loc.x + 40, g.loc.y + 30);
    c.state.pointer_to(f64::from(x), f64::from(y));
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("pointer-enter {} 40 30", pid(&window.surface)))
            && client.state.has("button 272 released"),
        "the panel took the click: {:?}",
        client.state.log
    );
    // In the region: the panel.
    c.state.pointer_to(1100.0, 50.0);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("pointer-enter {} 1100 50", pid(&surface))),
        "{:?}",
        client.state.log
    );
}

/// A press on `window` at (5, 5) of its geometry, and a popup of it that
/// grabs with that press; the button is let go after.
pub fn grabbing_popup(
    client: &mut TestClient,
    c: &mut Compositor,
    app_id: &str,
    window: &XdgSurface,
    seat: &wayland_client::protocol::wl_seat::WlSeat,
) -> Popup {
    let g = c.window_geometry(app_id);
    c.state
        .pointer_to(f64::from(g.loc.x + 5), f64::from(g.loc.y + 5));
    c.state.button(BTN_LEFT, true);
    client.roundtrip(c).unwrap();
    let serial = client.state.input_serial;
    let positioner = client.positioner((100, 40), (5, 5, 1, 1));
    let popup = client.popup(c, Some(window), &positioner, 0xff0000, |p| {
        p.grab(seat, serial)
    });
    c.state.button(BTN_LEFT, false);
    client.roundtrip(c).unwrap();
    assert!(
        client
            .state
            .has(&format!("keyboard-enter {}", pid(&popup.surface))),
        "the popup did not get the keyboard: {:?}",
        client.state.log
    );
    popup
}

/// The keyboard as limen's debug state has it: grabbed, a popup has it,
/// the grab invariant holds, and the windows `focused` is true for.
pub fn keyboard_state(c: &Compositor) -> (bool, bool, bool, Vec<String>) {
    let state = c.state.debug_state();
    let k = &state["keyboard"];
    let focused = state["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|w| w["focused"] == true)
        .map(|w| w["app_id"].as_str().unwrap_or("?").to_string())
        .collect();
    (
        k["grabbed"] == true,
        k["popup"] == true,
        k["grab_consistent"] == true,
        focused,
    )
}

/// After a popup grab's popups went by `how`: the keyboard is not grabbed
/// any more, the invariant holds, `focus` has it (by the debug state), and
/// a key reaches `client` (the one that should have the keyboard).
fn assert_grab_ended(c: &mut Compositor, client: &mut TestClient, focus: &str, how: &str) {
    assert_grab_gone(c, how);
    assert_eq!(keyboard_state(c).3, vec![focus.to_string()], "after {how}");
    const KEY_A: u32 = 30;
    let before = client.state.with_prefix(&format!("key {KEY_A} ")).len();
    c.state.tap(KEY_A);
    client.roundtrip(c).unwrap();
    assert_eq!(
        client.state.with_prefix(&format!("key {KEY_A} ")).len(),
        before + 2,
        "after {how} the key did not reach {focus}"
    );
}

/// The keyboard is not grabbed after `how`, no popup has it, and the
/// grab invariant holds.
fn assert_grab_gone(c: &mut Compositor, how: &str) {
    c.run_until(&format!("the grab to end after {how}"), |c| {
        !keyboard_state(c).0
    });
    let (grabbed, popup, consistent, _) = keyboard_state(c);
    assert_eq!(
        (grabbed, popup, consistent),
        (false, false, true),
        "after {how}"
    );
}

/// A popup grab ends as soon as its popups are gone, whichever way they go,
/// and the keyboard goes back where it belongs: smithay noticed only at the
/// next key or button, so after a client closed its menu the keyboard stayed
/// grabbed by nothing (metator's window menu closed by Escape left
/// `keyboard.grabbed` true with no popup and no window focused).
#[test]
fn a_popup_grab_ends_with_its_popups() {
    let mut c = Compositor::start_fallback("popup-grab-ends");
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "owner", 0x303030);

    // The client destroys its popup (the menu closed by Escape).
    let popup = grabbing_popup(&mut client, &mut c, "owner", &window.xdg, &seat);
    assert_eq!(keyboard_state(&c), (true, true, true, vec!["owner".into()]));
    popup.popup.destroy();
    popup.xdg.destroy();
    popup.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    assert_grab_ended(
        &mut c,
        &mut client,
        "owner",
        "the client destroyed the popup",
    );

    // A nested popup goes first: the outer one keeps the grab and the
    // keyboard; then the outer one goes too.
    let outer = grabbing_popup(&mut client, &mut c, "owner", &window.xdg, &seat);
    let g = c.window_geometry("owner");
    c.state
        .pointer_to(f64::from(g.loc.x + 5 + 20), f64::from(g.loc.y + 5 + 20));
    c.state.button(BTN_LEFT, true);
    client.roundtrip(&mut c).unwrap();
    let serial = client.state.input_serial;
    let positioner = client.positioner((60, 30), (20, 20, 1, 1));
    let inner = client.popup(&mut c, Some(&outer.xdg), &positioner, 0x00ff00, |p| {
        p.grab(&seat, serial)
    });
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    inner.popup.destroy();
    inner.xdg.destroy();
    inner.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    c.run_until("the outer popup to have the keyboard", |c| {
        c.state
            .seat
            .get_keyboard()
            .and_then(|k| k.current_focus())
            .is_some_and(|f| {
                smithay::reexports::wayland_server::Resource::id(&f.0).protocol_id()
                    == pid(&outer.surface)
            })
    });
    assert_eq!(keyboard_state(&c), (true, true, true, vec!["owner".into()]));
    outer.popup.destroy();
    outer.xdg.destroy();
    outer.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    assert_grab_ended(
        &mut c,
        &mut client,
        "owner",
        "nested popups destroyed one by one",
    );

    // The parent unmaps (attaches no buffer).
    let _popup = grabbing_popup(&mut client, &mut c, "owner", &window.xdg, &seat);
    window.surface.attach(None, 0, 0);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    assert_grab_gone(&mut c, "the parent unmapped");

    // The client goes with its popup grabbing.
    let mut third = TestClient::connect(&mut c);
    let (third_seat, _tp, _tk) = third.seat();
    let third_window = third.window(&mut c, "third", 0x909090);
    let _popup = grabbing_popup(&mut third, &mut c, "third", &third_window.xdg, &third_seat);
    third.die();
    c.run_until("the third window to go", |c| {
        c.state
            .scene
            .toplevels()
            .all(|n| n.app_id().as_deref() != Some("third"))
    });
    assert_grab_gone(&mut c, "the client went");
}

/// One turn of the compositor's loop without the work after a dispatch
/// (where limen's own sweeps run): what a request left is what a debug
/// state read in the same turn sees.
fn turn_without_after_dispatch(c: &mut Compositor) {
    c.event_loop
        .dispatch(Some(std::time::Duration::from_millis(200)), &mut c.state)
        .expect("dispatching the event loop");
}

/// Found in a soak run: the grab ends in the handling of whatever ends its
/// last popup (the client destroying it, a press outside it), not at the end
/// of the dispatch: a state read in the same turn (the debug socket's,
/// whose requests are served in the same turn as the client's when a slow
/// frame holds the loop) never sees the keyboard grabbed by nothing, and the
/// invariant asserted after every dispatch is the one the state reports.
#[test]
fn a_popup_grab_ends_within_the_request_that_ends_it() {
    let mut c = Compositor::start_fallback("popup-grab-request");
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "owner", 0x303030);

    // The client destroys its popup: role first, then the surface.
    let popup = grabbing_popup(&mut client, &mut c, "owner", &window.xdg, &seat);
    assert_eq!(keyboard_state(&c), (true, true, true, vec!["owner".into()]));
    popup.popup.destroy();
    client.conn.flush().unwrap();
    turn_without_after_dispatch(&mut c);
    let (grabbed, on_popup, consistent, _) = keyboard_state(&c);
    assert_eq!(
        (grabbed, on_popup, consistent),
        (false, false, true),
        "in the turn the popup's role was destroyed"
    );
    popup.xdg.destroy();
    popup.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    assert_grab_ended(&mut c, &mut client, "owner", "the popup destroyed");

    // A client that goes: its objects die in any order, all in one turn.
    let mut other = TestClient::connect(&mut c);
    let (other_seat, _op, _ok) = other.seat();
    let other_window = other.window(&mut c, "other", 0x909090);
    let _popup = grabbing_popup(&mut other, &mut c, "other", &other_window.xdg, &other_seat);
    other.die();
    turn_without_after_dispatch(&mut c);
    assert!(keyboard_state(&c).2, "in the turn the client went");
    c.run_until("the other window to go", |c| {
        c.state
            .scene
            .toplevels()
            .all(|n| n.app_id().as_deref() != Some("other"))
    });

    // A press where no surface is dismisses the popup: the grab ends with
    // the press.
    let _popup = grabbing_popup(&mut client, &mut c, "owner", &window.xdg, &seat);
    c.state.pointer_to(2.0, 2.0);
    c.state.button(BTN_LEFT, true);
    let (grabbed, on_popup, consistent, _) = keyboard_state(&c);
    assert_eq!(
        (grabbed, on_popup, consistent),
        (false, false, true),
        "after the press, before the dispatch ended"
    );
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    assert_grab_gone(&mut c, "a press where no surface is");
}

/// The same when the output under a grabbing popup goes: the popup's window
/// moves to the other output and the keyboard ends up on a live surface.
#[test]
fn a_popup_grab_survives_nothing_when_its_output_goes() {
    let mut c = Compositor::start_with("popup-grab-output", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("1280x720,1280x720").unwrap();
    });
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "owner", 0x303030);
    let _popup = grabbing_popup(&mut client, &mut c, "owner", &window.xdg, &seat);
    let output = c
        .state
        .scene
        .output_for_rect({
            let g = c.window_geometry("owner");
            [
                f64::from(g.loc.x),
                f64::from(g.loc.y),
                f64::from(g.size.w),
                f64::from(g.size.h),
            ]
        })
        .unwrap()
        .name();
    c.state.headless_remove_output(&output).unwrap();
    client.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(100));
    client.roundtrip(&mut c).unwrap();
    let (grabbed, popup, consistent, focused) = keyboard_state(&c);
    assert!(consistent, "the grab outlived its popup");
    assert_eq!(focused, vec!["owner".to_string()]);
    assert_eq!(grabbed, popup, "grabbed {grabbed}, popup {popup}");
    // A key reaches the client, on the popup or the window.
    const KEY_A: u32 = 30;
    let before = client.state.with_prefix(&format!("key {KEY_A} ")).len();
    c.state.tap(KEY_A);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        client.state.with_prefix(&format!("key {KEY_A} ")).len(),
        before + 2
    );
}

/// An overlay layer surface with exclusive keyboard interactivity (the
/// session menu) of another client, mapped at a centred 400x300; returns
/// its surface.
fn exclusive_menu(client: &mut TestClient, c: &mut Compositor) -> WlSurface {
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::KeyboardInteractivity;
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let surface = client.surface();
    let layer = shell.get_layer_surface(
        &surface,
        None,
        Layer::Overlay,
        "session-menu".into(),
        &client.qh,
        (),
    );
    layer.set_size(400, 300);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    let key = format!("layer-configure {}", pid(&layer));
    client.pump_until(c, "the menu's configure", |s, _| {
        s.values.contains_key(&key)
    });
    let serial: u32 = client.state.values[&key].parse().unwrap();
    layer.ack_configure(serial);
    let buffer = client.solid(400, 300, 0x40a040);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip(c).unwrap();
    c.settle();
    // The layer object lives as long as the client.
    std::mem::forget(layer);
    surface
}

/// The real keyboard focus in limen's debug state: (the surface `focused`
/// is true for, whether a popup has the keyboard, whether it is grabbed).
fn debug_focus(c: &Compositor) -> (Vec<String>, bool, bool) {
    let state = c.state.debug_state();
    let mut focused = Vec::new();
    for (list, name) in [("windows", "app_id"), ("layers", "namespace")] {
        for item in state[list].as_array().into_iter().flatten() {
            if item["focused"] == true {
                focused.push(item[name].as_str().unwrap_or("?").to_string());
            }
        }
    }
    (
        focused,
        state["keyboard"]["popup"] == true,
        state["keyboard"]["grabbed"] == true,
    )
}

/// A popup grab of another client (the bar's
/// tooltip, opened under the pointer that had clicked the bar) took the
/// keyboard from the session menu, an overlay layer surface with exclusive
/// keyboard interactivity: keys went to the bar while the debug state said
/// the menu had them. Now a grab made while such a layer surface is mapped
/// is refused (`popup_done`), one made before it maps loses the keyboard
/// to it, and the debug state reports where keys really go.
#[test]
fn a_popup_grab_does_not_take_the_keyboard_from_an_exclusive_layer() {
    const KEY_A: u32 = 30;
    let mut c = Compositor::start_fallback("popup-exclusive-layer");
    let mut bar = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = bar.seat();
    let window = bar.window(&mut c, "bar", 0x303030);
    let g = c.window_geometry("bar");
    let mut menu_client = TestClient::connect(&mut c);
    let (_menu_seat, _menu_pointer, _menu_keyboard) = menu_client.seat();
    let open_grabbing_popup = |bar: &mut TestClient, c: &mut Compositor| {
        // Pressed at a corner of the window the menu does not cover.
        c.state
            .pointer_to(f64::from(g.loc.x + 5), f64::from(g.loc.y + 5));
        c.state.button(BTN_LEFT, true);
        bar.roundtrip(c).unwrap();
        let serial = bar.state.input_serial;
        let positioner = bar.positioner((100, 40), (5, 5, 1, 1));
        let popup = bar.popup(c, Some(&window.xdg), &positioner, 0xff0000, |p| {
            p.grab(&seat, serial)
        });
        c.state.button(BTN_LEFT, false);
        bar.roundtrip(c).unwrap();
        popup
    };
    let keys_to = |client: &TestClient| client.state.with_prefix(&format!("key {KEY_A} ")).len();

    // The menu first, then a grabbing popup: refused.
    let menu = exclusive_menu(&mut menu_client, &mut c);
    menu_client.roundtrip(&mut c).unwrap();
    assert!(
        menu_client
            .state
            .has(&format!("keyboard-enter {}", pid(&menu))),
        "{:?}",
        menu_client.state.log
    );
    let tooltip = open_grabbing_popup(&mut bar, &mut c);
    assert!(
        bar.state
            .has(&format!("popup-done {}", pid(&tooltip.popup))),
        "the grab was not refused: {:?}",
        bar.state.log
    );
    let (bar_keys, menu_keys) = (keys_to(&bar), keys_to(&menu_client));
    c.state.tap(KEY_A);
    bar.roundtrip(&mut c).unwrap();
    menu_client.roundtrip(&mut c).unwrap();
    assert_eq!(keys_to(&bar), bar_keys, "a key went to the bar");
    assert_eq!(keys_to(&menu_client), menu_keys + 2, "the menu lost a key");
    assert_eq!(
        debug_focus(&c),
        (vec!["session-menu".to_string()], false, false)
    );
    drop(menu_client);
    c.run_until("the menu to go", |c| c.state.scene.layers().count() == 0);
    bar.roundtrip(&mut c).unwrap();

    // A grabbing popup first: it has the keyboard, and the debug state
    // says so; then the menu maps and takes it.
    let popup = open_grabbing_popup(&mut bar, &mut c);
    assert!(
        bar.state
            .has(&format!("keyboard-enter {}", pid(&popup.surface))),
        "{:?}",
        bar.state.log
    );
    assert_eq!(debug_focus(&c), (vec!["bar".to_string()], true, true));
    let mut menu_client = TestClient::connect(&mut c);
    let (_menu_seat, _menu_pointer, _menu_keyboard) = menu_client.seat();
    let menu = exclusive_menu(&mut menu_client, &mut c);
    menu_client.roundtrip(&mut c).unwrap();
    bar.roundtrip(&mut c).unwrap();
    assert!(
        menu_client
            .state
            .has(&format!("keyboard-enter {}", pid(&menu))),
        "{:?}",
        menu_client.state.log
    );
    let (bar_keys, menu_keys) = (keys_to(&bar), keys_to(&menu_client));
    c.state.tap(KEY_A);
    bar.roundtrip(&mut c).unwrap();
    menu_client.roundtrip(&mut c).unwrap();
    assert_eq!(keys_to(&bar), bar_keys, "a key went to the popup");
    assert_eq!(keys_to(&menu_client), menu_keys + 2, "the menu lost a key");
    assert_eq!(
        debug_focus(&c),
        (vec!["session-menu".to_string()], false, false)
    );
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure {
            serial,
            width,
            height,
        } = event
        {
            state.values.insert(
                format!("layer-configure {}", pid(surface)),
                serial.to_string(),
            );
            state
                .log
                .push(format!("layer-configure {} {width} {height}", pid(surface)));
        }
    }
}

wayland_client::delegate_noop!(ClientState: ignore ZwlrLayerShellV1);

/// When the client closes its grabbing popup itself (Escape in a menu), the
/// next motion and press go to the window again.
#[test]
fn input_returns_after_the_client_closes_a_grabbing_popup() {
    let mut c = Compositor::start_fallback("popup-closed");
    let mut client = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "menus", 0x303030);
    let g = c.window_geometry("menus");
    c.state
        .pointer_to(f64::from(g.loc.x + 50), f64::from(g.loc.y + 50));
    c.state.button(0x111, true);
    client.roundtrip(&mut c).unwrap();
    let serial = client.state.input_serial;
    c.state.button(0x111, false);
    let positioner = client.positioner((150, 200), (50, 50, 1, 1));
    positioner.set_anchor(Anchor::BottomRight);
    positioner.set_gravity(Gravity::BottomRight);
    let menu = client.popup(&mut c, Some(&window.xdg), &positioner, 0xff0000, |p| {
        p.grab(&seat, serial)
    });
    // The client closes the menu.
    menu.popup.destroy();
    menu.xdg.destroy();
    menu.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    client.state.log.clear();
    c.state
        .pointer_to(f64::from(g.loc.x + 400), f64::from(g.loc.y + 300));
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.log.iter().any(|l| l
            == &format!("pointer-enter {} 400 300", pid(&window.surface))
            || l == "pointer-motion 400 300"),
        "{:?}",
        client.state.log
    );
    assert!(
        client.state.has("button 272 pressed"),
        "{:?}",
        client.state.log
    );
}

/// A 1280x40 panel of `client` on the top layer, anchored to `edge` and
/// both sides, mapped; returns its surface and layer object.
fn mapped_panel(
    client: &mut TestClient,
    c: &mut Compositor,
    edge: LayerAnchor,
    namespace: &str,
) -> (WlSurface, ZwlrLayerSurfaceV1) {
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let surface = client.surface();
    let layer =
        shell.get_layer_surface(&surface, None, Layer::Top, namespace.into(), &client.qh, ());
    layer.set_anchor(edge | LayerAnchor::Left | LayerAnchor::Right);
    layer.set_size(0, 40);
    surface.commit();
    let key = format!("layer-configure {}", pid(&layer));
    client.pump_until(c, "the panel's configure", |s, _| {
        s.values.contains_key(&key)
    });
    let serial: u32 = client.state.values[&key].parse().unwrap();
    layer.ack_configure(serial);
    let buffer = client.solid(1280, 40, 0x303030);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip(c).unwrap();
    c.settle();
    (surface, layer)
}

/// A panel's menu and its submenu, the submenu made first (before the
/// menu is the panel's), the menu grabbing with `serial`; both committed.
fn menus_grabbing(
    client: &mut TestClient,
    panel: &ZwlrLayerSurfaceV1,
    seat: &wayland_client::protocol::wl_seat::WlSeat,
    serial: u32,
) -> [(WlSurface, XdgSurface, XdgPopup); 2] {
    let wm_base: XdgWmBase = client.bind(6);
    let make = |client: &mut TestClient, parent: Option<&XdgSurface>, size, at: (i32, i32)| {
        let positioner = client.positioner(size, (at.0, at.1, 1, 1));
        let surface = client.surface();
        let xdg = wm_base.get_xdg_surface(&surface, &client.qh, ());
        let popup = xdg.get_popup(parent, &positioner, &client.qh, ());
        (surface, xdg, popup)
    };
    let menu = make(client, None, (160, 120), (20, 40));
    let submenu = make(client, Some(&menu.1), (120, 80), (152, 10));
    panel.get_popup(&menu.2);
    menu.2.grab(seat, serial);
    menu.0.commit();
    submenu.0.commit();
    [menu, submenu]
}

/// Under the session lock: a panel's menus that grabbed (the stub
/// client's, nested) lose their grab to the lock, and the keys go to the
/// lock alone; the menus a session client makes on its panel while locked,
/// the submenu first, grab nothing (`popup_done`) and draw nothing, and so
/// do the lock client's own on a panel of its own; nobody gets a protocol
/// error. After the unlock a panel's nested menus grab again.
#[test]
fn layer_submenus_under_the_lock() {
    let mut c = Compositor::start_fallback("popup-layer-lock");
    let stub = c.spawn_client(&[
        "--layer",
        "top=303030",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--layer-menu",
        "4060a0",
        "--layer-submenu",
        "a06040",
        "--menu-at",
        "20,40",
        "--menu-on-press",
    ]);
    c.run_until("the stub's panel drawn", |c| {
        c.client(stub).has_line("layer-configure top 1280 40")
            && c.state.frame_is_current()
            && c.state.scene.layers().any(|l| l.mapped)
    });
    for (x, y, what) in [(300.0, 20.0, "top/menu"), (60.0, 100.0, "top/submenu")] {
        c.state.pointer_to(x, y);
        c.state.button(BTN_LEFT, true);
        c.state.button(BTN_LEFT, false);
        let line = format!("keyboard-enter {what}");
        c.run_until(&line, |c| c.client(stub).has_line(&line));
        c.run_until("the popup drawn", |c| c.state.frame_is_current());
        c.run_for(std::time::Duration::from_millis(50));
    }
    assert!(keyboard_state(&c).0, "the stub's menus did not grab");

    // A session client with a panel at the bottom and a press of its own.
    let mut session = TestClient::connect(&mut c);
    let (seat, _pointer, _keyboard) = session.seat();
    let (_panel_surface, panel) = mapped_panel(&mut session, &mut c, LayerAnchor::Bottom, "own");
    c.state.pointer_to(300.0, 700.0);
    c.state.button(BTN_LEFT, true);
    session.roundtrip(&mut c).unwrap();
    let serial = session.state.input_serial;
    c.state.button(BTN_LEFT, false);
    session.roundtrip(&mut c).unwrap();

    let mut locker = crate::lock_attack::Locker::lock(&mut c);
    c.settle();
    let (grabbed, popup, consistent, _) = keyboard_state(&c);
    assert_eq!((grabbed, popup, consistent), (false, false, true), "locked");
    let stub_keys = c.client(stub).lines().len();
    c.state.tap(KEY_A);
    locker.client.roundtrip(&mut c).unwrap();
    assert!(locker.client.state.has(&format!("key {KEY_A} released")));
    c.run_for(std::time::Duration::from_millis(50));
    assert!(
        !c.client(stub).lines()[stub_keys..]
            .iter()
            .any(|l| l.starts_with("key ")),
        "a key reached the stub's menus under the lock"
    );

    // The session client's menus, made while locked.
    let [own_menu, _own_submenu] = menus_grabbing(&mut session, &panel, &seat, serial);
    session.roundtrip(&mut c).unwrap();
    assert!(
        session
            .state
            .has(&format!("popup-done {}", pid(&own_menu.2))),
        "a grab under the lock: {:?}",
        session.state.log
    );
    // The lock client's own panel and menus, grabbing with a press on its
    // lock surface.
    let (_lock_panel_surface, lock_panel) =
        mapped_panel(&mut locker.client, &mut c, LayerAnchor::Top, "lock-panel");
    c.state.pointer_to(640.0, 360.0);
    c.state.button(BTN_LEFT, true);
    locker.client.roundtrip(&mut c).unwrap();
    let lock_serial = locker.client.state.input_serial;
    c.state.button(BTN_LEFT, false);
    let (lock_seat, _lp, _lk) = locker.client.seat();
    let [lock_menu, _lock_submenu] =
        menus_grabbing(&mut locker.client, &lock_panel, &lock_seat, lock_serial);
    locker.client.roundtrip(&mut c).unwrap();
    assert!(
        locker
            .client
            .state
            .has(&format!("popup-done {}", pid(&lock_menu.2))),
        "the lock's own popup grabbed: {:?}",
        locker.client.state.log
    );
    session
        .roundtrip(&mut c)
        .expect("the session client was cut off");
    locker
        .client
        .roundtrip(&mut c)
        .expect("the lock client was cut off");
    c.settle();
    // Only the lock is drawn: no menu, no panel.
    let frame = c.frame();
    c.save(&frame, "locked");
    for (x, y) in [(60, 100), (250, 100), (60, 650), (600, 20), (600, 700)] {
        assert_pixel(&frame, x, y, rgb(0x0000ff), 1);
    }
    assert!(c.client(stub).try_wait().is_none(), "the stub ended");

    locker.unlock(&mut c);
    c.settle();
    // After the unlock: the session client's new menus grab, nested.
    c.state.pointer_to(300.0, 700.0);
    c.state.button(BTN_LEFT, true);
    session.roundtrip(&mut c).unwrap();
    let serial = session.state.input_serial;
    c.state.button(BTN_LEFT, false);
    let positioner = session.positioner((160, 120), (20, -130, 1, 1));
    positioner.set_anchor(Anchor::TopLeft);
    positioner.set_gravity(Gravity::BottomRight);
    let menu = session.popup(&mut c, None, &positioner, 0x4060a0, |p| {
        panel.get_popup(p);
        p.grab(&seat, serial)
    });
    assert!(
        session
            .state
            .has(&format!("keyboard-enter {}", pid(&menu.surface))),
        "{:?}",
        session.state.log
    );
    // A press in the menu (at 20, 550 to 180, 670).
    c.state.pointer_to(60.0, 600.0);
    c.state.button(BTN_LEFT, true);
    session.roundtrip(&mut c).unwrap();
    let serial = session.state.input_serial;
    c.state.button(BTN_LEFT, false);
    let positioner = session.positioner((120, 80), (152, 10, 1, 1));
    positioner.set_anchor(Anchor::TopLeft);
    positioner.set_gravity(Gravity::BottomRight);
    let submenu = session.popup(&mut c, Some(&menu.xdg), &positioner, 0xa06040, |p| {
        p.grab(&seat, serial)
    });
    session.roundtrip(&mut c).unwrap();
    assert!(
        session
            .state
            .has(&format!("keyboard-enter {}", pid(&submenu.surface))),
        "{:?}",
        session.state.log
    );
    assert!(keyboard_state(&c).0);
}
