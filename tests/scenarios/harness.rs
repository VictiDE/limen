//! The scenario harness: a headless limen inside the test process, stub
//! clients as child processes, and helpers to wait for a state and look at
//! frames.
//!
//! Each compositor gets a private runtime directory under
//! `/tmp/victi-test-limen-*` with its own socket, so tests run in parallel.
//! Rendering uses a software Vulkan adapter (lavapipe) unless
//! `LIMEN_TEST_GPU=hardware` is set.

use std::{
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use calloop::EventLoop;
use limen::{Limen, Options, render::capture::RgbaImage};

use crate::support::wm::TestWm;

/// How long any wait may take before the test fails.
pub const TIMEOUT: Duration = Duration::from_secs(30);

pub const LAVAPIPE_ICD: &str = "/usr/share/vulkan/icd.d/lvp_icd.json";

/// Whether tests render on lavapipe (the default) or on the real GPU.
pub fn software_gpu() -> bool {
    std::env::var("LIMEN_TEST_GPU").as_deref() != Ok("hardware")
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
}

impl ChildProcess {
    pub fn spawn(mut command: Command) -> Self {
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
        Self { child, lines }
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
    // Clients go first so that they are stopped before the compositor.
    clients: Vec<ChildProcess>,
    pub wms: Vec<Option<TestWm>>,
    pub state: Limen,
    pub event_loop: EventLoop<'static, Limen>,
    runtime_dir: RuntimeDir,
    name: String,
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
        let runtime_dir = RuntimeDir::new(name);
        let mut options = Options {
            socket: Some(format!("limen-{name}")),
            runtime_dir: Some(runtime_dir.path().to_path_buf()),
            software_gpu: software_gpu(),
            ..Options::default()
        };
        // Holds end with the window manager's update; generous timeouts keep
        // a busy test host from ending them first. Tests of the timeouts set
        // their own.
        options.hold_timeouts.configure = Duration::from_secs(2);
        options.hold_timeouts.buffer = Duration::from_secs(2);
        options.hold_timeouts.input = Duration::from_secs(2);
        configure(&mut options);
        let event_loop = EventLoop::try_new().expect("creating the event loop");
        let state = Limen::new(&event_loop, options).expect("starting limen");
        Self {
            clients: Vec::new(),
            wms: Vec::new(),
            state,
            event_loop,
            runtime_dir,
            name: name.to_string(),
        }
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

    /// The compositor's private runtime directory.
    #[allow(dead_code)] // tests/nested
    pub fn runtime_dir(&self) -> &Path {
        self.runtime_dir.path()
    }

    /// Connects a test window manager to the window-manager socket; returns
    /// its index for [`Self::wm`].
    pub fn connect_wm(&mut self) -> usize {
        let wm =
            TestWm::connect(&self.state.wm_socket_path).expect("connecting the window manager");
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
    pub fn dispatch(&mut self, timeout: Duration) {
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
        self.state
            .scene
            .toplevels()
            .find(|n| n.app_id().as_deref() == Some(app_id))
            .unwrap_or_else(|| panic!("no window {app_id}"))
            .geometry()
    }

    /// Reads the last frame back.
    pub fn frame(&self) -> RgbaImage {
        self.state
            .read_last_frame()
            .expect("reading the frame back")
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
    /// test process runs out.
    fn drop(&mut self) {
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
