//! Screen capture: `ext-image-copy-capture-v1` (on `ext-image-capture-source-v1`
//! and `ext-foreign-toplevel-list-v1`) and `wlr-screencopy-unstable-v1`,
//! against the headless compositor, from a capture client inside the test
//! (`client.rs`), from real tools (`tools.rs`: grim) and into dmabufs on a
//! GPU (`dmabuf.rs`, skipped on lavapipe).
//!
//! Pictures land in `target/scenarios/`.

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

mod client;
mod dmabuf;
mod effects;
#[path = "../../tools/stub-client/gpu.rs"]
mod gpu;
#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../lock/client.rs"]
mod lock_client;
#[path = "../support/mod.rs"]
mod support;
// The watchdog's own test, so that this target is shown to be watched too.
mod tools;
#[path = "../scenarios/watchdog.rs"]
mod watchdog;

use std::time::Duration;

use client::CaptureClient;
use harness::Compositor;
use limen::{
    backend::TestInput,
    capture::{CapturePolicy, cursor},
    render::capture::RgbaImage,
    state::DEFAULT_BACKGROUND,
};
use smithay::utils::{Logical, Rectangle};
use wayland_client::{Proxy, protocol::wl_shm};

// `gpu` (shared with the stub client) finds it here.
use support::vram;

/// The test output: small, so that lavapipe is quick.
pub const SIZE: (u32, u32) = (320, 240);

/// `wl_shm.format` and `failure_reason` values the tests compare with.
const XRGB8888: u32 = 1;
const ARGB8888: u32 = 0;
const BUFFER_CONSTRAINTS: u32 = 1;
const STOPPED: u32 = 2;

pub fn start(name: &str) -> Compositor {
    Compositor::start_with(name, |o| {
        o.fallback_placement = true;
        o.size = SIZE;
    })
}

/// Red and green windows side by side: red at x 0 to 160, green at 160 to
/// 320, both the output's height.
pub fn two_windows(c: &mut Compositor) {
    c.spawn_client(&["--window", "red=ff0000", "--window", "green=00ff00"]);
    c.wait_for_windows(&["red", "green"]);
    move_window(c, "red", rect(0, 0, 160, 240));
    move_window(c, "green", rect(160, 0, 160, 240));
    c.wait_for_windows(&["red", "green"]);
    c.settle();
}

pub fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

/// The largest difference of any channel, and where.
pub fn max_difference(a: &RgbaImage, b: &RgbaImage) -> (u8, (u32, u32)) {
    assert_eq!((a.width, a.height), (b.width, b.height), "sizes differ");
    let mut worst = (0, (0, 0));
    for (i, (pa, pb)) in a
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.pixels.as_chunks::<4>().0)
        .enumerate()
    {
        for c in 0..4 {
            let d = pa[c].abs_diff(pb[c]);
            if d > worst.0 {
                let i = i as u32;
                worst = (d, (i % a.width, i / a.width));
            }
        }
    }
    worst
}

#[track_caller]
fn assert_same(capture: &RgbaImage, screenshot: &RgbaImage, what: &str) {
    let (d, at) = max_difference(capture, screenshot);
    assert_eq!(d, 0, "{what}: differs from the screenshot by {d} at {at:?}");
}

/// Moves a window (and waits until a frame shows it there).
fn move_window(c: &mut Compositor, app_id: &str, geometry: Rectangle<i32, Logical>) {
    let id = c.window_id(app_id);
    c.state.set_window_geometry(id, geometry);
    c.settle();
}

fn now_monotonic() -> Duration {
    let ts = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}

/// A capture of the output into shm equals the screenshot path, byte for
/// byte, in both shm formats; the frame carries full damage, the output's
/// transform and a presentation time on the monotonic clock.
#[test]
fn output_capture_equals_the_screenshot() {
    let mut c = start("capture-output");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    for interface in [
        "ext_image_copy_capture_manager_v1",
        "ext_output_image_capture_source_manager_v1",
        "ext_foreign_toplevel_image_capture_source_manager_v1",
        "ext_foreign_toplevel_list_v1",
        "zwlr_screencopy_manager_v1",
    ] {
        assert!(client.has_global(interface), "no {interface}");
    }
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    let constraints = client.session_events(&session);
    assert_eq!(constraints.size, Some(SIZE));
    assert!(constraints.shm_formats.contains(&XRGB8888));
    assert!(constraints.shm_formats.contains(&ARGB8888));
    assert_eq!(
        constraints.dmabuf_device.is_some(),
        c.state.capture.dmabuf_targets(),
        "a dmabuf device exactly when captures can go into dmabufs"
    );

    let screenshot = c.frame();
    for format in [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888] {
        // A session's first frame comes at once, later ones after a change:
        // one session per format.
        let session = client.session(&mut c, &source, false);
        let before = now_monotonic();
        let (image, events) = client.capture_shm(&mut c, &session, format);
        assert!(events.ready, "{format:?}: {events:?}");
        assert_eq!(events.transform, Some(0), "normal transform");
        assert_eq!(events.damage, vec![[0, 0, SIZE.0 as i32, SIZE.1 as i32]]);
        let time = events.time.expect("a presentation time");
        assert!(
            time <= now_monotonic() && time + Duration::from_secs(5) > before,
            "presentation time {time:?} is not near now ({before:?})"
        );
        c.save(&image, &format!("{format:?}").to_lowercase());
        assert_same(&image, &screenshot, &format!("{format:?}"));
    }
    c.save(&screenshot, "screenshot");
}

