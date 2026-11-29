//! Explicit sync (`linux-drm-syncobj-v1`): a commit waits for its acquire
//! point, and the release point of the buffer it replaces is signalled once
//! the GPU is done with that buffer.

use std::{
    fs::File,
    os::fd::{AsFd, BorrowedFd},
    time::{Duration, Instant},
};

use smithay::{
    backend::allocator::Fourcc,
    reexports::drm::{self, control::Device as _},
};
use wayland_protocols::wp::linux_drm_syncobj::v1::client::{
    wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
    wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
};

use crate::{
    client::{DmabufClient, solid_bgra},
    gpu::GpuAllocator,
    gpu_turn,
    harness::{Compositor, TIMEOUT, assert_pixel},
    importer, skip_without_dmabuf,
};

/// The render node, for syncobj ioctls.
pub struct RenderNode(pub File);

impl AsFd for RenderNode {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

impl drm::Device for RenderNode {}
impl drm::control::Device for RenderNode {}

/// A DRM timeline syncobj, and the same timeline as the compositor knows it.
struct Timeline {
    handle: drm::control::syncobj::Handle,
    object: WpLinuxDrmSyncobjTimelineV1,
}

impl Timeline {
    fn new(node: &RenderNode, manager: &WpLinuxDrmSyncobjManagerV1, client: &DmabufClient) -> Self {
        let handle = node.create_syncobj(false).expect("creating a syncobj");
        let fd = node
            .syncobj_to_fd(handle, false)
            .expect("exporting the syncobj");
        let object = manager.import_timeline(fd.as_fd(), &client.qh, ());
        Self { handle, object }
    }

    fn signal(&self, node: &RenderNode, point: u64) {
        node.syncobj_timeline_signal(&[self.handle], &[point])
            .expect("signalling a timeline point");
    }

