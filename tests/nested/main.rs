//! The nested backend, limen inside limen.
//!
//! The host is a headless limen in the test process (the scenario
//! harness, with test window managers where a test needs one); the nested
//! limen is the `limen` binary with `--backend nested`, connected to the
//! host's socket, with stub clients of its own. The nested limen is looked
//! at through its debug socket. Both render on lavapipe unless
//! `LIMEN_TEST_GPU=hardware`; then both run on the GPU, the nested one on
//! the host's (its dmabuf main device). Each test prints the presentation
//! path the nested limen used. Pictures go to `target/scenarios/nested-*`.

#![allow(dead_code)]

#[path = "../lock/client.rs"]
mod client;
#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../support/mod.rs"]
mod support;
// The watchdog's own test, so that this target is shown to be watched too.
#[path = "../scenarios/watchdog.rs"]
mod watchdog;

use std::{
    cell::Cell,
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    rc::Rc,
    time::{Duration, Instant},
};

use harness::{
    ChildProcess, Compositor, LAVAPIPE_ICD, RuntimeDir, TIMEOUT, artifacts_dir, software_gpu,
};
use limen::{
    backend::TestInput, input::InputEvent, render::capture::RgbaImage, render::color::Srgb8,
};
use serde_json::Value;
use smithay::backend::input::AxisSource;
use support::{
    vram,
    wm::{Property, TestWm},
};

/// The host's background: not limen's default, so the nested window
/// stands out.
const HOST_BACKGROUND: Srgb8 = Srgb8::new(0x10, 0x40, 0x20);

const KEY_LEFTCTRL: u32 = 29;
const KEY_LEFTALT: u32 = 56;
const KEY_G: u32 = 34;
const KEY_B: u32 = 48;
const BTN_LEFT: u32 = 272;

fn limen_command(runtime_dir: &Path, host_socket: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_limen"));
    command
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env("WAYLAND_DISPLAY", host_socket)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("LIMEN_SOCKET")
        .env(
            "RUST_LOG",
            std::env::var("LIMEN_NESTED_LOG").unwrap_or_else(|_| "warn".into()),
        );
    if software_gpu() {
        command.env("VK_ICD_FILENAMES", LAVAPIPE_ICD);
    }
    command
}

/// One request to a debug socket. The host keeps running while the reply
/// is awaited: the nested limen may be waiting for the host (a round trip
/// of the Vulkan driver's WSI when the swapchain is made again).
fn debug_request(c: &mut Compositor, path: &Path, line: &str) -> Value {
    let mut stream = UnixStream::connect(path)
        .unwrap_or_else(|e| panic!("connecting to {}: {e}", path.display()));
    writeln!(stream, "{line}").unwrap();
    stream.set_nonblocking(true).unwrap();
    let mut reader = BufReader::new(&stream);
    let mut reply = String::new();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        match reader.read_line(&mut reply) {
            Ok(_) if reply.ends_with('\n') => break,
            Ok(0) => panic!("{line}: the debug socket closed"),
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(e) => panic!("{line}: {e}"),
        }
        assert!(Instant::now() < deadline, "{line}: no reply");
        c.dispatch(Duration::from_millis(2));
    }
    let value: Value = serde_json::from_str(&reply).expect("a JSON reply");
    assert_eq!(value["ok"], true, "{line}: {value}");
    value
}

/// A nested limen and where to reach it.
struct Nested {
    /// Index among the host's child processes.
    index: usize,
    socket: String,
    debug: PathBuf,
    wm_socket: PathBuf,
    runtime_dir: PathBuf,
}

impl Nested {
    /// Starts `limen --backend nested` inside the host `c` and waits until
    /// it serves clients. A nested limen that cannot open its GPU device
    /// because other processes fill the video memory is started again,
    /// for up to `vram::PATIENCE` (the compositor itself never retries).
    fn start(c: &mut Compositor, name: &str, args: &[&str]) -> Self {
        let socket = format!("nested-{name}");
        let runtime_dir = c.runtime_dir().to_path_buf();
        let debug = runtime_dir.join(format!("nested-{name}-debug"));
        let ready = format!("WAYLAND_DISPLAY={socket}");
        let started = Instant::now();
        let mut pause = Duration::from_millis(500);
        let index = loop {
            let mut command = limen_command(&runtime_dir, &c.state.socket_name);
            command
                .args(["--backend", "nested", "--socket", &socket, "--debug-socket"])
                .arg(&debug)
                .args(args);
            let index = c.spawn_process_echoing_stderr(command);
            c.run_until("the nested limen to start", |c| {
                c.client(index).has_line(&ready) || c.client(index).try_wait().is_some()
            });
            if c.client(index).has_line(&ready) {
                break index;
            }
            let stderr = c.client(index).stderr();
            assert!(
                vram::is_out_of_memory(&stderr) && started.elapsed() + pause < vram::PATIENCE,
                "the nested limen exited{}: {:?}\n{stderr}",
                if vram::is_out_of_memory(&stderr) {
                    " (OUT OF VIDEO MEMORY: other processes hold the GPU's memory)"
                } else {
                    ""
                },
                c.client(index).lines()
            );
            eprintln!("the nested limen is out of video memory; starting it again in {pause:?}");
            c.run_for(pause);
            pause = (pause * 2).min(Duration::from_secs(8));
        };
        let wm_socket = runtime_dir.join(format!("{socket}-wm"));
        Self {
            index,
            socket,
            debug,
            wm_socket,
            runtime_dir,
        }
    }

