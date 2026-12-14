//! limen's GPU memory (`render::accounting`, `docs/memory.md`): the glass
//! ladder has its full-resolution levels only while a blur reads them, and
//! draws the same picture without them; outputs that are dark, or have
//! had no glass for a while, keep none.

use limen::render::{accounting::Report, capture::RgbaImage};

use crate::scenes::{self, Scene};

/// The bytes of the backdrop ladder of every output (its textures are
/// labelled `backdrop ...`, `render::passes::backdrop`).
fn ladder_bytes(scene: &Scene) -> u64 {
    scene.c.state.renderer.gpu.poll();
    Report::of(&scene.c.state.renderer.gpu)
        .items
        .iter()
        .filter(|i| i.what.starts_with("backdrop"))
        .map(|i| i.bytes)
        .sum()
}

/// Whether each output keeps a pyramid, and whether it has the
/// full-resolution levels.
fn pyramids(scene: &mut Scene) -> Vec<Option<bool>> {
    scene
        .c
        .state
        .backend
        .as_headless_mut()
        .expect("a headless compositor")
        .render_states()
        .map(|s| s.pyramid_kind())
        .collect()
}

/// The next frame drawn in full.
fn full_frame(scene: &mut Scene) -> RgbaImage {
    scene.c.state.backend.forget_frames();
    scene.c.state.mark_changed();
    scene.frame();
    scene.c.frame()
}

/// The bar's blur (22 px) reads no full-resolution level: the pyramid has
/// none, takes about half the memory, and the frame is the same, byte for
/// byte, as one drawn with them.
#[test]
fn the_ladder_without_its_finest_levels_draws_the_same_picture() {
    let _memory = crate::harness::measuring_memory();
    let mut scene = scenes::desktop("vram-same", "640x360", true, false);
    scene.c.state.renderer.verify_damage = true;
    let half = full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    let half_bytes = ladder_bytes(&scene);

    scene.c.state.renderer.set_fine_ladder(true);
    let fine = full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(true)]);
    let fine_bytes = ladder_bytes(&scene);
    assert!(
        half.pixels == fine.pixels,
        "the frame differs without the ladder's full-resolution levels"
    );
    // 640x360 (640x384 padded): about 9 MB with them, 4 without (the
    // damage check's reference has a ladder too).
    assert!(
        half_bytes * 10 < fine_bytes * 6,
        "the ladder took {half_bytes} bytes without its finest levels, {fine_bytes} with them"
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// A blur that reads the full-resolution levels (here the bar's, held
/// under 2 px by `max_blur_sigma`) gets a pyramid that has them at once;
/// it keeps them while such blurs come and go, and lets go of them
/// `FINE_GRACE_FRAMES` frames after the last.
#[test]
fn a_fine_blur_gets_the_finest_levels_and_they_go_later() {
    let _memory = crate::harness::measuring_memory();
    use limen::render::passes::material::FINE_GRACE_FRAMES;
    let mut scene = scenes::desktop("vram-fine", "320x200", true, true);
    scene.c.state.renderer.verify_damage = true;
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);

    scene.c.state.renderer.max_blur_sigma = Some(1.5);
    full_frame(&mut scene);
    assert_eq!(
        pyramids(&mut scene),
        [Some(true)],
        "no fine levels for a fine blur"
    );

    // The blinking cursor's frames (painted in part: a full repaint
    // forgets the pyramid), checked against full repaints.
    scene.c.state.renderer.max_blur_sigma = None;
    scene.frame();
    assert_eq!(
        pyramids(&mut scene),
        [Some(true)],
        "the fine levels went at once"
    );
    let mut frames = 1;
    while pyramids(&mut scene) == [Some(true)] {
        scene.frame();
        frames += 1;
        assert!(
            frames <= FINE_GRACE_FRAMES + 2,
            "the fine levels stayed {frames} frames"
        );
    }
    assert!(
        frames >= FINE_GRACE_FRAMES,
        "the fine levels went after {frames} frames"
    );
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// An output at rest draws a frame now and then: the full-resolution
/// levels a fine blur read once go at the first frame `FINE_GRACE_TIME`
/// after it, however few frames came between (the lock
/// face's glass left them for hours, 85 MiB at 2560x1440); a frame before
/// that keeps them.
#[test]
fn the_finest_levels_go_by_time_too() {
    let _memory = crate::harness::measuring_memory();
    use limen::render::passes::material::FINE_GRACE_TIME;
    use std::time::Duration;
    let mut scene = scenes::desktop("vram-fine-time", "320x200", true, true);
    scene.c.state.renderer.verify_damage = true;
    scene.c.state.renderer.max_blur_sigma = Some(1.5);
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(true)]);
    let fine_bytes = ladder_bytes(&scene);
    scene.c.state.renderer.max_blur_sigma = None;
    scene.frame();
    // Half the grace in time, a frame: kept.
    scene.c.state.advance_clock(FINE_GRACE_TIME / 2);
    scene.frame();
    assert_eq!(
        pyramids(&mut scene),
        [Some(true)],
        "the fine levels went before their time"
    );
    // Past it, with a handful of frames since the last fine blur.
    scene
        .c
        .state
        .advance_clock(FINE_GRACE_TIME / 2 + Duration::from_millis(100));
    scene.frame();
    assert_eq!(
        pyramids(&mut scene),
        [Some(false)],
        "the fine levels stayed past FINE_GRACE_TIME"
    );
    let half_bytes = ladder_bytes(&scene);
    assert!(
        half_bytes * 10 < fine_bytes * 6,
        "the ladder took {fine_bytes} bytes with its finest levels, {half_bytes} after they went"
    );
    // A fine blur again gets them again at once.
    scene.c.state.renderer.max_blur_sigma = Some(1.5);
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(true)]);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// The bytes of every image an output keeps between frames: its working
/// image, glass ladder and animation layers (`Kind::Output` and
/// `Kind::Effects`; the headless backend's own target apart, and the
/// renderer's own buffers, one set for every output whatever its power:
/// the effects' uniforms and their grids' lags).
fn output_bytes(scene: &Scene) -> u64 {
    use limen::render::accounting::Kind;
    scene.c.state.renderer.gpu.poll();
    Report::of(&scene.c.state.renderer.gpu)
        .items
        .iter()
        .filter(|i| matches!(i.kind, Some(Kind::Output | Kind::Effects)))
        .filter(|i| i.what != "headless output" && i.owner != "renderer")
        .map(|i| i.bytes)
        .sum()
}

