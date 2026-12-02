//! The `limen` binary: arguments, the headless backend end to end, and the
//! nested backend without a host. (`--backend drm` is never started here:
//! run from a console login it would take over the screen. Tests always
//! name the backend; without `--backend` limen picks nested or DRM by
//! `WAYLAND_DISPLAY`. The nested backend's own scenarios are in
//! `tests/nested`.)

use std::{
    process::Command,
    time::{Duration, Instant},
};

use limen::render::capture::RgbaImage;

use crate::harness::{
    ChildProcess, LAVAPIPE_ICD, RuntimeDir, TIMEOUT, artifacts_dir, assert_pixel, software_gpu,
};

fn limen_command(runtime_dir: &RuntimeDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_limen"));
    command
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("LIMEN_SOCKET")
        .env("RUST_LOG", "warn")
        // Any GPU error ends the process (`render::errors`).
        .env("LIMEN_GPU_ERRORS_FATAL", "1");
    if software_gpu() {
        command.env("VK_ICD_FILENAMES", LAVAPIPE_ICD);
    }
    command
}

/// Nested without a host compositor to connect to: a clear error.
#[test]
fn nested_without_a_host_fails_clearly() {
    let runtime_dir = RuntimeDir::new("cli-backends");
    let output = limen_command(&runtime_dir)
        .args(["--backend", "nested", "--socket", "limen-cli-nested"])
        .env("WAYLAND_DISPLAY", "no-such-host")
        .output()
        .expect("running limen");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "--backend nested succeeded");
    assert!(
        stderr.contains("cannot connect to the host compositor"),
        "unexpected error: {stderr}"
    );
}

#[test]
fn bad_arguments_are_rejected() {
    let runtime_dir = RuntimeDir::new("cli-args");
    let status = limen_command(&runtime_dir)
        .args(["--size", "big"])
        .output()
        .expect("running limen")
        .status;
    assert_eq!(status.code(), Some(2));
}

/// The binary serves clients on the socket it is given, stops on SIGTERM
/// and saves its last frame.
#[test]
fn headless_binary_serves_clients() {
    let runtime_dir = RuntimeDir::new("cli-run");
    // In the private runtime directory: two copies of this test (two runs
    // of the same build) must not share the file.
    let screenshot = runtime_dir.path().join("screenshot.png");

    let mut command = limen_command(&runtime_dir);
    command.args([
        "--backend",
        "headless",
        "--socket",
        "limen-cli",
        "--size",
        "640x480",
        "--fallback-placement",
    ]);
    command.arg("--screenshot-on-exit").arg(&screenshot);
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-cli");

    let mut client = Command::new(env!("CARGO_BIN_EXE_stub-client"));
    client
        .args(["--window", "cli=0000ff"])
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .env("WAYLAND_DISPLAY", "limen-cli")
        // It complains when the compositor goes away, which is the point.
        .stderr(std::process::Stdio::null());
    let mut client = ChildProcess::spawn(client);
    wait_for(&client, "frame cli");

    limen.terminate();
    let status = limen.wait(TIMEOUT);
    assert!(status.success(), "limen exited with {status}");
    // The client notices that the compositor is gone.
    client.wait(TIMEOUT);
    assert!(
        !runtime_dir.path().join("limen-cli").exists(),
        "the socket was not removed"
    );

    // Screen contents are the user's alone.
    let mode = std::os::unix::fs::PermissionsExt::mode(
        &std::fs::metadata(&screenshot).unwrap().permissions(),
    );
    assert_eq!(mode & 0o777, 0o600, "the screenshot is {mode:o}");
    let image = RgbaImage::load_png(&screenshot).expect("loading the screenshot");
    keep_for_inspection(&image, "cli-run-screenshot");
    assert_eq!((image.width, image.height), (640, 480));
    assert_pixel(&image, 320, 240, [0, 0, 255], 1);
}

/// SIGHUP (the console session that started limen ended) stops limen as
/// SIGTERM does: through its teardown, the socket removed.
#[test]
fn hangup_stops_limen_cleanly() {
    let runtime_dir = RuntimeDir::new("cli-hup");
    let mut command = limen_command(&runtime_dir);
    command.args([
        "--backend",
        "headless",
        "--socket",
        "limen-hup",
        "--size",
        "64x64",
    ]);
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-hup");
    rustix::process::kill_process(limen.pid(), rustix::process::Signal::HUP)
        .expect("sending SIGHUP");
    let status = limen.wait(TIMEOUT);
    assert!(status.success(), "limen exited with {status}");
    assert!(
        !runtime_dir.path().join("limen-hup").exists(),
        "the socket was not removed"
    );
}