    fn state(&self, c: &mut Compositor) -> Value {
        debug_request(c, &self.debug, "state")
    }

    /// The nested limen's screenshot, written into the private runtime
    /// directory (two runs of the same build must not share the file) and
    /// copied to `target/scenarios/<label>.png` for people.
    fn screenshot(&self, c: &mut Compositor, label: &str) -> RgbaImage {
        let path = self.runtime_dir.join(format!("{label}.png"));
        debug_request(c, &self.debug, &format!("screenshot {}", path.display()));
        let image = RgbaImage::load_png(&path).expect("loading the nested screenshot");
        let _ = image.save_png(&artifacts_dir().join(format!("{label}.png")));
        image
    }

    /// Starts a stub client inside the nested session.
    fn spawn_client(&self, c: &mut Compositor, args: &[&str]) -> usize {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stub-client"));
        command
            .args(args)
            .env("XDG_RUNTIME_DIR", &self.runtime_dir)
            .env("WAYLAND_DISPLAY", &self.socket)
            .env_remove("WAYLAND_SOCKET");
        c.spawn_process(command)
    }

    /// Connects a test window manager to the nested limen; it is pumped
    /// with the host's. Returns its index for `Compositor::wm`.
    fn connect_wm(&self, c: &mut Compositor) -> usize {
        let wm = TestWm::connect(&self.wm_socket).expect("connecting to the nested limen");
        c.wms.push(Some(wm));
        let index = c.wms.len() - 1;
        c.run_until("the nested window manager to bind", |c| {
            c.wm(index).is_bound()
        });
        index
    }

    /// The presentation path, as the nested limen reports it.
    fn present_path(&self, c: &mut Compositor) -> String {
        let state = self.state(c);
        let present = &state["backend"]["present"];
        eprintln!(
            "nested limen on {}: presents through {} ({})",
            state["backend"]["adapter"], present["path"], present
        );
        present["path"].as_str().unwrap_or_default().to_string()
    }
}

/// Waits until the nested limen has settled and `ready` holds for its
/// state.
fn wait_nested(
    c: &mut Compositor,
    n: &Nested,
    what: &str,
    ready: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        c.dispatch(Duration::from_millis(10));
        let state = n.state(c);
        if state["settled"] == true && ready(&state) {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {state}"
        );
    }
}

fn visible_windows(state: &Value) -> Vec<&Value> {
    state["windows"]
        .as_array()
        .map(|w| w.iter().filter(|w| w["visible"] == true).collect())
        .unwrap_or_default()
}

fn wait_for_line(c: &mut Compositor, client: usize, line: &str) {
    c.run_until(&format!("the line {line:?}"), |c| {
        c.client(client).has_line(line)
    });
}

/// The part of `image` at `rect`.
fn crop(image: &RgbaImage, rect: (u32, u32, u32, u32)) -> RgbaImage {
    let (x0, y0, w, h) = rect;
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for y in y0..y0 + h {
        let start = ((y * image.width + x0) * 4) as usize;
        pixels.extend_from_slice(&image.pixels[start..start + (w * 4) as usize]);
    }
    RgbaImage {
        width: w,
        height: h,
        pixels,
    }
}

/// Pixels whose colour differs by more than `tolerance` in a channel.
fn differing(a: &RgbaImage, b: &RgbaImage, tolerance: u8) -> usize {
    assert_eq!((a.width, a.height), (b.width, b.height), "sizes differ");
    a.pixels
        .as_chunks::<4>()
        .0
        .iter()
        .zip(b.pixels.as_chunks::<4>().0)
        .filter(|(p, q)| {
            p[..3]
                .iter()
                .zip(&q[..3])
                .any(|(x, y)| x.abs_diff(*y) > tolerance)
        })
        .count()
}

/// Waits until the host's frame shows the nested limen's last frame where
/// the host draws its window, pixel for pixel (within 1); fails with both
/// pictures saved (`target/scenarios/<test>-<stage>-host.png` and
/// `-nested.png`).
fn assert_host_shows_nested_frame(c: &mut Compositor, n: &Nested, test: &str, stage: &str) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        c.dispatch(Duration::from_millis(10));
        if !c.state.frame_is_current() || n.state(c)["settled"] != true {
            continue;
        }
        let nested = n.screenshot(c, &format!("{test}-{stage}-nested"));
        let geometry = c.window_geometry("limen");
        let host = c.frame();
        let rect = (
            geometry.loc.x as u32,
            geometry.loc.y as u32,
            geometry.size.w as u32,
            geometry.size.h as u32,
        );
        let same_size = (rect.2, rect.3) == (nested.width, nested.height);
        let off = if same_size {
            differing(&crop(&host, rect), &nested, 1)
        } else {
            usize::MAX
        };
        if off == 0 {
            c.save(&host, &format!("{stage}-host"));
            return;
        }
        if Instant::now() >= deadline {
            c.save(&host, &format!("{stage}-host"));
            panic!(
                "the host does not show the nested frame: window {rect:?}, nested frame {}x{}, \
                 {off} pixels differ",
                nested.width, nested.height
            );
        }
    }
}