/// wlr-screencopy: the whole output and a region, shm, equal to the
/// screenshot; `copy_with_damage` waits for a change.
#[test]
fn wlr_screencopy_equals_the_screenshot() {
    let mut c = start("capture-wlr");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    let screenshot = c.frame();

    let frame = client.wlr_frame(&mut c, false, None);
    let events = client.wlr_events(&frame);
    assert_eq!(events.buffer, Some((XRGB8888, SIZE.0, SIZE.1, SIZE.0 * 4)));
    assert_eq!(
        events.linux_dmabuf.is_some(),
        c.state.capture.dmabuf_targets()
    );
    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer.buffer);
    let events = client.wait_wlr(&mut c, &frame);
    assert!(events.ready && events.damage.is_empty(), "{events:?}");
    assert_same(&buffer.read_rgba(), &screenshot, "wlr whole output");

    // A region, in logical coordinates (scale 1 here).
    let frame = client.wlr_frame(&mut c, false, Some([150, 20, 100, 50]));
    let events = client.wlr_events(&frame);
    assert_eq!(events.buffer, Some((XRGB8888, 100, 50, 400)));
    assert!(events.linux_dmabuf.is_none(), "regions are shm only");
    let buffer = client.shm_buffer((100, 50), wl_shm::Format::Xrgb8888);
    frame.copy(&buffer.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    let region = buffer.read_rgba();
    c.save(&region, "region");
    let crop = crop(&screenshot, 150, 20, 100, 50);
    assert_same(&region, &crop, "wlr region");

    // copy_with_damage: the first one at once, the next after a change.
    let frame = client.wlr_frame(&mut c, false, None);
    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    frame.copy_with_damage(&buffer.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    let frame = client.wlr_frame(&mut c, false, None);
    frame.copy_with_damage(&buffer.buffer);
    client.pump_for(&mut c, Duration::from_millis(300));
    assert!(
        !client.wlr_events(&frame).ready,
        "a frame without any change"
    );
    move_window(&mut c, "green", rect(100, 0, 160, 240));
    let events = client.wait_wlr(&mut c, &frame);
    assert!(events.ready);
    // The damage is where the window was and is: from x 100 to the right
    // edge, not the red window's part left of it.
    let damage: Vec<[i32; 4]> = events.damage.iter().map(|d| d.map(|v| v as i32)).collect();
    assert_damage(&damage, [100, 0, SIZE.0 as i32, SIZE.1 as i32]);
    assert_same(&buffer.read_rgba(), &c.frame(), "wlr after a change");
}

/// The damage rectangles (x, y, width, height) cover exactly the pixels of
/// `expected` (x0, y0, x1, y1).
pub fn assert_damage(damage: &[[i32; 4]], expected: [i32; 4]) {
    let (w, h) = (SIZE.0 as i32, SIZE.1 as i32);
    for y in 0..h {
        for x in 0..w {
            let damaged = damage
                .iter()
                .any(|d| x >= d[0] && x < d[0] + d[2] && y >= d[1] && y < d[1] + d[3]);
            let inside = x >= expected[0] && x < expected[2] && y >= expected[1] && y < expected[3];
            assert_eq!(
                damaged, inside,
                "pixel ({x}, {y}) in {damage:?}, expected {expected:?}"
            );
        }
    }
}

pub fn crop(image: &RgbaImage, x: u32, y: u32, w: u32, h: u32) -> RgbaImage {
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in y..y + h {
        let start = ((row * image.width + x) * 4) as usize;
        pixels.extend_from_slice(&image.pixels[start..start + (w * 4) as usize]);
    }
    RgbaImage {
        width: w,
        height: h,
        pixels,
    }
}

/// A window captured alone: its own pixels and its popup, nothing of the
/// window over it, at its own size.
#[test]
fn window_capture_shows_the_window_alone() {
    let mut c = start("capture-window");
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--popup",
        "0000ff",
        "--window",
        "green=00ff00",
    ]);
    c.wait_for_windows(&["red", "green"]);
    // Green over the right half of red.
    move_window(&mut c, "red", rect(0, 0, 200, 240));
    move_window(&mut c, "green", rect(100, 0, 220, 240));
    c.run_until("the popup", |c| c.state.popups_shown() > 0);
    c.settle();
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");

    let mut client = CaptureClient::connect(&mut c);
    let source = client.toplevel_source(&mut c, "red");
    let toplevel = client.find_toplevel(&mut c, "red");
    assert!(!toplevel.identifier.is_empty());
    let session = client.session(&mut c, &source, false);
    let size = client.session_events(&session).size.unwrap();
    assert_eq!(size, (200, 240), "the window's size");
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready, "{events:?}");
    assert_eq!(events.transform, Some(0));
    c.save(&image, "red-alone");
    // The popup (120x80 at (40, 200) of the window geometry) is cut at the
    // window's edge; everything else is red, also where green covers red
    // on screen.
    for (x, y, expected) in [
        (10, 10, [255, 0, 0]),
        (150, 100, [255, 0, 0]),
        (159, 239, [0, 0, 255]),
        (60, 220, [0, 0, 255]),
        (30, 220, [255, 0, 0]),
    ] {
        harness::assert_pixel(&image, x, y, expected, 0);
    }
    assert_eq!(
        screenshot.pixel(150, 100)[..3],
        [0, 255, 0],
        "green is on top on screen"
    );

    let source = client.toplevel_source(&mut c, "green");
    let session = client.session(&mut c, &source, false);
    assert_eq!(client.session_events(&session).size, Some((220, 240)));
    let (image, _) = client.capture_shm(&mut c, &session, wl_shm::Format::Argb8888);
    assert!(
        image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0, 255, 0, 255])
    );
}

/// Glass on a window captured alone blurs and tints the empty desktop (the
/// background colour), never what is behind the window on screen.
#[test]
fn glass_window_captured_alone_shows_no_backdrop() {
    let mut c = start("capture-glass");
    c.spawn_client(&[
        "--window",
        "backdrop=ff0000",
        "--window",
        "glass=00000000",
        "--material",
        "inset=0;radius=16;blur=6;tint=ffffff,0.25;rim=0.6,2",
    ]);
    c.wait_for_windows(&["backdrop", "glass"]);
    move_window(&mut c, "backdrop", rect(0, 0, 320, 240));
    move_window(&mut c, "glass", rect(60, 40, 200, 160));
    c.run_for(Duration::from_millis(100));
    c.settle();
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");
    // On screen the glass shows red through it.
    let on_screen = screenshot.pixel(160, 120);
    assert!(on_screen[0] > on_screen[1] + 60, "{on_screen:?}");

    let mut client = CaptureClient::connect(&mut c);
    let source = client.toplevel_source(&mut c, "glass");
    let session = client.session(&mut c, &source, false);
    assert_eq!(client.session_events(&session).size, Some((200, 160)));
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    c.save(&image, "glass-alone");
    let centre = image.pixel(100, 80);
    let bg = DEFAULT_BACKGROUND.to_array();
    // The background colour, lightened by the white tint: no red.
    assert!(
        centre[0] < centre[2] && centre[0] >= bg[0] && centre[2] >= bg[2],
        "the glass shows {centre:?}"
    );
    copy_pictures(&c, "capture-glass", &["screenshot", "glass-alone"]);
}

