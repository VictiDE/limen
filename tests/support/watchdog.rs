//! A watchdog for tests that block.
//!
//! The harness's waits have their own timeouts, but only between turns of
//! the loop: a call that never returns (a GPU wait, device creation, a
//! teardown inside the driver) would hang the whole test binary. Every
//! [`Watch`] is a heartbeat: the harness beats it on every turn of the
//! compositor's loop and names what it is doing (its phase). When a watch
//! has not beaten for [`limit`] (90 s, or `LIMEN_TEST_WATCHDOG` seconds),
//! a watchdog thread prints which tests are stuck and in what, dumps the
//! backtraces of every thread of the process (with `gdb` or `eu-stack` if
//! installed, otherwise the kernel's view of each thread from `/proc`),
//! saves the dump under `target/scenarios/`, and kills the process, so the
//! run fails with a reason instead of hanging.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

struct Entry {
    test: String,
    phase: &'static str,
    last_beat: Instant,
}

static ENTRIES: Mutex<BTreeMap<u64, Entry>> = Mutex::new(BTreeMap::new());
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
static STARTED: OnceLock<()> = OnceLock::new();

/// How long a watch may go without a beat.
pub fn limit() -> Duration {
    std::env::var("LIMEN_TEST_WATCHDOG")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .map_or(Duration::from_secs(90), Duration::from_secs)
}

/// A heartbeat of one test; removed when dropped.
#[derive(Debug)]
pub struct Watch {
    id: u64,
}

impl Watch {
    /// Starts watching the current test, in `phase`.
    pub fn new(phase: &'static str) -> Self {
        STARTED.get_or_init(start_watchdog);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let test = std::thread::current()
            .name()
            .unwrap_or("<unnamed thread>")
            .to_string();
        lock().insert(
            id,
            Entry {
                test,
                phase,
                last_beat: Instant::now(),
            },
        );
        Self { id }
    }

    /// Records progress.
    pub fn beat(&self) {
        if let Some(entry) = lock().get_mut(&self.id) {
            entry.last_beat = Instant::now();
        }
    }

    /// Records progress and what the test does from now on.
    pub fn phase(&self, phase: &'static str) {
        set_phase(self.id, phase);
    }

    /// A value that switches this watch to `phase` when it is dropped: put
    /// it first in a struct to name what the struct's teardown does.
    pub fn phase_on_drop(&self, phase: &'static str) -> PhaseOnDrop {
        PhaseOnDrop { id: self.id, phase }
    }
}

/// See [`Watch::phase_on_drop`].
#[derive(Debug)]
pub struct PhaseOnDrop {
    id: u64,
    phase: &'static str,
}

impl Drop for PhaseOnDrop {
    fn drop(&mut self) {
        set_phase(self.id, self.phase);
    }
}

fn set_phase(id: u64, phase: &'static str) {
    if let Some(entry) = lock().get_mut(&id) {
        entry.last_beat = Instant::now();
        entry.phase = phase;
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        lock().remove(&self.id);
    }
}

fn lock() -> std::sync::MutexGuard<'static, BTreeMap<u64, Entry>> {
    // A test that panicked while holding the lock must not stop the others.
    ENTRIES.lock().unwrap_or_else(|e| e.into_inner())
}

fn start_watchdog() {
    // Under `kernel.yama.ptrace_scope = 1` only ancestors may trace a
    // process; this lets the debugger the watchdog starts (a child) and a
    // person's `gdb -p` attach.
    let _ = rustix::process::set_ptracer(rustix::process::PTracer::Any);
    let limit = limit();
    std::thread::Builder::new()
        .name("test watchdog".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let report = {
                    let entries = lock();
                    let now = Instant::now();
                    if !entries
                        .values()
                        .any(|e| now.duration_since(e.last_beat) >= limit)
                    {
                        continue;
                    }
                    let mut report = format!(
                        "\n=== test watchdog: no progress for {}s; stopping the test process ===\n",
                        limit.as_secs()
                    );
                    for entry in entries.values() {
                        let idle = now.duration_since(entry.last_beat).as_secs_f32();
                        let mark = if idle >= limit.as_secs_f32() {
                            "STUCK"
                        } else {
                            "alive"
                        };
                        let _ = writeln!(
                            report,
                            "  {mark} {}: {} (last progress {idle:.1}s ago)",
                            entry.test, entry.phase
                        );
                    }
                    report
                };
                fire(&report);
            }
        })
        .expect("starting the test watchdog");
}

