//! Window animations drawn through the user's shaders
//! (`docs/animation-shaders.md`): open, close and resize with simple known
//! shaders on the manual clock, a broken shader, a shader file that
//! changes, reduced motion, and no offscreen picture at rest.

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use limen::{
    render::{
        capture::RgbaImage,
        color::{linear_to_srgb, srgb_to_linear},
        effects::EffectKind,
    },
    state::DEFAULT_BACKGROUND,
    window_effects::ShaderStatus,
};

use crate::{harness::Compositor, support::wm::Property};

/// Open: the picture's alpha is the progress.
const ALPHA_RAMP: &str = "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * anim.progress;\n}\n";

/// Close: the picture fades out with the progress.
const FADE_OUT: &str = "fn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * (1.0 - anim.progress);\n}\n";

/// Resize: the old picture turning blue where the new one is.
const OLD_TO_BLUE: &str = "fn resize_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    let blue = vec4<f32>(0.0, 0.0, 1.0, 1.0) * window_picture(coords).a;\n    return mix(window_prev_picture(coords), blue, anim.progress);\n}\n";

/// A settings folder of its own, removed with it.
struct ConfigDir(PathBuf);

impl ConfigDir {
    fn new(name: &str, limen_toml: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("limen-effects-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("limen.toml"), limen_toml).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for ConfigDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A headless limen on the manual clock that places windows itself, with
/// `dir` as its settings folder.
fn start(name: &str, dir: &ConfigDir) -> Compositor {
    let dir = dir.path().to_path_buf();
    let mut c = Compositor::start_with(name, move |o| {
        o.fallback_placement = true;
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
        o.clients.config.dir = Some(dir);
        // Since effects are timed too: lavapipe on a busy machine takes
        // longer over a frame than a GPU's budget, and would have the
        // shader switched off for the session.
        o.material_budget = Duration::from_secs(1);
    });
    compiled(&mut c);
    c
}

/// Until no shader's pipeline is being made (on its own thread).
fn compiled(c: &mut Compositor) {
    c.run_until("the shaders' pipelines", |c| {
        EffectKind::HOOKS
            .iter()
            .all(|k| c.state.effect_shaders.status(*k) != &ShaderStatus::Compiling)
    });
}

/// `inline` in a TOML literal string.
fn toml_inline(source: &str) -> String {
    format!("'''\n{source}'''")
}

/// The colour `alpha` of `colour` over the background gives, as the output
/// shows it (blended in linear light, sRGB-encoded).
fn over_background(colour: [u8; 3], alpha: f32) -> [u8; 3] {
    let bg = DEFAULT_BACKGROUND.to_array();
    std::array::from_fn(|i| {
        let c = srgb_to_linear(f32::from(colour[i]) / 255.0);
        let b = srgb_to_linear(f32::from(bg[i]) / 255.0);
        (linear_to_srgb(c * alpha + b * (1.0 - alpha)) * 255.0).round() as u8
    })
}

fn assert_near(
    frame: &RgbaImage,
    (x, y): (u32, u32),
    expected: [u8; 3],
    tolerance: u8,
    what: &str,
) {
    let p = frame.pixel(x, y);
    let off = (0..3).any(|i| p[i].abs_diff(expected[i]) > tolerance);
    assert!(
        !off,
        "{what}: pixel ({x}, {y}) is {:?}, expected {expected:?} ± {tolerance}",
        &p[..3]
    );
}

fn centre_of(c: &Compositor, app_id: &str) -> (u32, u32) {
    let r = c.window_geometry(app_id);
    (
        (r.loc.x + r.size.w / 2) as u32,
        (r.loc.y + r.size.h / 2) as u32,
    )
}

fn status_file(c: &Compositor) -> String {
    let mut path = c.socket_path().into_os_string();
    path.push(".shaders");
    std::fs::read_to_string(&path).unwrap_or_default()
}

/// Open with an alpha ramp along a linear curve: the window's pixels at a
/// quarter, half and three quarters of the duration are that much of it
/// over the background; then it is whole, and no offscreen picture is left.
#[test]
fn opening_draws_through_the_shader() {
    let dir = ConfigDir::new(
        "open",
        &format!(
            "[motion.shaders]\nopen = {}\nopen_duration = 400\nopen_curve = \"linear\"\n",
            toml_inline(ALPHA_RAMP)
        ),
    );
    let mut c = start("effects-open", &dir);
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::Ok
    );
    assert!(status_file(&c).contains("open ok"), "{}", status_file(&c));
    c.settle();
    assert_eq!(c.state.renderer.effects.live_layers(), 0, "a layer at rest");

    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    assert_eq!(c.state.scene.effects.open.len(), 1);
    let at = centre_of(&c, "red");
    let frame = c.frame();
    assert_near(
        &frame,
        at,
        over_background([255, 0, 0], 0.0),
        2,
        "at the start",
    );
    assert_eq!(c.state.renderer.effects.live_layers(), 1);

    for (step, alpha) in [(1, 0.25), (2, 0.5), (3, 0.75)] {
        c.step(Duration::from_millis(100));
        let frame = c.frame();
        if step == 2 {
            c.save(&frame, "half");
        }
        assert_near(
            &frame,
            at,
            over_background([255, 0, 0], alpha),
            2,
            &format!("step {step}"),
        );
    }
    c.step(Duration::from_millis(100));
    c.step(Duration::from_millis(16));
    assert!(c.state.scene.effects.open.is_empty(), "the animation ended");
    let frame = c.frame();
    assert_near(&frame, at, [255, 0, 0], 1, "at the end");
    assert_eq!(
        c.state.renderer.effects.live_layers(),
        0,
        "a layer left at rest"
    );
    assert!(c.state.renderer.effects.drawn >= 4);
}

/// Close: the window's picture stays after its client is gone, fading as
/// the shader says, and goes with the animation.
#[test]
fn closing_keeps_the_picture_after_the_client_is_gone() {
    let dir = ConfigDir::new(
        "close",
        &format!(
            "[motion.shaders]\nclose = {}\nclose_duration = 200\nclose_curve = \"linear\"\n",
            toml_inline(FADE_OUT)
        ),
    );
    let mut c = start("effects-close", &dir);
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Close),
        &ShaderStatus::Ok
    );
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    let at = centre_of(&c, "red");

