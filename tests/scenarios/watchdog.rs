//! The test watchdog: a test that blocks makes the test process fail with
//! a report and backtraces instead of hanging.

use std::{process::Command, time::Duration};

use crate::{harness::ChildProcess, support::watchdog::Watch};

/// Blocks on purpose, when the test below runs it; otherwise does nothing.
#[test]
#[ignore = "run by watchdog_stops_a_stuck_test"]
fn a_stuck_test_for_the_watchdog() {
    if std::env::var_os("LIMEN_TEST_WATCHDOG_TARGET").is_none() {
        return;
    }
    let _watch = Watch::new("blocking on purpose");
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn watchdog_stops_a_stuck_test() {
    let mut command = Command::new(std::env::current_exe().expect("the test binary"));
    command
        .args([
            "--exact",
            "watchdog::a_stuck_test_for_the_watchdog",
            "--ignored",
            "--nocapture",
        ])
        .env("LIMEN_TEST_WATCHDOG", "2")
        .env("LIMEN_TEST_WATCHDOG_TARGET", "1")
        .stderr(std::process::Stdio::piped());
    let mut stuck = ChildProcess::spawn(command);
    let status = stuck.wait(Duration::from_secs(240));
    let stderr = stuck.stderr();
    assert!(!status.success(), "the stuck test passed: {stderr}");
    for expected in [
        "test watchdog: no progress for 2s",
        "STUCK watchdog::a_stuck_test_for_the_watchdog: blocking on purpose",
        "--- threads (from /proc) ---",
        "--- backtraces ---",
        "test watchdog: dump saved to",
    ] {
        assert!(
            stderr.contains(expected),
            "{expected:?} is not in the watchdog's report:\n{stderr}"
        );
    }
}
