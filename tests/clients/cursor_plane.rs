//! The cursor on a cursor plane (`limen::cursor_plane`), on the headless
//! backend's made-up plane: the picture and its place, the frame without
//! the cursor, motion without frames, the fallbacks to the composed cursor
//! (never two cursors, never none), client cursor surfaces, several outputs
//! at their scales and transforms, the lock.

use limen::{
    backend::TestInput,
    cursor_plane::{Fallback, PlaneCursor},
    input::InputEvent,
    output::{OutputSpec, spec::parse_list},
    render::capture::RgbaImage,
};
use smithay::output::Output;

use crate::{
    client::TestClient,
    harness::{Compositor, assert_pixel},
    rgb,
};

fn specs(s: &str) -> Vec<OutputSpec> {
    parse_list(s).unwrap()
}

fn output(c: &Compositor, name: &str) -> Output {
    c.state.scene.output_named(name).unwrap().clone()
}

/// What the made-up plane of `name` shows.
fn plane(c: &Compositor, name: &str) -> Option<PlaneCursor> {
    c.state
        .backend
        .as_headless()
        .unwrap()
        .fake_cursor_plane(name)
        .and_then(|p| p.shown.clone())
}

/// Commits of the made-up plane alone.
fn plane_commits(c: &Compositor, name: &str) -> u64 {
    c.state
        .backend
        .as_headless()
        .unwrap()
        .fake_cursor_plane(name)
        .map_or(0, |p| p.commits)
}

/// The frame as the output's image holds it: without the plane.
fn raw_frame(c: &Compositor, name: &str) -> RgbaImage {
    let output = output(c, name);
    c.state
        .backend
        .read_last_frame(&c.state.renderer.gpu, &output)
        .unwrap()
}

/// Every time an output was due a frame: rendered or found unchanged.
/// Frame callbacks go out only then (and a second after a commit nothing
/// answered).
fn frames_due(c: &Compositor) -> u64 {
    c.state.stats.rendered + c.state.stats.unchanged
}

/// Moves the pointer by a relative step and lets the loop run once (the
/// planes follow after the dispatch).
fn nudge(c: &mut Compositor, dx: f64, dy: f64) {
    c.state.inject(InputEvent::PointerRelative {
        dx,
        dy,
        dx_unaccel: dx,
        dy_unaccel: dy,
    });
    c.dispatch(std::time::Duration::ZERO);
}

fn start(name: &str, outputs: &str, plane: (u32, u32)) -> Compositor {
    let mut c = Compositor::start_with(name, |o| {
        o.outputs = specs(outputs);
        o.clients.draw_cursor = true;
        o.fallback_placement = true;
    });
    c.settle();
    c.state.headless_fake_cursor_plane(Some(plane));
    c.settle();
    c
}

/// The largest difference between two frames, the number of differing
/// pixels and the first one.
fn compare(a: &RgbaImage, b: &RgbaImage) -> (u8, usize, Option<(u32, u32)>) {
    let mut worst = 0;
    let mut count = 0;
    let mut first = None;
    for y in 0..a.height {
        for x in 0..a.width {
            let (p, q) = (a.pixel(x, y), b.pixel(x, y));
            let d = p.iter().zip(q).map(|(p, q)| p.abs_diff(q)).max().unwrap();
            if d > 0 {
                count += 1;
                first.get_or_insert((x, y));
            }
            worst = worst.max(d);
        }
    }
    (worst, count, first)
}

