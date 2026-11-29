//! The benchmark: every scene of `scenes.rs`, frame by frame, with the GPU
//! time of each frame from timestamp queries, the CPU time of the
//! compositor's frame work and the renderer's counters. Ignored by
//! default; run it on purpose, on the GPU, in release mode:
//!
//! ```text
//! LIMEN_TEST_GPU=hardware cargo test --release --test perf -- --ignored --nocapture bench
//! ```
//!
//! - `LIMEN_BENCH_FRAMES`: frames measured per scene (300), after 30 to
//!   warm up;
//! - `LIMEN_BENCH_ONLY`: a comma-separated list of scene names;
//! - `LIMEN_BENCH_FULL=1`: every frame painted in full (the damage
//!   tracker reset before each), for comparison;
//! - `LIMEN_BENCH_LABEL`: the name of the results file,
//!   `target/perf/bench-LABEL.json` (default `run`).
//!
//! Medians over the measured frames; counters are means per frame.

use std::time::Duration;

use limen::render::profile::FrameStats;

use crate::scenes::{self, Change, Scene};

/// One measured step of a scene: everything the compositor did for it.
#[derive(Debug, Clone, Copy, Default)]
struct Sample {
    gpu_ms: f64,
    cpu_ms: f64,
    /// CPU time the test thread (the compositor's loop, the window
    /// manager, the change) spent on the step: unlike the wall time of
    /// `cpu_ms`, not inflated when the host is busy.
    thread_ms: f64,
    stats: FrameStats,
    rendered: u64,
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// This thread's CPU time.
fn thread_cpu() -> Duration {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: a valid timespec to write into.
    unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut t) };
    Duration::new(t.tv_sec as u64, t.tv_nsec as u32)
}

/// Runs `frames` steps of the scene's change and measures each.
fn measure(scene: &mut Scene, frames: u32, full: bool) -> Vec<Sample> {
    let mut samples = Vec::new();
    for i in 0..frames + 30 {
        if full {
            scene.c.state.backend.reset_damage();
        }
        let stats = scene.c.state.renderer.stats();
        let cpu = scene.c.state.stats.cpu_time;
        let rendered = scene.c.state.stats.rendered;
        let thread = thread_cpu();
        if matches!(scene.change, Change::None) {
            // Idle: the outputs are due a frame (as after a frame callback
            // request that changed nothing) and find nothing to do.
            for output in scene.c.state.backend.outputs() {
                scene.c.state.output_due(&output);
            }
        } else {
            scene.frame();
        }
        let thread = thread_cpu() - thread;
        let gpu: Duration = scene
            .c
            .state
            .renderer
            .read_gpu_times()
            .expect("reading the GPU timer")
            .into_iter()
            .sum();
        if i < 30 {
            continue;
        }
        samples.push(Sample {
            gpu_ms: ms(gpu),
            cpu_ms: ms(scene.c.state.stats.cpu_time - cpu),
            thread_ms: ms(thread),
            stats: scene.c.state.renderer.stats().since(&stats),
            rendered: scene.c.state.stats.rendered - rendered,
        });
    }
    samples
}

fn median(mut v: Vec<f64>) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        0.5 * (v[n / 2 - 1] + v[n / 2])
    }
}

/// What a scene's run comes to.
#[derive(Debug, Clone)]
struct Summary {
    scene: String,
    frames: usize,
    rendered: f64,
    gpu_ms: f64,
    gpu_p90: f64,
    cpu_ms: f64,
    thread_ms: f64,
    passes: f64,
    draws: f64,
    mpixels: f64,
    upload_mb: f64,
    /// Frames rendered in one second of the idle loop (idle scene only).
    idle_wakeups: Option<u64>,
}

fn summarize(scene: &str, samples: &[Sample]) -> Summary {
    let n = samples.len().max(1) as f64;
    let mean = |f: &dyn Fn(&Sample) -> f64| samples.iter().map(f).sum::<f64>() / n;
    let mut gpu: Vec<f64> = samples.iter().map(|s| s.gpu_ms).collect();
    gpu.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p90 = gpu
        .get((gpu.len() * 9 / 10).min(gpu.len().saturating_sub(1)))
        .copied()
        .unwrap_or(0.0);
    Summary {
        scene: scene.to_string(),
        frames: samples.len(),
        rendered: mean(&|s| s.rendered as f64),
        gpu_ms: median(gpu),
        gpu_p90: p90,
        cpu_ms: median(samples.iter().map(|s| s.cpu_ms).collect()),
        thread_ms: median(samples.iter().map(|s| s.thread_ms).collect()),
        passes: mean(&|s| s.stats.passes as f64),
        draws: mean(&|s| s.stats.draws as f64),
        mpixels: mean(&|s| s.stats.pixels as f64) / 1e6,
        upload_mb: mean(&|s| s.stats.upload_bytes as f64) / 1e6,
        idle_wakeups: None,
    }
}