fn host(name: &str) -> Compositor {
    Compositor::start_with(name, |o| {
        o.fallback_placement = true;
        o.background = HOST_BACKGROUND;
    })
}

/// Glass over a test picture in the nested session.
const SCENE: &[&str] = &[
    "--window",
    "picture=000000",
    "--pattern",
    "showcase",
    "--window",
    "glass=00000000",
    "--pattern",
    "stripes",
    "--window",
    "panel=00000000",
    "--material",
    "inset=24;radius=20;blur=10;refraction=8,16;tint=ffffff,0.1;rim=0.5,1.5",
];

fn frame_reaches_the_host(name: &str, present: &[&str], expected_path: &str) {
    let mut c = host(name);
    let mut args = vec!["--fallback-placement"];
    args.extend_from_slice(present);
    let n = Nested::start(&mut c, name, &args);
    n.spawn_client(&mut c, SCENE);
    wait_nested(&mut c, &n, "three windows", |s| {
        visible_windows(s).len() == 3
    });
    c.wait_for_windows(&["limen"]);
    assert_eq!(n.present_path(&mut c), expected_path);
    assert_host_shows_nested_frame(&mut c, &n, name, "settled");
}

/// The host shows what the nested limen renders, pixel for pixel: the
/// default presentation path (Vulkan WSI on lavapipe and on the GPU).
#[test]
fn nested_frame_reaches_the_host() {
    frame_reaches_the_host("nested-frame", &[], "wsi");
}

/// The same through the wl_shm fallback.
#[test]
fn nested_frame_reaches_the_host_through_shm() {
    frame_reaches_the_host("nested-frame-shm", &["--nested-present", "shm"], "shm");
}

/// The host's window manager resizes the window: the nested output takes
/// the new size as its mode and its windows are laid out again; the host
/// shows the new frame.
#[test]
fn host_resize_is_a_new_output_mode() {
    let mut c = host("nested-resize");
    let wm = c.connect_wm();
    let rect = Rc::new(Cell::new((0, 0, 800, 600)));
    let policy_rect = Rc::clone(&rect);
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("limen", qh, policy_rect.get());
    }));
    let n = Nested::start(&mut c, "resize", &["--fallback-placement"]);
    n.spawn_client(
        &mut c,
        &["--window", "left=ff0000", "--window", "right=0000ff"],
    );
    let before = wait_nested(&mut c, &n, "two windows at 800x600", |s| {
        s["output"]["rect"] == serde_json::json!([0, 0, 800, 600]) && visible_windows(s).len() == 2
    });
    n.present_path(&mut c);
    assert_host_shows_nested_frame(&mut c, &n, "nested-resize", "before");

    rect.set((40, 20, 1000, 500));
    c.wm(wm).request_update();
    let after = wait_nested(&mut c, &n, "the new size", |s| {
        s["output"]["rect"] == serde_json::json!([0, 0, 1000, 500])
            && visible_windows(s).iter().all(|w| {
                let r = w["rect"].as_array().unwrap();
                let bottom = r[1].as_f64().unwrap() + r[3].as_f64().unwrap();
                let right = r[0].as_f64().unwrap() + r[2].as_f64().unwrap();
                bottom <= 500.0 && right <= 1000.0 && w["content"][1].as_i64().unwrap() < 500
            })
    });
    assert_eq!(
        after["output"]["usable_area"],
        serde_json::json!([0, 0, 1000, 500])
    );
    assert_eq!(
        after["backend"]["buffer_size"],
        serde_json::json!([1000, 500])
    );
    // Laid out again: every window got a new size.
    for (old, new) in visible_windows(&before).iter().zip(visible_windows(&after)) {
        assert_ne!(old["content"], new["content"], "{old} / {new}");
    }
    c.run_until("the host to show the new size", |c| {
        c.window_geometry("limen").size == (1000, 500).into()
    });
    assert_host_shows_nested_frame(&mut c, &n, "nested-resize", "after");
}