    c.client(client).terminate();
    c.run_until("the window to go", |c| {
        c.state.scene.toplevels().next().is_none()
    });
    assert_eq!(
        c.state.scene.effects.closing.len(),
        1,
        "a snapshot of the window"
    );
    c.step(Duration::from_millis(50));
    let frame = c.frame();
    c.save(&frame, "quarter");
    assert_near(
        &frame,
        at,
        over_background([255, 0, 0], 0.75),
        2,
        "a quarter in",
    );
    c.step(Duration::from_millis(100));
    let frame = c.frame();
    assert_near(
        &frame,
        at,
        over_background([255, 0, 0], 0.25),
        2,
        "three quarters in",
    );
    c.step(Duration::from_millis(60));
    c.step(Duration::from_millis(16));
    assert!(
        c.state.scene.effects.closing.is_empty(),
        "the snapshot went"
    );
    let frame = c.frame();
    assert_near(
        &frame,
        at,
        DEFAULT_BACKGROUND.to_array(),
        1,
        "after the animation",
    );
    assert_eq!(c.state.renderer.effects.live_layers(), 0);
    assert_eq!(c.state.scene.effects.snapshots(), 0);
}

/// Resize under a window manager: the old picture (kept before the commit
/// of the new size applied) turns into blue where the new picture is, as
/// the box moves; at rest the window is itself again.
#[test]
fn resizing_blends_the_old_picture_into_the_new_one() {
    let dir = ConfigDir::new(
        "resize",
        &format!("[motion.shaders]\nresize = {}\n", toml_inline(OLD_TO_BLUE)),
    );
    let path = dir.path().to_path_buf();
    let mut c = Compositor::start_with("effects-resize", move |o| {
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
        o.clients.config.dir = Some(path);
        // Since effects are timed too: lavapipe on a busy machine takes
        // longer over a frame than a GPU's budget, and would have the
        // shader switched off for the session.
        o.material_budget = Duration::from_secs(1);
    });
    compiled(&mut c);
    let wm = c.connect_wm();
    let width = Rc::new(Cell::new(300));
    let w = width.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("red") else {
            return;
        };
        let node = wm.node(index, qh);
        node.set_motion_spring(Property::Size, 300.0, 1.0);
        node.set_position(100, 100);
        wm.propose(index, w.get(), 200);
    }));
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    c.step(Duration::from_millis(16));
    assert!(c.state.scene.effects.resize.is_empty());

    width.set(600);
    c.wm(wm).request_update();
    c.run_until("the new size", |c| {
        c.state
            .scene
            .toplevels()
            .any(|n| n.committed_size().w == 600)
    });
    assert_eq!(c.state.scene.effects.resize.len(), 1, "a resize under way");
    c.step(Duration::from_millis(60));
    let frame = c.frame();
    c.save(&frame, "middle");
    // Inside the old width: both the old red and the new blue.
    let p = frame.pixel(250, 200);
    assert!(p[0] > 40 && p[2] > 40, "old and new mixed: {p:?}");
    for _ in 0..100 {
        if c.state.scene.effects.resize.is_empty() {
            break;
        }
        c.step(Duration::from_millis(50));
    }
    assert!(c.state.scene.effects.resize.is_empty(), "the resize ended");
    c.step(Duration::from_millis(16));
    let frame = c.frame();
    assert_near(&frame, (650, 200), [255, 0, 0], 1, "at rest");
    assert_eq!(c.state.renderer.effects.live_layers(), 0);
    assert_eq!(c.state.scene.effects.snapshots(), 0);
}

