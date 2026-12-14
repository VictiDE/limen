//! Material shaders (`limen_materials_v1` version 5): a client's WGSL drawn
//! in a region, over the stripes backdrop of `pictures.rs` (black and white
//! stripes 8 px wide over the top half of a 1000x700 output; red, green,
//! blue and yellow blocks 250 px wide over the bottom half). The stub
//! client makes the shaders (`--material "…;shader=PATH"`).

use std::time::Duration;

use limen::render::capture::RgbaImage;

use crate::{SceneWindow, glass_scene, harness::Compositor, linear, rect};

const SIZE: (u32, u32) = (1000, 700);

/// Writes a shader to a file of this test and returns its path.
fn shader_file(test: &str, name: &str, source: &str) -> String {
    let dir = std::env::temp_dir().join(format!(
        "limen-material-shaders-{}-{test}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, source).unwrap();
    path.display().to_string()
}

/// The stripes, and over them one transparent window covering the output
/// with `materials` (region coordinates are output coordinates); waits
/// until each shader named in them was answered.
fn scene(
    name: &str,
    configure: impl FnOnce(&mut limen::Options),
    materials: &[&str],
) -> Compositor {
    let mut c = glass_scene(
        name,
        SIZE,
        |o| {
            // lavapipe on a busy host is slow: only the watchdog's own test
            // holds shaders to a budget.
            o.material_budget = Duration::from_secs(2);
            configure(o);
        },
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass("glass", rect(0, 0, SIZE.0 as i32, SIZE.1 as i32), materials),
        ],
    );
    let shaders = materials.iter().filter(|m| m.contains("shader=")).count();
    c.run_until("the shaders' answers", |c| {
        c.client(0)
            .lines()
            .iter()
            .filter(|l| l.starts_with("shader "))
            .count()
            >= shaders
    });
    c.settle();
    c
}

/// What the shader `file` heard last.
fn answer(c: &mut Compositor, file: &str) -> String {
    c.client(0)
        .lines()
        .into_iter()
        .rfind(|l| l.starts_with(&format!("shader {file} ")))
        .unwrap_or_default()
}

/// Linear colours `a` and `b` within `tolerance` on every channel.
fn close(a: [f32; 3], b: [f32; 3], tolerance: f32) -> bool {
    a.iter().zip(b).all(|(x, y)| (x - y).abs() <= tolerance)
}

fn px(image: &RgbaImage, x: u32, y: u32) -> [f32; 3] {
    linear(image, x, y)
}

const INVERT: &str = "fn material(m: MaterialIn) -> vec4<f32> {
    let b = backdrop(m.position);
    return vec4<f32>(vec3<f32>(1.0) - b.rgb, 1.0);
}
";

/// A shader that inverts what is behind it: cyan over the red block, the
/// stripes swapped; nothing changes outside its region.
#[test]
fn an_inverting_shader_draws_the_backdrop_inverted() {
    let invert = shader_file("invert", "invert.wgsl", INVERT);
    let mut c = scene(
        "shader-invert",
        |_| {},
        &[&format!("rect=40,300,180,200;radius=12;shader={invert}")],
    );
    assert!(
        answer(&mut c, "invert.wgsl").ends_with("ready"),
        "{}",
        answer(&mut c, "invert.wgsl")
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    // Over the red block (y >= 350): cyan.
    let inside = px(&frame, 130, 450);
    assert!(close(inside, [0.0, 1.0, 1.0], 0.02), "{inside:?}");
    // Over the stripes: a white stripe black, a black one white.
    let (white, black) = (px(&frame, 44, 320), px(&frame, 52, 320));
    assert!(
        close(white, [0.0; 3], 0.02) && close(black, [1.0; 3], 0.02),
        "{white:?} {black:?}"
    );
    // Outside: red as it is.
    assert!(close(px(&frame, 240, 450), [1.0, 0.0, 0.0], 0.02));
    // Its rounded corner: the backdrop there.
    assert!(close(px(&frame, 41, 499), [1.0, 0.0, 0.0], 0.05));
    let drawn = c.state.renderer.material_stats().glass_regions;
    assert!(drawn > 0);
}

/// Each 16 px cell of a pixelating shader is one colour, that of what is
/// behind the cell's middle.
#[test]
fn a_pixelating_shader_makes_cells_of_one_colour() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    let cell = 12.0;
    return backdrop((floor(m.position / cell) + 0.5) * cell);
}
";
    let path = shader_file("pixelate", "pixelate.wgsl", source);
    // Cells of 12 px from x 100: each cell's middle falls a quarter or
    // three quarters into an 8 px stripe, never on an edge.
    let c = scene(
        "shader-pixelate",
        |_| {},
        &[&format!("rect=100,40,192,120;shader={path}")],
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    for cell in 0..16 {
        let x0 = 100 + cell * 12;
        let first = px(&frame, x0, 58);
        for x in x0..x0 + 12 {
            assert!(
                close(px(&frame, x, 58), first, 0.01),
                "cell {cell} at x {x}"
            );
        }
        for y in 52..64 {
            assert!(
                close(px(&frame, x0 + 6, y), first, 0.01),
                "cell {cell} at y {y}"
            );
        }
    }
    // The stripes still show as cells: not all the same.
    let all: Vec<f32> = (0..16)
        .map(|k| px(&frame, 100 + k * 12 + 6, 58)[0])
        .collect();
    assert!(
        all.iter().any(|v| *v > 0.9) && all.iter().any(|v| *v < 0.1),
        "{all:?}"
    );
}

