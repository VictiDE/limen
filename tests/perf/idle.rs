//! Found in a soak run: limen woke 90 to 176 times a second in the walks' calm
//! periods, 12 in a fresh session. Two things are measured here.
//!
//! - **Idle after mixed use.** What a walk leaves behind (outputs added,
//!   turned, rescaled and removed, windows opened and closed, a gamma ramp
//!   set and let go, glass, popups, a client's dmabufs, monitors powered off
//!   and on with clients drawing) leaves no timer, frame clock or retry
//!   running: on a still desktop the loop's thread wakes a few times a
//!   second, as fresh, and no frame is drawn.
//! - **Watched at rest.** A client that lists the windows and workspaces
//!   and watches the pointer anywhere (as a bar of another project and a
//!   wallpaper that follows the pointer do) adds no wake-up and is sent
//!   nothing while the pointer rests.
//! - **At rest, over ten seconds.** With nothing moving and nothing paused,
//!   the loop's thread is woken at most a few times in ten seconds (each
//!   turn here waits up to ten seconds, so the test adds no wake-ups of its
//!   own): no timer re-arms itself for nothing. The listeners' back-off
//!   timer (`protocol::limits`) did, every 250 ms for the life of limen,
//!   about 40 wake-ups in ten seconds; it is armed only while a listener
//!   is paused now.
//! - **What a frame costs in wake-ups on lavapipe.** Every thread of the
//!   process is counted while frames are drawn: llvmpipe rasterizes on a
//!   pool of its own threads (one a core), woken several times for each
//!   frame (here, a small desktop, about 110 a frame). The soak counted
//!   every thread of limen's process: over its 33 calm periods the
//!   wake-ups were about 760 times the frames a second (r = 0.93; its
//!   desktops had bars, docks, wallpapers and glass on up to three
//!   outputs), and about 8 a second with no frame at all; so a calm
//!   period's wake-ups were its frames (one every few seconds), not limen
//!   waking for nothing.

use std::time::{Duration, Instant};

use limen::output::OutputSpec;

use crate::harness::Compositor;

/// Context switches of the calling thread (the loop's: the test runs it).
fn thread_switches() -> u64 {
    switches("/proc/thread-self/status")
}

/// Context switches of every thread of the process.
fn process_switches() -> u64 {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .filter_map(Result::ok)
        .map(|t| switches(&t.path().join("status").display().to_string()))
        .sum()
}

fn switches(status: &str) -> u64 {
    std::fs::read_to_string(status)
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            l.starts_with("voluntary_ctxt_switches") || l.starts_with("nonvoluntary_ctxt_switches")
        })
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

fn frames(c: &Compositor) -> u64 {
    c.state
        .scene
        .outputs()
        .iter()
        .map(|o| c.state.backend.frames_submitted(o))
        .sum()
}

/// Runs the loop for `secs` with nothing to do but what limen asks of
/// itself (each turn waits up to a second): the loop's wake-ups a second
/// and the frames drawn.
fn idle(c: &mut Compositor, secs: f64) -> (f64, u64) {
    idle_turns(c, secs, Duration::from_secs(1))
}

/// As [`idle`], each turn waiting up to `turn`.
pub(crate) fn idle_turns(c: &mut Compositor, secs: f64, turn: Duration) -> (f64, u64) {
    let (switches, drawn, started) = (thread_switches(), frames(c), Instant::now());
    let deadline = started + Duration::from_secs_f64(secs);
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        c.dispatch(left.min(turn));
    }
    (
        (thread_switches() - switches) as f64 / started.elapsed().as_secs_f64(),
        frames(c) - drawn,
    )
}

/// The loop thread's wake-ups in ten seconds at rest, each turn waiting up
/// to the whole ten (the test's own turns add one or two).
fn at_rest(c: &mut Compositor) -> f64 {
    let (rate, drawn) = idle_turns(c, 10.0, Duration::from_secs(10));
    assert_eq!(drawn, 0, "frames drawn at rest");
    rate * 10.0
}

/// Wake-ups the loop's thread may have in ten seconds at rest: the test's
/// own turn and two to spare.
pub(crate) const AT_REST_IN_TEN_SECONDS: f64 = 5.0;

fn spec(size: (u32, u32), scale: f64, at: (i32, i32)) -> OutputSpec {
    OutputSpec {
        scale: Some(scale),
        position: Some(at),
        ..OutputSpec::with_size(size)
    }
}

