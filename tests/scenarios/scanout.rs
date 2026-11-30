//! The DRM backend's scan-out path, proven without a display.
//!
//! - A headless compositor's scene is drawn a second time, through the
//!   normal render pipeline, into a scan-out image: a Vulkan image with a
//!   DRM format modifier, exported as a dmabuf and wrapped as a wgpu
//!   texture. The dmabuf is read back through paths that do not touch that
//!   texture (imported into a second Vulkan device; mapped through GBM; or
//!   mmapped when linear) and compared with the headless frame.
//! - A sync file exported from a wgpu submission is a real sync file and
//!   signals.
//! - The dmabuf imports into the DRM driver (PRIME, on the render node), and
//!   becomes a KMS framebuffer where the card node can be opened.
//!
//! Where the Vulkan driver cannot export dmabufs (some lavapipe builds) the
//! tests say so on stderr and pass. They never become DRM master and never
//! commit anything.
//!
//! The second device that reads the dmabufs back is the test process's
//! second shared device (`harness::second_gpu`); tests that draw without a
//! compositor use the compositors' device (`harness::test_gpu`). No test
//! here opens or destroys a device of its own on the GPU: that is what
//! deadlocks the NVIDIA driver.

use std::{
    os::fd::AsFd,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use drm_fourcc::DrmFourcc;
use limen::{
    backend::drm::{
        alloc::{self, ScanoutImage},
        formats::{MOD_LINEAR, modifier_name, scanout_format},
        gpu::VulkanCtx,
        kms::{self, Card},
        readback::{decode_rows, read_texture},
        sync::{SyncFdExporter, can_export_sync_fd, signal_time, sync_file_status, wait_sync_file},
    },
    render::{
        GpuDevice, OutputEncoding, RenderTarget, Transfer,
        capture::RgbaImage,
        device::GPU_WAIT,
        frame::{FrameOutcome, OutputRenderState, render_frame},
    },
};
use smithay::reexports::{drm::control::Device as _, gbm};

use crate::{
    harness::{Compositor, second_gpu, software_gpu, test_gpu},
    support::watchdog::Watch,
};

/// The first render node, for GBM and PRIME.
fn render_node() -> Option<PathBuf> {
    let mut nodes: Vec<PathBuf> = std::fs::read_dir("/dev/dri")
        .ok()?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("renderD"))
        })
        .collect();
    nodes.sort();
    nodes.into_iter().next()
}

/// A scene with every kind of pixel: a test pattern, glass with blur,
/// refraction, tint and rim over it.
fn showcase(name: &str) -> Compositor {
    let mut c = Compositor::start_fallback(name);
    c.spawn_client(&[
        "--window",
        "back=000000",
        "--pattern",
        "showcase",
        "--window",
        "glass=00000000",
        "--material",
        "rect=40,40,400,240;radius=24;blur=20;refraction=12,24;tint=ffffff,0.1;rim=0.5,1.5",
    ]);
    c.wait_for_windows(&["back", "glass"]);
    c
}

/// Draws the compositor's scene into `image` through `render_frame`.
fn draw_into(c: &mut Compositor, image: &ScanoutImage) {
    let surfaces = c.state.scene.visible_surfaces();
    let background = c.state.background.to_linear();
    let target = RenderTarget {
        view: &image.view,
        texture: Some(&image.texture),
        format: image.format.wgpu,
        size: image.dmabuf.size,
        encoding: OutputEncoding {
            transfer: Transfer::Srgb,
            swap_rb: image.format.swap_rb,
            keep_alpha: false,
        },
        age: 0,
        chained: true,
    };
    let mut state = OutputRenderState::default();
    let outcome = render_frame(
        &mut c.state.renderer,
        &mut state,
        target,
        limen::render::frame::FrameView::plain(1.0),
        background,
        &surfaces,
    );
    assert_eq!(outcome, FrameOutcome::Rendered);
    c.state
        .renderer
        .gpu
        .wait_idle(GPU_WAIT)
        .expect("waiting for the GPU");
}

/// The largest per-channel difference (RGB) and where.
fn max_difference(a: &RgbaImage, b: &RgbaImage) -> (u8, (u32, u32)) {
    assert_eq!((a.width, a.height), (b.width, b.height));
    let mut worst = (0, (0, 0));
    for (i, (pa, pb)) in a
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.pixels.as_chunks::<4>().0)
        .enumerate()
    {
        let d = (0..3).map(|c| pa[c].abs_diff(pb[c])).max().unwrap();
        if d > worst.0 {
            let i = i as u32;
            worst = (d, (i % a.width, i / a.width));
        }
    }
    worst
}