/// A ring drawn from the signed distance to the outline: white 10 px
/// inside the edge, the backdrop elsewhere (alpha 0).
#[test]
fn a_ring_follows_the_outline_s_distance() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    let ring = 1.0 - smoothstep(2.0, 3.0, abs(m.distance + 10.0));
    return vec4<f32>(ring);
}
";
    let path = shader_file("ring", "ring.wgsl", source);
    let c = scene(
        "shader-ring",
        |_| {},
        &[&format!("rect=300,400,200,200;radius=40;shader={path}")],
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    // On the ring, 10 px in from the top edge, and from the left one.
    assert!(close(px(&frame, 400, 410), [1.0; 3], 0.02));
    assert!(close(px(&frame, 310, 500), [1.0; 3], 0.02));
    // In the corner the ring turns with the radius: 10 px in from the
    // arc, on the diagonal (centre 340, 440, radius 40).
    let d = 30.0 / std::f32::consts::SQRT_2;
    let (x, y) = ((340.0 - d) as u32, (440.0 - d) as u32);
    assert!(
        close(px(&frame, x, y), [1.0; 3], 0.1),
        "{:?}",
        px(&frame, x, y)
    );
    // Inside the ring: the backdrop (green block, x 250..500).
    assert!(close(px(&frame, 400, 500), [0.0, 1.0, 0.0], 0.02));
}

/// Parameters reach the shader: a colour as linear light, premultiplied,
/// and numbers as they were sent.
#[test]
fn parameters_reach_the_shader() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    if m.uv.x < 0.5 {
        return m.params[2];
    }
    return vec4<f32>(m.params[5].xyz, 1.0);
}
";
    let path = shader_file("params", "params.wgsl", source);
    let c = scene(
        "shader-params",
        |_| {},
        &[&format!(
            "rect=500,40,200,100;shader={path};colour=2,ff3366cc;param=5,0.25,0.5,0.75,1"
        )],
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    let decode = |c: u8| limen::render::color::srgb_to_linear(f32::from(c) / 255.0);
    // Opaque colour 33 66 cc.
    let want = [decode(0x33), decode(0x66), decode(0xcc)];
    assert!(
        close(px(&frame, 520, 90), want, 0.01),
        "{:?}",
        px(&frame, 520, 90)
    );
    assert!(
        close(px(&frame, 680, 90), [0.25, 0.5, 0.75], 0.01),
        "{:?}",
        px(&frame, 680, 90)
    );
}

