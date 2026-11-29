//! Starting xwayland-satellite, with a test double in its place: the display
//! and the socket it is given, a restart when it exits, and that it goes
//! away with the compositor.

use std::time::Duration;

use limen::xwayland::XwaylandOptions;

use crate::harness::Compositor;

/// A stand-in for xwayland-satellite that writes its argument and
/// `WAYLAND_DISPLAY` to `log`, then waits to be stopped.
fn fake_satellite(dir: &std::path::Path, log: &std::path::Path) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("fake-satellite");
    std::fs::write(
        &path,
        format!(
            "#!/bin/sh\necho \"$1 $WAYLAND_DISPLAY ${{DISPLAY:-none}}\" >> {}\nexec sleep 600\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{pid}")).exists()
        && !std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|s| s.split_whitespace().nth(2) == Some("Z"))
}

#[test]
fn satellite_is_started_restarted_and_stopped() {
    let scratch = std::env::temp_dir().join(format!("limen-fake-sat-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let log = scratch.join("log");
    let command = fake_satellite(&scratch, &log);
    let mut c = Compositor::start_with("xwayland", |o| {
        o.clients.xwayland = Some(XwaylandOptions {
            command: command.to_string_lossy().into_owned(),
            display: Some(97),
        });
    });
    let socket = c.state.socket_path.clone();
    let lines = |log: &std::path::Path| -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    c.run_until("the satellite to start", |_| !lines(&log).is_empty());
    assert_eq!(
        lines(&log),
        [format!(":97 {} none", socket.display())],
        "the display, limen's socket, and no DISPLAY of its own"
    );
    assert_eq!(c.state.debug_state()["xwayland"]["display"], ":97");

    // It dies: limen starts it again on the same display.
    let first = c.state.clients.xwayland.as_ref().unwrap().pid().unwrap();
    unsafe {
        libc::kill(first as i32, libc::SIGKILL);
    }
    c.run_until("the restart", |_| lines(&log).len() == 2);
    c.run_for(Duration::from_millis(50));
    let second = c.state.clients.xwayland.as_ref().unwrap().pid().unwrap();
    assert_ne!(first, second);
    assert!(alive(second));

    // It goes away with the compositor.
    drop(c);
    assert!(!alive(second), "the satellite outlived limen");
    let _ = std::fs::remove_dir_all(&scratch);
}
