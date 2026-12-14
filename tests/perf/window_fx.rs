//! What effects over windows cost (`docs/window-effects.md`, "Cost"): six
//! translucent windows over a striped full-screen window, without effects
//! and with blur, rounded corners and a shadow each.
//!
//! - At rest: no frame and no more wake-ups of the loop than without
//!   effects (tested).
//! - GPU memory: corners, shadows, dim and colour take none (the blank
//!   texel apart, 4 bytes); blur makes the output's glass ladder; a window
//!   shader the output's two animation layers (tested, with the table
//!   printed).
//! - Frame time (ignored by default, run on purpose): full repaints of the
//!   same scene with and without effects: limen's CPU time and the GPU time.
//!
//! ```text
//! cargo test --release --test perf -- --ignored --nocapture window_effects_frame_time
//! ```

use std::{cell::Cell, rc::Rc, time::Duration};

use limen::render::accounting::{Kind, Report};

use crate::harness::Compositor;

const SIZE: (u32, u32) = (1280, 720);
const FRAME: Duration = Duration::from_micros(16_667);
const WINDOWS: [&str; 6] = ["w0", "w1", "w2", "w3", "w4", "w5"];

/// What the window manager gives the six windows.
#[derive(Clone, Copy, PartialEq)]
enum Fx {
    None,
    /// Blur, rounded corners and a shadow.
    Glass,
    /// The same and an animated window shader.
    Shader,
}

/// The scene: a striped back window and six translucent windows on a
/// 1280x720 output, on the manual clock; `fx` given by the window manager
/// once the windows are there.
fn scene(name: &str, fx: Fx) -> Compositor {
    let mut c = Compositor::start_with(name, |o| {
        o.size = SIZE;
        o.manual_clock = true;
        // Frames, not the watchdog, are what is measured here.
        o.material_budget = Duration::from_secs(2);
    });
    let wm = c.connect_wm();
    let given = Rc::new(Cell::new(false));
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("back", qh, (0, 0, 1280, 720));
        for (i, w) in WINDOWS.iter().enumerate() {
            let (x, y) = ((i % 3) as i32 * 420 + 20, (i / 3) as i32 * 350 + 20);
            wm.place(w, qh, (x, y, 380, 300));
        }
        if given.get() || fx == Fx::None || WINDOWS.iter().any(|w| wm.window_index(w).is_none()) {
            return;
        }
        given.set(true);
        let shader = (fx == Fx::Shader).then(|| {
            wm.window_shader(
                qh,
                "fn window_effect(coords: vec2<f32>, w: WindowEffect) -> vec4<f32> {
    let c = window_picture(coords);
    return vec4<f32>(c.rgb * (0.9 + 0.1 * sin(w.time)), c.a);
}
",
                true,
            )
        });
        for w in WINDOWS {
            let index = wm.window_index(w).unwrap();
            let effects = wm.effects(index, qh);
            effects.set_corner_radius(12.0, 12.0, 12.0, 12.0);
            effects.set_shadow(0x7000_0000, 24.0, 0.0, 6.0, 0.0);
            effects.set_blur(12.0, 0x20ff_ffff, 1.1);
            if let Some(s) = &shader {
                effects.set_shader(Some(s));
            }
        }
        // The windows keep it; the object may go.
        std::mem::forget(shader);
    }));
    let mut args = vec!["--window", "back=303030", "--pattern", "stripes"];
    let colours = [
        "w0=c0d04040",
        "w1=c040d040",
        "w2=c04040d0",
        "w3=c0d0d040",
        "w4=c040d0d0",
        "w5=c0d040d0",
    ];
    for colour in &colours {
        args.extend(["--window", colour]);
    }
    c.spawn_client(&args);
    let mut shown = vec!["back"];
    shown.extend(WINDOWS);
    c.wait_for_windows_shown(&shown);
    if fx != Fx::None {
        c.run_until("the effects", |c| {
            c.state
                .scene
                .toplevels()
                .filter(|n| !n.fx.is_none())
                .count()
                == WINDOWS.len()
                && c.state.frame_done()
        });
    }
    c.settle();
    c
}

/// The bytes of the output's images (working image, glass ladder,
/// animation layers) and of everything allocated.
fn memory(c: &Compositor) -> (u64, u64) {
    c.state.renderer.gpu.poll();
    let report = Report::of(&c.state.renderer.gpu);
    let output = report
        .items
        .iter()
        .filter(|i| matches!(i.kind, Some(Kind::Output | Kind::Effects)))
        .filter(|i| i.what != "headless output")
        .map(|i| i.bytes)
        .sum();
    (output, report.allocated)
}

/// Wake-ups of the loop's thread in ten seconds at rest, and the frames
/// drawn meanwhile (`idle.rs`).
fn at_rest(c: &mut Compositor) -> (f64, u64) {
    let (rate, drawn) = crate::idle::idle_turns(c, 10.0, Duration::from_secs(10));
    (rate * 10.0, drawn)
}