/// A shader that does not compile, or breaks a limit, is answered
/// `failed` with where and why; its region draws the built-in glass (here
/// a blue tint); the error is said once in the status file.
#[test]
fn a_broken_shader_falls_back_to_the_built_in_glass() {
    let broken = shader_file(
        "broken",
        "broken.wgsl",
        "fn material(m: MaterialIn) -> vec4<f32> {\n    return backdrop(m.position) * ;\n}\n",
    );
    let endless = shader_file(
        "broken",
        "endless.wgsl",
        "fn material(m: MaterialIn) -> vec4<f32> {\n    var x = 0.0;\n    loop { x += 1.0; if x > m.size.x { break; } }\n    return vec4<f32>(x);\n}\n",
    );
    let mut c = scene(
        "shader-broken",
        |_| {},
        &[
            &format!("rect=20,400,200,200;tint=0000ff,1;shader={broken}"),
            &format!("rect=520,400,200,200;tint=0000ff,1;shader={endless}"),
        ],
    );
    let a = answer(&mut c, "broken.wgsl");
    assert!(
        a.starts_with("shader broken.wgsl failed broken.wgsl:2:"),
        "{a}"
    );
    let b = answer(&mut c, "endless.wgsl");
    assert!(
        b.contains("failed endless.wgsl:3:") && b.contains("loop limen cannot count"),
        "{b}"
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    for x in [120, 620] {
        assert!(
            close(px(&frame, x, 500), [0.0, 0.0, 1.0], 0.02),
            "{:?}",
            px(&frame, x, 500)
        );
    }
    assert_eq!(c.state.materials.shader_errors, 2);
    let path = c.state.effect_shaders.status_path.clone().unwrap();
    let status = std::fs::read_to_string(path).unwrap();
    assert!(status.contains("material error "), "{status}");
}

/// The watchdog's budget in its tests: 15 ms on lavapipe, which the heavy
/// shaders pass many times over; on a card [`HARDWARE_BUDGET_US`].
pub fn watchdog_budget() -> Duration {
    if crate::harness::software_gpu() {
        Duration::from_millis(15)
    } else {
        Duration::from_micros(HARDWARE_BUDGET_US)
    }
}

/// On a card 15 ms is never reached: an RTX 4060 draws the heavy shader
/// over 700x350 in 0.82 ms, the window shader over the output in 2.7 to
/// 6.5 ms, and the light one over 200x200 in 5 to 6 µs. 0.1 ms switches
/// the heavy ones off in two frames and leaves the light one well under.
const HARDWARE_BUDGET_US: u64 = 100;

/// What the watchdog says of a shader it switched off for `budget`.
pub fn over_budget(budget: Duration) -> String {
    format!("more than {:.1} ms", budget.as_secs_f64() * 1000.0)
}

/// A shader whose frames take longer than the budget is switched off
/// after three of them: `failed` once, and its region draws the built-in
/// glass. A light one drawn in the same frames stays. On lavapipe, with a
/// budget of 15 ms: the heavy one takes hundreds; on a card, with
/// [`watchdog_budget`]'s. Both are animated, and the manual clock's steps
/// make the frames.
#[test]
fn the_watchdog_switches_a_heavy_shader_off() {
    const NAME: &str = "the_watchdog_switches_a_heavy_shader_off";
    let budget = watchdog_budget();
    let heavy = shader_file(
        "watchdog",
        "heavy.wgsl",
        "fn material(m: MaterialIn) -> vec4<f32> {
    var acc = 0.0;
    for (var i = 0; i < 16; i++) {
        for (var j = 0; j < 16; j++) {
            let p = m.position * (0.01 + f32(i) * 0.001) + vec2<f32>(f32(j), m.time);
            acc += sin(p.x * 3.1 + cos(p.y * 1.7)) * exp(-0.01 * f32(j))
                + pow(abs(sin(p.y)), 1.5) + atan2(p.x, p.y + 1.0) + log(2.0 + cos(p.x * p.y));
        }
    }
    return vec4<f32>(fract(acc * 0.001), 0.0, 0.0, 1.0);
}
",
    );
    let light = shader_file("watchdog", "light.wgsl", INVERT);
    let mut c = scene(
        "shader-watchdog",
        |o| {
            o.material_budget = budget;
            o.manual_clock = true;
        },
        &[
            &format!("rect=0,350,700,350;tint=0000ff,1;shader={heavy};flags=animated"),
            &format!("rect=750,380,200,200;tint=0000ff,1;shader={light};flags=animated"),
        ],
    );
    assert!(
        c.state.renderer.material_watch().available(),
        "no timestamps on this device"
    );
    let mut steps = 0;
    while !answer(&mut c, "heavy.wgsl").contains("failed") {
        steps += 1;
        let w = c.state.renderer.material_watch();
        if steps >= 40 && too_fast(NAME, &c, budget) {
            return;
        }
        assert!(
            steps < 40,
            "not switched off after {steps} frames: {} measured, {} over, the longest {:?}; {} frames rendered",
            w.measured,
            w.over,
            w.longest,
            c.state.stats.rendered
        );
        c.step(Duration::from_millis(16));
    }
    let a = answer(&mut c, "heavy.wgsl");
    assert!(
        a.contains(&over_budget(budget)) && a.contains("switched off"),
        "{a}"
    );
    assert!(c.state.renderer.material_watch().over >= 3);
    if !crate::harness::software_gpu() && answer(&mut c, "light.wgsl").contains("failed") {
        crate::support::skip::driver(
            NAME,
            &format!(
                "on this card the light shader's frames take more than {budget:?} too: \
                 no budget of the test's sets the two apart ({})",
                answer(&mut c, "light.wgsl")
            ),
        );
        return;
    }
    // The light one, drawn in every one of those frames, stays.
    assert!(answer(&mut c, "light.wgsl").ends_with("ready"));
    c.step(Duration::from_millis(16));
    c.step(Duration::from_millis(16));
    assert!(answer(&mut c, "light.wgsl").ends_with("ready"));
    let frame = c.frame();
    c.save(&frame, "frame");
    // The heavy one's region: the built-in glass, blue.
    assert!(
        close(px(&frame, 350, 520), [0.0, 0.0, 1.0], 0.02),
        "{:?}",
        px(&frame, 350, 520)
    );
    assert_eq!(c.state.materials.shaders_switched_off, 1);
    eprintln!(
        "watchdog: {} frames of shaders measured, {} over, the longest {:?}",
        c.state.renderer.material_watch().measured,
        c.state.renderer.material_watch().over,
        c.state.renderer.material_watch().longest
    );
}

