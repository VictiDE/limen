//! dmabufs from a client inside the test: imports that fail, a buffer
//! destroyed while it is shown, a swapchain of two buffers, `Y_INVERT`.

use std::os::fd::AsFd;

use smithay::backend::allocator::Fourcc;
use wayland_client::Proxy;
use wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_buffer_params_v1;

use crate::{
    client::{Created, DmabufClient, solid_bgra},
    gpu::{GpuAllocator, GpuBuffer},
    gpu_turn,
    harness::{Compositor, assert_pixel},
    importer, skip_without_dmabuf,
};

const RED: [u8; 3] = [255, 0, 0];
const BLUE: [u8; 3] = [0, 0, 255];

/// A compositor, a connected client with the dmabuf global bound, and a GPU
/// allocator; `None` when dmabufs cannot be tested here.
fn setup(
    name: &str,
) -> Option<(
    Compositor,
    DmabufClient,
    wayland_protocols::wp::linux_dmabuf::zv1::client::zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    GpuAllocator,
)> {
    let mut compositor = Compositor::start_fallback(name);
    if skip_without_dmabuf(&compositor, name) {
        return None;
    }
    let mut client = DmabufClient::connect(&mut compositor);
    let dmabuf = client.dmabuf(&mut compositor);
    let allocator =
        GpuAllocator::with_gpu(crate::harness::second_gpu()).expect("a GPU that exports dmabufs");
    Some((compositor, client, dmabuf, allocator))
}

/// A buffer of `size` in XRGB8888 filled with `rgb`.
fn solid(
    client: &DmabufClient,
    allocator: &GpuAllocator,
    size: (i32, i32),
    rgb: [u8; 3],
) -> GpuBuffer {
    let size = (size.0 as u32, size.1 as u32);
    let mut buffer = allocator
        .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
        .expect("allocating a dmabuf");
    allocator
        .write(&mut buffer, &solid_bgra(size, rgb))
        .expect("filling the dmabuf");
    buffer
}

/// The centre of the only window, in output pixels.
fn centre(compositor: &Compositor, app_id: &str) -> (u32, u32) {
    let g = compositor.window_geometry(app_id);
    (
        (g.loc.x + g.size.w / 2) as u32,
        (g.loc.y + g.size.h / 2) as u32,
    )
}

/// `create` with a modifier limen does not offer, and with an fd that is
/// not a dmabuf, answers `failed`; the client stays connected and the
/// compositor keeps working. A plane count that does not fit the modifier
/// is the protocol error `incomplete`.
#[test]
fn failed_imports_are_reported() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-failed") else {
        return;
    };
    let buffer = solid(&client, &allocator, (64, 64), RED);
    client.roundtrip(&mut compositor).expect("still connected");
    let fds = crate::open_fds();

    // A modifier nobody offered (vendor 0xff is not a vendor).
    let params = dmabuf.create_params(&client.qh, ());
    let first = params.clone();
    let bogus = 0xff00_0000_0000_0001u64;
    params.add(
        buffer.fd.as_fd(),
        0,
        0,
        buffer.planes[0].stride,
        (bogus >> 32) as u32,
        bogus as u32,
    );
    params.create(
        64,
        64,
        Fourcc::Xrgb8888 as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
    );
    client.roundtrip(&mut compositor).expect("still connected");
    assert_eq!(
        client.state.created.last(),
        Some(&(params.id(), Created::Failed))
    );

    // A memfd is no dmabuf, whatever the modifier says.
    let memfd = rustix::fs::memfd_create("not-a-dmabuf", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::fs::ftruncate(&memfd, 64 * 64 * 4).unwrap();
    let params = dmabuf.create_params(&client.qh, ());
    let modifier = buffer.modifier;
    params.add(
        memfd.as_fd(),
        0,
        0,
        256,
        (modifier >> 32) as u32,
        modifier as u32,
    );
    params.create(
        64,
        64,
        Fourcc::Xrgb8888 as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
    );
    client.roundtrip(&mut compositor).expect("still connected");
    assert_eq!(
        client.state.created.last(),
        Some(&(params.id(), Created::Failed))
    );
    // No fd of the failed imports stays open (but the test's memfd).
    first.destroy();
    params.destroy();
    client.roundtrip(&mut compositor).expect("still connected");
    assert_eq!(
        crate::open_fds(),
        fds + 1,
        "failed imports left fds open in the compositor"
    );

    // The real buffer still imports, and shows.
    let params = client.params(&dmabuf, &buffer);
    params.create(
        64,
        64,
        Fourcc::Xrgb8888 as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
    );
    client.roundtrip(&mut compositor).expect("still connected");
    let Some((_, Created::Buffer(_))) = client.state.created.last() else {
        panic!(
            "the good buffer was not created: {:?}",
            client.state.created
        );
    };
    assert_eq!(importer(&compositor).imports(), 1);

    // Two planes for a modifier with one.
    assert_eq!(
        buffer.planes.len(),
        1,
        "this test assumes a one-plane modifier"
    );
    let params = client.params(&dmabuf, &buffer);
    params.add(
        buffer.fd.as_fd(),
        1,
        0,
        buffer.planes[0].stride,
        (modifier >> 32) as u32,
        modifier as u32,
    );
    params.create(
        64,
        64,
        Fourcc::Xrgb8888 as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
    );
    let error = client
        .roundtrip(&mut compositor)
        .expect_err("a protocol error");
    let protocol = client.protocol_error().expect("a protocol error");
    assert_eq!(
        protocol.code,
        zwp_linux_buffer_params_v1::Error::Incomplete as u32,
        "{error}: {protocol:?}"
    );

    // Other clients do not notice.
    let mut other = DmabufClient::connect(&mut compositor);
    other
        .roundtrip(&mut compositor)
        .expect("a new client works");
}

