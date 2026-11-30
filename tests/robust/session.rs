//! A compositor to fuzz, with what the oracles look at: a test window
//! manager that places windows (an innocent bystander top left, every other
//! window to the right of it), the bystander itself (a solid window whose
//! pixels must not change and which must keep getting answers and frames),
//! and snapshots of everything a client can make the compositor hold, to
//! compare with after the client has gone.

use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use limen::render::capture::RgbaImage;
use smithay::reexports::wayland_server::{Resource, backend::ClientId};

use crate::{
    client::{Fuzzer, ProtocolError},
    generator::Mix,
    harness::Compositor,
    wire::Val,
};

/// Fuzz tests share the process's file descriptors and GPU counters: one
/// at a time.
pub static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

pub const BYSTANDER_RECT: (i32, i32, i32, i32) = (16, 16, 200, 150);
/// B, G, R, X of the bystander's pixels.
pub const BYSTANDER_BGRA: [u8; 4] = [0x30, 0xa0, 0xd0, 0xff];

const GPU_NAMES: [&str; 6] = [
    "textures",
    "texture views",
    "buffers",
    "bind groups",
    "texture memory",
    "buffer memory",
];

/// Everything a client can make the compositor hold.
#[derive(Debug, Clone, PartialEq)]
pub struct Snapshot {
    pub clients: usize,
    pub toplevels: usize,
    pub layers: usize,
    pub shells: usize,
    pub views: usize,
    pub lock_entries: usize,
    pub popups: usize,
    pub capture: String,
    pub retired: usize,
    pub gpu: [u64; 6],
    /// fds of the compositor that are a fuzz client's memfds.
    pub fuzz_fds: usize,
    /// Live gamma controls and outputs with a gamma ramp.
    pub gamma: (usize, usize),
}

impl Snapshot {
    pub fn take(c: &Compositor, memfds: &str) -> Self {
        let s = &c.state;
        let mut clients = 0;
        s.display_handle
            .backend_handle()
            .with_all_clients(|_| clients += 1);
        let counters = s.renderer.gpu.device.get_internal_counters().hal;
        let popups = s
            .scene
            .toplevels()
            .map(|n| smithay::desktop::PopupManager::popups_for_surface(n.wl_surface()).count())
            .sum();
        Self {
            clients,
            toplevels: s.scene.toplevels().count(),
            layers: s.scene.layers().count(),
            shells: s.scene.shells().count(),
            views: s.scene.views().count(),
            lock_entries: s.scene.lock.entries().len(),
            popups,
            capture: format!("{:?}", s.capture),
            retired: s.renderer.retirement.waiting(),
            gpu: [
                counters.textures.read() as u64,
                counters.texture_views.read() as u64,
                counters.buffers.read() as u64,
                counters.bind_groups.read() as u64,
                counters.texture_memory.read() as u64,
                counters.buffer_memory.read() as u64,
            ],
            fuzz_fds: fds_named(&format!("memfd:{memfds}")),
            gamma: (
                s.gamma.len(),
                s.backend
                    .outputs()
                    .iter()
                    .filter(|o| s.backend.gamma_ramp(o).is_some())
                    .count(),
            ),
        }
    }

    /// What differs from `base`, as text, without the GPU counters (caches
    /// of the renderer grow the first time something is drawn; see
    /// [`Session::check_gpu`]).
    pub fn diff_held(&self, base: &Self) -> Vec<String> {
        let mut d = self.diff(base);
        d.retain(|l| !GPU_NAMES.iter().any(|n| l.starts_with(&format!("{n}:"))));
        d
    }

    /// What differs from `base`, as text.
    pub fn diff(&self, base: &Self) -> Vec<String> {
        let mut out = Vec::new();
        let mut cmp = |what: &str, a: String, b: String| {
            if a != b {
                out.push(format!("{what}: {b} -> {a}"));
            }
        };
        cmp(
            "clients",
            self.clients.to_string(),
            base.clients.to_string(),
        );
        cmp(
            "toplevels",
            self.toplevels.to_string(),
            base.toplevels.to_string(),
        );
        cmp("layers", self.layers.to_string(), base.layers.to_string());
        cmp("shells", self.shells.to_string(), base.shells.to_string());
        cmp("views", self.views.to_string(), base.views.to_string());
        cmp(
            "lock entries",
            self.lock_entries.to_string(),
            base.lock_entries.to_string(),
        );
        cmp("popups", self.popups.to_string(), base.popups.to_string());
        cmp("capture", self.capture.clone(), base.capture.clone());
        cmp(
            "retired buffers",
            self.retired.to_string(),
            base.retired.to_string(),
        );
        for (i, n) in GPU_NAMES.iter().enumerate() {
            cmp(n, self.gpu[i].to_string(), base.gpu[i].to_string());
        }
        cmp(
            "gamma controls and ramps",
            format!("{:?}", self.gamma),
            format!("{:?}", base.gamma),
        );
        cmp(
            "fuzz memfds held",
            self.fuzz_fds.to_string(),
            base.fuzz_fds.to_string(),
        );
        out
    }
}