/// Keys, buttons, motion and scrolling injected into the host reach a
/// client inside the nested session; the grab key never does, and shows
/// in the title.
#[test]
fn host_input_reaches_a_nested_client() {
    let mut c = host("nested-input");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("limen", qh, (0, 0, 800, 600));
        if let Some(index) = wm.window_index("limen") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    let n = Nested::start(&mut c, "input", &[]);
    let nested_wm = n.connect_wm(&mut c);
    c.wm(nested_wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("target", qh, (100, 100, 400, 300));
        if let Some(index) = wm.window_index("target") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    let client = n.spawn_client(&mut c, &["--window", "target=00ff00"]);
    wait_for_line(&mut c, client, "keyboard-enter target");
    wait_nested(&mut c, &n, "the target window", |s| {
        visible_windows(s).len() == 1
    });
    n.present_path(&mut c);

    c.state.tap(KEY_B);
    wait_for_line(&mut c, client, &format!("key target {KEY_B} released"));
    assert!(
        c.client(client)
            .has_line(&format!("key target {KEY_B} pressed"))
    );

    // Host (150, 160) is nested (150, 160): the target's (50, 60).
    c.state.pointer_to(150.0, 160.0);
    wait_for_line(&mut c, client, "pointer-enter target 50 60");
    c.state.pointer_to(250.5, 200.0);
    wait_for_line(&mut c, client, "pointer-motion target 150.5 100");
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    wait_for_line(
        &mut c,
        client,
        &format!("button target {BTN_LEFT} released"),
    );
    assert!(
        c.client(client)
            .has_line(&format!("button target {BTN_LEFT} pressed"))
    );
    c.state.inject(InputEvent::PointerAxis {
        source: AxisSource::Wheel,
        horizontal: 0.0,
        vertical: 15.0,
        v120: (None, Some(120)),
        stop: false,
    });
    wait_for_line(&mut c, client, "axis target vertical 15 v120 120");
    let state = n.state(&mut c);
    assert_eq!(state["pointer"], serde_json::json!([250.5, 200.0]));

    // Ctrl+Alt+G: the grab. limen as host offers shortcut inhibition and
    // pointer constraints; once the inhibitor is active the title says the
    // grab is complete.
    let title = |c: &Compositor| {
        c.state
            .scene
            .toplevels()
            .find(|n| n.app_id().as_deref() == Some("limen"))
            .and_then(|n| n.title())
            .unwrap_or_default()
    };
    c.state.key(KEY_LEFTCTRL, true);
    c.state.key(KEY_LEFTALT, true);
    c.state.tap(KEY_G);
    c.state.key(KEY_LEFTALT, false);
    c.state.key(KEY_LEFTCTRL, false);
    c.run_until("the grab in the title", |c| {
        title(c) == "limen [input grabbed: Ctrl+Alt+G releases]"
    });
    assert_eq!(n.state(&mut c)["backend"]["grab"]["on"], true);
    c.state.key(KEY_LEFTCTRL, true);
    c.state.key(KEY_LEFTALT, true);
    c.state.tap(KEY_G);
    c.state.key(KEY_LEFTALT, false);
    c.state.key(KEY_LEFTCTRL, false);
    c.run_until("the grab to end", |c| title(c) == "limen");
    wait_for_line(
        &mut c,
        client,
        &format!("key target {KEY_LEFTCTRL} released"),
    );
    let lines = c.client(client).lines();
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with(&format!("key target {KEY_G} "))),
        "the grab key reached the client: {lines:?}"
    );
    assert!(lines.contains(&format!("key target {KEY_LEFTALT} pressed")));
}

/// The host closes the window: the nested limen stops cleanly and takes
/// its sockets with it.
#[test]
fn nested_limen_stops_when_the_window_is_closed() {
    let mut c = host("nested-close");
    let n = Nested::start(&mut c, "close", &["--fallback-placement"]);
    let client = n.spawn_client(&mut c, &["--window", "red=ff0000"]);
    wait_nested(&mut c, &n, "a window", |s| visible_windows(s).len() == 1);
    c.wait_for_windows(&["limen"]);

    let id = c.window_id("limen");
    c.state.close_toplevel(id);
    let mut status = None;
    c.run_until("the nested limen to exit", |c| {
        status = c.client(n.index).try_wait();
        status.is_some()
    });
    let status = status.unwrap();
    assert!(status.success(), "the nested limen exited with {status}");
    assert!(
        !n.runtime_dir.join(&n.socket).exists(),
        "its socket is left"
    );
    assert!(!n.debug.exists(), "its debug socket is left");
    // Its client noticed.
    c.run_until("the nested client to exit", |c| {
        c.client(client).try_wait().is_some()
    });
    c.run_until("the host to forget the window", |c| {
        c.state.scene.toplevels().next().is_none()
    });
}