/// Reads a dmabuf through GBM: import, map (the driver makes a linear
/// copy), decode.
fn read_with_gbm(node: &Path, image: &ScanoutImage) -> anyhow::Result<RgbaImage> {
    let card = Card::open(node)?;
    let device = gbm::Device::new(card)?;
    let d = &image.dmabuf;
    anyhow::ensure!(d.planes.len() == 1, "multi-plane dmabuf");
    let bo = device.import_buffer_object_from_dma_buf_with_modifiers::<()>(
        1,
        [Some(d.fd.as_fd()), None, None, None],
        d.size.0,
        d.size.1,
        d.fourcc,
        gbm::BufferObjectFlags::RENDERING,
        [d.planes[0].stride as i32, 0, 0, 0],
        [d.planes[0].offset as i32, 0, 0, 0],
        gbm::Modifier::from(d.modifier),
    )?;
    let format = image.format;
    bo.map(0, 0, d.size.0, d.size.1, |m| {
        decode_rows(
            format.wgpu,
            format.swap_rb,
            m.buffer(),
            m.stride() as usize,
            d.size,
        )
    })?
}

/// Reads a linear dmabuf with mmap.
fn read_with_mmap(image: &ScanoutImage) -> anyhow::Result<RgbaImage> {
    use std::os::fd::AsRawFd;
    let d = &image.dmabuf;
    anyhow::ensure!(d.modifier == MOD_LINEAR, "not linear");
    let len = d.planes[0].offset as usize + d.planes[0].stride as usize * d.size.1 as usize;
    // SAFETY: a read-only shared mapping of the dmabuf, unmapped below.
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            d.fd.as_raw_fd(),
            0,
        )
    };
    anyhow::ensure!(
        ptr != libc::MAP_FAILED,
        "mmap of the dmabuf: {}",
        std::io::Error::last_os_error()
    );
    // SAFETY: `len` bytes are mapped.
    let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, len) };
    let result = decode_rows(
        image.format.wgpu,
        image.format.swap_rb,
        &data[d.planes[0].offset as usize..],
        d.planes[0].stride as usize,
        d.size,
    );
    // SAFETY: mapped above.
    unsafe { libc::munmap(ptr, len) };
    result
}

fn vulkan_ctx(gpu: &GpuDevice, what: &str) -> Option<VulkanCtx> {
    match VulkanCtx::new(gpu) {
        Ok(ctx) => Some(ctx),
        Err(e) => {
            crate::support::skip::gpu(what, &format!("on {}: {e:#}", gpu.info.name));
            None
        }
    }
}

