//! The scenario harness: a headless limen inside the test process, stub
//! clients as child processes, and helpers to wait for a state and look at
//! frames.
//!
//! Each compositor gets a private runtime directory under
//! `/tmp/victi-test-limen-*` with its own socket, so tests run in parallel.
//! Rendering uses a software Vulkan adapter (lavapipe), a device per
//! compositor, unless `LIMEN_TEST_GPU=hardware` is set; then all
//! compositors of the test process share one device on the GPU
//! ([`hardware_gpu`]).
//!
//! Every compositor is watched ([`Watch`]): if a test makes no progress for
//! 90 s (a call that never returns, such as a GPU wait), the process
//! prints what each test was doing and every thread's backtrace and is
//! killed, instead of hanging the run.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use calloop::EventLoop;
use limen::{
    Limen, Options,
    render::{GpuDevice, capture::RgbaImage},
};

use crate::support::{
    vram,
    watchdog::{PhaseOnDrop, Watch},
    wm::TestWm,
};

/// How long any wait may take before the test fails.
pub const TIMEOUT: Duration = Duration::from_secs(30);

pub const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";

/// Whether tests render on lavapipe (the default) or on the real GPU.
pub fn software_gpu() -> bool {
    std::env::var("LIMEN_TEST_GPU").as_deref() != Ok("hardware")
}

/// The GPU device every compositor of this process renders with when
/// testing on the GPU; created by the first test that needs it and never
/// destroyed (the driver cleans up when the process exits).
///
/// One device per compositor hangs on NVIDIA (driver 620): a thread in
/// `vkDestroyDevice` joins one of the device's driver threads, which never
/// finishes, and every other test thread blocks on the driver's
/// process-wide lock or the Vulkan loader's lock in its next Vulkan call.
/// A compositor in a session
/// has one device for its whole life, which is what this gives each test.
/// A test that needs a second device takes [`second_gpu`].
pub fn hardware_gpu() -> Arc<GpuDevice> {
    static GPU: OnceLock<Result<Arc<GpuDevice>, String>> = OnceLock::new();
    shared_device(&GPU, "the shared GPU device")
}

/// The device of the compositors of tests that measure limen's GPU memory
/// ([`measuring_memory`]): on the GPU a device of its own, created on first
/// use and never destroyed, like [`hardware_gpu`].
fn measuring_gpu() -> Arc<GpuDevice> {
    static GPU: OnceLock<Result<Arc<GpuDevice>, String>> = OnceLock::new();
    shared_device(&GPU, "the GPU device of the memory measures")
}

