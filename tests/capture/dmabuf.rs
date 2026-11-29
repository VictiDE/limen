//! Captures into dmabufs, on a GPU: the client allocates buffers with
//! Vulkan from the modifiers the session offers (`tools/stub-client/gpu.rs`),
//! limen draws into them in place, and the test reads them back by
//! importing them into a second Vulkan device. On lavapipe (no DRM node)
//! sessions offer no dmabufs, which the shm tests check; these tests say
//! why they are skipped and pass. Run them with `LIMEN_TEST_GPU=hardware`.

use std::os::fd::AsFd;

use drm_fourcc::DrmFourcc;
use limen::{
    backend::drm::{
        alloc::{self, DmabufPlane},
        readback::read_texture,
    },
    render::{capture::RgbaImage, dmabuf::format_mapping},
};
use smithay::backend::allocator::Fourcc;
use wayland_client::{Proxy, protocol::wl_shm};

use crate::{
    SIZE,
    client::CaptureClient,
    gpu::GpuAllocator,
    gpu::GpuBuffer,
    harness::{Compositor, second_gpu},
    max_difference, start, two_windows,
};

/// One GPU test at a time. The compositor renders with the process's
/// shared device; the test's client allocates its dmabufs on the second
/// shared device (`harness::second_gpu`), which also reads the captures
/// back: an import of the dmabuf, independent of the device that wrote
/// it. Neither is opened or destroyed per test.
fn gpu_turn() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn skip(c: &Compositor, test: &str) -> bool {
    if c.state.capture.dmabuf_targets() {
        return false;
    }
    crate::support::skip::gpu(
        test,
        &format!(
            "captures cannot go into dmabufs on {}; run with LIMEN_TEST_GPU=hardware",
            c.state.renderer.gpu.info.name
        ),
    );
    true
}

/// Reads a dmabuf the compositor wrote, through another Vulkan device.
fn read_back(reader: &limen::render::GpuDevice, buffer: &GpuBuffer) -> RgbaImage {
    let fourcc = buffer.fourcc;
    let mapping = format_mapping(fourcc).expect("a known format");
    let dmabuf = alloc::Dmabuf {
        fd: buffer.fd.try_clone().unwrap(),
        size: buffer.size,
        fourcc: DrmFourcc::try_from(fourcc as u32).unwrap(),
        modifier: buffer.modifier,
        planes: buffer
            .planes
            .iter()
            .map(|p| DmabufPlane {
                offset: p.offset,
                stride: p.stride,
            })
            .collect(),
    };
    let texture = alloc::import_dmabuf(
        &reader.device,
        &dmabuf,
        mapping.wgpu,
        wgpu::TextureUsages::COPY_SRC,
        wgpu::TextureUses::COPY_SRC,
    )
    .expect("importing the captured dmabuf");
    read_texture(reader, &texture, false).expect("reading it back")
}

fn wl_buffer(
    client: &mut CaptureClient,
    buffer: &GpuBuffer,
) -> wayland_client::protocol::wl_buffer::WlBuffer {
    let planes: Vec<(u32, u32)> = buffer.planes.iter().map(|p| (p.offset, p.stride)).collect();
    client.dmabuf_buffer(
        buffer.fd.as_fd(),
        buffer.size,
        buffer.fourcc as u32,
        buffer.modifier,
        &planes,
    )
}

