//! What glass costs per frame at 1920x1080. Ignored by default; run on the
//! GPU in release mode:
//!
//! ```text
//! LIMEN_TEST_GPU=hardware cargo test --release --test materials -- --ignored --nocapture bench
//! ```
//!
//! Each frame is forced to render in full (damage reset), submitted and
//! waited for, so the figure is wall time per frame: CPU encoding plus GPU
//! work plus the wait. The difference from the scene without glass is what
//! the glass costs.

use std::time::Instant;

use crate::{SceneWindow, glass_scene, harness::Compositor, rect};

const SIZE: (u32, u32) = (1920, 1080);
/// `LIMEN_BENCH_FRAMES` overrides it (fewer on a software renderer).
fn frames() -> u32 {
    std::env::var("LIMEN_BENCH_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(300)
}

/// Milliseconds per frame: wall time (encode, submit, wait for the GPU) and
/// the CPU's share (building and encoding the frame).
fn time_frames(compositor: &mut Compositor) -> (f64, f64) {
    let mut run = |n: u32| {
        let mut cpu = 0.0;
        for _ in 0..n {
            compositor.state.backend.reset_damage();
            let output = compositor.state.backend.output();
            let start = Instant::now();
            compositor.state.output_due(&output);
            cpu += start.elapsed().as_secs_f64();
            compositor
                .state
                .renderer
                .gpu
                .wait_idle(limen::render::device::GPU_WAIT)
                .expect("waiting for the GPU");
        }
        cpu
    };
    run(20);
    let start = Instant::now();
    let cpu = run(frames());
    let per_frame = |t: f64| t * 1000.0 / f64::from(frames());
    (per_frame(start.elapsed().as_secs_f64()), per_frame(cpu))
}

#[test]
#[ignore = "a benchmark; run it on purpose"]
fn bench_glass_frame() {
    let backdrop_only = || vec![SceneWindow::backdrop("showcase", SIZE)];
    let mut baseline = glass_scene("bench-baseline", SIZE, |_| {}, &backdrop_only());
    let base = time_frames(&mut baseline);
    drop(baseline);

    let bar = || {
        vec![
            SceneWindow::backdrop("showcase", SIZE),
            SceneWindow::glass(
                "bar",
                rect(0, 0, 1920, 46),
                &["rect=0,0,1920,46;radius=0,0,18,18;blur=22;tint=ffffff,0.1;rim=0.45,1.5"],
            ),
        ]
    };
    let mut one_bar = glass_scene("bench-bar", SIZE, |_| {}, &bar());
    let bar_ms = time_frames(&mut one_bar);
    drop(one_bar);

    let panels = || {
        let materials: Vec<&str> = super::showcase::PANELS.iter().map(|(_, m)| *m).collect();
        vec![
            SceneWindow::backdrop("showcase", SIZE),
            SceneWindow::glass("panels", rect(0, 0, 1920, 1080), &materials),
            SceneWindow::glass("popup", rect(520, 330, 380, 210), &[super::showcase::POPUP]),
        ]
    };
    let mut showcase = glass_scene("bench-showcase", SIZE, |_| {}, &panels());
    let stats = showcase.state.renderer.material_stats();
    let showcase_ms = time_frames(&mut showcase);
    let after = showcase.state.renderer.material_stats();
    let captures = (after.captures - stats.captures) as f64 / f64::from(frames() + 20);
    let passes = (after.blur_passes - stats.blur_passes) as f64 / f64::from(frames() + 20);
    drop(showcase);

    // A drop: an island, a neck and a sheet, as one group and as three
    // regions on their own, and a group of eight pieces over the same box.
    let drop = |grouped: bool, pieces: usize| -> Vec<String> {
        let glass = "blur=12;refraction=6,14;rim=0.6,2;tint=ffffff,0.1";
        let group = |fillet: f64| {
            if grouped {
                format!(";group=1,{fillet}")
            } else {
                String::new()
            }
        };
        let mut materials = vec![
            format!("rect=760,8,400,36;radius=12;{glass}{}", group(0.0)),
            format!("rect=800,44,320,14;{glass}{}", group(10.0)),
            format!("rect=700,58,520,420;radius=20;{glass}{}", group(10.0)),
        ];
        // More pieces: strips across the sheet, each melting in.
        for i in 3..pieces {
            let y = 80 + 50 * (i - 3);
            materials.push(format!(
                "rect=720,{y},480,30;radius=8;{glass}{}",
                group(10.0)
            ));
        }
        materials
    };
    let mut drops = Vec::new();
    for (label, grouped, pieces) in [
        ("drop, three regions:", false, 3),
        ("drop, one group of 3:", true, 3),
        ("drop, one group of 8:", true, 8),
    ] {
        let materials = drop(grouped, pieces);
        let refs: Vec<&str> = materials.iter().map(String::as_str).collect();
        let mut scene = glass_scene(
            "bench-drop",
            SIZE,
            |_| {},
            &[
                SceneWindow::backdrop("showcase", SIZE),
                SceneWindow::glass("drop", rect(0, 0, 1920, 1080), &refs),
            ],
        );
        drops.push((label, time_frames(&mut scene)));
    }

    let mut contrast = glass_scene(
        "bench-high-contrast",
        SIZE,
        |o| o.high_contrast = true,
        &panels(),
    );
    let contrast_ms = time_frames(&mut contrast);
    let adapter = contrast.state.renderer.gpu.info.name.clone();

    eprintln!(
        "adapter: {adapter}, {}x{}, {} frames each",
        SIZE.0,
        SIZE.1,
        frames()
    );
    let line = |name: &str, (wall, cpu): (f64, f64)| {
        eprintln!(
            "{name:34} {wall:.3} ms/frame (+{:.3} over no glass), CPU encoding {cpu:.3} ms",
            wall - base.0
        );
    };
    line("no glass:", base);
    line("one bar (σ 22):", bar_ms);
    line("showcase (9 regions, 2 surfaces):", showcase_ms);
    eprintln!("    showcase: {captures:.0} captures, {passes:.0} blur passes per frame");
    line("showcase in high contrast:", contrast_ms);
    for (label, ms) in drops {
        line(label, ms);
    }
}
