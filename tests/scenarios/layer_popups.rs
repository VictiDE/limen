//! Popups of popups of layer surfaces: a panel's menu and its submenu
//! (the stub client's `--layer-menu` and `--layer-submenu`), as scaena
//! makes them (`PLEAMAR_NESTED_POPUPS=1`): made in every order around the
//! menu's `get_popup`, placed against the output at fractional scales and
//! rotated, grabbing and handing the grab back, dismissed by a press
//! outside, closed by Escape, and the one wrong order of closing.

use limen::backend::TestInput;

use crate::harness::{Compositor, assert_pixel};

const BTN_LEFT: u32 = 0x110;
const KEY_ESC: u32 = 1;
const KEY_A: u32 = 30;
const KEY_LEFT: u32 = 105;

const PANEL: [u8; 3] = [0x30, 0x30, 0x30];
const MENU: [u8; 3] = [0x40, 0x60, 0xa0];
const SUBMENU: [u8; 3] = [0xa0, 0x60, 0x40];

/// A 40 px panel along the top with a menu anchored at (`x`, 40) and its
/// submenu; `extra` after.
fn panel_args<'a>(x: &'a str, extra: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "--layer",
        "panel=303030",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--layer-menu",
        "4060a0",
        "--layer-submenu",
        "a06040",
        "--menu-at",
    ];
    args.push(x);
    args.extend_from_slice(extra);
    args
}

fn wait_for_line(c: &mut Compositor, client: usize, line: &str) {
    c.run_until(&format!("the client to print {line:?}"), |c| {
        c.client(client).has_line(line)
    });
}

/// Where `line` is in the client's output (it must be there).
fn line_index(c: &mut Compositor, client: usize, line: &str) -> usize {
    let lines = c.client(client).lines();
    lines
        .iter()
        .position(|l| l == line)
        .unwrap_or_else(|| panic!("no {line:?} in {lines:?}"))
}

/// The stub client, its standard error kept.
fn spawn_client_with_stderr(c: &mut Compositor, args: &[&str]) -> usize {
    let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_stub-client"));
    command
        .args(args)
        .env("XDG_RUNTIME_DIR", c.runtime_dir())
        .env("WAYLAND_DISPLAY", &c.state.socket_name)
        .env_remove("WAYLAND_SOCKET");
    c.spawn_process_echoing_stderr(command)
}

/// The client is alive.
fn assert_alive(c: &mut Compositor, client: usize) {
    assert!(
        c.client(client).try_wait().is_none(),
        "the client ended: {}",
        c.client(client).stderr()
    );
}

/// Waits until the upright layout picture (logical pixels) has `rgb` at
/// (`x`, `y`).
fn wait_for_pixel(c: &mut Compositor, what: &str, x: u32, y: u32, rgb: [u8; 3]) {
    c.run_until(what, |c| {
        c.state.frame_is_current() && {
            let frame = c.layout_frame(1.0);
            let p = frame.pixel(x, y);
            (0..3).all(|i| p[i].abs_diff(rgb[i]) <= 2)
        }
    });
}

/// The popups drawn with the panel (the menus), as their rectangles in
/// the layout.
fn popup_rects(c: &Compositor) -> Vec<[f64; 4]> {
    let scene = &c.state.scene;
    let Some(layer) = scene.layers().next() else {
        return Vec::new();
    };
    let root = layer.surface.wl_surface().clone();
    let popups: Vec<_> = smithay::desktop::PopupManager::popups_for_surface(&root)
        .map(|(p, _)| p.wl_surface().clone())
        .collect();
    scene
        .visible_surfaces()
        .into_iter()
        .filter(|s| popups.contains(&s.surface))
        .map(|s| s.dst)
        .collect()
}

/// (grabbed, a popup has the keyboard, the grab invariant holds).
fn keyboard(c: &Compositor) -> (bool, bool, bool) {
    let state = c.state.debug_state();
    let k = &state["keyboard"];
    (
        k["grabbed"] == true,
        k["popup"] == true,
        k["grab_consistent"] == true,
    )
}