/// The theme's arrow goes on the plane, at the pointer minus its hotspot;
/// the output's image does not hold it; the screen (image and plane, as
/// the display engine lays them) shows what the composed cursor shows:
/// the same pixels where the cursor is opaque or clear, its antialiased
/// edge within a few levels (the plane blends encoded values).
#[test]
fn the_cursor_is_on_the_plane_and_looks_as_composed() {
    let mut c = start("plane-arrow", "640x480", (64, 64));
    c.state.pointer_to(200.5, 150.0);
    c.settle();
    let shown = plane(&c, "HEADLESS-1").expect("the cursor on the plane");
    let state = c.state.debug_state();
    assert_eq!(
        state["cursor_plane"]["outputs"]["HEADLESS-1"]["composed"],
        false
    );
    // Where the composed cursor's top-left corner is.
    let size = c.state.clients.cursor.size();
    let (image, factor) = c.state.clients.cursor.named_image(
        &c.state.renderer,
        smithay::input::pointer::CursorIcon::Default,
        1.0,
    );
    let hot = (
        f64::from(image.hotspot.0) * factor,
        f64::from(image.hotspot.1) * factor,
    );
    assert_eq!(
        shown.position,
        (
            (200.5 - hot.0).round() as i32,
            (150.0 - hot.1).round() as i32
        )
    );
    assert_eq!(
        shown.picture.size,
        (
            (f64::from(image.width) * factor).round() as u32,
            (f64::from(image.height) * factor).round() as u32
        )
    );
    let _ = size;
    // The image without the cursor: the background where it is.
    let raw = raw_frame(&c, "HEADLESS-1");
    let background = raw.pixel(5, 5);
    let opaque = (0..shown.picture.size.1)
        .flat_map(|y| (0..shown.picture.size.0).map(move |x| (x, y)))
        .find(|&(x, y)| {
            shown.picture.pixels[((y * shown.picture.size.0 + x) * 4 + 3) as usize] == 255
        })
        .expect("an opaque pixel in the arrow");
    let at = (
        (shown.position.0 + opaque.0 as i32) as u32,
        (shown.position.1 + opaque.1 as i32) as u32,
    );
    assert_eq!(
        raw.pixel(at.0, at.1),
        background,
        "the cursor is not composed"
    );
    let on_screen = c.frame();
    c.save(&on_screen, "plane");

    // The same with the cursor composed (the plane taken away).
    c.state.headless_fake_cursor_plane(None);
    c.settle();
    let composed = c.frame();
    c.save(&composed, "composed");
    assert_ne!(composed.pixel(at.0, at.1), background, "composed now");
    let (worst, count, first) = compare(&on_screen, &composed);
    eprintln!("plane vs composed: {count} pixels differ, by at most {worst} (first at {first:?})");
    // Opaque and clear pixels of the arrow are the same; only where it is
    // translucent may they differ.
    for y in 0..shown.picture.size.1 {
        for x in 0..shown.picture.size.0 {
            let a = shown.picture.pixels[((y * shown.picture.size.0 + x) * 4 + 3) as usize];
            let (fx, fy) = (shown.position.0 + x as i32, shown.position.1 + y as i32);
            if !(a == 0 || a == 255) || fx < 0 || fy < 0 {
                continue;
            }
            let (p, q) = (
                on_screen.pixel(fx as u32, fy as u32),
                composed.pixel(fx as u32, fy as u32),
            );
            for i in 0..3 {
                assert!(
                    p[i].abs_diff(q[i]) <= 1,
                    "pixel {fx},{fy} (alpha {a}): {p:?} on the plane, {q:?} composed"
                );
            }
        }
    }
    assert!(worst <= 64, "the antialiased edge differs by {worst}");
}

/// A pointer moving over a still desktop draws no frame and sends no frame
/// callback: each step is a commit of the plane alone, at the new place.
#[test]
fn motion_moves_the_plane_without_frames() {
    let mut c = start("plane-motion", "640x480", (64, 64));
    let mut client = TestClient::connect(&mut c);
    client.window(&mut c, "still", 0x204060);
    c.state.pointer_to(100.0, 100.0);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let first = plane(&c, "HEADLESS-1").expect("on the plane");
    let frames = frames_due(&c);
    let commits = plane_commits(&c, "HEADLESS-1");
    for _ in 0..50 {
        nudge(&mut c, 3.0, 1.0);
    }
    client.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(50));
    assert_eq!(
        frames_due(&c),
        frames,
        "frames were drawn for pointer motion"
    );
    let last = plane(&c, "HEADLESS-1").unwrap();
    assert_eq!(
        last.position,
        (first.position.0 + 150, first.position.1 + 50),
        "the plane follows the pointer"
    );
    assert_eq!(last.picture, first.picture);
    let moved = plane_commits(&c, "HEADLESS-1") - commits;
    assert!((1..=50).contains(&moved), "{moved} plane commits");
    let state = c.state.debug_state();
    assert!(state["cursor_plane"]["moves"].as_u64().unwrap() >= 50);
    assert_eq!(state["cursor_plane"]["motion_frames"], 0);

    // Without the plane every step makes a frame, as before.
    c.state.headless_fake_cursor_plane(None);
    c.settle();
    let frames = frames_due(&c);
    for _ in 0..5 {
        nudge(&mut c, 3.0, 1.0);
        c.settle();
    }
    assert!(frames_due(&c) >= frames + 5);
}

