//! The cursor: shapes named through `wp_cursor_shape_v1`, client cursor
//! surfaces with a hotspot, hiding, the theme's images at the output scale.

use limen::backend::TestInput;
use smithay::input::pointer::{CursorIcon, CursorImageStatus};
use wayland_client::delegate_noop;
use wayland_protocols::wp::cursor_shape::v1::client::{
    wp_cursor_shape_device_v1::{Shape, WpCursorShapeDeviceV1},
    wp_cursor_shape_manager_v1::WpCursorShapeManagerV1,
};

use crate::{
    client::{ClientState, TestClient},
    harness::{Compositor, assert_pixel},
    rgb,
};

/// Checks that the frame shows `image` (drawn `scale` output pixels per
/// image pixel, at least where it is opaque) with its hotspot at the
/// pointer.
fn assert_cursor_drawn(
    frame: &limen::render::capture::RgbaImage,
    image: &limen::cursor::CursorImage,
    pointer: (f64, f64),
    output_scale: f64,
    size: u32,
) {
    // Output pixels per image pixel.
    let f = f64::from(size) * output_scale / f64::from(image.nominal);
    let origin = (
        pointer.0 * output_scale - f64::from(image.hotspot.0) * f,
        pointer.1 * output_scale - f64::from(image.hotspot.1) * f,
    );
    let mut checked = 0;
    for y in 0..image.height {
        for x in 0..image.width {
            let i = ((y * image.width + x) * 4) as usize;
            let p = &image.pixels[i..i + 4];
            // Opaque pixels whose neighbours are the same: no filtering
            // question at the sampling point.
            if p[3] != 255 || x == 0 || y == 0 || x + 1 >= image.width || y + 1 >= image.height {
                continue;
            }
            let same = |dx: i32, dy: i32| {
                let j =
                    (((y as i32 + dy) as u32 * image.width + (x as i32 + dx) as u32) * 4) as usize;
                &image.pixels[j..j + 4] == p
            };
            if f != 1.0 && !(same(-1, 0) && same(1, 0) && same(0, -1) && same(0, 1)) {
                continue;
            }
            let fx = (origin.0 + (f64::from(x) + 0.5) * f).floor() as u32;
            let fy = (origin.1 + (f64::from(y) + 0.5) * f).floor() as u32;
            assert_pixel(frame, fx, fy, [p[2], p[1], p[0]], 3);
            checked += 1;
        }
    }
    assert!(
        checked > 10,
        "only {checked} pixels of the cursor were checked"
    );
}

fn theme_icon(icon: CursorIcon, wanted: u32) -> limen::cursor::CursorImage {
    let theme = std::env::var("XCURSOR_THEME").unwrap_or_else(|_| "default".into());
    limen::cursor::load_named(&theme, icon, wanted)
        .unwrap_or_else(|| panic!("the {theme} cursor theme has no {icon:?} cursor"))
}

/// A shape named by the client under the pointer is drawn from the theme,
/// hotspot at the pointer; moving off the client's surfaces brings the
/// default arrow back.
#[test]
fn cursor_shapes_are_drawn_from_the_theme() {
    let mut c = Compositor::start_with("cursor-shape", |o| {
        o.fallback_placement = true;
        o.clients.draw_cursor = true;
    });
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    let manager: WpCursorShapeManagerV1 = client.bind(2);
    let device = manager.get_pointer(&pointer, &client.qh, ());
    client.window(&mut c, "shapes", 0x2060a0);
    let g = c.window_geometry("shapes");
    let at = (f64::from(g.loc.x + 200), f64::from(g.loc.y + 150));
    c.state.pointer_to(at.0, at.1);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    // The client said nothing yet: the default arrow.
    let size = c.state.clients.cursor.size();
    let frame = c.frame();
    c.save(&frame, "default");
    assert_cursor_drawn(
        &frame,
        &theme_icon(CursorIcon::Default, size),
        at,
        1.0,
        size,
    );

    device.set_shape(client.state.enter_serial, Shape::Text);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_eq!(
        c.state.clients.cursor.status,
        CursorImageStatus::Named(CursorIcon::Text)
    );
    let frame = c.frame();
    c.save(&frame, "text");
    assert_cursor_drawn(&frame, &theme_icon(CursorIcon::Text, size), at, 1.0, size);
    assert_eq!(c.state.debug_state()["cursor"], "text");

    // A stale serial is ignored.
    device.set_shape(client.state.enter_serial.wrapping_sub(1000), Shape::Wait);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        c.state.clients.cursor.status,
        CursorImageStatus::Named(CursorIcon::Text)
    );

    // Off the window: the compositor's default again.
    c.state.pointer_to(2.0, 2.0);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        c.state.clients.cursor.status,
        CursorImageStatus::default_named()
    );
}

/// At output scale 2 the cursor is twice as many pixels, from a bigger image
/// of the theme where it has one.
#[test]
fn the_cursor_is_scaled_with_the_output() {
    let mut c = Compositor::start_with("cursor-scale", |o| {
        o.clients.scale = 2.0;
        o.clients.draw_cursor = true;
    });
    c.state.pointer_to(100.0, 100.0);
    c.settle();
    let size = c.state.clients.cursor.size();
    let frame = c.frame();
    c.save(&frame, "frame");
    let image = theme_icon(CursorIcon::Default, size * 2);
    assert_cursor_drawn(&frame, &image, (100.0, 100.0), 2.0, size);
}