/// A submenu made on the panel's menu before the menu is handed to the
/// panel (`get_popup`), between that and the menu's first commit, or once
/// the menu is drawn: the same menus, in the same place, the client alive.
/// Before, limen refused the submenu (`invalid_popup_parent`, its parents
/// had to end in a toplevel) or, made first, lost it.
#[test]
fn a_submenu_of_a_panels_menu_in_every_order() {
    for order in ["before", "between", "after"] {
        let mut c = Compositor::start(&format!("layer-submenu-{order}"));
        let client = c.spawn_client(&panel_args("20,40", &["--submenu-order", order]));
        wait_for_line(&mut c, client, "popup-configure panel/menu 20 40 160 120");
        // 8 px inside the menu's right edge, 10 px down.
        wait_for_line(
            &mut c,
            client,
            "popup-configure panel/submenu 152 10 120 80",
        );
        wait_for_pixel(&mut c, "the submenu drawn", 250, 100, SUBMENU);
        c.settle();
        let frame = c.layout_frame(1.0);
        c.save(&frame, "frame");
        assert_pixel(&frame, 600, 20, PANEL, 1);
        assert_pixel(&frame, 60, 100, MENU, 1);
        // Over its menu where they overlap.
        assert_pixel(&frame, 176, 60, SUBMENU, 1);
        assert_eq!(
            popup_rects(&c),
            vec![[20.0, 40.0, 160.0, 120.0], [172.0, 50.0, 120.0, 80.0]],
            "{order}"
        );
        assert_alive(&mut c, client);
    }
}

/// At the right edge of outputs of scale 1.25 and 2, and of one turned by
/// 90 degrees: the menu slides back onto the output and the submenu flips
/// to the menu's left, relative to the menu, whole on the output.
#[test]
fn a_submenu_at_the_edge_of_scaled_and_rotated_outputs() {
    for (spec, width) in [
        ("1280x720@1.25", 1024),
        ("1280x720@2", 640),
        ("1280x720:transform=90", 720),
        ("1920x1080@1.25:transform=270", 864),
    ] {
        let mut c = Compositor::start_with(&format!("layer-submenu-edge-{width}"), |o| {
            o.outputs = limen::output::spec::parse_list(spec).unwrap();
        });
        let at = format!("{},40", width - 60);
        let client = c.spawn_client(&panel_args(&at, &[]));
        wait_for_line(&mut c, client, &format!("layer-configure panel {width} 40"));
        let menu_x = width - 160;
        wait_for_line(
            &mut c,
            client,
            &format!("popup-configure panel/menu {menu_x} 40 160 120"),
        );
        // Flipped: its right edge on the anchor's (153), relative to the
        // menu.
        wait_for_line(&mut c, client, "popup-configure panel/submenu 33 10 120 80");
        let (sx, sy) = (menu_x + 33, 50);
        wait_for_pixel(
            &mut c,
            "the submenu drawn",
            (sx + 60) as u32,
            (sy + 40) as u32,
            SUBMENU,
        );
        c.settle();
        let frame = c.layout_frame(1.0);
        c.save(&frame, "layout");
        assert_pixel(&frame, (menu_x + 10) as u32, 100, MENU, 1);
        assert_pixel(&frame, (sx + 5) as u32, (sy + 5) as u32, SUBMENU, 1);
        let rects = popup_rects(&c);
        assert_eq!(
            rects,
            vec![
                [f64::from(menu_x), 40.0, 160.0, 120.0],
                [f64::from(sx), f64::from(sy), 120.0, 80.0]
            ],
            "{spec}"
        );
        for [x, _, w, _] in rects {
            assert!(x >= 0.0 && x + w <= f64::from(width), "{spec}: {x} {w}");
        }
        assert_alive(&mut c, client);
    }
}