thread_local! {
    /// Whether compositors this thread starts take [`measuring_gpu`].
    static MEASURING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Held by a test that measures limen's GPU memory (`render::accounting`'s
/// report, which reads the allocator of a whole device): while it lives,
/// compositors its thread starts on the GPU take a device that no other
/// test draws on, and such tests run one at a time. On the shared device
/// ([`hardware_gpu`]) the report counted what tests running beside it had
/// on the card as this one's (six `vram` tests failed run together and
/// passed alone). On lavapipe every compositor has a device of its own
/// anyway: nothing changes there.
#[allow(dead_code)] // tests/perf
pub struct MeasuringMemory {
    _turn: Option<std::sync::MutexGuard<'static, ()>>,
}

#[allow(dead_code)] // tests/perf
pub fn measuring_memory() -> MeasuringMemory {
    static TURN: Mutex<()> = Mutex::new(());
    if software_gpu() {
        return MeasuringMemory { _turn: None };
    }
    let turn = TURN.lock().unwrap_or_else(|e| e.into_inner());
    MEASURING.with(|m| m.set(true));
    MeasuringMemory { _turn: Some(turn) }
}

impl Drop for MeasuringMemory {
    fn drop(&mut self) {
        MEASURING.with(|m| m.set(false));
    }
}

/// A second device of this process, independent of the compositors' one:
/// what a client's driver, or a reader of exported dmabufs, would be. On
/// the GPU it is created on first use and never destroyed, like
/// [`hardware_gpu`] (so a test process has at most three, with
/// [`measuring_gpu`]); on lavapipe each call opens a new one.
pub fn second_gpu() -> Arc<GpuDevice> {
    static GPU: OnceLock<Result<Arc<GpuDevice>, String>> = OnceLock::new();
    if software_gpu() {
        return Arc::new(GpuDevice::new_headless_bounded(true).expect("a second lavapipe device"));
    }
    shared_device(&GPU, "the second shared GPU device")
}

/// The device for a test that draws without a compositor: [`hardware_gpu`]
/// on the GPU, a new lavapipe device otherwise.
pub fn test_gpu() -> Arc<GpuDevice> {
    if software_gpu() {
        return Arc::new(GpuDevice::new_headless_bounded(true).expect("a lavapipe device"));
    }
    hardware_gpu()
}

/// Opens a device for `cell` once per process, waiting for video memory
/// if other processes hold it ([`vram`]). Shared devices are opened one at
/// a time. A failure is kept: every later test fails at once with it.
fn shared_device(cell: &OnceLock<Result<Arc<GpuDevice>, String>>, what: &str) -> Arc<GpuDevice> {
    static OPENING: Mutex<()> = Mutex::new(());
    let device = cell.get_or_init(|| {
        let _one_at_a_time = OPENING.lock().unwrap_or_else(|e| e.into_inner());
        vram::retry_while_out_of_memory(what, vram::PATIENCE, || {
            GpuDevice::new_headless_bounded(false)
        })
        .map(Arc::new)
    });
    match device {
        Ok(device) => Arc::clone(device),
        Err(err) => panic!("creating {what}: {err}"),
    }
}

/// Whether tests keep limen's real hold timeouts (`LIMEN_TEST_REAL_HOLDS=1`)
/// instead of the harness's generous 2 s.
pub fn real_holds() -> bool {
    std::env::var("LIMEN_TEST_REAL_HOLDS").is_ok_and(|v| v == "1")
}

pub fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_test_writer()
        .try_init();
}

/// A private directory, removed when dropped.
pub struct RuntimeDir(PathBuf);

impl RuntimeDir {
    pub fn new(name: &str) -> Self {
        let path = PathBuf::from(format!(
            "/tmp/victi-test-limen-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("creating the runtime dir");
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod the runtime dir");
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for RuntimeDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A child process whose stdout lines are collected.
pub struct ChildProcess {
    child: Child,
    lines: Arc<Mutex<Vec<String>>>,
    /// Its stderr, if the command piped it; read until it closes.
    stderr: Option<std::thread::JoinHandle<String>>,
}

impl ChildProcess {
    pub fn spawn(command: Command) -> Self {
        Self::spawn_with(command, false)
    }

    /// [`Self::spawn`], with stderr kept for [`Self::stderr`] and also
    /// passed on to the test's stderr as it comes.
    #[allow(dead_code)] // tests/nested
    pub fn spawn_echoing_stderr(mut command: Command) -> Self {
        command.stderr(Stdio::piped());
        Self::spawn_with(command, true)
    }

    fn spawn_with(mut command: Command, echo_stderr: bool) -> Self {
        command.stdout(Stdio::piped()).stdin(Stdio::null());
        let mut child = command.spawn().expect("spawning a child process");
        let stdout = child.stdout.take().unwrap();
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&lines);
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                sink.lock().unwrap().push(line);
            }
        });
        let stderr = child.stderr.take().map(|stderr| {
            std::thread::spawn(move || {
                let mut text = String::new();
                for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                    if echo_stderr {
                        // Straight to the fd, as an inherited stderr would.
                        let _ = std::io::Write::write_all(
                            &mut std::io::stderr(),
                            format!("{line}\n").as_bytes(),
                        );
                    }
                    text.push_str(&line);
                    text.push('\n');
                }
                text
            })
        });
        Self {
            child,
            lines,
            stderr,
        }
    }

    /// Its process id.
    #[allow(dead_code, reason = "used by the client tests only")]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Everything the process wrote to stderr, if the command piped it.
    /// Waits until the pipe closes: call it after [`Self::wait`].
    pub fn stderr(&mut self) -> String {
        self.stderr
            .take()
            .map(|reader| reader.join().unwrap_or_default())
            .unwrap_or_default()
    }

    /// Every line printed so far.
    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }

    pub fn has_line(&self, line: &str) -> bool {
        self.lines.lock().unwrap().iter().any(|l| l == line)
    }

    pub fn pid(&self) -> rustix::process::Pid {
        rustix::process::Pid::from_child(&self.child)
    }

    pub fn terminate(&mut self) {
        let _ = rustix::process::kill_process(self.pid(), rustix::process::Signal::TERM);
    }

    /// The exit status, if the process has exited.
    #[allow(dead_code)] // tests/nested
    pub fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.child.try_wait().expect("waiting for a child")
    }

    /// Waits for the process to exit; kills it after `timeout`.
    pub fn wait(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().expect("waiting for a child") {
                return status;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                return self.child.wait().expect("waiting for a killed child");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.terminate();
            self.wait(Duration::from_secs(2));
        }
    }
}

