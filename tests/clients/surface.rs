//! Surface basics: viewports, buffer scale and transform, fractional scale,
//! input regions, opaque regions, single-pixel buffers, the alpha modifier,
//! content type and tearing hints, subsurface synchronisation.

use limen::{
    protocol::surface::presentation_hints, scene::tree::opaque_regions, state::DEFAULT_BACKGROUND,
};
use smithay::reexports::wayland_protocols::wp::content_type::v1::server::wp_content_type_v1::Type as ServerContentType;
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle, delegate_noop, protocol::wl_output::Transform,
    protocol::wl_surface::WlSurface,
};
use wayland_protocols::wp::{
    alpha_modifier::v1::client::{
        wp_alpha_modifier_surface_v1::WpAlphaModifierSurfaceV1,
        wp_alpha_modifier_v1::WpAlphaModifierV1,
    },
    content_type::v1::client::{
        wp_content_type_manager_v1::WpContentTypeManagerV1,
        wp_content_type_v1::{self, WpContentTypeV1},
    },
    fractional_scale::v1::client::{
        wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
        wp_fractional_scale_v1::{self, WpFractionalScaleV1},
    },
    single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1,
    tearing_control::v1::client::{
        wp_tearing_control_manager_v1::WpTearingControlManagerV1,
        wp_tearing_control_v1::{self, WpTearingControlV1},
    },
    viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
};

use crate::{
    bgra,
    client::{ClientState, TestClient, pid},
    harness::{Compositor, assert_pixel},
    rgb,
};
use limen::backend::TestInput;

const RED: u32 = 0xff0000;
const GREEN: u32 = 0x00ff00;
const BLUE: u32 = 0x0000ff;
const YELLOW: u32 = 0xffff00;

/// Quadrants: red top-left, green top-right, blue bottom-left, yellow
/// bottom-right.
fn quadrants(w: i32, h: i32) -> impl Fn(i32, i32) -> [u8; 4] {
    move |x, y| match (x < w / 2, y < h / 2) {
        (true, true) => bgra(RED),
        (false, true) => bgra(GREEN),
        (true, false) => bgra(BLUE),
        (false, false) => bgra(YELLOW),
    }
}

/// The server's surface for a client surface of a window.
fn server_surface(
    c: &Compositor,
    app_id: &str,
) -> smithay::reexports::wayland_server::protocol::wl_surface::WlSurface {
    c.state
        .scene
        .toplevels()
        .find(|n| n.app_id().as_deref() == Some(app_id))
        .unwrap()
        .wl_surface()
        .clone()
}

/// The centre of each quadrant of `r`.
fn quadrant_centres(r: smithay::utils::Rectangle<i32, smithay::utils::Logical>) -> [(u32, u32); 4] {
    let (x, y, w, h) = (r.loc.x, r.loc.y, r.size.w, r.size.h);
    [
        ((x + w / 4) as u32, (y + h / 4) as u32),
        ((x + 3 * w / 4) as u32, (y + h / 4) as u32),
        ((x + w / 4) as u32, (y + 3 * h / 4) as u32),
        ((x + 3 * w / 4) as u32, (y + 3 * h / 4) as u32),
    ]
}

/// A toplevel of the configured size whose content comes from `commit`,
/// which attaches and sets state on the surface; then the window is shown.
fn window_with(
    client: &mut TestClient,
    c: &mut Compositor,
    app_id: &str,
    commit: impl FnOnce(&TestClient, &WlSurface, (i32, i32)),
) -> crate::client::Window {
    let window = client.toplevel(c, app_id);
    let size = client.configured_size(&window.toplevel);
    commit(client, &window.surface, size);
    window.surface.commit();
    client.roundtrip(c).unwrap();
    c.wait_for_windows(&[app_id]);
    window
}

/// A viewport crops the buffer (its source rectangle) and scales the crop
/// to the destination size, which becomes the surface size.
#[test]
fn viewport_crops_and_scales() {
    let mut c = Compositor::start_fallback("viewport");
    let mut client = TestClient::connect(&mut c);
    let viewporter: WpViewporter = client.bind(1);
    let window = window_with(&mut client, &mut c, "crop", |client, surface, (w, h)| {
        // 200x200 quadrants; the centre 100x100 shows a quarter of each.
        let buffer = client.buffer(200, 200, quadrants(200, 200));
        let viewport = viewporter.get_viewport(surface, &client.qh, ());
        viewport.set_source(50.0, 50.0, 100.0, 100.0);
        viewport.set_destination(w, h);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 200, 200);
    });
    let geometry = c.window_geometry("crop");
    let (w, h) = client.configured_size(&window.toplevel);
    assert_eq!(
        (geometry.size.w, geometry.size.h),
        (w, h),
        "the destination is the size"
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    for ((x, y), colour) in quadrant_centres(geometry)
        .into_iter()
        .zip([RED, GREEN, BLUE, YELLOW])
    {
        assert_pixel(&frame, x, y, rgb(colour), 1);
    }
}

