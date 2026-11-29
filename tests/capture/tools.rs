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
        eprintln!("skipping: grim is not installed");
        return None;
    };
    let path = harness::artifacts_dir().join(format!("capture-grim-{label}.png"));
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let socket = c.socket_path();
    let mut child = Command::new(grim)
        .args(args)
        .arg(&path)
        .env("WAYLAND_DISPLAY", &socket)
        .env("XDG_RUNTIME_DIR", socket.parent().unwrap())
        .env_remove("WAYLAND_SOCKET")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("starting grim");
    let mut status = None;
    c.run_until("grim to finish", |_| {
        status = child.try_wait().expect("waiting for grim");
        status.is_some()
    });
    let output = child.wait_with_output().expect("grim's output");
    assert!(
        status.unwrap().success(),
        "grim failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(RgbaImage::load_png(&path).expect("reading grim's picture"))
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