/// `create_immed` cannot answer `failed`: an import that fails is the
/// protocol error `invalid_wl_buffer`, and the compositor goes on.
#[test]
fn failed_create_immed_is_a_protocol_error() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-immed") else {
        return;
    };
    let mut buffer = solid(&client, &allocator, (32, 32), RED);
    buffer.modifier = 0xff00_0000_0000_0002;
    let _wl_buffer = client.create_immed(&dmabuf, &buffer);
    client
        .roundtrip(&mut compositor)
        .expect_err("a protocol error");
    let protocol = client.protocol_error().expect("a protocol error");
    assert_eq!(
        protocol.code,
        zwp_linux_buffer_params_v1::Error::InvalidWlBuffer as u32,
        "{protocol:?}"
    );
    let mut other = DmabufClient::connect(&mut compositor);
    other
        .roundtrip(&mut compositor)
        .expect("a new client works");
    compositor.settle();
}

/// A client destroys the wl_buffer it shows and frees its memory: the
/// compositor keeps showing the last picture (the import holds the
/// dmabuf), repaints it without trouble, forgets the import, and takes the
/// next buffer.
#[test]
fn buffer_destroyed_while_shown() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-destroyed") else {
        return;
    };
    let window = client.toplevel(&mut compositor, "destroyed");
    let red = solid(&client, &allocator, window.size, RED);
    let red_buffer = client.create_immed(&dmabuf, &red);
    window.show(&red_buffer, &client.qh);
    client.roundtrip(&mut compositor).unwrap();
    compositor.wait_for_windows(&["destroyed"]);
    let (x, y) = centre(&compositor, "destroyed");
    assert_pixel(&compositor.frame(), x, y, RED, 0);
    assert_eq!(importer(&compositor).cached(), 1);

    red_buffer.destroy();
    drop(red);
    client.roundtrip(&mut compositor).unwrap();
    assert_eq!(
        importer(&compositor).cached(),
        0,
        "the import was not forgotten"
    );

    // Paint the same scene again: it samples the destroyed buffer's import.
    compositor.state.backend.reset_damage();
    let before = compositor.state.stats.rendered;
    compositor.state.schedule_frame();
    compositor.run_until("a repaint", |c| c.state.stats.rendered > before);
    let frame = compositor.frame();
    compositor.save(&frame, "after-destroy");
    assert_pixel(&frame, x, y, RED, 0);

    let blue = solid(&client, &allocator, window.size, BLUE);
    let blue_buffer = client.create_immed(&dmabuf, &blue);
    window.show(&blue_buffer, &client.qh);
    client.roundtrip(&mut compositor).unwrap();
    compositor.settle();
    assert_pixel(&compositor.frame(), x, y, BLUE, 0);
    assert_eq!(importer(&compositor).cached(), 1);
}

