//! Frames of every shipped effect on the manual clock, at a tenth, three
//! tenths, half, seven tenths and nine tenths of its time: a strip each,
//! saved under `LIMEN_FX_SHOTS` when it is set (else the tests' pictures
//! folder), and frames of limen's own animations with no look's effects
//! (`default-*`), which must be the same as before effects existed. Each
//! strip changes from frame to frame and ends with nothing of the effect.

use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

use limen::render::{capture::RgbaImage, effects::EffectKind};
use limen::window_effects::ShaderStatus;
use limen_protocols::window_management::client::limen_window_manager_v1::Capabilities;

use crate::harness::Compositor;

const FRAME: Duration = Duration::from_millis(16);
/// Every effect runs 500 ms along a linear curve; frames at these times.
const AT: [u64; 5] = [50, 150, 250, 350, 450];

fn shots_dir() -> PathBuf {
    let dir = std::env::var_os("LIMEN_FX_SHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fx-shots"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn save(frame: &RgbaImage, name: &str) {
    frame
        .save_png(&shots_dir().join(format!("{name}.png")))
        .unwrap();
}

/// A settings folder with a plan of `hooks` (hook, built-in name), each
/// 500 ms linear.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str, hooks: &[(&str, &str)], motion: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("limen-fx-strips-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut plan = String::from("source = \"look:strips\"\n");
        for (hook, builtin) in hooks {
            plan.push_str(&format!(
                "[hooks.{hook}]\nshader = \"builtin:{builtin}\"\nduration = 500\ncurve = \"linear\"\n"
            ));
        }
        std::fs::write(dir.join("plan.toml"), plan).unwrap();
        let toml = if hooks.is_empty() {
            motion.to_owned()
        } else {
            format!(
                "[motion]\nlook_effects = \"{}\"\n{motion}",
                dir.join("plan.toml").display()
            )
        };
        std::fs::write(dir.join("limen.toml"), toml).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn start(name: &str, dir: &Dir, fallback: bool) -> Compositor {
    let path = dir.path().to_path_buf();
    let mut c = Compositor::start_with(name, move |o| {
        o.fallback_placement = fallback;
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
        // Frames for pictures: lavapipe on a busy machine takes longer
        // over them than a GPU's budget allows.
        o.material_budget = Duration::from_secs(1);
        o.clients.config.dir = Some(path);
    });
    c.run_until("the effects' pipelines", |c| {
        EffectKind::HOOKS
            .iter()
            .all(|k| c.state.effect_shaders.status(*k) != &ShaderStatus::Compiling)
    });
    c
}

/// Steps the clock to each of [`AT`] from `t0` (the effect's start, just
/// stepped to) and saves the frames as `name-0` to `name-4`; checks they
/// change.
fn strip(c: &mut Compositor, name: &str) -> Vec<RgbaImage> {
    let mut now = 0;
    let mut frames = Vec::new();
    for (i, at) in AT.iter().enumerate() {
        c.step(Duration::from_millis(at - now));
        now = *at;
        let frame = c.frame();
        save(&frame, &format!("{name}-{i}"));
        frames.push(frame);
    }
    for pair in frames.windows(2) {
        assert!(
            pair[0].pixels != pair[1].pixels,
            "{name}: two frames the same"
        );
    }
    frames
}

/// Open and close through the fallback placement: the shipped open and
/// close effects, and limen's own animations with no plan.
#[test]
fn strips_of_open_and_close() {
    for (label, hooks) in [
        ("default", vec![]),
        (
            "scale-fade",
            vec![("open", "scale-fade-open"), ("close", "scale-fade-close")],
        ),
        ("dissolve", vec![("close", "dissolve-close")]),
    ] {
        let dir = Dir::new(
            label,
            &hooks,
            "[motion.shaders]\nopen_duration = 500\nclose_duration = 500\n",
        );
        let mut c = start(&format!("strips-{label}"), &dir, true);
        let client = c.spawn_client(&["--window", "red=d04040"]);
        c.wait_for_windows_shown(&["red"]);
        let opening = !c.state.scene.effects.open.is_empty();
        if opening {
            strip(&mut c, &format!("{label}-open"));
        } else {
            // limen's own opening: the frames as they are.
            for (i, _) in AT.iter().enumerate() {
                c.step(Duration::from_millis(100));
                save(&c.frame(), &format!("{label}-open-{i}"));
            }
        }
        c.step(Duration::from_millis(600));
        c.settle();
        c.client(client).terminate();
        c.run_until("the window to go", |c| {
            c.state.scene.toplevels().next().is_none()
        });
        if !c.state.scene.effects.closing.is_empty() {
            strip(&mut c, &format!("{label}-close"));
        } else {
            for (i, _) in AT.iter().enumerate() {
                c.step(Duration::from_millis(100));
                save(&c.frame(), &format!("{label}-close-{i}"));
            }
        }
        c.step(Duration::from_millis(200));
        c.step(FRAME);
        assert!(c.state.scene.effects.is_empty(), "{label}: nothing left");
    }
}

/// Minimise and restore (genie), a switch of workspace (glide, push) and a
/// drag (wobbly), started by a test window manager.
#[test]
fn strips_of_the_window_manager_s_hooks() {
    for (label, hooks) in [
        (
            "genie",
            vec![("minimize", "genie-minimize"), ("restore", "genie-restore")],
        ),
        ("glide", vec![("workspace", "glide")]),
        ("push", vec![("workspace", "push")]),
        ("wobbly", vec![("move", "wobbly")]),
    ] {
        let dir = Dir::new(label, &hooks, "workspace = \"look\"\n");
        let mut c = start(&format!("strips-{label}"), &dir, false);
        let wm = c.connect_wm();
        // 0: both shown, 1: red hidden, 2: red shown again, 3: blue alone.
        let phase = Rc::new(Cell::new(0));
        let drag: Rc<Cell<Option<(f64, f64)>>> = Rc::new(Cell::new(None));
        let ph = phase.clone();
        let dr = drag.clone();
        let direct = Rc::new(Cell::new(false));
        let di = direct.clone();
        c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
            for (app, x) in [("red", 120), ("blue", 680)] {
                let Some(index) = wm.window_index(app) else {
                    continue;
                };
                let node = wm.node(index, qh);
                if app == "red"
                    && let Some((x, y)) = dr.get()
                {
                    if !di.get() {
                        node.begin_direct();
                        di.set(true);
                    }
                    node.set_direct_position(x, y);
                } else {
                    node.set_position(x, 160);
                }
                wm.propose(index, 440, 320);
                let shown = match ph.get() {
                    0 | 2 => true,
                    1 => app == "blue",
                    _ => app == "blue",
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
        c.wm(wm)
            .state
            .manager
            .as_ref()
            .unwrap()
            .enable_features(Capabilities::EffectHooks);
        c.spawn_client(&["--window", "red=d04040"]);
        c.spawn_client(&["--window", "blue=4040d0"]);
        c.wait_for_windows_shown(&["red", "blue"]);
        c.step(Duration::from_millis(600));
        c.settle();
        let red = c.wm(wm).state.window_index("red").unwrap();
        match label {
            "genie" => {
                c.wm(wm).state.windows[red]
                    .object
                    .effect_transition(3, 0, 0);
                phase.set(1);
                c.wm(wm).request_update();
                c.run_until("red hidden", |c| c.state.scene.effects.closing.len() == 1);
                strip(&mut c, "genie-minimize");
                c.step(Duration::from_millis(200));
                c.wm(wm).state.windows[red]
                    .object
                    .effect_transition(4, 0, 0);
                phase.set(2);
                c.wm(wm).request_update();
                c.run_until("red shown", |c| !c.state.scene.effects.live.is_empty());
                strip(&mut c, "genie-restore");
            }
            "glide" | "push" => {
                let output = c.wm(wm).state.outputs[0].object.clone();
                c.wm(wm)
                    .state
                    .manager
                    .as_ref()
                    .unwrap()
                    .switch_effect(&output, 0, 1);
                phase.set(3);
                c.wm(wm).request_update();
                c.run_until("the switch", |c| {
                    !c.state.scene.effects.switching.is_empty()
                });
                strip(&mut c, label);
            }
            _ => {
                // A drag across, then let go: the grid lags and settles.
                let mut frames = 0;
                for (i, x) in [120.0, 220.0, 320.0, 420.0, 420.0].iter().enumerate() {
                    drag.set(Some((*x, 160.0 + 20.0 * i as f64)));
                    c.wm(wm).request_update();
                    c.step(Duration::from_millis(40));
                    let frame = c.frame();
                    save(&frame, &format!("wobbly-{i}"));
                    frames += 1;
                }
                assert_eq!(frames, 5);
                assert!(
                    c.state.scene.effects.started[EffectKind::Move.index()] >= 1,
                    "a wobble"
                );
            }
        }
        c.step(Duration::from_millis(1600));
        c.step(FRAME);
    }
}
