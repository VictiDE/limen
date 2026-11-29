//! The window manager's socket: a hostile or buggy window manager
//! (`limen_window_management_v1` and `limen_materials_v1` from the
//! generator: requests out of sequence, nodes stacked on themselves,
//! absurd transforms, scales, clips and motion, views of windows that
//! went, pointer operations without a press, updates never finished,
//! disconnects in the middle of one) while applications keep mapping
//! windows; and an ordinary client reaching for the privileged globals.

use std::time::{Duration, Instant};

use crate::{
    client::Fuzzer,
    generator::Mix,
    harness::Compositor,
    regress::sync,
    session::{Totals, fd_names},
    wire::Val::*,
};

fn env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

/// An application that keeps its windows mapped and answered.
struct App {
    f: Fuzzer,
}

impl App {
    fn start(c: &mut Compositor, seed: u64, memfds: &'static str) -> Self {
        let runtime = c.runtime_dir().to_path_buf();
        let mut f = Fuzzer::connect(&c.state.socket_path, seed, "app", &runtime);
        f.memfd_name = memfds;
        f.get_registry();
        sync(c, &mut f);
        for i in 0..3 {
            f.toplevel(&format!("app-{i}"));
        }
        // A popup on the first window, once it is mapped.
        sync(c, &mut f);
        Self { f }
    }

    /// Answers configures with buffers of the asked size, now and then
    /// draws again, and checks it is answered.
    fn tend(&mut self, c: &mut Compositor) {
        for _ in 0..4 {
            self.f.autopilot();
        }
        let surfaces = self.f.live("wl_surface");
        if let Some(&s) = surfaces.first() {
            self.f.req(s, "frame", vec![N(0)]);
            self.f.req(s, "commit", vec![]);
        }
        assert!(
            self.f.roundtrip(c, Duration::from_secs(20)),
            "an application got no answer"
        );
        assert!(
            !self.f.dead(),
            "an application was disconnected: {:?}",
            self.f.error
        );
    }
}

/// One window manager connection fuzzing for `steps`.
fn wm_episode(
    c: &mut Compositor,
    seed: u64,
    steps: usize,
    apps: &mut [App],
    totals: &mut Totals,
    memfds: (&'static str, &'static str),
) {
    let runtime = c.runtime_dir().to_path_buf();
    let mut wm = Fuzzer::connect(
        &c.state.wm_socket_path,
        seed,
        &format!("wm{seed}"),
        &runtime,
    );
    wm.focus = Some("limen_");
    wm.memfd_name = memfds.0;
    // Stopping the session is the window manager's right, not a fault.
    wm.never = vec![
        ("limen_window_manager_v1", "exit_session"),
        ("limen_window_manager_v1", "update_finish"),
    ];
    wm.get_registry();
    sync(c, &mut wm);
    wm.bind_all();
    let mix = Mix {
        absurd: 0.3,
        fatal: if seed.is_multiple_of(2) { 0.0 } else { 0.01 },
    };
    // Every other window manager never finishes an update.
    let finishes = !seed.is_multiple_of(3);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        for step in 0..steps {
            if wm.dead() {
                break;
            }
            let manager = wm.live("limen_window_manager_v1").first().copied();
            let open = manager.is_some_and(|m| wm.info(m).ready);
            // Update-state requests belong in an update: mostly then.
            if open || wm.rng.chance(0.1) {
                wm.step(mix);
            }
            if let Some(m) = manager {
                if open && finishes && wm.rng.chance(0.15) {
                    wm.info_mut(m).ready = false;
                    wm.req(m, "update_finish", vec![]);
                } else if !open && wm.rng.chance(0.3) {
                    wm.req(m, "update_dirty", vec![]);
                }
            }
            if step % 8 == 0 {
                wm.pump(c);
            }
            if step % 64 == 63 {
                for app in apps.iter_mut() {
                    app.tend(c);
                }
                for v in c.state.scene.visible_surfaces() {
                    assert!(
                        v.dst.iter().all(|x| x.is_finite()),
                        "a surface is drawn at {:?}\n{}",
                        v.dst,
                        wm.trace_text()
                    );
                }
            }
        }
        wm.roundtrip(c, Duration::from_secs(20));
    }));
    if let Err(panic) = result {
        eprintln!("window manager seed {seed}: {}", wm.trace_text());
        std::panic::resume_unwind(panic);
    }
    let trace = wm.trace_text();
    if let Some(e) = &wm.error {
        assert!(
            e.is_defined(),
            "an error the protocol does not define: {e:?}\n{trace}"
        );
    }
    // A panic the guard caught: only wayland-rs's on a null string where
    // none may be, which ended this window manager.
    if c.state.guard.caught > totals.guarded {
        assert!(
            wm.sent_null_string && wm.error.as_ref().is_some_and(|e| e.code == 3),
            "the compositor panicked while handling the window manager: {:?}\n{trace}",
            c.state.guard.last
        );
        totals.guarded = c.state.guard.caught;
    }
    totals.add(&wm);
    totals.episodes += 1;
    // Gone in the middle of whatever it did: the applications go on, and
    // nothing of the window manager's stays.
    drop(wm);
    let deadline = Instant::now() + Duration::from_secs(5);
    let wm_fds = format!("memfd:{}", memfds.0);
    while !fd_names(&wm_fds).is_empty() {
        assert!(
            Instant::now() < deadline,
            "the window manager's pools are still held: {:?}\n{trace}",
            fd_names(&wm_fds)
        );
        c.dispatch(Duration::from_millis(5));
    }
    for app in apps.iter_mut() {
        app.tend(c);
    }
    let state = serde_json::to_string(&c.state.debug_state()).unwrap();
    assert!(state.contains("\"windows\""));
}

