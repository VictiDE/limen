//! dmabuf import: `zwp_linux_dmabuf_v1`, buffers in GPU memory composed in
//! place, failures, buffer lifetimes, explicit sync, and a real client.
//!
//! Buffers come from the stub client (`--dmabuf`) or from a client inside
//! the test, both allocating with Vulkan on the GPU (`tools/stub-client/gpu.rs`).
//! On a device that cannot import dmabufs (lavapipe, the default for
//! tests) the global must not exist; every other test then prints why it
//! is skipped and passes. Run them with `LIMEN_TEST_GPU=hardware`.
//! Pictures land in `target/scenarios/`.
//!
//! Every Vulkan device on NVIDIA takes about 200 MB of video memory, and a
//! test here uses two or three (the compositor's, the client's, a stub
//! client's), so the tests take turns ([`gpu_turn`]) instead of running all
//! at once on a GPU other programs share. The compositor's and the
//! in-test client's devices are the two shared devices of the test process
//! (`harness::hardware_gpu`, `harness::second_gpu`), opened once and never
//! destroyed; only the stub client, a process of its own, opens one per
//! test.

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

mod client;
#[path = "../../tools/stub-client/gpu.rs"]
mod gpu;
#[path = "../scenarios/harness.rs"]
mod harness;
mod lifetime;
mod scaena;
#[path = "../support/mod.rs"]
mod support;
mod sync;
// The watchdog's own test, so that this target is shown to be watched too.
#[path = "../scenarios/watchdog.rs"]
mod watchdog;
mod wm_sync;

use harness::Compositor;
use limen::render::capture::RgbaImage;
use smithay::backend::allocator::Fourcc;

// `gpu` (shared with the stub client) finds it here.
use support::vram;

use client::DmabufClient;

/// Held for the whole of a test that uses the GPU: one such test at a time.
pub fn gpu_turn() -> std::sync::MutexGuard<'static, ()> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    TURN.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The fds open in this process (the compositor's and the in-test
/// clients'): tests that make and drop many fd-owning objects check that
/// none stay.
pub fn open_fds() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .expect("reading /proc/self/fd")
        .count()
}

/// True (after printing why) when this compositor cannot take dmabufs, so
/// the calling test should stop here.
pub fn skip_without_dmabuf(compositor: &Compositor, test: &str) -> bool {
    if compositor.state.dmabuf_available() {
        return false;
    }
    crate::support::skip::gpu(
        test,
        &format!(
            "the compositor's GPU ({}) cannot import dmabufs; run with LIMEN_TEST_GPU=hardware",
            compositor.state.renderer.gpu.info.name
        ),
    );
    true
}

/// The dmabuf importer of a compositor that has one.
pub fn importer(compositor: &Compositor) -> &limen::render::dmabuf::DmabufImporter {
    compositor
        .state
        .renderer
        .dmabuf
        .as_ref()
        .expect("the compositor imports dmabufs")
}

/// Runs the stub client with `args` under a compositor placing windows in
/// columns, and returns the frame showing `windows` and what the client
/// printed. `None` when dmabufs cannot be tested here.
fn stub_frame(name: &str, args: &[&str], windows: &[&str]) -> Option<(RgbaImage, Vec<String>)> {
    let mut compositor = Compositor::start_fallback(name);
    if args.contains(&"--dmabuf") && skip_without_dmabuf(&compositor, name) {
        return None;
    }
    let client = compositor.spawn_client(args);
    compositor.wait_for_windows(windows);
    let frame = compositor.frame();
    compositor.save(&frame, "frame");
    let lines = compositor.client(client).lines();
    Some((frame, lines))
}

/// Largest per-channel difference between two pictures of the same size.
fn worst_difference(a: &RgbaImage, b: &RgbaImage) -> u8 {
    assert_eq!((a.width, a.height), (b.width, b.height));
    a.pixels
        .iter()
        .zip(&b.pixels)
        .map(|(a, b)| a.abs_diff(*b))
        .max()
        .unwrap_or(0)
}

