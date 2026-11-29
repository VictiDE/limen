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
    wm::{Property, TestWm, WmState},
};
use wayland_client::QueueHandle;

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
        // Any GPU error ends the process (`render::errors`).
        .env("LIMEN_GPU_ERRORS_FATAL", "1")
        // The debug socket's test hooks (a lost device).
        .env("LIMEN_TEST_HOOKS", "1")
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

/// A lost GPU device inside a nested limen (`crate::gpu_loss`,
/// `docs/gpu-errors.md`): a new device takes over, the window's
/// presentation path is made again on it (a new Vulkan surface and
/// swapchain, or the shm buffers with a new staging buffer), and the host
/// shows the nested frame again, pixel for pixel; the clients never notice.
fn lost_device_is_replaced(name: &str, present: &[&str], expected_path: &str, when: &str) {
    let mut c = host(name);
    let mut args = vec!["--fallback-placement"];
    args.extend_from_slice(present);
    let n = Nested::start(&mut c, name, &args);
    let client = n.spawn_client(&mut c, SCENE);
    wait_nested(&mut c, &n, "three windows", |s| {
        visible_windows(s).len() == 3
    });
    c.wait_for_windows(&["limen"]);
    assert_eq!(n.present_path(&mut c), expected_path);
    assert_host_shows_nested_frame(&mut c, &n, name, "before");
    let before = n.state(&mut c);
    let device = before["gpu"]["device"].clone();

    debug_request(&mut c, &n.debug, &format!("test-lose-gpu {when}"));
    let after = wait_nested(&mut c, &n, "a new GPU device", |s| {
        s["gpu"]["recoveries"].as_u64() >= Some(1) && s["gpu"]["lost"] == false
    });
    assert_ne!(after["gpu"]["device"], device, "the same device");
    assert_eq!(after["gpu"]["given_up"], false);
    assert_eq!(n.present_path(&mut c), expected_path);
    // The nested frame on the new device reaches the host.
    assert_host_shows_nested_frame(&mut c, &n, name, "after");
    let rendered = after["gpu"]["rendered"].as_u64().unwrap();
    assert!(
        n.state(&mut c)["gpu"]["rendered"].as_u64().unwrap() >= rendered,
        "nothing drawn on the new device"
    );
    // The client is still there, its windows shown.
    assert!(c.client(client).try_wait().is_none(), "the client went");
    assert_eq!(visible_windows(&n.state(&mut c)).len(), 3);
}

#[test]
fn a_lost_device_is_replaced_in_a_nested_limen() {
    lost_device_is_replaced("nested-loss", &[], "wsi", "submit");
}

#[test]
fn a_lost_device_is_replaced_in_a_nested_limen_through_shm() {
    lost_device_is_replaced(
        "nested-loss-shm",
        &["--nested-present", "shm"],
        "shm",
        "now",
    );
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
        crate::support::skip::program("grab_under_niri", "no niri on PATH");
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

// Several nested outputs (`--nested-outputs N`): one host window each.

/// x, y, width, height.
type Rect = (i32, i32, i32, i32);

/// Where the host's window manager puts limen's two windows, in the host's
/// layout (one 1280x720 output).
const WINDOW_1: Rect = (0, 0, 640, 480);
const WINDOW_2: Rect = (640, 40, 600, 400);

/// The host window manager's window whose title starts with `title` (the
/// grab adds to the title).
fn titled(wm: &WmState, title: &str) -> Option<usize> {
    wm.windows
        .iter()
        .position(|w| !w.closed && w.title.as_deref().is_some_and(|t| t.starts_with(title)))
}

/// Places the window titled `title`: position and proposed size.
fn place_titled(
    wm: &mut WmState,
    qh: &QueueHandle<WmState>,
    title: &str,
    rect: Rect,
) -> Option<usize> {
    let index = titled(wm, title)?;
    let node = wm.node(index, qh);
    node.set_position(rect.0, rect.1);
    wm.windows[index].object.propose_size(rect.2, rect.3);
    Some(index)
}

/// The host's toplevel whose title starts with `title`.
fn host_window(
    c: &Compositor,
    title: &str,
) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
    c.state
        .scene
        .toplevels()
        .find(|n| n.title().is_some_and(|t| t.starts_with(title)))
        .unwrap_or_else(|| panic!("the host has no window {title:?}"))
        .geometry()
}