/// `wl_surface.set_buffer_scale`: a buffer twice the size at scale 2 is the
/// same surface size; `set_buffer_transform` turns the picture back.
#[test]
fn buffer_scale_and_transform() {
    let mut c = Compositor::start_fallback("buffer-transform");
    let mut client = TestClient::connect(&mut c);
    // Three toplevels first, so that each has its final column size.
    let windows: Vec<_> = ["scaled", "rotated", "flipped"]
        .iter()
        .map(|app_id| client.toplevel(&mut c, app_id))
        .collect();
    client.roundtrip(&mut c).unwrap();
    for window in &windows {
        client.ack(&window.xdg);
        let (w, h) = client.configured_size(&window.toplevel);
        let surface = &window.surface;
        match window.app_id.as_str() {
            "scaled" => {
                let buffer = client.buffer(2 * w, 2 * h, quadrants(2 * w, 2 * h));
                surface.set_buffer_scale(2);
                surface.attach(Some(&buffer), 0, 0);
            }
            // Rotated by 90: the buffer is h x w; the surface shows its
            // top-right (green) quadrant at the top-left, as smithay's
            // surface-to-buffer mapping says (`Transform::_90`: x = h - y,
            // y = x).
            "rotated" => {
                let buffer = client.buffer(h, w, quadrants(h, w));
                surface.set_buffer_transform(Transform::_90);
                surface.attach(Some(&buffer), 0, 0);
            }
            _ => {
                let buffer = client.buffer(w, h, quadrants(w, h));
                surface.set_buffer_transform(Transform::Flipped180);
                surface.attach(Some(&buffer), 0, 0);
            }
        }
        surface.commit();
    }
    client.roundtrip(&mut c).unwrap();
    c.wait_for_windows(&["scaled", "rotated", "flipped"]);
    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    let check = |app_id: &str, colours: [u32; 4]| {
        let g = c.window_geometry(app_id);
        for ((x, y), colour) in quadrant_centres(g).into_iter().zip(colours) {
            assert_pixel(&frame, x, y, rgb(colour), 1);
        }
    };
    check("scaled", [RED, GREEN, BLUE, YELLOW]);
    // 90: TL shows buffer TR, TR shows buffer BR, BL shows TL, BR shows BL.
    check("rotated", [GREEN, YELLOW, RED, BLUE]);
    // Flipped 180 = mirrored vertically: top and bottom swap.
    check("flipped", [BLUE, YELLOW, RED, GREEN]);
}

/// At output scale 1.5 the client is told 180/120, draws its buffer at 1.5
/// times its logical size with a viewport, and every buffer pixel lands on
/// one output pixel: one-pixel stripes stay sharp.
#[test]
fn fractional_scale_draws_pixel_exact() {
    let mut c = Compositor::start_with("fractional", |o| {
        o.fallback_placement = true;
        o.clients.scale = 1.5;
    });
    assert_eq!(
        (
            c.state.scene.output_area().size.w,
            c.state.scene.output_area().size.h
        ),
        (853, 480),
        "1280x720 at 1.5 is 853x480 logical"
    );
    let mut client = TestClient::connect(&mut c);
    let _output: wayland_client::protocol::wl_output::WlOutput = client.bind(4);
    let manager: WpFractionalScaleManagerV1 = client.bind(1);
    let viewporter: WpViewporter = client.bind(1);
    let window = client.toplevel(&mut c, "stripes");
    let fractional = manager.get_fractional_scale(&window.surface, &client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        client.state.preferred_scale.get(&fractional.id()),
        Some(&180),
        "{:?}",
        client.state.log
    );
    let id = pid(&window.surface);
    assert!(
        client.state.has(&format!("buffer-scale {id} 2")),
        "{:?}",
        client.state.log
    );
    assert!(client.state.has("output-scale 2"), "{:?}", client.state.log);

    let (w, h) = client.configured_size(&window.toplevel);
    let (pw, ph) = (
        (f64::from(w) * 1.5).round() as i32,
        (f64::from(h) * 1.5).round() as i32,
    );
    let buffer = client.buffer(pw, ph, |x, _| {
        if x % 2 == 0 {
            [0, 0, 0, 255]
        } else {
            [255, 255, 255, 255]
        }
    });
    let viewport = viewporter.get_viewport(&window.surface, &client.qh, ());
    viewport.set_destination(w, h);
    window.surface.attach(Some(&buffer), 0, 0);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.wait_for_windows(&["stripes"]);
    let frame = c.frame();
    c.save(&frame, "frame");
    let g = c.window_geometry("stripes");
    let x0 = (f64::from(g.loc.x) * 1.5).round() as u32;
    let y = (f64::from(g.loc.y + g.size.h / 2) * 1.5) as u32;
    for i in 0..64 {
        let expected = if i % 2 == 0 {
            [0, 0, 0]
        } else {
            [255, 255, 255]
        };
        assert_pixel(&frame, x0 + i, y, expected, 2);
    }
    assert!(
        client.state.has(&format!("surface-enter {id}")),
        "{:?}",
        client.state.log
    );
}