/// On lavapipe there is no dmabuf global (and no syncobj one); on a GPU
/// there is, with a default feedback that names the render node and lists
/// exactly what the device can import.
#[test]
fn global_follows_the_gpu() {
    let _turn = gpu_turn();
    let mut compositor = Compositor::start("dmabuf-global");
    let mut client = DmabufClient::connect(&mut compositor);
    let advertised = client.has_global("zwp_linux_dmabuf_v1");
    assert_eq!(advertised, compositor.state.dmabuf_available());
    if !compositor.state.dmabuf_available() {
        assert!(!client.has_global("wp_linux_drm_syncobj_manager_v1"));
        assert!(compositor.state.renderer.dmabuf.is_none());
        eprintln!(
            "no dmabuf global on {}, as expected for a device without a DRM node",
            compositor.state.renderer.gpu.info.name
        );
        return;
    }
    let version = client
        .state
        .globals
        .iter()
        .find(|(_, i, _)| i == "zwp_linux_dmabuf_v1")
        .unwrap()
        .2;
    assert!(version >= 4, "zwp_linux_dmabuf_v1 version {version}");
    assert_eq!(
        client.has_global("wp_linux_drm_syncobj_manager_v1"),
        compositor.state.explicit_sync_available()
    );

    let _dmabuf = client.dmabuf(&mut compositor);
    let support = &importer(&compositor).support;
    let feedback = &client.state.feedback;
    assert_eq!(feedback.main_device, Some(support.main_device));
    assert_eq!(feedback.tranches.len(), 1, "{:?}", feedback.tranches);
    let tranche = &feedback.tranches[0];
    assert_eq!(tranche.target_device, Some(support.main_device));
    assert_eq!(tranche.flags, 0);
    let expected: Vec<(u32, u64)> = support
        .feedback_formats()
        .iter()
        .map(|f| (f.code as u32, u64::from(f.modifier)))
        .collect();
    let mut offered = tranche.formats.clone();
    offered.sort();
    let mut wanted = expected.clone();
    wanted.sort();
    assert_eq!(offered, wanted);
    for fourcc in [
        Fourcc::Argb8888,
        Fourcc::Xrgb8888,
        Fourcc::Abgr8888,
        Fourcc::Xbgr8888,
    ] {
        let modifiers = client.offered(fourcc);
        assert!(!modifiers.is_empty(), "{fourcc:?} is not offered");
        eprintln!("{fourcc:?}: modifiers {modifiers:x?}");
    }
}

/// A window of black and white stripes and colour blocks and a translucent
/// window, from dmabufs in GPU memory, give the same picture as from wl_shm.
#[test]
fn dmabuf_windows_match_shm() {
    let _turn = gpu_turn();
    let windows = ["a", "b"];
    let args = [
        "--window",
        "a=ff0000",
        "--pattern",
        "stripes",
        "--window",
        "b=80ff8000",
    ];
    let mut dmabuf_args = args.to_vec();
    dmabuf_args.push("--dmabuf");
    let Some((dmabuf, lines)) = stub_frame("dmabuf-vs-shm-dmabuf", &dmabuf_args, &windows) else {
        return;
    };
    let (shm, _) = stub_frame("dmabuf-vs-shm-shm", &args, &windows).unwrap();
    assert!(
        lines.iter().any(|l| l.starts_with("dmabuf XR24 "))
            && lines.iter().any(|l| l.starts_with("dmabuf AR24 ")),
        "the client did not use dmabufs: {lines:?}"
    );
    let worst = worst_difference(&dmabuf, &shm);
    assert_eq!(worst, 0, "dmabuf and shm pictures differ by up to {worst}");

    // And the pixels are what the pattern says: stripes in the top half of
    // window a, its colour blocks in the bottom half.
    let stripes_y = 32 + 100;
    harness::assert_pixel(&dmabuf, 32 + 4, stripes_y, [0, 0, 0], 0);
    harness::assert_pixel(&dmabuf, 32 + 12, stripes_y, [255, 255, 255], 0);
    let blocks_y = 32 + 600;
    harness::assert_pixel(&dmabuf, 32 + 50, blocks_y, [255, 0, 0], 0);
}

/// Every format limen offers shows the same picture as shm: the channel
/// orders, the alpha formats (translucent window) and the X formats
/// (alpha ignored), 8 and 10 bits.
#[test]
fn every_format_matches_shm() {
    let _turn = gpu_turn();
    let windows = ["a", "b"];
    let cases: [(&str, &str, u8); 6] = [
        ("AR24", "80ff8000", 0),
        ("AB24", "80ff8000", 0),
        ("XR24", "ff8040", 0),
        ("XB24", "ff8040", 0),
        // 10-bit: rounding from 8 bits; 2-bit alpha, so opaque only.
        ("AB30", "ff8040", 1),
        ("XB30", "ff8040", 1),
    ];
    for (format, colour, tolerance) in cases {
        let b = format!("b={colour}");
        let args = [
            "--window",
            "a=000000",
            "--pattern",
            "stripes",
            "--window",
            &b,
        ];
        let mut dmabuf_args = args.to_vec();
        dmabuf_args.extend(["--dmabuf", "--dmabuf-format", format]);
        let name = format!("dmabuf-format-{}", format.to_lowercase());
        let Some((dmabuf, lines)) = stub_frame(&name, &dmabuf_args, &windows) else {
            return;
        };
        assert!(
            lines
                .iter()
                .any(|l| l.starts_with(&format!("dmabuf {format} "))),
            "{format}: {lines:?}"
        );
        let (shm, _) = stub_frame(&format!("{name}-shm"), &args, &windows).unwrap();
        let worst = worst_difference(&dmabuf, &shm);
        assert!(
            worst <= tolerance,
            "{format}: dmabuf and shm differ by up to {worst}"
        );
    }
}