/// A client's material shader (version 5) reads what is behind its window
/// on screen, but the window captured alone shows it reading only the
/// background colour: what it draws from another client's pixels never
/// reaches a capture of the window (`docs/material-shaders.md`,
/// "Privacy").
#[test]
fn a_material_shader_captured_alone_reads_no_other_window() {
    let dir = std::env::temp_dir().join(format!("limen-capture-shader-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let shader = dir.join("through.wgsl");
    std::fs::write(
        &shader,
        "fn material(m: MaterialIn) -> vec4<f32> {\n    return backdrop(m.position);\n}\n",
    )
    .unwrap();
    let mut c = start("capture-shader");
    let client = c.spawn_client(&[
        "--window",
        "backdrop=ff0000",
        "--window",
        "glass=00000000",
        "--material",
        &format!("inset=0;shader={}", shader.display()),
    ]);
    c.wait_for_windows(&["backdrop", "glass"]);
    move_window(&mut c, "backdrop", rect(0, 0, 320, 240));
    move_window(&mut c, "glass", rect(60, 40, 200, 160));
    c.run_until("the shader's answer", |c| {
        c.client(client).has_line("shader through.wgsl ready")
    });
    c.run_for(Duration::from_millis(100));
    c.settle();
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");
    // On screen the shader shows the red window behind it.
    assert_eq!(screenshot.pixel(160, 120)[..3], [255, 0, 0]);

    let mut capture = CaptureClient::connect(&mut c);
    let source = capture.toplevel_source(&mut c, "glass");
    let session = capture.session(&mut c, &source, false);
    let (image, events) = capture.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    c.save(&image, "glass-alone");
    // Alone: the background colour, no red anywhere.
    let bg = DEFAULT_BACKGROUND.to_array();
    let centre = image.pixel(100, 80);
    assert!(
        centre[..3]
            .iter()
            .zip(&bg[..3])
            .all(|(a, b)| a.abs_diff(*b) <= 2),
        "the window alone shows {centre:?}, the background is {bg:?}"
    );
    assert!(
        image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| !(p[0] > 200 && p[1] < 60)),
        "red reached the window's capture"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A paced material shader (`limen_materials_v1` version 6, 5 steps a
/// second) under an output capture that asks for frame after frame: the
/// capture gets one frame per step, no more, and the steps wake limen no
/// more often than without it: a capture does not drive frames.
#[test]
fn a_capture_does_not_drive_a_paced_shader_s_frames() {
    let dir = std::env::temp_dir().join(format!("limen-capture-paced-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let shader = dir.join("paced.wgsl");
    std::fs::write(
        &shader,
        "const MATERIAL_FPS: f32 = 5.0;\nfn material(m: MaterialIn) -> vec4<f32> {\n    return vec4<f32>(vec3<f32>(fract(material_time())), 1.0);\n}\n",
    )
    .unwrap();
    // The shader's GPU time is not what this is about: on lavapipe on a
    // busy machine the watchdog's usual budget switches it off (its frames
    // then stop, and so would the captures), as the other material tests
    // know.
    let mut c = Compositor::start_with("capture-paced", |o| {
        o.fallback_placement = true;
        o.size = SIZE;
        o.material_budget = Duration::from_secs(2);
    });
    let client = c.spawn_client(&[
        "--window",
        "glass=00000000",
        "--material",
        &format!("inset=0;shader={};flags=animated+paced", shader.display()),
    ]);
    c.wait_for_windows(&["glass"]);
    move_window(&mut c, "glass", rect(60, 40, 200, 160));
    c.run_until("the shader's answer", |c| {
        c.client(client).has_line("shader paced.wgsl ready")
    });
    c.run_for(Duration::from_millis(300));
    let wakes = || {
        limen::wakes::json()["woke"]["material-pace"]
            .as_u64()
            .unwrap_or(0)
    };
    let mut capture = CaptureClient::connect(&mut c);
    let source = capture.output_source(&mut c);
    let session = capture.session(&mut c, &source, false);
    let (_, events) = capture.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    let (before, started) = (wakes(), std::time::Instant::now());
    let mut frames = 0;
    while started.elapsed() < Duration::from_secs(2) {
        let (_, events) = capture.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
        assert!(events.ready, "{events:?}");
        frames += 1;
    }
    let secs = started.elapsed().as_secs_f64();
    let woke = wakes() - before;
    eprintln!("captured {frames} frames and {woke} pace wake-ups in {secs:.2} s");
    let most = (5.0 * secs).ceil() as u64 + 1;
    assert!(
        frames as u64 <= most,
        "{frames} captured frames in {secs:.2} s at 5 steps a second"
    );
    assert!(woke <= most, "{woke} pace wake-ups in {secs:.2} s");
    assert!(frames >= 5, "only {frames} captured frames in {secs:.2} s");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Copies pictures of a test to `$LIMEN_CAPTURE_PICTURES`, if set.
pub fn copy_pictures(_c: &Compositor, test: &str, labels: &[&str]) {
    let Some(dir) = std::env::var_os("LIMEN_CAPTURE_PICTURES") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    let _ = std::fs::create_dir_all(&dir);
    for label in labels {
        let name = format!("{test}-{label}.png");
        let _ = std::fs::copy(harness::artifacts_dir().join(&name), dir.join(&name));
    }
}

/// No new frame while nothing changes; a frame after a change. A window
/// capture is not due when only the window's place changed, and is due
/// when its content did.
#[test]
fn frames_come_only_after_a_change() {
    let mut c = start("capture-damage");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    let (first, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready, "the first frame comes at once");
    assert_same(&first, &c.frame(), "first");

    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&session, &buffer.buffer, SIZE);
    client.pump_for(&mut c, Duration::from_millis(300));
    assert!(
        !client.frame_events(&frame).finished(),
        "a frame of an unchanged scene"
    );
    // A move without a new size: one frame, nothing for the client to
    // redraw (a resize would show an intermediate frame first).
    move_window(&mut c, "green", rect(120, 0, 160, 240));
    let events = client.wait_frame(&mut c, &frame);
    assert!(events.ready);
    assert_same(&buffer.read_rgba(), &c.frame(), "after the change");
    // The damage since the first frame: where the green window was and is.
    assert_damage(&events.damage, [120, 0, SIZE.0 as i32, SIZE.1 as i32]);
    frame.destroy();

    // A window of the test client's own, so its content can change.
    let mut window = client.window(&mut c, "mine", [0, 0, 255, 255]);
    // Placed into a column after its first buffer: draw at that size.
    client.pump_for(&mut c, Duration::from_millis(50));
    client.paint(&mut c, &mut window, [0, 0, 255, 255]);
    c.wait_for_windows(&["mine"]);
    let source = client.toplevel_source(&mut c, "mine");
    let session = client.session(&mut c, &source, false);
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    harness::assert_pixel(&image, 5, 5, [255, 0, 0], 0);

    let size = client.session_events(&session).size.unwrap();
    let buffer = client.shm_buffer(size, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&session, &buffer.buffer, size);
    // Moving another window changes the output, not this window.
    move_window(&mut c, "green", rect(0, 0, 100, 100));
    client.pump_for(&mut c, Duration::from_millis(300));
    assert!(
        !client.frame_events(&frame).finished(),
        "a window frame although the window did not change"
    );
    client.paint(&mut c, &mut window, [0, 255, 0, 255]);
    let events = client.wait_frame(&mut c, &frame);
    assert!(events.ready, "{events:?}");
    harness::assert_pixel(&buffer.read_rgba(), 5, 5, [0, 255, 0], 0);
}

/// With the cursor on a cursor plane (`limen::cursor_plane`, the headless
/// backend's made-up one) the frame holds no cursor, but captures paint it
/// as before: a painted capture is the screen as composed with the cursor,
/// one without it the frame; a painted cursor that moves still makes the
/// next frame due (pointer motion makes frames while a capture waits).
#[test]
fn cursor_on_a_plane_is_still_painted_into_captures() {
    let mut c = Compositor::start_with("capture-cursor-plane", |o| {
        o.fallback_placement = true;
        o.size = SIZE;
        o.clients.draw_cursor = true;
    });
    two_windows(&mut c);
    c.state.pointer_to(100.0, 100.0);
    c.settle();
    let composed = c.frame();
    c.state.headless_fake_cursor_plane(Some((64, 64)));
    c.settle();
    let plane = |c: &Compositor| {
        c.state
            .backend
            .as_headless()
            .unwrap()
            .fake_cursor_plane("HEADLESS-1")
            .and_then(|p| p.shown.clone())
    };
    assert!(plane(&c).is_some(), "the cursor on the plane");
    let output = c.state.scene.primary_output().unwrap().clone();
    let raw = c
        .state
        .backend
        .read_last_frame(&c.state.renderer.gpu, &output)
        .unwrap();
    c.save(&raw, "frame-without-cursor");
    assert!(
        max_difference(&raw, &composed).0 > 0,
        "the frame has no cursor"
    );

    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let painted = client.session(&mut c, &source, true);
    let (image, _) = client.capture_shm(&mut c, &painted, wl_shm::Format::Xrgb8888);
    c.save(&image, "painted");
    assert_same(&image, &composed, "painted with the cursor on a plane");
    let plain = client.session(&mut c, &source, false);
    let (image, _) = client.capture_shm(&mut c, &plain, wl_shm::Format::Xrgb8888);
    assert_same(&image, &raw, "not painted");

    // A painted cursor that moves makes the next frame due, plane or not.
    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&painted, &buffer.buffer, SIZE);
    client.pump_for(&mut c, Duration::from_millis(200));
    assert!(!client.frame_events(&frame).finished());
    c.state.pointer_to(40.0, 30.0);
    assert!(client.wait_frame(&mut c, &frame).ready);
    c.settle();
    let moved = buffer.read_rgba();
    assert!(
        max_difference(&moved, &raw).0 > 0,
        "the moved cursor is painted"
    );
    assert_eq!(
        plane(&c).map(|p| p.position.0 < 40),
        Some(true),
        "the plane followed too"
    );
}

/// Cursors: painted in only when asked, as the screen shows them (the same
/// picture, byte for byte, in output and window captures), and as a cursor
/// session of their own with position, hotspot and the screen's image.
#[test]
fn cursor_modes() {
    let mut c = Compositor::start_with("capture-cursor", |o| {
        o.fallback_placement = true;
        o.size = SIZE;
        // The screen draws the cursor here, so that captures can be
        // compared with it.
        o.clients.draw_cursor = true;
    });
    two_windows(&mut c);
    c.state.pointer_to(100.0, 100.0);
    c.settle();
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");
    let (theme, factor) = c.state.clients.cursor.named_image(
        &c.state.renderer,
        smithay::input::pointer::CursorIcon::Default,
        1.0,
    );
    let hotspot = (
        (f64::from(theme.hotspot.0) * factor).round() as i32,
        (f64::from(theme.hotspot.1) * factor).round() as i32,
    );
    let theme_size = (
        (f64::from(theme.width) * factor).round() as u32,
        (f64::from(theme.height) * factor).round() as u32,
    );
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);

    // Painted: the screen, cursor and all.
    let painted = client.session(&mut c, &source, true);
    let (image, _) = client.capture_shm(&mut c, &painted, wl_shm::Format::Xrgb8888);
    c.save(&image, "painted");
    assert_same(&image, &screenshot, "with the cursor");

    // Not painted: the screen without the cursor (the window under it).
    let plain = client.session(&mut c, &source, false);
    let (image, _) = client.capture_shm(&mut c, &plain, wl_shm::Format::Xrgb8888);
    c.save(&image, "plain");
    let (left, top) = (100 - hotspot.0, 100 - hotspot.1);
    let differs = (0..theme_size.1 as i32)
        .flat_map(|y| (0..theme_size.0 as i32).map(move |x| (x, y)))
        .filter(|(x, y)| {
            let (x, y) = ((left + x) as u32, (top + y) as u32);
            image.pixel(x, y)[..3] != screenshot.pixel(x, y)[..3]
        })
        .count();
    assert!(differs > 10, "the screen's cursor is in the frame");
    for y in top.max(0)..(top + theme_size.1 as i32).min(240) {
        for x in left.max(0)..(left + theme_size.0 as i32).min(160) {
            harness::assert_pixel(&image, x as u32, y as u32, [255, 0, 0], 0);
        }
    }
    assert_same(
        &crop(&image, 0, 0, 90, 240),
        &crop(&screenshot, 0, 0, 90, 240),
        "left",
    );

    // A painted cursor that moves makes the next frame due.
    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&painted, &buffer.buffer, SIZE);
    client.pump_for(&mut c, Duration::from_millis(200));
    assert!(!client.frame_events(&frame).finished());
    c.state.pointer_to(40.0, 30.0);
    assert!(client.wait_frame(&mut c, &frame).ready);
    c.settle();
    assert_same(&buffer.read_rgba(), &c.frame(), "the moved cursor");

    // A window capture paints the same picture where the pointer is over
    // the window (green, x 160 to 320, drawn as captured).
    c.state.pointer_to(230.0, 90.0);
    c.settle();
    let screenshot = c.frame();
    let green = client.toplevel_source(&mut c, "green");
    let window = client.session(&mut c, &green, true);
    let (image, _) = client.capture_shm(&mut c, &window, wl_shm::Format::Xrgb8888);
    c.save(&image, "window-painted");
    assert_same(
        &image,
        &crop(&screenshot, 160, 0, 160, 240),
        "the window with the cursor",
    );

    // A cursor session on the output: the screen's hotspot.
    c.state.pointer_to(40.0, 30.0);
    let cursor_session = client.cursor_session(&mut c, &source);
    client.pump_until(&mut c, "the cursor's position", |s| {
        s.cursors[&cursor_session.id()].position.is_some()
    });
    let events = client.state.cursors[&cursor_session.id()].clone();
    assert_eq!(
        events.log,
        [
            "enter".to_string(),
            "position 40 30".into(),
            format!("hotspot {} {}", hotspot.0, hotspot.1)
        ]
    );
    c.state.pointer_to(150.0, 120.0);
    client.pump_until(&mut c, "the cursor to move", |s| {
        s.cursors[&cursor_session.id()].position == Some((150, 120))
    });
    // Its image: the theme's, as the screen draws it.
    let image_session = cursor_session.get_capture_session(&client.qh, ());
    client
        .state
        .sessions
        .insert(image_session.id(), Default::default());
    client.pump_until(&mut c, "the cursor image constraints", |s| {
        s.sessions[&image_session.id()].done > 0
    });
    let constraints = client.session_events(&image_session);
    assert_eq!(constraints.size, Some(theme_size));
    assert_eq!(constraints.shm_formats, [ARGB8888]);
    assert!(constraints.dmabuf_device.is_none());
    let buffer = client.shm_buffer(theme_size, wl_shm::Format::Argb8888);
    let frame = client.capture(&image_session, &buffer.buffer, theme_size);
    assert!(client.wait_frame(&mut c, &frame).ready);
    assert_eq!(
        buffer.read_raw(),
        cursor::resample(&theme.pixels, (theme.width, theme.height), theme_size)
    );
    // The same picture again: no new frame.
    frame.destroy();
    let frame = client.capture(&image_session, &buffer.buffer, theme_size);
    client.pump_for(&mut c, Duration::from_millis(200));
    assert!(!client.frame_events(&frame).finished());

    // A cursor session on the green window (x 160 to 320): the pointer is
    // over it, then leaves.
    c.state.pointer_to(10.0, 50.0);
    let window_cursor = client.cursor_session(&mut c, &green);
    client.pump_for(&mut c, Duration::from_millis(50));
    assert!(client.state.cursors[&window_cursor.id()].log.is_empty());
    c.state.pointer_to(200.0, 50.0);
    client.pump_until(&mut c, "the cursor over green", |s| {
        s.cursors[&window_cursor.id()].position.is_some()
    });
    assert_eq!(
        client.state.cursors[&window_cursor.id()].log,
        [
            "enter".to_string(),
            "position 40 50".into(),
            format!("hotspot {} {}", hotspot.0, hotspot.1)
        ]
    );
    c.state.pointer_to(10.0, 50.0);
    client.pump_until(&mut c, "the cursor to leave green", |s| {
        !s.cursors[&window_cursor.id()].inside
    });
    assert_eq!(
        client.state.cursors[&window_cursor.id()]
            .log
            .last()
            .unwrap(),
        "leave"
    );
}

/// Clients that go away mid-capture, a captured window that goes away, and
/// the compositor carrying on.
#[test]
fn clients_vanishing_mid_capture() {
    let mut c = start("capture-vanish");
    two_windows(&mut c);

    // A frame waiting for a change, then the client is gone.
    {
        let mut client = CaptureClient::connect(&mut c);
        let source = client.output_source(&mut c);
        let session = client.session(&mut c, &source, false);
        let _ = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
        let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
        let _frame = client.capture(&session, &buffer.buffer, SIZE);
        client.roundtrip(&mut c);
        assert_eq!(c.state.capture_counts().outputs.get("HEADLESS-1"), Some(&1));
    }
    // A frame asked for and the client gone before it was served or while
    // the GPU copies it.
    for wait in [Duration::ZERO, Duration::from_millis(8)] {
        let mut client = CaptureClient::connect(&mut c);
        let source = client.output_source(&mut c);
        let session = client.session(&mut c, &source, true);
        let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
        let _frame = client.capture(&session, &buffer.buffer, SIZE);
        client.conn.flush().unwrap();
        c.dispatch(wait);
        drop(client);
    }
    c.run_until("the sessions to go", |c| {
        c.state.capture_counts().is_empty() && c.state.capture.in_flight() == 0
    });

    // The captured window goes away: the session stops, its frame fails.
    let mut client = CaptureClient::connect(&mut c);
    let source = client.toplevel_source(&mut c, "red");
    let session = client.session(&mut c, &source, false);
    let (_, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    let size = client.session_events(&session).size.unwrap();
    let buffer = client.shm_buffer(size, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&session, &buffer.buffer, size);
    client.roundtrip(&mut c);
    assert_eq!(c.state.capture_counts().windows.len(), 1);
    c.client(0).terminate();
    let events = client.wait_frame(&mut c, &frame);
    assert_eq!(events.failed, Some(STOPPED));
    assert!(client.session_events(&session).stopped);
    let red = client
        .state
        .toplevels
        .iter()
        .find(|t| t.app_id == "red")
        .unwrap();
    assert!(red.closed, "the toplevel list closed it");
    assert!(c.state.capture_counts().windows.is_empty());

    // Still capturing fine.
    c.settle();
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    assert_same(&image, &c.frame(), "after the others went");
}

/// Many sessions at once, from two clients, on the output and on windows:
/// every frame arrives and is right, and the counts say who is captured.
#[test]
fn many_sessions() {
    let mut c = start("capture-many");
    two_windows(&mut c);
    let screenshot = c.frame();
    let mut a = CaptureClient::connect(&mut c);
    let mut b = CaptureClient::connect(&mut c);
    let mut sessions = Vec::new();
    for i in 0..12 {
        let client = if i % 2 == 0 { &mut a } else { &mut b };
        let source = client.output_source(&mut c);
        let session = client.session(&mut c, &source, false);
        sessions.push((i % 2, session, SIZE, None));
    }
    for (i, app_id) in ["red", "green", "red", "green"].iter().enumerate() {
        let client = if i % 2 == 0 { &mut a } else { &mut b };
        let source = client.toplevel_source(&mut c, app_id);
        let session = client.session(&mut c, &source, false);
        let size = client.session_events(&session).size.unwrap();
        sessions.push((i % 2, session, size, Some(*app_id)));
    }
    let counts = c.state.capture_counts();
    assert_eq!(counts.outputs.get("HEADLESS-1"), Some(&12));
    assert_eq!(counts.windows.values().sum::<usize>(), 4);
    let state = c.state.debug_state();
    assert_eq!(state["capture"]["outputs"]["HEADLESS-1"], 12);
    let red = c.window_id("red").0.to_string();
    assert_eq!(state["capture"]["windows"][&red], 2);

    // All frames at once.
    let mut frames = Vec::new();
    for (owner, session, size, app_id) in &sessions {
        let client = if *owner == 0 { &mut a } else { &mut b };
        let buffer = client.shm_buffer(*size, wl_shm::Format::Xrgb8888);
        let frame = client.capture(session, &buffer.buffer, *size);
        frames.push((*owner, frame, buffer, *app_id));
    }
    for (owner, frame, buffer, app_id) in &frames {
        let (client, other) = if *owner == 0 {
            (&mut a, &mut b)
        } else {
            (&mut b, &mut a)
        };
        let id = frame.id();
        client.pump_until(&mut c, "every frame", |s| s.frames[&id].finished());
        other.roundtrip(&mut c);
        assert!(client.frame_events(frame).ready);
        let image = buffer.read_rgba();
        match app_id {
            None => assert_same(&image, &screenshot, "an output session"),
            Some("red") => harness::assert_pixel(&image, 10, 10, [255, 0, 0], 0),
            Some(_) => harness::assert_pixel(&image, 10, 10, [0, 255, 0], 0),
        }
    }

    for (owner, session, ..) in &sessions {
        session.destroy();
        let client = if *owner == 0 { &mut a } else { &mut b };
        client.roundtrip(&mut c);
    }
    assert!(c.state.capture_counts().is_empty());
}

/// Buffers that do not fit fail with `buffer_constraints`; a window that
/// changes size sends new constraints.
#[test]
fn buffer_constraints() {
    let mut c = start("capture-constraints");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    let buffer = client.shm_buffer((100, 100), wl_shm::Format::Xrgb8888);
    let frame = client.capture(&session, &buffer.buffer, (100, 100));
    assert_eq!(
        client.wait_frame(&mut c, &frame).failed,
        Some(BUFFER_CONSTRAINTS)
    );
    frame.destroy();

    let source = client.toplevel_source(&mut c, "red");
    let session = client.session(&mut c, &source, false);
    let before = client.session_events(&session);
    let red = c.window_geometry("red").size;
    assert_eq!(before.size, Some((red.w as u32, red.h as u32)));
    move_window(&mut c, "red", rect(0, 0, 120, 200));
    client.pump_until(&mut c, "new constraints", |s| {
        s.sessions[&session.id()].done > before.done
    });
    assert_eq!(client.session_events(&session).size, Some((120, 200)));
    let old_size = (red.w as u32, red.h as u32);
    let old = client.shm_buffer(old_size, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&session, &old.buffer, old_size);
    assert_eq!(
        client.wait_frame(&mut c, &frame).failed,
        Some(BUFFER_CONSTRAINTS)
    );
    frame.destroy();
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    assert_eq!((image.width, image.height), (120, 200));

    // Two frames of one session at once is a protocol error.
    let mut rude = CaptureClient::connect(&mut c);
    let source = rude.output_source(&mut c);
    let session = rude.session(&mut c, &source, false);
    let _a = session.create_frame(&rude.qh, ());
    let _b = session.create_frame(&rude.qh, ());
    let err = rude.try_roundtrip(&mut c).expect_err("duplicate_frame");
    assert!(err.contains("rotocol"), "{err}");
}

/// A pixel of the session under the lock: the red and green windows and
/// limen's blue-grey background all have red or green in them; the lock
/// is pure blue.
pub fn session_pixels(image: &RgbaImage) -> usize {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[0] > 12 || p[1] > 12)
        .count()
}

/// The lock's colour: opaque blue.
pub const LOCK_BLUE: u32 = 0xff_00_00_ff;

/// Locks the session with a real lock client (`tests/lock/client.rs`)
/// whose surface is opaque blue, and waits until it is on screen.
pub fn lock_session(c: &mut Compositor) -> lock_client::LockClient {
    let mut lock = lock_client::LockClient::connect(c);
    lock.lock();
    lock.make_surfaces();
    lock.roundtrip(c).unwrap();
    lock.draw(LOCK_BLUE);
    lock.run_until(c, "locked and drawn", |s, c| {
        s.locked
            && c.state.frame_is_current()
            && c.state.scene.lock.entries().iter().any(|e| {
                limen::scene::tree::surface_size(e.surface.wl_surface()).w == SIZE.0 as i32
            })
    });
    c.settle();
    lock
}

/// While the session is locked (a real lock client, `ext-session-lock-v1`)
/// a window capture gives no session pixel: it is black; a capture already
/// on the GPU when the lock comes never reaches its client; a window that
/// changes gives no new frame. After the unlock the window is there again.
#[test]
fn capture_while_locked_gives_no_session_pixels() {
    let mut c = start("capture-locked");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    let window = client.toplevel_source(&mut c, "red");
    let window_session = client.session(&mut c, &window, true);
    let output = client.output_source(&mut c);
    let (_, events) = client.capture_shm(&mut c, &window_session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    let size = client.session_events(&window_session).size.unwrap();

    // A capture on the GPU when the lock comes: its frame was served
    // (submitted) but not handed out yet.
    let in_flight_session = client.session(&mut c, &output, false);
    let marker = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    marker.fill([0x11, 0x22, 0x33, 0xff]);
    // (Connected first: its round trip runs the whole loop.)
    let mut lock = lock_client::LockClient::connect(&mut c);
    let in_flight = client.capture(&in_flight_session, &marker.buffer, SIZE);
    client.conn.flush().unwrap();
    let deadline = std::time::Instant::now() + harness::TIMEOUT;
    // The loop alone (no `after_dispatch`, which polls the GPU): the frame
    // is served and stays in flight.
    while c.state.capture.in_flight() == 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "the frame was never served"
        );
        c.event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut c.state)
            .unwrap();
    }
    // The lock request, handled by the loop alone too: the capture on the
    // GPU is cancelled when the lock begins, before anything is handed out.
    lock.lock();
    lock.conn.flush().unwrap();
    while !c.state.scene.lock.is_locked() {
        assert!(
            std::time::Instant::now() < deadline,
            "the lock request was never handled"
        );
        c.event_loop
            .dispatch(Some(Duration::from_millis(5)), &mut c.state)
            .unwrap();
    }
    assert_eq!(c.state.capture_policy(), CapturePolicy::LockSurfacesOnly);
    let events = client.wait_frame(&mut c, &in_flight);
    assert_eq!(
        events.failed,
        Some(0),
        "the frame from before the lock: {events:?}"
    );
    assert!(
        marker
            .read_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| *p == [0x11, 0x22, 0x33, 0xff]),
        "pixels from before the lock reached the client's buffer"
    );
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(LOCK_BLUE);
    lock.run_until(&mut c, "locked", |s, _| s.locked);

    // The window: black, cursor and all.
    c.state.pointer_to(20.0, 20.0);
    let buffer = client.shm_buffer(size, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&window_session, &buffer.buffer, size);
    assert!(client.wait_frame(&mut c, &frame).ready);
    let image = buffer.read_rgba();
    c.save(&image, "locked-window");
    assert!(
        image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 0, 0]),
        "the window capture while locked is not black"
    );
    frame.destroy();
    // The window changes while locked: still nothing of it.
    let buffer = client.shm_buffer(size, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&window_session, &buffer.buffer, size);
    move_window(&mut c, "green", rect(100, 0, 160, 240));
    client.pump_for(&mut c, Duration::from_millis(200));
    assert!(
        !client.frame_events(&frame).finished(),
        "a black frame again"
    );

    // Unlocked: the window is back.
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.capture_policy(), CapturePolicy::Everything);
    assert!(client.wait_frame(&mut c, &frame).ready);
    harness::assert_pixel(&buffer.read_rgba(), 100, 100, [255, 0, 0], 0);
}