    /// The highest signalled point.
    fn value(&self, node: &RenderNode) -> u64 {
        let mut points = [0u64];
        node.syncobj_timeline_query(&[self.handle], &mut points, false)
            .expect("querying a timeline");
        points[0]
    }
}

#[test]
fn explicit_sync_waits_and_releases() {
    let _turn = gpu_turn();
    let mut compositor = Compositor::start_fallback("dmabuf-explicit-sync");
    if skip_without_dmabuf(&compositor, "explicit_sync_waits_and_releases") {
        return;
    }
    if !compositor.state.explicit_sync_available() {
        crate::support::skip::gpu(
            "explicit_sync_waits_and_releases",
            "no syncobj eventfd on this device",
        );
        return;
    }
    let render_node = importer(&compositor).support.render_node.clone();
    let node = RenderNode(
        File::options()
            .read(true)
            .write(true)
            .open(&render_node)
            .expect("opening the render node"),
    );
    let mut client = DmabufClient::connect(&mut compositor);
    let dmabuf = client.dmabuf(&mut compositor);
    let manager: WpLinuxDrmSyncobjManagerV1 = client.bind(1);
    let allocator =
        GpuAllocator::with_gpu(crate::harness::second_gpu()).expect("a GPU that exports dmabufs");
    let window = client.toplevel(&mut compositor, "synced");
    let syncobj_surface = manager.get_surface(&window.surface, &client.qh, ());
    let acquire = Timeline::new(&node, &manager, &client);
    let release = Timeline::new(&node, &manager, &client);

    let size = (window.size.0 as u32, window.size.1 as u32);
    let buffer = |rgb| {
        let mut buffer = allocator
            .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
            .unwrap();
        allocator
            .write(&mut buffer, &solid_bgra(size, rgb))
            .unwrap();
        let wl_buffer = client.create_immed(&dmabuf, &buffer);
        (buffer, wl_buffer)
    };
    let red = buffer([255, 0, 0]);
    let blue = buffer([0, 0, 255]);

    // Red, already signalled.
    acquire.signal(&node, 1);
    syncobj_surface.set_acquire_point(&acquire.object, 0, 1);
    syncobj_surface.set_release_point(&release.object, 0, 1);
    window.show(&red.1, &client.qh);
    client
        .roundtrip(&mut compositor)
        .expect("no protocol error");
    compositor.wait_for_windows(&["synced"]);
    let g = compositor.window_geometry("synced");
    let (x, y) = (
        (g.loc.x + g.size.w / 2) as u32,
        (g.loc.y + g.size.h / 2) as u32,
    );
    assert_pixel(&compositor.frame(), x, y, [255, 0, 0], 0);

    // Blue, not signalled yet: red stays, and is not released.
    syncobj_surface.set_acquire_point(&acquire.object, 0, 2);
    syncobj_surface.set_release_point(&release.object, 0, 2);
    window.show(&blue.1, &client.qh);
    client
        .roundtrip(&mut compositor)
        .expect("no protocol error");
    compositor.run_for(Duration::from_millis(300));
    compositor.settle();
    assert_pixel(&compositor.frame(), x, y, [255, 0, 0], 0);
    assert_eq!(release.value(&node), 0, "red was released while shown");

    // Signal: the commit applies, blue shows, red's release point follows.
    acquire.signal(&node, 2);
    let deadline = Instant::now() + TIMEOUT;
    while release.value(&node) < 1 {
        assert!(
            Instant::now() < deadline,
            "red's release point was never signalled"
        );
        compositor.dispatch(Duration::from_millis(5));
    }
    compositor.settle();
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    assert_pixel(&frame, x, y, [0, 0, 255], 0);
    client
        .roundtrip(&mut compositor)
        .expect("no protocol error");
    compositor.run_for(Duration::from_millis(100));
    assert_eq!(release.value(&node), 1, "blue was released while shown");

    // At exit the state (with the syncobj global and its device) goes
    // before the display that holds the clients' buffers. Blue's release
    // point must still be signalled when its buffer goes; smithay's
    // timelines hold the device only weakly.
    compositor.state.dmabuf.syncobj = None;
    drop(syncobj_surface);
    drop(window);
    drop(client);
    let deadline = Instant::now() + TIMEOUT;
    while release.value(&node) < 2 {
        assert!(
            Instant::now() < deadline,
            "blue's release point was never signalled after the global went"
        );
        compositor.dispatch(Duration::from_millis(5));
    }
}

/// Commits whose acquire points are never signalled.
/// Each such commit's wait is an event source with an eventfd in the
/// compositor's loop; they used to stay there for good, also after the
/// surface and its client were gone (one fd each: a client looping
/// connect, commit, disconnect drained the compositor's fd table). Now at
/// most `MAX_WAITS` commits of a surface wait, and their waits go with it.
#[test]
fn waits_for_acquire_points_never_signalled_leave_no_fds_behind() {
    const NAME: &str = "waits_for_acquire_points_never_signalled_leave_no_fds_behind";
    let _turn = gpu_turn();
    let mut compositor = Compositor::start_fallback("dmabuf-never-signalled");
    if skip_without_dmabuf(&compositor, NAME) {
        return;
    }
    if !compositor.state.explicit_sync_available() {
        crate::support::skip::gpu(NAME, "no syncobj eventfd on this device");
        return;
    }
    let node = RenderNode(
        File::options()
            .read(true)
            .write(true)
            .open(&importer(&compositor).support.render_node)
            .expect("opening the render node"),
    );
    let allocator =
        GpuAllocator::with_gpu(crate::harness::second_gpu()).expect("a GPU that exports dmabufs");
    let fds_at_start = crate::open_fds();
    for round in 0..3 {
        let mut client = DmabufClient::connect(&mut compositor);
        let dmabuf = client.dmabuf(&mut compositor);
        let manager: WpLinuxDrmSyncobjManagerV1 = client.bind(1);
        let window = client.toplevel(&mut compositor, "never");
        let syncobj_surface = manager.get_surface(&window.surface, &client.qh, ());
        let acquire = Timeline::new(&node, &manager, &client);
        let release = Timeline::new(&node, &manager, &client);
        let size = (window.size.0 as u32, window.size.1 as u32);
        let mut gpu_buffer = allocator
            .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
            .unwrap();
        allocator
            .write(&mut gpu_buffer, &solid_bgra(size, [0, 200, 0]))
            .unwrap();
        let buffer = client.create_immed(&dmabuf, &gpu_buffer);
        client
            .roundtrip(&mut compositor)
            .expect("no protocol error");
        let before = crate::open_fds();
        for point in 1..=64 {
            syncobj_surface.set_acquire_point(&acquire.object, 0, point);
            syncobj_surface.set_release_point(&release.object, 0, point);
            window.surface.attach(Some(&buffer), 0, 0);
            window.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            window.surface.commit();
        }
        client
            .roundtrip(&mut compositor)
            .expect("no protocol error");
        compositor.run_for(Duration::from_millis(50));
        let waiting = crate::open_fds().saturating_sub(before);
        assert!(
            waiting <= limen::protocol::dmabuf::MAX_WAITS,
            "round {round}: {waiting} fds held for 64 commits waiting for their buffers"
        );
        // The client goes without ever signalling: its waits go too.
        drop(syncobj_surface);
        drop(window);
        drop(client);
        drop(acquire);
        drop(release);
        compositor.run_for(Duration::from_millis(100));
    }
    let left = crate::open_fds().saturating_sub(fds_at_start);
    assert!(
        left <= 2,
        "{left} fds stayed open after three clients left with waits pending"
    );
}

/// A client that keeps committing behind an acquire point it never
/// signals: smithay queues every later commit of the surface, so beyond
/// `MAX_HELD_COMMITS` the client is disconnected (`wl_display.no_memory`);
/// the compositor and other clients go on, and nothing of it stays.
#[test]
fn commits_queued_behind_an_unsignalled_acquire_point_are_limited() {
    const NAME: &str = "commits_queued_behind_an_unsignalled_acquire_point_are_limited";
    let _turn = gpu_turn();
    let mut compositor = Compositor::start_fallback("dmabuf-held-commits");
    if skip_without_dmabuf(&compositor, NAME) {
        return;
    }
    if !compositor.state.explicit_sync_available() {
        crate::support::skip::gpu(NAME, "no syncobj eventfd on this device");
        return;
    }
    let node = RenderNode(
        File::options()
            .read(true)
            .write(true)
            .open(&importer(&compositor).support.render_node)
            .expect("opening the render node"),
    );
    let allocator =
        GpuAllocator::with_gpu(crate::harness::second_gpu()).expect("a GPU that exports dmabufs");
    let fds_at_start = crate::open_fds();
    let max = limen::protocol::limits::MAX_HELD_COMMITS;
    let mut client = DmabufClient::connect(&mut compositor);
    let dmabuf = client.dmabuf(&mut compositor);
    let manager: WpLinuxDrmSyncobjManagerV1 = client.bind(1);
    let window = client.toplevel(&mut compositor, "never");
    let syncobj_surface = manager.get_surface(&window.surface, &client.qh, ());
    let acquire = Timeline::new(&node, &manager, &client);
    let release = Timeline::new(&node, &manager, &client);
    let size = (window.size.0 as u32, window.size.1 as u32);
    let mut gpu_buffer = allocator
        .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
        .unwrap();
    allocator
        .write(&mut gpu_buffer, &solid_bgra(size, [0, 200, 0]))
        .unwrap();
    let buffer = client.create_immed(&dmabuf, &gpu_buffer);
    client
        .roundtrip(&mut compositor)
        .expect("no protocol error");
    let commit = |point: u32| {
        syncobj_surface.set_acquire_point(&acquire.object, 0, point);
        syncobj_surface.set_release_point(&release.object, 0, point);
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        window.surface.commit();
    };
    // The first waits; `max` more queue behind it.
    for point in 1..=max as u32 + 1 {
        commit(point);
    }
    client
        .roundtrip(&mut compositor)
        .expect("within the limit: still connected");
    // One more: disconnected with `wl_display.no_memory`, which
    // libwayland-client reports as ENOMEM, not as a protocol error.
    commit(max as u32 + 2);
    let error = client
        .roundtrip(&mut compositor)
        .expect_err("still connected");
    assert!(
        error.contains("os error 12"),
        "not wl_display.no_memory: {error}"
    );
    drop(syncobj_surface);
    drop(window);
    drop(client);
    drop(acquire);
    drop(release);
    compositor.run_for(Duration::from_millis(100));
    let left = crate::open_fds().saturating_sub(fds_at_start);
    assert!(left <= 2, "{left} fds stayed open");
    // Another client goes on as before.
    let mut other = DmabufClient::connect(&mut compositor);
    let _ = other.toplevel(&mut compositor, "other");
    other
        .roundtrip(&mut compositor)
        .expect("another client goes on");
}

/// fds of this process (the compositor's and the in-test clients') whose
/// link starts with `prefix` (`/dmabuf:`, `anon_inode:syncobj_file`).
fn fds_of_kind(prefix: &str) -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("reading /proc/self/fd")
        .filter_map(Result::ok)
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter(|l| l.to_string_lossy().starts_with(prefix))
        .count()
}

