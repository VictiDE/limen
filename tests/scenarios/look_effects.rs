//! A look's effects (`docs/animation-shaders.md`, "A look's effects"): the
//! plan `[motion] look_effects` names, its built-in and its own shaders at
//! limen's hooks, the person's choice of limen's own, shaders refused with
//! their reason, pipelines made off the main thread, a slow effect switched
//! off for the session, and the hooks a window manager starts (minimise, a
//! switch of workspace). On the manual clock, with simple known pictures.

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use limen::{
    render::{capture::RgbaImage, effects::EffectKind},
    state::DEFAULT_BACKGROUND,
    window_effects::ShaderStatus,
};
use limen_protocols::window_management::client::limen_window_manager_v1::Capabilities;

use crate::harness::Compositor;

const FRAME: Duration = Duration::from_millis(16);

/// A settings folder of its own with a plan, removed with it.
struct Dir(PathBuf);

impl Dir {
    /// `plan` is the plan's text (`victi_config::fx::Plan`), `motion` more
    /// of limen.toml's `[motion]`.
    fn new(name: &str, plan: &str, motion: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("limen-look-fx-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let plan = plan.replace("@DIR@", &dir.display().to_string());
        std::fs::write(dir.join("plan.toml"), plan).unwrap();
        std::fs::write(
            dir.join("limen.toml"),
            format!(
                "[motion]\nlook_effects = \"{}\"\n{motion}",
                dir.join("plan.toml").display()
            ),
        )
        .unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, text: &str) {
        std::fs::write(self.0.join(name), text).unwrap();
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(name: &str, dir: &Dir, options: impl FnOnce(&mut limen::Options) + 'static) -> Compositor {
    let path = dir.path().to_path_buf();
    let mut c = Compositor::start_with(name, move |o| {
        o.fallback_placement = true;
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
        o.clients.config.dir = Some(path);
        // lavapipe on a busy machine takes longer over a frame than a
        // GPU's budget (the budget's own test sets one of its own).
        o.material_budget = Duration::from_secs(1);
        options(o);
    });
    compiled(&mut c);
    c
}

/// Until no pipeline is being made.
fn compiled(c: &mut Compositor) {
    c.run_until("the effects' pipelines", |c| {
        EffectKind::HOOKS
            .iter()
            .all(|k| c.state.effect_shaders.status(*k) != &ShaderStatus::Compiling)
    });
}

fn bg() -> [u8; 3] {
    let b = DEFAULT_BACKGROUND.to_array();
    [b[0], b[1], b[2]]
}

/// How many pixels of `frame` inside `rect` are near `colour`.
fn count(frame: &RgbaImage, rect: (u32, u32, u32, u32), colour: [u8; 3]) -> usize {
    let (x0, y0, w, h) = rect;
    let mut n = 0;
    for y in (y0..y0 + h).step_by(2) {
        for x in (x0..x0 + w).step_by(2) {
            let p = frame.pixel(x, y);
            if (0..3).all(|i| p[i].abs_diff(colour[i]) <= 12) {
                n += 1;
            }
        }
    }
    n
}

fn whole(frame: &RgbaImage) -> (u32, u32, u32, u32) {
    (0, 0, frame.width, frame.height)
}

fn rect_of(c: &Compositor, app_id: &str) -> (u32, u32, u32, u32) {
    let r = c.window_geometry(app_id);
    (
        r.loc.x as u32,
        r.loc.y as u32,
        r.size.w as u32,
        r.size.h as u32,
    )
}

/// Every shipped effect is checked and has its pipeline made (the
/// deforming ones with their grid pipeline): none is refused by naga or
/// by the device. Two plans, as two effects share a hook.
#[test]
fn every_shipped_effect_compiles() {
    let first = [
        ("scale-fade-open", "open", EffectKind::Open),
        ("scale-fade-close", "close", EffectKind::Close),
        ("genie-minimize", "minimize", EffectKind::Minimize),
        ("genie-restore", "restore", EffectKind::Restore),
        ("glide", "workspace", EffectKind::Switch),
        ("wobbly", "move", EffectKind::Move),
    ];
    let second = [
        ("dissolve-close", "close", EffectKind::Close),
        ("push", "workspace", EffectKind::Switch),
    ];
    let plan = |list: &[(&str, &str, EffectKind)]| {
        let mut text = String::from("source = \"look:test\"\n");
        for (name, hook, _) in list {
            text.push_str(&format!("[hooks.{hook}]\nshader = \"builtin:{name}\"\n"));
        }
        text
    };
    let dir = Dir::new("all", &plan(&first), "workspace = \"look\"\n");
    let mut c = start("look-fx-all", &dir, |_| {});
    let check = |c: &Compositor, list: &[(&str, &str, EffectKind)]| {
        for (name, _, kind) in list {
            assert_eq!(
                c.state.effect_shaders.status(*kind),
                &ShaderStatus::Ok,
                "{name}: {}",
                std::fs::read_to_string(format!("{}.shaders", c.socket_path().display()))
                    .unwrap_or_default()
            );
            assert!(c.state.renderer.effects.has(*kind), "{name}");
        }
    };
    check(&c, &first);
    assert!(
        c.state.renderer.effects.has_grid(EffectKind::Minimize),
        "genie deforms"
    );
    assert!(
        c.state.renderer.effects.has_grid(EffectKind::Restore),
        "genie deforms"
    );
    assert!(
        c.state.renderer.effects.has_grid(EffectKind::Move),
        "wobbly deforms"
    );
    assert!(!c.state.renderer.effects.has_grid(EffectKind::Switch));
    dir.write("plan.toml", &plan(&second));
    let config = limen::config::load(dir.path());
    c.state.apply_config(&config);
    compiled(&mut c);
    check(&c, &second);
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::None,
        "no longer planned"
    );
}

/// Close through the plan's dissolve: the window's picture goes in grains,
/// fewer of them as it goes, none at the end.
#[test]
fn a_planned_close_dissolves_the_window() {
    let dir = Dir::new(
        "dissolve",
        "source = \"look:test\"\n[hooks.close]\nshader = \"builtin:dissolve-close\"\nduration = 400\ncurve = \"linear\"\n",
        "",
    );
    let mut c = start("look-fx-dissolve", &dir, |_| {});
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Close),
        &ShaderStatus::Ok
    );
    let client = c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    let rect = rect_of(&c, "red");
    c.settle();
    let before = count(&c.frame(), rect, [255, 0, 0]);
    c.client(client).terminate();
    c.run_until("the window to go", |c| {
        c.state.scene.toplevels().next().is_none()
    });
    assert_eq!(c.state.scene.effects.closing.len(), 1, "its snapshot");
    let mut seen = Vec::new();
    for step in 0..4 {
        c.step(Duration::from_millis(100));
        let frame = c.frame();
        c.save(&frame, &format!("{step}"));
        seen.push(count(&frame, rect, [255, 0, 0]));
    }
    assert!(
        seen[0] < before && seen[0] > 0,
        "grains gone a quarter in: {seen:?} of {before}"
    );
    assert!(
        seen[1] < seen[0] && seen[2] < seen[1],
        "fewer as it goes: {seen:?}"
    );
    c.step(FRAME);
    c.step(FRAME);
    assert!(c.state.scene.effects.closing.is_empty());
    let frame = c.frame();
    assert_eq!(count(&frame, rect, [255, 0, 0]), 0, "nothing left");
    assert_eq!(c.state.scene.effects.snapshots(), 0);
    assert_eq!(c.state.renderer.effects.live_layers(), 0);
}