/// The pointer goes to a surface only inside its input region; elsewhere
/// it goes to what is below (a parent surface, or nothing).
#[test]
fn input_regions_decide_hit_testing() {
    let mut c = Compositor::start_fallback("input-region");
    let mut client = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = client.seat();
    let window = client.window(&mut c, "input", 0x808080);
    let g = c.window_geometry("input");
    // A subsurface over the top-left 100x100 that takes no input, and the
    // window takes input only in its left half.
    let child = client.surface();
    let _sub = client.subsurface(&child, &window.surface);
    let buffer = client.solid(100, 100, RED);
    child.set_input_region(Some(&client.region(&[])));
    child.attach(Some(&buffer), 0, 0);
    child.commit();
    window
        .surface
        .set_input_region(Some(&client.region(&[(0, 0, g.size.w / 2, g.size.h)])));
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();

    let parent_id = pid(&window.surface);
    let child_id = pid(&child);
    // Over the child: the parent gets the pointer, at the parent's point.
    let (x, y) = (f64::from(g.loc.x + 50), f64::from(g.loc.y + 40));
    c.state.pointer_to(x, y);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .has(&format!("pointer-enter {parent_id} 50 40")),
        "{:?}",
        client.state.log
    );
    assert!(
        !client
            .state
            .log
            .iter()
            .any(|l| l.starts_with(&format!("pointer-enter {child_id}"))),
        "the subsurface without input took the pointer: {:?}",
        client.state.log
    );
    // The right half is outside the window's input region: nothing has the
    // pointer there.
    c.state.pointer_to(
        f64::from(g.loc.x + g.size.w * 3 / 4),
        f64::from(g.loc.y + 40),
    );
    client.roundtrip(&mut c).unwrap();
    assert!(
        client.state.has(&format!("pointer-leave {parent_id}")),
        "{:?}",
        client.state.log
    );
    assert!(c.state.input.pointer_focus.is_none());
}

/// The opaque region is kept with the buffer, in surface coordinates; a
/// buffer without alpha is opaque everywhere.
#[test]
fn opaque_regions_are_kept() {
    let mut c = Compositor::start_fallback("opaque");
    let mut client = TestClient::connect(&mut c);
    window_with(&mut client, &mut c, "opaque", |client, surface, (w, h)| {
        let buffer = client.buffer(w, h, |_, _| [0, 0, 0, 128]);
        surface.set_opaque_region(Some(&client.region(&[(10, 20, 30, 40)])));
        surface.attach(Some(&buffer), 0, 0);
    });
    let server = server_surface(&c, "opaque");
    let regions = opaque_regions(&server);
    assert_eq!(regions.len(), 1, "{regions:?}");
    assert_eq!(
        (
            regions[0].loc.x,
            regions[0].loc.y,
            regions[0].size.w,
            regions[0].size.h
        ),
        (10, 20, 30, 40)
    );
}