/// The host dies (SIGKILL): the nested limen notices, says so and stops
/// with an error, its sockets removed.
#[test]
fn nested_limen_stops_when_the_host_dies() {
    let runtime_dir = RuntimeDir::new("nested-host-dies");
    let mut host_command = limen_command(runtime_dir.path(), "");
    host_command.env_remove("WAYLAND_DISPLAY").args([
        "--backend",
        "headless",
        "--socket",
        "host",
        "--fallback-placement",
    ]);
    let mut host = ChildProcess::spawn(host_command);
    let deadline = Instant::now() + TIMEOUT;
    while !host.has_line("WAYLAND_DISPLAY=host") {
        assert!(Instant::now() < deadline, "the host did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let stderr_path = runtime_dir.path().join("nested.err");
    let mut nested_command = limen_command(runtime_dir.path(), "host");
    nested_command
        .args([
            "--backend",
            "nested",
            "--socket",
            "nested",
            "--fallback-placement",
        ])
        .stderr(Stdio::from(std::fs::File::create(&stderr_path).unwrap()));
    let mut nested = ChildProcess::spawn(nested_command);
    while !nested.has_line("WAYLAND_DISPLAY=nested") {
        assert!(
            nested.try_wait().is_none(),
            "the nested limen exited: {}",
            std::fs::read_to_string(&stderr_path).unwrap_or_default()
        );
        assert!(Instant::now() < deadline, "the nested limen did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));

    let _ = rustix::process::kill_process(host.pid(), rustix::process::Signal::KILL);
    host.wait(TIMEOUT);
    let status = nested.wait(TIMEOUT);
    let stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    assert!(!status.success(), "the nested limen exited with {status}");
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("lost the connection to the host compositor"),
        "{stderr}"
    );
    assert!(
        !runtime_dir.path().join("nested").exists(),
        "the nested socket is left"
    );
}

/// Frame pacing: nothing changes, nothing is drawn or committed; an
/// animation is drawn at the host's pace (its frame callbacks), not
/// faster; a window the host hides gets (almost) no frames.
#[test]
fn frames_follow_the_host() {
    let mut c = host("nested-pacing");
    let host_wm = c.connect_wm();
    let hidden = Rc::new(Cell::new(false));
    let policy_hidden = Rc::clone(&hidden);
    c.wm(host_wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("limen", qh, (0, 0, 800, 600));
        if let Some(index) = wm.window_index("limen") {
            let node = wm.node(index, qh);
            if policy_hidden.get() {
                node.hide();
            } else {
                node.show();
            }
        }
    }));
    let n = Nested::start(&mut c, "pacing", &[]);
    let nested_wm = n.connect_wm(&mut c);
    let target = Rc::new(Cell::new((0, 0)));
    let policy_target = Rc::clone(&target);
    c.wm(nested_wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("mover") else {
            return;
        };
        let fresh = wm.windows[index].node.is_none();
        let node = wm.node(index, qh);
        if fresh {
            wm.windows[index].object.propose_size(200, 150);
        } else {
            // A linear motion of a second and a half.
            node.set_motion_timed(Property::Position, 1500, 0.0, 0.0, 1.0, 1.0);
        }
        let (x, y) = policy_target.get();
        node.set_position(x, y);
    }));
    n.spawn_client(&mut c, &["--window", "mover=ff8000"]);
    let settled = wait_nested(&mut c, &n, "the window", |s| visible_windows(s).len() == 1);
    n.present_path(&mut c);

    // Idle: no frames anywhere.
    let frames = |s: &Value| s["frames"].as_u64().unwrap();
    let presented = |s: &Value| s["backend"]["presented"].as_u64().unwrap();
    c.run_for(Duration::from_millis(300));
    let idle_start = n.state(&mut c);
    let host_start = c.state.stats.rendered;
    c.run_for(Duration::from_millis(700));
    let idle_end = n.state(&mut c);
    assert_eq!(
        frames(&idle_end),
        frames(&idle_start),
        "frames drawn while idle"
    );
    assert_eq!(
        presented(&idle_end),
        presented(&idle_start),
        "frames presented while idle"
    );
    assert_eq!(
        c.state.stats.rendered, host_start,
        "the host drew while nothing changed"
    );
    let _ = settled;

    // An animation: frames at the host's pace.
    let animate = |c: &mut Compositor, to: (i32, i32)| -> (u64, Duration) {
        let before = n.state(c);
        let start = Instant::now();
        target.set(to);
        c.wm(nested_wm).request_update();
        let after = wait_nested(c, &n, "the motion to end", |s| {
            s["windows"][0]["target"] == serde_json::json!([f64::from(to.0), f64::from(to.1)])
                && s["windows"][0]["moving"] == false
        });
        (frames(&after) - frames(&before), start.elapsed())
    };
    let (drawn, took) = animate(&mut c, (400, 300));
    let host_refresh_hz = 60.0;
    eprintln!("visible: {drawn} frames in {took:?}");
    assert!(
        drawn >= 10,
        "the motion drew only {drawn} frames in {took:?}"
    );
    assert!(
        drawn as f64 <= took.as_secs_f64() * host_refresh_hz * 1.1 + 3.0,
        "{drawn} frames in {took:?}: faster than the host's refresh"
    );

    // Hidden on the host: its frame callbacks come at most about once a
    // second, and so do frames.
    hidden.set(true);
    c.wm(host_wm).request_update();
    c.run_until("the host to hide the window", |c| {
        c.state.scene.toplevels().all(|n| !n.is_visible())
    });
    c.run_for(Duration::from_millis(1100));
    let before = n.state(&mut c);
    let start = Instant::now();
    target.set((0, 0));
    c.wm(nested_wm).request_update();
    c.run_for(Duration::from_millis(2000));
    let after = n.state(&mut c);
    let drawn = frames(&after) - frames(&before);
    eprintln!("hidden: {drawn} frames in {:?}", start.elapsed());
    assert!(
        drawn <= 5,
        "{drawn} frames drawn for a hidden window in 2 s"
    );

    // Shown again: frames resume and the motion ends.
    hidden.set(false);
    c.wm(host_wm).request_update();
    wait_nested(&mut c, &n, "the motion to end after showing", |s| {
        s["windows"][0]["moving"] == false && s["windows"][0]["rect"][0] == 0.0
    });
}