/// The host's window manager for two nested outputs: limen's windows at
/// `rects`, the second one hidden while `hidden` is set, the keyboard focus
/// on the window titled `focus`.
struct TwoWindows {
    wm: usize,
    rects: Rc<Cell<[Rect; 2]>>,
    hidden: Rc<Cell<bool>>,
}

fn two_window_host(name: &str, focus: Option<&'static str>) -> (Compositor, TwoWindows) {
    let mut c = host(name);
    let wm = c.connect_wm();
    let rects = Rc::new(Cell::new([WINDOW_1, WINDOW_2]));
    let hidden = Rc::new(Cell::new(false));
    let (policy_rects, policy_hidden) = (Rc::clone(&rects), Rc::clone(&hidden));
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let [first, second] = policy_rects.get();
        place_titled(wm, qh, "limen NESTED-1", first);
        if let Some(index) = place_titled(wm, qh, "limen NESTED-2", second) {
            let node = wm.node(index, qh);
            if policy_hidden.get() {
                node.hide();
            } else {
                node.show();
            }
        }
        if let Some(index) = focus.and_then(|title| titled(wm, title)) {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    (c, TwoWindows { wm, rects, hidden })
}

/// Waits until the host shows both of limen's windows at their proposed
/// size.
fn wait_for_two_host_windows(c: &mut Compositor) {
    c.run_until("the host to show both windows", |c| {
        let shown = c
            .state
            .scene
            .toplevels()
            .filter(|n| {
                n.app_id().as_deref() == Some("limen")
                    && n.is_visible()
                    && n.proposed_size.is_none_or(|s| s == n.committed_size())
            })
            .count();
        shown == 2 && c.state.frame_is_current()
    });
}

/// The nested outputs' names and areas.
fn output_rects(state: &Value) -> Vec<(String, Value)> {
    state["outputs"]
        .as_array()
        .map(|outputs| {
            outputs
                .iter()
                .map(|o| {
                    (
                        o["name"].as_str().unwrap_or_default().to_string(),
                        o["rect"].clone(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn rects(list: &[(&str, [i32; 4])]) -> Vec<(String, Value)> {
    list.iter()
        .map(|(name, r)| (name.to_string(), serde_json::json!(r)))
        .collect()
}

/// The frames committed to output `name` so far (the debug state's
/// per-output `frames`).
fn output_frames(state: &Value, name: &str) -> u64 {
    state["outputs"]
        .as_array()
        .and_then(|o| o.iter().find(|o| o["name"] == name))
        .and_then(|o| o["frames"].as_u64())
        .unwrap_or_else(|| panic!("no output {name}: {state}"))
}

/// Waits until the host's window titled `title` shows the nested limen's
/// last frame of `output`, pixel for pixel (within 1).
fn assert_host_window_shows_output(
    c: &mut Compositor,
    n: &Nested,
    test: &str,
    stage: &str,
    title: &str,
    output: &str,
) {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        c.dispatch(Duration::from_millis(10));
        if !c.state.frame_is_current() || n.state(c)["settled"] != true {
            continue;
        }
        let label = format!("{test}-{stage}-{output}-nested");
        let path = n.runtime_dir.join(format!("{label}.png"));
        debug_request(
            c,
            &n.debug,
            &format!("screenshot {} {output}", path.display()),
        );
        let nested = RgbaImage::load_png(&path).expect("loading the nested screenshot");
        let _ = nested.save_png(&artifacts_dir().join(format!("{label}.png")));
        let geometry = host_window(c, title);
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
                "the host window {title:?} does not show {output}: window {rect:?}, nested frame \
                 {}x{}, {off} pixels differ",
                nested.width, nested.height
            );
        }
    }
}

/// Pixels of `image` within 3 of the sRGB colour `rgb`.
fn pixels_of(image: &RgbaImage, rgb: [u8; 3]) -> usize {
    image
        .pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|p| p[..3].iter().zip(rgb).all(|(a, b)| a.abs_diff(b) <= 3))
        .count()
}

fn window_rect(r: smithay::utils::Rectangle<i32, smithay::utils::Logical>) -> (u32, u32, u32, u32) {
    (
        r.loc.x as u32,
        r.loc.y as u32,
        r.size.w as u32,
        r.size.h as u32,
    )
}

/// A nested window manager that puts client windows (by app id) at fixed
/// rects in the nested layout and focuses `focus`.
fn place_nested(
    c: &mut Compositor,
    n: &Nested,
    places: &'static [(&'static str, Rect)],
    focus: Option<&'static str>,
) -> usize {
    let wm = n.connect_wm(c);
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        for (app_id, rect) in places {
            wm.place(app_id, qh, *rect);
        }
        if let Some(index) = focus.and_then(|f| wm.window_index(f)) {
            let window = wm.windows[index].object.clone();
            wm.seats[0].object.focus_window(&window);
        }
    }));
    wm
}