type Build = fn(&str) -> Scene;

fn all_scenes() -> Vec<(&'static str, Build)> {
    vec![
        ("idle-1440", |n| {
            scenes::desktop(n, "2560x1440", true, false)
        }),
        ("blink-1080-bar", |n| {
            scenes::desktop(n, "1920x1080", true, true)
        }),
        ("blink-1440", |n| {
            scenes::desktop(n, "2560x1440", false, true)
        }),
        ("blink-1440-bar", |n| {
            scenes::desktop(n, "2560x1440", true, true)
        }),
        ("blink-2160", |n| {
            scenes::desktop(n, "3840x2160", false, true)
        }),
        ("blink-2160-bar", |n| {
            scenes::desktop(n, "3840x2160", true, true)
        }),
        ("clock-1440-bar", |n| scenes::clock(n, "2560x1440")),
        ("spring-1440-bar", |n| scenes::spring(n, "2560x1440")),
        ("video-1440", |n| scenes::video(n, "2560x1440")),
        ("glass-frames-20", |n| scenes::glass_frames(n, "2560x1440")),
        ("overview-12", |n| scenes::overview(n, "2560x1440")),
        ("two-outputs", |n| {
            scenes::two_outputs(n, (2560, 1440), (1920, 1080))
        }),
    ]
}

#[test]
#[ignore = "a benchmark; run it on purpose"]
fn bench() {
    let frames = env_u32("LIMEN_BENCH_FRAMES", 300);
    let full = std::env::var_os("LIMEN_BENCH_FULL").is_some();
    let label = std::env::var("LIMEN_BENCH_LABEL").unwrap_or_else(|_| "run".into());
    let only: Option<Vec<String>> = std::env::var("LIMEN_BENCH_ONLY")
        .ok()
        .map(|v| v.split(',').map(str::to_string).collect());
    let mut summaries = Vec::new();
    let mut adapter = String::new();
    for (name, build) in all_scenes() {
        if only.as_ref().is_some_and(|o| !o.iter().any(|n| n == name)) {
            continue;
        }
        let mut scene = build(name);
        adapter = scene.c.state.renderer.gpu.info.name.clone();
        assert!(
            scene.c.state.renderer.enable_gpu_timer(),
            "the device has no timestamp queries"
        );
        let samples = measure(&mut scene, frames, full);
        let mut summary = summarize(name, &samples);
        if matches!(scene.change, Change::None) {
            // Left alone, an idle desktop renders nothing.
            let before = scene.c.state.stats.rendered;
            scene.c.run_for(Duration::from_secs(1));
            summary.idle_wakeups = Some(scene.c.state.stats.rendered - before);
        }
        eprintln!("{summary:?}");
        summaries.push(summary);
    }

    eprintln!(
        "\nadapter: {adapter}; {frames} frames per scene{}; medians, counters per frame\n",
        if full { ", painted in full" } else { "" }
    );
    eprintln!(
        "| scene | frames/step | GPU ms | GPU p90 | CPU ms | passes | draws | Mpx shaded | upload MB |"
    );
    eprintln!("|---|---|---|---|---|---|---|---|---|");
    for s in &summaries {
        eprintln!(
            "| {} | {:.2} | {:.3} | {:.3} | {:.3} | {:.1} | {:.1} | {:.2} | {:.2} |",
            s.scene,
            s.rendered,
            s.gpu_ms,
            s.gpu_p90,
            s.cpu_ms,
            s.passes,
            s.draws,
            s.mpixels,
            s.upload_mb
        );
        if let Some(w) = s.idle_wakeups {
            eprintln!("|   (idle: {w} frames rendered in 1 s left alone) |||||||||");
        }
    }

    let json: Vec<serde_json::Value> = summaries
        .iter()
        .map(|s| {
            serde_json::json!({
                "scene": s.scene,
                "frames": s.frames,
                "rendered_per_step": s.rendered,
                "gpu_ms": s.gpu_ms,
                "gpu_p90_ms": s.gpu_p90,
                "cpu_ms": s.cpu_ms,
                "thread_ms": s.thread_ms,
                "passes": s.passes,
                "draws": s.draws,
                "mpixels": s.mpixels,
                "upload_mb": s.upload_mb,
                "idle_wakeups": s.idle_wakeups,
            })
        })
        .collect();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/perf");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("bench-{label}.json"));
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&serde_json::json!({
            "adapter": adapter,
            "full_repaint": full,
            "frames": frames,
            "scenes": json,
        }))
        .unwrap(),
    )
    .unwrap();
    eprintln!("\nresults: {}", path.display());
}