const CLOCK: &str = "fn material(m: MaterialIn) -> vec4<f32> {
    return vec4<f32>(vec3<f32>(fract(m.time)), 1.0);
}
";

/// The time: only an animated shader reads it, it follows the frames'
/// clock, and with reduced motion it stands at 0.
#[test]
fn time_is_read_only_when_animated_and_stands_with_reduced_motion() {
    let animated = shader_file("time", "animated.wgsl", CLOCK);
    let still = shader_file("time", "still.wgsl", CLOCK);
    let mut c = scene(
        "shader-time",
        |o| o.manual_clock = true,
        &[
            &format!("rect=20,400,100,100;shader={animated};flags=animated"),
            &format!("rect=520,400,100,100;shader={still}"),
        ],
    );
    let before = px(&c.frame(), 70, 450)[0];
    c.step(Duration::from_millis(250));
    let after = px(&c.frame(), 70, 450)[0];
    assert!(
        (after - before - 0.25).abs() < 0.03,
        "{before} then {after}"
    );
    // The other reads 0 whatever the clock says.
    assert!(close(px(&c.frame(), 570, 450), [0.0; 3], 0.005));

    c.state.clients.appearance.reduced_motion = true;
    c.state.mark_changed();
    c.step(Duration::from_millis(250));
    assert!(
        close(px(&c.frame(), 70, 450), [0.0; 3], 0.005),
        "time stands at 0"
    );
    c.step(Duration::from_millis(250));
    assert!(close(px(&c.frame(), 70, 450), [0.0; 3], 0.005));
}

/// The pointer: a shader with the flag sees where it is, and a motion
/// repaints it; without the flag it sees none.
#[test]
fn the_pointer_is_seen_with_its_flag() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    let near = m.has_pointer > 0.5 && length(m.pointer - m.position) < 12.0;
    return select(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec4<f32>(1.0), near);
}
";
    let with = shader_file("pointer", "with.wgsl", source);
    let without = shader_file("pointer", "without.wgsl", source);
    let mut c = scene(
        "shader-pointer",
        |_| {},
        &[
            &format!("rect=20,380,300,200;shader={with};flags=pointer"),
            &format!("rect=520,380,300,200;shader={without}"),
        ],
    );
    for (x, y) in [(100.0, 450.0), (250.0, 500.0)] {
        c.state
            .inject(limen::input::InputEvent::PointerMotion { x, y });
        c.settle();
        let frame = c.frame();
        // Up and left of the hotspot, where a cursor's arrow is not.
        let (sx, sy) = (x as u32 - 6, y as u32 - 6);
        assert!(close(px(&frame, sx, sy), [1.0; 3], 0.01), "at {x},{y}");
        assert!(close(px(&frame, 60, 400), [0.0; 3], 0.01));
    }
    c.state
        .inject(limen::input::InputEvent::PointerMotion { x: 600.0, y: 450.0 });
    c.settle();
    assert!(
        close(px(&c.frame(), 594, 444), [0.0; 3], 0.01),
        "seen without the flag"
    );
}

/// A pointer that moves on every dispatch repaints a shader that reads it
/// at most `materials::POINTER_RATE` times a second, and its last position
/// is the one shown once it stops.
#[test]
fn a_shader_sees_the_pointer_move_at_most_sixty_times_a_second() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    let near = m.has_pointer > 0.5 && length(m.pointer - m.position) < 12.0;
    return select(vec4<f32>(0.0, 0.0, 0.0, 1.0), vec4<f32>(1.0), near);
}
";
    let with = shader_file("pointer-rate", "with.wgsl", source);
    // A 240 Hz output: frames could follow the pointer four times as often.
    let mut c = scene(
        "shader-pointer-rate",
        |o| o.outputs = vec!["1000x700:hz=240".parse().unwrap()],
        &[&format!("rect=20,380,600,200;shader={with};flags=pointer")],
    );
    let rendered = c.state.stats.rendered;
    let started = std::time::Instant::now();
    let mut x = 60.0;
    while started.elapsed() < Duration::from_millis(500) {
        x = if x > 560.0 { 60.0 } else { x + 1.0 };
        c.state
            .inject(limen::input::InputEvent::PointerMotion { x, y: 450.0 });
        c.dispatch(Duration::from_millis(1));
    }
    c.settle();
    let seconds = started.elapsed().as_secs_f64();
    let frames = c.state.stats.rendered - rendered;
    let most = (limen::protocol::materials::POINTER_RATE * seconds).ceil() as u64 + 3;
    assert!(
        frames <= most,
        "{frames} frames in {seconds:.2} s for a pointer under a shader (at most {most})"
    );
    assert!(frames >= 5, "the shader was hardly drawn: {frames} frames");
    let frame = c.frame();
    assert!(
        close(px(&frame, x as u32 - 6, 444), [1.0; 3], 0.01),
        "the last position is not the one shown"
    );
}

