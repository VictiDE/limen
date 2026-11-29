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

delegate_noop!(ClientState: ignore WpCursorShapeManagerV1);
delegate_noop!(ClientState: ignore WpCursorShapeDeviceV1);
