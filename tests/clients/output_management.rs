//! `wlr-output-management-unstable-v1`: the heads a tool sees, and
//! configurations it applies (positions, scale, transform, a custom mode,
//! a head turned off and on), tests, outdated serials and refusals; and
//! `wlr-randr` itself where it is installed (`LIMEN_WLR_RANDR`, else on the
//! PATH).

use std::process::Command;

use wayland_client::{Connection, Dispatch, QueueHandle};
use wayland_protocols_wlr::output_management::v1::client::{
    zwlr_output_configuration_head_v1::ZwlrOutputConfigurationHeadV1,
    zwlr_output_configuration_v1::{self, ZwlrOutputConfigurationV1},
    zwlr_output_head_v1::{self, ZwlrOutputHeadV1},
    zwlr_output_manager_v1::{self, ZwlrOutputManagerV1},
    zwlr_output_mode_v1::{self, ZwlrOutputModeV1},
};

use crate::{
    client::{ClientState, TestClient, pid},
    harness::Compositor,
};

/// A head as the client saw it.
#[derive(Debug, Clone, Default)]
pub struct Head {
    object: Option<ZwlrOutputHeadV1>,
    name: String,
    enabled: bool,
    position: (i32, i32),
    scale: f64,
    transform: u32,
    modes: Vec<(ZwlrOutputModeV1, (i32, i32))>,
    current: Option<(i32, i32)>,
    finished: bool,
}

/// The heads from the log, by head object.
fn heads(client: &TestClient) -> Vec<Head> {
    client.state.om_heads.clone()
}

fn serial(client: &TestClient) -> u32 {
    client.state.om_serial
}

fn wait_done(c: &mut Compositor, client: &mut TestClient, after: u32) {
    client.pump_until(c, "the output manager's done", |s, _| s.om_serial > after);
}

fn head<'a>(heads: &'a [Head], name: &str) -> &'a Head {
    heads
        .iter()
        .find(|h| h.name == name && !h.finished)
        .unwrap_or_else(|| panic!("no head {name}: {heads:?}"))
}

fn apply(
    c: &mut Compositor,
    client: &mut TestClient,
    manager: &ZwlrOutputManagerV1,
    serial: u32,
    test: bool,
    configure: impl Fn(&ZwlrOutputConfigurationV1, &QueueHandle<ClientState>),
) -> String {
    let config = manager.create_configuration(serial, &client.qh, ());
    configure(&config, &client.qh);
    if test {
        config.test();
    } else {
        config.apply();
    }
    let id = pid(&config);
    client.pump_until(c, "the configuration's answer", |s, _| {
        s.with_prefix(&format!("om-config {id} ")).len() == 1
    });
    config.destroy();
    // Object ids are reused: the line goes once read.
    let prefix = format!("om-config {id} ");
    let line = client.state.with_prefix(&prefix).remove(0);
    client.state.log.retain(|l| !l.starts_with(&prefix));
    line.rsplit(' ').next().unwrap().to_string()
}