/// A headless compositor driven by the test thread, with stub clients as
/// child processes and test window managers pumped after every turn.
pub struct Compositor {
    // Dropped first: the watchdog names the teardown.
    _stopping: PhaseOnDrop,
    // Clients go first so that they are stopped before the compositor.
    clients: Vec<ChildProcess>,
    pub wms: Vec<Option<TestWm>>,
    pub state: Limen,
    pub event_loop: EventLoop<'static, Limen>,
    runtime_dir: RuntimeDir,
    name: String,
    /// GPU errors are expected (a test that injects them): they are not
    /// fatal, the test looks at them itself.
    pub allow_gpu_errors: bool,
    /// The device and its count of uncaptured errors at the last check:
    /// only new ones are this compositor's (the device may be shared).
    uncaptured_seen: (u64, u64),
    /// The session launcher's end of the launcher channel, when started with
    /// one ([`Self::start_launched`]).
    launcher: Option<std::os::unix::net::UnixStream>,
    /// The shell's end of the shell channel, when started with one
    /// ([`Self::start_shelled`]).
    shell: Option<std::os::unix::net::UnixStream>,
    // Dropped last, after the compositor is gone.
    watch: Watch,
}

impl Compositor {
    /// Starts a compositor with default options and a socket named after the test.
    pub fn start(name: &str) -> Self {
        Self::start_with(name, |_| {})
    }

    /// Starts a compositor that places windows itself (`--fallback-placement`),
    /// for tests without a window manager.
    pub fn start_fallback(name: &str) -> Self {
        Self::start_with(name, |o| o.fallback_placement = true)
    }

    pub fn start_with(name: &str, configure: impl FnOnce(&mut Options)) -> Self {
        init_logging();
        let watch = Watch::new("starting the compositor (and its GPU device)");
        let runtime_dir = RuntimeDir::new(name);
        let mut options = Options {
            socket: Some(format!("limen-{name}")),
            runtime_dir: Some(runtime_dir.path().to_path_buf()),
            software_gpu: software_gpu(),
            gpu: (!software_gpu()).then(|| {
                if MEASURING.with(std::cell::Cell::get) {
                    measuring_gpu()
                } else {
                    hardware_gpu()
                }
            }),
            ..Options::default()
        };
        // Holds end with the window manager's update; generous timeouts keep
        // a busy test host from ending them first. Tests of the timeouts set
        // their own. `LIMEN_TEST_REAL_HOLDS=1` keeps the real ones (300 ms),
        // to run every test at them too.
        if !real_holds() {
            options.hold_timeouts.configure = Duration::from_secs(2);
            options.hold_timeouts.buffer = Duration::from_secs(2);
            options.hold_timeouts.input = Duration::from_secs(2);
        }
        configure(&mut options);
        let event_loop = EventLoop::try_new().expect("creating the event loop");
        // A shared device's errors while the compositor starts are this
        // test's (its own device counts them for it).
        let shared = options.gpu.is_some();
        let scope = options
            .gpu
            .as_ref()
            .map(|gpu| limen::render::errors::Scope::push(&gpu.device));
        let state = Limen::new(&event_loop, options).expect("starting limen");
        let started = scope.map(|s| s.pop()).unwrap_or_default();
        assert!(
            started.is_empty(),
            "GPU error while the compositor started: {}",
            started
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        );
        // On a shared device, errors counted before are other tests'; on
        // its own, every one is this compositor's.
        let uncaptured_seen = (
            state.renderer.gpu.id,
            if shared {
                state.renderer.gpu.uncaptured_errors()
            } else {
                0
            },
        );
        watch.phase("running the test");
        Self {
            _stopping: watch.phase_on_drop("stopping the compositor"),
            clients: Vec::new(),
            wms: Vec::new(),
            state,
            event_loop,
            runtime_dir,
            name: name.to_string(),
            allow_gpu_errors: false,
            uncaptured_seen,
            launcher: None,
            shell: None,
            watch,
        }
    }