/// A single-pixel buffer stretched by a viewport fills the window with its
/// colour.
#[test]
fn single_pixel_buffers_fill_their_viewport() {
    let mut c = Compositor::start_fallback("single-pixel");
    let mut client = TestClient::connect(&mut c);
    let manager: WpSinglePixelBufferManagerV1 = client.bind(1);
    let viewporter: WpViewporter = client.bind(1);
    window_with(&mut client, &mut c, "pixel", |client, surface, (w, h)| {
        // Premultiplied 32-bit channels: opaque teal.
        let buffer =
            manager.create_u32_rgba_buffer(0, u32::MAX / 2, u32::MAX, u32::MAX, &client.qh, ());
        let viewport = viewporter.get_viewport(surface, &client.qh, ());
        viewport.set_destination(w, h);
        surface.attach(Some(&buffer), 0, 0);
    });
    let frame = c.frame();
    let g = c.window_geometry("pixel");
    let (x, y) = (
        (g.loc.x + g.size.w / 2) as u32,
        (g.loc.y + g.size.h / 2) as u32,
    );
    assert_pixel(&frame, x, y, [0, 127, 255], 1);
    assert_pixel(&frame, g.loc.x as u32, g.loc.y as u32, [0, 127, 255], 1);
}

/// The alpha modifier multiplies the surface's alpha; blending is in linear
/// light, as for any translucent surface.
#[test]
fn alpha_modifier_fades_the_surface() {
    let mut c = Compositor::start_fallback("alpha");
    let mut client = TestClient::connect(&mut c);
    let manager: WpAlphaModifierV1 = client.bind(1);
    let window = client.window(&mut c, "faded", 0xffffff);
    let modifier = manager.get_surface(&window.surface, &client.qh, ());
    modifier.set_multiplier(u32::MAX / 2);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let frame = c.frame();
    let g = c.window_geometry("faded");
    let (x, y) = (
        (g.loc.x + g.size.w / 2) as u32,
        (g.loc.y + g.size.h / 2) as u32,
    );
    use limen::render::color::{linear_to_srgb, srgb_to_linear};
    let expected = DEFAULT_BACKGROUND.to_array().map(|b| {
        (linear_to_srgb(0.5 + 0.5 * srgb_to_linear(f32::from(b) / 255.0)) * 255.0).round() as u8
    });
    assert_pixel(&frame, x, y, expected, 2);

    // Without the modifier object the surface is opaque again (on commit).
    modifier.destroy();
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), x, y, [255, 255, 255], 1);
}

/// Content type and tearing hints are surface state: they apply on commit
/// and are there for the backend.
#[test]
fn content_type_and_tearing_hints_apply_on_commit() {
    let mut c = Compositor::start_fallback("hints");
    let mut client = TestClient::connect(&mut c);
    let content: WpContentTypeManagerV1 = client.bind(1);
    let tearing: WpTearingControlManagerV1 = client.bind(1);
    let window = client.window(&mut c, "game", 0x101010);
    let server = server_surface(&c, "game");
    let hint = content.get_surface_content_type(&window.surface, &client.qh, ());
    hint.set_content_type(wp_content_type_v1::Type::Game);
    let control = tearing.get_tearing_control(&window.surface, &client.qh, ());
    control.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
    client.roundtrip(&mut c).unwrap();
    let hints = presentation_hints(&server);
    assert_eq!(
        hints.content_type,
        ServerContentType::None,
        "applied before the commit"
    );
    assert!(!hints.allow_tearing);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    let hints = presentation_hints(&server);
    assert_eq!(hints.content_type, ServerContentType::Game);
    assert!(hints.allow_tearing);
    let state = c.state.debug_state();
    assert_eq!(state["windows"][0]["content_type"], "game");

    // A second tearing control for the same surface is an error.
    let _again = tearing.get_tearing_control(&window.surface, &client.qh, ());
    assert!(
        client.roundtrip(&mut c).is_err(),
        "a second tearing control was accepted"
    );
}

/// Same, without the protocol error, for destroying the object.
#[test]
fn destroying_the_tearing_control_goes_back_to_vsync() {
    let mut c = Compositor::start_fallback("tearing-destroy");
    let mut client = TestClient::connect(&mut c);
    let tearing: WpTearingControlManagerV1 = client.bind(1);
    let window = client.window(&mut c, "game", 0x101010);
    let server = server_surface(&c, "game");
    let control = tearing.get_tearing_control(&window.surface, &client.qh, ());
    control.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Async);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    assert!(presentation_hints(&server).allow_tearing);
    control.destroy();
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    assert!(!presentation_hints(&server).allow_tearing);
    // A new one may be made now.
    let again = tearing.get_tearing_control(&window.surface, &client.qh, ());
    again.set_presentation_hint(wp_tearing_control_v1::PresentationHint::Vsync);
    client.roundtrip(&mut c).unwrap();
}