/// See the module documentation. The budget on a still desktop: at most
/// 15 wake-ups of the loop's thread a second (a fresh one wakes about 5
/// times: the frame callback sweep and the clients' own), and no frame.
#[test]
fn limen_is_idle_after_mixed_use() {
    let mut c = Compositor::start_with("perf-idle", |o| {
        o.fallback_placement = true;
        o.outputs = vec![spec((1280, 720), 1.1, (0, 0))];
    });
    c.spawn_client(&[
        "--layer",
        "bar=203040",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
        "--layer-exclusive",
        "40",
    ]);
    c.spawn_client(&["--window", "a=c84040", "--window", "b=4060c8"]);
    c.wait_for_windows_shown(&["a", "b"]);
    c.settle();
    let (fresh, fresh_frames) = idle(&mut c, 3.0);
    eprintln!("fresh: {fresh:.1} wake-ups a second, {fresh_frames} frames");
    assert!(
        !c.state.listener_backoff_armed(),
        "the listeners' back-off timer is armed with no listener paused"
    );
    let fresh_rest = at_rest(&mut c);
    eprintln!("fresh, at rest: {fresh_rest:.0} wake-ups in 10 s");
    assert!(
        fresh_rest <= AT_REST_IN_TEN_SECONDS,
        "limen's loop woke {fresh_rest:.0} times in 10 s at rest"
    );

    // A bar and a taskbar of another project, and a scene that follows the
    // pointer anywhere (`--watch`: ext-workspace, wlr-foreign-toplevel,
    // limen_pointer_position_v1): with the pointer still, they cost the
    // loop no wake-up and are sent nothing.
    let watcher = c.spawn_client(&["--watch", "toplevels,workspaces,pointer"]);
    c.run_until("the pointer watch", |c| {
        c.state.pointer_position.watches() == 1
    });
    c.settle();
    let sent = c.state.pointer_position.sent;
    let watched_rest = at_rest(&mut c);
    eprintln!("watched, at rest: {watched_rest:.0} wake-ups in 10 s");
    assert!(
        watched_rest <= AT_REST_IN_TEN_SECONDS,
        "with watchers, limen's loop woke {watched_rest:.0} times in 10 s at rest"
    );
    assert_eq!(
        c.state.pointer_position.sent, sent,
        "positions sent with the pointer still"
    );
    c.client(watcher).terminate();
    c.run_until("the watch gone", |c| {
        c.state.pointer_position.watches() == 0
    });

    // Mixed use, as a walk's steps.
    let busy = c.spawn_client(&[
        "--window",
        "glass=00000000",
        "--material",
        "inset=0;radius=12;blur=24;refraction=8,16;tint=80ffffff,0.2",
        "--window",
        "menu=505050",
        "--popup",
        "a06040",
        "--layer",
        "anim=305030",
        "--layer-anchor",
        "bottom,left,right",
        "--layer-size",
        "0x30",
        "--layer-frames",
    ]);
    let ramp = c.spawn_client(&["--gamma", "1,0.8,0.6"]);
    let dmabuf = c.spawn_client(&["--window", "dma=40c860", "--dmabuf"]);
    c.wait_for_windows_shown(&["glass", "menu"]);
    c.state
        .headless_add_output(spec((1024, 768), 1.5, (1164, 0)))
        .unwrap();
    c.settle();
    for (scale, transform) in [
        (1.75, smithay::utils::Transform::_90),
        (1.25, smithay::utils::Transform::_270),
    ] {
        let name = c.state.scene.outputs().last().unwrap().name();
        c.state
            .headless_reconfigure(
                &name,
                OutputSpec {
                    transform: Some(transform),
                    ..spec((1024, 768), scale, (1164, 0))
                },
            )
            .unwrap();
        c.settle();
    }
    c.state.power_off_monitors("the test");
    c.run_for(Duration::from_millis(1500));
    c.client(dmabuf).terminate();
    c.client(ramp).terminate();
    c.run_for(Duration::from_millis(500));
    c.state.power_on_monitors("the test");
    c.settle();
    let name = c.state.scene.outputs().last().unwrap().name();
    c.state.headless_remove_output(&name).unwrap();
    c.client(busy).terminate();
    c.run_until("the busy client's surfaces gone", |c| {
        c.state.scene.toplevels().count() == 2
    });
    c.settle();

    // Frames: every thread's wake-ups for each (windows opened and
    // closed: the frames that show them come and go).
    let (all, drawn) = (process_switches(), frames(&c));
    for i in 0..4 {
        let app = format!("f{i}");
        let w = c.spawn_client(&["--window", &format!("{app}=808080")]);
        c.wait_for_windows_shown(&[app.as_str()]);
        c.settle();
        c.client(w).terminate();
        c.run_until("the window gone", |c| {
            c.state.scene.toplevels().count() == 2
        });
        c.settle();
    }
    let drawn = frames(&c) - drawn;
    let per_frame = (process_switches() - all) as f64 / drawn.max(1) as f64;
    eprintln!("{drawn} frames: {per_frame:.0} wake-ups of the process's threads a frame");
    assert!(drawn > 0, "the windows drew no frame");

    c.run_for(Duration::from_millis(500));
    let (after, after_frames) = idle(&mut c, 3.0);
    eprintln!("after mixed use: {after:.1} wake-ups a second, {after_frames} frames");
    assert!(
        after <= 15.0,
        "limen's loop wakes {after:.1} times a second on a still desktop after mixed use (fresh: {fresh:.1})"
    );
    assert_eq!(
        after_frames, 0,
        "frames drawn on a still desktop after mixed use"
    );
    let after_rest = at_rest(&mut c);
    eprintln!("after mixed use, at rest: {after_rest:.0} wake-ups in 10 s");
    assert!(
        after_rest <= AT_REST_IN_TEN_SECONDS,
        "limen's loop woke {after_rest:.0} times in 10 s at rest after mixed use"
    );
    assert!(!c.state.listener_backoff_armed());
}