/// `--nested-outputs 2`: two host windows (titles `limen NESTED-1` and
/// `limen NESTED-2`, app id `limen`), two outputs side by side in the
/// nested layout, each with its own `wl_output` global; each host window
/// shows its own output's frame, pixel for pixel, and a client placed on
/// the second output shows in the second window only. On the default
/// presentation path (Vulkan WSI, one swapchain per window).
#[test]
fn two_nested_outputs_are_two_host_windows() {
    two_host_windows("nested-two", &[], "wsi");
}

/// The same through the wl_shm fallback (buffers per window).
#[test]
fn two_nested_outputs_are_two_host_windows_through_shm() {
    two_host_windows("nested-two-shm", &["--nested-present", "shm"], "shm");
}

fn two_host_windows(name: &str, present: &[&str], expected_path: &str) {
    let (mut c, _host_wm) = two_window_host(name, None);
    let mut args = vec!["--nested-outputs", "2"];
    args.extend_from_slice(present);
    let n = Nested::start(&mut c, name, &args);
    let nested_wm = place_nested(
        &mut c,
        &n,
        &[
            ("left", (100, 100, 300, 200)),
            ("right", (690, 60, 400, 250)),
        ],
        None,
    );
    n.spawn_client(
        &mut c,
        &["--window", "left=ff0000", "--window", "right=0000ff"],
    );
    let state = wait_nested(&mut c, &n, "two outputs and two windows", |s| {
        output_rects(s)
            == rects(&[
                ("NESTED-1", [0, 0, 640, 480]),
                ("NESTED-2", [640, 0, 600, 400]),
            ])
            && visible_windows(s).len() == 2
    });
    wait_for_two_host_windows(&mut c);
    let present = &state["backend"]["windows"];
    eprintln!("nested windows: {present}");
    for (i, output) in ["NESTED-1", "NESTED-2"].iter().enumerate() {
        let o = &state["outputs"][i];
        assert_eq!(o["name"], *output);
        assert_eq!(o["make"], "VictiDE");
        assert_eq!(o["model"], "limen nested");
        assert_eq!(present[i]["output"], *output);
        assert_eq!(present[i]["title"], format!("limen {output}"));
        assert_eq!(present[i]["present"]["path"], expected_path);
    }
    assert_eq!(state["outputs"][0]["primary"], true);

    // The host: two windows of app id limen, told apart by their titles.
    let mut titles: Vec<String> = c
        .state
        .scene
        .toplevels()
        .filter(|n| n.app_id().as_deref() == Some("limen"))
        .filter_map(|n| n.title())
        .collect();
    titles.sort();
    assert_eq!(titles, ["limen NESTED-1", "limen NESTED-2"]);

    // Two wl_output globals, one per output.
    c.run_until("the nested window manager to see both outputs", |c| {
        let outputs = &c.wm(nested_wm).state.outputs;
        outputs
            .iter()
            .filter(|o| !o.removed && o.wl_output.is_some())
            .count()
            == 2
    });
    let outputs = &c.wm(nested_wm).state.outputs;
    let mut names: Vec<_> = outputs.iter().filter_map(|o| o.name.clone()).collect();
    names.sort();
    assert_eq!(names, ["NESTED-1", "NESTED-2"]);
    assert_ne!(outputs[0].wl_output, outputs[1].wl_output);

    assert_host_window_shows_output(&mut c, &n, name, "first", "limen NESTED-1", "NESTED-1");
    assert_host_window_shows_output(&mut c, &n, name, "second", "limen NESTED-2", "NESTED-2");
    // The client on NESTED-2 (nested x 690 is 50 into it) is in the second
    // window and nowhere in the first; the one on NESTED-1 the other way
    // round.
    let host = c.frame();
    let first = crop(&host, window_rect(host_window(&c, "limen NESTED-1")));
    let second = crop(&host, window_rect(host_window(&c, "limen NESTED-2")));
    assert_eq!(
        pixels_of(&first, [0, 0, 255]),
        0,
        "the blue window shows in the first window"
    );
    assert_eq!(
        pixels_of(&second, [255, 0, 0]),
        0,
        "the red window shows in the second window"
    );
    assert!(
        pixels_of(&second, [0, 0, 255]) >= 390 * 240,
        "the blue window is not in the second window"
    );
    assert!(
        pixels_of(&first, [255, 0, 0]) >= 290 * 190,
        "the red window is not in the first window"
    );
    let second_rect = window_rect(host_window(&c, "limen NESTED-2"));
    let blue_at = |x: u32, y: u32| {
        let i = (((second_rect.1 + y) * host.width + second_rect.0 + x) * 4) as usize;
        pixels_of(
            &RgbaImage {
                width: 1,
                height: 1,
                pixels: host.pixels[i..i + 4].to_vec(),
            },
            [0, 0, 255],
        ) == 1
    };
    // The blue window's top-left corner is 50, 60 into the second window.
    assert!(blue_at(55, 65) && !blue_at(45, 55) && !blue_at(55, 55) && !blue_at(45, 65));
}