/// A synchronized subsurface's new buffer shows with its parent's commit; a
/// desynchronized one's at once.
#[test]
fn subsurfaces_sync_and_desync() {
    let mut c = Compositor::start_fallback("subsurface-sync");
    let mut client = TestClient::connect(&mut c);
    let window = client.window(&mut c, "parent", 0x404040);
    let g = c.window_geometry("parent");
    let child = client.surface();
    let sub = client.subsurface(&child, &window.surface);
    sub.set_position(20, 20);
    let red = client.solid(64, 64, RED);
    child.attach(Some(&red), 0, 0);
    child.commit();
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let (x, y) = ((g.loc.x + 40) as u32, (g.loc.y + 40) as u32);
    assert_pixel(&c.frame(), x, y, rgb(RED), 1);

    // Synchronized: the child's commit waits for the parent's.
    let blue = client.solid(64, 64, BLUE);
    child.attach(Some(&blue), 0, 0);
    child.damage_buffer(0, 0, 64, 64);
    child.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), x, y, rgb(RED), 1);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), x, y, rgb(BLUE), 1);

    // Desynchronized: at once.
    sub.set_desync();
    let green = client.solid(64, 64, GREEN);
    child.attach(Some(&green), 0, 0);
    child.damage_buffer(0, 0, 64, 64);
    child.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), x, y, rgb(GREEN), 1);

    // The position is parent state: it waits for the parent's commit even
    // when desynchronized.
    sub.set_position(200, 20);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), x, y, rgb(GREEN), 1);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&c.frame(), x, y, [0x40, 0x40, 0x40], 1);
    assert_pixel(&c.frame(), x + 180, y, rgb(GREEN), 1);
}

impl Dispatch<WpFractionalScaleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        object: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            state.preferred_scale.insert(object.id(), scale);
        }
    }
}

delegate_noop!(ClientState: ignore WpViewporter);
delegate_noop!(ClientState: ignore WpViewport);
delegate_noop!(ClientState: ignore WpFractionalScaleManagerV1);
delegate_noop!(ClientState: ignore WpSinglePixelBufferManagerV1);
delegate_noop!(ClientState: ignore WpAlphaModifierV1);
delegate_noop!(ClientState: ignore WpAlphaModifierSurfaceV1);
delegate_noop!(ClientState: ignore WpContentTypeManagerV1);
delegate_noop!(ClientState: ignore WpContentTypeV1);
delegate_noop!(ClientState: ignore WpTearingControlManagerV1);
delegate_noop!(ClientState: ignore WpTearingControlV1);