/// A client destroys a surface right after a frame that drew
/// its dmabuf was submitted (a popup or tooltip closing). The buffer used
/// to go with the surface at once, released while the GPU might still
/// sample it; now it waits like a replaced buffer until the GPU is done.
/// The GPU is held busy by the retirement's test hook, so the wait is seen.
#[test]
fn a_destroyed_surface_keeps_its_buffer_until_the_gpu_is_done() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-surface-gone") else {
        return;
    };
    let window = client.toplevel(&mut compositor, "gone");
    let red = solid(&client, &allocator, window.size, RED);
    let red_buffer = client.create_immed(&dmabuf, &red);
    window.show(&red_buffer, &client.qh);
    client.roundtrip(&mut compositor).unwrap();
    compositor.wait_for_windows(&["gone"]);
    let retirement = &compositor.state.renderer.retirement;
    assert_eq!(retirement.waiting(), 0);
    retirement.hold_for_test(true);
    window.destroy();
    client.roundtrip(&mut compositor).unwrap();
    compositor.run_for(std::time::Duration::from_millis(50));
    assert_eq!(
        compositor.state.renderer.retirement.waiting(),
        1,
        "the destroyed surface's buffer went without waiting for the GPU"
    );
    assert!(!client.state.released.contains(&red_buffer.id()));
    // The GPU is done: the buffer goes back.
    compositor.state.renderer.retirement.hold_for_test(false);
    client.wait_for_release(&mut compositor, &red_buffer);
    assert_eq!(compositor.state.renderer.retirement.waiting(), 0);
}

/// A swapchain: two buffers, redrawn and attached in turn a hundred times,
/// each one only after the compositor released it. Each is imported once,
/// every commit shows its new contents, every replaced buffer comes back,
/// and nothing piles up.
#[test]
fn swapchain_of_two_buffers() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-swapchain") else {
        return;
    };
    let window = client.toplevel(&mut compositor, "swapchain");
    let size = (window.size.0 as u32, window.size.1 as u32);
    let mut buffers: Vec<(GpuBuffer, wayland_client::protocol::wl_buffer::WlBuffer)> = (0..2)
        .map(|_| {
            let buffer = allocator
                .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
                .unwrap();
            let wl_buffer = client.create_immed(&dmabuf, &buffer);
            (buffer, wl_buffer)
        })
        .collect();
    client.roundtrip(&mut compositor).unwrap();
    let mut centre_at = None;

    for i in 0..100usize {
        let slot = i % 2;
        // A colour that changes every commit.
        let rgb = [
            (i * 37 % 256) as u8,
            (255 - i * 11 % 256) as u8,
            (i * 5 % 256) as u8,
        ];
        if i >= 2 {
            let (_, wl_buffer) = &buffers[slot];
            client.wait_for_release(&mut compositor, &wl_buffer.clone());
            client.state.released.remove(&wl_buffer.id());
        }
        let (buffer, wl_buffer) = &mut buffers[slot];
        allocator.write(buffer, &solid_bgra(size, rgb)).unwrap();
        window.show(wl_buffer, &client.qh);
        client.roundtrip(&mut compositor).unwrap();
        if i == 0 {
            compositor.wait_for_windows(&["swapchain"]);
            centre_at = Some(centre(&compositor, "swapchain"));
        } else {
            compositor.settle();
        }
        if i % 10 == 0 || i == 99 {
            let (x, y) = centre_at.unwrap();
            assert_pixel(&compositor.frame(), x, y, rgb, 0);
        }
        let importer = importer(&compositor);
        assert_eq!(importer.imports(), 2, "commit {i}");
        assert!(importer.cached() <= 2);
        assert!(
            compositor.state.renderer.retirement.waiting() <= 1,
            "{} buffers wait for the GPU",
            compositor.state.renderer.retirement.waiting()
        );
    }
    // The last buffer shown is held; the other one came back.
    let (_, last) = &buffers[1];
    let (_, other) = &buffers[0];
    client.wait_for_release(&mut compositor, &other.clone());
    assert!(!client.state.released.contains(&last.id()));
    assert!(
        client.state.frames > 50,
        "{} frame callbacks",
        client.state.frames
    );
}

/// `Y_INVERT`: the first row of the buffer is the bottom of the surface.
#[test]
fn y_invert_flips_the_buffer() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-y-invert") else {
        return;
    };
    let window = client.toplevel(&mut compositor, "flipped");
    let size = (window.size.0 as u32, window.size.1 as u32);
    // Red in the top half of the memory, blue in the bottom half.
    let mut pixels = solid_bgra((size.0, size.1 / 2), RED);
    pixels.extend(solid_bgra((size.0, size.1 - size.1 / 2), BLUE));
    let mut buffer = allocator
        .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
        .unwrap();
    allocator.write(&mut buffer, &pixels).unwrap();
    let params = client.params(&dmabuf, &buffer);
    let wl_buffer = params.create_immed(
        size.0 as i32,
        size.1 as i32,
        Fourcc::Xrgb8888 as u32,
        zwp_linux_buffer_params_v1::Flags::YInvert,
        &client.qh,
        (),
    );
    window.show(&wl_buffer, &client.qh);
    client.roundtrip(&mut compositor).unwrap();
    compositor.wait_for_windows(&["flipped"]);
    let g = compositor.window_geometry("flipped");
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    let x = (g.loc.x + g.size.w / 2) as u32;
    assert_pixel(&frame, x, (g.loc.y + 4) as u32, BLUE, 0);
    assert_pixel(&frame, x, (g.loc.y + g.size.h - 4) as u32, RED, 0);
}

