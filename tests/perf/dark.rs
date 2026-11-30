//! Monitors powered off (found in a soak run): clients that keep drawing are
//! throttled, limen draws nothing and its loop is near idle; waking draws a
//! fresh frame at once.
//!
//! Two windows of one client inside the test keep drawing: one paced by
//! frame callbacks (as Wayland toolkits and Mesa's WSI are), one by
//! presentation feedback (as Xwayland's Present is, through
//! xwayland-satellite). The client's socket is a source of the compositor's
//! loop, so the loop wakes for it as a real client wakes limen; the test
//! thread is the loop's, so its context switches are the loop's wake-ups
//! (lavapipe's own threads are left out: they belong to the shared device).
//!
//! While lit, both draw at the output's rate. Powered off (the headless
//! power hook, as `zwlr_output_power_v1` and the debug socket do it): no
//! frame; the frame-paced window commits about once a second (the sweep of
//! `protocol::frame_callbacks`); the feedback-paced one is never told
//! `presented` (its commit waits to be shown, and one superseded by a later
//! commit is `discarded`); the loop wakes a handful of times a second.

use std::{
    os::fd::{AsFd, OwnedFd},
    time::{Duration, Instant},
};

use calloop::{Interest, Mode, PostAction, generic::Generic};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_registry::{self, WlRegistry},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    wp::presentation_time::client::{
        wp_presentation::{self, WpPresentation},
        wp_presentation_feedback::{self, WpPresentationFeedback},
    },
    xdg::shell::client::{
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};

use crate::harness::Compositor;

/// How a window knows it may draw again.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Pacing {
    FrameCallback,
    Feedback,
}

struct Busy {
    pacing: Pacing,
    surface: WlSurface,
    xdg: XdgSurface,
    _toplevel: XdgToplevel,
    buffers: [WlBuffer; 2],
    configured: bool,
    /// It may draw (its callback or feedback came).
    due: bool,
    commits: u64,
    callbacks: u64,
    presented: u64,
    discarded: u64,
}

#[derive(Default)]
struct State {
    globals: Vec<(u32, String, u32)>,
    windows: Vec<Busy>,
}

struct Client {
    _conn: Connection,
    queue: EventQueue<State>,
    qh: QueueHandle<State>,
    state: State,
    presentation: WpPresentation,
}

fn shm_buffers(shm: &WlShm, qh: &QueueHandle<State>, size: i32) -> [WlBuffer; 2] {
    let len = (size * size * 4 * 2) as usize;
    let fd: OwnedFd = rustix::fs::memfd_create("limen-dark", rustix::fs::MemfdFlags::CLOEXEC)
        .expect("memfd_create");
    let mut bytes = vec![0u8; len];
    for (i, px) in bytes.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        // The first buffer red, the second blue: every commit changes the
        // picture.
        let first = i < (size * size) as usize;
        px.copy_from_slice(if first {
            &[0, 0, 255, 255]
        } else {
            &[255, 0, 0, 255]
        });
    }
    let mut file = std::fs::File::from(fd);
    std::io::Write::write_all(&mut file, &bytes).unwrap();
    let pool: WlShmPool = shm.create_pool(file.as_fd(), len as i32, qh, ());
    let make = |offset| {
        pool.create_buffer(
            offset,
            size,
            size,
            size * 4,
            wl_shm::Format::Argb8888,
            qh,
            (),
        )
    };
    let buffers = [make(0), make(size * size * 4)];
    pool.destroy();
    buffers
}

impl Client {
    fn connect(c: &mut Compositor) -> Self {
        let stream = std::os::unix::net::UnixStream::connect(c.socket_path()).unwrap();
        let conn = Connection::from_socket(stream).unwrap();
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        let _registry = conn.display().get_registry(&qh, ());
        // The client's socket wakes the compositor's loop (and so the test,
        // which answers what came).
        let fd = conn.backend().poll_fd().try_clone_to_owned().unwrap();
        c.event_loop
            .handle()
            .insert_source(Generic::new(fd, Interest::READ, Mode::Level), |_, _, _| {
                Ok(PostAction::Continue)
            })
            .unwrap();
        let mut state = State::default();
        while state.globals.iter().all(|(_, i, _)| i != "xdg_wm_base") {
            conn.flush().unwrap();
            c.dispatch(Duration::from_millis(10));
            Self::read(&mut queue, &mut state);
        }
        let bind = |name: &str, version: u32| {
            let (id, _, v) = state
                .globals
                .iter()
                .find(|(_, i, _)| i == name)
                .unwrap_or_else(|| panic!("no {name}"))
                .clone();
            (id, v.min(version))
        };
        let registry = _registry;
        let (id, v) = bind("wl_compositor", 6);
        let compositor: WlCompositor = registry.bind(id, v, &qh, ());
        let (id, v) = bind("wl_shm", 1);
        let shm: WlShm = registry.bind(id, v, &qh, ());
        let (id, v) = bind("xdg_wm_base", 6);
        let wm_base: XdgWmBase = registry.bind(id, v, &qh, ());
        let (id, v) = bind("wp_presentation", 2);
        let presentation: WpPresentation = registry.bind(id, v, &qh, ());
        for (pacing, app_id) in [
            (Pacing::FrameCallback, "frame-paced"),
            (Pacing::Feedback, "feedback-paced"),
        ] {
            let surface = compositor.create_surface(&qh, ());
            let xdg = wm_base.get_xdg_surface(&surface, &qh, ());
            let toplevel = xdg.get_toplevel(&qh, ());
            toplevel.set_app_id(app_id.into());
            surface.commit();
            state.windows.push(Busy {
                pacing,
                surface,
                xdg,
                _toplevel: toplevel,
                buffers: shm_buffers(&shm, &qh, 64),
                configured: false,
                due: false,
                commits: 0,
                callbacks: 0,
                presented: 0,
                discarded: 0,
            });
        }
        let mut client = Self {
            _conn: conn,
            queue,
            qh,
            state,
            presentation,
        };
        client.flush();
        client
    }