/// An output captured while locked shows only the lock surfaces, through
/// `ext-image-copy-capture-v1` and `wlr-screencopy-unstable-v1` (whole and a
/// region, `copy_with_damage` too), into shm. After the unlock the session
/// is captured again. (Into dmabufs: `dmabuf.rs`.)
#[test]
fn output_capture_while_locked_shows_only_the_lock() {
    let mut c = start("capture-locked-output");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    let output = client.output_source(&mut c);
    // limen's own cursor is not the session's, but it is white: the
    // sessions here leave it out.
    let session = client.session(&mut c, &output, false);
    let (before, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    assert!(session_pixels(&before) > 1000);
    // A wlr copy_with_damage history from before the lock.
    let damaged = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    let frame = client.wlr_frame(&mut c, false, None);
    frame.copy_with_damage(&damaged.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);

    let mut lock = lock_session(&mut c);
    c.state.pointer_to(100.0, 100.0);
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");
    assert_eq!(session_pixels(&screenshot), 0);

    let check = |image: &RgbaImage, what: &str| {
        assert_eq!(
            session_pixels(image),
            0,
            "{what}: session pixels in a capture while locked"
        );
        assert!(
            image
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|p| p[..3] == [0, 0, 255])
                .count()
                > image.pixels.len() / 4 / 2,
            "{what}: the lock is not in the capture"
        );
    };
    // ext-image-copy-capture.
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready, "{events:?}");
    c.save(&image, "ext");
    check(&image, "ext-image-copy-capture");
    // A new session: its first frame comes at once.
    let argb_session = client.session(&mut c, &output, false);
    let (image, events) = client.capture_shm(&mut c, &argb_session, wl_shm::Format::Argb8888);
    assert!(events.ready, "{events:?}");
    check(&image, "ext-image-copy-capture ARGB");
    // wlr-screencopy: the whole output, a region, and with damage.
    let frame = client.wlr_frame(&mut c, false, None);
    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    let image = buffer.read_rgba();
    c.save(&image, "wlr");
    check(&image, "wlr-screencopy");
    let frame = client.wlr_frame(&mut c, false, Some([20, 20, 100, 60]));
    let buffer = client.shm_buffer((100, 60), wl_shm::Format::Xrgb8888);
    frame.copy(&buffer.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    check(&buffer.read_rgba(), "wlr-screencopy region");
    let frame = client.wlr_frame(&mut c, false, None);
    frame.copy_with_damage(&damaged.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    check(&damaged.read_rgba(), "wlr-screencopy with damage");

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.settle();
    let (after, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    assert!(
        session_pixels(&after) > 1000,
        "the session after the unlock"
    );
}

/// The toplevel list follows the scene: app ids and titles as the client
/// sets them, closed when the window goes.
#[test]
fn toplevel_list_follows_the_scene() {
    let mut c = start("capture-toplevels");
    let mut client = CaptureClient::connect(&mut c);
    let mut window = client.window(&mut c, "listed", [0, 0, 255, 255]);
    client.pump_for(&mut c, Duration::from_millis(50));
    client.paint(&mut c, &mut window, [0, 0, 255, 255]);
    c.wait_for_windows(&["listed"]);
    let toplevel = client.find_toplevel(&mut c, "listed");
    assert_eq!(toplevel.title, "listed title");
    assert_eq!(
        Some(toplevel.identifier.clone()),
        c.state.capture.toplevel_identifier(c.window_id("listed"))
    );
    // Unmapped: no longer listed.
    window.surface.attach(None, 0, 0);
    window.surface.commit();
    client.pump_until(&mut c, "the toplevel to close", |s| {
        s.toplevels.iter().any(|t| t.app_id == "listed" && t.closed)
    });
}

trait PopupCount {
    fn popups_shown(&self) -> usize;
}

impl PopupCount for limen::Limen {
    fn popups_shown(&self) -> usize {
        self.scene
            .visible_surfaces()
            .iter()
            .filter(|s| {
                smithay::wayland::compositor::with_states(&s.surface, |states| {
                    states.role == Some("xdg_popup")
                })
            })
            .count()
    }
}

/// Each output is a capture source of its own: a capture equals that
/// output's frame, in its mode's orientation, with its transform; an
/// output that goes away stops its sessions.
#[test]
fn each_output_is_a_source() {
    let mut c = Compositor::start_with("capture-outputs", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("320x240,320x240@2:transform=90").unwrap();
    });
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--layer",
        "band=00ff00",
        "--layer-output",
        "HEADLESS-2",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
    ]);
    c.wait_for_windows(&["red"]);
    c.run_until("the band", |c| c.state.scene.layers().any(|l| l.mapped));
    c.settle();
    let mut client = CaptureClient::connect(&mut c);
    for (index, name, transform) in [(0, "HEADLESS-1", 0), (1, "HEADLESS-2", 1)] {
        let source = client.output_source_at(&mut c, index);
        let session = client.session(&mut c, &source, false);
        assert_eq!(client.session_events(&session).size, Some((320, 240)));
        let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
        assert!(events.ready, "{name}: {events:?}");
        assert_eq!(events.transform, Some(transform), "{name}");
        let screenshot = c.output_frame(name);
        c.save(&image, &format!("capture-{name}"));
        assert_same(&image, &screenshot, name);
    }
    // The band is HEADLESS-2's top edge: upright the top 40 logical rows
    // (80 pixels), turned by 90 the rightmost 80 columns of the mode.
    let two = c.output_frame("HEADLESS-2");
    harness::assert_pixel(&two, 300, 120, [0, 255, 0], 1);
    harness::assert_pixel(&two, 200, 120, DEFAULT_BACKGROUND.to_array(), 1);

    // HEADLESS-2 goes: its session stops.
    let source = client.output_source_at(&mut c, 1);
    let session = client.session(&mut c, &source, false);
    c.state.headless_remove_output("HEADLESS-2").unwrap();
    let id = session.id();
    client.pump_until(&mut c, "the session stopped", |s| s.sessions[&id].stopped);
    assert_eq!(c.state.capture_counts().outputs.get("HEADLESS-2"), None);
}