/// Monitors powered off let go of every image their outputs keep between
/// frames; the wake draws the same frame again, in full.
#[test]
fn dark_outputs_keep_no_images() {
    let _memory = crate::harness::measuring_memory();
    let mut scene = scenes::desktop("vram-dark", "640x360", true, false);
    scene.c.state.renderer.verify_damage = true;
    let lit = full_frame(&mut scene);
    let kept = output_bytes(&scene);
    // The working image (640x360) and the ladder at least.
    assert!(kept > 640 * 360 * 8, "{kept} bytes kept while lit");

    scene.c.state.power_off_monitors("a test");
    let states: Vec<bool> = scene
        .c
        .state
        .backend
        .as_headless_mut()
        .unwrap()
        .render_states()
        .map(|s| s.has_working_image() || s.pyramid_kind().is_some())
        .collect();
    assert_eq!(states, [false], "a dark output kept its images");
    let dark = output_bytes(&scene);
    assert!(dark < 64 * 1024, "{dark} bytes kept while dark");

    scene.c.state.power_on_monitors("a test");
    let woken = full_frame(&mut scene);
    assert!(
        woken.pixels == lit.pixels,
        "the frame after the wake is not the one before"
    );
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// Frames without glass (high contrast draws none) let go of the output's
/// pyramid `IDLE_GLASS_FRAMES` frames later; glass coming back makes it
/// again.
#[test]
fn an_output_without_glass_lets_go_of_its_ladder() {
    let _memory = crate::harness::measuring_memory();
    use limen::render::passes::material::IDLE_GLASS_FRAMES;
    let mut scene = scenes::desktop("vram-no-glass", "320x200", true, true);
    scene.c.state.renderer.verify_damage = true;
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    scene.c.state.set_high_contrast(true);
    let mut frames = 0;
    while pyramids(&mut scene) != [None] {
        scene.frame();
        frames += 1;
        assert!(
            frames <= IDLE_GLASS_FRAMES + 2,
            "the ladder stayed {frames} frames without glass"
        );
    }
    assert!(
        frames > IDLE_GLASS_FRAMES,
        "the ladder went after {frames} frames"
    );
    assert_eq!(
        ladder_bytes(&scene),
        0,
        "the ladder's images are still there"
    );
    scene.c.state.set_high_contrast(false);
    full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// Under a full-screen video that hides the glass bar, the output keeps
/// no ladder for long.
#[test]
fn a_full_screen_video_leaves_no_ladder() {
    let _memory = crate::harness::measuring_memory();
    use limen::render::passes::material::IDLE_GLASS_FRAMES;
    let mut scene = scenes::video_over("vram-video", "640x360", true);
    for _ in 0..IDLE_GLASS_FRAMES + 2 {
        scene.frame();
    }
    assert_eq!(pyramids(&mut scene), [None]);
    assert_eq!(ladder_bytes(&scene), 0);
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// `memory trim` (and the card short of memory) lets go of the glass
/// ladders; the next frames make them again and draw the same.
#[test]
fn trimming_lets_go_of_the_ladders() {
    let _memory = crate::harness::measuring_memory();
    let mut scene = scenes::desktop("vram-trim", "640x360", true, false);
    scene.c.state.renderer.verify_damage = true;
    let before = full_frame(&mut scene);
    assert!(ladder_bytes(&scene) > 0);
    scene.c.state.backend.trim();
    assert_eq!(pyramids(&mut scene), [None]);
    assert_eq!(
        ladder_bytes(&scene),
        0,
        "the ladder's images are still there"
    );
    let after = full_frame(&mut scene);
    assert_eq!(pyramids(&mut scene), [Some(false)]);
    assert!(before.pixels == after.pixels, "the frame changed");
    assert_eq!(scene.c.state.renderer.gpu_errors.total, 0);
}

/// The standard scene's GPU memory, as `gpu-memory` accounts it: two
/// 1920x1080 outputs, each with a wallpaper, a glass bar and windows (one
/// a blinking terminal). Fails if it grows past what it was when the
/// reductions of `docs/memory.md` ("GPU memory") were made, plus a margin:
/// what grows it should be looked at, and the bound moved on purpose.
#[test]
fn the_standard_scene_stays_within_its_gpu_memory() {
    let _memory = crate::harness::measuring_memory();
    let mut scene = scenes::two_outputs("vram-standard", (1920, 1080), (1920, 1080));
    for _ in 0..6 {
        scene.frame();
    }
    scene.c.state.renderer.gpu.poll();
    let report = Report::of(&scene.c.state.renderer.gpu);
    eprintln!("{}", report.table());
    let mib = |b: u64| b as f64 / f64::from(1u32 << 20);
    // The report adds up: every allocation is an item.
    assert_eq!(
        report.items.iter().map(|i| i.bytes).sum::<u64>(),
        report.allocated
    );
    // Everything of limen's is labelled; wgpu's own (its zero buffer) is
    // small.
    let unlabelled: u64 = report
        .items
        .iter()
        .filter(|i| i.kind.is_none())
        .map(|i| i.bytes)
        .sum();
    assert!(unlabelled < 1 << 20, "{unlabelled} bytes not limen's");
    assert_eq!(pyramids(&mut scene), [Some(false), Some(false)]);
    // On lavapipe the device memory is the process's `memfd:allocation`
    // mappings: at least the allocator's blocks (and, run alone, about 13
    // MiB more of lavapipe's own; other tests' devices add theirs).
    if let Some(memfd) = lavapipe_memory() {
        eprintln!(
            "lavapipe device memory of the process {:.1} MiB, this device's blocks {:.1} MiB",
            mib(memfd),
            mib(report.reserved)
        );
        assert!(
            memfd >= report.reserved,
            "lavapipe has {memfd} bytes, the allocator {} in its blocks",
            report.reserved
        );
    }
    let (allocated, reserved) = (mib(report.allocated), mib(report.ours_total()));
    let asked = asked_bytes(&report).map(mib);
    if let Some(asked) = asked {
        eprintln!(
            "on {}: limen asked for {asked:.1} MiB, the driver placed it in {allocated:.1} MiB \
             ({:.1} MiB more), the allocator holds {reserved:.1} MiB in its blocks",
            report.device,
            allocated - asked
        );
    }
    if scene.c.state.renderer.gpu.info.device_type == wgpu::DeviceType::Cpu {
        assert!(
            allocated <= STANDARD_ALLOCATED_MIB * 1.05,
            "the standard scene allocates {allocated:.1} MiB, more than {STANDARD_ALLOCATED_MIB} MiB + 5 %"
        );
        assert!(
            reserved <= STANDARD_RESERVED_MIB * 1.05,
            "the standard scene holds {reserved:.1} MiB, more than {STANDARD_RESERVED_MIB} MiB + 5 %"
        );
        return;
    }
    // On a card the driver places each image in more than it is, padded to
    // its tiling: an RTX 4060 places a 2048x1080 image in 18.0 MiB, the
    // bytes of 2048x1152, for its 16.9; each 1024x544 ladder in 7.2 for its
    // 5.7; in all 162.5 MiB for the 147.3 limen asks for, the same items at
    // the same sizes as on lavapipe. What limen asks for is held to the
    // bound; what the driver made of it is said.
    let asked = asked.expect("every format of the scene's items known to asked_bytes");
    assert!(
        asked <= STANDARD_ALLOCATED_MIB * 1.05,
        "the standard scene asks for {asked:.1} MiB, more than {STANDARD_ALLOCATED_MIB} MiB + 5 %"
    );
    crate::support::skip::skip(
        "the_standard_scene_stays_within_its_gpu_memory",
        crate::support::skip::Need::Part,
        &format!(
            "the bound of {STANDARD_RESERVED_MIB} MiB held in blocks is lavapipe's: on {} the \
             blocks hold images the driver padded ({reserved:.1} MiB held, not checked)",
            report.device
        ),
    );
}

/// What limen asked the device for: each item's bytes as its label says
/// them (format, size and levels; a buffer, its length; wgpu's own, as
/// placed), not as the driver placed it. `None` if an image's format is
/// not known here.
fn asked_bytes(report: &Report) -> Option<u64> {
    report
        .items
        .iter()
        .map(|i| {
            if i.kind.is_none() {
                return Some(i.bytes);
            }
            if i.format == "buffer" {
                return i.size.parse().ok();
            }
            let texel: u64 = match i.format.as_str() {
                "R8Unorm" => 1,
                "Bgra8Unorm" | "Bgra8UnormSrgb" | "Rgba8Unorm" | "Rgba8UnormSrgb"
                | "Rgb10a2Unorm" => 4,
                "Rgba16Float" => 8,
                "Rgba32Float" => 16,
                _ => return None,
            };
            let (w, h) = i.size.split_once('x')?;
            let (w, h): (u64, u64) = (w.parse().ok()?, h.parse().ok()?);
            Some(
                (0..i.mips)
                    .map(|level| (w >> level).max(1) * (h >> level).max(1) * texel)
                    .sum(),
            )
        })
        .sum()
}

/// What the standard scene allocated and held when the bound was set
/// (2026-12-06, lavapipe: 147.2 MiB allocated, 187.5 held in blocks of
/// 16 and 32 MiB; with wgpu's default blocks 192, with blocks of 4 MiB
/// 159; before the reductions the same scene's ladders alone took 83 MiB
/// more).
const STANDARD_ALLOCATED_MIB: f64 = 148.0;
const STANDARD_RESERVED_MIB: f64 = 190.0;

/// The bytes of this process's `memfd:allocation` mappings: lavapipe's
/// device memory (none on another driver).
fn lavapipe_memory() -> Option<u64> {
    let smaps = std::fs::read_to_string("/proc/self/smaps").ok()?;
    let mut total = 0;
    let mut current = false;
    let mut any = false;
    for line in smaps.lines() {
        let mut words = line.split_whitespace();
        let first = words.next().unwrap_or("");
        if first.contains('-') && !first.ends_with(':') {
            current = line.contains("memfd:allocation");
            any |= current;
        } else if current && first == "Size:" {
            total += words.next()?.parse::<u64>().ok()? * 1024;
        }
    }
    any.then_some(total)
}