/// A dmabuf smaller than the image its layout
/// describes is not imported, whether or not the driver would check. A
/// 64x64 buffer (on the RTX 4060: 64 KiB, block-linear, stride 256) is
/// announced 1024x64 with its own stride: smithay's check, the first
/// plane's `offset + stride * height` against the file, passes; the Vulkan
/// image needs 256 KiB, and limen compares that with the dmabuf's size
/// (`lseek`): `failed`. Announced 64x4096 it passes the end of the file,
/// which smithay refuses (`out_of_bounds`). limen goes on.
#[test]
fn a_dmabuf_smaller_than_its_image_fails() {
    let _turn = gpu_turn();
    let Some((mut compositor, _client, _dmabuf, allocator)) = setup("dmabuf-too-small") else {
        return;
    };
    for (width, height) in [(1024, 64), (4096, 64), (64, 4096)] {
        let mut client = DmabufClient::connect(&mut compositor);
        let dmabuf = client.dmabuf(&mut compositor);
        let buffer = solid(&client, &allocator, (64, 64), RED);
        let params = client.params(&dmabuf, &buffer);
        params.create(
            width,
            height,
            Fourcc::Xrgb8888 as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        match client.roundtrip(&mut compositor) {
            Ok(()) => assert_eq!(
                client.state.created.last(),
                Some(&(params.id(), Created::Failed)),
                "a 64x64 dmabuf announced as {width}x{height} was imported"
            ),
            Err(_) => {
                let protocol = client.protocol_error().expect("a protocol error");
                assert_eq!(
                    protocol.code,
                    zwp_linux_buffer_params_v1::Error::OutOfBounds as u32,
                    "{width}x{height}: {protocol:?}"
                );
            }
        }
    }
    let mut other = DmabufClient::connect(&mut compositor);
    other
        .roundtrip(&mut compositor)
        .expect("a new client works");
}

/// At most `MAX_DMABUFS` live dmabuf `wl_buffer`s per client: beyond it
/// `create` answers `failed` (and `create_immed` would be a protocol
/// error); a buffer destroyed makes room again, and another client is not
/// affected.
#[test]
fn a_client_gets_a_limited_number_of_dmabufs() {
    let _turn = gpu_turn();
    let Some((mut compositor, mut client, dmabuf, allocator)) = setup("dmabuf-limit") else {
        return;
    };
    let max = limen::protocol::limits::MAX_DMABUFS;
    // One dmabuf, wrapped again and again: each wl_buffer is an import.
    let buffer = solid(&client, &allocator, (16, 16), RED);
    let mut buffers = Vec::new();
    for i in 0..max {
        buffers.push(client.create_immed(&dmabuf, &buffer));
        if i % 64 == 63 {
            client.roundtrip(&mut compositor).expect("still connected");
        }
    }
    client.roundtrip(&mut compositor).expect("within the limit");
    let create = |client: &DmabufClient| {
        let params = client.params(&dmabuf, &buffer);
        params.create(
            16,
            16,
            Fourcc::Xrgb8888 as u32,
            zwp_linux_buffer_params_v1::Flags::empty(),
        );
        params
    };
    let over = create(&client);
    client.roundtrip(&mut compositor).expect("still connected");
    assert_eq!(
        client.state.created.last(),
        Some(&(over.id(), Created::Failed))
    );
    // Room again once one goes.
    buffers.pop().unwrap().destroy();
    client.roundtrip(&mut compositor).expect("still connected");
    let again = create(&client);
    client.roundtrip(&mut compositor).expect("still connected");
    assert!(matches!(
        client.state.created.last(),
        Some((id, Created::Buffer(_))) if *id == again.id()
    ));
    // Another client has its own count.
    let mut other = DmabufClient::connect(&mut compositor);
    let other_dmabuf = other.dmabuf(&mut compositor);
    let _mine = other.create_immed(&other_dmabuf, &buffer);
    other
        .roundtrip(&mut compositor)
        .expect("another client is not limited");
}