/// An output's cursor session hears no pointer position
/// while the session is locked (where the pointer is over the lock, a PIN
/// pad, is not the capture client's), and again after the unlock.
#[test]
fn output_cursor_sessions_hear_nothing_while_locked() {
    let mut c = start("capture-cursor-locked");
    two_windows(&mut c);
    c.state.pointer_to(100.0, 100.0);
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let cursor_session = client.cursor_session(&mut c, &source);
    client.pump_until(&mut c, "the cursor's position", |s| {
        s.cursors[&cursor_session.id()].position.is_some()
    });
    let mut lock = lock_session(&mut c);
    client.pump_for(&mut c, Duration::from_millis(50));
    let mark = client.state.cursors[&cursor_session.id()].log.len();
    for (x, y) in [(20.0, 30.0), (150.0, 120.0), (60.0, 200.0)] {
        c.state.pointer_to(x, y);
        client.pump_for(&mut c, Duration::from_millis(30));
    }
    let log = client.state.cursors[&cursor_session.id()].log[mark..].to_vec();
    assert!(
        log.iter().all(|l| !l.starts_with("position")),
        "the pointer over the lock was told: {log:?}"
    );
    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    c.state.pointer_to(40.0, 30.0);
    client.pump_until(&mut c, "the position after the unlock", |s| {
        s.cursors[&cursor_session.id()].position == Some((40, 30))
    });
}