/// Under niri (run nested in the host limen): Ctrl+Alt+G makes niri
/// inhibit its shortcuts and confine the pointer, so that a niri binding
/// (here Alt+B; niri's Mod is Alt when it runs in a window) reaches the
/// nested session instead; Ctrl+Alt+G again gives the binding back to
/// niri. Needs `niri` on PATH; run with
/// `cargo test --test nested -- --ignored niri`.
#[test]
#[ignore = "needs niri; run by hand"]
fn grab_under_niri() {
    let Ok(niri) = which("niri") else {
        eprintln!("no niri on PATH; skipped");
        return;
    };
    let mut c = host("nested-niri");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("niri", qh, (0, 0, 1200, 800));
        if let Some(index) = wm.window_index("niri") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    let runtime_dir = c.runtime_dir().to_path_buf();
    let home = runtime_dir.join("home");
    let marker = runtime_dir.join("niri-binding-ran");
    std::fs::create_dir_all(home.join(".config/niri")).unwrap();
    std::fs::write(
        home.join(".config/niri/config.kdl"),
        format!(
            "output \"winit\" {{ scale 1.5; }}\nprefer-no-csd\nhotkey-overlay {{ skip-at-startup; }}\n\
             animations {{ off; }}\nbinds {{\n    Mod+B {{ spawn \"touch\" \"{}\"; }}\n}}\n",
            marker.display()
        ),
    )
    .unwrap();
    let mut command = Command::new(niri);
    command
        .env("XDG_RUNTIME_DIR", &runtime_dir)
        .env("WAYLAND_DISPLAY", &c.state.socket_name)
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("NIRI_SOCKET")
        .env_remove("DISPLAY")
        .env("RUST_LOG", "error")
        .stderr(Stdio::null());
    if software_gpu() {
        command
            .env("VK_ICD_FILENAMES", LAVAPIPE_ICD)
            .env("LIBGL_ALWAYS_SOFTWARE", "1");
    }
    c.spawn_process(command);
    let niri_socket = runtime_dir.join("wayland-1");
    c.run_until("niri to start", |_| niri_socket.exists());
    c.wait_for_windows(&["niri"]);

    // The nested limen inside niri.
    let socket = "nested-niri".to_string();
    let debug = runtime_dir.join("nested-niri-debug");
    let mut command = limen_command(&runtime_dir, "wayland-1");
    command
        .args(["--backend", "nested", "--socket", &socket, "--debug-socket"])
        .arg(&debug);
    let index = c.spawn_process(command);
    let ready = format!("WAYLAND_DISPLAY={socket}");
    c.run_until("the nested limen to start", |c| {
        c.client(index).has_line(&ready)
    });
    let n = Nested {
        index,
        wm_socket: runtime_dir.join(format!("{socket}-wm")),
        socket,
        debug,
        runtime_dir: runtime_dir.clone(),
    };
    let nested_wm = n.connect_wm(&mut c);
    c.wm(nested_wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("target", qh, (0, 0, 300, 200));
        if let Some(index) = wm.window_index("target") {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    let client = n.spawn_client(&mut c, &["--window", "target=00ff00"]);
    wait_for_line(&mut c, client, "keyboard-enter target");
    let state = wait_nested(&mut c, &n, "the target window", |s| {
        visible_windows(s).len() == 1
    });
    eprintln!("under niri: {}", state["backend"]);
    assert_eq!(state["output"]["scale"], 1.5);

    let alt_b = |c: &mut Compositor| {
        c.state.key(KEY_LEFTALT, true);
        c.state.tap(KEY_B);
        c.state.key(KEY_LEFTALT, false);
    };
    let ctrl_alt_g = |c: &mut Compositor| {
        c.state.key(KEY_LEFTCTRL, true);
        c.state.key(KEY_LEFTALT, true);
        c.state.tap(KEY_G);
        c.state.key(KEY_LEFTALT, false);
        c.state.key(KEY_LEFTCTRL, false);
    };
    // Not grabbed: niri takes Alt+B.
    alt_b(&mut c);
    c.run_until("niri's binding", |_| marker.exists());
    std::fs::remove_file(&marker).unwrap();

    // Grabbed: Alt+B reaches the client; niri confines the pointer once
    // it is over the window.
    ctrl_alt_g(&mut c);
    let grabbed = wait_nested(&mut c, &n, "niri to inhibit its shortcuts", |s| {
        s["backend"]["grab"]["shortcuts_inhibited"] == true
    });
    eprintln!("grabbed: {}", grabbed["backend"]["grab"]);
    c.state.pointer_to(300.0, 300.0);
    c.state.pointer_to(310.0, 300.0);
    wait_nested(&mut c, &n, "niri to confine the pointer", |s| {
        s["backend"]["grab"]["pointer_confined"] == true
    });
    alt_b(&mut c);
    wait_for_line(&mut c, client, &format!("key target {KEY_B} released"));
    c.run_for(Duration::from_millis(300));
    assert!(!marker.exists(), "niri ran its binding while grabbed");

    // Released: niri has its binding back.
    ctrl_alt_g(&mut c);
    wait_nested(&mut c, &n, "the grab to end", |s| {
        s["backend"]["grab"]["on"] == false
    });
    alt_b(&mut c);
    c.run_until("niri's binding again", |_| marker.exists());
}

fn which(program: &str) -> Result<PathBuf, ()> {
    std::env::var_os("PATH")
        .and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(program))
                .find(|path| path.is_file())
        })
        .ok_or(())
}