#[test]
fn tools_read_and_change_the_layout() {
    let mut c = Compositor::start_with("output-management", |o| {
        o.outputs =
            limen::output::spec::parse_list("1280x720,1920x1080@1.5:make=Acme:model=Wide:serial=7")
                .unwrap();
    });
    let mut client = TestClient::connect(&mut c);
    assert!(client.has_global("zwlr_output_manager_v1"));
    let manager: ZwlrOutputManagerV1 = client.bind(4);
    wait_done(&mut c, &mut client, 0);
    let h = heads(&client);
    let one = head(&h, "HEADLESS-1").clone();
    let two = head(&h, "HEADLESS-2").clone();
    assert!(one.enabled && two.enabled);
    assert_eq!(two.position, (1280, 0));
    assert_eq!(two.scale, 1.5);
    assert_eq!(two.current, Some((1920, 1080)));
    assert!(client.state.has(&format!(
        "om-head {} make Acme",
        pid(two.object.as_ref().unwrap())
    )));

    // HEADLESS-2 above HEADLESS-1 (upright 540x800), at scale 2, turned by
    // 90, in a custom mode.
    let s = serial(&client);
    let (o1, o2) = (one.object.clone().unwrap(), two.object.clone().unwrap());
    let answer = apply(&mut c, &mut client, &manager, s, false, |config, qh| {
        let h1 = config.enable_head(&o1, qh, ());
        h1.set_position(0, 800);
        let h2 = config.enable_head(&o2, qh, ());
        h2.set_position(0, 0);
        h2.set_scale(2.0);
        h2.set_transform(wayland_client::protocol::wl_output::Transform::_90);
        h2.set_custom_mode(1600, 1080, 0);
    });
    assert_eq!(answer, "succeeded");
    let area = |c: &Compositor, name: &str| {
        limen::output::logical_area(c.state.scene.output_named(name).unwrap())
    };
    assert_eq!(
        area(&c, "HEADLESS-2"),
        smithay::utils::Rectangle::new((0, 0).into(), (540, 800).into())
    );
    assert_eq!(area(&c, "HEADLESS-1").loc, (0, 800).into());
    wait_done(&mut c, &mut client, s);
    let h = heads(&client);
    let two = head(&h, "HEADLESS-2");
    assert_eq!((two.position, two.scale, two.transform), ((0, 0), 2.0, 1));
    assert_eq!(two.current, Some((1600, 1080)));

    // A test changes nothing.
    let s = serial(&client);
    let answer = apply(&mut c, &mut client, &manager, s, true, |config, qh| {
        config.enable_head(&o1, qh, ()).set_scale(3.0);
        config.enable_head(&o2, qh, ());
    });
    assert_eq!(answer, "succeeded");
    assert_eq!(
        c.state
            .scene
            .output_named("HEADLESS-1")
            .unwrap()
            .current_scale()
            .fractional_scale(),
        1.0
    );

    // An outdated serial is cancelled; a mode of the other head fails; so
    // does turning everything off.
    let answer = apply(
        &mut c,
        &mut client,
        &manager,
        s.wrapping_sub(1),
        false,
        |config, qh| {
            config.enable_head(&o1, qh, ());
            config.enable_head(&o2, qh, ());
        },
    );
    assert_eq!(answer, "cancelled");
    let other_mode = head(&heads(&client), "HEADLESS-2").modes[0].0.clone();
    let answer = apply(&mut c, &mut client, &manager, s, false, |config, qh| {
        config.enable_head(&o1, qh, ()).set_mode(&other_mode);
        config.enable_head(&o2, qh, ());
    });
    assert_eq!(answer, "failed");
    let answer = apply(&mut c, &mut client, &manager, s, false, |config, _| {
        config.disable_head(&o1);
        config.disable_head(&o2);
    });
    assert_eq!(answer, "failed");

    // HEADLESS-1 off: out of the layout, still a head; then on again.
    let answer = apply(&mut c, &mut client, &manager, s, false, |config, qh| {
        config.disable_head(&o1);
        config.enable_head(&o2, qh, ());
    });
    assert_eq!(answer, "succeeded");
    assert_eq!(c.state.scene.outputs().len(), 1);
    wait_done(&mut c, &mut client, s);
    assert!(!head(&heads(&client), "HEADLESS-1").enabled);
    let s = serial(&client);
    let answer = apply(&mut c, &mut client, &manager, s, false, |config, qh| {
        config.enable_head(&o1, qh, ());
        config.enable_head(&o2, qh, ());
    });
    assert_eq!(answer, "succeeded");
    assert_eq!(c.state.scene.outputs().len(), 2);

    // A scale given as wl_fixed (1.1 is 282/256 on the wire) is kept a
    // multiple of 1/120: 1.1 exactly, the scale clients and the window
    // manager are told (132/120).
    wait_done(&mut c, &mut client, s);
    let s = serial(&client);
    let answer = apply(&mut c, &mut client, &manager, s, false, |config, qh| {
        config.enable_head(&o1, qh, ()).set_scale(1.1);
        config.enable_head(&o2, qh, ());
    });
    assert_eq!(answer, "succeeded");
    let one = c.state.scene.output_named("HEADLESS-1").unwrap();
    assert_eq!(one.current_scale().fractional_scale(), 1.1);
    assert_eq!(
        limen::output::scale_120(one.current_scale().fractional_scale()),
        132
    );
    wait_done(&mut c, &mut client, s);
    assert!((head(&heads(&client), "HEADLESS-1").scale - 1.1).abs() < 1.0 / 256.0);

    // A head plugged in is announced; one unplugged is finished.
    let s = serial(&client);
    c.state
        .headless_add_output("800x600".parse().unwrap())
        .unwrap();
    wait_done(&mut c, &mut client, s);
    let three = head(&heads(&client), "HEADLESS-3").object.clone().unwrap();
    let s = serial(&client);
    c.state.headless_remove_output("HEADLESS-3").unwrap();
    wait_done(&mut c, &mut client, s);
    let gone = heads(&client)
        .into_iter()
        .find(|h| h.object.as_ref() == Some(&three))
        .unwrap();
    assert!(gone.finished);
}