    /// Starts a compositor with a shell channel (`--shell-fd`), as the
    /// session runs it: the shell's scenes are handed in over it
    /// ([`Self::hand`]), and only those are VictiDE's own.
    #[allow(dead_code)]
    pub fn start_shelled(name: &str, configure: impl FnOnce(&mut Options)) -> Self {
        use std::os::fd::IntoRawFd;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let mut c = Self::start_with(name, |o| {
            o.shell_fd = Some(theirs.into_raw_fd());
            configure(o);
        });
        c.shell = Some(ours);
        c
    }

    /// A connection handed to the compositor over the shell channel as
    /// `role` (`limen::protocol::handing::ROLE_OWN`, `ROLE_LOOK`) with
    /// `number`; the client's end.
    #[allow(dead_code)]
    pub fn hand(&mut self, role: u8, number: u32) -> std::os::unix::net::UnixStream {
        use std::os::fd::AsFd;
        let (client, compositor) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let channel = self
            .shell
            .as_ref()
            .expect("started without a shell channel");
        limen::protocol::handing::send(channel, role, number, Some(compositor.as_fd()))
            .expect("sending over the shell channel");
        drop(compositor);
        self.dispatch(Duration::ZERO);
        client
    }

    /// The shell says it summoned the look's scene it handed in with
    /// `number` (a key of the person's opened it).
    #[allow(dead_code)]
    pub fn summon(&mut self, number: u32) {
        let channel = self
            .shell
            .as_ref()
            .expect("started without a shell channel");
        limen::protocol::handing::send(
            channel,
            limen::protocol::handing::ROLE_SUMMON,
            number,
            None,
        )
        .expect("sending over the shell channel");
        self.dispatch(Duration::ZERO);
    }