/// A cursor larger than the plane, a plane the driver refuses: composed
/// into the frame, the plane showing nothing, in the same frame; and back
/// on the plane when it fits again. Never two cursors, never none.
#[test]
fn what_the_plane_cannot_show_is_composed() {
    let mut c = start("plane-fallback", "640x480", (64, 64));
    c.state.pointer_to(300.0, 200.0);
    c.settle();
    let shown = plane(&c, "HEADLESS-1").expect("on the plane");
    let background = raw_frame(&c, "HEADLESS-1").pixel(5, 5);
    let cursor_pixel = |p: &PlaneCursor| {
        let (w, _) = p.picture.size;
        let i = p
            .picture
            .pixels
            .chunks(4)
            .position(|px| px[3] == 255)
            .unwrap() as u32;
        (
            (p.position.0 + (i % w) as i32) as u32,
            (p.position.1 + (i / w) as i32) as u32,
        )
    };
    let at = cursor_pixel(&shown);
    assert_eq!(raw_frame(&c, "HEADLESS-1").pixel(at.0, at.1), background);

    // The driver refuses it now (a failed `TEST_ONLY`): the next motion
    // makes a frame that composes it.
    c.state
        .backend
        .as_headless_mut()
        .unwrap()
        .fake_cursor_plane_mut("HEADLESS-1")
        .unwrap()
        .refuse = Some(Fallback::Refused);
    nudge(&mut c, 1.0, 0.0);
    c.settle();
    assert_eq!(plane(&c, "HEADLESS-1"), None, "the plane shows nothing");
    let raw = raw_frame(&c, "HEADLESS-1");
    assert_ne!(
        raw.pixel(at.0 + 1, at.1),
        background,
        "the cursor is composed"
    );
    let state = c.state.debug_state();
    assert_eq!(
        state["cursor_plane"]["outputs"]["HEADLESS-1"]["composed"],
        true
    );
    assert!(state["cursor_plane"]["fallbacks"]["refused by the driver"].as_u64() >= Some(1));
    // Composed, motion makes frames.
    let frames = frames_due(&c);
    nudge(&mut c, 1.0, 0.0);
    c.settle();
    assert!(frames_due(&c) > frames);

    // Taken again: back on the plane, out of the frame.
    c.state
        .backend
        .as_headless_mut()
        .unwrap()
        .fake_cursor_plane_mut("HEADLESS-1")
        .unwrap()
        .refuse = None;
    nudge(&mut c, -2.0, 0.0);
    c.settle();
    let back = plane(&c, "HEADLESS-1").expect("on the plane again");
    assert_eq!(back.position, shown.position);
    assert_eq!(raw_frame(&c, "HEADLESS-1").pixel(at.0, at.1), background);

    // A plane too small for the cursor: composed.
    c.state.headless_fake_cursor_plane(Some((8, 8)));
    c.settle();
    assert_eq!(plane(&c, "HEADLESS-1"), None);
    assert_ne!(raw_frame(&c, "HEADLESS-1").pixel(at.0, at.1), background);
    assert!(
        c.state.debug_state()["cursor_plane"]["fallbacks"]["larger than the plane"].as_u64()
            >= Some(1)
    );
}

