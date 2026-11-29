//! Real capture tools against the test compositor (never the live session):
//! grim, through `ext-image-copy-capture-v1` (grim 1.5 prefers it) and
//! `ext-foreign-toplevel-list-v1` for a window. Each test passes, saying
//! why on stderr, when the tool is not installed.

use std::{
    path::PathBuf,
    process::{Command, Stdio},
};

use limen::render::capture::RgbaImage;

use crate::{harness, max_difference, start, two_windows};

/// The tool's path, if it is installed.
fn tool(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH")?
        .to_str()?
        .split(':')
        .map(|dir| PathBuf::from(dir).join(name))
        .find(|p| p.is_file())
}

/// Runs `grim ARGS... FILE` against `c` while pumping the compositor, and
/// reads the picture.
fn grim(c: &mut harness::Compositor, args: &[&str], label: &str) -> Option<RgbaImage> {
    let Some(grim) = tool("grim") else {
        crate::support::skip::program(label, "grim is not installed");
        return None;
    };
    // In the compositor's private runtime directory: two runs of the same
    // build must not share the file. A copy goes to target/scenarios.
    let socket = c.socket_path();
    let path = socket
        .parent()
        .unwrap()
        .join(format!("capture-grim-{label}.png"));
    let child = Command::new(grim)
        .args(args)
        .arg(&path)
        .env("WAYLAND_DISPLAY", &socket)
        .env("XDG_RUNTIME_DIR", socket.parent().unwrap())
        .env_remove("WAYLAND_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting grim");
    let mut child = KillOnDrop(Some(child));
    let mut status = None;
    c.run_until("grim to finish", |_| {
        status = child
            .0
            .as_mut()
            .unwrap()
            .try_wait()
            .expect("waiting for grim");
        status.is_some()
    });
    let output = child
        .0
        .take()
        .unwrap()
        .wait_with_output()
        .expect("grim's output");
    assert!(
        status.unwrap().success(),
        "grim failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let picture = RgbaImage::load_png(&path).expect("reading grim's picture");
    let _ = picture.save_png(&harness::artifacts_dir().join(format!("capture-grim-{label}.png")));
    Some(picture)
}

/// grim's picture of the output is the screenshot.
#[test]
fn grim_captures_the_output() {
    let mut c = start("capture-grim");
    two_windows(&mut c);
    let screenshot = c.frame();
    let Some(picture) = grim(&mut c, &[], "output") else {
        return;
    };
    let (d, at) = max_difference(&picture, &screenshot);
    assert_eq!(d, 0, "grim's picture differs by {d} at {at:?}");
    assert!(c.state.capture.in_flight() == 0);
}

/// grim's picture of one window (`-T` with its toplevel identifier) is
/// that window alone.
#[test]
fn grim_captures_a_window() {
    let mut c = start("capture-grim-window");
    two_windows(&mut c);
    let id = c.window_id("green");
    let identifier = c
        .state
        .capture
        .toplevel_identifier(id)
        .expect("green is listed");
    let Some(picture) = grim(&mut c, &["-T", &identifier], "green") else {
        return;
    };
    let size = c.window_geometry("green").size;
    assert_eq!(
        (picture.width, picture.height),
        (size.w as u32, size.h as u32)
    );
    assert!(
        picture
            .pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[..3] == [0, 255, 0]),
        "the window alone is all green"
    );
}

/// wf-recorder (wlr-screencopy only, `copy_with_damage`) records raw
/// frames: the first is the screen when it started, a later one the
/// screen after a change.
#[test]
fn wf_recorder_records_the_output() {
    let Some(recorder) = tool("wf-recorder") else {
        crate::support::skip::program(
            "wf_recorder_records_the_output",
            "wf-recorder is not installed",
        );
        return;
    };
    let mut c = start("capture-wf-recorder");
    two_windows(&mut c);
    // wf-recorder asks for the cursor painted in: keep it in a corner and
    // compare everything else.
    use limen::backend::TestInput;
    c.state.pointer_to(300.0, 220.0);
    c.settle();
    let first = c.frame();
    // In the private runtime directory, like grim's pictures.
    let socket = c.socket_path();
    let path = socket.parent().unwrap().join("capture-wf-recorder.raw");
    let child = Command::new(recorder)
        .args(["-c", "rawvideo", "-x", "bgr0", "-m", "rawvideo", "-f"])
        .arg(&path)
        .env("WAYLAND_DISPLAY", &socket)
        .env("XDG_RUNTIME_DIR", socket.parent().unwrap())
        .env_remove("WAYLAND_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting wf-recorder");
    let mut child = KillOnDrop(Some(child));
    let frame_bytes = (crate::SIZE.0 * crate::SIZE.1 * 4) as u64;
    // ffmpeg writes through a buffer: the file's size lags behind. Let it
    // start and take the first frame, change the scene, let it take that.
    c.run_until("wf-recorder to start writing", |_| path.exists());
    c.run_for(std::time::Duration::from_millis(1500));
    let id = c.window_id("green");
    c.state
        .set_window_geometry(id, crate::rect(100, 40, 160, 160));
    c.settle();
    let second = c.frame();
    c.run_for(std::time::Duration::from_millis(1500));
    let child = child.0.take().unwrap();
    let _ = rustix::process::kill_process(
        rustix::process::Pid::from_child(&child),
        rustix::process::Signal::INT,
    );
    let child = KillOnDrop(Some(child));
    // It sees the signal only when an event wakes it: one more change.
    c.state
        .set_window_geometry(id, crate::rect(160, 0, 160, 240));
    let mut child = child;
    let mut status = None;
    c.run_until("wf-recorder to finish", |_| {
        status = child
            .0
            .as_mut()
            .unwrap()
            .try_wait()
            .expect("waiting for wf-recorder");
        status.is_some()
    });
    let child = child.0.take().unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        status.unwrap().success(),
        "wf-recorder failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len() as u64 % frame_bytes, 0, "whole frames");
    let frames: Vec<RgbaImage> = bytes
        .chunks_exact(frame_bytes as usize)
        .map(|f| RgbaImage {
            width: crate::SIZE.0,
            height: crate::SIZE.1,
            pixels: f
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|p| [p[2], p[1], p[0], 255])
                .collect(),
        })
        .collect();
    let outside = |image: &RgbaImage| crate::crop(image, 0, 0, 300, 220);
    let (d, at) = max_difference(&outside(&frames[0]), &outside(&first));
    assert_eq!(d, 0, "the first recorded frame differs by {d} at {at:?}");
    // The screen's cursor is painted in where the pointer is.
    let corner = |image: &RgbaImage| crate::crop(image, 300, 220, 20, 20);
    assert_ne!(
        max_difference(&corner(&frames[0]), &corner(&first)).0,
        0,
        "no cursor"
    );
    assert!(
        frames
            .iter()
            .any(|f| max_difference(&outside(f), &outside(&second)).0 == 0),
        "no recorded frame shows the scene after the change ({} frames)",
        frames.len()
    );
    c.save(&frames[0], "wf-recorder-first");
    c.save(&second, "wf-recorder-second");
}

/// Kills a tool that is still running when a test fails.
struct KillOnDrop(Option<std::process::Child>);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