    /// [`Self::spawn_client`], with the stub client's connection handed
    /// in over the shell channel as `role` with `number` (given to it as
    /// `WAYLAND_SOCKET`), the program's file named `name` when given.
    #[allow(dead_code)]
    pub fn spawn_client_handed(&mut self, role: u8, number: u32, args: &[&str]) -> usize {
        use std::os::{fd::AsRawFd, unix::process::CommandExt};
        let end = self.hand(role, number);
        let fd = end.as_raw_fd();
        let mut command = Command::new(env!("CARGO_BIN_EXE_stub-client"));
        command
            .args(args)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_SOCKET", fd.to_string())
            .env_remove("WAYLAND_DISPLAY");
        // SAFETY: only async-signal-safe calls between fork and exec.
        unsafe {
            command.pre_exec(move || {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags < 0 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        self.clients.push(ChildProcess::spawn(command));
        drop(end);
        self.clients.len() - 1
    }

    /// Starts a compositor with a launcher channel (`--launcher-fd`), as the
    /// session launcher runs it: the window manager and the lock program
    /// are handed in over it ([`Self::launch`]); no window-manager socket.
    pub fn start_launched(name: &str, configure: impl FnOnce(&mut Options)) -> Self {
        use std::os::fd::IntoRawFd;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let mut c = Self::start_with(name, |o| {
            o.launcher_fd = Some(theirs.into_raw_fd());
            configure(o);
        });
        c.launcher = Some(ours);
        c
    }

    /// A connection handed to the compositor over the launcher channel as
    /// `role` (`limen::protocol::launcher::ROLE_WM`, `ROLE_LOCK`); the
    /// client's end.
    pub fn launch(&mut self, role: u8) -> std::os::unix::net::UnixStream {
        let (client, compositor) = std::os::unix::net::UnixStream::pair().expect("a socket pair");
        let channel = self
            .launcher
            .as_ref()
            .expect("started without a launcher channel");
        limen::protocol::launcher::send_client(channel, role, &compositor)
            .expect("sending over the launcher channel");
        drop(compositor);
        self.dispatch(Duration::ZERO);
        client
    }

    /// Whether this compositor has a launcher channel.
    pub fn launched(&self) -> bool {
        self.launcher.is_some()
    }

    /// The launcher's end of the launcher channel.
    #[allow(dead_code)]
    pub fn launcher_channel(&self) -> &std::os::unix::net::UnixStream {
        self.launcher
            .as_ref()
            .expect("started without a launcher channel")
    }

    /// The replies the compositor sent on the launcher channel since the
    /// last call (`protocol::launcher`), after a turn of its loop.
    #[allow(dead_code)]
    pub fn launcher_replies(&mut self) -> Vec<u8> {
        self.dispatch(Duration::ZERO);
        let channel = self.launcher_channel();
        let mut replies = Vec::new();
        let mut buffer = [0u8; 256];
        loop {
            match rustix::net::recv(channel, &mut buffer, rustix::net::RecvFlags::DONTWAIT) {
                Ok((0, _)) => break,
                Ok((n, _)) => replies.extend_from_slice(&buffer[..n]),
                Err(_) => break,
            }
        }
        replies
    }

    /// The launcher goes away: its end of the channel closes, and this
    /// returns once limen has seen it close. Dropping the test's end does
    /// not close the socket at once when another test of the process is
    /// starting a child just then: the child holds a copy of every
    /// descriptor until it execs (close-on-exec), which under load takes
    /// longer than one dispatch.
    #[allow(dead_code)]
    pub fn close_launcher(&mut self) {
        self.launcher = None;
        self.run_until("limen to see the launcher's channel close", |c| {
            c.state.launcher.as_ref().is_some_and(|l| l.gone)
        });
    }

    /// Starts `stub-client` with `args`; returns its index for [`Self::client`].
    pub fn spawn_client(&mut self, args: &[&str]) -> usize {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stub-client"));
        command
            .args(args)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &self.state.socket_name)
            .env_remove("WAYLAND_SOCKET");
        self.clients.push(ChildProcess::spawn(command));
        self.clients.len() - 1
    }

    /// [`Self::spawn_client`], with `env` added to its environment.
    #[allow(dead_code, reason = "used by the client tests only")]
    pub fn spawn_client_env(&mut self, args: &[&str], env: &[(&str, &str)]) -> usize {
        let mut command = Command::new(env!("CARGO_BIN_EXE_stub-client"));
        command
            .args(args)
            .envs(env.iter().copied())
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &self.state.socket_name)
            .env_remove("WAYLAND_SOCKET");
        self.clients.push(ChildProcess::spawn(command));
        self.clients.len() - 1
    }

    /// [`Self::spawn_client`], connecting only `delay` seconds after it
    /// starts (a shell sleeps, then becomes the stub client: one process).
    #[allow(dead_code, reason = "used by the client tests only")]
    pub fn spawn_client_after(&mut self, delay: &str, args: &[&str]) -> usize {
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(format!("sleep {delay}; exec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_stub-client"))
            .args(args)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &self.state.socket_name)
            .env_remove("WAYLAND_SOCKET");
        self.clients.push(ChildProcess::spawn(command));
        self.clients.len() - 1
    }