/// A buffer larger than the device's textures (an shm
/// buffer one pixel wider than `max_texture_dimension_2d`), and absurd
/// viewport and scale combinations, are shown as nothing for their own
/// surface; every other surface goes on being drawn, frame after frame.
#[test]
fn oversized_buffers_and_absurd_viewports_freeze_nothing() {
    let mut c = Compositor::start_fallback("surface-oversized");
    let mut good = TestClient::connect(&mut c);
    let window = good.window(&mut c, "good", 0xff0000);
    let at = |c: &Compositor| {
        let g = c.window_geometry("good");
        ((g.loc.x + 10) as u32, (g.loc.y + 10) as u32)
    };
    c.settle();
    let (x, y) = at(&c);
    assert_pixel(&c.frame(), x, y, rgb(0xff0000), 1);

    let mut bad = TestClient::connect(&mut c);
    let max = c
        .state
        .renderer
        .gpu
        .device
        .limits()
        .max_texture_dimension_2d as i32;
    // Too wide for any texture.
    let wide = bad.toplevel(&mut c, "too-wide");
    let buffer = bad.buffer(max + 1, 1, |_, _| [0, 255, 0, 255]);
    wide.surface.attach(Some(&buffer), 0, 0);
    wide.surface.damage_buffer(0, 0, max + 1, 1);
    wide.surface.commit();
    // A 1x1 buffer at an enormous scale (its logical size rounds to 0).
    let scaled = bad.toplevel(&mut c, "huge-scale");
    let one = bad.solid(1, 1, 0x00ff00);
    scaled.surface.set_buffer_scale(1 << 30);
    scaled.surface.attach(Some(&one), 0, 0);
    scaled.surface.commit();
    // A viewport stretching a pixel to the largest destination there is.
    let stretched = bad.toplevel(&mut c, "huge-viewport");
    let viewporter: WpViewporter = bad.bind(1);
    let viewport = viewporter.get_viewport(&stretched.surface, &bad.qh, ());
    viewport.set_destination(i32::MAX, i32::MAX);
    viewport.set_source(0.0, 0.0, 1.0, 1.0);
    let one = bad.solid(1, 1, 0x00ff00);
    stretched.surface.attach(Some(&one), 0, 0);
    stretched.surface.commit();
    // And the opposite: a large buffer shown in a 1x1 viewport.
    let squeezed = bad.toplevel(&mut c, "tiny-viewport");
    let viewport2 = viewporter.get_viewport(&squeezed.surface, &bad.qh, ());
    viewport2.set_destination(1, 1);
    let big = bad.solid(1024, 1024, 0x00ff00);
    squeezed.surface.attach(Some(&big), 0, 0);
    squeezed.surface.commit();
    let _ = bad.roundtrip(&mut c);
    c.run_for(std::time::Duration::from_millis(200));

    // The good window changes colour: the next frames show it.
    for (i, colour) in [0x0000ff, 0xffff00, 0x00ffff].into_iter().enumerate() {
        let buffer = good.solid(400, 300, colour);
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage_buffer(0, 0, 400, 300);
        window.surface.commit();
        good.roundtrip(&mut c).unwrap();
        c.settle();
        let frame = c.frame();
        c.save(&frame, &format!("after-{i}"));
        let (x, y) = at(&c);
        assert_pixel(&frame, x, y, rgb(colour), 1);
    }
    drop((viewport, viewport2));
}

/// A window covered everywhere by an opaque one gets frame callbacks about
/// once a second, as a hidden window does, while the one in front gets one
/// per frame; uncovered, it gets one per frame again.
#[test]
fn a_covered_window_gets_throttled_frame_callbacks() {
    use crate::client::FrameCallback;
    use std::time::{Duration, Instant};
    let mut c = Compositor::start("occluded-frames");
    let wm = c.connect_wm();
    let front_at = std::rc::Rc::new(std::cell::Cell::new((40, 40)));
    let at = front_at.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (100, 100, 300, 200));
        let (x, y) = at.get();
        wm.place("front", qh, (x, y, 600, 400));
        if let Some(i) = wm.window_index("front") {
            wm.node(i, qh).place_top();
        }
    }));
    let mut client = TestClient::connect(&mut c);
    // Outputs bound, so that the surfaces hear which they are on.
    let _outputs = client.bind_outputs();
    let back = client.window(&mut c, "back", 0x3060c0);
    let front = client.window(&mut c, "front", 0x30c060);
    // Front says it is opaque (its buffers have an alpha channel).
    let opaque = client.region(&[(0, 0, 600, 400)]);
    front.surface.set_opaque_region(Some(&opaque));
    front.surface.commit();
    c.settle();

    // Both ask for a frame callback whenever the last one came; front with
    // a new buffer each time, so that frames keep coming. Runs until `done`
    // says so (a loaded host draws slowly: counts, not a fixed time), at
    // most 30 s; returns the callbacks of each and the time it took.
    let count = |client: &mut TestClient,
                 c: &mut Compositor,
                 done: &dyn Fn(usize, usize) -> bool| {
        let callbacks = |client: &TestClient, name: &str| {
            client
                .state
                .log
                .iter()
                .filter(|l| **l == format!("frame {name}"))
                .count()
        };
        let before = [callbacks(client, "back"), callbacks(client, "front")];
        let mut asked = before;
        let start = Instant::now();
        loop {
            let got = (
                callbacks(client, "back") - before[0],
                callbacks(client, "front") - before[1],
            );
            if done(got.0, got.1) || start.elapsed() > Duration::from_secs(30) {
                return (got.0, got.1, start.elapsed());
            }
            for (i, (window, name)) in [(&back, "back"), (&front, "front")].into_iter().enumerate()
            {
                if callbacks(client, name) < asked[i] {
                    continue;
                }
                window
                    .surface
                    .frame(&client.qh, FrameCallback(name.to_string()));
                if name == "front" {
                    let buffer = client.solid(600, 400, 0x30c060);
                    window.surface.attach(Some(&buffer), 0, 0);
                    window.surface.damage_buffer(0, 0, 600, 400);
                }
                window.surface.commit();
                asked[i] += 1;
            }
            client.pump(c).unwrap();
            c.dispatch(Duration::from_millis(2));
            client.pump(c).unwrap();
        }
    };

    // Covered: front draws 30 frames (at least 1.5 s), back gets about one
    // callback a second meanwhile.
    let (back_frames, front_frames, took) = count(&mut client, &mut c, &|_, front| front >= 30);
    assert!(
        front_frames >= 30,
        "the front window drew {front_frames} frames in {took:?}"
    );
    assert!(
        (back_frames as f64) <= took.as_secs_f64() + 2.0,
        "the covered window got {back_frames} frame callbacks in {took:?}"
    );
    assert!(
        back_frames < front_frames / 4,
        "{back_frames} for the covered window, {front_frames} for the front one"
    );
    // It is still on the output: entered, never left.
    let surface_id = pid(&back.surface);
    let log = &client.state.log;
    assert!(
        log.contains(&format!("surface-enter {surface_id}")),
        "{log:?}"
    );
    assert!(
        !log.contains(&format!("surface-leave {surface_id}")),
        "{log:?}"
    );

    // Front moves away from it: one callback per frame again.
    front_at.set((500, 300));
    c.wm(wm).request_update();
    c.run_until("front moved", |c| {
        c.window_geometry("front").loc == (500, 300).into()
    });
    let (back_frames, front_frames, took) = count(&mut client, &mut c, &|back, _| back >= 15);
    assert!(
        back_frames >= 15,
        "the uncovered window got {back_frames} frame callbacks in {took:?} ({front_frames} for front)"
    );
}