/// The host resizes one window: only its output takes a new mode; the one
/// to its right moves along; each window shows its new frame.
#[test]
fn host_resize_of_one_window_changes_only_its_output() {
    let (mut c, host_wm) = two_window_host("nested-two-resize", None);
    let n = Nested::start(&mut c, "two-resize", &["--nested-outputs", "2"]);
    place_nested(
        &mut c,
        &n,
        &[
            ("left", (100, 100, 300, 200)),
            ("right", (690, 60, 300, 200)),
        ],
        None,
    );
    n.spawn_client(
        &mut c,
        &["--window", "left=ff0000", "--window", "right=0000ff"],
    );
    let before = wait_nested(&mut c, &n, "two outputs", |s| {
        output_rects(s)
            == rects(&[
                ("NESTED-1", [0, 0, 640, 480]),
                ("NESTED-2", [640, 0, 600, 400]),
            ])
            && visible_windows(s).len() == 2
    });
    wait_for_two_host_windows(&mut c);

    // The second window smaller: NESTED-1 stays as it is.
    host_wm.rects.set([WINDOW_1, (640, 40, 500, 300)]);
    c.wm(host_wm.wm).request_update();
    let after = wait_nested(&mut c, &n, "the second output's new size", |s| {
        output_rects(s)
            == rects(&[
                ("NESTED-1", [0, 0, 640, 480]),
                ("NESTED-2", [640, 0, 500, 300]),
            ])
    });
    assert_eq!(after["outputs"][0]["mode"], before["outputs"][0]["mode"]);
    assert_eq!(after["outputs"][1]["mode"][0], 500);
    assert_eq!(after["outputs"][1]["mode"][1], 300);
    assert_eq!(
        after["backend"]["windows"][0]["buffer_size"],
        serde_json::json!([640, 480])
    );
    assert_eq!(
        after["backend"]["windows"][1]["buffer_size"],
        serde_json::json!([500, 300])
    );
    assert_eq!(
        after["outputs"][1]["usable_area"],
        serde_json::json!([640, 0, 500, 300])
    );
    wait_for_two_host_windows(&mut c);
    assert_host_window_shows_output(
        &mut c,
        &n,
        "nested-two-resize",
        "second-smaller",
        "limen NESTED-2",
        "NESTED-2",
    );
    assert_host_window_shows_output(
        &mut c,
        &n,
        "nested-two-resize",
        "first-same",
        "limen NESTED-1",
        "NESTED-1",
    );

    // The first window narrower: NESTED-2 moves left with it.
    host_wm.rects.set([(0, 0, 560, 480), (640, 40, 500, 300)]);
    c.wm(host_wm.wm).request_update();
    wait_nested(&mut c, &n, "the first output's new size", |s| {
        output_rects(s)
            == rects(&[
                ("NESTED-1", [0, 0, 560, 480]),
                ("NESTED-2", [560, 0, 500, 300]),
            ])
    });
    wait_for_two_host_windows(&mut c);
    assert_host_window_shows_output(
        &mut c,
        &n,
        "nested-two-resize",
        "first-narrower",
        "limen NESTED-1",
        "NESTED-1",
    );
    assert_host_window_shows_output(
        &mut c,
        &n,
        "nested-two-resize",
        "second-moved",
        "limen NESTED-2",
        "NESTED-2",
    );
}