/// High contrast fills a shader's region as every region: the shader is
/// not run.
#[test]
fn high_contrast_overrides_a_shader() {
    let invert = shader_file("contrast", "invert.wgsl", INVERT);
    let c = scene(
        "shader-contrast",
        |o| o.high_contrast = true,
        &[&format!("rect=40,400,180,200;shader={invert}")],
    );
    let fill = limen::protocol::materials::HIGH_CONTRAST_FILL
        .map(|v| limen::render::color::srgb_to_linear(f32::from(v) / 255.0));
    assert!(close(px(&c.frame(), 130, 500), fill, 0.01));
}

/// Destroying a shader (the client going away) leaves no pipeline.
#[test]
fn a_client_s_shaders_go_with_it() {
    let invert = shader_file("gone", "invert.wgsl", INVERT);
    let mut c = scene(
        "shader-gone",
        |_| {},
        &[&format!("rect=40,400,180,200;shader={invert}")],
    );
    assert_eq!(c.state.renderer.material_programs(), 1);
    c.client(0).terminate();
    c.run_until("the shader gone", |c| {
        c.state.renderer.material_programs() == 0 && c.state.materials.shaders.is_empty()
    });
}

/// Glass on glass: a shader's region over another window's glass sees that
/// glass in its backdrop (here a red tint over the stripes comes out cyan),
/// and every frame equals a full repaint.
#[test]
fn a_shader_sees_the_glass_below_it() {
    let invert = shader_file("over", "invert.wgsl", INVERT);
    let mut c = glass_scene(
        "shader-over",
        SIZE,
        |o| o.material_budget = Duration::from_secs(2),
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass(
                "lower",
                rect(0, 0, SIZE.0 as i32, SIZE.1 as i32),
                &["rect=100,100,300,200;tint=ff0000,1"],
            ),
            SceneWindow::glass(
                "upper",
                rect(0, 0, SIZE.0 as i32, SIZE.1 as i32),
                &[&format!("rect=150,150,100,100;shader={invert}")],
            ),
        ],
    );
    c.state.renderer.verify_damage = true;
    c.run_until("the shader's answer", |c| {
        c.client(0).has_line("shader invert.wgsl ready")
    });
    c.state.mark_changed();
    c.settle();
    let frame = c.frame();
    c.save(&frame, "frame");
    assert!(
        close(px(&frame, 200, 200), [0.0, 1.0, 1.0], 0.02),
        "{:?}",
        px(&frame, 200, 200)
    );
    // The lower glass beside it: red.
    assert!(close(px(&frame, 120, 120), [1.0, 0.0, 0.0], 0.02));
}

/// A group is drawn with its first member's shader, over the members'
/// united outline: a ring along the edge runs round both members and not
/// across the side where they meet.
#[test]
fn a_group_is_one_shader_over_its_united_outline() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    let ring = 1.0 - smoothstep(2.0, 3.0, abs(m.distance + 10.0));
    return vec4<f32>(ring);
}
";
    let path = shader_file("group", "ring.wgsl", source);
    let c = scene(
        "shader-group",
        |_| {},
        &[
            &format!("rect=300,400,150,200;radius=20;group=1,0;shader={path}"),
            "rect=450,400,150,200;radius=20;group=1,0",
        ],
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    // The ring along the top runs over both members.
    assert!(close(px(&frame, 375, 410), [1.0; 3], 0.02));
    assert!(close(px(&frame, 525, 410), [1.0; 3], 0.02));
    // Where the members meet (x 450) there is no edge: no ring 10 px to
    // either side of it, the backdrop (green block up to 500, blue after).
    assert!(
        close(px(&frame, 440, 500), [0.0, 1.0, 0.0], 0.02),
        "{:?}",
        px(&frame, 440, 500)
    );
    assert!(
        close(px(&frame, 460, 500), [0.0, 1.0, 0.0], 0.02),
        "{:?}",
        px(&frame, 460, 500)
    );
}

/// Lean (the card has no memory for a capture): a shader's region is its
/// built-in tint, as every glass then.
#[test]
fn a_shader_region_is_its_tint_when_lean() {
    use limen::render::memory::AllocClass;
    let invert = shader_file("lean", "invert.wgsl", INVERT);
    let mut c = scene(
        "shader-lean",
        |_| {},
        &[&format!(
            "rect=40,400,180,200;tint=0000ff,1;shader={invert}"
        )],
    );
    c.state.renderer.memory.fail_next(AllocClass::Blur, 1);
    c.state.backend.forget_frames();
    c.state.mark_changed();
    c.settle();
    assert!(c.state.renderer.memory.lean());
    assert!(close(px(&c.frame(), 130, 500), [0.0, 0.0, 1.0], 0.02));
    c.state.renderer.memory.end_lean_for_test();
}