    fn read(queue: &mut EventQueue<State>, state: &mut State) {
        if let Some(guard) = queue.prepare_read() {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("the client's connection broke: {e}"),
            }
        }
        queue.dispatch_pending(state).unwrap();
    }

    fn flush(&mut self) {
        self.queue.flush().unwrap();
    }

    /// Reads what came; every window that may draw draws its next frame.
    fn answer(&mut self) {
        Self::read(&mut self.queue, &mut self.state);
        for (index, w) in self.state.windows.iter_mut().enumerate() {
            if !w.configured || !w.due {
                continue;
            }
            w.due = false;
            w.commits += 1;
            w.surface
                .attach(Some(&w.buffers[(w.commits % 2) as usize]), 0, 0);
            w.surface.damage_buffer(0, 0, 64, 64);
            // Both ask for a frame callback (Xwayland does too); each is
            // paced by its own kind.
            w.surface.frame(&self.qh, index);
            if w.pacing == Pacing::Feedback {
                self.presentation.feedback(&w.surface, &self.qh, index);
            }
            w.surface.commit();
        }
        self.flush();
    }

    fn window(&self, pacing: Pacing) -> &Busy {
        self.state
            .windows
            .iter()
            .find(|w| w.pacing == pacing)
            .unwrap()
    }
}