/// A pixel the nested session could have drawn: its background
/// (0x20, 0x28, 0x38) and the red window both have red in them; the lock
/// is blue on black.
fn is_session_pixel(p: &[u8]) -> bool {
    p[0] > 12 || p[1] > 12
}

fn session_pixels(image: &RgbaImage) -> usize {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| is_session_pixel(&p[..]))
        .count()
}

/// The session lock inside a nested limen: `locked` comes only after the
/// host has shown a locked frame; from the first host frame that shows the
/// lock until the unlock, no host frame shows a session pixel where the
/// window is, and no frame the nested limen renders while locked has one;
/// the host shows the lock surface, then the session again after the
/// unlock.
#[test]
fn session_lock_inside_a_nested_limen() {
    let mut c = host("nested-lock");
    c.state.record_lock_frames();
    let n = Nested::start(&mut c, "lock", &["--fallback-placement"]);
    n.spawn_client(&mut c, &["--window", "red=ff0000"]);
    wait_nested(&mut c, &n, "the window", |s| visible_windows(s).len() == 1);
    c.wait_for_windows(&["limen"]);
    n.present_path(&mut c);
    assert_host_shows_nested_frame(&mut c, &n, "nested-lock", "session");
    debug_request(&mut c, &n.debug, "record-frames");
    let geometry = c.window_geometry("limen");
    let rect = (
        geometry.loc.x as u32,
        geometry.loc.y as u32,
        geometry.size.w as u32,
        geometry.size.h as u32,
    );
    let host_frames_before = c.state.session_lock.frames.as_ref().unwrap().len();

    let socket = n.runtime_dir.join(&n.socket);
    let mut lock = client::LockClient::connect_to(&mut c, &socket);
    lock.lock();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(0xff_00_00_c0);
    lock.run_until(&mut c, "locked", |s, _| s.locked);

    // When `locked` arrives, the host has already drawn a frame with the
    // window locked.
    let clean_at = |c: &Compositor| {
        c.state.session_lock.frames.as_ref().unwrap()[host_frames_before..]
            .iter()
            .position(|f| session_pixels(&crop(&f.image, rect)) == 0)
            .map(|i| i + host_frames_before)
    };
    let first_clean = clean_at(&c).expect("`locked` came before the host showed a locked frame");

    let size = [rect.2, rect.3];
    lock.run_until(&mut c, "the lock surface on the host", |_, c| {
        let state = n.state(c);
        state["settled"] == true
            && state["lock"]["surfaces"][0]["size"] == serde_json::json!(size)
            && c.state.frame_is_current()
            && {
                let host = c.frame();
                let window = crop(&host, rect);
                session_pixels(&window) == 0
                    && differing(
                        &window,
                        &RgbaImage {
                            width: window.width,
                            height: window.height,
                            pixels: [0u8, 0, 0xc0, 0xff]
                                .repeat((window.width * window.height) as usize),
                        },
                        2,
                    ) == 0
            }
    });
    let host = c.frame();
    c.save(&host, "locked-host");

    // Every host frame since the first locked one: nothing of the session.
    for (i, frame) in c.state.session_lock.frames.as_ref().unwrap()[first_clean..]
        .iter()
        .enumerate()
    {
        let leaked = session_pixels(&crop(&frame.image, rect));
        if leaked > 0 {
            let path = c.save(&frame.image, &format!("leak-host-{i}"));
            panic!(
                "host frame {} shows {leaked} session pixels ({})",
                first_clean + i,
                path.display()
            );
        }
    }
    // Every frame the nested limen rendered while locked: nothing of it.
    let dir = artifacts_dir().join("nested-lock-frames");
    let _ = std::fs::remove_dir_all(&dir);
    let recorded = debug_request(
        &mut c,
        &n.debug,
        &format!("recorded-frames {}", dir.display()),
    );
    let frames = recorded["frames"].as_array().unwrap();
    let locked: Vec<&Value> = frames.iter().filter(|f| f["locked"] == true).collect();
    assert!(
        locked.len() >= 2,
        "only {} nested frames while locked",
        locked.len()
    );
    for f in &locked {
        let image = RgbaImage::load_png(Path::new(f["path"].as_str().unwrap())).unwrap();
        assert_eq!(
            session_pixels(&image),
            0,
            "nested frame {f} shows the session"
        );
    }
    // The first locked frame was made before `locked` was sent.
    assert_eq!(locked[0]["confirmed"], false);

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    wait_nested(&mut c, &n, "the unlock", |s| s["lock"]["locked"] == false);
    assert_host_shows_nested_frame(&mut c, &n, "nested-lock", "unlocked");
    assert!(session_pixels(&crop(&c.frame(), rect)) > 1000);
}

