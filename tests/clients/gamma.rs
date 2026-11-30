//! `wlr-gamma-control-unstable-v1` (night light), against the headless
//! backend's software gamma path (`Limen::headless_software_gamma`): one
//! control per output, the ramp from the client's table (bounded reads,
//! the size exactly), `failed` and `invalid_gamma` where the protocol says,
//! the ramp gone with the control, its client or its output, kept through
//! DPMS and the session lock, and left out of screenshots. The pixels the
//! monitor would show are `Limen::read_displayed_frame`.

use std::os::fd::{AsFd, OwnedFd};

use limen::render::capture::RgbaImage;
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop, protocol::wl_output::WlOutput,
};
use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_manager_v1::ExtSessionLockManagerV1;
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
};

use crate::{
    client::{ClientState, TestClient, pid},
    harness::{Compositor, assert_pixel},
};

const SIZE: u32 = 256;
/// A warm white point as wlsunset makes one: encoded values scaled.
const WARM: [f64; 3] = [1.0, 0.8, 0.6];
/// White through [`WARM`].
const WARM_WHITE: [u8; 3] = [255, 204, 153];

impl Dispatch<ZwlrGammaControlV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        control: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => {
                state
                    .log
                    .push(format!("gamma-size {} {size}", pid(control)));
            }
            zwlr_gamma_control_v1::Event::Failed => {
                state.log.push(format!("gamma-failed {}", pid(control)));
            }
            _ => {}
        }
    }
}
delegate_noop!(ClientState: ignore ZwlrGammaControlManagerV1);

/// A compositor with the software gamma path (ramps of [`SIZE`]) and the
/// fallback placement.
fn start(name: &str) -> Compositor {
    let mut c = Compositor::start_fallback(name);
    c.state.headless_software_gamma(Some(SIZE));
    c
}

