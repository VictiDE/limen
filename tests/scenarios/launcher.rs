//! The launcher channel (`--launcher-fd`, `protocol::launcher`) as the
//! session launcher sees it: replies, the launcher going away, read errors,
//! and the binary's capability probes and exit status. The lock's side
//! (`L`/`U`, a launcher gone while locked, the state file) is in
//! `tests/lock`.

use std::{
    os::{fd::AsRawFd, unix::process::CommandExt},
    process::Command,
    time::{Duration, Instant},
};

use limen::protocol::launcher::{MAX_READ_FAILURES, REPLY_REFUSED, ROLE_WM};

use crate::harness::{ChildProcess, Compositor, LAVAPIPE_ICD, RuntimeDir, TIMEOUT, software_gpu};

/// Each handed-in client is answered with its role, anything else with
/// `?`; a launcher that never reads loses nothing.
#[test]
fn the_launcher_hears_which_clients_were_taken() {
    let mut c = Compositor::start_launched("launcher-replies", |_| {});
    assert!(c.launcher_replies().is_empty(), "nothing said before asked");
    c.connect_wm();
    assert_eq!(c.launcher_replies(), [ROLE_WM]);
    // An unknown role: refused, its descriptor closed.
    let (client, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    limen::protocol::launcher::send_client(c.launcher_channel(), b'x', &theirs).unwrap();
    drop(theirs);
    assert_eq!(c.launcher_replies(), [REPLY_REFUSED]);
    client.set_nonblocking(true).unwrap();
    c.dispatch(Duration::from_millis(10));
    let mut byte = [0u8; 1];
    assert!(
        matches!(rustix::io::read(&client, &mut byte), Ok(0)),
        "the refused client's connection was not closed"
    );
    // A role byte without a descriptor.
    rustix::io::write(c.launcher_channel(), b"w").unwrap();
    assert_eq!(c.launcher_replies(), [REPLY_REFUSED]);
    assert!(!c.state.launcher_lost());
}

/// The launcher closing its channel: no window manager or lock program can
/// come any more, so limen stops (status 4 for the binary).
#[test]
fn limen_stops_when_the_launcher_is_gone() {
    let mut c = Compositor::start_launched("launcher-gone", |o| o.fallback_placement = true);
    c.connect_wm();
    c.dispatch(Duration::from_millis(10));
    assert!(!c.state.launcher_lost());
    c.close_launcher();
    c.dispatch(Duration::from_millis(10));
    assert!(
        c.state.launcher_lost(),
        "limen goes on without its launcher"
    );
}

/// Kiosk mode: the program decides how long limen runs, not the launcher.
#[test]
fn a_kiosk_outlives_its_launcher() {
    let mut c = Compositor::start_launched("launcher-gone-kiosk", |o| o.kiosk = true);
    c.close_launcher();
    c.dispatch(Duration::from_millis(10));
    assert!(!c.state.launcher_lost());
    assert!(c.state.launcher.as_ref().unwrap().gone);
}

/// A read error pauses the channel and it is read again after a back-off:
/// the window manager handed in meanwhile still arrives. Errors in a row up
/// to the limit make the channel count as gone.
#[test]
fn read_errors_are_retried_then_count_as_gone() {
    let mut c = Compositor::start_launched("launcher-errors", |o| o.fallback_placement = true);
    c.state.launcher.as_mut().unwrap().fail_reads = 2;
    let start = Instant::now();
    c.connect_wm();
    // 250 ms, then 500 ms.
    assert!(start.elapsed() >= Duration::from_millis(700));
    assert!(!c.state.launcher_lost());
    assert_eq!(c.launcher_replies(), [ROLE_WM]);

    let launcher = c.state.launcher.as_mut().unwrap();
    launcher.failures = MAX_READ_FAILURES - 1;
    launcher.fail_reads = 1;
    rustix::io::write(c.launcher_channel(), b"?").unwrap();
    c.dispatch(Duration::from_millis(10));
    assert!(c.state.launcher_lost());
}

fn limen_binary() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_limen"));
    command
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("LIMEN_SOCKET")
        .env("RUST_LOG", "warn")
        .env("LIMEN_GPU_ERRORS_FATAL", "1");
    if software_gpu() {
        command.env("VK_ICD_FILENAMES", LAVAPIPE_ICD);
    }
    command
}