/// Saves a copy of `image` as `target/scenarios/<name>.png` for people to
/// look at; nothing reads it back, so runs that overwrite each other's copy
/// do no harm.
fn keep_for_inspection(image: &RgbaImage, name: &str) {
    let _ = image.save_png(&artifacts_dir().join(format!("{name}.png")));
}

fn wait_for(process: &ChildProcess, line: &str) {
    let deadline = Instant::now() + TIMEOUT;
    while !process.has_line(line) {
        assert!(
            Instant::now() < deadline,
            "never saw {line:?}; output: {:?}",
            process.lines()
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The debug socket: the scene as JSON, a screenshot, injected input, and
/// a clear error for a bad request, through `limen debug`.
#[test]
fn debug_socket_reports_the_scene_and_takes_input() {
    let runtime_dir = RuntimeDir::new("cli-debug");
    let screenshot = runtime_dir.path().join("screenshot.png");

    let mut command = limen_command(&runtime_dir);
    command.args([
        "--backend",
        "headless",
        "--socket",
        "limen-dbg",
        "--size",
        "640x480",
        "--fallback-placement",
        "--debug-socket",
        "limen-dbg-debug",
    ]);
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-dbg");

    let mut client = Command::new(env!("CARGO_BIN_EXE_stub-client"));
    client
        .args([
            "--window",
            "dbg=00ff00",
            "--material",
            "rect=10,20.5,100,50;opacity=0.5;blur=4",
        ])
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .env("WAYLAND_DISPLAY", "limen-dbg")
        .stderr(std::process::Stdio::null());
    let mut client = ChildProcess::spawn(client);
    wait_for(&client, "frame dbg");

    let debug = |request: &[&str]| -> (bool, serde_json::Value) {
        let output = limen_command(&runtime_dir)
            .arg("debug")
            .arg("limen-dbg-debug")
            .args(request)
            .output()
            .expect("running limen debug");
        let reply = serde_json::from_slice(&output.stdout).expect("a JSON reply");
        (output.status.success(), reply)
    };

    let deadline = Instant::now() + TIMEOUT;
    let state = loop {
        let (ok, state) = debug(&["state"]);
        assert!(ok, "{state}");
        if state["settled"] == true && state["windows"][0]["visible"] == true {
            break state;
        }
        assert!(Instant::now() < deadline, "never settled: {state}");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(state["output"]["rect"], serde_json::json!([0, 0, 640, 480]));
    assert_eq!(
        state["output"]["usable_area"],
        serde_json::json!([0, 0, 640, 480])
    );
    let window = &state["windows"][0];
    assert_eq!(window["app_id"], "dbg");
    assert_eq!(window["placement"], "fallback");
    // The box as drawn: where the fallback placement put it, at the size the
    // client committed.
    let rect = window["rect"].as_array().unwrap();
    assert_eq!(rect[2], window["content"][0].as_f64().unwrap());
    assert_eq!(rect[3], window["content"][1].as_f64().unwrap());
    // Without a window manager the fallback placement focuses the newest
    // window.
    assert_eq!(window["focused"], true);
    // Its glass, as committed.
    assert_eq!(
        window["glass"],
        serde_json::json!([{ "rect": [10.0, 20.5, 100.0, 50.0], "opacity": 0.5 }])
    );
    assert_eq!(state["high_contrast"], false);
    assert_eq!(state["wm"]["bound"], false);
    // Every client with its live objects, in all and by interface.
    let pid = client.pid().as_raw_nonzero().get();
    let entry = state["clients"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["pid"] == pid)
        .unwrap_or_else(|| panic!("the client in {}", state["clients"]));
    assert_eq!(entry["role"], "client");
    let interfaces = entry["interfaces"].as_array().unwrap();
    assert!(interfaces.len() <= 10, "{entry}");
    let total: u64 = interfaces.iter().map(|i| i[1].as_u64().unwrap()).sum();
    assert!(total <= entry["objects"].as_u64().unwrap(), "{entry}");
    // Most first.
    assert!(!interfaces.is_empty(), "{entry}");
    assert!(
        interfaces
            .windows(2)
            .all(|w| w[0][1].as_u64() >= w[1][1].as_u64()),
        "{entry}"
    );

    let (ok, _) = debug(&["screenshot", screenshot.to_str().unwrap()]);
    assert!(ok);
    let image = RgbaImage::load_png(&screenshot).expect("loading the screenshot");
    keep_for_inspection(&image, "cli-debug-screenshot");
    assert_pixel(&image, 320, 240, [0, 255, 0], 1);

    // Input goes in as from a device.
    assert!(debug(&["pointer", "100", "50.5"]).0);
    assert_eq!(
        debug(&["state"]).1["pointer"],
        serde_json::json!([100.0, 50.5])
    );
    assert!(debug(&["key", "48", "press"]).0);
    assert!(debug(&["key", "48", "release"]).0);
    assert!(!debug(&["key", "48", "sideways"]).0);
    // The wheel.
    assert!(debug(&["axis", "vertical", "15"]).0);
    assert!(debug(&["axis", "horizontal", "-30", "v120", "-240"]).0);
    assert!(!debug(&["axis", "diagonal", "15"]).0);
    assert!(!debug(&["axis", "vertical", "15", "v120"]).0);
    // A touchpad's fingers, and their lifting.
    assert!(debug(&["scroll", "0", "12.5"]).0);
    assert!(debug(&["scroll", "stop"]).0);
    assert!(!debug(&["scroll", "lift"]).0);

    let (ok, reply) = debug(&["frobnicate"]);
    assert!(!ok);
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().unwrap().contains("unknown request"));

    limen.terminate();
    assert!(limen.wait(TIMEOUT).success());
    client.wait(TIMEOUT);
    assert!(
        !runtime_dir.path().join("limen-dbg-debug").exists(),
        "the debug socket was not removed"
    );
}

/// Running out of descriptors does not end limen. Its
/// descriptor limit is lowered (from outside, with `prlimit`, so that it
/// cannot raise it again) to a few more than it has open; connections
/// beyond that fail to be accepted (`EMFILE`). limen goes on, and once
/// they are gone it serves a new client.
#[test]
fn running_out_of_descriptors_does_not_stop_limen() {
    let runtime_dir = RuntimeDir::new("cli-emfile");
    let mut command = limen_command(&runtime_dir);
    command.args([
        "--backend",
        "headless",
        "--socket",
        "limen-emfile",
        "--size",
        "320x240",
        "--fallback-placement",
    ]);
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-emfile");
    let pid = limen.pid().as_raw_nonzero().get();
    let open = std::fs::read_dir(format!("/proc/{pid}/fd"))
        .unwrap()
        .count() as u64;
    let limit = libc::rlimit {
        rlim_cur: open + 6,
        rlim_max: open + 6,
    };
    // SAFETY: prlimit on our own child with a valid struct.
    let set = unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()) };
    assert_eq!(set, 0, "prlimit: {}", std::io::Error::last_os_error());
    let socket = runtime_dir.path().join("limen-emfile");
    let held: Vec<std::os::unix::net::UnixStream> = (0..20)
        .map(|_| std::os::unix::net::UnixStream::connect(&socket).expect("connecting"))
        .collect();
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        limen.try_wait().is_none(),
        "limen exited when it ran out of descriptors: {:?}",
        limen.lines()
    );
    drop(held);
    std::thread::sleep(Duration::from_millis(500));
    let mut client = Command::new(env!("CARGO_BIN_EXE_stub-client"));
    client
        .args(["--window", "after=00ff00"])
        .env("XDG_RUNTIME_DIR", runtime_dir.path())
        .env("WAYLAND_DISPLAY", "limen-emfile")
        .stderr(std::process::Stdio::null());
    let client = ChildProcess::spawn(client);
    wait_for(&client, "frame after");
    assert!(limen.try_wait().is_none(), "limen exited");
    limen.terminate();
    let status = limen.wait(TIMEOUT);
    assert!(status.success(), "limen exited with {status}");
}