/// The table of a ramp scaling each channel by `factors`, `size` entries.
fn table(size: u32, factors: [f64; 3]) -> Vec<u8> {
    let n = size as usize;
    let mut bytes = Vec::new();
    for f in factors {
        for i in 0..n {
            let v = (65535.0 * i as f64 / (n - 1) as f64 * f).round() as u16;
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    bytes
}

fn memfd(bytes: &[u8]) -> OwnedFd {
    let fd = rustix::fs::memfd_create("limen-test-gamma", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::io::pwrite(&fd, bytes, 0).unwrap();
    fd
}

/// A control for `output`, and what the compositor said to it.
fn get_control(
    c: &mut Compositor,
    client: &mut TestClient,
    output: &WlOutput,
) -> (ZwlrGammaControlV1, Result<u32, ()>) {
    let manager: ZwlrGammaControlManagerV1 = client.bind(1);
    let control = manager.get_gamma_control(output, &client.qh, ());
    client.roundtrip(c).unwrap();
    let id = pid(&control);
    let answer = if client.state.has(&format!("gamma-failed {id}")) {
        Err(())
    } else {
        let size = client
            .state
            .with_prefix(&format!("gamma-size {id} "))
            .pop()
            .expect("neither gamma_size nor failed");
        Ok(size.rsplit(' ').next().unwrap().parse().unwrap())
    };
    // Ids are reused: the lines go once read.
    client
        .state
        .log
        .retain(|l| !l.starts_with(&format!("gamma-size {id} ")));
    (control, answer)
}

fn failed(client: &TestClient, control: &ZwlrGammaControlV1) -> bool {
    client.state.has(&format!("gamma-failed {}", pid(control)))
}

/// What the primary output's monitor shows.
fn displayed(c: &Compositor) -> RgbaImage {
    let output = c.state.scene.primary_output().cloned().unwrap();
    c.state.read_displayed_frame(&output).unwrap()
}

fn ramp_set(c: &Compositor) -> bool {
    let output = c.state.scene.primary_output().cloned().unwrap();
    c.state.backend.gamma_ramp(&output).is_some()
}

/// The middle of the window `app`.
fn middle(c: &Compositor, app: &str) -> (u32, u32) {
    let g = c.window_geometry(app);
    (
        (g.loc.x + g.size.w / 2) as u32,
        (g.loc.y + g.size.h / 2) as u32,
    )
}

#[test]
fn one_control_per_output_and_the_ramp_goes_with_it() {
    let mut c = start("gamma-rules");
    let mut app = TestClient::connect(&mut c);
    assert!(app.has_global("zwlr_gamma_control_manager_v1"));
    let _window = app.window(&mut c, "white", 0xffffff);
    c.settle();
    let at = middle(&c, "white");
    let output: WlOutput = app.bind(4);

    let (first, size) = get_control(&mut c, &mut app, &output);
    assert_eq!(size, Ok(SIZE));
    // A second control for the output, from the same client or another:
    // failed at once; the first keeps working.
    let (second, size) = get_control(&mut c, &mut app, &output);
    assert_eq!(size, Err(()));
    let mut other = TestClient::connect(&mut c);
    let other_output: WlOutput = other.bind(4);
    let (third, size) = get_control(&mut c, &mut other, &other_output);
    assert_eq!(size, Err(()));
    // set_gamma on a failed control does nothing.
    second.set_gamma(memfd(&table(SIZE, [0.0; 3])).as_fd());
    app.roundtrip(&mut c).unwrap();
    assert!(!ramp_set(&c));

    first.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    app.roundtrip(&mut c).unwrap();
    c.settle();
    assert!(!failed(&app, &first));
    assert_pixel(&displayed(&c), at.0, at.1, WARM_WHITE, 1);
    // Screenshots are the frame without the ramp, as the display engine
    // applies it after scan-out.
    assert_pixel(&c.frame(), at.0, at.1, [255, 255, 255], 0);
    c.save(&displayed(&c), "gamma-warm-displayed");

    // A new ramp replaces it.
    first.set_gamma(memfd(&table(SIZE, [0.5, 0.5, 1.0])).as_fd());
    app.roundtrip(&mut c).unwrap();
    assert_pixel(&displayed(&c), at.0, at.1, [128, 128, 255], 1);

    // Destroyed: the ramp goes, and the output is free for another client.
    first.destroy();
    second.destroy();
    third.destroy();
    app.roundtrip(&mut c).unwrap();
    assert!(!ramp_set(&c));
    assert_pixel(&displayed(&c), at.0, at.1, [255, 255, 255], 0);
    let (theirs, size) = get_control(&mut c, &mut other, &other_output);
    assert_eq!(size, Ok(SIZE));
    theirs.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    other.roundtrip(&mut c).unwrap();
    assert!(ramp_set(&c));
    // The client dies: its ramp goes.
    other.die();
    c.run_until("the ramp gone with its client", |c| !ramp_set(c));
    assert_pixel(&displayed(&c), at.0, at.1, [255, 255, 255], 0);
    assert!(app.roundtrip(&mut c).is_ok());
}

/// Makes the fd of one case.
type MakeFd = Box<dyn Fn() -> OwnedFd>;

/// The table must be a regular file of exactly `3 × size` `u16`s, read
/// without mapping it and without a read that could block.
#[test]
fn tables_of_every_wrong_kind() {
    let mut c = start("gamma-tables");
    let right = table(SIZE, WARM);
    // (what, the fd, protocol error expected (else failed))
    let cases: Vec<(&str, MakeFd, bool)> = vec![
        (
            "short by one entry",
            Box::new(|| memfd(&table(SIZE, WARM)[..(SIZE as usize * 6 - 2)])),
            true,
        ),
        (
            "one entry too many",
            Box::new(|| {
                let mut t = table(SIZE, WARM);
                t.extend_from_slice(&[0, 0]);
                memfd(&t)
            }),
            true,
        ),
        ("empty", Box::new(|| memfd(&[])), true),
        (
            "huge (a sparse 1 GiB file)",
            Box::new(|| {
                let fd = memfd(&[]);
                rustix::fs::ftruncate(&fd, 1 << 30).unwrap();
                fd
            }),
            true,
        ),
        (
            "a pipe whose writer stays open (a blocking read would hang)",
            Box::new(|| {
                let (r, w) = rustix::pipe::pipe().unwrap();
                rustix::io::write(&w, &table(SIZE, WARM)[..512]).unwrap();
                std::mem::forget(w);
                r
            }),
            false,
        ),
        (
            "a pipe whose writer was closed",
            Box::new(|| {
                let (r, w) = rustix::pipe::pipe().unwrap();
                drop(w);
                r
            }),
            false,
        ),
        (
            "a socket",
            Box::new(|| std::os::unix::net::UnixStream::pair().unwrap().0.into()),
            false,
        ),
        (
            "/dev/zero",
            Box::new(|| std::fs::File::open("/dev/zero").unwrap().into()),
            false,
        ),
        (
            "a directory",
            Box::new(|| std::fs::File::open("/").unwrap().into()),
            false,
        ),
    ];
    for (what, fd, error) in cases {
        let mut app = TestClient::connect(&mut c);
        let output: WlOutput = app.bind(4);
        let (control, size) = get_control(&mut c, &mut app, &output);
        assert_eq!(size, Ok(SIZE), "{what}");
        control.set_gamma(fd().as_fd());
        let result = app.roundtrip(&mut c);
        if error {
            assert!(result.is_err(), "{what}: no protocol error");
            let e = app.conn.protocol_error().expect("a protocol error");
            assert_eq!(e.object_interface, "zwlr_gamma_control_v1", "{what}");
            assert_eq!(e.code, 1, "{what}: invalid_gamma");
        } else {
            assert!(result.is_ok(), "{what}: {result:?}");
            assert!(failed(&app, &control), "{what}: not failed");
        }
        // Nothing was set, and the control (or its client) is gone: the
        // output is free again.
        c.settle();
        assert!(!ramp_set(&c), "{what}");
        drop(app);
        c.settle();
    }
    // The table shrunk after it was sent: the compositor reads what is
    // there when it handles the request.
    let mut app = TestClient::connect(&mut c);
    let output: WlOutput = app.bind(4);
    let (control, _) = get_control(&mut c, &mut app, &output);
    let fd = memfd(&right);
    control.set_gamma(fd.as_fd());
    rustix::fs::ftruncate(&fd, 100).unwrap();
    assert!(app.roundtrip(&mut c).is_err());
    assert_eq!(app.conn.protocol_error().unwrap().code, 1);
    drop(app);
    // The right table from a file whose offset is at its end (written
    // with write(2), as a client might): read from offset 0.
    let mut app = TestClient::connect(&mut c);
    let output: WlOutput = app.bind(4);
    let (control, _) = get_control(&mut c, &mut app, &output);
    let fd = rustix::fs::memfd_create("limen-test-gamma", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::io::write(&fd, &right).unwrap();
    control.set_gamma(fd.as_fd());
    app.roundtrip(&mut c).unwrap();
    assert!(ramp_set(&c));
}

/// Without the software path (the headless default) every control fails;
/// a sandboxed client does not see the global (`shell.rs`).
#[test]
fn no_ramps_where_the_backend_cannot_set_them() {
    let mut c = Compositor::start("gamma-none");
    let mut app = TestClient::connect(&mut c);
    let output: WlOutput = app.bind(4);
    let (control, size) = get_control(&mut c, &mut app, &output);
    assert_eq!(size, Err(()));
    control.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    app.roundtrip(&mut c).unwrap();
    assert!(!ramp_set(&c));
}

/// DPMS keeps the ramp; an unplugged output fails its control and takes
/// the ramp away (a monitor plugged in again is a new output: a new
/// control); a removed output too; the other output keeps its own.
#[test]
fn the_ramp_follows_its_output() {
    let mut c = Compositor::start_with("gamma-outputs", |o| {
        o.outputs = limen::output::spec::parse_list("640x480,640x480").unwrap();
    });
    c.state.headless_software_gamma(Some(SIZE));
    let mut app = TestClient::connect(&mut c);
    let outputs = app.bind_outputs();
    app.roundtrip(&mut c).unwrap();
    let named = |app: &TestClient, name: &str| {
        outputs
            .iter()
            .map(|(_, o)| o.clone())
            .find(|o| app.output_name(o).as_deref() == Some(name))
            .unwrap()
    };
    let one = named(&app, "HEADLESS-1");
    let two = named(&app, "HEADLESS-2");
    let (c1, _) = get_control(&mut c, &mut app, &one);
    let (c2, _) = get_control(&mut c, &mut app, &two);
    c1.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    c2.set_gamma(memfd(&table(SIZE, [0.5; 3])).as_fd());
    app.roundtrip(&mut c).unwrap();
    let ramp = |c: &Compositor, name: &str| {
        let o = c.state.scene.output_named(name).cloned()?;
        c.state.backend.gamma_ramp(&o)
    };
    assert!(ramp(&c, "HEADLESS-1").is_some() && ramp(&c, "HEADLESS-2").is_some());
    // DPMS off and on: kept.
    c.state.headless_set_power("HEADLESS-1", false).unwrap();
    c.settle();
    c.state.headless_set_power("HEADLESS-1", true).unwrap();
    c.settle();
    app.roundtrip(&mut c).unwrap();
    assert!(!failed(&app, &c1));
    assert!(ramp(&c, "HEADLESS-1").is_some());
    let o1 = c.state.scene.output_named("HEADLESS-1").cloned().unwrap();
    assert_pixel(
        &c.state.read_displayed_frame(&o1).unwrap(),
        10,
        10,
        // The background (0x202838) through WARM.
        [0x20, 32, 34],
        1,
    );
    // HEADLESS-1 unplugged: failed, the ramp gone; HEADLESS-2 keeps its.
    let first = c.state.backend.outputs()[0].clone();
    c.state.headless_unplug();
    c.settle();
    app.roundtrip(&mut c).unwrap();
    assert!(failed(&app, &c1));
    assert!(!failed(&app, &c2));
    assert!(c.state.backend.gamma_ramp(&first).is_none());
    assert!(ramp(&c, "HEADLESS-2").is_some());
    // Plugged in again: a new control is needed (the old one stays failed).
    c.state.headless_plug((640, 480));
    c.settle();
    app.roundtrip(&mut c).unwrap();
    assert!(c.state.backend.gamma_ramp(&first).is_none());
    let outputs = app.bind_outputs();
    app.roundtrip(&mut c).unwrap();
    let again = outputs
        .iter()
        .map(|(_, o)| o.clone())
        .find(|o| app.output_name(o).as_deref() == Some("HEADLESS-1"))
        .unwrap();
    let (c1, size) = get_control(&mut c, &mut app, &again);
    assert_eq!(size, Ok(SIZE));
    c1.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    app.roundtrip(&mut c).unwrap();
    assert!(ramp(&c, "HEADLESS-1").is_some());
    // HEADLESS-2 removed for good: failed.
    c.state.headless_remove_output("HEADLESS-2").unwrap();
    c.settle();
    app.roundtrip(&mut c).unwrap();
    assert!(failed(&app, &c2));
    assert!(!failed(&app, &c1));
}

/// Powered off through `zwlr_output_power_v1` and woken by the pointer:
/// the control lives on, the ramp is what the monitor shows again, in a
/// frame drawn anew after the wake; a ramp set while the output is dark is
/// the one it wakes with (on DRM the power-on modeset writes `GAMMA_LUT`:
/// `backend::drm::gamma::tests::power_off_and_on_keep_the_ramp`).
#[test]
fn a_ramp_stays_across_power_off_and_on() {
    use limen::backend::TestInput;
    use wayland_protocols_wlr::output_power_management::v1::client::zwlr_output_power_v1;
    let mut c = start("gamma-power");
    let mut app = TestClient::connect(&mut c);
    let _window = app.window(&mut c, "white", 0xffffff);
    c.settle();
    let at = middle(&c, "white");
    let output: WlOutput = app.bind(4);
    let (control, size) = get_control(&mut c, &mut app, &output);
    assert_eq!(size, Ok(SIZE));
    control.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    app.roundtrip(&mut c).unwrap();
    c.settle();
    assert_pixel(&displayed(&c), at.0, at.1, WARM_WHITE, 1);

    // Off, as the lock daemon's idle timeout does it.
    let mut daemon = TestClient::connect(&mut c);
    let (_manager, controls) = crate::output_power::power_controls(&mut c, &mut daemon);
    for (_, power) in &controls {
        power.set_mode(zwlr_output_power_v1::Mode::Off);
    }
    daemon.roundtrip(&mut c).unwrap();
    let primary = c.state.scene.primary_output().cloned().unwrap();
    assert!(!c.state.backend.output_presents(&primary));
    app.roundtrip(&mut c).unwrap();
    assert!(!failed(&app, &control), "power off keeps the control");
    assert!(ramp_set(&c));
    // Woken by the pointer: still warm, in a frame drawn after the wake.
    let frames = c.state.backend.frames_presented(&primary);
    c.state.pointer_to(5.0, 5.0);
    c.settle();
    assert!(c.state.backend.output_presents(&primary));
    assert!(c.state.backend.frames_presented(&primary) > frames);
    app.roundtrip(&mut c).unwrap();
    assert!(!failed(&app, &control));
    assert_pixel(&displayed(&c), at.0, at.1, WARM_WHITE, 1);
    assert_pixel(&c.frame(), at.0, at.1, [255, 255, 255], 0);

    // A new ramp while dark is the one it wakes with.
    for (_, power) in &controls {
        power.set_mode(zwlr_output_power_v1::Mode::Off);
    }
    daemon.roundtrip(&mut c).unwrap();
    assert!(!c.state.backend.output_presents(&primary));
    control.set_gamma(memfd(&table(SIZE, [0.5; 3])).as_fd());
    app.roundtrip(&mut c).unwrap();
    assert!(!failed(&app, &control));
    let frames = c.state.backend.frames_presented(&primary);
    c.state.tap(30);
    c.settle();
    assert!(c.state.backend.frames_presented(&primary) > frames);
    assert_pixel(&displayed(&c), at.0, at.1, [128, 128, 128], 1);
}

/// The session lock leaves the ramp as it is (night light stays on the
/// lock screen); an all-zero ramp is a black screen, accepted.
#[test]
fn the_lock_keeps_the_ramp_and_a_black_ramp_is_taken() {
    let mut c = start("gamma-lock");
    let mut app = TestClient::connect(&mut c);
    let output: WlOutput = app.bind(4);
    let (control, _) = get_control(&mut c, &mut app, &output);
    control.set_gamma(memfd(&table(SIZE, WARM)).as_fd());
    app.roundtrip(&mut c).unwrap();

    let mut lock = TestClient::connect(&mut c);
    let lock_output: WlOutput = lock.bind(4);
    let manager: ExtSessionLockManagerV1 = lock.bind(1);
    let session_lock = manager.lock(&lock.qh, ());
    let surface = lock.surface();
    let role = session_lock.get_lock_surface(&surface, &lock_output, &lock.qh, ());
    lock.pump_until(&mut c, "the lock surface's configure", |s, _| {
        s.values.contains_key("lock-configure")
    });
    let configure = lock.state.values["lock-configure"].clone();
    let mut parts = configure.split(' ').map(|v| v.parse::<i32>().unwrap());
    let (serial, w, h) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    role.ack_configure(serial as u32);
    let white = lock.solid(w, h, 0xffffff);
    surface.attach(Some(&white), 0, 0);
    surface.commit();
    lock.pump_until(&mut c, "locked", |s, _| s.has("session-locked"));
    c.settle();
    app.roundtrip(&mut c).unwrap();
    assert!(!failed(&app, &control));
    assert_pixel(&displayed(&c), 20, 20, WARM_WHITE, 1);
    assert_pixel(&c.frame(), 20, 20, [255, 255, 255], 0);

    // While locked, a ramp of zeros: the monitor shows black.
    control.set_gamma(memfd(&table(SIZE, [0.0; 3])).as_fd());
    app.roundtrip(&mut c).unwrap();
    assert_pixel(&displayed(&c), 20, 20, [0, 0, 0], 0);
    let state = c.state.debug_state();
    assert_eq!(state["gamma"][0]["black"], true, "{}", state["gamma"]);
    // Its client goes: back to the lock's white.
    app.die();
    c.run_until("the ramp gone with its client", |c| !ramp_set(c));
    assert_pixel(&displayed(&c), 20, 20, [255, 255, 255], 0);
}

/// The stub client's `--gamma`: a ramp while it runs, none after.
#[test]
fn the_stub_client_holds_a_ramp_while_it_runs() {
    let mut c = start("gamma-stub");
    let client = c.spawn_client(&["--gamma", "1,0.8,0.6", "--duration", "30"]);
    c.run_until("the stub client's ramp", |c| ramp_set(c));
    c.run_until("the stub client's gamma-size line", |c| {
        c.client(client).has_line("gamma-size HEADLESS-1 256")
    });
    c.settle();
    // The background through the ramp.
    assert_pixel(&displayed(&c), 5, 5, [0x20, 32, 34], 1);
    c.client(client).terminate();
    c.run_until("the ramp gone with the stub client", |c| !ramp_set(c));
}