/// Every offered 8- and 10-bit format: the output captured into a dmabuf
/// equals the screenshot, byte for byte where an sRGB view is drawn
/// through; a buffer used again is imported once.
#[test]
fn output_capture_into_dmabufs_equals_the_screenshot() {
    let _turn = gpu_turn();
    let mut c = start("capture-dmabuf");
    if skip(&c, "output_capture_into_dmabufs_equals_the_screenshot") {
        return;
    }
    two_windows(&mut c);
    let screenshot = c.frame();
    let allocator = GpuAllocator::with_gpu(second_gpu()).expect("a Vulkan allocator");
    let reader = second_gpu();
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    let constraints = client.session_events(&session);
    assert!(constraints.dmabuf_device.is_some());
    assert!(!constraints.dmabuf_formats.is_empty());
    let mut checked = Vec::new();
    for (code, modifiers) in &constraints.dmabuf_formats {
        let Ok(fourcc) = Fourcc::try_from(*code) else {
            continue;
        };
        if format_mapping(fourcc).is_none() {
            crate::support::skip::skip(
                "capture into dmabufs",
                crate::support::skip::Need::Part,
                &format!("{fourcc:?}: the test allocator cannot make it"),
            );
            continue;
        }
        let buffer = allocator
            .allocate(fourcc, modifiers, SIZE)
            .unwrap_or_else(|e| panic!("allocating {fourcc:?}: {e}"));
        let wl = wl_buffer(&mut client, &buffer);
        // A session's first frame comes at once: one session per format.
        let session = client.session(&mut c, &source, false);
        let frame = client.capture(&session, &wl, SIZE);
        let events = client.wait_frame(&mut c, &frame);
        frame.destroy();
        assert!(events.ready, "{fourcc:?}: {events:?}");
        let image = read_back(&reader, &buffer);
        let srgb = c
            .state
            .capture
            .dmabuf_target_srgb(*code, buffer.modifier)
            .expect("an offered modifier");
        let tolerance = match (fourcc, srgb) {
            (Fourcc::Abgr2101010 | Fourcc::Xbgr2101010, _) => 3,
            (_, true) => 0,
            (_, false) => 2,
        };
        let (d, at) = max_difference(&image, &screenshot);
        eprintln!(
            "{fourcc:?} modifier {:#x} (sRGB view: {srgb}): max difference {d} at {at:?}",
            buffer.modifier
        );
        c.save(&image, &format!("{fourcc:?}").to_lowercase());
        assert!(d <= tolerance, "{fourcc:?}: differs by {d} at {at:?}");
        checked.push(fourcc);
    }
    assert!(checked.contains(&Fourcc::Xrgb8888), "XRGB8888 was checked");

    // The same buffer, many frames: one import.
    let buffer = allocator
        .allocate(
            Fourcc::Xrgb8888,
            &constraints
                .dmabuf_formats
                .iter()
                .find(|(f, _)| *f == Fourcc::Xrgb8888 as u32)
                .unwrap()
                .1,
            SIZE,
        )
        .unwrap();
    let wl = wl_buffer(&mut client, &buffer);
    let before = c.state.capture.dmabuf_imports();
    let session = client.session(&mut c, &source, false);
    for i in 0..10 {
        let frame = client.capture(&session, &wl, SIZE);
        if i > 0 {
            // Each frame after the first waits for a change.
            let id = c.window_id(if i % 2 == 0 { "red" } else { "green" });
            // Moves without a new size: one frame each, nothing for the
            // client to redraw.
            let g = c.window_geometry(if i % 2 == 0 { "red" } else { "green" });
            let dx = if i % 4 < 2 { 4 } else { -4 };
            c.state
                .set_window_geometry(id, crate::rect(g.loc.x + dx, g.loc.y, g.size.w, g.size.h));
        }
        assert!(client.wait_frame(&mut c, &frame).ready);
        frame.destroy();
    }
    assert_eq!(c.state.capture.dmabuf_imports(), before + 1);
    c.settle();
    let (d, at) = max_difference(&read_back(&reader, &buffer), &c.frame());
    assert_eq!(d, 0, "the last frame differs by {d} at {at:?}");
}

/// A window captured into a dmabuf equals the same window captured into
/// shm.
#[test]
fn window_capture_into_a_dmabuf() {
    let _turn = gpu_turn();
    let mut c = start("capture-dmabuf-window");
    if skip(&c, "window_capture_into_a_dmabuf") {
        return;
    }
    two_windows(&mut c);
    let allocator = GpuAllocator::with_gpu(second_gpu()).expect("a Vulkan allocator");
    let reader = second_gpu();
    let mut client = CaptureClient::connect(&mut c);
    let source = client.toplevel_source(&mut c, "green");
    let session = client.session(&mut c, &source, false);
    let constraints = client.session_events(&session);
    let size = constraints.size.unwrap();
    let modifiers = &constraints
        .dmabuf_formats
        .iter()
        .find(|(f, _)| *f == Fourcc::Xrgb8888 as u32)
        .expect("XRGB8888 offered")
        .1;
    let buffer = allocator
        .allocate(Fourcc::Xrgb8888, modifiers, size)
        .unwrap();
    let wl = wl_buffer(&mut client, &buffer);
    let frame = client.capture(&session, &wl, size);
    assert!(client.wait_frame(&mut c, &frame).ready);
    let image = read_back(&reader, &buffer);
    let shm_session = client.session(&mut c, &source, false);
    let (shm, _) = client.capture_shm(&mut c, &shm_session, wl_shm::Format::Xrgb8888);
    let (d, at) = max_difference(&image, &shm);
    assert!(d <= 2, "the dmabuf differs from shm by {d} at {at:?}");
}