/// Pointer positions in the second window are local to it: the nested
/// limen adds its output's place in the layout, so a client on NESTED-2
/// gets the right position; keys reach it through the window with the
/// host's keyboard focus; the grab covers both windows and confines the
/// pointer to the focused one.
#[test]
fn input_in_the_second_window_reaches_its_output() {
    let (mut c, _host_wm) = two_window_host("nested-two-input", Some("limen NESTED-2"));
    let n = Nested::start(&mut c, "two-input", &["--nested-outputs", "2"]);
    place_nested(
        &mut c,
        &n,
        &[("target", (740, 50, 300, 200))],
        Some("target"),
    );
    let client = n.spawn_client(&mut c, &["--window", "target=00ff00"]);
    wait_for_line(&mut c, client, "keyboard-enter target");
    wait_nested(&mut c, &n, "the target on NESTED-2", |s| {
        output_rects(s)
            == rects(&[
                ("NESTED-1", [0, 0, 640, 480]),
                ("NESTED-2", [640, 0, 600, 400]),
            ])
            && visible_windows(s).len() == 1
    });
    wait_for_two_host_windows(&mut c);

    c.state.tap(KEY_B);
    wait_for_line(&mut c, client, &format!("key target {KEY_B} released"));

    // Host (790, 120) is 150, 80 into the second window: nested (790, 80),
    // the target's (50, 30).
    let (wx, wy) = (WINDOW_2.0 as f64, WINDOW_2.1 as f64);
    c.state.pointer_to(wx + 150.0, wy + 80.0);
    wait_for_line(&mut c, client, "pointer-enter target 50 30");
    c.state.pointer_to(wx + 250.5, wy + 130.0);
    wait_for_line(&mut c, client, "pointer-motion target 150.5 80");
    c.state.button(BTN_LEFT, true);
    c.state.button(BTN_LEFT, false);
    wait_for_line(
        &mut c,
        client,
        &format!("button target {BTN_LEFT} released"),
    );
    let state = n.state(&mut c);
    assert_eq!(state["pointer"], serde_json::json!([890.5, 130.0]));
    assert_eq!(state["backend"]["pointer_window"], "NESTED-2");
    assert_eq!(state["backend"]["keyboard_window"], "NESTED-2");

    // Into the first window: positions are the first output's.
    c.state.pointer_to(100.0, 100.0);
    wait_for_line(&mut c, client, "pointer-leave target");
    let state = wait_nested(&mut c, &n, "the pointer in the first window", |s| {
        s["backend"]["pointer_window"] == "NESTED-1"
    });
    assert_eq!(state["pointer"], serde_json::json!([100.0, 100.0]));

    // The grab: both titles say so, the pointer is confined to the window
    // with the keyboard focus.
    let titles = |c: &Compositor| {
        let mut t: Vec<String> = c
            .state
            .scene
            .toplevels()
            .filter(|n| n.app_id().as_deref() == Some("limen"))
            .filter_map(|n| n.title())
            .collect();
        t.sort();
        t
    };
    let ctrl_alt_g = |c: &mut Compositor| {
        c.state.key(KEY_LEFTCTRL, true);
        c.state.key(KEY_LEFTALT, true);
        c.state.tap(KEY_G);
        c.state.key(KEY_LEFTALT, false);
        c.state.key(KEY_LEFTCTRL, false);
    };
    ctrl_alt_g(&mut c);
    c.run_until("the grab in both titles", |c| {
        titles(c)
            == [
                "limen NESTED-1 [input grabbed: Ctrl+Alt+G releases]",
                "limen NESTED-2 [input grabbed: Ctrl+Alt+G releases]",
            ]
    });
    let grab = &n.state(&mut c)["backend"]["grab"];
    assert_eq!(grab["on"], true);
    assert_eq!(grab["confined_to"], "NESTED-2");
    ctrl_alt_g(&mut c);
    c.run_until("the grab to end", |c| {
        titles(c) == ["limen NESTED-1", "limen NESTED-2"]
    });
    let lines = c.client(client).lines();
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with(&format!("key target {KEY_G} "))),
        "the grab key reached the client: {lines:?}"
    );
}

