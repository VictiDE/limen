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
    // The first free display, not a fixed one: test runs of other builds
    // on the same machine (same user, same /tmp) take displays too, and a
    // fixed one may be held by such a run just then.
    let mut c = Compositor::start_with("xwayland", |o| {
        o.clients.xwayland = Some(XwaylandOptions {
            command: command.to_string_lossy().into_owned(),
            display: None,
        });
    });
    let display = c.state.clients.xwayland.as_ref().unwrap().display();
    let socket = c.state.socket_path.clone();
    let lines = |log: &std::path::Path| -> Vec<String> {
        std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    };
    c.run_until("the satellite to start", |_| {
        std::fs::read_to_string(&log).is_ok_and(|l| l.ends_with('\n'))
    });
    assert_eq!(
        lines(&log),
        [format!(":{display} {} none", socket.display())],
        "the display, limen's socket, and no DISPLAY of its own"
    );
    assert_eq!(
        c.state.debug_state()["xwayland"]["display"],
        format!(":{display}")
    );

    // Watched through its pidfd: nothing looks at it while it runs. A
    // timer looked every 500 ms for the life of limen, two wake-ups a
    // second of a session at rest (found in a soak run).
    c.settle();
    let switches = || -> u64 {
        std::fs::read_to_string("/proc/thread-self/status")
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("voluntary_ctxt_switches"))
            .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
            .sum()
    };
    let (before, since) = (switches(), std::time::Instant::now());
    while let Some(left) = Duration::from_secs(3).checked_sub(since.elapsed()) {
        c.dispatch(left);
    }
    let woke = switches() - before;
    assert!(
        woke <= 3,
        "limen's loop woke {woke} times in 3 s with the satellite running"
    );

    // It dies: limen starts it again on the same display.
    let first = c.state.clients.xwayland.as_ref().unwrap().pid().unwrap();
    unsafe {
        libc::kill(first as i32, libc::SIGKILL);
    }
    c.run_until("the restart", |_| {
        lines(&log).len() == 2 && std::fs::read_to_string(&log).is_ok_and(|l| l.ends_with('\n'))
    });
    c.run_for(Duration::from_millis(50));
    let second = c.state.clients.xwayland.as_ref().unwrap().pid().unwrap();
    assert_ne!(first, second);
    assert!(alive(second));

    // And again: the new one is watched too.
    unsafe {
        libc::kill(second as i32, libc::SIGKILL);
    }
    c.run_until("the second restart", |_| {
        lines(&log).len() == 3 && std::fs::read_to_string(&log).is_ok_and(|l| l.ends_with('\n'))
    });
    c.run_for(Duration::from_millis(50));
    let second = c.state.clients.xwayland.as_ref().unwrap().pid().unwrap();
    assert!(alive(second));

    // It goes away with the compositor.
    drop(c);
    assert!(!alive(second), "the satellite outlived limen");
    let _ = std::fs::remove_dir_all(&scratch);
}

/// The X display's sockets are limen's. A display
/// whose abstract socket another program holds (another user could bind
/// it, and the session's X clients, which try it first, would connect
/// there) is skipped; limen's path socket is mode 0700; its abstract socket
/// refuses connections (X clients then use the path); the satellite gets
/// the listening socket (`-listenfd`) and binds none of its own; all of it
/// goes with limen.
#[test]
fn the_x_display_sockets_are_limens_own() {
    use std::os::unix::net::{SocketAddr, UnixListener, UnixStream};
    use std::os::{linux::net::SocketAddrExt, unix::fs::PermissionsExt};
    let scratch = std::env::temp_dir().join(format!("limen-fake-sat-m8-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();
    let log = scratch.join("log");
    let command = scratch.join("fake-satellite");
    std::fs::write(
        &command,
        format!(
            "#!/bin/sh\necho \"$*\" >> {}\nexec sleep 600\n",
            log.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o755)).unwrap();

    // The display limen would have taken: its abstract name held by
    // someone else (a squatter: listening, as an X server would).
    let squatted = limen::xwayland::free_display(std::path::Path::new("/tmp"), 0).unwrap();
    let name = format!("/tmp/.X11-unix/X{squatted}");
    let squatter =
        UnixListener::bind_addr(&SocketAddr::from_abstract_name(name.as_bytes()).unwrap())
            .expect("squatting the abstract name");
    let mut c = Compositor::start_with("xwayland-sockets", |o| {
        o.clients.xwayland = Some(XwaylandOptions {
            command: command.to_string_lossy().into_owned(),
            display: None,
        });
    });
    let display = c.state.clients.xwayland.as_ref().unwrap().display();
    assert_ne!(
        display, squatted,
        "limen took a display another program holds"
    );
    let path = std::path::PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "the X socket is {mode:o}");
    assert!(std::path::Path::new(&format!("/tmp/.X{display}-lock")).exists());
    let abstract_name = format!("/tmp/.X11-unix/X{display}");
    let refused = UnixStream::connect_addr(
        &SocketAddr::from_abstract_name(abstract_name.as_bytes()).unwrap(),
    );
    assert!(
        refused.is_err(),
        "the abstract X socket accepted a connection"
    );
    // The path socket listens (the satellite's X server will accept).
    UnixStream::connect(&path).expect("connecting to the X socket");

    // The shell creates the log before it writes the line: wait for the
    // whole line, not for the file.
    c.run_until("the satellite to write its command line", |_| {
        std::fs::read_to_string(&log).is_ok_and(|l| l.ends_with('\n'))
    });
    let line = std::fs::read_to_string(&log).unwrap();
    let words: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(words[0], format!(":{display}"));
    assert_eq!(words[1], "-listenfd");
    let pid = c.state.clients.xwayland.as_ref().unwrap().pid().unwrap();
    let target = std::fs::read_link(format!("/proc/{pid}/fd/{}", words[2])).unwrap();
    assert!(
        target.to_string_lossy().starts_with("socket:"),
        "the satellite's -listenfd is {target:?}"
    );

    drop(c);
    assert!(!path.exists(), "the X socket outlived limen");
    assert!(!std::path::Path::new(&format!("/tmp/.X{display}-lock")).exists());
    drop(squatter);
    let _ = std::fs::remove_dir_all(&scratch);
}