/// wlr-screencopy into a dmabuf.
#[test]
fn wlr_screencopy_into_a_dmabuf() {
    let _turn = gpu_turn();
    let mut c = start("capture-dmabuf-wlr");
    if skip(&c, "wlr_screencopy_into_a_dmabuf") {
        return;
    }
    two_windows(&mut c);
    let screenshot = c.frame();
    let allocator = GpuAllocator::with_gpu(second_gpu()).expect("a Vulkan allocator");
    let reader = second_gpu();
    let mut client = CaptureClient::connect(&mut c);
    let frame = client.wlr_frame(&mut c, false, None);
    let events = client.wlr_events(&frame);
    assert_eq!(
        events.linux_dmabuf,
        Some((Fourcc::Xrgb8888 as u32, SIZE.0, SIZE.1))
    );
    // Any modifier the compositor can draw into; the session lists them.
    let source = client.output_source(&mut c);
    let session = client.session(&mut c, &source, false);
    let modifiers = client
        .session_events(&session)
        .dmabuf_formats
        .into_iter()
        .find(|(f, _)| *f == Fourcc::Xrgb8888 as u32)
        .unwrap()
        .1;
    let buffer = allocator
        .allocate(Fourcc::Xrgb8888, &modifiers, SIZE)
        .unwrap();
    let wl = wl_buffer(&mut client, &buffer);
    frame.copy(&wl);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    let (d, at) = max_difference(&read_back(&reader, &buffer), &screenshot);
    assert!(d <= 2, "differs by {d} at {at:?}");
    let _ = frame.id();
}

/// While locked, an output captured into a dmabuf (`ext-image-copy-capture`
/// and `wlr-screencopy`) shows only the lock surfaces; a window captured
/// into one is black.
#[test]
fn captures_into_dmabufs_while_locked_show_only_the_lock() {
    let _turn = gpu_turn();
    let mut c = start("capture-dmabuf-locked");
    if skip(&c, "captures_into_dmabufs_while_locked_show_only_the_lock") {
        return;
    }
    two_windows(&mut c);
    let allocator = GpuAllocator::with_gpu(second_gpu()).expect("a Vulkan allocator");
    let reader = second_gpu();
    let mut client = CaptureClient::connect(&mut c);
    let source = client.output_source(&mut c);
    let window = client.toplevel_source(&mut c, "red");
    let window_session = client.session(&mut c, &window, false);
    let window_size = client.session_events(&window_session).size.unwrap();
    let session = client.session(&mut c, &source, false);
    let modifiers = client
        .session_events(&session)
        .dmabuf_formats
        .into_iter()
        .find(|(f, _)| *f == Fourcc::Xrgb8888 as u32)
        .unwrap()
        .1;
    let mut lock = crate::lock_session(&mut c);
    let check = |image: &RgbaImage, what: &str| {
        assert_eq!(
            crate::session_pixels(image),
            0,
            "{what}: session pixels while locked"
        );
        let blue = image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| p[..3] == [0, 0, 255])
            .count();
        assert!(
            blue > image.pixels.len() / 8,
            "{what}: the lock is not there"
        );
    };

    // ext-image-copy-capture.
    let buffer = allocator
        .allocate(Fourcc::Xrgb8888, &modifiers, SIZE)
        .unwrap();
    let wl = wl_buffer(&mut client, &buffer);
    let frame = client.capture(&session, &wl, SIZE);
    assert!(client.wait_frame(&mut c, &frame).ready);
    let image = read_back(&reader, &buffer);
    c.save(&image, "ext");
    check(&image, "ext-image-copy-capture into a dmabuf");

    // wlr-screencopy.
    let buffer = allocator
        .allocate(Fourcc::Xrgb8888, &modifiers, SIZE)
        .unwrap();
    let wl = wl_buffer(&mut client, &buffer);
    let frame = client.wlr_frame(&mut c, false, None);
    frame.copy(&wl);
    assert!(client.wait_wlr(&mut c, &frame).ready);
    let image = read_back(&reader, &buffer);
    c.save(&image, "wlr");
    check(&image, "wlr-screencopy into a dmabuf");

    // A window: black.
    let buffer = allocator
        .allocate(Fourcc::Xrgb8888, &modifiers, window_size)
        .unwrap();
    let wl = wl_buffer(&mut client, &buffer);
    let frame = client.capture(&window_session, &wl, window_size);
    assert!(client.wait_frame(&mut c, &frame).ready);
    let image = read_back(&reader, &buffer);
    assert!(
        image
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 0, 0]),
        "a window captured into a dmabuf while locked is not black"
    );

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
}