    /// [`Self::spawn_client`], with the stub client's program file named
    /// `name` (a copy in the runtime directory): a client limen takes for
    /// that program (`input::program`).
    #[allow(dead_code, reason = "used by the client tests only")]
    pub fn spawn_client_named(&mut self, name: &str, args: &[&str]) -> usize {
        let copy = self.runtime_dir.path().join(name);
        if !copy.exists() {
            // Copied by `cp`, not by this process: a child another test
            // forks meanwhile never holds the copy open for writing, which
            // would keep it from running (ETXTBSY).
            let copied = Command::new("cp")
                .arg(env!("CARGO_BIN_EXE_stub-client"))
                .arg(&copy)
                .status()
                .expect("running cp");
            assert!(copied.success(), "copying the stub client");
        }
        let mut command = Command::new(&copy);
        command
            .args(args)
            .env("XDG_RUNTIME_DIR", self.runtime_dir.path())
            .env("WAYLAND_DISPLAY", &self.state.socket_name)
            .env_remove("WAYLAND_SOCKET");
        self.clients.push(ChildProcess::spawn(command));
        self.clients.len() - 1
    }

    pub fn client(&mut self, index: usize) -> &mut ChildProcess {
        &mut self.clients[index]
    }

    /// Starts another child process (a nested compositor, its clients); it
    /// is stopped with the clients. Returns its index for [`Self::client`].
    #[allow(dead_code)] // tests/nested
    pub fn spawn_process(&mut self, command: Command) -> usize {
        self.clients.push(ChildProcess::spawn(command));
        self.clients.len() - 1
    }

    /// [`Self::spawn_process`], keeping what the process writes to stderr
    /// (and passing it on).
    #[allow(dead_code)] // tests/nested
    pub fn spawn_process_echoing_stderr(&mut self, command: Command) -> usize {
        self.clients
            .push(ChildProcess::spawn_echoing_stderr(command));
        self.clients.len() - 1
    }

    /// The compositor's private runtime directory.
    #[allow(dead_code)] // tests/nested
    pub fn runtime_dir(&self) -> &Path {
        self.runtime_dir.path()
    }

    /// Connects a test window manager to the window-manager socket; returns
    /// its index for [`Self::wm`].
    pub fn connect_wm(&mut self) -> usize {
        let wm = if self.launched() {
            let stream = self.launch(limen::protocol::launcher::ROLE_WM);
            TestWm::from_stream(stream, true).expect("connecting the window manager")
        } else {
            TestWm::connect(&self.state.wm_socket_path).expect("connecting the window manager")
        };
        self.wms.push(Some(wm));
        let index = self.wms.len() - 1;
        self.run_until("the window manager to bind", |c| c.wm(index).is_bound());
        index
    }

    pub fn wm(&mut self, index: usize) -> &mut TestWm {
        self.wms[index]
            .as_mut()
            .expect("the window manager was disconnected")
    }

    /// Closes a test window manager's connection.
    pub fn disconnect_wm(&mut self, index: usize) {
        self.wms[index] = None;
    }

    /// The path of the main socket, for clients the test connects itself.
    pub fn socket_path(&self) -> PathBuf {
        self.state.socket_path.clone()
    }

    /// One turn of the event loop, then the window managers read and answer.
    ///
    /// Inside a GPU error scope of this thread: any wgpu validation,
    /// out-of-memory or internal error the turn causes fails the test with
    /// its message, and so does one the renderer caught and handled itself
    /// (a rejected frame, a refused import), unless the test expects them
    /// ([`Self::allow_gpu_errors`]).
    pub fn dispatch(&mut self, timeout: Duration) {
        self.watch.beat();
        let device = self.state.renderer.gpu.device.clone();
        let scope = limen::render::errors::Scope::push(&device);
        self.event_loop
            .dispatch(Some(timeout), &mut self.state)
            .expect("dispatching the event loop");
        self.state.after_dispatch();
        for wm in self.wms.iter_mut().flatten() {
            // A window manager that got a protocol error stays in the list;
            // tests look at its connection.
            let _ = wm.pump();
        }
        self.event_loop
            .dispatch(Some(Duration::ZERO), &mut self.state)
            .expect("dispatching the event loop");
        self.state.after_dispatch();
        self.check_gpu_errors(scope.pop());
    }