/// Context switches of the calling thread so far.
fn thread_switches() -> u64 {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
    status
        .lines()
        .filter(|l| {
            l.starts_with("voluntary_ctxt_switches") || l.starts_with("nonvoluntary_ctxt_switches")
        })
        .filter_map(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        .sum()
}

#[derive(Debug, Clone, Copy, Default)]
struct Counts {
    turns: u64,
    switches: u64,
    frames: u64,
    frame_paced: u64,
    feedback_paced: u64,
    presented: u64,
    discarded: u64,
}

/// Runs the loop for `duration`: each turn waits for the next event (a
/// timer, the client), then the client answers. Returns what happened.
fn run(c: &mut Compositor, client: &mut Client, duration: Duration) -> Counts {
    let output = c.state.scene.outputs()[0].clone();
    let before = |c: &Compositor, client: &Client| Counts {
        turns: 0,
        switches: thread_switches(),
        frames: c.state.backend.frames_submitted(&output),
        frame_paced: client.window(Pacing::FrameCallback).commits,
        feedback_paced: client.window(Pacing::Feedback).commits,
        presented: client.window(Pacing::Feedback).presented,
        discarded: client.window(Pacing::Feedback).discarded,
    };
    let start = before(c, client);
    let deadline = Instant::now() + duration;
    let mut turns = 0;
    while let Some(left) = deadline.checked_duration_since(Instant::now()) {
        c.dispatch(left.min(Duration::from_secs(1)));
        client.answer();
        turns += 1;
    }
    let end = before(c, client);
    Counts {
        turns,
        switches: end.switches - start.switches,
        frames: end.frames - start.frames,
        frame_paced: end.frame_paced - start.frame_paced,
        feedback_paced: end.feedback_paced - start.feedback_paced,
        presented: end.presented - start.presented,
        discarded: end.discarded - start.discarded,
    }
}

/// See the module documentation. The budget in the dark: no frame, at
/// most a commit and a half a second of the frame-paced window (one a
/// second, by the sweep), no `presented`, and at most 15 turns of the loop
/// and 30 wake-ups of its thread a second (the sweep runs four times a
/// second; the window's commit and its answer are two more). Lit, the same
/// windows draw at the output's rate (dozens a second), which shows the
/// budget is the power-off's doing.
#[test]
fn powered_off_monitors_throttle_clients_and_leave_limen_near_idle() {
    let mut c = Compositor::start_with("perf-dark", |o| {
        o.size = (320, 240);
        o.fallback_placement = true;
    });
    let mut client = Client::connect(&mut c);
    let shown = Instant::now();
    while c.state.scene.toplevels().filter(|n| n.is_visible()).count() < 2 {
        assert!(
            shown.elapsed() < Duration::from_secs(30),
            "the windows never showed"
        );
        c.dispatch(Duration::from_millis(50));
        client.answer();
    }

    let lit = run(&mut c, &mut client, Duration::from_millis(1500));
    eprintln!("lit, 1.5 s: {lit:?}");
    assert!(
        lit.frame_paced >= 15 && lit.feedback_paced >= 15,
        "the windows did not draw while lit: {lit:?}"
    );
    assert!(lit.presented >= 10, "nothing presented while lit: {lit:?}");

    c.state.power_off_monitors("a test");
    // What was on its way when they went off.
    run(&mut c, &mut client, Duration::from_millis(1200));
    let secs = 4.0;
    let dark = run(&mut c, &mut client, Duration::from_secs_f64(secs));
    eprintln!("dark, {secs} s: {dark:?}");
    assert_eq!(dark.frames, 0, "frames while powered off: {dark:?}");
    assert_eq!(dark.presented, 0, "presented while powered off: {dark:?}");
    assert!(
        dark.frame_paced as f64 <= 1.5 * secs,
        "the frame-paced window was not throttled: {dark:?}"
    );
    assert!(
        dark.frame_paced >= 2,
        "the frame-paced window was not answered at all: {dark:?}"
    );
    assert!(
        dark.feedback_paced <= 1,
        "the feedback-paced window was not throttled: {dark:?}"
    );
    assert!(
        dark.turns as f64 <= 15.0 * secs,
        "limen's loop turned {} times a second in the dark: {dark:?}",
        dark.turns as f64 / secs
    );
    assert!(
        dark.switches as f64 <= 30.0 * secs,
        "limen's loop woke {} times a second in the dark: {dark:?}",
        dark.switches as f64 / secs
    );
    assert!(lit.turns as f64 / 1.5 > 2.0 * dark.turns as f64 / secs);

    // Waking draws a fresh frame at once: what both windows committed in
    // the dark is shown and presented, and they draw on.
    let output = c.state.scene.outputs()[0].clone();
    let frames = c.state.backend.frames_submitted(&output);
    let presented = client.window(Pacing::Feedback).presented;
    let callbacks = client.window(Pacing::FrameCallback).callbacks;
    let woken = Instant::now();
    use limen::backend::TestInput;
    c.state.pointer_to(5.0, 5.0);
    while c.state.backend.frames_submitted(&output) == frames
        || client.window(Pacing::Feedback).presented == presented
        || client.window(Pacing::FrameCallback).callbacks == callbacks
    {
        assert!(
            woken.elapsed() < Duration::from_secs(2),
            "no fresh frame after the wake"
        );
        c.dispatch(Duration::from_millis(50));
        client.answer();
    }
    eprintln!("first frame {:?} after the wake", woken.elapsed());
    let again = run(&mut c, &mut client, Duration::from_millis(1000));
    assert!(
        again.frame_paced >= 10 && again.feedback_paced >= 10,
        "the windows did not draw again after the wake: {again:?}"
    );
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            state.globals.push((name, interface, version));
        }
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        xdg: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg.ack_configure(serial);
            if let Some(w) = state.windows.iter_mut().find(|w| w.xdg == *xdg)
                && !w.configured
            {
                w.configured = true;
                w.due = true;
            }
        }
    }
}

impl Dispatch<WlCallback, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            let w = &mut state.windows[*index];
            w.callbacks += 1;
            if w.pacing == Pacing::FrameCallback {
                w.due = true;
            }
        }
    }
}

impl Dispatch<WpPresentationFeedback, usize> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let w = &mut state.windows[*index];
        match event {
            wp_presentation_feedback::Event::Presented { .. } => {
                w.presented += 1;
                w.due = true;
            }
            wp_presentation_feedback::Event::Discarded => {
                w.discarded += 1;
                w.due = true;
            }
            _ => {}
        }
    }
}

impl Dispatch<WpPresentation, ()> for State {
    fn event(
        _: &mut Self,
        _: &WpPresentation,
        _: wp_presentation::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgToplevel,
        _: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

wayland_client::delegate_noop!(State: ignore WlCompositor);
wayland_client::delegate_noop!(State: ignore WlShm);
wayland_client::delegate_noop!(State: ignore WlShmPool);
wayland_client::delegate_noop!(State: ignore WlBuffer);
wayland_client::delegate_noop!(State: ignore WlSurface);