/// A memfd name of its own for one test's clients (`fuzz-<kind>-<n>`), so
/// that what a compositor still holds is told apart from other tests'
/// fds in the same process.
pub fn memfd_name(kind: &str) -> &'static str {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Box::leak(format!("fuzz-{kind}-{n}-").into_boxed_str())
}

/// How many of this process's fds point at something whose name starts
/// with `prefix` (`/proc/self/fd`).
pub fn fds_named(prefix: &str) -> usize {
    let Ok(dir) = std::fs::read_dir("/proc/self/fd") else {
        return 0;
    };
    dir.filter_map(|e| e.ok())
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .filter(|t| {
            t.to_string_lossy()
                .trim_start_matches('/')
                .starts_with(prefix)
        })
        .count()
}

/// The names of this process's fds whose name starts with `prefix`.
pub fn fd_names(prefix: &str) -> Vec<String> {
    let Ok(dir) = std::fs::read_dir("/proc/self/fd") else {
        return Vec::new();
    };
    let mut names: Vec<String> = dir
        .filter_map(|e| e.ok())
        .filter_map(|e| std::fs::read_link(e.path()).ok())
        .map(|t| t.to_string_lossy().trim_start_matches('/').to_string())
        .filter(|t| t.starts_with(prefix))
        .collect();
    names.sort();
    names
}

pub fn fd_count() -> usize {
    std::fs::read_dir("/proc/self/fd")
        .map(|d| d.count())
        .unwrap_or(0)
}

/// The innocent client: a solid window, placed by the window manager.
pub struct Bystander {
    pub f: Fuzzer,
    pub surface: u32,
    pub client: Option<ClientId>,
    pub frames: u64,
    /// Its pixels on screen before any fuzzing, and where.
    pub reference: Option<(RgbaImage, [u32; 4])>,
}

impl Bystander {
    pub fn start(c: &mut Compositor) -> Self {
        let mut f = Fuzzer::connect(&c.state.socket_path, 1, "bystander", c.runtime_dir());
        f.get_registry();
        assert!(f.roundtrip(c, Duration::from_secs(30)));
        let (surface, xdg, toplevel) = f.toplevel("bystander").expect("a toplevel");
        let _ = toplevel;
        let deadline = Instant::now() + Duration::from_secs(30);
        while f.info(xdg).configure.is_none() {
            assert!(Instant::now() < deadline, "the bystander got no configure");
            f.pump(c);
        }
        let serial = f.info(xdg).configure.unwrap();
        f.info_mut(xdg).configure = None;
        f.req(xdg, "ack_configure", vec![Val::U(serial)]);
        let (_, _, w, h) = BYSTANDER_RECT;
        let buffer = solid_buffer(&mut f, w, h, BYSTANDER_BGRA);
        f.req(
            surface,
            "attach",
            vec![Val::O(buffer), Val::I(0), Val::I(0)],
        );
        f.req(surface, "commit", vec![]);
        assert!(f.roundtrip(c, Duration::from_secs(30)));
        let mut b = Self {
            f,
            surface,
            client: None,
            frames: 0,
            reference: None,
        };
        c.run_until("the bystander to be shown", |c| {
            c.state.scene.toplevels().any(|n| n.is_visible()) && c.state.frame_is_current()
        });
        b.client = c
            .state
            .scene
            .toplevels()
            .next()
            .and_then(|n| n.wl_surface().client())
            .map(|c| c.id());
        b
    }