    /// Fails the test on GPU errors (see [`Self::dispatch`]).
    #[track_caller]
    pub fn check_gpu_errors(&mut self, caught: Vec<wgpu::Error>) {
        assert!(
            caught.is_empty(),
            "GPU error in the compositor: {}",
            caught
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        );
        // Uncaptured errors since the last check: on a device the tests
        // share, another test's thread may have made one in the meantime,
        // but one test's error no longer fails every later test.
        let gpu = &self.state.renderer.gpu;
        let seen = if self.uncaptured_seen.0 == gpu.id {
            self.uncaptured_seen.1
        } else {
            // A new device (`crate::gpu_loss`): its own count.
            0
        };
        let uncaptured = gpu.uncaptured_errors();
        self.uncaptured_seen = (gpu.id, uncaptured);
        assert_eq!(
            uncaptured - seen,
            0,
            "GPU errors outside every error scope (see the log)"
        );
        if !self.allow_gpu_errors {
            let handled = self.state.renderer.gpu_errors.take_new();
            assert!(
                handled.is_empty(),
                "GPU errors the renderer caught: {}",
                handled.join("; ")
            );
        }
    }

    /// Advances the manual clock by `by` and waits for the frame at that
    /// time.
    pub fn step(&mut self, by: Duration) {
        self.state.advance_clock(by);
        self.dispatch(Duration::ZERO);
        self.run_until("the frame of a clock step", |c| c.state.frame_done());
    }

    /// Runs the loop for `duration`.
    pub fn run_for(&mut self, duration: Duration) {
        let deadline = Instant::now() + duration;
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            self.dispatch(left.min(Duration::from_millis(10)));
        }
    }

    /// Runs the loop until `done` holds; fails the test after [`TIMEOUT`].
    pub fn run_until(&mut self, what: &str, mut done: impl FnMut(&mut Self) -> bool) {
        let deadline = Instant::now() + TIMEOUT;
        while !done(self) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for {what}; client output: {:?}; window manager log: {:?}",
                self.clients.iter().map(|c| c.lines()).collect::<Vec<_>>(),
                self.wms
                    .iter()
                    .flatten()
                    .map(|w| w.state.log.clone())
                    .collect::<Vec<_>>()
            );
            self.dispatch(Duration::from_millis(10));
        }
    }

    /// Waits until every change so far has gone through a frame.
    pub fn settle(&mut self) {
        self.run_until("the frame to be current", |c| {
            c.state.stats.rendered > 0 && c.state.frame_is_current()
        });
    }

    /// Waits until toplevels with these app ids are shown at the size they
    /// were asked for, and a frame shows them.
    pub fn wait_for_windows(&mut self, app_ids: &[&str]) {
        self.run_until(&format!("windows {app_ids:?}"), |c| {
            let scene = &c.state.scene;
            let ready = app_ids.iter().all(|app_id| {
                scene.toplevels().any(|n| {
                    n.app_id().as_deref() == Some(*app_id)
                        && n.is_visible()
                        && n.proposed_size.is_none_or(|s| s == n.committed_size())
                })
            });
            ready && c.state.frame_is_current()
        });
    }

    /// Like [`Self::wait_for_windows`], for the manual clock: does not wait
    /// for motion to end.
    pub fn wait_for_windows_shown(&mut self, app_ids: &[&str]) {
        self.run_until(&format!("windows {app_ids:?}"), |c| {
            let scene = &c.state.scene;
            let ready = app_ids.iter().all(|app_id| {
                scene.toplevels().any(|n| {
                    n.app_id().as_deref() == Some(*app_id)
                        && n.is_visible()
                        && n.proposed_size.is_none_or(|s| s == n.committed_size())
                })
            });
            ready && c.state.frame_done()
        });
    }

    /// The node id of the toplevel with `app_id`.
    pub fn window_id(&self, app_id: &str) -> limen::scene::NodeId {
        self.state
            .scene
            .toplevels()
            .find(|n| n.app_id().as_deref() == Some(app_id))
            .unwrap_or_else(|| panic!("no window {app_id}"))
            .id
    }

    /// The geometry of the toplevel with `app_id`, as drawn now.
    pub fn window_geometry(
        &self,
        app_id: &str,
    ) -> smithay::utils::Rectangle<i32, smithay::utils::Logical> {
        let node = self
            .state
            .scene
            .toplevels()
            .find(|n| n.app_id().as_deref() == Some(app_id))
            .unwrap_or_else(|| panic!("no window {app_id}"));
        self.state.scene.drawn_geometry(node)
    }

    /// Reads the last frame back.
    pub fn frame(&self) -> RgbaImage {
        self.watch.phase("reading the frame back from the GPU");
        let frame = self
            .state
            .read_last_frame()
            .expect("reading the frame back");
        self.watch.phase("running the test");
        frame
    }

    /// The last frame of the output named `name`, in its mode's
    /// orientation.
    pub fn output_frame(&self, name: &str) -> RgbaImage {
        self.watch
            .phase("reading an output's frame back from the GPU");
        let output = self
            .state
            .scene
            .output_named(name)
            .cloned()
            .unwrap_or_else(|| panic!("no output {name}"));
        let frame = self
            .state
            .read_output_frame(&output)
            .expect("reading the frame back");
        self.watch.phase("running the test");
        frame
    }

    /// The whole layout as one picture at `scale` (see
    /// `Limen::read_layout_frame`).
    pub fn layout_frame(&self, scale: f64) -> RgbaImage {
        self.watch.phase("reading the layout back from the GPU");
        let frame = self
            .state
            .read_layout_frame(scale)
            .expect("reading the layout back");
        self.watch.phase("running the test");
        frame
    }

    /// Saves `image` as `target/scenarios/<test name>-<label>.png`.
    pub fn save(&self, image: &RgbaImage, label: &str) -> PathBuf {
        let path = artifacts_dir().join(format!("{}-{label}.png", self.name));
        image.save_png(&path).expect("saving the PNG");
        path
    }
}

