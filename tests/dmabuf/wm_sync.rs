//! A decoration redrawn after `sync_next_commit` whose buffer waits for an
//! explicit-sync acquire point (as scaena's frames do on a GPU): the
//! window's new buffer stays held after `update_finish` until the
//! decoration's commit is ready, so the window and its frame never differ in
//! any frame.

use std::{
    cell::{Cell, RefCell},
    fs::File,
    os::fd::AsFd,
    rc::Rc,
    time::{Duration, Instant},
};

use limen_protocols::window_management::client::limen_decoration_v1;
use smithay::{
    backend::allocator::Fourcc,
    reexports::drm::control::{Device as _, syncobj},
};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_surface::WlSurface},
};
use wayland_protocols::wp::{
    linux_dmabuf::zv1::client::{
        zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
        zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
    },
    linux_drm_syncobj::v1::client::{
        wp_linux_drm_syncobj_manager_v1::WpLinuxDrmSyncobjManagerV1,
        wp_linux_drm_syncobj_surface_v1::WpLinuxDrmSyncobjSurfaceV1,
        wp_linux_drm_syncobj_timeline_v1::WpLinuxDrmSyncobjTimelineV1,
    },
};

use crate::{
    client::{DmabufClient, solid_bgra},
    gpu::{GpuAllocator, GpuBuffer},
    gpu_turn,
    harness::{Compositor, TIMEOUT},
    importer, skip_without_dmabuf,
    support::wm::{Tag, WmState},
    sync::RenderNode,
};

/// User data of the window manager's dmabuf and syncobj objects here.
#[derive(Debug, Clone, Copy)]
struct WmGpu;

/// The window's content size and its decoration's buffer size, as the next
/// frame draws them.
fn drawn_sizes(c: &Compositor) -> Option<((i32, i32), (i32, i32))> {
    drawn(c).map(|(window, decoration, _)| (window, decoration))
}

/// The window's content size, its decoration's buffer size and its left
/// edge.
type Drawn = ((i32, i32), (i32, i32), i32);

/// [`drawn_sizes`] and the left edge the window manager set for the window
/// (its node's target).
fn drawn(c: &Compositor) -> Option<Drawn> {
    let id = c.state.scene.toplevels().next()?.id;
    let node = c.state.scene.node(id)?;
    let window = node.committed_size();
    let decoration = limen::scene::tree::surface_size(&node.decorations.first()?.surface);
    let x = node.props.position.target()[0] as i32;
    Some(((window.w, window.h), (decoration.w, decoration.h), x))
}

fn wm_bind<I: Proxy + 'static>(wm: &WmState, qh: &QueueHandle<WmState>, version: u32) -> I
where
    WmState: Dispatch<I, WmGpu>,
{
    let (name, advertised) = wm
        .globals
        .iter()
        .find(|(_, i, _)| i == I::interface().name)
        .map(|(n, _, v)| (*n, *v))
        .unwrap_or_else(|| panic!("no global {}", I::interface().name));
    wm.registry.bind(name, version.min(advertised), qh, WmGpu)
}

fn wm_buffer(dmabuf: &ZwpLinuxDmabufV1, qh: &QueueHandle<WmState>, buffer: &GpuBuffer) -> WlBuffer {
    let params = dmabuf.create_params(qh, WmGpu);
    for (index, plane) in buffer.planes.iter().enumerate() {
        params.add(
            buffer.fd.as_fd(),
            index as u32,
            plane.offset,
            plane.stride,
            (buffer.modifier >> 32) as u32,
            buffer.modifier as u32,
        );
    }
    let wl_buffer = params.create_immed(
        buffer.size.0 as i32,
        buffer.size.1 as i32,
        buffer.fourcc as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
        Tag,
    );
    params.destroy();
    wl_buffer
}

#[test]
fn a_synced_decoration_waiting_for_its_acquire_point_keeps_the_window_held() {
    synced_decoration(
        "a_synced_decoration_waiting_for_its_acquire_point_keeps_the_window_held",
        false,
    );
}

/// The decoration's acquire point is never signalled, and no
/// other dmabuf becomes ready. The window's buffer hold times out after
/// the real buffer hold time (300 ms); the decoration's hold, deferred
/// with it, used to stay for good.
#[test]
fn a_synced_decoration_whose_acquire_point_never_signals_is_released_with_the_window() {
    synced_decoration(
        "a_synced_decoration_whose_acquire_point_never_signals_is_released_with_the_window",
        true,
    );
}

