//! Tests that cannot run here say so where it is seen, and are counted.
//!
//! Rust's test harness knows no "skipped": a test that needs what this
//! machine lacks (a GPU that imports dmabufs, a program such as grim)
//! returns early and counts as passed, so a lavapipe-only run looked
//! entirely green. Now every skip
//!
//! - is written to the terminal at once, past the harness's capture of a
//!   passing test's output: `SKIPPED <test>: <why>`;
//! - is appended to `target/test-skips/<target>.txt` (one line each,
//!   `<test>\t<need>\t<why>`; the file is started afresh by the first skip
//!   of each run of the target), which a CI job counts;
//! - is counted, and the test process says at its end
//!   `SKIPPED: <n> test(s) of <target>`.
//!
//! With `LIMEN_TEST_REQUIRE_GPU=1` (a CI job on a GPU host), a test skipped
//! for want of a GPU feature fails instead.

#![allow(dead_code)]

use std::{
    io::Write,
    path::PathBuf,
    sync::{
        Mutex, Once,
        atomic::{AtomicUsize, Ordering},
    },
};

/// What a skipped test needed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// A GPU (or a GPU feature): fatal with `LIMEN_TEST_REQUIRE_GPU=1`.
    Gpu,
    /// A program or an environment variable the test runs with.
    Program,
    /// Part of a test (one format of several): noted, never fatal.
    Part,
    /// What the device is rather than what it lacks (a card too fast for a
    /// test's slow shader): counted, never fatal.
    Driver,
}

static SKIPPED: AtomicUsize = AtomicUsize::new(0);
static FILE: Mutex<Option<std::fs::File>> = Mutex::new(None);
static SUMMARY: Once = Once::new();

/// The test target's name: the binary's, without Cargo's hash.
fn target_name() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    let stem = exe
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    match stem.rsplit_once('-') {
        Some((name, hash)) if hash.chars().all(|c| c.is_ascii_hexdigit()) => name.to_string(),
        _ => stem,
    }
}

fn skips_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-skips")
}

extern "C" fn summary() {
    let n = SKIPPED.load(Ordering::Relaxed);
    if n > 0 {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED: {n} test(s) of {} (see {})",
            target_name(),
            skips_dir().join(format!("{}.txt", target_name())).display()
        );
    }
}

/// Records that `test` stops here for want of `need` (`why`). The caller
/// returns right after.
#[track_caller]
pub fn skip(test: &str, need: Need, why: &str) {
    if need == Need::Gpu && std::env::var("LIMEN_TEST_REQUIRE_GPU").is_ok_and(|v| v == "1") {
        panic!("{test} needs a GPU feature this run lacks (LIMEN_TEST_REQUIRE_GPU=1): {why}");
    }
    if need != Need::Part {
        SKIPPED.fetch_add(1, Ordering::Relaxed);
        SUMMARY.call_once(|| {
            // SAFETY: registers a plain function that only writes to stderr.
            unsafe { libc::atexit(summary) };
        });
    }
    // Not `eprintln!`: the harness captures that for a passing test.
    let what = if need == Need::Part {
        "PARTLY SKIPPED"
    } else {
        "SKIPPED"
    };
    let _ = writeln!(std::io::stderr(), "{what} {test}: {why}");
    let mut file = FILE.lock().unwrap_or_else(|e| e.into_inner());
    if file.is_none() {
        let _ = std::fs::create_dir_all(skips_dir());
        *file = std::fs::File::create(skips_dir().join(format!("{}.txt", target_name()))).ok();
    }
    if let Some(f) = file.as_mut() {
        let _ = writeln!(f, "{test}\t{need:?}\t{why}");
    }
}

/// [`skip`] for want of a GPU feature.
#[track_caller]
pub fn gpu(test: &str, why: &str) {
    skip(test, Need::Gpu, why);
}

/// [`skip`]: what the test needs does not happen on this device.
#[track_caller]
pub fn driver(test: &str, why: &str) {
    skip(test, Need::Driver, why);
}

/// [`skip`] for want of a program or setting.
#[track_caller]
pub fn program(test: &str, why: &str) {
    skip(test, Need::Program, why);
}