/// The capability probes: `--version` and `--features` on standard output
/// with status 0; `--help` as before.
#[test]
fn the_binary_says_what_it_can() {
    let version = limen_binary().arg("--version").output().unwrap();
    assert!(version.status.success(), "{version:?}");
    let text = String::from_utf8(version.stdout).unwrap();
    // `limen X.Y.Z (VictiDE X.Y.Z, REVISION)`: the crate's version is VictiDE's
    // (src/victi_version.rs), REVISION a short commit, `-dirty` or `unknown`.
    let v = env!("CARGO_PKG_VERSION");
    let head = format!("limen {v} (VictiDE {v}, ");
    let revision = text
        .trim()
        .strip_prefix(&head)
        .and_then(|r| r.strip_suffix(')'));
    let hash = revision.map(|r| r.strip_suffix("-dirty").unwrap_or(r));
    assert!(
        revision == Some("unknown")
            || hash.is_some_and(|h| h.len() == 7 && h.bytes().all(|b| b.is_ascii_hexdigit())),
        "{text}"
    );

    let features = limen_binary().arg("--features").output().unwrap();
    assert!(features.status.success(), "{features:?}");
    assert!(features.stderr.is_empty());
    let text = String::from_utf8(features.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    for feature in [
        "launcher-fd",
        "launcher-replies",
        "launcher-gone-exit",
        "state-file",
        "kiosk",
    ] {
        assert!(lines.contains(&feature), "{feature} missing: {lines:?}");
    }

    let help = limen_binary().arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&help.stderr).contains("--launcher-fd"));
}

/// The binary with a launcher channel: the state file is announced and
/// says `unlocked`; the launcher closing its end makes limen exit with 4.
#[test]
fn the_binary_exits_with_4_when_its_launcher_is_gone() {
    let runtime_dir = RuntimeDir::new("cli-launcher");
    let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
    let raw = theirs.as_raw_fd();
    let mut command = limen_binary();
    command.env("XDG_RUNTIME_DIR", runtime_dir.path()).args([
        "--backend",
        "headless",
        "--socket",
        "limen-launcher",
        "--size",
        "64x64",
        "--launcher-fd",
        "10",
    ]);
    // Only this child gets the channel, as descriptor 10 (dup2 to itself,
    // when it is 10 already, keeps close-on-exec: cleared explicitly).
    // SAFETY: dup2 and fcntl are async-signal-safe.
    unsafe {
        command.pre_exec(move || {
            if libc::dup2(raw, 10) < 0 || libc::fcntl(10, libc::F_SETFD, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut limen = ChildProcess::spawn_echoing_stderr(command);
    drop(theirs);
    let deadline = Instant::now() + TIMEOUT;
    let state_file = loop {
        if let Some(line) = limen
            .lines()
            .iter()
            .find_map(|l| l.strip_prefix("LIMEN_STATE_FILE=").map(str::to_string))
        {
            break line;
        }
        if let Some(status) = limen.try_wait() {
            panic!("limen exited with {status}: {}", limen.stderr());
        }
        assert!(Instant::now() < deadline, "no LIMEN_STATE_FILE line");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(limen.has_line("LIMEN_WM_DISPLAY="));
    assert_eq!(
        state_file,
        runtime_dir
            .path()
            .join("limen-launcher.state")
            .display()
            .to_string()
    );
    assert_eq!(std::fs::read_to_string(&state_file).unwrap(), "unlocked\n");
    drop(ours);
    let status = limen.wait(TIMEOUT);
    assert_eq!(status.code(), Some(4), "limen exited with {status}");
    // The state file stays for whoever started limen.
    assert_eq!(std::fs::read_to_string(&state_file).unwrap(), "unlocked\n");
}