fn synced_decoration(name: &str, never_ready: bool) {
    let _turn = gpu_turn();
    let mut c = Compositor::start_with(
        if never_ready {
            "dmabuf-wm-sync-never"
        } else {
            "dmabuf-wm-sync"
        },
        |o| {
            if never_ready {
                // The real hold times, not the harness's generous ones.
                o.hold_timeouts = limen::protocol::wm::HoldTimeouts::default();
            }
        },
    );
    if skip_without_dmabuf(&c, name) {
        return;
    }
    if !c.state.explicit_sync_available() {
        crate::support::skip::gpu(name, "no syncobj eventfd on this device");
        return;
    }
    let node = RenderNode(
        File::options()
            .read(true)
            .write(true)
            .open(&importer(&c).support.render_node)
            .expect("opening the render node"),
    );
    // The modifiers limen offers, read by an ordinary client.
    let mut reader = DmabufClient::connect(&mut c);
    let _ = reader.dmabuf(&mut c);
    let modifiers = reader.offered(Fourcc::Xrgb8888);
    let allocator =
        GpuAllocator::with_gpu(crate::harness::second_gpu()).expect("a GPU that exports dmabufs");

    let wm = c.connect_wm();
    let qh = c.wm(wm).qh();
    let dmabuf: ZwpLinuxDmabufV1 = wm_bind(&c.wm(wm).state, &qh, 4);
    let manager: WpLinuxDrmSyncobjManagerV1 = wm_bind(&c.wm(wm).state, &qh, 1);
    let handle = node.create_syncobj(false).expect("creating a syncobj");
    let fd = node
        .syncobj_to_fd(handle, false)
        .expect("exporting the syncobj");
    let timeline: WpLinuxDrmSyncobjTimelineV1 = manager.import_timeline(fd.as_fd(), &qh, WmGpu);
    let release_handle = node.create_syncobj(false).expect("creating a syncobj");
    let release_fd = node
        .syncobj_to_fd(release_handle, false)
        .expect("exporting the syncobj");
    let release: WpLinuxDrmSyncobjTimelineV1 =
        manager.import_timeline(release_fd.as_fd(), &qh, WmGpu);
    let signal = |handle: syncobj::Handle, point: u64| {
        node.syncobj_timeline_signal(&[handle], &[point])
            .expect("signalling a timeline point");
    };

    // The window manager's frame: a decoration 10 px round the window, a
    // dmabuf redrawn at every new size of the window, each commit with the
    // next acquire point, which the test signals.
    let deco_surface: WlSurface = c
        .wm(wm)
        .state
        .compositor
        .as_ref()
        .unwrap()
        .create_surface(&qh, Tag);
    let syncobj_surface: WpLinuxDrmSyncobjSurfaceV1 =
        manager.get_surface(&deco_surface, &qh, WmGpu);
    let point = Rc::new(Cell::new(0u64));
    let drawn_for = Rc::new(Cell::new((0, 0)));
    let keep: Rc<RefCell<Vec<(GpuBuffer, WlBuffer)>>> = Rc::new(RefCell::new(Vec::new()));
    let decoration = Rc::new(RefCell::new(None));
    let proposed = Rc::new(Cell::new((300, 200)));
    {
        let (point, drawn_for, keep, decoration, proposed) = (
            point.clone(),
            drawn_for.clone(),
            keep.clone(),
            decoration.clone(),
            proposed.clone(),
        );
        let (deco_surface, syncobj_surface, timeline, release, dmabuf) = (
            deco_surface.clone(),
            syncobj_surface.clone(),
            timeline.clone(),
            release.clone(),
            dmabuf.clone(),
        );
        let allocator = Rc::new(allocator);
        let modifiers = modifiers.clone();
        c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
            let (w, h) = proposed.get();
            let Some(index) = wm.window_index("win") else {
                return;
            };
            // A resize at the left edge: the right edge stays at 400, the
            // window moving left in the update that reports its new width
            // (that move used to apply before the new buffer).
            let x = wm.windows[index]
                .dimensions
                .map_or(100, |(width, _)| 400 - width);
            wm.place("win", qh, (x, 100, w, h));
            let Some(dimensions) = wm.windows[index].dimensions else {
                return;
            };
            let first = decoration.borrow().is_none();
            if first {
                let object = wm.windows[index].object.get_decoration(
                    &deco_surface,
                    limen_decoration_v1::Placement::Below,
                    qh,
                    Tag,
                );
                object.set_offset(-10, -10);
                *decoration.borrow_mut() = Some(object);
            }
            if drawn_for.get() == dimensions {
                return;
            }
            drawn_for.set(dimensions);
            let size = ((dimensions.0 + 20) as u32, (dimensions.1 + 20) as u32);
            let rgb = if first { [0, 200, 0] } else { [0, 0, 220] };
            let mut buffer = allocator
                .allocate(Fourcc::Xrgb8888, &modifiers, size)
                .expect("allocating the decoration");
            allocator
                .write(&mut buffer, &solid_bgra(size, rgb))
                .expect("filling the decoration");
            let wl_buffer = wm_buffer(&dmabuf, qh, &buffer);
            point.set(point.get() + 1);
            syncobj_surface.set_acquire_point(&timeline, 0, point.get() as u32);
            syncobj_surface.set_release_point(&release, 0, point.get() as u32);
            if !first {
                decoration.borrow().as_ref().unwrap().sync_next_commit();
            }
            deco_surface.attach(Some(&wl_buffer), 0, 0);
            deco_surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
            deco_surface.commit();
            keep.borrow_mut().push((buffer, wl_buffer));
        }));
    }
    c.spawn_client(&["--window", "win=ff0000"]);
    c.run_until("the first decoration", |_| point.get() == 1);
    signal(handle, 1);
    c.run_until("window and decoration drawn", |c| {
        drawn_sizes(c) == Some(((300, 200), (320, 220)))
    });

    // A new size: the window commits it, the window manager redraws its
    // frame in that update with an acquire point that is not signalled.
    proposed.set((400, 260));
    c.wm(wm).request_update();
    c.run_until("the redraw at the new size", |_| point.get() == 2);
    let start = Instant::now();
    if never_ready {
        let timeout = limen::protocol::wm::HoldTimeouts::default().buffer;
        c.run_until("every hold to be released", |c| c.state.wm.held() == 0);
        let took = start.elapsed();
        assert!(
            took < timeout * 4,
            "held {took:?}, beyond the buffer hold time {timeout:?}"
        );
        // The window shows its new size; its frame keeps its old buffer,
        // the new one's commit still waiting for its own acquire point.
        c.settle();
        assert_eq!(drawn_sizes(&c), Some(((400, 260), (320, 220))));
        // The window manager goes on: another size, another update.
        proposed.set((350, 240));
        c.wm(wm).request_update();
        c.run_until("the next size", |c| {
            drawn_sizes(c).is_some_and(|(w, _)| w == (350, 240)) && c.state.wm.held() == 0
        });
        assert!(c.wm(wm).conn.protocol_error().is_none());
        return;
    }
    let mut seen = Vec::new();
    while start.elapsed() < Duration::from_millis(300) {
        c.dispatch(Duration::from_millis(5));
        let now = drawn(&c).unwrap();
        if seen.last() != Some(&now) {
            seen.push(now);
        }
    }
    assert_eq!(
        seen,
        [((300, 200), (320, 220), 100)],
        "the window's new buffer or place showed before its frame was ready"
    );

    // The frame's buffer is ready: the window's buffer, its frame and its
    // new place change, in the same turn.
    signal(handle, 2);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(Instant::now() < deadline, "never applied: {seen:?}");
        c.dispatch(Duration::from_millis(5));
        let now = drawn(&c).unwrap();
        if seen.last() != Some(&now) {
            seen.push(now);
        }
        if now.0 == (400, 260) || now.1 == (420, 280) || now.2 != 100 {
            break;
        }
    }
    assert_eq!(
        seen,
        [((300, 200), (320, 220), 100), ((400, 260), (420, 280), 0)],
        "the window, its frame and its place were apart"
    );
    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    crate::harness::assert_pixel(&frame, 0, 95, [0, 0, 220], 0);
    crate::harness::assert_pixel(&frame, 200, 200, [255, 0, 0], 0);
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