/// `[motion.effects] close = "builtin"`: the person's choice puts limen's
/// own back for that hook alone.
#[test]
fn the_person_s_choice_puts_limen_s_own_back() {
    let dir = Dir::new(
        "choice",
        "source = \"look:test\"\n[hooks.close]\nshader = \"builtin:dissolve-close\"\n[hooks.open]\nshader = \"builtin:scale-fade-open\"\n",
        "[motion.effects]\nclose = \"builtin\"\n",
    );
    let c = start("look-fx-choice", &dir, |_| {});
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Close),
        &ShaderStatus::None
    );
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::Ok
    );
}

/// A shader of the look's that limen cannot run within its limits is
/// refused with the reason, and its hook draws limen's own.
#[test]
fn a_hostile_effect_is_refused_with_its_reason() {
    let dir = Dir::new(
        "hostile",
        "source = \"look:test\"\n[hooks.open]\nshader = \"@DIR@/open.wgsl\"\n[hooks.close]\nshader = \"@DIR@/close.wgsl\"\n[hooks.focus]\nshader = \"@DIR@/focus.wgsl\"\n",
        "",
    );
    dir.write(
        "open.wgsl",
        "fn open_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    loop { }\n}\n",
    );
    dir.write(
        "close.wgsl",
        "@group(0) @binding(0) var<uniform> stolen: vec4<f32>;\nfn close_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return stolen;\n}\n",
    );
    let mut reads = String::from(
        "fn focus_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    var c = vec4<f32>(0.0);\n",
    );
    for i in 0..40 {
        reads.push_str(&format!(
            "    c += window_picture(coords + vec2<f32>({i}.0, 0.0));\n"
        ));
    }
    reads.push_str("    return c;\n}\n");
    dir.write("focus.wgsl", &reads);
    let mut c = start("look-fx-hostile", &dir, |_| {});
    for (kind, why) in [
        (EffectKind::Open, "loop"),
        (EffectKind::Close, "resources"),
        (EffectKind::Focus, "reads"),
    ] {
        let ShaderStatus::Error(message) = c.state.effect_shaders.status(kind).clone() else {
            panic!("{} not refused", kind.name());
        };
        assert!(message.contains(why), "{}: {message}", kind.name());
        assert!(message.contains(".wgsl"), "names its file: {message}");
    }
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    assert!(c.state.scene.effects.open.is_empty(), "limen's own opening");
}