/// The debug socket (keys in, screenshots out) only in
/// a directory that is the user's own with mode 0700; the socket itself
/// is mode 0600.
#[test]
fn the_debug_socket_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let runtime_dir = RuntimeDir::new("cli-debug-private");
    let open_dir = runtime_dir.path().join("shared");
    std::fs::create_dir(&open_dir).unwrap();
    std::fs::set_permissions(&open_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = limen_command(&runtime_dir)
        .args([
            "--backend",
            "headless",
            "--socket",
            "limen-dbg-open",
            "--debug-socket",
        ])
        .arg(open_dir.join("debug"))
        .output()
        .expect("running limen");
    assert!(
        !output.status.success(),
        "limen served a debug socket in a shared directory"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("must be the user's own"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut command = limen_command(&runtime_dir);
    command.args([
        "--backend",
        "headless",
        "--socket",
        "limen-dbg-private",
        "--debug-socket",
        "limen-dbg-private-debug",
    ]);
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-dbg-private");
    let socket = runtime_dir.path().join("limen-dbg-private-debug");
    let mode = std::fs::metadata(&socket).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600, "the debug socket is {mode:o}");
    limen.terminate();
    assert!(limen.wait(TIMEOUT).success());
}

/// Kiosk mode: limen runs the one program, shows its window full-screen
/// with no window manager, and exits with the program's status when it
/// exits.
#[test]
fn kiosk_mode_exits_with_its_program() {
    let runtime_dir = RuntimeDir::new("cli-kiosk");
    let screenshot = runtime_dir.path().join("screenshot.png");
    let debug = runtime_dir.path().join("debug");
    let mut command = limen_command(&runtime_dir);
    command
        .args([
            "--backend",
            "headless",
            "--socket",
            "limen-kiosk",
            "--size",
            "320x200",
        ])
        .arg("--debug-socket")
        .arg(&debug)
        .args(["--kiosk", "--", "sh", "-c"])
        // The window shows until the file appears, then the program exits
        // with 7.
        .arg(format!(
            "{} --window kiosk=00ff00 & while [ ! -e {done} ]; do sleep 0.05; done; kill $!; wait; exit 7",
            env!("CARGO_BIN_EXE_stub-client"),
            done = runtime_dir.path().join("done").display(),
        ));
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "frame kiosk");
    // The client's window fills the output, without a window manager.
    let shot = Command::new(env!("CARGO_BIN_EXE_limen"))
        .arg("debug")
        .arg(&debug)
        .arg("screenshot")
        .arg(&screenshot)
        .output()
        .expect("running limen debug");
    assert!(shot.status.success(), "{shot:?}");
    let image = RgbaImage::load_png(&screenshot).expect("loading the screenshot");
    keep_for_inspection(&image, "cli-kiosk-screenshot");
    assert_pixel(&image, 0, 0, [0, 255, 0], 1);
    assert_pixel(&image, 319, 199, [0, 255, 0], 1);
    std::fs::write(runtime_dir.path().join("done"), b"").unwrap();
    let status = limen.wait(TIMEOUT);
    assert_eq!(status.code(), Some(7), "limen exited with {status}");
}