/// The headless scene, drawn into exported scan-out images in three
/// formats, read back three independent ways, equals the headless frame.
#[test]
fn scanout_image_matches_the_headless_frame() {
    let mut c = showcase("scanout");
    let headless = c.frame();
    c.save(&headless, "headless");
    let size = (headless.width, headless.height);
    let Some(ctx) = vulkan_ctx(&c.state.renderer.gpu, "the scan-out test") else {
        return;
    };
    // An independent device that only reads the dmabuf.
    let reader = second_gpu();
    let reader_ctx = VulkanCtx::new(&reader).ok();
    let node = render_node();
    eprintln!(
        "GPU: {} ({})",
        c.state.renderer.gpu.info.name, c.state.renderer.gpu.info.driver_info
    );

    let mut checked = 0;
    for fourcc in [
        DrmFourcc::Xrgb8888,
        DrmFourcc::Xbgr2101010,
        DrmFourcc::Xrgb2101010,
    ] {
        let format = scanout_format(fourcc).unwrap();
        let modifiers = ctx.exportable_modifiers(&format, size);
        if modifiers.is_empty() {
            crate::support::skip::skip(
                "scan-out images",
                crate::support::skip::Need::Part,
                &format!("{fourcc}: no modifier this driver can render and export"),
            );
            continue;
        }
        let image = alloc::allocate_vulkan(&ctx, size, &format, &modifiers)
            .unwrap_or_else(|e| panic!("allocating a {fourcc} scan-out image: {e:#}"));
        eprintln!(
            "{fourcc}: modifier {}, planes {:?}",
            modifier_name(image.dmabuf.modifier),
            image.dmabuf.planes
        );
        draw_into(&mut c, &image);
        let tolerance = if format.depth == 10 { 3 } else { 2 };
        let label = format!("{fourcc}").to_lowercase();

        let gpu = &c.state.renderer.gpu;
        let same =
            read_texture(gpu, &image.texture, format.swap_rb).expect("reading the texture back");
        let (d, at) = max_difference(&headless, &same);
        eprintln!("  the same texture through wgpu: max difference {d} at {at:?}");
        assert!(
            d <= tolerance,
            "{fourcc}: the scan-out texture differs by {d} at {at:?}"
        );

        let mut independent = 0;
        // 1. The dmabuf imported into another Vulkan device.
        if reader_ctx.as_ref().is_some_and(|c| c.dmabuf_import) {
            let texture = alloc::import_dmabuf(
                &reader.device,
                &image.dmabuf,
                format.wgpu,
                wgpu::TextureUsages::COPY_SRC,
                wgpu::TextureUses::COPY_SRC,
            )
            .unwrap_or_else(|e| panic!("{fourcc}: importing the dmabuf: {e:#}"));
            let read = read_texture(&reader, &texture, format.swap_rb)
                .expect("reading the imported dmabuf");
            let (d, at) = max_difference(&headless, &read);
            c.save(&read, &format!("{label}-reimported"));
            eprintln!("  re-imported into a second Vulkan device: max difference {d} at {at:?}");
            assert!(
                d <= tolerance,
                "{fourcc}: the re-imported dmabuf differs by {d} at {at:?}"
            );
            independent += 1;
        }
        // 2. GBM (the DRM driver's own allocator) maps it.
        if let Some(node) = &node {
            match read_with_gbm(node, &image) {
                Ok(read) => {
                    let (d, at) = max_difference(&headless, &read);
                    c.save(&read, &format!("{label}-gbm"));
                    eprintln!("  mapped through GBM: max difference {d} at {at:?}");
                    assert!(
                        d <= tolerance,
                        "{fourcc}: the GBM mapping differs by {d} at {at:?}"
                    );
                    independent += 1;
                }
                Err(e) => eprintln!("  GBM cannot map it: {e:#}"),
            }
        }
        // 3. mmap, when linear.
        if image.dmabuf.modifier == MOD_LINEAR {
            match read_with_mmap(&image) {
                Ok(read) => {
                    let (d, at) = max_difference(&headless, &read);
                    eprintln!("  mmap of the dmabuf: max difference {d} at {at:?}");
                    assert!(
                        d <= tolerance,
                        "{fourcc}: the mmapped dmabuf differs by {d} at {at:?}"
                    );
                    independent += 1;
                }
                Err(e) => eprintln!("  mmap: {e:#}"),
            }
        }
        assert!(
            independent > 0,
            "{fourcc}: no way to read the dmabuf other than the texture that drew it"
        );
        checked += 1;
    }
    if checked == 0 {
        crate::support::skip::gpu(
            "scan-out images",
            &format!(
                "{} cannot export any scan-out format as a dmabuf",
                c.state.renderer.gpu.info.name
            ),
        );
    }
}