#[test]
fn fuzz_window_manager() {
    let _one = crate::session::ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let seconds: Option<u64> = env("LIMEN_FUZZ_SECONDS");
    let first: u64 = env("LIMEN_FUZZ_SEED").unwrap_or(7000);
    let steps: usize = env("LIMEN_FUZZ_STEPS").unwrap_or(400);
    let mut c = Compositor::start_with("fuzz-wm", |o| {
        o.hold_timeouts.configure = Duration::from_millis(300);
        o.hold_timeouts.buffer = Duration::from_millis(300);
        o.hold_timeouts.input = Duration::from_millis(300);
    });
    let memfds = (
        crate::session::memfd_name("wm"),
        crate::session::memfd_name("app"),
    );
    let mut apps: Vec<App> = (0..2)
        .map(|i| App::start(&mut c, 100 + i, memfds.1))
        .collect();
    let mut totals = Totals::default();
    let started = Instant::now();
    let mut seed = first;
    loop {
        match seconds {
            Some(s) if started.elapsed() >= Duration::from_secs(s) => break,
            None if seed >= first + 16 => break,
            _ => {}
        }
        eprintln!("window manager seed {seed}");
        wm_episode(&mut c, seed, steps, &mut apps, &mut totals, memfds);
        seed += 1;
    }
    totals.fuzz_time = started.elapsed();
    let table = totals.table();
    eprintln!("fuzz-wm: {table}");
    let _ = std::fs::create_dir_all(crate::harness::artifacts_dir());
    let _ = std::fs::write(
        crate::harness::artifacts_dir().join("fuzz-wm-coverage.md"),
        &table,
    );
    // The window managers' and the applications' pools are gone with
    // them.
    drop(apps);
    let deadline = Instant::now() + Duration::from_secs(15);
    let all = |c: &str| fd_names(c);
    let held = || {
        let mut v = all(&format!("memfd:{}", memfds.0));
        v.extend(all(&format!("memfd:{}", memfds.1)));
        v
    };
    while !held().is_empty() {
        if Instant::now() > deadline {
            let mut clients = 0;
            c.state
                .display_handle
                .backend_handle()
                .with_all_clients(|_| clients += 1);
            panic!(
                "the clients' pools are still held: {:?}; holds {}, clients {clients}, toplevels {}, shells {}, layers {}, views {}, lock {:?}",
                held(),
                c.state.wm.held(),
                c.state.scene.toplevels().count(),
                c.state.scene.shells().count(),
                c.state.scene.layers().count(),
                c.state.scene.views().count(),
                c.state.scene.lock.entries().len(),
            );
        }
        c.dispatch(Duration::from_millis(5));
    }
}

/// An ordinary client does not see the window manager's global and
/// cannot bind it by its name; a second window manager connection gets
/// `already_bound`.
#[test]
fn ordinary_clients_and_the_window_managers_global() {
    let mut c = Compositor::start("privileged-global");
    let wm = c.connect_wm();
    let runtime = c.runtime_dir().to_path_buf();
    let mut f = Fuzzer::connect(&c.state.socket_path, 1, "ordinary", &runtime);
    f.get_registry();
    sync(&mut c, &mut f);
    assert!(
        !f.globals.iter().any(|g| g.1 == "limen_window_manager_v1"),
        "an ordinary client sees the window manager's global"
    );
    // The name the window manager saw, bound by guessing.
    let name = c
        .wm(wm)
        .state
        .globals
        .iter()
        .find(|g| g.1 == "limen_window_manager_v1")
        .map(|g| g.0)
        .unwrap();
    let registry = f.registry.unwrap();
    f.req(
        registry,
        "bind",
        vec![
            U(name),
            S(Some(b"limen_window_manager_v1".to_vec())),
            U(1),
            N(0),
        ],
    );
    sync(&mut c, &mut f);
    assert!(
        f.dead(),
        "an ordinary client bound the window manager's global"
    );
    // A second connection of the window manager's process binds again.
    let mut second = Fuzzer::connect(&c.state.wm_socket_path, 2, "second", &runtime);
    second.get_registry();
    sync(&mut c, &mut second);
    second.bind("limen_window_manager_v1").unwrap();
    sync(&mut c, &mut second);
    assert_eq!(
        second.error.as_ref().and_then(|e| e.name),
        Some("already_bound"),
        "{:?}",
        second.error
    );
    assert!(c.wm(wm).pump().is_ok());
}