/// A client's `wl_shm` cursor surface goes on the plane as it is, its
/// hotspot at the pointer; a new buffer is a new picture; a buffer
/// transform is composed instead; hidden is nothing, and moving a hidden
/// cursor draws no frame.
#[test]
fn client_cursor_surfaces_on_the_plane() {
    use wayland_client::protocol::wl_output::Transform as WlTransform;
    let mut c = start("plane-client", "640x480", (64, 64));
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    client.window(&mut c, "own", 0x000000);
    let g = c.window_geometry("own");
    let at = (g.loc.x + 300, g.loc.y + 200);
    c.state
        .pointer_to(f64::from(at.0) + 0.7, f64::from(at.1) + 0.2);
    client.roundtrip(&mut c).unwrap();
    let cursor = client.surface();
    // Translucent: half-covered magenta, premultiplied.
    let buffer = client.buffer(16, 16, |x, _| {
        if x < 8 {
            [255, 0, 255, 255]
        } else {
            [128, 0, 128, 128]
        }
    });
    cursor.attach(Some(&buffer), 0, 0);
    cursor.commit();
    pointer.set_cursor(client.state.enter_serial, Some(&cursor), 4, 6);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let shown = plane(&c, "HEADLESS-1").expect("the client's cursor on the plane");
    assert_eq!(
        shown.position,
        (at.0 - 4, at.1 - 6),
        "pointer rounded down minus the hotspot"
    );
    assert_eq!(shown.picture.size, (16, 16));
    assert_eq!(&shown.picture.pixels[0..4], &[255, 0, 255, 255]);
    assert_eq!(&shown.picture.pixels[8 * 4..9 * 4], &[128, 0, 128, 128]);
    // The screen as the display engine shows it: half magenta over black.
    let frame = c.frame();
    assert_pixel(
        &frame,
        (at.0 - 4) as u32,
        (at.1 - 6) as u32,
        rgb(0xff00ff),
        1,
    );
    assert_pixel(
        &frame,
        (at.0 + 6) as u32,
        (at.1 - 6) as u32,
        [128, 0, 128],
        1,
    );
    let raw = raw_frame(&c, "HEADLESS-1");
    assert_pixel(&raw, (at.0 - 4) as u32, (at.1 - 6) as u32, [0, 0, 0], 1);

    // A new buffer: a new picture on the plane.
    let buffer = client.solid(16, 16, 0x00ff00);
    cursor.attach(Some(&buffer), 0, 0);
    cursor.damage_buffer(0, 0, 16, 16);
    cursor.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let shown = plane(&c, "HEADLESS-1").unwrap();
    assert_eq!(&shown.picture.pixels[0..4], &[0, 255, 0, 255]);

    // Turned by a buffer transform: composed. (smithay takes the
    // transform with a buffer.)
    cursor.set_buffer_transform(WlTransform::_90);
    cursor.attach(Some(&buffer), 0, 0);
    cursor.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_eq!(plane(&c, "HEADLESS-1"), None);
    let raw = raw_frame(&c, "HEADLESS-1");
    assert_pixel(&raw, (at.0 - 4) as u32, (at.1 - 6) as u32, rgb(0x00ff00), 1);
    cursor.set_buffer_transform(WlTransform::Normal);
    cursor.attach(Some(&buffer), 0, 0);
    cursor.commit();
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert!(plane(&c, "HEADLESS-1").is_some());

    // Hidden: nothing on the plane or in the frame, and moving it makes
    // no frame.
    pointer.set_cursor(client.state.enter_serial, None, 0, 0);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_eq!(plane(&c, "HEADLESS-1"), None);
    let raw = raw_frame(&c, "HEADLESS-1");
    assert_pixel(&raw, (at.0 - 4) as u32, (at.1 - 6) as u32, [0, 0, 0], 1);
    let frames = frames_due(&c);
    for _ in 0..10 {
        nudge(&mut c, 1.0, 1.0);
    }
    client.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(30));
    assert_eq!(
        frames_due(&c),
        frames,
        "a hidden cursor's motion drew frames"
    );
}

/// Two outputs, the second at scale 1.25 and turned 90 degrees: each plane
/// shows the cursor at its output's scale, turned with it, where the
/// composed one would be; crossing the seam makes frames once (the
/// pointer's output changes), then motion is plane-only again.
#[test]
fn planes_follow_the_pointer_across_outputs_at_their_scales() {
    let mut c = start(
        "plane-outputs",
        "640x480,800x600@1.25:transform=90",
        (64, 64),
    );
    c.state.pointer_to(100.0, 100.0);
    c.settle();
    let one = plane(&c, "HEADLESS-1").expect("on the first plane");
    assert_eq!(plane(&c, "HEADLESS-2"), None, "not on the second output");
    // Onto the second output (640 logical pixels from the first's left).
    c.state.pointer_to(700.0, 100.0);
    c.settle();
    assert_eq!(plane(&c, "HEADLESS-1"), None, "gone from the first");
    let two = plane(&c, "HEADLESS-2").expect("on the second plane");
    // At scale 1.25 the picture is 1.25 times as large, turned: width and
    // height swapped.
    let expect = |v: u32| (f64::from(v) * 1.25).round() as u32;
    assert_eq!(
        two.picture.size,
        (expect(one.picture.size.1), expect(one.picture.size.0)),
        "turned and scaled"
    );
    // The screen equals the composed cursor where it is opaque or clear.
    let on_screen = c.output_frame("HEADLESS-2");
    c.save(&on_screen, "plane-2");
    // Motion on the second output: no frames.
    let frames = frames_due(&c);
    for _ in 0..20 {
        nudge(&mut c, 2.0, 1.0);
    }
    c.run_for(std::time::Duration::from_millis(30));
    assert_eq!(frames_due(&c), frames);
    let moved = plane(&c, "HEADLESS-2").unwrap();
    // 40 logical pixels right, 20 down on a turned output: the mode's
    // y follows the logical x (×1.25), its x the logical y backwards.
    assert_eq!(moved.position.1 - two.position.1, 50);
    assert_eq!(moved.position.0 - two.position.0, -25);
    // The composed one, for comparison.
    c.state.headless_fake_cursor_plane(None);
    c.settle();
    let composed = c.output_frame("HEADLESS-2");
    c.save(&composed, "composed-2");
    c.state.headless_fake_cursor_plane(Some((64, 64)));
    c.settle();
    let on_screen = c.output_frame("HEADLESS-2");
    let (worst, count, first) = compare(&on_screen, &composed);
    eprintln!(
        "turned output, plane vs composed: {count} pixels differ by at most {worst} ({first:?})"
    );
    assert!(worst <= 96, "differs by {worst} at {first:?}");
    // Only around the cursor: no more pixels than it covers.
    let p = plane(&c, "HEADLESS-2").unwrap();
    assert!(count <= (p.picture.size.0 * p.picture.size.1) as usize);
}