/// A pipeline the driver is slow to make (held back on its thread here)
/// does not hold anything back: windows open as limen's own meanwhile,
/// and the effect is used from the next window once it is made.
#[test]
fn a_slow_pipeline_does_not_hold_windows_back() {
    let dir = Dir::new("slow", "source = \"look:test\"\n", "");
    let mut c = start("look-fx-slow", &dir, |_| {});
    c.state.effect_shaders.compile_delay = Some(Duration::from_secs(5));
    dir.write(
        "plan.toml",
        "source = \"look:test\"\n[hooks.open]\nshader = \"builtin:scale-fade-open\"\nduration = 300\n",
    );
    let config = limen::config::load(dir.path());
    c.state.apply_config(&config);
    // Checked at once; its pipeline on its way.
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::Compiling
    );
    c.spawn_client(&["--window", "one=ff0000"]);
    c.wait_for_windows_shown(&["one"]);
    if c.state.effect_shaders.status(EffectKind::Open) == &ShaderStatus::Compiling {
        assert!(
            c.state.scene.effects.open.is_empty(),
            "limen's own while compiling"
        );
    } else {
        eprintln!("the window took longer than the pipeline: nothing to see");
    }
    compiled(&mut c);
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Open),
        &ShaderStatus::Ok
    );
    c.spawn_client(&["--window", "two=00ff00"]);
    c.wait_for_windows_shown(&["two"]);
    assert_eq!(
        c.state.scene.effects.open.len(),
        1,
        "the look's from then on"
    );
}

/// Inverts, after work the GPU takes long over (a quarter of the steps of
/// a loop limen allows, each with six transcendental functions).
const POST_HEAVY: &str = "fn post_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {
    var acc = 0.0;
    for (var i = 0; i < 64; i++) {
        for (var j = 0; j < 4; j++) {
            let p = coords * anim.size * (0.01 + f32(i) * 0.001) + vec2<f32>(f32(j), anim.time);
            acc += sin(p.x * 3.1 + cos(p.y * 1.7)) * exp(-0.01 * f32(j))
                + pow(abs(sin(p.y)), 1.5) + atan2(p.x, p.y + 1.0) + log(2.0 + cos(p.x * p.y));
        }
    }
    let c = window_picture(coords);
    let k = 1.0 + 0.0 * fract(acc);
    return vec4<f32>((c.a - c.r) * k, c.a - c.g, c.a - c.b, c.a);
}
";