    /// It still gets answers and frame callbacks, within `timeout`.
    pub fn check_alive(&mut self, c: &mut Compositor, trace: &str) {
        let cb = self.f.req(self.surface, "frame", vec![Val::N(0)]).unwrap();
        self.f.req(self.surface, "commit", vec![]);
        let answered = self.f.roundtrip(c, Duration::from_secs(20));
        assert!(
            answered && !self.f.dead(),
            "the bystander got no answer (error {:?})\n{trace}",
            self.f.error
        );
        // A window behind the lock gets frame callbacks only with frames
        // (at most once a second): none is owed while nothing changes.
        if c.state.scene.lock.is_locked() {
            return;
        }
        // Nor one put off every output (a client moved the outputs with
        // wlr-output-management; `reset` puts them back).
        if !c.state.outputs.overrides.is_empty() {
            return;
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.f.alive(cb) {
            assert!(
                Instant::now() < deadline,
                "the bystander got no frame callback in 20 s\n{trace}"
            );
            self.f.pump(c);
            std::thread::sleep(Duration::from_millis(2));
        }
        self.frames += 1;
    }

    /// The bystander's rectangle on screen, in the layout picture (scale 1),
    /// shrunk by a pixel, if it is drawn and nothing of another client
    /// overlaps it.
    fn clear_rect(&self, c: &Compositor) -> Option<[u32; 4]> {
        let s = &c.state;
        if s.scene.lock.is_locked()
            || s.seat.get_pointer().is_some_and(|p| p.is_grabbed())
            || !s.outputs.overrides.is_empty()
        {
            return None;
        }
        let surfaces = s.scene.visible_surfaces();
        let mine = surfaces
            .iter()
            .find(|v| v.surface.client().map(|c| c.id()) == self.client)?;
        let r = mine.dst;
        let overlaps = surfaces.iter().any(|v| {
            v.surface.client().map(|c| c.id()) != self.client
                && v.dst[0] < r[0] + r[2]
                && r[0] < v.dst[0] + v.dst[2]
                && v.dst[1] < r[1] + r[3]
                && r[1] < v.dst[1] + v.dst[3]
        });
        if overlaps {
            return None;
        }
        let bounds = s.scene.layout_bounds();
        let x = (r[0] - f64::from(bounds.loc.x)).ceil() as i64 + 1;
        let y = (r[1] - f64::from(bounds.loc.y)).ceil() as i64 + 1;
        let w = r[2].floor() as i64 - 2;
        let h = r[3].floor() as i64 - 2;
        (x >= 0 && y >= 0 && w > 0 && h > 0).then_some([x as u32, y as u32, w as u32, h as u32])
    }

    /// Its pixels are what they were before the fuzzing (when nothing
    /// covers it). Returns whether it could look.
    pub fn check_pixels(&mut self, c: &mut Compositor, trace: &str) -> bool {
        c.settle();
        let Some(rect) = self.clear_rect(c) else {
            return false;
        };
        let frame = c.layout_frame(1.0);
        let cut = cut(&frame, rect);
        match &self.reference {
            None => {
                self.reference = Some((cut, rect));
                true
            }
            Some((reference, at)) => {
                if *at != rect {
                    return false;
                }
                if *reference != cut {
                    let path = c.save(&frame, "isolation");
                    panic!(
                        "the bystander's pixels changed while another client fuzzed (frame in {})\n{trace}",
                        path.display()
                    );
                }
                true
            }
        }
    }
}

fn cut(frame: &RgbaImage, [x, y, w, h]: [u32; 4]) -> RgbaImage {
    let mut pixels = Vec::with_capacity((w * h * 4) as usize);
    for row in y..(y + h).min(frame.height) {
        for col in x..(x + w).min(frame.width) {
            pixels.extend_from_slice(&frame.pixel(col, row));
        }
    }
    RgbaImage {
        width: w,
        height: h,
        pixels,
    }
}

/// An shm buffer of one colour, from a memfd not named like the fuzz
/// pools.
pub fn solid_buffer(f: &mut Fuzzer, w: i32, h: i32, bgra: [u8; 4]) -> u32 {
    let shm = f.global("wl_shm").expect("wl_shm");
    let size = (w * h * 4) as usize;
    let fd = rustix::fs::memfd_create("bystander", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    let data: Vec<u8> = bgra.iter().copied().cycle().take(size).collect();
    rustix::io::write(&fd, &data).unwrap();
    let pool = f
        .req(
            shm,
            "create_pool",
            vec![Val::N(0), Val::H(fd), Val::I(size as i32)],
        )
        .unwrap();
    let buffer = f
        .req(
            pool,
            "create_buffer",
            vec![
                Val::N(0),
                Val::I(0),
                Val::I(w),
                Val::I(h),
                Val::I(w * 4),
                Val::U(1),
            ],
        )
        .unwrap();
    f.req(pool, "destroy", vec![]);
    buffer
}

/// Totals over a run.
#[derive(Debug, Default)]
pub struct Totals {
    pub coverage: BTreeMap<(&'static str, &'static str), u64>,
    pub interfaces_bound: BTreeMap<&'static str, u64>,
    /// Errors, by interface, code and request: count and a message.
    pub errors: BTreeMap<(String, u32, String), (u64, String)>,
    pub wrong_errors: Vec<(ProtocolError, String)>,
    pub episodes: u64,
    pub requests: u64,
    pub events: u64,
    pub killed: u64,
    pub pixel_checks: u64,
    /// Panics the compositor's guard caught (null strings).
    pub guarded: u64,
    /// Clients whose resources took more than a second to go.
    pub slow_releases: u64,
    pub slowest: Duration,
    pub fuzz_time: Duration,
}

impl Totals {
    pub fn add(&mut self, f: &Fuzzer) {
        for (k, v) in &f.coverage {
            *self.coverage.entry(*k).or_default() += v;
        }
        for o in f.objects.values() {
            *self.interfaces_bound.entry(o.iface.name).or_default() += 1;
        }
        self.requests += f.requests;
        self.events += f.events;
        self.slowest = self.slowest.max(f.slowest);
        if let Some(e) = &f.error {
            self.killed += 1;
            // The request it came after, without the arguments.
            let after = e
                .after
                .split_whitespace()
                .nth(2)
                .map(|r| r.split('(').next().unwrap_or("").to_string())
                .unwrap_or_default();
            let entry = self
                .errors
                .entry((e.interface.clone(), e.code, after))
                .or_insert((0, e.message.clone()));
            entry.0 += 1;
            if !e.is_defined() {
                self.wrong_errors.push((e.clone(), f.trace_text()));
            }
        }
    }

    /// The coverage table: requests sent per interface.
    pub fn table(&self) -> String {
        let p = crate::proto::protocols();
        let mut per: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
        for ((iface, _), n) in &self.coverage {
            let e = per.entry(iface).or_default();
            e.0 += 1;
            e.1 += n;
        }
        let mut s = format!(
            "{} episodes, {} requests, {} events, {} clients killed by a protocol error, {} by the guard, {} pixel checks, slowest turn {:?}, fuzzing {:?}\n",
            self.episodes,
            self.requests,
            self.events,
            self.killed,
            self.guarded,
            self.pixel_checks,
            self.slowest,
            self.fuzz_time
        );
        s.push_str("| interface | requests exercised | of | sent |\n|---|---|---|---|\n");
        for (iface, (kinds, n)) in &per {
            let total = p.get(iface).map(|i| i.requests.len()).unwrap_or(0);
            s.push_str(&format!("| {iface} | {kinds} | {total} | {n} |\n"));
        }
        s.push_str("\nprotocol errors (interface, code, after request: count, message)\n");
        for ((iface, code, after), (n, msg)) in &self.errors {
            let name = p
                .get(iface)
                .and_then(|i| i.error_name(*code))
                .unwrap_or("-");
            s.push_str(&format!(
                "  {iface} {code} {name} after {after}: {n} ({msg})\n"
            ));
        }
        s
    }
}

/// A compositor with a window manager and the bystander, ready to fuzz.
pub struct Session {
    pub c: Compositor,
    /// The name of the fuzz clients' memfds.
    pub memfds: &'static str,
    pub bystander: Bystander,
    pub baseline: Snapshot,
    pub totals: Totals,
    gpu_high: Option<[u64; 6]>,
    gpu_rises: u64,
    guard_seen: u64,
    /// A lock client that holds the session locked while clients fuzz,
    /// and the picture of the lock every frame must equal.
    pub locked: Option<(Fuzzer, RgbaImage)>,
    rise_traces: Vec<String>,
}

impl Session {
    pub fn start(name: &str) -> Self {
        let mut c = Compositor::start_with(name, |o| {
            o.size = (1024, 640);
        });
        // Gamma controls work (the software path), so that their tables
        // are read.
        c.state
            .headless_software_gamma(Some(limen::backend::headless::SOFTWARE_GAMMA_SIZE));
        let wm = c.connect_wm();
        c.wm(wm).state.policy = Some(Box::new(|state, qh| {
            for i in 0..state.windows.len() {
                if state.windows[i].closed || state.windows[i].node.is_some() {
                    continue;
                }
                let node = state.node(i, qh);
                if i == 0 {
                    let (x, y, w, h) = BYSTANDER_RECT;
                    node.set_position(x, y);
                    state.windows[i].object.propose_size(w, h);
                } else {
                    let i = i as i32;
                    node.set_position(300 + (i * 53) % 500, 40 + (i * 31) % 400);
                    state.windows[i as usize].object.propose_size(320, 240);
                }
            }
        }));
        let bystander = Bystander::start(&mut c);
        c.settle();
        let mut s = Self {
            c,
            memfds: memfd_name("session"),
            bystander,
            baseline: Snapshot::take_placeholder(),
            totals: Totals::default(),
            gpu_high: None,
            gpu_rises: 0,
            guard_seen: 0,
            locked: None,
            rise_traces: Vec::new(),
        };
        let trace = String::new();
        s.bystander.check_alive(&mut s.c, &trace);
        assert!(
            s.bystander.check_pixels(&mut s.c, &trace),
            "the bystander is not visible"
        );
        // The lock's first frames allocate once.
        s.unlock();
        s.wait_quiet();
        s.baseline = Snapshot::take(&s.c, s.memfds);
        s
    }

    /// Lets the compositor finish what is in flight (GPU work, retired
    /// buffers, capture jobs).
    pub fn wait_quiet(&mut self) {
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            self.c.dispatch(Duration::from_millis(5));
        }
    }

    /// After a client has gone: the compositor holds nothing more than
    /// before it came (allowing a few seconds for GPU work and timers).
    pub fn check_baseline(&mut self, what: &str, trace: &str) {
        // The window manager's holds keep a commit (and its buffer) of a
        // client that went until they time out: in these tests at most four
        // times 2 s after the commit.
        let started = Instant::now();
        let deadline = started + Duration::from_secs(10);
        let mut first_diff = None;
        loop {
            self.c.dispatch(Duration::from_millis(5));
            let now = Snapshot::take(&self.c, self.memfds);
            let diff = now.diff_held(&self.baseline);
            if diff.is_empty() {
                if started.elapsed() > Duration::from_secs(1) {
                    eprintln!(
                        "after {what}: held {:?} for {:?}",
                        first_diff.unwrap_or_default(),
                        started.elapsed()
                    );
                    self.totals.slow_releases += 1;
                }
                self.check_gpu(&now, trace);
                return;
            }
            first_diff.get_or_insert(diff.clone());
            if Instant::now() > deadline {
                let st = &self.c.state;
                let alive = |s: &Option<
                    smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
                >| { s.as_ref().map(|s| s.is_alive()) };
                panic!(
                    "after {what}, the compositor still holds: {diff:?} (holds {}, keyboard focus alive {:?}, pointer focus alive {:?}, drag icon {:?}, idle {:?}, bell {:?})\n{trace}",
                    st.wm.held(),
                    alive(&st.input.keyboard_focus),
                    alive(&st.input.pointer_focus),
                    alive(&st.clients.selection.dnd_icon),
                    st.idle,
                    alive(&st.clients.shell.last_bell),
                );
            }
        }
    }

    /// The renderer's GPU objects and memory after a client went: they
    /// may grow when something is drawn for the first time (the glass
    /// ladder, a capture target, the lock's frames), never again and again.
    /// A rise after the first few clients counts; more than a few is a
    /// leak.
    pub fn check_gpu(&mut self, now: &Snapshot, trace: &str) {
        // On the GPU every compositor of the process shares one device,
        // and its counters count the other tests' objects too.
        if !crate::harness::software_gpu() {
            return;
        }
        let high = self.gpu_high.get_or_insert(self.baseline.gpu);
        let rose = now.gpu.iter().zip(high.iter()).any(|(n, h)| n > h);
        for (h, n) in high.iter_mut().zip(now.gpu) {
            *h = (*h).max(n);
        }
        if rose && self.totals.episodes > 3 {
            self.gpu_rises += 1;
            self.rise_traces
                .push(trace.lines().take(3).collect::<Vec<_>>().join(" / "));
        }
        let allowed = 3 + self.totals.episodes / 50;
        assert!(
            self.gpu_rises <= allowed,
            "the renderer's GPU objects grew after {} of {} clients ({:?} at first, {:?} now): a leak\n{trace}",
            self.gpu_rises,
            self.totals.episodes,
            self.baseline.gpu,
            now.gpu
        );
    }

    /// Undoes what a client may leave on purpose: output settings and a
    /// session lock without its client.
    pub fn reset(&mut self) {
        use limen::backend::TestInput;
        for button in [0x110, 0x111, 0x112] {
            self.c.state.button(button, false);
        }
        for key in [30, 31, 28, 1, 42, 56, 125] {
            self.c.state.key(key, false);
        }
        if !self.c.state.outputs.overrides.is_empty() {
            self.c.state.outputs.overrides.clear();
            self.c.state.outputs_changed();
        }
        if self.c.state.scene.lock.is_locked() && self.locked.is_none() {
            self.unlock();
        }
        self.c.settle();
    }

    /// Locks (or takes over an abandoned lock) and unlocks.
    pub fn unlock_cycle(&mut self) {
        self.unlock();
    }

    /// Locks the session with a lock client that draws one colour on its
    /// lock surface and keeps the lock; every later frame must show only
    /// that ([`Self::check_locked_frame`]).
    pub fn lock_for_good(&mut self) {
        let runtime = self.c.runtime_dir().to_path_buf();
        let mut f = Fuzzer::connect(&self.c.state.socket_path, 8, "locker", &runtime);
        f.get_registry();
        assert!(f.roundtrip(&mut self.c, Duration::from_secs(20)));
        let manager = f.bind("ext_session_lock_manager_v1").unwrap();
        let output = f.bind("wl_output").unwrap();
        let lock = f.req(manager, "lock", vec![Val::N(0)]).unwrap();
        let surface = f.surface().unwrap();
        let ls = f
            .req(
                lock,
                "get_lock_surface",
                vec![Val::N(0), Val::O(surface), Val::O(output)],
            )
            .unwrap();
        assert!(f.roundtrip(&mut self.c, Duration::from_secs(20)));
        let serial = f
            .info(ls)
            .configure
            .expect("a configure of the lock surface");
        let (w, h) = f.info(ls).size.unwrap();
        f.req(ls, "ack_configure", vec![Val::U(serial)]);
        let buffer = solid_buffer(&mut f, w, h, [0x80, 0x20, 0x10, 0xff]);
        f.req(
            surface,
            "attach",
            vec![Val::O(buffer), Val::I(0), Val::I(0)],
        );
        f.req(surface, "commit", vec![]);
        let deadline = Instant::now() + Duration::from_secs(20);
        while !f.seen.contains_key(&("ext_session_lock_v1", "locked")) {
            assert!(Instant::now() < deadline, "the lock was never confirmed");
            f.pump(&mut self.c);
        }
        // The lock's own picture, once its buffer is on screen.
        let deadline = Instant::now() + Duration::from_secs(20);
        let picture = loop {
            f.pump(&mut self.c);
            self.c.settle();
            let picture = self.c.layout_frame(1.0);
            if picture.pixel(10, 10)[..3] == [0x10, 0x20, 0x80] {
                break picture;
            }
            assert!(Instant::now() < deadline, "the lock surface is never shown");
        };
        self.locked = Some((f, picture));
        self.wait_quiet();
        self.baseline = Snapshot::take(&self.c, self.memfds);
    }

    /// While locked nothing on screen changes, whatever the clients do.
    pub fn check_locked_frame(&mut self, trace: &str) {
        let Some((lock, picture)) = &mut self.locked else {
            return;
        };
        assert!(
            lock.roundtrip(&mut self.c, Duration::from_secs(20)) && !lock.dead(),
            "the lock client lost its connection: {:?}\n{trace}",
            lock.error
        );
        self.c.settle();
        let now = self.c.layout_frame(1.0);
        if now != *picture {
            let path = self.c.save(&now, "locked");
            self.c.save(picture, "locked-reference");
            panic!(
                "the screen changed while locked (frame in {})\n{trace}",
                path.display()
            );
        }
    }

    /// Takes over an abandoned lock and unlocks. A lock that took over
    /// may unlock only after a key reached its surface, so it
    /// shows a surface and the test types at it.
    pub fn unlock(&mut self) {
        use limen::backend::TestInput;
        let runtime = self.c.runtime_dir().to_path_buf();
        let mut f = Fuzzer::connect(&self.c.state.socket_path, 7, "unlocker", &runtime);
        f.get_registry();
        assert!(f.roundtrip(&mut self.c, Duration::from_secs(20)));
        let mgr = f
            .bind("ext_session_lock_manager_v1")
            .expect("the lock global");
        let seat = f.bind("wl_seat").unwrap();
        f.req(seat, "get_keyboard", vec![Val::N(0)]);
        let lock = f.req(mgr, "lock", vec![Val::N(0)]).unwrap();
        let outputs: Vec<u32> = self
            .c
            .state
            .scene
            .outputs()
            .iter()
            .filter_map(|_| f.bind("wl_output"))
            .collect();
        let mut surfaces = Vec::new();
        for output in outputs {
            let surface = f.surface().unwrap();
            let ls = f
                .req(
                    lock,
                    "get_lock_surface",
                    vec![Val::N(0), Val::O(surface), Val::O(output)],
                )
                .unwrap();
            surfaces.push((surface, ls));
        }
        assert!(f.roundtrip(&mut self.c, Duration::from_secs(20)));
        for (surface, ls) in &surfaces {
            let serial = f.info(*ls).configure.expect("a configure");
            let (w, h) = f.info(*ls).size.unwrap();
            f.req(*ls, "ack_configure", vec![Val::U(serial)]);
            let buffer = solid_buffer(&mut f, w.max(1), h.max(1), [0, 0, 0, 0xff]);
            f.req(
                *surface,
                "attach",
                vec![Val::O(buffer), Val::I(0), Val::I(0)],
            );
            f.req(*surface, "commit", vec![]);
        }
        let deadline = Instant::now() + Duration::from_secs(20);
        while !f.seen.contains_key(&("ext_session_lock_v1", "locked")) {
            assert!(
                Instant::now() < deadline,
                "the take-over lock was never locked"
            );
            assert!(!f.dead(), "the unlocker died: {:?}", f.error);
            f.pump(&mut self.c);
        }
        while !f.seen.contains_key(&("wl_keyboard", "key")) {
            assert!(
                Instant::now() < deadline,
                "no key reached the take-over lock"
            );
            self.c.state.key(57, true);
            self.c.state.key(57, false);
            f.pump(&mut self.c);
        }
        f.req(lock, "unlock_and_destroy", vec![]);
        assert!(f.roundtrip(&mut self.c, Duration::from_secs(20)));
        assert!(
            !self.c.state.scene.lock.is_locked(),
            "still locked: {:?}",
            f.error
        );
        drop(f);
        self.wait_quiet();
    }

    /// One fuzz client from `seed`: `steps` steps, then it goes (or the
    /// compositor ends it). Checks the oracles as it goes and after.
    pub fn episode(&mut self, seed: u64, steps: usize, mix: Mix) {
        let runtime = self.c.runtime_dir().to_path_buf();
        let mut f = Fuzzer::connect(
            &self.c.state.socket_path,
            seed,
            &format!("s{seed}"),
            &runtime,
        );
        f.memfd_name = self.memfds;
        if self.locked.is_some() {
            // Outputs changed while locked change the picture of the lock.
            f.never.push(("zwlr_output_configuration_v1", "apply"));
        }
        eprintln!("fuzz client seed {seed}");
        f.note(format!("seed {seed}"));
        f.get_registry();
        f.roundtrip(&mut self.c, Duration::from_secs(20));
        f.bind_all();
        let started = Instant::now();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            for step in 0..steps {
                if f.dead() {
                    break;
                }
                f.step(mix);
                if f.rng.chance(0.04) && std::env::var_os("LIMEN_FUZZ_NO_INPUT").is_none() {
                    self.user_input(&mut f);
                }
                if step % 4 == 0 || f.conn.pending() > 16 * 1024 {
                    f.pump(&mut self.c);
                }
                if step % 64 == 63 {
                    let answered = f.roundtrip(&mut self.c, Duration::from_secs(20));
                    assert!(
                        answered,
                        "the compositor stopped answering\n{}",
                        f.trace_text()
                    );
                    let trace = f.trace_text();
                    self.bystander.check_alive(&mut self.c, &trace);
                    self.check_scene(&trace);
                }
                if step % 256 == 255 {
                    let trace = f.trace_text();
                    if self.bystander.check_pixels(&mut self.c, &trace) {
                        self.totals.pixel_checks += 1;
                    }
                }
            }
            f.roundtrip(&mut self.c, Duration::from_secs(20));
        }));
        if let Err(panic) = result {
            eprintln!("seed {seed}: {}", f.trace_text());
            std::panic::resume_unwind(panic);
        }
        self.totals.fuzz_time += started.elapsed();
        let trace = f.trace_text();
        // A panic the guard caught: only wayland-rs's on a null string
        // where none may be, and then that client was disconnected.
        let caught = self.c.state.guard.caught - self.guard_seen;
        if caught > 0 {
            self.guard_seen = self.c.state.guard.caught;
            assert!(
                f.sent_null_string
                    && f.error
                        .as_ref()
                        .is_some_and(|e| e.interface.is_empty() || e.code == 3),
                "the compositor panicked while handling a client ({:?}); error {:?}\n{trace}",
                self.c.state.guard.last,
                f.error
            );
            self.totals.guarded += caught;
        }
        if let Some(e) = &f.error
            && !e.is_defined()
        {
            eprintln!("seed {seed}: an error the protocol does not define: {e:?}\n{trace}");
        }
        assert!(
            f.bad_events.is_empty(),
            "malformed events: {:?}\n{trace}",
            f.bad_events
        );
        self.totals.add(&f);
        self.totals.episodes += 1;
        // Gone: every fd the client had is closed with it.
        drop(f);
        self.check_scene(&trace);
        self.bystander.check_alive(&mut self.c, &trace);
        self.check_locked_frame(&trace);
        self.reset();
        self.check_baseline(&format!("client {seed} went"), &trace);
        if self.bystander.check_pixels(&mut self.c, &trace) {
            self.totals.pixel_checks += 1;
        }
    }

    /// What the person at the seat does meanwhile: moves the pointer,
    /// clicks, types (so that focus, grabs, drags and hit testing run on
    /// what the client made).
    fn user_input(&mut self, f: &mut Fuzzer) {
        use limen::backend::TestInput;
        let r = &mut f.rng;
        match r.below(4) {
            0 | 1 => {
                let (x, y) = (r.range(-50, 1100) as f64, r.range(-50, 700) as f64);
                self.c.state.pointer_to(x, y);
            }
            2 => {
                let button = *r.pick(&[0x110u32, 0x111, 0x112]);
                self.c.state.button(button, true);
                if r.chance(0.7) {
                    self.c.state.button(button, false);
                }
            }
            _ => {
                let key = *r.pick(&[30u32, 31, 28, 1, 42, 56, 125]);
                self.c.state.key(key, true);
                if r.chance(0.8) {
                    self.c.state.key(key, false);
                }
            }
        }
    }

    /// The scene is sound: the debug state serializes and parses back,
    /// and every drawn rectangle is finite.
    pub fn check_scene(&self, trace: &str) {
        let state = self.c.state.debug_state();
        let text = serde_json::to_string(&state).expect("the debug state serializes");
        let back: serde_json::Value = serde_json::from_str(&text).expect("and parses");
        assert!(back.get("windows").is_some_and(|w| w.is_array()), "{back}");
        for v in self.c.state.scene.visible_surfaces() {
            assert!(
                v.dst.iter().all(|x| x.is_finite()) && v.logical_size.iter().all(|x| x.is_finite()),
                "a surface is drawn at {:?}\n{trace}",
                v.dst
            );
        }
        for b in self.c.state.scene.node_boxes() {
            assert!(
                b.rect.iter().all(|x| x.is_finite()) && b.opacity.is_finite(),
                "a node is drawn at {:?}\n{trace}",
                b.rect
            );
        }
    }
}

impl Snapshot {
    fn take_placeholder() -> Self {
        Self {
            clients: 0,
            toplevels: 0,
            layers: 0,
            shells: 0,
            views: 0,
            lock_entries: 0,
            popups: 0,
            capture: String::new(),
            retired: 0,
            gpu: [0; 6],
            fuzz_fds: 0,
            gamma: (0, 0),
        }
    }
}