impl Dispatch<ZwpLinuxDmabufV1, WmGpu> for WmState {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxDmabufV1,
        _: <ZwpLinuxDmabufV1 as Proxy>::Event,
        _: &WmGpu,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpLinuxBufferParamsV1, WmGpu> for WmState {
    fn event(
        _: &mut Self,
        _: &ZwpLinuxBufferParamsV1,
        _: zwp_linux_buffer_params_v1::Event,
        _: &WmGpu,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpLinuxDrmSyncobjManagerV1, WmGpu> for WmState {
    fn event(
        _: &mut Self,
        _: &WpLinuxDrmSyncobjManagerV1,
        _: <WpLinuxDrmSyncobjManagerV1 as Proxy>::Event,
        _: &WmGpu,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpLinuxDrmSyncobjSurfaceV1, WmGpu> for WmState {
    fn event(
        _: &mut Self,
        _: &WpLinuxDrmSyncobjSurfaceV1,
        _: <WpLinuxDrmSyncobjSurfaceV1 as Proxy>::Event,
        _: &WmGpu,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpLinuxDrmSyncobjTimelineV1, WmGpu> for WmState {
    fn event(
        _: &mut Self,
        _: &WpLinuxDrmSyncobjTimelineV1,
        _: <WpLinuxDrmSyncobjTimelineV1 as Proxy>::Event,
        _: &WmGpu,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