/// Each output follows its own window's frame callbacks: with both
/// windows shown, a motion on each output is drawn at the host's pace on
/// each; with the second window hidden by the host, its output draws
/// (almost) nothing while the first goes on; shown again, it catches up.
#[test]
fn frames_follow_each_host_window() {
    let (mut c, host_wm) = two_window_host("nested-two-pacing", None);
    let n = Nested::start(&mut c, "two-pacing", &["--nested-outputs", "2"]);
    let nested_wm = n.connect_wm(&mut c);
    let targets = Rc::new(Cell::new([(0, 0), (640, 0)]));
    let policy_targets = Rc::clone(&targets);
    c.wm(nested_wm).state.policy = Some(Box::new(move |wm, qh| {
        for (i, name) in ["mover1", "mover2"].iter().enumerate() {
            let Some(index) = wm.window_index(name) else {
                continue;
            };
            let fresh = wm.windows[index].node.is_none();
            let node = wm.node(index, qh);
            if fresh {
                wm.windows[index].object.propose_size(200, 150);
            } else {
                node.set_motion_timed(Property::Position, 1500, 0.0, 0.0, 1.0, 1.0);
            }
            let (x, y) = policy_targets.get()[i];
            node.set_position(x, y);
        }
    }));
    n.spawn_client(
        &mut c,
        &["--window", "mover1=ff8000", "--window", "mover2=0080ff"],
    );
    wait_nested(&mut c, &n, "both movers", |s| visible_windows(s).len() == 2);
    wait_for_two_host_windows(&mut c);
    let frames = |s: &Value| (output_frames(s, "NESTED-1"), output_frames(s, "NESTED-2"));

    // Idle: no frames on either output.
    c.run_for(Duration::from_millis(300));
    let idle_start = frames(&n.state(&mut c));
    c.run_for(Duration::from_millis(700));
    assert_eq!(
        frames(&n.state(&mut c)),
        idle_start,
        "frames committed while idle"
    );

    let at_target = |s: &Value, name: &str, to: (i32, i32)| {
        s["windows"].as_array().unwrap().iter().any(|w| {
            w["app_id"] == name
                && w["target"] == serde_json::json!([f64::from(to.0), f64::from(to.1)])
                && w["moving"] == false
        })
    };

    // Both shown: both outputs drawn at the host's pace.
    let before = frames(&n.state(&mut c));
    let start = Instant::now();
    let to = [(300, 200), (940, 150)];
    targets.set(to);
    c.wm(nested_wm).request_update();
    let after = wait_nested(&mut c, &n, "both motions to end", |s| {
        at_target(s, "mover1", to[0]) && at_target(s, "mover2", to[1])
    });
    let took = start.elapsed();
    let after = frames(&after);
    let drawn = (after.0 - before.0, after.1 - before.1);
    eprintln!("both shown: {drawn:?} frames in {took:?}");
    for d in [drawn.0, drawn.1] {
        assert!(d >= 10, "a motion drew only {d} frames in {took:?}");
        assert!(
            d as f64 <= took.as_secs_f64() * 60.0 * 1.1 + 3.0,
            "{d} frames in {took:?}: faster than the host's refresh"
        );
    }

    // The second window hidden: its output waits for its callbacks, the
    // first one does not.
    host_wm.hidden.set(true);
    c.wm(host_wm.wm).request_update();
    c.run_until("the host to hide the second window", |c| {
        c.state
            .scene
            .toplevels()
            .filter(|n| n.app_id().as_deref() == Some("limen"))
            .filter(|n| n.is_visible())
            .count()
            == 1
    });
    c.run_for(Duration::from_millis(1100));
    let state = n.state(&mut c);
    let before = frames(&state);
    let motion_before = state["motion"].clone();
    targets.set([(0, 0), (640, 0)]);
    c.wm(nested_wm).request_update();
    c.run_for(Duration::from_millis(2000));
    let state = n.state(&mut c);
    let after = frames(&state);
    let drawn = (after.0 - before.0, after.1 - before.1);
    let motion = &state["motion"];
    eprintln!("second hidden: {drawn:?} frames in 2 s; motion {motion_before} -> {motion}");
    // Frames that show no change are paced too (one refresh apart on each
    // output), not drawn back to back: they made thirty "unseen" frames
    // within a millisecond in a release build, and the motion on the shown
    // output ended after its first frame.
    let unchanged = motion["unchanged_frames"].as_u64().unwrap()
        - motion_before["unchanged_frames"].as_u64().unwrap();
    assert!(
        unchanged as f64 <= 2.0 * (2.0 * 60.0 * 1.1) + 6.0,
        "{unchanged} unchanged frames in 2 s: not paced"
    );
    assert_eq!(
        motion["ended_unseen"], motion_before["ended_unseen"],
        "a motion was ended as unseen"
    );

    assert!(
        drawn.0 >= 10,
        "the shown window's output drew only {} frames",
        drawn.0
    );
    assert!(
        drawn.1 <= 5,
        "{} frames for the hidden window in 2 s",
        drawn.1
    );
    assert!(
        n.state(&mut c)["windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["app_id"] == "mover1" && w["moving"] == false && w["rect"][0] == 0.0)
    );

    // Shown again: its frames resume and the motion ends there too.
    host_wm.hidden.set(false);
    c.wm(host_wm.wm).request_update();
    wait_nested(&mut c, &n, "the second motion to end after showing", |s| {
        s["windows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["app_id"] == "mover2" && w["moving"] == false && w["rect"][0] == 640.0)
    });
    let after_shown = frames(&n.state(&mut c));
    assert!(
        after_shown.1 > after.1,
        "no frames on NESTED-2 after showing it again"
    );
}

/// Closing either window stops the nested limen, as closing the only one
/// does.
#[test]
fn closing_one_of_two_windows_stops_the_nested_limen() {
    let (mut c, _host_wm) = two_window_host("nested-two-close", None);
    let n = Nested::start(
        &mut c,
        "two-close",
        &["--nested-outputs", "2", "--fallback-placement"],
    );
    wait_for_two_host_windows(&mut c);
    let id = c
        .state
        .scene
        .toplevels()
        .find(|n| n.title().as_deref() == Some("limen NESTED-2"))
        .expect("the second window")
        .id;
    c.state.close_toplevel(id);
    let mut status = None;
    c.run_until("the nested limen to exit", |c| {
        status = c.client(n.index).try_wait();
        status.is_some()
    });
    assert!(
        status.unwrap().success(),
        "the nested limen exited with {}",
        status.unwrap()
    );
    c.run_until("the host to forget both windows", |c| {
        c.state.scene.toplevels().next().is_none()
    });
}