/// Found in a soak run (the GPU side of the robustness oracle "after a client
/// goes, the compositor holds nothing of it"): at the soak's limen, every
/// GTK 4 window left one dmabuf and one syncobj timeline in the compositor
/// after its client had gone (37 dmabufs and 33 timelines after 60 zenity
/// windows). Here a client with explicit sync shows two buffers, leaves a
/// third commit waiting for an acquire point that never comes, and goes
/// without destroying anything, three times: no dmabuf, timeline, import
/// or retired buffer of it stays.
#[test]
fn a_client_that_goes_leaves_no_dmabuf_or_timeline_behind() {
    const NAME: &str = "a_client_that_goes_leaves_no_dmabuf_or_timeline_behind";
    let _turn = gpu_turn();
    let mut compositor = Compositor::start_fallback("dmabuf-client-goes");
    if skip_without_dmabuf(&compositor, NAME) {
        return;
    }
    if !compositor.state.explicit_sync_available() {
        crate::support::skip::gpu(NAME, "no syncobj eventfd on this device");
        return;
    }
    let node = RenderNode(
        File::options()
            .read(true)
            .write(true)
            .open(&importer(&compositor).support.render_node)
            .expect("opening the render node"),
    );
    let allocator =
        GpuAllocator::with_gpu(crate::harness::second_gpu()).expect("a GPU that exports dmabufs");
    compositor.run_for(Duration::from_millis(50));
    let dmabufs_at_start = fds_of_kind("/dmabuf:");
    let timelines_at_start = fds_of_kind("anon_inode:syncobj_file");
    for round in 0..3 {
        let mut client = DmabufClient::connect(&mut compositor);
        let dmabuf = client.dmabuf(&mut compositor);
        let manager: WpLinuxDrmSyncobjManagerV1 = client.bind(1);
        let app_id = format!("goes-{round}");
        let window = client.toplevel(&mut compositor, &app_id);
        let syncobj_surface = manager.get_surface(&window.surface, &client.qh, ());
        let acquire = Timeline::new(&node, &manager, &client);
        let release = Timeline::new(&node, &manager, &client);
        let size = (window.size.0 as u32, window.size.1 as u32);
        let buffers: Vec<_> = [[255, 0, 0], [0, 0, 255]]
            .into_iter()
            .map(|rgb| {
                let mut b = allocator
                    .allocate(Fourcc::Xrgb8888, &client.offered(Fourcc::Xrgb8888), size)
                    .unwrap();
                allocator.write(&mut b, &solid_bgra(size, rgb)).unwrap();
                let wl = client.create_immed(&dmabuf, &b);
                (b, wl)
            })
            .collect();
        let qh = client.qh.clone();
        let commit = |point: u64, buffer: &wayland_client::protocol::wl_buffer::WlBuffer| {
            syncobj_surface.set_acquire_point(&acquire.object, (point >> 32) as u32, point as u32);
            syncobj_surface.set_release_point(&release.object, (point >> 32) as u32, point as u32);
            window.show(buffer, &qh);
        };
        acquire.signal(&node, 1);
        commit(1, &buffers[0].1);
        client
            .roundtrip(&mut compositor)
            .expect("no protocol error");
        compositor.wait_for_windows(&[&app_id]);
        acquire.signal(&node, 2);
        commit(2, &buffers[1].1);
        client
            .roundtrip(&mut compositor)
            .expect("no protocol error");
        compositor.settle();
        // Waits for good.
        commit(3, &buffers[0].1);
        client
            .roundtrip(&mut compositor)
            .expect("no protocol error");
        compositor.run_for(Duration::from_millis(50));
        // Gone without a word: the socket closes.
        drop(syncobj_surface);
        drop(window);
        drop(client);
        drop(buffers);
        drop((acquire, release));
        compositor.run_until("the window to go", |c| {
            c.state.scene.toplevels().count() == 0
        });
        compositor.run_until("retired buffers to go", |c| {
            c.state.renderer.retirement.waiting() == 0
        });
        compositor.run_for(Duration::from_millis(100));
    }
    assert_eq!(
        importer(&compositor).cached(),
        0,
        "imports of gone clients' dmabufs are kept"
    );
    assert_eq!(
        fds_of_kind("/dmabuf:"),
        dmabufs_at_start,
        "dmabufs of gone clients are still open"
    );
    assert_eq!(
        fds_of_kind("anon_inode:syncobj_file"),
        timelines_at_start,
        "syncobj timelines of gone clients are still open"
    );
}