/// A client's own cursor surface is drawn with its hotspot at the pointer;
/// `set_cursor` without a surface hides the cursor.
#[test]
fn client_cursor_surfaces_and_hiding() {
    let mut c = Compositor::start_with("cursor-surface", |o| {
        o.fallback_placement = true;
        o.clients.draw_cursor = true;
    });
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    client.window(&mut c, "own", 0x000000);
    let g = c.window_geometry("own");
    let at = (g.loc.x + 300, g.loc.y + 200);
    c.state.pointer_to(f64::from(at.0), f64::from(at.1));
    client.roundtrip(&mut c).unwrap();

    let cursor = client.surface();
    let buffer = client.solid(16, 16, 0xff00ff);
    cursor.attach(Some(&buffer), 0, 0);
    cursor.commit();
    pointer.set_cursor(client.state.enter_serial, Some(&cursor), 4, 6);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let frame = c.frame();
    c.save(&frame, "surface");
    let (x0, y0) = ((at.0 - 4) as u32, (at.1 - 6) as u32);
    assert_pixel(&frame, x0, y0, rgb(0xff00ff), 1);
    assert_pixel(&frame, x0 + 15, y0 + 15, rgb(0xff00ff), 1);
    assert_pixel(&frame, x0 - 1, y0, [0, 0, 0], 1);
    assert_pixel(&frame, x0 + 16, y0 + 15, [0, 0, 0], 1);

    pointer.set_cursor(client.state.enter_serial, None, 0, 0);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_eq!(c.state.clients.cursor.status, CursorImageStatus::Hidden);
    let frame = c.frame();
    assert_pixel(&frame, x0, y0, [0, 0, 0], 1);
    assert_pixel(&frame, at.0 as u32, at.1 as u32, [0, 0, 0], 1);
}

/// Both sockets offer cursor shapes: the window manager's decorations use
/// them too.
#[test]
fn the_window_manager_socket_has_cursor_shapes() {
    let mut c = Compositor::start("cursor-wm");
    let client = TestClient::connect(&mut c);
    assert!(client.has_global("wp_cursor_shape_manager_v1"));
    let path = c.state.wm_socket_path.clone();
    let wm = TestClient::connect_to(&mut c, &path);
    assert!(wm.has_global("wp_cursor_shape_manager_v1"));
}

/// A layer surface on the overlay layer of `client`: `size` (0 along an
/// edge it stretches over), anchored to `anchor`, taking the keyboard as
/// `keyboard` says, mapped in `colour`.
fn overlay(
    client: &mut TestClient,
    c: &mut Compositor,
    namespace: &str,
    size: (u32, u32),
    anchor: wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::Anchor,
    keyboard: wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::KeyboardInteractivity,
    colour: u32,
) -> wayland_client::protocol::wl_surface::WlSurface {
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_shell_v1::{
        Layer, ZwlrLayerShellV1,
    };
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
    let key = format!("layer-configure {}", crate::client::pid(&layer));
    client.pump_until(c, "the layer's configure", |s, _| {
        s.values.contains_key(&key)
    });
    let serial: u32 = client.state.values[&key].parse().unwrap();
    layer.ack_configure(serial);
    let prefix = format!("layer-configure {} ", crate::client::pid(&layer));
    let (w, h) = client
        .state
        .log
        .iter()
        .rev()
        .find_map(|l| {
            let (w, h) = l.strip_prefix(&prefix)?.split_once(' ')?;
            Some((w.parse::<i32>().ok()?, h.parse::<i32>().ok()?))
        })
        .expect("the layer's configured size");
    let buffer = client.solid(w, h, colour);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip(c).unwrap();
    c.settle();
    std::mem::forget(layer);
    surface
}