/// A shader that does not compile: windows open as without one (whole at
/// once), one error is reported for it however many windows open, and the
/// status file says it, with the line.
#[test]
fn a_broken_shader_falls_back_and_reports_once() {
    let broken = "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords) * anim.speed;\n}\n";
    let dir = ConfigDir::new(
        "broken",
        &format!("[motion.shaders]\nopen = {}\n", toml_inline(broken)),
    );
    let mut c = start("effects-broken", &dir);
    let ShaderStatus::Error(message) = c.state.effect_shaders.status(EffectKind::Open).clone()
    else {
        panic!("no error");
    };
    assert!(message.contains("limen.toml (inline): 2:"), "{message}");
    assert!(
        status_file(&c).starts_with("open error "),
        "{}",
        status_file(&c)
    );
    for (i, app) in ["one", "two"].iter().enumerate() {
        c.spawn_client(&["--window", &format!("{app}=ff0000")]);
        c.wait_for_windows_shown(&[app]);
        assert!(c.state.scene.effects.open.is_empty(), "window {i}");
        let frame = c.frame();
        assert_near(&frame, centre_of(&c, app), [255, 0, 0], 1, app);
    }
    // The same settings applied again: nothing new to say.
    let config = limen::config::load(dir.path());
    c.state.apply_config(&config);
    assert_eq!(c.state.effect_shaders.errors_reported, 1);
    assert_eq!(c.state.renderer.effects.live_layers(), 0);
}

/// A shader file that changes is read again for the next animation: an
/// edit that breaks it switches the animation off, one that mends it on.
#[test]
fn a_shader_file_is_read_again_when_it_changes() {
    let dir = ConfigDir::new(
        "reload",
        "[motion.shaders]\nopen = \"shaders/open.wgsl\"\nopen_duration = 400\nopen_curve = \"linear\"\n",
    );
    std::fs::create_dir_all(dir.path().join("shaders")).unwrap();
    let file = dir.path().join("shaders/open.wgsl");
    std::fs::write(&file, ALPHA_RAMP).unwrap();
    let mut c = start("effects-reload", &dir);
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::Ok
    );

    c.spawn_client(&["--window", "one=ff0000"]);
    c.wait_for_windows_shown(&["one"]);
    assert_eq!(c.state.scene.effects.open.len(), 1);
    c.step(Duration::from_millis(500));
    assert!(c.state.scene.effects.open.is_empty());

    std::fs::write(&file, "fn open_color(\n").unwrap();
    c.spawn_client(&["--window", "two=00ff00"]);
    c.wait_for_windows_shown(&["two"]);
    assert!(
        c.state.scene.effects.open.is_empty(),
        "a broken file draws nothing"
    );
    let ShaderStatus::Error(message) = c.state.effect_shaders.status(EffectKind::Open).clone()
    else {
        panic!("no error");
    };
    assert!(message.contains("open.wgsl:"), "{message}");

    std::fs::write(
        &file,
        ALPHA_RAMP.replace("anim.progress", "anim.progress_raw"),
    )
    .unwrap();
    c.spawn_client(&["--window", "three=0000ff"]);
    c.wait_for_windows_shown(&["three"]);
    // Read again and checked at once; its pipeline is made on another
    // thread, and until it is there a window opens as limen's own.
    compiled(&mut c);
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::Ok
    );
    c.step(Duration::from_millis(500));
    c.spawn_client(&["--window", "four=ffff00"]);
    c.wait_for_windows_shown(&["four"]);
    assert_eq!(c.state.scene.effects.open.len(), 1, "mended");
}

/// Reduced motion: no animation, no snapshot, no layer, whatever the
/// shaders are.
#[test]
fn reduced_motion_bypasses_the_shaders() {
    let dir = ConfigDir::new(
        "reduced",
        &format!(
            "[motion.shaders]\nopen = {}\nclose = {}\n",
            toml_inline(ALPHA_RAMP),
            toml_inline(FADE_OUT)
        ),
    );
    std::fs::write(
        dir.path().join("victi.toml"),
        "[appearance]\nreduced_motion = true\n",
    )
    .unwrap();
    let mut c = start("effects-reduced", &dir);
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    assert!(c.state.scene.effects.open.is_empty());
    let frame = c.frame();
    assert_near(
        &frame,
        centre_of(&c, "red"),
        [255, 0, 0],
        1,
        "whole at once",
    );
    c.client(client).terminate();
    c.run_until("the window to go", |c| {
        c.state.scene.toplevels().next().is_none()
    });
    assert_eq!(c.state.scene.effects.snapshots(), 0, "no snapshot");
    c.step(Duration::from_millis(16));
    assert_eq!(c.state.renderer.effects.live_layers(), 0);
}