/// Six windows at rest without effects, then with them: the wake-ups and
/// frames of each in ten seconds.
fn rest_without_and_with(attempt: usize) -> ((f64, u64), (f64, u64)) {
    let mut plain = scene(&format!("perf-winfx-rest-none-{attempt}"), Fx::None);
    let without = at_rest(&mut plain);
    drop(plain);
    let mut glass = scene(&format!("perf-winfx-rest-glass-{attempt}"), Fx::Glass);
    (without, at_rest(&mut glass))
}

/// No frame at rest with effects, and no more wake-ups than without them.
/// The wake-ups are the loop thread's context switches, and on a loaded
/// machine the thread is also switched out while it runs: a count over the
/// bound is measured again, scenes and all, and fails only the second time.
/// What an effect would really add (a timer or a frame clock left running)
/// is there in both: once a second is ten more in ten seconds.
#[test]
fn six_windows_with_effects_rest_like_six_without() {
    let mut over = Vec::new();
    for attempt in 0..2 {
        let ((plain_wakes, plain_frames), (wakes, frames)) = rest_without_and_with(attempt);
        eprintln!(
            "at rest for 10 s: without effects {plain_wakes:.0} wake-ups, {plain_frames} frames; \
             with blur, corners and shadows {wakes:.0} wake-ups, {frames} frames"
        );
        assert_eq!(frames, 0, "frames drawn at rest with effects");
        assert_eq!(plain_frames, 0);
        if wakes <= crate::idle::AT_REST_IN_TEN_SECONDS.max(plain_wakes + 2.0) {
            return;
        }
        over.push(format!("{wakes:.0} against {plain_wakes:.0}"));
    }
    panic!(
        "effects add wake-ups at rest, measured twice: {}",
        over.join(", then ")
    );
}

#[test]
fn effects_take_the_gpu_memory_they_say() {
    let _memory = crate::harness::measuring_memory();
    let mib = |b: u64| b as f64 / f64::from(1u32 << 20);
    let mut rows = Vec::new();
    let mut measured = Vec::new();
    for (fx, name) in [
        (Fx::None, "none"),
        (Fx::Glass, "blur, corners, shadow"),
        (Fx::Shader, "and a window shader"),
    ] {
        let mut c = scene(&format!("perf-winfx-vram-{}", measured.len()), fx);
        for _ in 0..3 {
            c.step(FRAME);
        }
        let (output, allocated) = memory(&c);
        rows.push(format!(
            "| {name} | {:.1} | {:.1} |",
            mib(output),
            mib(allocated)
        ));
        measured.push(output);
    }
    eprintln!("| six windows, 1280x720 | output images MiB | allocated MiB |\n|---|---|---|");
    for r in &rows {
        eprintln!("{r}");
    }
    // The working image is 1280x720 of Rgba16Float: 7 MiB.
    let working = u64::from(SIZE.0) * u64::from(SIZE.1) * 8;
    // Blur adds the output's glass ladder without its finest levels (a
    // blur of 12 px reads none of those): measured 2.25 working images
    // (15.8 MiB here; 37 MiB at 1080p, docs/memory.md).
    assert!(measured[1] > measured[0], "blur made no ladder");
    assert!(
        measured[1] - measured[0] <= working * 5 / 2,
        "blur took {} bytes",
        measured[1] - measured[0]
    );
    // A window shader adds the two animation layers.
    assert!(
        measured[2] - measured[1] <= 2 * working + (1 << 20),
        "a window shader took {} bytes",
        measured[2] - measured[1]
    );
}

#[test]
#[ignore = "a measurement; run it on purpose"]
fn window_effects_frame_time() {
    let frames: u32 = std::env::var("LIMEN_BENCH_FRAMES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(60);
    let mut rows = Vec::new();
    for (fx, name) in [
        (Fx::None, "six windows, no effect"),
        (Fx::Glass, "six windows, blur + corners + shadow"),
    ] {
        let mut c = scene(&format!("perf-winfx-time-{}", rows.len()), fx);
        let timer = c.state.renderer.enable_gpu_timer();
        let mut cpu = Vec::new();
        let mut gpu = Vec::new();
        for i in 0..frames + 10 {
            // Painted in full: the damage tracker forgets the last frame.
            c.state.backend.reset_damage();
            c.state.backend.forget_frames();
            let rendered = c.state.stats.rendered;
            let cpu_before = c.state.stats.cpu_time;
            c.state.mark_changed();
            c.step(FRAME);
            assert_eq!(c.state.stats.rendered, rendered + 1, "one frame a step");
            let g: Duration = c
                .state
                .renderer
                .read_gpu_times()
                .unwrap_or_default()
                .into_iter()
                .sum();
            if i >= 10 {
                cpu.push((c.state.stats.cpu_time - cpu_before).as_secs_f64() * 1000.0);
                gpu.push(g.as_secs_f64() * 1000.0);
            }
        }
        let median = |mut v: Vec<f64>| {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            v[v.len() / 2]
        };
        rows.push(format!(
            "| {name} | {:.2} | {} |",
            median(cpu),
            if timer {
                format!("{:.1}", median(gpu))
            } else {
                "–".into()
            }
        ));
    }
    eprintln!(
        "\n{frames} full repaints each, 1280x720, medians\n| scene | CPU ms (limen's frame work) | GPU ms (lavapipe: the rasterizer) |\n|---|---|---|"
    );
    for r in &rows {
        eprintln!("{r}");
    }
}