/// A lost device: the shader is made again on the new one and draws as
/// before; drawn when the device is lost a second time, it is taken for
/// the cause and switched off.
#[test]
fn a_shader_survives_one_device_loss_not_two() {
    let invert = shader_file("loss", "invert.wgsl", INVERT);
    let mut c = scene(
        "shader-loss",
        |o| o.gpu = None,
        &[&format!(
            "rect=40,400,180,200;tint=0000ff,1;shader={invert}"
        )],
    );
    for loss in 1..=2 {
        c.state.renderer.gpu.lose_for_test();
        c.state.mark_changed();
        c.run_until("the device replaced", |c| {
            c.state.gpu_recovery.recoveries >= loss
        });
        c.state.mark_changed();
        c.settle();
        let p = px(&c.frame(), 130, 500);
        if loss == 1 {
            assert_eq!(c.state.renderer.material_programs(), 1);
            assert!(close(p, [0.0, 1.0, 1.0], 0.02), "after one loss: {p:?}");
            assert!(answer(&mut c, "invert.wgsl").ends_with("ready"));
        } else {
            assert_eq!(c.state.renderer.material_programs(), 0);
            assert!(close(p, [0.0, 0.0, 1.0], 0.02), "after two: {p:?}");
            let a = answer(&mut c, "invert.wgsl");
            assert!(a.contains("failed") && a.contains("lost twice"), "{a}");
        }
    }
}

/// A shader with its own outline (`material_outline`): the region is that
/// shape inside its box, not the box; its far parameters (`material_param`)
/// reach it too.
#[test]
fn a_shader_s_own_outline_shapes_its_region() {
    let source = "fn material_outline(p: vec2<f32>) -> f32 {
    return length(p - vec2<f32>(100.0, 100.0)) - material_param(100u).x;
}
fn material(m: MaterialIn) -> vec4<f32> {
    // White, with a dark ring 5 px inside the edge: the distance is its.
    let ring = 1.0 - smoothstep(1.0, 2.0, abs(m.distance + 5.0));
    return vec4<f32>(vec3<f32>(1.0 - ring), 1.0);
}
";
    let path = shader_file("outline", "disc.wgsl", source);
    let c = scene(
        "shader-outline",
        |_| {},
        &[&format!(
            "rect=300,400,200,200;radius=0;shader={path};param=100,60,0,0,0"
        )],
    );
    let frame = c.frame();
    c.save(&frame, "frame");
    // The disc of radius 60 round (400, 500): white inside, the green
    // block outside it, also in the box's corners.
    assert!(close(px(&frame, 400, 500), [1.0; 3], 0.02));
    assert!(close(px(&frame, 400 + 50, 500), [1.0; 3], 0.02));
    assert!(close(px(&frame, 400 + 66, 500), [0.0, 1.0, 0.0], 0.02));
    assert!(close(px(&frame, 305, 405), [0.0, 1.0, 0.0], 0.02));
    // The ring 5 px inside the edge, from the outline's distance.
    assert!(
        close(px(&frame, 400 + 55, 500), [0.0; 3], 0.05),
        "{:?}",
        px(&frame, 455, 500)
    );
}

/// [`scene`], the stub client given `client_args` too (`--materials-version
/// 5`: a client of version 5).
fn scene_with(
    name: &str,
    configure: impl FnOnce(&mut limen::Options),
    materials: &[&str],
    client_args: &[&str],
) -> Compositor {
    let mut c = crate::glass_scene_with_client_args(
        name,
        SIZE,
        |o| {
            o.material_budget = Duration::from_secs(2);
            configure(o);
        },
        &[
            SceneWindow::backdrop("stripes", SIZE),
            SceneWindow::glass("glass", rect(0, 0, SIZE.0 as i32, SIZE.1 as i32), materials),
        ],
        client_args,
    );
    let shaders = materials.iter().filter(|m| m.contains("shader=")).count();
    c.run_until("the shaders' answers", |c| {
        c.client(0)
            .lines()
            .iter()
            .filter(|l| l.starts_with("shader "))
            .count()
            >= shaders
    });
    c.settle();
    c
}