/// Scan-out images from GBM, imported into Vulkan, take the same picture.
#[test]
fn gbm_scanout_image_matches_the_headless_frame() {
    if software_gpu() {
        crate::support::skip::gpu(
            "gbm_scanout_image_matches_the_headless_frame",
            "GBM buffers belong to the GPU's driver, not to lavapipe",
        );
        return;
    }
    let Some(node) = render_node() else {
        crate::support::skip::gpu(
            "gbm_scanout_image_matches_the_headless_frame",
            "no render node",
        );
        return;
    };
    let mut c = showcase("scanout-gbm");
    let headless = c.frame();
    let size = (headless.width, headless.height);
    let Some(ctx) = vulkan_ctx(&c.state.renderer.gpu, "the GBM test") else {
        return;
    };
    let gbm_device = gbm::Device::new(Card::open(&node).expect("opening the render node"))
        .expect("a GBM device");
    let format = scanout_format(DrmFourcc::Xrgb8888).unwrap();
    let modifiers = ctx.exportable_modifiers(&format, size);
    let image = alloc::allocate_gbm(
        &gbm_device,
        &c.state.renderer.gpu.device,
        size,
        &format,
        &modifiers,
    )
    .expect("a GBM scan-out image imported into Vulkan");
    eprintln!(
        "GBM ({}): modifier {}, planes {:?}",
        gbm_device.backend_name(),
        modifier_name(image.dmabuf.modifier),
        image.dmabuf.planes
    );
    draw_into(&mut c, &image);
    let gpu = &c.state.renderer.gpu;
    let same = read_texture(gpu, &image.texture, false).expect("reading back");
    let (d, at) = max_difference(&headless, &same);
    eprintln!("the imported texture through wgpu: max difference {d} at {at:?}");
    assert!(d <= 2, "the GBM image differs by {d} at {at:?}");
    // The dmabuf in a second Vulkan device.
    let reader = second_gpu();
    let texture = alloc::import_dmabuf(
        &reader.device,
        &image.dmabuf,
        format.wgpu,
        wgpu::TextureUsages::COPY_SRC,
        wgpu::TextureUses::COPY_SRC,
    )
    .expect("importing the GBM dmabuf into a second device");
    let read = read_texture(&reader, &texture, false).expect("reading back");
    let (d, at) = max_difference(&headless, &read);
    eprintln!("re-imported into a second Vulkan device: max difference {d} at {at:?}");
    assert!(d <= 2, "the re-imported GBM image differs by {d} at {at:?}");
    // Independent of Vulkan: GBM maps its own buffer, if the driver can.
    let bo = image.gbm.as_ref().unwrap();
    match bo.map(0, 0, size.0, size.1, |m| {
        decode_rows(format.wgpu, false, m.buffer(), m.stride() as usize, size)
    }) {
        Ok(read) => {
            let read = read.expect("decoding the mapping");
            let (d, at) = max_difference(&headless, &read);
            c.save(&read, "gbm-mapped");
            eprintln!("the GBM buffer mapped: max difference {d} at {at:?}");
            assert!(d <= 2, "the mapped GBM buffer differs by {d} at {at:?}");
        }
        Err(e) => eprintln!("GBM cannot map its own buffer: {e}"),
    }
}