/// Prints `report` and a dump of every thread, then kills the process.
fn fire(report: &str) -> ! {
    // Straight to the file descriptor: libtest captures `eprintln!` of test
    // threads and of threads they spawn, and would never print it.
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(report.as_bytes());
    let pid = std::process::id();
    let mut threads = String::new();
    threads.push_str("\n--- threads (from /proc) ---\n");
    threads.push_str(&proc_threads(pid));
    threads.push_str("\n--- backtraces ---\n");
    threads.push_str(&backtraces(pid));
    let path = save_dump(pid, &format!("{report}{threads}"));
    let _ = stderr.write_all(threads.as_bytes());
    let _ = writeln!(
        stderr,
        "=== test watchdog: dump saved to {}; killing process {pid} ===",
        path.as_deref()
            .map_or("<nowhere>".into(), |p| p.display().to_string()),
    );
    let _ = stderr.flush();
    // SIGKILL rather than exit or abort: stuck driver threads can make exit
    // handlers block, and a core dump of a GPU process takes long.
    let _ = rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::KILL);
    std::process::abort();
}

/// Name, kernel wait channel and current system call of every thread.
fn proc_threads(pid: u32) -> String {
    let mut out = String::new();
    let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return "cannot read /proc\n".into();
    };
    let mut tids: Vec<_> = tasks.flatten().map(|t| t.path()).collect();
    tids.sort();
    for task in tids {
        let read = |name: &str| {
            std::fs::read_to_string(task.join(name))
                .map(|s| s.trim().to_string())
                .unwrap_or_else(|_| "?".into())
        };
        let syscall = read("syscall");
        let syscall: Vec<&str> = syscall.split(' ').take(3).collect();
        let _ = writeln!(
            out,
            "{:>8} {:<24} wchan={:<24} syscall={}",
            task.file_name().unwrap_or_default().to_string_lossy(),
            read("comm"),
            read("wchan"),
            syscall.join(" ")
        );
    }
    out
}

/// All threads' backtraces from gdb, or eu-stack, if either is installed.
fn backtraces(pid: u32) -> String {
    let pid = pid.to_string();
    let tools: [(&str, Vec<&str>); 2] = [
        (
            "gdb",
            vec![
                "-p",
                &pid,
                "-batch",
                "-nx",
                "-ex",
                "set pagination off",
                "-ex",
                "thread apply all bt",
            ],
        ),
        ("eu-stack", vec!["-p", &pid]),
    ];
    let mut tried = Vec::new();
    for (tool, args) in tools {
        match run_with_timeout(tool, &args, Duration::from_secs(120)) {
            Some(out) if out.contains("#0") || out.contains("#1") => {
                return format!("({tool})\n{out}");
            }
            Some(out) => tried.push(format!("{tool}: {}", out.trim())),
            None => tried.push(format!("{tool}: not available or timed out")),
        }
    }
    format!(
        "no backtraces: {}\n(install gdb or elfutils for backtraces)\n",
        tried.join("; ")
    )
}

fn run_with_timeout(tool: &str, args: &[&str], timeout: Duration) -> Option<String> {
    let mut child = Command::new(tool)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let mut stderr = child.stderr.take()?;
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut stdout, &mut s);
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = std::io::Read::read_to_string(&mut stderr, &mut s);
        s
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = out.join().unwrap_or_default();
    let err = err.join().unwrap_or_default();
    Some(if out.trim().is_empty() { err } else { out })
}

fn save_dump(pid: u32, dump: &str) -> Option<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/scenarios");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("watchdog-{pid}.txt"));
    std::fs::write(&path, dump).ok()?;
    Some(path)
}