/// Whether a host pixel is one of the nested session's colours: the red
/// window or the nested background.
fn is_session_colour(p: &[u8]) -> bool {
    let near = |c: [u8; 3]| p[..3].iter().zip(c).all(|(a, b)| a.abs_diff(b) <= 3);
    near([255, 0, 0]) || near([0x20, 0x28, 0x38])
}

/// A lock that starts while the host hides the window (without saying it
/// is suspended): `locked` waits until the host shows the window and
/// presents a locked frame, and the first host frame that shows the
/// window again already shows the lock, not the session it had before.
#[test]
fn nested_lock_waits_for_the_host_to_show_it() {
    let mut c = host("nested-lock-hidden");
    let host_wm = c.connect_wm();
    let hidden = Rc::new(Cell::new(false));
    let policy_hidden = Rc::clone(&hidden);
    c.wm(host_wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("limen", qh, (0, 0, 640, 480));
        if let Some(index) = wm.window_index("limen") {
            let node = wm.node(index, qh);
            if policy_hidden.get() {
                node.hide();
            } else {
                node.show();
            }
        }
    }));
    c.state.record_lock_frames();
    let n = Nested::start(&mut c, "lock-hidden", &["--fallback-placement"]);
    n.spawn_client(&mut c, &["--window", "red=ff0000"]);
    wait_nested(&mut c, &n, "the window", |s| visible_windows(s).len() == 1);
    c.wait_for_windows(&["limen"]);
    n.present_path(&mut c);
    assert_host_shows_nested_frame(&mut c, &n, "nested-lock-hidden", "session");
    let rect = (0, 0, 640, 480);

    hidden.set(true);
    c.wm(host_wm).request_update();
    c.run_until("the host to hide the window", |c| {
        c.state.scene.toplevels().all(|n| !n.is_visible()) && c.state.frame_is_current()
    });
    let hidden_from = c.state.session_lock.frames.as_ref().unwrap().len();

    let socket = n.runtime_dir.join(&n.socket);
    let mut lock = client::LockClient::connect_to(&mut c, &socket);
    lock.lock();
    lock.make_surfaces();
    lock.roundtrip(&mut c).unwrap();
    lock.draw(0xff_00_00_c0);
    let deadline = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < deadline {
        lock.pump(&mut c).unwrap();
    }
    assert!(
        !lock.state.locked,
        "`locked` came while the host showed nothing of the lock"
    );
    assert_eq!(n.state(&mut c)["lock"]["confirmed"], false);

    hidden.set(false);
    c.wm(host_wm).request_update();
    lock.run_until(&mut c, "locked once shown", |s, _| s.locked);
    lock.run_until(&mut c, "the lock on the host", |_, c| {
        c.state.frame_is_current() && {
            let window = crop(&c.frame(), rect);
            session_pixels(&window) == 0 && window.pixels[..3] == [0, 0, 0xc0]
        }
    });
    c.save(&c.frame(), "locked-host");

    // Every host frame since the window was hidden: the session's colours
    // never where the window is (hidden, the host's background is there;
    // shown again, the lock).
    let frames = c.state.session_lock.frames.as_ref().unwrap();
    for (i, frame) in frames[hidden_from..].iter().enumerate() {
        let window = crop(&frame.image, rect);
        let leaked = window
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|p| is_session_colour(&p[..]))
            .count();
        if leaked > 0 {
            let path = c.save(&frame.image, &format!("leak-host-{i}"));
            panic!(
                "host frame {} shows {leaked} pixels of the nested session ({})",
                hidden_from + i,
                path.display()
            );
        }
    }

    lock.unlock();
    lock.roundtrip(&mut c).unwrap();
    wait_nested(&mut c, &n, "the unlock", |s| s["lock"]["locked"] == false);
    assert_host_shows_nested_frame(&mut c, &n, "nested-lock-hidden", "unlocked");
}