/// The post-process over the whole output: drawn on every frame while it
/// is there, and switched off for the session when its frames take more
/// than the budget (4 ms here; on lavapipe the heavy one takes 10 to 20),
/// the output drawn as it is from then on.
#[test]
fn a_slow_post_process_is_switched_off_for_the_session() {
    let dir = Dir::new(
        "post",
        "source = \"look:test\"\n[hooks.post]\nshader = \"@DIR@/post.wgsl\"\nanimated = true\n",
        "",
    );
    dir.write("post.wgsl", POST_HEAVY);
    let mut c = start("look-fx-post", &dir, |o| {
        o.material_budget = Duration::from_millis(4)
    });
    assert_eq!(
        c.state.effect_shaders.status(EffectKind::Post),
        &ShaderStatus::Ok
    );
    c.spawn_client(&["--window", "red=ff0000"]);
    c.wait_for_windows_shown(&["red"]);
    let rect = rect_of(&c, "red");
    let centre = (rect.0 + rect.2 / 2, rect.1 + rect.3 / 2);
    c.step(FRAME);
    let p = c.frame().pixel(centre.0, centre.1);
    assert!(
        p[0] < 40 && p[1] > 200 && p[2] > 200,
        "inverted by the post-process: {p:?}"
    );
    if !c.state.renderer.material_watch().available() {
        eprintln!("no GPU timestamps on this device: nothing to watch");
        return;
    }
    let mut steps = 0;
    while !matches!(
        c.state.effect_shaders.status(EffectKind::Post),
        ShaderStatus::Error(_)
    ) {
        steps += 1;
        let w = c.state.renderer.material_watch();
        // The watchdog switches a shader off at 3 frames over the budget
        // in its last 10: with fewer than 3 in 10 over on the whole, the
        // device draws it within the budget, and nothing is owed (a
        // package's release build on a fast machine: 1 of 40 over).
        if steps >= 40 && w.over * 10 < w.measured * 3 {
            eprintln!(
                "this device draws the heavy post-process within 4 ms ({} of {} frames over): nothing to switch off",
                w.over, w.measured
            );
            return;
        }
        assert!(
            steps < 40,
            "not switched off after {steps} frames: {} measured, {} over, the longest {:?}, {} frames drawn",
            w.measured,
            w.over,
            w.longest,
            c.state.stats.rendered
        );
        c.step(FRAME);
    }
    let ShaderStatus::Error(message) = c.state.effect_shaders.status(EffectKind::Post).clone()
    else {
        unreachable!()
    };
    assert!(
        message.contains("limen's own is used for the rest of the session"),
        "{message}"
    );
    c.step(FRAME);
    c.settle();
    let p = c.frame().pixel(centre.0, centre.1);
    assert!(p[0] > 240 && p[1] < 20, "drawn as it is: {p:?}");
    // The file changing does not bring it back in this session.
    dir.write("post.wgsl", "fn post_color(coords: vec2<f32>, anim: WindowAnim) -> vec4<f32> {\n    return window_picture(coords);\n}\n");
    c.step(FRAME);
    assert!(matches!(
        c.state.effect_shaders.status(EffectKind::Post),
        ShaderStatus::Error(_)
    ));
}