/// Found in a soak run: a client that draws at a fractional scale through a
/// viewport (as xwayland-satellite does for every X11 window) was reported
/// to the window manager at its buffer's size, 1.25 times too large on a
/// 1.25 output; a window manager that proposes the size the client took
/// sent that back, and the window grew by 1.25 with every configure, to
/// tens of thousands of pixels. The window manager now hears the size the
/// surface has: the viewport's destination.
#[test]
fn a_viewported_window_is_reported_at_its_surface_size() {
    use std::{cell::Cell, rc::Rc};
    let mut c = Compositor::start_with("surface-viewport-size", |o| {
        o.outputs = limen::output::spec::parse_list("1600x900@1.25").unwrap();
    });
    let wm = c.connect_wm();
    // Proposes whatever the client committed last (a free window keeps its
    // client's size), as metator does in stacking mode.
    let proposals = Rc::new(Cell::new(0));
    let counted = proposals.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("x11") else {
            return;
        };
        let (w, h) = wm.windows[index].dimensions.unwrap_or((400, 300));
        wm.place("x11", qh, (20, 20, w, h));
        counted.set(counted.get() + 1);
    }));
    let mut client = TestClient::connect(&mut c);
    let viewporter: WpViewporter = client.bind(1);
    let window = client.toplevel(&mut c, "x11");
    let viewport = viewporter.get_viewport(&window.surface, &client.qh, ());
    // Draws each configured size at 1.25 into a buffer, shown at the
    // configured size.
    let draw = |client: &mut TestClient, c: &mut Compositor| {
        let (w, h) = client.configured_size(&window.toplevel);
        let (w, h) = if w > 0 && h > 0 { (w, h) } else { (400, 300) };
        let buffer = client.solid(
            (f64::from(w) * 1.25).round() as i32,
            (f64::from(h) * 1.25).round() as i32,
            RED,
        );
        viewport.set_destination(w, h);
        client.ack(&window.xdg);
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        window.surface.commit();
        client.roundtrip(c).unwrap();
    };
    draw(&mut client, &mut c);
    c.wait_for_windows(&["x11"]);
    for round in 0..6 {
        let before = proposals.get();
        c.wm(wm).request_update();
        c.run_until("the window manager's proposal", |c| {
            proposals.get() > before && !c.wm(wm).state.in_update
        });
        client.roundtrip(&mut c).unwrap();
        draw(&mut client, &mut c);
        c.settle();
        assert_eq!(
            c.wm(wm).state.window("x11").dimensions,
            Some((400, 300)),
            "round {round}: the window manager was told another size"
        );
        assert_eq!(
            c.window_geometry("x11").size,
            (400, 300).into(),
            "round {round}"
        );
    }
}