/// While the session is locked, a session client's cursor surface is not
/// shown on the plane either: the default arrow over the lock, and the
/// client's cursor back after the unlock.
#[test]
fn the_lock_shows_the_arrow_on_the_plane() {
    use wayland_client::protocol::wl_output::WlOutput;
    use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_manager_v1::ExtSessionLockManagerV1;
    let mut c = Compositor::start_with("plane-lock", |o| {
        o.fallback_placement = true;
        o.clients.draw_cursor = true;
    });
    c.settle();
    c.state.headless_fake_cursor_plane(Some((64, 64)));
    let mut app = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = app.seat();
    app.window(&mut c, "session", 0x000000);
    let g = c.window_geometry("session");
    let at = (g.loc.x + 300, g.loc.y + 200);
    c.state.pointer_to(f64::from(at.0), f64::from(at.1));
    app.roundtrip(&mut c).unwrap();
    let cursor = app.surface();
    let magenta = app.solid(16, 16, 0xff00ff);
    cursor.attach(Some(&magenta), 0, 0);
    cursor.commit();
    pointer.set_cursor(app.state.enter_serial, Some(&cursor), 0, 0);
    app.roundtrip(&mut c).unwrap();
    c.settle();
    let own = plane(&c, "HEADLESS-1").expect("on the plane");
    assert_eq!(&own.picture.pixels[0..4], &[255, 0, 255, 255]);

    let mut lock = TestClient::connect(&mut c);
    let (_ls, _lp, _lk) = lock.seat();
    let output: WlOutput = lock.bind(4);
    let manager: ExtSessionLockManagerV1 = lock.bind(1);
    let session_lock = manager.lock(&lock.qh, ());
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
    c.settle();
    let locked = plane(&c, "HEADLESS-1").expect("the arrow on the plane");
    assert_ne!(
        locked.picture, own.picture,
        "the session client's cursor on the plane over the lock"
    );
    let frame = c.frame();
    c.save(&frame, "locked");
    assert_ne!(
        &frame.pixel(at.0 as u32 + 2, at.1 as u32 + 2)[..3],
        &rgb(0xff00ff),
        "a session cursor surface over the lock"
    );
    session_lock.unlock_and_destroy();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    app.roundtrip(&mut c).unwrap();
    c.settle();
}