/// Found in a soak run: a capture whose images the card has no memory for
/// (`render::memory`, its test hook) fails to its client with `failed`, and
/// nothing invalid is kept: the client's next capture into the same session
/// is whole and equals the screenshot. The compositor's frames go on, with
/// no GPU error.
#[test]
fn a_capture_the_card_has_no_memory_for_fails_cleanly() {
    use limen::render::memory::AllocClass;
    const UNKNOWN: u32 = 0;
    let mut c = start("capture-oom");
    two_windows(&mut c);
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    c.state.renderer.memory.fail_next(AllocClass::Capture, 1);
    let (_, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert_eq!(events.failed, Some(UNKNOWN), "{events:?}");
    assert!(!events.ready);
    assert_eq!(
        c.state.renderer.memory.refused_count(AllocClass::Capture),
        1
    );

    let screenshot = c.frame();
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready, "the next capture: {events:?}");
    assert_same(&image, &screenshot, "the capture after the refused one");
    assert_eq!(c.state.renderer.gpu_errors.total, 0);
}

/// A window manager that enabled `capture_marks` hears `cast` when a window
/// is shared alone: not for its first frame (a screenshot), once a second
/// frame is asked for (before the window changes), and 0 again when the
/// session goes. One that did not
/// enable it hears nothing.
#[test]
fn a_window_being_cast_is_told_to_the_window_manager() {
    use limen_protocols::window_management::client::limen_window_manager_v1::Capabilities;
    let mut c = start("capture-marks");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        let ids: Vec<String> = wm
            .windows
            .iter()
            .filter(|w| !w.closed)
            .filter_map(|w| w.app_id.clone())
            .collect();
        for app_id in ids {
            wm.place(&app_id, qh, (0, 0, 160, 120));
        }
    }));
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    let caps = c.wm(wm).state.capabilities.unwrap();
    assert!(caps & Capabilities::CaptureMarks.bits() != 0, "{caps:#x}");
    let said = |c: &mut Compositor| -> Vec<String> {
        c.wm(wm)
            .state
            .log
            .iter()
            .filter(|l| l.contains("Cast"))
            .cloned()
            .collect()
    };

    let mut client = CaptureClient::connect(&mut c);
    let mut window = client.window(&mut c, "mine", [0, 0, 255, 255]);
    client.pump_for(&mut c, Duration::from_millis(50));
    client.paint(&mut c, &mut window, [0, 0, 255, 255]);
    c.wait_for_windows(&["mine"]);
    let source = client.toplevel_source(&mut c, "mine");

    // Not enabled: a cast is not told.
    let session = client.session(&mut c, &source, false);
    let (_, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    client.paint(&mut c, &mut window, [0, 255, 0, 255]);
    let (_, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    c.run_for(Duration::from_millis(200));
    assert!(
        said(&mut c).is_empty(),
        "told before it was asked for: {:?}",
        said(&mut c)
    );
    session.destroy();
    client.pump_for(&mut c, Duration::from_millis(50));

    c.wm(wm)
        .state
        .manager()
        .enable_features(Capabilities::CaptureMarks);
    c.run_for(Duration::from_millis(100));
    // One frame: a screenshot, not a cast.
    let session = client.session(&mut c, &source, false);
    let (_, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    c.run_for(Duration::from_millis(200));
    assert!(
        said(&mut c).is_empty(),
        "a single frame counted: {:?}",
        said(&mut c)
    );
    // A second frame asked for: shared, though the window has not changed
    // and the frame waits for a change (a document shown in a call).
    let size = client.session_events(&session).size.unwrap();
    let buffer = client.shm_buffer(size, wl_shm::Format::Xrgb8888);
    let frame = client.capture(&session, &buffer.buffer, size);
    client.roundtrip(&mut c);
    c.run_until("the cast", |c| {
        said(c).iter().any(|l| l.contains("sessions: 1"))
    });
    assert!(
        !client.frame_events(&frame).ready,
        "the frame came without a change"
    );
    client.paint(&mut c, &mut window, [255, 0, 0, 255]);
    assert!(client.wait_frame(&mut c, &frame).ready);
    frame.destroy();
    // The session goes: no longer shared.
    session.destroy();
    client.pump_for(&mut c, Duration::from_millis(50));
    c.run_until("the cast's end", |c| {
        said(c).iter().any(|l| l.contains("sessions: 0"))
    });
    assert_eq!(said(&mut c).len(), 2, "{:?}", said(&mut c));
}

/// What the person is shown of captures, told to a window manager that
/// enabled `capture_state` (`screen_capture`): one capture per client and
/// source, of either protocol; a cursor session does not count; a capture
/// counts for `shown_after` past its end, so a single screenshot is told
/// too; a client that dies ends its captures. One that did not enable it
/// hears nothing.
#[test]
fn live_captures_are_told_to_the_window_manager() {
    use limen_protocols::window_management::client::limen_window_manager_v1::Capabilities;
    assert_eq!(limen::capture::SHOWN_AFTER, Duration::from_secs(3));
    let mut c = start("capture-state");
    c.state.capture.shown_after = Duration::from_millis(300);
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        let ids: Vec<String> = wm
            .windows
            .iter()
            .filter(|w| !w.closed)
            .filter_map(|w| w.app_id.clone())
            .collect();
        for app_id in ids {
            wm.place(&app_id, qh, (0, 0, 160, 120));
        }
    }));
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    let caps = c.wm(wm).state.capabilities.unwrap();
    assert!(caps & Capabilities::CaptureState.bits() != 0, "{caps:#x}");
    let told = |c: &mut Compositor| -> Vec<String> {
        c.wm(wm)
            .state
            .log
            .iter()
            .filter(|l| l.starts_with("ScreenCapture"))
            .cloned()
            .collect()
    };
    let now = |outputs: u32, windows: u32| {
        move |c: &mut Compositor| {
            told(c).last().map(String::as_str)
                == Some(
                    format!("ScreenCapture {{ outputs: {outputs}, windows: {windows} }}").as_str(),
                )
        }
    };

    let mut a = CaptureClient::connect(&mut c);
    let mut window = a.window(&mut c, "mine", [0, 0, 255, 255]);
    a.pump_for(&mut c, Duration::from_millis(50));
    a.paint(&mut c, &mut window, [0, 0, 255, 255]);
    c.wait_for_windows(&["mine"]);
    let output = a.output_source(&mut c);

    // Not enabled: counted, not told.
    let first = a.session(&mut c, &output, false);
    assert_eq!(c.state.capture_shared(), [1, 0]);
    c.run_for(Duration::from_millis(100));
    assert!(told(&mut c).is_empty(), "{:?}", told(&mut c));

    // Enabled: told with the next update.
    c.wm(wm)
        .state
        .manager()
        .enable_features(Capabilities::CaptureState);
    c.run_until("the first count", now(1, 0));
    // A second session of the same client and output is the same capture;
    // a cursor session is none.
    let second = a.session(&mut c, &output, false);
    let cursor = a.cursor_session(&mut c, &output);
    assert_eq!(c.state.capture_shared(), [1, 0]);

    {
        // Another client: the window alone, and the output through
        // wlr-screencopy.
        let mut b = CaptureClient::connect(&mut c);
        let mine = b.toplevel_source(&mut c, "mine");
        let _session = b.session(&mut c, &mine, false);
        c.run_until("the window", now(1, 1));
        let frame = b.wlr_frame(&mut c, false, None);
        let buffer = b.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
        frame.copy(&buffer.buffer);
        assert!(b.wait_wlr(&mut c, &frame).ready);
        c.run_until("two outputs and a window", now(2, 1));
        assert_eq!(c.state.debug_state()["capture"]["shared"]["outputs"], 2);

        // The first client's sessions end: held a moment, then gone.
        first.destroy();
        second.destroy();
        cursor.destroy();
        a.roundtrip(&mut c);
        assert_eq!(c.state.capture_shared(), [2, 1], "held past its end");
        c.run_until("the first client's end", now(1, 1));
        // The second client dies with its session and its frame.
        drop(b);
    }
    c.run_until("the second client's end", now(0, 0));
    assert_eq!(c.state.capture_shared(), [0, 0]);

    // A single screenshot: told, held, then gone.
    let before = told(&mut c).len();
    let shot = a.session(&mut c, &output, false);
    let (_, events) = a.capture_shm(&mut c, &shot, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    shot.destroy();
    a.roundtrip(&mut c);
    c.run_until("the screenshot's end", |c| told(c).len() >= before + 2);
    assert_eq!(
        told(&mut c)[before..],
        [
            "ScreenCapture { outputs: 1, windows: 0 }",
            "ScreenCapture { outputs: 0, windows: 0 }"
        ]
    );
    // Nothing more is told.
    c.run_for(Duration::from_millis(400));
    assert_eq!(told(&mut c).len(), before + 2);
}

