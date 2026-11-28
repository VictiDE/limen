//! The `limen` binary: arguments, the headless backend end to end, and the
//! backends that do not exist yet.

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
        .env("RUST_LOG", "warn");
    if software_gpu() {
        command.env("VK_ICD_FILENAMES", LAVAPIPE_ICD);
    }
    command
}

#[test]
fn unimplemented_backends_fail_clearly() {
    let runtime_dir = RuntimeDir::new("cli-backends");
    for backend in ["drm", "nested"] {
        let output = limen_command(&runtime_dir)
            .args(["--backend", backend])
            .output()
            .expect("running limen");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "--backend {backend} succeeded");
        assert!(
            stderr.contains(&format!("the {backend} backend is not implemented yet")),
            "unexpected error for {backend}: {stderr}"
        );
    }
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
    let screenshot = artifacts_dir().join("cli-run-screenshot.png");
    let _ = std::fs::remove_file(&screenshot);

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

    let image = RgbaImage::load_png(&screenshot).expect("loading the screenshot");
    assert_eq!((image.width, image.height), (640, 480));
    assert_pixel(&image, 320, 240, [0, 0, 255], 1);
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