/// Version 6: a paced shader's time moves in steps of 1/N s (here 4 a
/// second), read through `material_time()` by its outline as by its
/// colour, while an animated one beside it moves on every frame; with
/// the same clock, both read the same time at a step.
#[test]
fn a_paced_shader_s_time_moves_in_steps_and_moves_its_outline() {
    let paced = shader_file(
        "paced",
        "paced.wgsl",
        "const MATERIAL_FPS: f32 = 4.0;
// A box 100 px tall whose right edge goes 100 px further each second.
fn material_outline(p: vec2<f32>) -> f32 {
    let right = 100.0 + 100.0 * material_time();
    return max(max(-p.x, p.x - right), abs(p.y - 50.0) - 50.0);
}
fn material(m: MaterialIn) -> vec4<f32> {
    return vec4<f32>(fract(material_time()), 0.0, 0.0, 1.0);
}
",
    );
    let smooth = shader_file("paced", "smooth.wgsl", CLOCK);
    let mut c = scene(
        "shader-paced",
        |o| o.manual_clock = true,
        &[
            &format!("rect=20,400,400,100;radius=0;shader={paced};flags=animated+paced"),
            &format!("rect=520,400,100,100;shader={smooth};flags=animated"),
        ],
    );
    assert!(answer(&mut c, "paced.wgsl").ends_with("ready"));
    let red = |c: &Compositor, x: u32| px(&c.frame(), x, 450)[0];
    // At 0: red 0, the box 100 px wide (to x = 120).
    assert!(red(&c, 70) < 0.01, "{}", red(&c, 70));
    assert!(
        close(px(&c.frame(), 160, 450), [1.0, 0.0, 0.0], 0.02),
        "the red block past the box"
    );
    // 0.15 s: still the first step; the smooth one has moved on.
    c.step(Duration::from_millis(150));
    assert!(red(&c, 70) < 0.01, "{}", red(&c, 70));
    let s = red(&c, 570);
    assert!((s - 0.15).abs() < 0.03, "the smooth one: {s}");
    // 0.30 s: the second step, 0.25; the box reaches x = 145.
    c.step(Duration::from_millis(150));
    let r = red(&c, 70);
    assert!((r - 0.25).abs() < 0.02, "{r}");
    let frame = c.frame();
    c.save(&frame, "step2");
    assert!(
        close(px(&frame, 140, 450), [0.25, 0.0, 0.0], 0.03),
        "{:?}",
        px(&frame, 140, 450)
    );
    assert!(
        close(px(&frame, 150, 450), [1.0, 0.0, 0.0], 0.02),
        "{:?}",
        px(&frame, 150, 450)
    );
    // 0.49 s: no step; 0.50 s: the third.
    c.step(Duration::from_millis(190));
    assert!((red(&c, 70) - 0.25).abs() < 0.02);
    c.step(Duration::from_millis(10));
    assert!((red(&c, 70) - 0.5).abs() < 0.02, "{}", red(&c, 70));
    // With reduced motion it stands at 0, as any animated shader's.
    c.state.clients.appearance.reduced_motion = true;
    c.state.mark_changed();
    c.step(Duration::from_millis(250));
    assert!(red(&c, 70) < 0.01);
}

/// Version 6: `paced` needs `MATERIAL_FPS` from 1 to 30 and `animated`;
/// otherwise `failed` (never a protocol error), saying why, and the region
/// draws the built-in glass (a blue tint here: these shaders have no
/// outline of their own).
#[test]
fn a_paced_shader_without_a_pace_fails() {
    let none = shader_file("unpaced", "none.wgsl", CLOCK);
    let fast = shader_file(
        "unpaced",
        "fast.wgsl",
        &format!("const MATERIAL_FPS: f32 = 60.0;\n{CLOCK}"),
    );
    let still = shader_file(
        "unpaced",
        "still.wgsl",
        &format!("const MATERIAL_FPS: f32 = 10.0;\n{CLOCK}"),
    );
    let mut c = scene(
        "shader-unpaced",
        |_| {},
        &[
            &format!("rect=20,400,100,100;tint=0000ff,1;shader={none};flags=animated+paced"),
            &format!("rect=270,400,100,100;tint=0000ff,1;shader={fast};flags=animated+paced"),
            &format!("rect=520,400,100,100;tint=0000ff,1;shader={still};flags=paced"),
        ],
    );
    let a = answer(&mut c, "none.wgsl");
    assert!(
        a.contains("failed") && a.contains("MATERIAL_FPS") && a.contains("has none"),
        "{a}"
    );
    let b = answer(&mut c, "fast.wgsl");
    assert!(
        b.contains("failed") && b.contains("is 60") && b.contains("1 to 30"),
        "{b}"
    );
    let s = answer(&mut c, "still.wgsl");
    assert!(s.contains("failed") && s.contains("not animated"), "{s}");
    let frame = c.frame();
    for x in [70, 320, 570] {
        assert!(
            close(px(&frame, x, 450), [0.0, 0.0, 1.0], 0.02),
            "{x}: {:?}",
            px(&frame, x, 450)
        );
    }
}