impl Drop for Compositor {
    /// Stops the clients and lets the compositor see them go before it is
    /// dropped. Without that, the surfaces of clients still connected are
    /// never destroyed (smithay's object data reference each other and only
    /// the destructors that run on a disconnect break the cycle), and with
    /// them the GPU textures they hold, which keep the whole wgpu device
    /// alive: on NVIDIA about 200 MB of video memory per test, until the
    /// test process runs out. (With the device shared on the GPU, the
    /// textures would pile up in its memory instead.)
    fn drop(&mut self) {
        self.watch.phase("stopping the clients");
        self.wms.clear();
        for client in &mut self.clients {
            client.terminate();
        }
        for client in &mut self.clients {
            client.wait(Duration::from_secs(2));
        }
        if !std::thread::panicking() {
            let deadline = Instant::now() + Duration::from_millis(100);
            while Instant::now() < deadline {
                let _ = self
                    .event_loop
                    .dispatch(Some(Duration::from_millis(5)), &mut self.state);
                self.state.after_dispatch();
            }
        }
    }
}

/// `target/scenarios/`, where tests leave pictures for inspection.
pub fn artifacts_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/scenarios")
}

/// Asserts that the pixel at (x, y) is `expected` (sRGB) within `tolerance`
/// per channel.
#[track_caller]
pub fn assert_pixel(image: &RgbaImage, x: u32, y: u32, expected: [u8; 3], tolerance: u8) {
    let actual = image.pixel(x, y);
    let close = actual[..3]
        .iter()
        .zip(expected)
        .all(|(a, e)| a.abs_diff(e) <= tolerance);
    assert!(
        close,
        "pixel ({x}, {y}) is {:?}, expected {expected:?} ± {tolerance}",
        &actual[..3]
    );
}