/// A secret window's plate in a capture: sRGB 46 grey (`PLATE`).
const PLATE: [u8; 3] = [46, 46, 46];

/// Whether every pixel of `image` inside x0..x1, y0..y1 is `rgb` (within 1).
fn all_of(image: &RgbaImage, (x0, y0, x1, y1): (u32, u32, u32, u32), rgb: [u8; 3]) -> bool {
    (y0..y1).all(|y| {
        (x0..x1).all(|x| {
            let p = image.pixel(x, y);
            (0..3).all(|i| p[i].abs_diff(rgb[i]) <= 1)
        })
    })
}

/// Whether any pixel of `image` is `rgb` (exactly).
fn any_of(image: &RgbaImage, rgb: [u8; 3]) -> bool {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .any(|p| p[..3] == rgb)
}

/// A window marked secret by the window manager, and a password prompt by
/// its app id, are plain plates in every capture (an output's through both
/// protocols, a cast's later frames, the window's own) while the screen
/// shows them; unmarked, or with `[capture] hide_secret` off, they show.
#[test]
fn secret_windows_are_plates_in_captures() {
    let mut c = start("capture-secret");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        for (app_id, rect) in [
            ("red", (0, 0, 160, 240)),
            ("keeper", (160, 0, 160, 120)),
            ("pinentry-qt", (160, 120, 160, 120)),
        ] {
            if wm.window_index(app_id).is_some() {
                wm.place(app_id, qh, rect);
            }
        }
    }));
    c.spawn_client(&[
        "--window",
        "red=ff0000",
        "--window",
        "keeper=00ff00",
        "--window",
        "pinentry-qt=0000ff",
    ]);
    c.wait_for_windows(&["red", "keeper", "pinentry-qt"]);
    c.wm(wm).state.window("keeper").object.set_secret(1);
    c.settle();
    let screenshot = c.frame();
    c.save(&screenshot, "screenshot");
    // On the screen: as they are.
    harness::assert_pixel(&screenshot, 240, 60, [0, 255, 0], 0);
    harness::assert_pixel(&screenshot, 240, 180, [0, 0, 255], 0);

    let keeper = (160, 0, 320, 120);
    let prompt = (160, 120, 320, 240);
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let check = |image: &RgbaImage, what: &str| {
        assert!(
            all_of(image, keeper, PLATE),
            "{what}: the secret window is not a plate"
        );
        assert!(
            all_of(image, prompt, PLATE),
            "{what}: the prompt is not a plate"
        );
        assert!(
            all_of(image, (0, 0, 160, 240), [255, 0, 0]),
            "{what}: the other window is not as it is"
        );
        assert!(
            !any_of(image, [0, 255, 0]) && !any_of(image, [0, 0, 255]),
            "{what}: a secret pixel"
        );
    };
    for format in [wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888] {
        let session = client.session(&mut c, &source, false);
        let (image, events) = client.capture_shm(&mut c, &session, format);
        assert!(events.ready, "{format:?}: {events:?}");
        c.save(&image, &format!("secret-{format:?}").to_lowercase());
        check(&image, &format!("{format:?}"));
    }
    // wlr-screencopy, whole and a region across both.
    let frame = client.wlr_frame(&mut c, false, None);
    let buffer = client.shm_buffer(SIZE, wl_shm::Format::Xrgb8888);
    frame.copy(&buffer.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    check(&buffer.read_rgba(), "wlr whole output");
    let frame = client.wlr_frame(&mut c, false, Some([100, 50, 120, 100]));
    let buffer = client.shm_buffer((120, 100), wl_shm::Format::Xrgb8888);
    frame.copy(&buffer.buffer);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    let region = buffer.read_rgba();
    assert!(
        all_of(&region, (60, 0, 120, 100), PLATE),
        "wlr region: the plate"
    );
    assert!(
        all_of(&region, (0, 0, 60, 100), [255, 0, 0]),
        "wlr region: the other window"
    );

    // A cast of the output: frame after frame, the plate stays.
    let session = client.session(&mut c, &source, false);
    let (first, _) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    check(&first, "a cast's first frame");
    move_window(&mut c, "red", rect(0, 0, 150, 240));
    let (second, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    assert!(
        all_of(&second, keeper, PLATE) && all_of(&second, prompt, PLATE),
        "a cast's later frame"
    );
    assert!(
        !any_of(&second, [0, 255, 0]) && !any_of(&second, [0, 0, 255]),
        "a cast's later frame: a secret pixel"
    );

    // The secret window captured alone: all plate.
    let alone = client.toplevel_source(&mut c, "keeper");
    let session = client.session(&mut c, &alone, false);
    let (image, events) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(events.ready);
    assert!(
        all_of(&image, (0, 0, image.width, image.height), PLATE),
        "the secret window alone"
    );

    // Unmarked: it shows (the prompt stays a plate, whatever the window
    // manager says).
    c.wm(wm).state.window("keeper").object.set_secret(0);
    c.wm(wm).state.window("pinentry-qt").object.set_secret(0);
    c.settle();
    let session = client.session(&mut c, &source, false);
    let (image, _) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert!(
        all_of(&image, keeper, [0, 255, 0]),
        "unmarked, the window shows"
    );
    assert!(all_of(&image, prompt, PLATE), "the prompt stays a plate");

    // With hide_secret off: the capture is the screenshot.
    c.wm(wm).state.window("keeper").object.set_secret(1);
    c.state.capture.hide_secret = false;
    c.settle();
    let session = client.session(&mut c, &source, false);
    let (image, _) = client.capture_shm(&mut c, &session, wl_shm::Format::Xrgb8888);
    assert_same(&image, &c.frame(), "hide_secret off");
}