/// No other client's cursor surface or drag icon is drawn over VictiDE's
/// password dialog, and no cursor surface larger than 128 x 128: a picture
/// laid over the dialog (a copy of it that takes what is typed) or over the
/// screen. limen's arrow is drawn instead of such a cursor; a drag icon is
/// drawn under the dialog.
#[test]
fn no_other_clients_cursor_or_drag_icon_covers_a_dialog_and_no_cursor_is_huge() {
    use wayland_client::protocol::wl_data_device_manager::WlDataDeviceManager;
    use wayland_protocols_wlr::layer_shell::v1::client::zwlr_layer_surface_v1::{
        Anchor, KeyboardInteractivity,
    };
    const BTN_LEFT: u32 = 0x110;
    const MAGENTA: u32 = 0xff00ff;
    const GREEN: u32 = 0x00ff00;
    let mut c = Compositor::start_with("cursor-over-dialog", |o| {
        o.fallback_placement = true;
        o.clients.draw_cursor = true;
    });
    // VictiDE's dialog (a client in the test's process counts as one of
    // its scenes), green, 420 x 260 in the middle: x 430..850, y 230..490.
    let mut dialog = TestClient::connect(&mut c);
    let (_dseat, _dpointer, _dkeyboard) = dialog.seat();
    overlay(
        &mut dialog,
        &mut c,
        "victi-polkit",
        (420, 260),
        Anchor::empty(),
        KeyboardInteractivity::Exclusive,
        GREEN,
    );
    // Another client's panel along the left edge, 425 wide, dark.
    let mut other = TestClient::connect(&mut c);
    let (seat, pointer, _keyboard) = other.seat();
    let panel_surface = overlay(
        &mut other,
        &mut c,
        "panel",
        (425, 0),
        Anchor::Top | Anchor::Bottom | Anchor::Left,
        KeyboardInteractivity::None,
        0x000000,
    );
    let cursor = |other: &mut TestClient, c: &mut Compositor, side: i32| {
        let surface = other.surface();
        let buffer = other.solid(side, side, MAGENTA);
        surface.attach(Some(&buffer), 0, 0);
        surface.commit();
        pointer.set_cursor(other.state.enter_serial, Some(&surface), 0, 0);
        other.roundtrip(c).unwrap();
        c.settle();
        surface
    };

    // 128 x 128, away from the dialog: drawn as it is.
    c.state.pointer_to(100.0, 100.0);
    other.roundtrip(&mut c).unwrap();
    let _small = cursor(&mut other, &mut c, 128);
    let frame = c.frame();
    c.save(&frame, "128");
    assert_pixel(&frame, 220, 220, rgb(MAGENTA), 1);
    // 256 x 256: limen's arrow, nothing magenta.
    let _huge = cursor(&mut other, &mut c, 256);
    let frame = c.frame();
    c.save(&frame, "256");
    assert_pixel(&frame, 300, 300, [0, 0, 0], 1);
    // 64 x 64 at the dialog's edge, meeting it: the arrow, the dialog
    // green where the cursor would have been.
    c.state.pointer_to(400.0, 300.0);
    other.roundtrip(&mut c).unwrap();
    let _edge = cursor(&mut other, &mut c, 64);
    let frame = c.frame();
    c.save(&frame, "edge");
    assert_pixel(&frame, 450, 340, rgb(GREEN), 1);
    // The same away from it: drawn.
    c.state.pointer_to(300.0, 300.0);
    other.roundtrip(&mut c).unwrap();
    let frame = {
        c.settle();
        c.frame()
    };
    assert_pixel(&frame, 340, 340, rgb(MAGENTA), 1);

    // A drag from the panel with a 400 x 400 magenta icon over the
    // dialog: the dialog is drawn over it.
    let dm: WlDataDeviceManager = other.bind(3);
    let device = dm.get_data_device(&seat, &other.qh, ());
    c.state.pointer_to(300.0, 300.0);
    c.state.button(BTN_LEFT, true);
    other.roundtrip(&mut c).unwrap();
    let source = dm.create_data_source(&other.qh, ());
    source.offer("text/plain".into());
    let icon = other.surface();
    let buffer = other.solid(400, 400, MAGENTA);
    icon.attach(Some(&buffer), 0, 0);
    icon.commit();
    device.start_drag(
        Some(&source),
        &panel_surface,
        Some(&icon),
        other.state.input_serial,
    );
    other.roundtrip(&mut c).unwrap();
    c.state.pointer_to(310.0, 310.0);
    other.roundtrip(&mut c).unwrap();
    c.settle();
    let frame = c.frame();
    c.save(&frame, "drag");
    assert_pixel(&frame, 360, 360, rgb(MAGENTA), 1);
    assert_pixel(&frame, 600, 400, rgb(GREEN), 1);
    c.state.button(BTN_LEFT, false);
    other.roundtrip(&mut c).unwrap();
}

/// While the band shows that another program has the keyboard, no cursor
/// covers it, limen's arrow included: the arrow at the top edge is cut
/// where the band is.
#[test]
fn the_band_is_drawn_over_the_cursor() {
    let mut c = Compositor::start_with("cursor-under-band", |o| {
        o.fallback_placement = true;
        o.clients.draw_cursor = true;
    });
    c.spawn_client(&[
        "--layer",
        "prompt=#202020",
        "--layer-layer",
        "overlay",
        "--layer-keyboard",
        "exclusive",
        "--layer-size",
        "400x300",
    ]);
    c.run_until("the prompt to hold the keyboard", |c| {
        c.state.keyboard_sign()
    });
    // The arrow with its tip at the top edge, over nothing.
    c.state.pointer_to(100.0, 0.0);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "band");
    for (x, y) in [(101, 1), (102, 2), (101, 3)] {
        assert_pixel(&frame, x, y, [0xff, 0xb0, 0x00], 3);
    }
    // Below the band the arrow is drawn: not the background there.
    let p = frame.pixel(102, 8);
    assert_ne!(
        [p[0], p[1], p[2]],
        limen::state::DEFAULT_BACKGROUND.to_array(),
        "no arrow under the band"
    );
}

delegate_noop!(ClientState: ignore WpCursorShapeManagerV1);
delegate_noop!(ClientState: ignore WpCursorShapeDeviceV1);
