//! `wlr-output-power-management-unstable-v1`, as the lock daemon and
//! `wlopm` use it: a control per output says its mode at once and whenever
//! it changes; `off` powers the output off until the next input, which the
//! control hears as `on`; a removed output fails its controls; sandboxed
//! clients do not see the global. (An unknown mode, the `invalid_mode`
//! error, is the fuzzer's: `tests/robust/protocols.txt`.)

use limen::backend::TestInput;
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum, protocol::wl_output::WlOutput};
use wayland_protocols_wlr::output_power_management::v1::client::{
    zwlr_output_power_manager_v1::ZwlrOutputPowerManagerV1,
    zwlr_output_power_v1::{self, ZwlrOutputPowerV1},
};

use crate::{
    client::{ClientState, TestClient},
    harness::Compositor,
    shell::sandboxed_client,
};

/// A control per output, named after the output.
pub(crate) fn power_controls(
    c: &mut Compositor,
    client: &mut TestClient,
) -> (ZwlrOutputPowerManagerV1, Vec<(String, ZwlrOutputPowerV1)>) {
    let manager: ZwlrOutputPowerManagerV1 = client.bind(1);
    let outputs: Vec<WlOutput> = client.bind_outputs().into_iter().map(|(_, o)| o).collect();
    client.roundtrip(c).unwrap();
    let controls = outputs
        .iter()
        .map(|o| {
            let name = client.output_name(o).expect("the output's name");
            let control = manager.get_output_power(o, &client.qh, name.clone());
            (name, control)
        })
        .collect();
    client.roundtrip(c).unwrap();
    (manager, controls)
}

fn modes(client: &TestClient, name: &str) -> Vec<String> {
    client.state.with_prefix(&format!("power {name} "))
}

#[test]
fn controls_follow_the_power_of_their_output() {
    let mut c = Compositor::start_with("output-power", |o| {
        o.outputs = limen::output::spec::parse_list("320x240,320x240").unwrap();
    });
    c.settle();
    let mut client = TestClient::connect(&mut c);
    assert!(client.has_global("zwlr_output_power_manager_v1"));
    let (manager, controls) = power_controls(&mut c, &mut client);
    assert_eq!(controls.len(), 2);
    for (name, _) in &controls {
        assert_eq!(modes(&client, name), [format!("power {name} on")]);
    }

    // Off: that output only.
    let (one, control_one) = controls.iter().find(|(n, _)| n == "HEADLESS-1").unwrap();
    control_one.set_mode(zwlr_output_power_v1::Mode::Off);
    client.roundtrip(&mut c).unwrap();
    let output = c.state.scene.output_named("HEADLESS-1").unwrap().clone();
    assert!(!c.state.backend.output_presents(&output));
    assert_eq!(
        modes(&client, one).last().unwrap(),
        &format!("power {one} off")
    );
    assert_eq!(modes(&client, "HEADLESS-2").len(), 1);
    assert_eq!(c.state.power_debug_state()["controls"], 2);

    // A second client sees it off and hears it come on with the input.
    let mut other = TestClient::connect(&mut c);
    let (_m, other_controls) = power_controls(&mut c, &mut other);
    assert_eq!(modes(&other, one), [format!("power {one} off")]);
    c.state.pointer_to(10.0, 10.0);
    client.roundtrip(&mut c).unwrap();
    other.roundtrip(&mut c).unwrap();
    assert!(c.state.backend.output_presents(&output));
    assert_eq!(
        modes(&client, one).last().unwrap(),
        &format!("power {one} on")
    );
    assert_eq!(
        modes(&other, one).last().unwrap(),
        &format!("power {one} on")
    );

    // Every output off from one client, on again from the other.
    for (_, control) in &controls {
        control.set_mode(zwlr_output_power_v1::Mode::Off);
    }
    client.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.power_debug_state()["asleep"], true);
    for (_, control) in &other_controls {
        control.set_mode(zwlr_output_power_v1::Mode::On);
    }
    other.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.power_debug_state()["asleep"], false);
    assert!(c.state.backend.output_presents(&output));

    // A removed output fails its controls; a control for an output not in
    // the layout fails at once.
    c.state.headless_remove_output("HEADLESS-2").unwrap();
    client.roundtrip(&mut c).unwrap();
    assert!(client.state.has("power HEADLESS-2 failed"));
    c.state.tap(30);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        c.state.power_debug_state()["controls"],
        2,
        "one per client left"
    );
    drop(manager);
}

#[test]
fn sandboxed_clients_cannot_power_monitors_off() {
    let mut c = Compositor::start_fallback("output-power-sandbox");
    let mut ordinary = TestClient::connect(&mut c);
    assert!(ordinary.has_global("zwlr_output_power_manager_v1"));
    let (app, _close) = sandboxed_client(&mut c, &mut ordinary);
    assert!(!app.has_global("zwlr_output_power_manager_v1"));
}

impl Dispatch<ZwlrOutputPowerV1, String> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwlrOutputPowerV1,
        event: zwlr_output_power_v1::Event,
        name: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_output_power_v1::Event::Mode { mode } => {
                let mode = match mode {
                    WEnum::Value(zwlr_output_power_v1::Mode::On) => "on",
                    WEnum::Value(zwlr_output_power_v1::Mode::Off) => "off",
                    _ => "unknown",
                };
                state.log.push(format!("power {name} {mode}"));
            }
            zwlr_output_power_v1::Event::Failed => state.log.push(format!("power {name} failed")),
            _ => {}
        }
    }
}

wayland_client::delegate_noop!(ClientState: ignore ZwlrOutputPowerManagerV1);