/// A sync file comes out of a wgpu submission, is a sync file to the
/// kernel, and signals; the semaphore serves frame after frame.
#[test]
fn sync_file_from_a_wgpu_submission_signals() {
    let _watch = Watch::new("exporting sync files");
    let gpu = test_gpu();
    let Some(ctx) = vulkan_ctx(&gpu, "the sync file test") else {
        return;
    };
    if !can_export_sync_fd(&ctx) {
        crate::support::skip::gpu(
            "sync files",
            &format!("{} cannot export them", gpu.info.name),
        );
        return;
    }
    let mut exporter = SyncFdExporter::new(&ctx).expect("an exportable semaphore");
    // Enough work that the fence is likely still pending at export.
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("work"),
        size: wgpu::Extent3d {
            width: 4096,
            height: 4096,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    for frame in 0..5 {
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        for i in 0..16 {
            let _ = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: f64::from(i) / 16.0,
                            ..wgpu::Color::BLACK
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        let submitted = limen::backend::drm::clock::monotonic_now();
        let (_, fd) = exporter.submit(&gpu, [encoder.finish()]);
        let fd = fd
            .expect("exporting the sync file")
            .expect("the submission took the semaphore");
        let status = sync_file_status(fd.as_fd()).expect("SYNC_IOC_FILE_INFO on the exported fd");
        assert!(status.status >= 0, "fence error {}", status.status);
        assert!(status.fences >= 1);
        let signalled = wait_sync_file(fd.as_fd(), Duration::from_secs(10)).expect("poll");
        assert!(signalled, "the sync file did not signal within 10 s");
        let after = sync_file_status(fd.as_fd()).unwrap();
        assert_eq!(after.status, 1, "signalled");
        // When it signalled: the GPU's finish, which the DRM backend's
        // late-frame budget measures.
        // (lavapipe's sync files hold an already signalled stub fence,
        // stamped long before.)
        let done = signal_time(fd.as_fd()).expect("a signal time");
        let now = limen::backend::drm::clock::monotonic_now();
        assert!(done <= now, "signalled at {done:?}, now {now:?}");
        if !software_gpu() {
            assert!(
                done >= submitted,
                "signalled at {done:?}, submitted at {submitted:?}"
            );
        }
        eprintln!(
            "frame {frame}: sync file on timeline {:?}, {} fence(s), status {} at export, {} after poll",
            status.name, status.fences, status.status, after.status
        );
    }
    // An export that fails leaves the semaphore's signal
    // pending; it is replaced, and the next frames' sync files signal as
    // before.
    exporter.fail_next_export();
    let encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
    let (_, failed) = exporter.submit(&gpu, [encoder.finish()]);
    assert!(failed.is_err());
    assert_eq!(exporter.renewals, 1);
    for _ in 0..3 {
        let encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let (_, fd) = exporter.submit(&gpu, [encoder.finish()]);
        if let Some(fd) = fd.expect("exporting after the renewal") {
            assert!(wait_sync_file(fd.as_fd(), Duration::from_secs(10)).unwrap());
        }
    }
    // An empty submission signals too (or the driver says it already
    // has), and the semaphore stays usable.
    let (_, fd) = exporter.submit(&gpu, std::iter::empty::<wgpu::CommandBuffer>());
    if let Some(fd) = fd.unwrap() {
        assert!(wait_sync_file(fd.as_fd(), Duration::from_secs(10)).unwrap());
    }
}

/// A sync file exported on a device other threads submit to at the same
/// time covers its own submission: the semaphore is staged and submitted
/// under the device's submission lock, so another thread's submission
/// (here: empty ones, as fast as they come) cannot take it and signal it
/// early. Each frame is real work (about 15 ms on an RTX 4060); when its
/// sync file signals, the frame's own submission must be done. With the
/// other threads submitting past the lock (`gpu.queue.submit`), this fails
/// on the first frame or so.
#[test]
fn sync_file_covers_its_own_submission_on_a_shared_device() {
    let _watch = Watch::new("exporting sync files while other threads submit");
    let gpu = test_gpu();
    let Some(ctx) = vulkan_ctx(&gpu, "the shared sync file test") else {
        return;
    };
    if !can_export_sync_fd(&ctx) {
        crate::support::skip::gpu(
            "sync files",
            &format!("{} cannot export them", gpu.info.name),
        );
        return;
    }
    // Stops the other threads however the test ends.
    struct Stop(Arc<std::sync::atomic::AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        }
    }
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopper = Stop(Arc::clone(&stop));
    let others: Vec<_> = (0..3)
        .map(|_| {
            let gpu = Arc::clone(&gpu);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    let encoder = gpu
                        .device
                        .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
                    gpu.submit([encoder.finish()]);
                    std::thread::yield_now();
                }
            })
        })
        .collect();
    let mut exporter = SyncFdExporter::new(&ctx).expect("an exportable semaphore");
    // Less on lavapipe, where it is CPU time of a shared machine.
    let (size, clears, frames) = if software_gpu() {
        (1024, 8, 10)
    } else {
        (4096, 32, 40)
    };
    let texture = gpu.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("work"),
        size: wgpu::Extent3d {
            width: size,
            height: size,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba16Float,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let mut exported = 0;
    for frame in 0..frames {
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        for i in 0..clears {
            let _ = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: None,
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            g: f64::from(i) / f64::from(clears),
                            ..wgpu::Color::BLACK
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        let (index, fd) = exporter.submit(&gpu, [encoder.finish()]);
        if let Some(fd) = fd.expect("exporting the sync file") {
            assert!(
                wait_sync_file(fd.as_fd(), Duration::from_secs(10)).unwrap(),
                "frame {frame}: the sync file did not signal within 10 s"
            );
            exported += 1;
        }
        // The frame is done (the sync file signalled, or the driver said it
        // had already). A little slack: wgpu's own fence is signalled in
        // the same batch, a moment apart.
        gpu.wait_for(Some(index), Duration::from_millis(2))
            .unwrap_or_else(|e| {
                panic!("frame {frame}: its sync file signalled before the frame was done: {e:#}")
            });
    }
    drop(stopper);
    for other in others {
        other.join().unwrap();
    }
    eprintln!("{exported} of {frames} frames had a sync file to wait for");
}

/// The cursor plane's buffers on this GPU (`drm::cursor`), as far as a
/// user without the card node can see them: the driver's cursor size
/// (asked on the render node), and a GBM `CURSOR | WRITE` buffer of 64x64
/// and 256x256: allocated, written with `gbm_bo_write` as limen writes it,
/// and read back through GBM's map where the driver can. Dumb buffers need
/// the card node (the supervised run checks them, `docs/drm.md`). What the
/// driver does not offer is said on stderr: limen then uses the dumb
/// buffer, or composes the cursor.
#[test]
fn a_gbm_cursor_buffer_holds_what_the_cpu_wrote() {
    use limen::backend::drm::cursor;
    if software_gpu() {
        crate::support::skip::gpu(
            "a_gbm_cursor_buffer_holds_what_the_cpu_wrote",
            "GBM buffers belong to the GPU's driver, not to lavapipe",
        );
        return;
    }
    let Some(node) = render_node() else {
        crate::support::skip::gpu(
            "a_gbm_cursor_buffer_holds_what_the_cpu_wrote",
            "no render node",
        );
        return;
    };
    let card = Card::open(&node).expect("opening the render node");
    eprintln!(
        "{}: DRM_CAP_CURSOR_WIDTH/HEIGHT (64x64 if unsaid): {:?}",
        node.display(),
        card.cursor_size()
    );
    let gbm_device = gbm::Device::new(card).expect("a GBM device");
    let backend = gbm_device.backend_name().to_string();
    for size in [(64u32, 64u32), (256, 256)] {
        let mut bo = match cursor::allocate_gbm(&gbm_device, size) {
            Ok(bo) => bo,
            Err(e) => {
                eprintln!("GBM ({backend}): no CURSOR | WRITE buffer of {size:?}: {e}");
                continue;
            }
        };
        let stride = bo.stride();
        eprintln!(
            "GBM ({backend}): CURSOR | WRITE buffer of {size:?}: stride {stride}, modifier {}",
            modifier_name(u64::from(bo.modifier()))
        );
        assert!(stride >= size.0 * 4, "a row does not fit its stride");
        // A picture with something different in every pixel.
        let picture: Vec<u8> = (0..size.0 * size.1)
            .flat_map(|i| {
                let (x, y) = (i % size.0, i / size.0);
                [x as u8, y as u8, (x ^ y) as u8, 255]
            })
            .collect();
        let mut bytes = vec![0u8; stride as usize * size.1 as usize];
        cursor::fill(&mut bytes, stride as usize, size, &picture, size);
        if let Err(e) = cursor::write_gbm(&mut bo, &bytes) {
            eprintln!("GBM ({backend}): gbm_bo_write of {size:?} refused: {e}");
            continue;
        }
        match bo.map(0, 0, size.0, size.1, |m| {
            let mut read = Vec::with_capacity(picture.len());
            for y in 0..size.1 as usize {
                read.extend_from_slice(
                    &m.buffer()[y * m.stride() as usize..][..size.0 as usize * 4],
                );
            }
            read
        }) {
            Ok(read) => {
                assert!(
                    read == picture,
                    "the GBM cursor buffer does not hold what was written"
                );
                eprintln!("GBM ({backend}): {size:?} written and read back: equal");
            }
            Err(e) => eprintln!("GBM ({backend}): cannot map the cursor buffer to check it: {e}"),
        }
    }
}

/// The exported dmabuf imports into the DRM driver (PRIME on the render
/// node) and, if this user may open the card node, becomes a framebuffer
/// (`ADDFB2` with its modifier) that is removed again. Never takes master.
#[test]
fn exported_image_becomes_a_framebuffer() {
    let _watch = Watch::new("allocating a scan-out image");
    let gpu = test_gpu();
    let Some(ctx) = vulkan_ctx(&gpu, "the framebuffer test") else {
        return;
    };
    let format = scanout_format(DrmFourcc::Xrgb8888).unwrap();
    let size = (1920, 1080);
    let modifiers = ctx.exportable_modifiers(&format, size);
    if modifiers.is_empty() {
        crate::support::skip::gpu(
            "exported_image_becomes_a_framebuffer",
            &format!("{} cannot export XRGB8888", gpu.info.name),
        );
        return;
    }
    let image = alloc::allocate_vulkan(&ctx, size, &format, &modifiers).expect("allocating");

    if software_gpu() {
        crate::support::skip::gpu(
            "PRIME and ADDFB2",
            "lavapipe dmabufs belong to no DRM driver",
        );
        return;
    }
    let render = render_node().expect("a render node");
    let render = Card::open(&render).expect("opening the render node");
    let handle = render
        .prime_fd_to_buffer(image.dmabuf.fd.as_fd())
        .expect("PRIME import of the exported dmabuf");
    eprintln!("PRIME import on the render node: GEM handle {handle:?}");
    let _ = render.close_buffer(handle);

    let Some(card_path) = limen::backend::drm::probe::default_card() else {
        crate::support::skip::gpu("ADDFB2", "no card node");
        return;
    };
    let card = match Card::open(&card_path) {
        Ok(card) => card,
        Err(e) => {
            crate::support::skip::skip(
                "ADDFB2",
                crate::support::skip::Need::Program,
                &format!(
                    "cannot open {} as this user: {e} (errno {})",
                    card_path.display(),
                    e.raw_os_error().unwrap_or(0)
                ),
            );
            return;
        }
    };
    if card.is_master() {
        // Nobody else was master; give it back at once.
        let _ = smithay::reexports::drm::Device::release_master_lock(&card);
        eprintln!("the card had no master; dropped the master the open gave us");
    }
    let fb = kms::add_framebuffer(&card, &image);
    match fb {
        Ok(fb) => {
            eprintln!("ADDFB2 on {}: framebuffer {:?}", card_path.display(), fb.fb);
            kms::remove_framebuffer(&card, fb);
        }
        Err(e) => panic!(
            "ADDFB2 of the exported image failed: {e} (errno {})",
            e.raw_os_error().unwrap_or(0)
        ),
    }
}

/// Frames go round a swapchain of three images as in the DRM backend:
/// acquired from the foreign queue family before a frame, released after
/// it (with the sync file of the release's submission). Every image read
/// from a second device after its release holds the frame.
#[test]
fn swapchain_frames_with_ownership_transfers() {
    let mut c = showcase("scanout-ownership");
    let headless = c.frame();
    let size = (headless.width, headless.height);
    let Some(ctx) = vulkan_ctx(&c.state.renderer.gpu, "the ownership test") else {
        return;
    };
    let format = scanout_format(DrmFourcc::Xrgb8888).unwrap();
    let modifiers = ctx.exportable_modifiers(&format, size);
    if modifiers.is_empty() {
        crate::support::skip::gpu("the ownership test", "no exportable XRGB8888 modifier");
        return;
    }
    let images: Vec<ScanoutImage> = (0..3)
        .map(|_| alloc::allocate_vulkan(&ctx, size, &format, &modifiers).unwrap())
        .collect();
    let mut released = [false; 3];
    let mut exporter = can_export_sync_fd(&ctx).then(|| SyncFdExporter::new(&ctx).unwrap());
    for frame in 0..7 {
        let slot = frame % 3;
        let gpu = &c.state.renderer.gpu;
        if released[slot] {
            let acquire = alloc::ownership_barriers(
                &ctx,
                &gpu.device,
                &[images[slot].raw],
                alloc::Ownership::Acquire,
            );
            gpu.submit([acquire]);
        }
        draw_into(&mut c, &images[slot]);
        let gpu = &c.state.renderer.gpu;
        let release = alloc::ownership_barriers(
            &ctx,
            &gpu.device,
            &[images[slot].raw],
            alloc::Ownership::Release,
        );
        match &mut exporter {
            Some(e) => {
                let (index, fd) = e.submit(gpu, [release]);
                match fd.unwrap() {
                    Some(fd) => {
                        assert!(wait_sync_file(fd.as_fd(), Duration::from_secs(10)).unwrap())
                    }
                    // Signalled already.
                    None => gpu.wait_for(Some(index), Duration::ZERO).unwrap(),
                }
            }
            None => {
                gpu.submit([release]);
            }
        }
        released[slot] = true;
    }
    let gpu = &c.state.renderer.gpu;
    gpu.wait_idle(GPU_WAIT).unwrap();
    let reader = second_gpu();
    if !VulkanCtx::new(&reader).is_ok_and(|r| r.dmabuf_import) {
        crate::support::skip::gpu(
            "the ownership test's read back",
            "the second device cannot import dmabufs",
        );
        return;
    }
    for (i, image) in images.iter().enumerate() {
        let texture = alloc::import_dmabuf(
            &reader.device,
            &image.dmabuf,
            format.wgpu,
            wgpu::TextureUsages::COPY_SRC,
            wgpu::TextureUses::COPY_SRC,
        )
        .unwrap();
        let read = read_texture(&reader, &texture, false).unwrap();
        let (d, at) = max_difference(&headless, &read);
        eprintln!("image {i}: max difference {d} at {at:?}");
        assert!(d <= 2, "image {i} differs by {d} at {at:?}");
    }
}