/// SIGTERM to limen in kiosk mode goes to the program; limen exits when
/// the program does, with its status.
#[test]
fn kiosk_mode_passes_sigterm_on() {
    let runtime_dir = RuntimeDir::new("cli-kiosk-term");
    let mut command = limen_command(&runtime_dir);
    command.args([
        "--backend",
        "headless",
        "--socket",
        "limen-kiosk-term",
        "--size",
        "64x64",
        "--kiosk",
        "--",
        "sh",
        "-c",
        "trap 'echo got-term; exit 42' TERM; echo ready; while :; do sleep 0.05; done",
    ]);
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "ready");
    rustix::process::kill_process(limen.pid(), rustix::process::Signal::TERM)
        .expect("sending SIGTERM");
    let status = limen.wait(TIMEOUT);
    assert_eq!(status.code(), Some(42), "limen exited with {status}");
    assert!(limen.has_line("got-term"), "{:?}", limen.lines());
    assert!(
        !runtime_dir.path().join("limen-kiosk-term").exists(),
        "the socket was not removed"
    );
}

/// The interfaces a client connecting to `socket` is offered.
fn globals_offered(socket: &std::path::Path) -> Vec<String> {
    use wayland_client::{
        Connection, Dispatch, QueueHandle,
        globals::{GlobalListContents, registry_queue_init},
        protocol::wl_registry::{self, WlRegistry},
    };
    struct Registry;
    impl Dispatch<WlRegistry, GlobalListContents> for Registry {
        fn event(
            _: &mut Self,
            _: &WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    let stream = std::os::unix::net::UnixStream::connect(socket).expect("connecting");
    let connection = Connection::from_socket(stream).expect("a connection");
    let (globals, _queue) = registry_queue_init::<Registry>(&connection).expect("the registry");
    globals
        .contents()
        .clone_list()
        .into_iter()
        .map(|g| g.interface)
        .collect()
}

/// With `LIMEN_TEST_HOOKS=1` the debug socket withholds a privileged global
/// from the clients that connect from then on (victi-settings' tests of a
/// session without output management): they are not offered it, clients
/// connected before keep it, `off` offers it again, and a global limen
/// does not decide the visibility of cannot be withheld.
#[test]
fn a_test_hook_withholds_a_global_from_new_clients() {
    let runtime_dir = RuntimeDir::new("cli-withhold");
    let mut command = limen_command(&runtime_dir);
    command
        .args([
            "--backend",
            "headless",
            "--socket",
            "limen-withhold",
            "--size",
            "64x64",
            "--debug-socket",
            "limen-withhold-debug",
        ])
        .env("LIMEN_TEST_HOOKS", "1");
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-withhold");
    let socket = runtime_dir.path().join("limen-withhold");
    let debug = |request: &[&str]| -> (bool, serde_json::Value) {
        let output = limen_command(&runtime_dir)
            .arg("debug")
            .arg("limen-withhold-debug")
            .args(request)
            .output()
            .expect("running limen debug");
        let reply = serde_json::from_slice(&output.stdout).expect("a JSON reply");
        (output.status.success(), reply)
    };
    const NAME: &str = "zwlr_output_manager_v1";
    let offered = |socket: &std::path::Path| globals_offered(socket).iter().any(|g| g == NAME);

    assert!(offered(&socket), "not offered to begin with");
    let (ok, reply) = debug(&["test-withhold-global", NAME, "on"]);
    assert!(ok, "{reply}");
    assert_eq!(reply["withheld"], serde_json::json!([NAME]));
    let others = globals_offered(&socket);
    assert!(!others.iter().any(|g| g == NAME), "{others:?}");
    assert!(others.iter().any(|g| g == "wl_compositor"), "{others:?}");
    assert!(
        others.iter().any(|g| g == "zwlr_layer_shell_v1"),
        "{others:?}"
    );

    let (ok, reply) = debug(&["test-withhold-global", "wl_compositor", "on"]);
    assert!(!ok, "{reply}");
    assert!(
        reply["error"]
            .as_str()
            .is_some_and(|e| e.contains("cannot be withheld")),
        "{reply}"
    );

    let (ok, reply) = debug(&["test-withhold-global", NAME, "off"]);
    assert!(ok, "{reply}");
    assert_eq!(reply["withheld"], serde_json::json!([]));
    assert!(offered(&socket), "not offered again");

    // Every withholdable global is withheld when asked (each filter asks
    // `security::may_see` with its own name), and offered again after.
    let before = globals_offered(&socket);
    // `limen_material_shader_v1` is withheld as a request, not a global.
    let globals = limen::protocol::security::WITHHOLDABLE
        .into_iter()
        .filter(|n| *n != "limen_material_shader_v1");
    for name in globals.clone() {
        assert!(before.iter().any(|g| g == name), "{name} not offered");
        let (ok, reply) = debug(&["test-withhold-global", name, "on"]);
        assert!(ok, "{reply}");
    }
    let without = globals_offered(&socket);
    for name in globals {
        assert!(!without.iter().any(|g| g == name), "{name} still offered");
        let (ok, reply) = debug(&["test-withhold-global", name, "off"]);
        assert!(ok, "{reply}");
    }
    assert_eq!(globals_offered(&socket), before);

    limen.terminate();
    assert!(limen.wait(TIMEOUT).success());
}

/// Without `LIMEN_TEST_HOOKS=1` there is no such request.
#[test]
fn the_withhold_hook_needs_the_test_hooks() {
    let runtime_dir = RuntimeDir::new("cli-withhold-off");
    let mut command = limen_command(&runtime_dir);
    command
        .args([
            "--backend",
            "headless",
            "--socket",
            "limen-withhold-off",
            "--size",
            "64x64",
            "--debug-socket",
            "limen-withhold-off-debug",
        ])
        .env_remove("LIMEN_TEST_HOOKS");
    let mut limen = ChildProcess::spawn(command);
    wait_for(&limen, "WAYLAND_DISPLAY=limen-withhold-off");
    let output = limen_command(&runtime_dir)
        .args([
            "debug",
            "limen-withhold-off-debug",
            "test-withhold-global",
            "zwlr_output_manager_v1",
            "on",
        ])
        .output()
        .expect("running limen debug");
    assert!(!output.status.success());
    let socket = runtime_dir.path().join("limen-withhold-off");
    assert!(
        globals_offered(&socket)
            .iter()
            .any(|g| g == "zwlr_output_manager_v1")
    );
    limen.terminate();
    assert!(limen.wait(TIMEOUT).success());
}