/// The hooks a window manager starts: told which hooks have an effect
/// (`effect_hooks`), it says why a window is hidden (`effect_transition`:
/// minimised), and the minimised window's picture goes to its place in
/// the effect's time before it is gone; a switch of workspace
/// (`switch_effect`) draws the outgoing windows and the incoming ones
/// together through the plan's glide.
#[test]
fn a_window_manager_starts_minimise_and_switch() {
    let dir = Dir::new(
        "wm",
        "source = \"look:test\"\n[hooks.minimize]\nshader = \"builtin:genie-minimize\"\nduration = 400\ncurve = \"linear\"\n[hooks.workspace]\nshader = \"builtin:glide\"\nduration = 400\ncurve = \"linear\"\n",
        "workspace = \"look\"\n",
    );
    let path = dir.path().to_path_buf();
    let mut c = Compositor::start_with("look-fx-wm", move |o| {
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
        o.clients.config.dir = Some(path);
    });
    compiled(&mut c);
    let wm = c.connect_wm();
    // 0: both shown, 1: red minimised, 2: a switch: blue alone.
    let phase = Rc::new(Cell::new(0));
    let ph = phase.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        for (app, x) in [("red", 100), ("blue", 700)] {
            let Some(index) = wm.window_index(app) else {
                continue;
            };
            let node = wm.node(index, qh);
            node.set_position(x, 100);
            wm.propose(index, 400, 300);
            let shown = match ph.get() {
                0 => true,
                1 => app == "blue",
                _ => false,
            };
            if shown {
                node.show();
            } else {
                node.hide();
            }
        }
    }));
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    {
        let state = &mut c.wm(wm).state;
        let caps = state.capabilities.unwrap_or(0);
        assert!(
            caps & Capabilities::EffectHooks.bits() != 0,
            "the capability"
        );
        state
            .manager
            .as_ref()
            .unwrap()
            .enable_features(Capabilities::EffectHooks);
    }
    c.spawn_client(&["--window", "red=ff0000"]);
    c.spawn_client(&["--window", "blue=0000ff"]);
    c.wait_for_windows_shown(&["red", "blue"]);
    c.settle();
    let told = c
        .wm(wm)
        .state
        .log
        .iter()
        .rev()
        .find(|l| l.contains("EffectHooks"))
        .cloned();
    let minimize = 1u32 << 3;
    let switch = 1u32 << 7;
    let mask = told
        .as_deref()
        .and_then(|l| l.split("hooks: ").nth(1))
        .and_then(|v| v.trim_end_matches([' ', '}']).parse::<u32>().ok())
        .unwrap_or(0);
    assert!(
        mask & minimize != 0 && mask & switch != 0,
        "told the hooks: {told:?}"
    );

    // Minimise red: said, then hidden in the same update.
    let red = c.wm(wm).state.window_index("red").unwrap();
    c.wm(wm).state.windows[red]
        .object
        .effect_transition(3, 0, 0);
    phase.set(1);
    c.wm(wm).request_update();
    c.run_until("red hidden", |c| {
        c.state.scene.toplevels().filter(|n| n.is_visible()).count() == 1
    });
    assert_eq!(
        c.state.scene.effects.closing.len(),
        1,
        "red's picture leaving"
    );
    c.step(Duration::from_millis(200));
    let frame = c.frame();
    c.save(&frame, "minimise-half");
    assert!(
        count(&frame, whole(&frame), [255, 0, 0]) > 0,
        "red on its way half way through"
    );
    c.step(Duration::from_millis(220));
    c.step(FRAME);
    let frame = c.frame();
    assert_eq!(
        count(&frame, whole(&frame), [255, 0, 0]),
        0,
        "gone at the end"
    );

    // A switch: blue goes as the (empty) next workspace comes.
    let output = c.wm(wm).state.outputs[0].object.clone();
    c.wm(wm)
        .state
        .manager
        .as_ref()
        .unwrap()
        .switch_effect(&output, 0, 1);
    phase.set(2);
    c.wm(wm).request_update();
    c.run_until("blue hidden", |c| {
        c.state.scene.toplevels().all(|n| !n.is_visible())
    });
    c.step(Duration::from_millis(200));
    let frame = c.frame();
    c.save(&frame, "switch-half");
    let blue = count(&frame, whole(&frame), [0, 0, 255]);
    assert!(blue > 0, "blue gliding out half way through");
    c.step(Duration::from_millis(220));
    c.step(FRAME);
    let frame = c.frame();
    assert_eq!(
        count(&frame, whole(&frame), [0, 0, 255]),
        0,
        "gone at the end"
    );
    assert!(count(&frame, whole(&frame), bg()) > 0);
}