/// Opens the panel's menu by a press on the panel (it grabs) and its
/// submenu by a press on the menu (a nested grab); returns when the
/// submenu has the keyboard.
fn open_both(c: &mut Compositor, client: usize) {
    let enters = |c: &mut Compositor, what: &str| {
        c.client(client)
            .lines()
            .iter()
            .filter(|l| *l == &format!("keyboard-enter {what}"))
            .count()
    };
    let (menus, submenus) = (enters(c, "panel/menu"), enters(c, "panel/submenu"));
    c.state.pointer_to(300.0, 20.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    c.run_until("the menu to have the keyboard", |c| {
        enters(c, "panel/menu") > menus
    });
    wait_for_pixel(c, "the menu drawn", 60, 100, MENU);
    c.state.pointer_to(60.0, 100.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    c.run_until("the submenu to have the keyboard", |c| {
        enters(c, "panel/submenu") > submenus
    });
    wait_for_pixel(c, "the submenu drawn", 250, 100, SUBMENU);
    assert_eq!(keyboard(c), (true, true, true), "both open");
}

/// The panel's menus grab as nested popups do: the submenu's grab is on
/// the menu's, it takes the keyboard and the pointer over it, and when the
/// client closes it alone (Left) the menu has the keyboard back and keeps
/// the grab. A press outside both dismisses both, the submenu first, and
/// the grab ends; Escape (the client destroys the submenu, then the menu)
/// ends it too.
#[test]
fn a_panels_menus_grab_and_hand_back() {
    let mut c = Compositor::start("layer-submenu-grabs");
    let client = c.spawn_client(&panel_args("20,40", &["--menu-on-press"]));
    wait_for_line(&mut c, client, "layer-configure panel 1280 40");
    wait_for_pixel(&mut c, "the panel drawn", 600, 20, PANEL);

    open_both(&mut c, client);
    // The pointer over the submenu is the submenu's.
    c.state.pointer_to(250.0, 100.0);
    wait_for_line(&mut c, client, "pointer-enter panel/submenu 78 50");
    // Keys go to the topmost.
    c.state.tap(KEY_A);
    wait_for_line(&mut c, client, "key panel/submenu 30 released");

    // The submenu alone goes: the menu has the keyboard back, and the grab.
    c.state.tap(KEY_LEFT);
    wait_for_line(&mut c, client, "popup-closed panel/submenu");
    c.run_until("the menu to have the keyboard back", |c| {
        let lines = c.client(client).lines();
        let closed = lines
            .iter()
            .position(|l| l == "popup-closed panel/submenu")
            .unwrap();
        lines[closed..]
            .iter()
            .any(|l| l == "keyboard-enter panel/menu")
    });
    assert_eq!(keyboard(&c), (true, true, true), "after the submenu went");
    c.state.tap(KEY_A);
    wait_for_line(&mut c, client, "key panel/menu 30 released");
    wait_for_pixel(&mut c, "the submenu gone", 250, 100, limen_background());
    c.state.tap(KEY_ESC);
    wait_for_line(&mut c, client, "popup-closed panel/menu");
    c.run_until("the grab to end", |c| !keyboard(c).0);

    // Both again; a press where nothing is: both dismissed, children
    // first, the grab over.
    open_both(&mut c, client);
    c.state.pointer_to(900.0, 600.0);
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    wait_for_line(&mut c, client, "popup-done panel/menu");
    assert!(
        line_index(&mut c, client, "popup-done panel/submenu")
            < line_index(&mut c, client, "popup-done panel/menu")
    );
    c.run_until("the grab to end", |c| !keyboard(c).0);
    assert_eq!(
        keyboard(&c),
        (false, false, true),
        "after the press outside"
    );

    // Both again; Escape: the client destroys the submenu, then the menu.
    open_both(&mut c, client);
    let mark = c.client(client).lines().len();
    c.state.tap(KEY_ESC);
    c.run_until("Escape to close both", |c| {
        let lines = c.client(client).lines();
        lines[mark..].iter().any(|l| l == "popup-closed panel/menu")
    });
    let lines = c.client(client).lines()[mark..].to_vec();
    let closed: Vec<&String> = lines
        .iter()
        .filter(|l| l.starts_with("popup-closed"))
        .collect();
    assert_eq!(
        closed,
        ["popup-closed panel/submenu", "popup-closed panel/menu"]
    );
    c.run_until("the grab to end after Escape", |c| !keyboard(c).0);
    assert_eq!(keyboard(&c), (false, false, true), "after Escape");
    wait_for_pixel(&mut c, "the menus gone", 60, 100, limen_background());
    assert_alive(&mut c, client);
}

fn limen_background() -> [u8; 3] {
    limen::state::DEFAULT_BACKGROUND.to_array()
}

/// The menu destroyed before its submenu breaks xdg-shell
/// (`not_the_topmost_popup`): the client is told so and ends; limen is
/// left without a grab, and another client's menus still work.
#[test]
fn a_menu_destroyed_before_its_submenu_is_a_protocol_error() {
    let mut c = Compositor::start("layer-submenu-parent-first");
    let client = spawn_client_with_stderr(
        &mut c,
        &panel_args("20,40", &["--menu-on-press", "--menu-parent-first"]),
    );
    wait_for_line(&mut c, client, "layer-configure panel 1280 40");
    wait_for_pixel(&mut c, "the panel drawn", 600, 20, PANEL);
    open_both(&mut c, client);
    c.state.tap(KEY_ESC);
    c.run_until("the client to end", |c| {
        c.client(client).try_wait().is_some()
    });
    let stderr = c.client(client).stderr();
    assert!(
        stderr.contains("not the topmost popup"),
        "the client was not told: {stderr}"
    );
    c.run_until("the client's surfaces to go", |c| {
        c.state.scene.layers().count() == 0
    });
    c.settle();
    assert_eq!(keyboard(&c), (false, false, true));

    let again = c.spawn_client(&panel_args("20,40", &["--menu-on-press"]));
    wait_for_line(&mut c, again, "layer-configure panel 1280 40");
    wait_for_pixel(&mut c, "the panel drawn", 600, 20, PANEL);
    open_both(&mut c, again);
    assert_alive(&mut c, again);
}

/// An overlay panel that has the keyboard exclusively (the session menu):
/// another client's popup may not grab, but the panel's own menus may, and
/// nested: the keyboard is on the submenu, then the menu, then the panel
/// again.
#[test]
fn an_exclusive_panels_own_submenus_grab() {
    let mut c = Compositor::start("layer-submenu-exclusive");
    let client = c.spawn_client(&panel_args(
        "20,40",
        &[
            "--layer-layer",
            "overlay",
            "--layer-keyboard",
            "exclusive",
            "--menu-on-press",
        ],
    ));
    wait_for_line(&mut c, client, "layer-configure panel 1280 40");
    wait_for_line(&mut c, client, "keyboard-enter panel");
    wait_for_pixel(&mut c, "the panel drawn", 600, 20, PANEL);
    open_both(&mut c, client);
    c.state.tap(KEY_A);
    wait_for_line(&mut c, client, "key panel/submenu 30 released");
    c.state.tap(KEY_LEFT);
    wait_for_line(&mut c, client, "popup-closed panel/submenu");
    // Once limen has seen it go, the menu has the keyboard back.
    c.run_until("the menu to have the keyboard back", |c| {
        let lines = c.client(client).lines();
        let closed = lines
            .iter()
            .position(|l| l == "popup-closed panel/submenu")
            .unwrap();
        lines[closed..]
            .iter()
            .any(|l| l == "keyboard-enter panel/menu")
    });
    c.state.tap(KEY_A);
    wait_for_line(&mut c, client, "key panel/menu 30 released");
    assert_eq!(keyboard(&c), (true, true, true));
    c.state.tap(KEY_ESC);
    wait_for_line(&mut c, client, "popup-closed panel/menu");
    c.run_until("the grab to end", |c| !keyboard(c).0);
    let state = c.state.debug_state();
    let focused: Vec<&str> = state["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["focused"] == true)
        .filter_map(|l| l["namespace"].as_str())
        .collect();
    assert_eq!(focused, ["panel"]);
    c.state.tap(KEY_A);
    wait_for_line(&mut c, client, "key panel 30 released");
}

/// Found in a soak run: the panel's menu and submenu open with their nested
/// grab, the pointer on the menu, and the output rescaled under them (the
/// dock's Options submenu at 1.75 in the soak). xdg-shell keeps a popup
/// and its grab until the client destroys the popup or the compositor
/// dismisses it (`popup_done`); a rescale is neither. The popups stay, so
/// the grab stays: the keyboard on the submenu, a press outside both
/// dismisses both, and Escape after a rescale still closes them and ends
/// the grab. Before, limen ended the grab within a frame of the rescale
/// while both popups stayed open, without telling the client.
#[test]
fn a_rescale_keeps_the_menus_and_their_grab() {
    use limen::output::OutputSpec;
    let mut c = Compositor::start("layer-submenu-rescale");
    let client = c.spawn_client(&panel_args("20,40", &["--menu-on-press"]));
    wait_for_line(&mut c, client, "layer-configure panel 1280 40");
    wait_for_pixel(&mut c, "the panel drawn", 600, 20, PANEL);
    for (round, scale) in [1.75, 1.0, 1.5].into_iter().enumerate() {
        open_both(&mut c, client);
        // On the menu, as the soak's pointer was.
        c.state.pointer_to(60.0, 100.0);
        c.settle();
        let mark = c.client(client).lines().len();
        c.state
            .headless_reconfigure(
                "HEADLESS-1",
                OutputSpec {
                    scale: Some(scale),
                    ..OutputSpec::with_size((1280, 720))
                },
            )
            .unwrap();
        c.run_until("the new scale", |c| {
            let now = c
                .state
                .scene
                .primary_output()
                .unwrap()
                .current_scale()
                .fractional_scale();
            (now - scale).abs() < 1e-6
        });
        c.settle();
        c.run_for(std::time::Duration::from_millis(300));
        let lines = c.client(client).lines()[mark..].to_vec();
        assert!(
            !lines.iter().any(|l| l.starts_with("popup-done")),
            "round {round}: dismissed at the rescale: {lines:?}"
        );
        assert_eq!(
            keyboard(&c),
            (true, true, true),
            "round {round}: the grab after the rescale to {scale}"
        );
        // Keys still go to the topmost.
        let mark = c.client(client).lines().len();
        c.state.tap(KEY_A);
        c.run_until("the key on the submenu", |c| {
            let lines = c.client(client).lines();
            lines[mark..]
                .iter()
                .any(|l| l == "key panel/submenu 30 released")
        });
        let mark = c.client(client).lines().len();
        c.state.tap(KEY_ESC);
        c.run_until("Escape to close both", |c| {
            let lines = c.client(client).lines();
            lines[mark..].iter().any(|l| l == "popup-closed panel/menu")
        });
        c.run_until("the grab to end after Escape", |c| !keyboard(c).0);
        assert_eq!(
            keyboard(&c),
            (false, false, true),
            "round {round}: after Escape"
        );
    }
    assert_alive(&mut c, client);
}