/// `wlr-randr` lists the outputs and moves one.
#[test]
fn wlr_randr_lists_and_changes_outputs() {
    let program = std::env::var("LIMEN_WLR_RANDR").unwrap_or_else(|_| "wlr-randr".into());
    if Command::new(&program).arg("--help").output().is_err() {
        crate::support::skip::program(
            "wlr_randr_lists_and_changes_outputs",
            &format!("no wlr-randr ({program})"),
        );
        return;
    }
    let mut c = Compositor::start_with("wlr-randr", |o| {
        o.outputs = limen::output::spec::parse_list("1280x720,800x600@2").unwrap();
    });
    let run = |c: &mut Compositor, args: &[&str]| -> String {
        let mut child = Command::new(&program)
            .args(args)
            .env("XDG_RUNTIME_DIR", c.runtime_dir())
            .env("WAYLAND_DISPLAY", &c.state.socket_name)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + crate::harness::TIMEOUT;
        loop {
            c.dispatch(std::time::Duration::from_millis(5));
            if let Some(status) = child.try_wait().unwrap() {
                let out = child.wait_with_output().unwrap();
                let text = String::from_utf8_lossy(&out.stdout).to_string();
                assert!(
                    status.success(),
                    "wlr-randr {args:?}: {}",
                    String::from_utf8_lossy(&out.stderr)
                );
                return text;
            }
            assert!(std::time::Instant::now() < deadline, "wlr-randr hangs");
        }
    };
    let listing = run(&mut c, &[]);
    eprintln!("{listing}");
    assert!(listing.contains("HEADLESS-1"), "{listing}");
    assert!(listing.contains("HEADLESS-2"));
    assert!(listing.contains("1280x720"));
    assert!(listing.contains("Position: 1280,0"));
    assert!(listing.contains("Scale: 2.0"));
    run(
        &mut c,
        &[
            "--output",
            "HEADLESS-2",
            "--pos",
            "-400,0",
            "--transform",
            "180",
        ],
    );
    let two = c.state.scene.output_named("HEADLESS-2").unwrap();
    assert_eq!(two.current_location(), (-400, 0).into());
    assert_eq!(two.current_transform(), smithay::utils::Transform::_180);
    run(&mut c, &["--output", "HEADLESS-1", "--off"]);
    assert_eq!(c.state.scene.outputs().len(), 1);
    let listing = run(&mut c, &[]);
    assert!(listing.contains("Enabled: no"), "{listing}");
}

impl Dispatch<ZwlrOutputManagerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputManagerV1,
        event: zwlr_output_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_manager_v1::Event::Head { head } => state.om_heads.push(Head {
                object: Some(head),
                ..Head::default()
            }),
            zwlr_output_manager_v1::Event::Done { serial } => state.om_serial = serial,
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClientState, ZwlrOutputManagerV1, [
        zwlr_output_manager_v1::EVT_HEAD_OPCODE => (ZwlrOutputHeadV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputHeadV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        object: &ZwlrOutputHeadV1,
        event: zwlr_output_head_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_output_head_v1::Event;
        let id = pid(object);
        let modes = state.om_modes.clone();
        let Some(head) = state
            .om_heads
            .iter_mut()
            .find(|h| h.object.as_ref() == Some(object))
        else {
            return;
        };
        match event {
            Event::Name { name } => head.name = name,
            Event::Enabled { enabled } => head.enabled = enabled != 0,
            Event::Position { x, y } => head.position = (x, y),
            Event::Scale { scale } => head.scale = scale,
            Event::Transform { transform } => {
                head.transform = transform.into_result().map(u32::from).unwrap_or(0)
            }
            Event::Mode { mode } => head.modes.push((mode, (0, 0))),
            Event::CurrentMode { mode } => {
                head.current = modes.iter().find(|(m, _)| *m == mode).map(|(_, s)| *s)
            }
            Event::Finished => head.finished = true,
            Event::Make { make } => state.log.push(format!("om-head {id} make {make}")),
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClientState, ZwlrOutputHeadV1, [
        zwlr_output_head_v1::EVT_MODE_OPCODE => (ZwlrOutputModeV1, ()),
    ]);
}

impl Dispatch<ZwlrOutputModeV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        object: &ZwlrOutputModeV1,
        event: zwlr_output_mode_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_output_mode_v1::Event::Size { width, height } = event {
            state.om_modes.push((object.clone(), (width, height)));
            for head in &mut state.om_heads {
                for (m, size) in &mut head.modes {
                    if m == object {
                        *size = (width, height);
                    }
                }
            }
        }
    }
}

impl Dispatch<ZwlrOutputConfigurationV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        object: &ZwlrOutputConfigurationV1,
        event: zwlr_output_configuration_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let answer = match event {
            zwlr_output_configuration_v1::Event::Succeeded => "succeeded",
            zwlr_output_configuration_v1::Event::Failed => "failed",
            zwlr_output_configuration_v1::Event::Cancelled => "cancelled",
            _ => return,
        };
        state
            .log
            .push(format!("om-config {} {answer}", pid(object)));
    }
}

wayland_client::delegate_noop!(ClientState: ignore ZwlrOutputConfigurationHeadV1);