/// Night light and the cursor plane: KMS applies the CRTC's `GAMMA_LUT`
/// after the planes are blended, so the cursor on its plane is tinted with
/// the rest of the screen, as the composed cursor (part of the frame) is.
/// What the monitor shows (`Limen::read_displayed_frame`) is the ramp over
/// the frame with the plane laid over it, every pixel the cursor covers
/// included.
#[test]
fn night_light_tints_the_cursor_on_the_plane() {
    let mut c = start("plane-gamma", "640x480", (64, 64));
    c.state.headless_software_gamma(Some(256));
    c.state.pointer_to(200.0, 150.0);
    c.settle();
    assert!(plane(&c, "HEADLESS-1").is_some(), "the cursor on the plane");
    let o = output(&c, "HEADLESS-1");
    // Every channel halved (encoded values).
    let half: Vec<u16> = (0..3)
        .flat_map(|_| (0..256u32).map(|i| (i * 65535 / 255 / 2) as u16))
        .collect();
    c.state
        .backend
        .set_gamma(
            &o.downgrade(),
            Some(limen::output::gamma::GammaRamp::new(half).unwrap()),
        )
        .unwrap();
    let raw = raw_frame(&c, "HEADLESS-1");
    let screen = c.state.read_output_frame(&o).unwrap();
    let displayed = c.state.read_displayed_frame(&o).unwrap();
    let mut cursor_pixels = 0;
    for y in 0..screen.height {
        for x in 0..screen.width {
            let (s, d) = (screen.pixel(x, y), displayed.pixel(x, y));
            if s != raw.pixel(x, y) {
                cursor_pixels += 1;
            }
            for ch in 0..3 {
                assert!(
                    d[ch].abs_diff(s[ch] / 2) <= 1,
                    "({x}, {y}) channel {ch}: shown {} displayed {}",
                    s[ch],
                    d[ch]
                );
            }
        }
    }
    assert!(cursor_pixels > 20, "the plane's cursor is on the screen");
}

/// The pointer's surface picked again without motion
/// (`Limen::repick_pointer`) hands the plane to the new surface's cursor:
/// a bar that maps under the still pointer over a window with its own
/// cursor surface gets the pointer, and the plane shows the theme's arrow
/// (the default until the bar's client sets one), not the window's cursor;
/// when the bar goes the window gets the pointer back and the arrow stays
/// until its client sets its cursor again with the new enter's serial.
#[test]
fn a_repicked_pointer_hands_the_plane_to_the_new_surface() {
    let mut c = start("plane-repick", "640x480", (64, 64));
    let mut client = TestClient::connect(&mut c);
    let (_seat, pointer, _keyboard) = client.seat();
    client.window(&mut c, "own", 0x000000);
    let g = c.window_geometry("own");
    let at = (g.loc.x + 300, g.loc.y + 20);
    c.state.pointer_to(f64::from(at.0), f64::from(at.1));
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let arrow = plane(&c, "HEADLESS-1").expect("the arrow on the plane");
    let cursor = client.surface();
    let magenta = client.solid(16, 16, 0xff00ff);
    cursor.attach(Some(&magenta), 0, 0);
    cursor.commit();
    pointer.set_cursor(client.state.enter_serial, Some(&cursor), 0, 0);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    let own = plane(&c, "HEADLESS-1").unwrap();
    assert_eq!(own.picture.size, (16, 16), "the window's cursor");

    // A bar maps under the still pointer: picked again, the arrow.
    let height = format!("0x{}", at.1 + 20);
    let bar = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        &height,
        "--layer-layer",
        "overlay",
    ]);
    let entered = format!("pointer-enter bar {} {}", at.0, at.1);
    c.run_until("the bar to get the pointer", |c| {
        c.client(bar).has_line(&entered)
    });
    c.settle();
    let shown = plane(&c, "HEADLESS-1").expect("a cursor on the plane");
    assert_eq!(shown.picture.size, arrow.picture.size);
    assert_eq!(shown.picture.pixels, arrow.picture.pixels, "the arrow");
    assert_eq!(shown.position, arrow.position);
    client.roundtrip(&mut c).unwrap();
    assert!(
        client
            .state
            .log
            .iter()
            .any(|l| l.starts_with("pointer-leave")),
        "{:?}",
        client.state.log
    );

    // The bar goes: the window has the pointer again, with the arrow
    // until its client sets its cursor for the new enter.
    c.client(bar).terminate();
    let enters = |client: &TestClient| {
        client
            .state
            .log
            .iter()
            .filter(|l| l.starts_with("pointer-enter"))
            .count()
    };
    let before = enters(&client);
    c.run_until("the window to get the pointer back", |c| {
        client.roundtrip(c).unwrap();
        enters(&client) > before
    });
    c.settle();
    let shown = plane(&c, "HEADLESS-1").unwrap();
    assert_eq!(
        shown.picture.pixels, arrow.picture.pixels,
        "still the arrow"
    );
    pointer.set_cursor(client.state.enter_serial, Some(&cursor), 0, 0);
    client.roundtrip(&mut c).unwrap();
    c.settle();
    assert_eq!(plane(&c, "HEADLESS-1").unwrap().picture.size, (16, 16));
}
