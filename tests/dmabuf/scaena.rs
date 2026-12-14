//! A real client: scaena, the VictiDE shell runtime (wgpu on Vulkan), shows
//! the bar scene of victi-shell as a layer surface, in dmabufs it allocates
//! itself.
//!
//! Needs two paths, else the test says why and passes:
//!
//! - `LIMEN_SCAENA`: the scaena binary (`cargo build --release` in scaena);
//! - `LIMEN_SCENES`: a victi-shell checkout (its `bar/bar.scn`).
//!
//! The picture goes to `target/scenarios/dmabuf-scaena-bar.png`.

use std::{path::PathBuf, process::Command, time::Duration};

use limen::state::DEFAULT_BACKGROUND;

use crate::{
    gpu_turn,
    harness::{ChildProcess, Compositor},
    importer, skip_without_dmabuf,
};

fn path_from_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

#[test]
fn scaena_bar_in_dmabufs() {
    let (Some(scaena), Some(scenes)) =
        (path_from_env("LIMEN_SCAENA"), path_from_env("LIMEN_SCENES"))
    else {
        crate::support::skip::program(
            "scaena_bar_in_dmabufs",
            "set LIMEN_SCAENA to the scaena binary and LIMEN_SCENES to a victi-shell checkout",
        );
        return;
    };
    let _turn = gpu_turn();
    let size = (1280, 120);
    let mut compositor = Compositor::start_with("dmabuf-scaena", |o| o.size = size);
    if skip_without_dmabuf(&compositor, "scaena_bar_in_dmabufs") {
        return;
    }
    let runtime = compositor.socket_path().parent().unwrap().to_path_buf();
    let mut command = Command::new(&scaena);
    command
        .arg("--scene")
        .arg(scenes.join("bar/bar.scn"))
        .args(["--answer-as", "limen-dmabuf-test-bar", "--no-hud"])
        .env("XDG_RUNTIME_DIR", &runtime)
        .env("WAYLAND_DISPLAY", &compositor.state.socket_name)
        .env_remove("WAYLAND_SOCKET")
        .env_remove("DISPLAY")
        // Its frames of its own are said only while debugging: "N frames of
        // our own ... handed to the compositor", on the card or in shared
        // memory.
        .env("PLEAMAR_DEBUG", "1")
        // No session bus: scaena would otherwise ask the desktop portal.
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/no-session-bus", runtime.display()),
        );
    let mut process = ChildProcess::spawn(command);

    compositor.run_until("scaena's bar to show in a dmabuf", |c| {
        c.state.scene.layers().any(|l| l.mapped)
            && importer(c).imports() > 0
            && c.state.frame_is_current()
    });
    // Let the clock lay itself out (its first frames change).
    compositor.run_for(Duration::from_secs(2));
    compositor.settle();
    let frame = compositor.frame();
    let path = compositor.save(&frame, "bar");
    eprintln!("scaena's bar: {}", path.display());
    let lines = process.lines();
    eprintln!("scaena said: {lines:#?}");
    process.terminate();

    // The bar covers the top 40 rows; below it is the background.
    let background = DEFAULT_BACKGROUND.to_array();
    let differs = |y: u32| {
        (0..size.0).any(|x| {
            let p = frame.pixel(x, y);
            p[..3]
                .iter()
                .zip(background)
                .any(|(a, b)| a.abs_diff(b) > 2)
        })
    };
    assert!(differs(20), "the bar's row 20 is all background");
    assert!(!differs(80), "something is drawn below the bar");
    // On the card, not in shared memory (which it says with why).
    let own = lines
        .iter()
        .filter(|l| l.contains("frames of our own") && l.contains("handed to the compositor"))
        .collect::<Vec<_>>();
    assert!(
        !own.is_empty() && own.iter().all(|l| !l.contains("in shared memory")),
        "scaena did not use its own dmabufs: {own:?} of {lines:?}"
    );
}