/// Material shaders (`limen_materials_v1` version 5): one that is not
/// animated causes no frame and no wake-up at rest, as built-in glass;
/// an animated one keeps frames coming while it is drawn, and only then.
#[test]
fn material_shaders_rest_unless_animated_and_shown() {
    let dir = std::env::temp_dir().join(format!("limen-perf-shaders-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let still = dir.join("still.wgsl");
    std::fs::write(
        &still,
        "fn material(m: MaterialIn) -> vec4<f32> {\n    return vec4<f32>(vec3<f32>(1.0) - backdrop(m.position).rgb, 1.0);\n}\n",
    )
    .unwrap();
    let animated = dir.join("animated.wgsl");
    std::fs::write(
        &animated,
        "fn material(m: MaterialIn) -> vec4<f32> {\n    return vec4<f32>(vec3<f32>(fract(m.time)), 1.0);\n}\n",
    )
    .unwrap();
    let mut c = Compositor::start_with("perf-shaders", |o| {
        o.fallback_placement = true;
        o.size = (1280, 720);
        // Frames, not the watchdog, are what is measured here (lavapipe on
        // a busy host can be over its budget).
        o.material_budget = Duration::from_secs(2);
    });
    let first = c.spawn_client(&[
        "--window",
        "back=c84040",
        "--window",
        "still=00000000",
        "--material",
        &format!("inset=10;radius=12;shader={}", still.display()),
    ]);
    c.wait_for_windows_shown(&["back", "still"]);
    c.run_until("the shader's answer", |c| {
        c.client(first).has_line("shader still.wgsl ready")
    });
    c.settle();
    c.run_for(Duration::from_millis(300));
    let rest = at_rest(&mut c);
    eprintln!("a still material shader, at rest: {rest:.0} wake-ups in 10 s");
    assert!(
        rest <= AT_REST_IN_TEN_SECONDS,
        "limen's loop woke {rest:.0} times in 10 s with a still material shader"
    );

    // Animated and shown: frames keep coming.
    let second = c.spawn_client(&[
        "--window",
        "anim=00000000",
        "--material",
        &format!("inset=10;shader={};flags=animated", animated.display()),
    ]);
    c.run_until("the animated window", |c| {
        c.client(second).has_line("shader animated.wgsl ready")
            && c.state
                .scene
                .toplevels()
                .any(|n| n.app_id().as_deref() == Some("anim") && n.is_visible())
    });
    // At least a few: each frame is drawn on the processor (lavapipe), on
    // a build host that may be busy; at rest there are none.
    let (_, drawn) = idle_turns(&mut c, 2.0, Duration::from_millis(20));
    eprintln!("an animated material shader: {drawn} frames in two seconds");
    assert!(
        drawn >= 4,
        "only {drawn} frames in two seconds while animated"
    );

    // Moved off every output: no frame at all.
    let id = c.window_id("anim");
    c.state.set_window_geometry(
        id,
        smithay::utils::Rectangle::new((5000, 5000).into(), (300, 200).into()),
    );
    c.run_for(Duration::from_millis(300));
    let (_, drawn) = idle(&mut c, 2.0);
    assert_eq!(drawn, 0, "frames while the animated shader is off screen");
    // Back on screen: frames again.
    c.state.set_window_geometry(
        id,
        smithay::utils::Rectangle::new((100, 100).into(), (300, 200).into()),
    );
    let (_, drawn) = idle_turns(&mut c, 2.0, Duration::from_millis(20));
    assert!(
        drawn >= 4,
        "only {drawn} frames once shown again; shown {:?}, rendered {}, unchanged {}, visible {:?}",
        c.state.materials.shown,
        c.state.stats.rendered,
        c.state.stats.unchanged,
        c.window_geometry("anim")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// What woke limen's loop for a paced shader's steps so far
/// (`crate::wakes`, `material-pace`).
fn pace_wakes() -> u64 {
    limen::wakes::json()["woke"]["material-pace"]
        .as_u64()
        .unwrap_or(0)
}

/// Pace wake-ups and frames drawn in `secs` of the loop left alone.
fn paced(c: &mut Compositor, secs: f64) -> (u64, u64) {
    let wakes = pace_wakes();
    let (_, drawn) = idle_turns(c, secs, Duration::from_millis(20));
    (pace_wakes() - wakes, drawn)
}

/// Version 6: a paced shader (`flags=animated+paced`, `MATERIAL_FPS` 20)
/// wakes limen 20 times a second while it is shown, one frame each, and
/// not at all while it is off screen, covered by an opaque window, its
/// output is off, or the session is locked; an animated shader beside it
/// makes frames on its own, the pace timer then has nothing to do.
#[test]
fn a_paced_shader_wakes_limen_at_its_pace_and_only_while_shown() {
    const FPS: u64 = 20;
    let dir = std::env::temp_dir().join(format!("limen-perf-paced-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let paced_file = dir.join("paced.wgsl");
    std::fs::write(
        &paced_file,
        format!(
            "const MATERIAL_FPS: f32 = {FPS}.0;\nfn material_outline(p: vec2<f32>) -> f32 {{\n    return length(p - vec2<f32>(150.0, 100.0)) - 80.0 - 5.0 * sin(material_time() * 3.0);\n}}\nfn material(m: MaterialIn) -> vec4<f32> {{\n    return vec4<f32>(vec3<f32>(fract(material_time())), 1.0);\n}}\n"
        ),
    )
    .unwrap();
    let animated = dir.join("animated.wgsl");
    std::fs::write(
        &animated,
        "fn material(m: MaterialIn) -> vec4<f32> {\n    return vec4<f32>(vec3<f32>(fract(m.time)), 1.0);\n}\n",
    )
    .unwrap();
    let mut c = Compositor::start_with("perf-paced", |o| {
        o.fallback_placement = true;
        o.size = (1280, 720);
        o.material_budget = Duration::from_secs(2);
    });
    let first = c.spawn_client(&[
        "--window",
        "back=c84040",
        "--window",
        "paced=00000000",
        "--material",
        &format!(
            "inset=0;shader={};flags=animated+paced",
            paced_file.display()
        ),
    ]);
    c.wait_for_windows_shown(&["back", "paced"]);
    c.run_until("the shader's answer", |c| {
        c.client(first).has_line("shader paced.wgsl ready")
    });
    let id = c.window_id("paced");
    let shown_at = smithay::utils::Rectangle::new((100, 100).into(), (300, 200).into());
    c.state.set_window_geometry(id, shown_at);
    c.run_for(Duration::from_millis(500));

    let secs = 3.0;
    let (wakes, drawn) = paced(&mut c, secs);
    eprintln!(
        "a paced shader of {FPS} a second, shown: {wakes} wake-ups, {drawn} frames in {secs} s"
    );
    let want = (FPS as f64 * secs) as u64;
    assert!(
        wakes <= want + 1 && wakes * 10 >= want * 8,
        "{wakes} pace wake-ups in {secs} s; {want} wanted"
    );
    assert!(
        drawn <= want + 2 && drawn * 10 >= want * 7,
        "{drawn} frames in {secs} s"
    );

    // Off every output: nothing.
    c.state.set_window_geometry(
        id,
        smithay::utils::Rectangle::new((5000, 5000).into(), (300, 200).into()),
    );
    c.run_for(Duration::from_millis(300));
    let (wakes, drawn) = paced(&mut c, 2.0);
    eprintln!("off screen: {wakes} wake-ups, {drawn} frames in 2 s");
    assert_eq!((wakes, drawn), (0, 0), "while it is off screen");
    c.state.set_window_geometry(id, shown_at);
    c.run_for(Duration::from_millis(300));
    let (wakes, _) = paced(&mut c, 1.0);
    assert!(wakes >= FPS / 2, "only {wakes} once back");

    // Covered by an opaque window: nothing.
    let cover = c.spawn_client(&["--window", "cover=208020"]);
    c.wait_for_windows_shown(&["cover"]);
    let cover_id = c.window_id("cover");
    c.state.set_window_geometry(
        cover_id,
        smithay::utils::Rectangle::new((0, 0).into(), (1280, 720).into()),
    );
    c.run_for(Duration::from_millis(500));
    let (wakes, drawn) = paced(&mut c, 2.0);
    eprintln!("covered: {wakes} wake-ups, {drawn} frames in 2 s");
    assert_eq!((wakes, drawn), (0, 0), "while it is covered");
    c.client(cover).terminate();
    c.run_until("the cover gone", |c| {
        !c.state
            .scene
            .toplevels()
            .any(|n| n.app_id().as_deref() == Some("cover"))
    });
    c.run_for(Duration::from_millis(300));

    // Its output off: nothing.
    c.state.power_off_monitors("the test");
    c.run_for(Duration::from_millis(300));
    let (wakes, drawn) = paced(&mut c, 2.0);
    eprintln!("output off: {wakes} wake-ups, {drawn} frames in 2 s");
    assert_eq!((wakes, drawn), (0, 0), "while its output is off");
    c.state.power_on_monitors("the test");
    c.run_for(Duration::from_millis(300));
    let (wakes, _) = paced(&mut c, 1.0);
    assert!(wakes >= FPS / 2, "only {wakes} once on");

    // Locked: nothing (the lock's own surfaces are all that is drawn).
    c.state.scene.lock.lock();
    c.state.mark_changed();
    c.run_for(Duration::from_millis(300));
    let (wakes, drawn) = paced(&mut c, 2.0);
    eprintln!("locked: {wakes} wake-ups, {drawn} frames in 2 s");
    assert_eq!(wakes, 0, "while locked");
    assert!(drawn <= 1, "{drawn} frames while locked");
    c.state.scene.lock.unlock();
    c.state.mark_changed();
    c.run_for(Duration::from_millis(300));

    // An animated shader beside it: frames each refresh, of the same
    // clock; the pace timer is not needed.
    let second = c.spawn_client(&[
        "--window",
        "anim=00000000",
        "--material",
        &format!("inset=10;shader={};flags=animated", animated.display()),
    ]);
    c.run_until("the animated window", |c| {
        c.client(second).has_line("shader animated.wgsl ready")
            && c.state
                .scene
                .toplevels()
                .any(|n| n.app_id().as_deref() == Some("anim") && n.is_visible())
    });
    let anim = c.window_id("anim");
    c.state.set_window_geometry(
        anim,
        smithay::utils::Rectangle::new((600, 100).into(), (300, 200).into()),
    );
    c.run_for(Duration::from_millis(300));
    let (wakes, drawn) = paced(&mut c, 2.0);
    eprintln!("beside an animated one: {wakes} pace wake-ups, {drawn} frames in 2 s");
    assert!(wakes <= 2, "{wakes} pace wake-ups while frames come anyway");
    assert!(drawn >= 4, "only {drawn} frames with an animated shader");
    c.client(second).terminate();
    c.run_until("the animated window gone", |c| {
        !c.state
            .scene
            .toplevels()
            .any(|n| n.app_id().as_deref() == Some("anim"))
    });
    c.run_for(Duration::from_millis(300));
    let (wakes, _) = paced(&mut c, 1.0);
    assert!(wakes >= FPS / 2, "only {wakes} after the animated one went");
    assert!(
        c.state.wakes_json()["armed"]["material_pace"]
            .as_bool()
            .unwrap_or(false)
    );

    // Gone: nothing left armed.
    c.client(first).terminate();
    c.run_until("the window gone", |c| {
        c.state.scene.toplevels().count() == 0
    });
    c.run_for(Duration::from_millis(300));
    let (wakes, drawn) = paced(&mut c, 1.0);
    assert_eq!((wakes, drawn), (0, 0), "after the client went");
    assert!(
        !c.state.wakes_json()["armed"]["material_pace"]
            .as_bool()
            .unwrap_or(true)
    );
    let _ = std::fs::remove_dir_all(&dir);
}