/// Version 6: a region has 256 parameters; a shader reads the last.
#[test]
fn a_region_of_version_6_has_256_parameters() {
    let source = "fn material(m: MaterialIn) -> vec4<f32> {
    return vec4<f32>(material_param(200u).xyz, 1.0) + vec4<f32>(material_param(255u).xyz, 0.0);
}
";
    let path = shader_file("params256", "far.wgsl", source);
    let c = scene(
        "shader-params256",
        |_| {},
        &[&format!(
            "rect=500,40,200,100;shader={path};param=200,0.25,0,0,0;param=255,0,0.5,0,0"
        )],
    );
    let frame = c.frame();
    assert!(
        close(px(&frame, 600, 90), [0.25, 0.5, 0.0], 0.01),
        "{:?}",
        px(&frame, 600, 90)
    );
}

/// Whether the heavy shader of a watchdog test never went over `budget` on
/// this card, which is then too fast for it: said and counted as skipped.
pub fn too_fast(test: &str, c: &Compositor, budget: Duration) -> bool {
    let w = c.state.renderer.material_watch();
    if crate::harness::software_gpu() || w.measured == 0 || w.over > 0 {
        return false;
    }
    crate::support::skip::driver(
        test,
        &format!(
            "on this card the heavy shader's frames take {:?} at most, under the budget of {budget:?}: \
             nothing to switch off",
            w.longest
        ),
    );
    true
}

/// A heavy shader with its own outline switched off by the watchdog:
/// `failed` once, with why, said once in the status file. Its region of
/// version 6 draws nothing (its box is not its shape: the backdrop shows),
/// while a client of version 5 gets the built-in glass in the box, as
/// version 5 says.
#[test]
fn an_outline_shader_switched_off_leaves_no_pane_at_version_6() {
    let heavy = "fn material_outline(p: vec2<f32>) -> f32 {
    return length(p - vec2<f32>(150.0, 150.0)) - 120.0;
}
fn material(m: MaterialIn) -> vec4<f32> {
    var acc = 0.0;
    for (var i = 0; i < 16; i++) {
        for (var j = 0; j < 16; j++) {
            let p = m.position * (0.01 + f32(i) * 0.001) + vec2<f32>(f32(j), m.time);
            acc += sin(p.x * 3.1 + cos(p.y * 1.7)) * exp(-0.01 * f32(j))
                + pow(abs(sin(p.y)), 1.5) + atan2(p.x, p.y + 1.0) + log(2.0 + cos(p.x * p.y));
        }
    }
    return vec4<f32>(fract(acc * 0.001), 0.0, 0.0, 1.0);
}
";
    const NAME: &str = "an_outline_shader_switched_off_leaves_no_pane_at_version_6";
    let budget = watchdog_budget();
    for version in [6, 5] {
        let path = shader_file("dark", &format!("heavy{version}.wgsl"), heavy);
        let file = format!("heavy{version}.wgsl");
        let args = ["--materials-version", if version == 6 { "6" } else { "5" }];
        let mut c = scene_with(
            &format!("shader-dark-{version}"),
            |o| {
                o.material_budget = budget;
                o.manual_clock = true;
            },
            &[&format!(
                "rect=520,380,300,300;radius=0;tint=0000ff,1;shader={path};flags=animated"
            )],
            &args,
        );
        if !c.state.renderer.material_watch().available() {
            eprintln!("no timestamps on this device: nothing to switch off");
            return;
        }
        let mut steps = 0;
        while !answer(&mut c, &file).contains("failed") {
            steps += 1;
            if steps >= 40 && too_fast(NAME, &c, budget) {
                return;
            }
            assert!(steps < 40, "not switched off after {steps} frames");
            c.step(Duration::from_millis(16));
        }
        let a = answer(&mut c, &file);
        assert!(
            a.contains(&over_budget(budget)) && a.contains("switched off"),
            "{a}"
        );
        assert_eq!(c.state.materials.shaders_switched_off, 1);
        let status =
            std::fs::read_to_string(c.state.effect_shaders.status_path.clone().unwrap()).unwrap();
        assert!(
            status.contains("material error ") && status.contains(&file),
            "{status}"
        );
        c.step(Duration::from_millis(16));
        let frame = c.frame();
        c.save(&frame, &format!("after-v{version}"));
        // v6: nothing drawn over the yellow block, which the box covers
        // (x 750 to 820); v5: the box's built-in glass is the blue tint.
        let y = px(&frame, 800, 530);
        if version == 6 {
            assert!(close(y, [1.0, 1.0, 0.0], 0.02), "v6: the backdrop, {y:?}");
        } else {
            assert!(close(y, [0.0, 0.0, 1.0], 0.02), "v5: the pane, {y:?}");
        }
        // Nothing more is asked: no frames once it is off.
        let rendered = c.state.stats.rendered;
        c.run_for(Duration::from_millis(200));
        assert_eq!(
            c.state.stats.rendered, rendered,
            "frames after the switch-off"
        );
    }
}
