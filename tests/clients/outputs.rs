//! What clients see of several outputs: `wl_surface.enter`/`leave` and
//! the preferred scale as a window moves across outputs, `xdg-output`,
//! `wl_output` globals coming and going, fullscreen on a chosen output,
//! popups kept on their output.

use std::{cell::Cell, rc::Rc};

use wayland_client::Proxy;
use wayland_protocols::{
    wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
    xdg::{
        shell::client::xdg_positioner::{Anchor, ConstraintAdjustment, Gravity},
        xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1,
    },
};

use crate::{
    client::{TestClient, pid},
    harness::Compositor,
};

fn two_outputs(name: &str) -> Compositor {
    Compositor::start_with(name, |o| {
        o.outputs = limen::output::spec::parse_list("1280x720,1920x1080@1.5").unwrap();
    })
}

/// A window moved by the window manager enters the outputs it is drawn on
/// and leaves the others; its preferred scale is the highest of theirs.
#[test]
fn surfaces_enter_and_leave_outputs_as_they_move() {
    let mut c = two_outputs("outputs-enter");
    let wm = c.connect_wm();
    let x = Rc::new(Cell::new(100));
    let target = Rc::clone(&x);
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("mover", qh, (target.get(), 100, 400, 300));
    }));
    let mut client = TestClient::connect(&mut c);
    let outputs = client.bind_outputs();
    client.roundtrip(&mut c).unwrap();
    let id_of = |client: &TestClient, name: &str| {
        outputs
            .iter()
            .find(|(_, o)| client.output_name(o).as_deref() == Some(name))
            .map(|(_, o)| pid(o))
            .unwrap()
    };
    let (one, two) = (id_of(&client, "HEADLESS-1"), id_of(&client, "HEADLESS-2"));
    let manager: WpFractionalScaleManagerV1 = client.bind(1);
    let window = client.toplevel(&mut c, "mover");
    let fractional = manager.get_fractional_scale(&window.surface, &client.qh, ());
    let buffer = client.solid(400, 300, 0x808080);
    window.surface.attach(Some(&buffer), 0, 0);
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    c.wait_for_windows_shown(&["mover"]);
    let s = pid(&window.surface);
    let scale = |client: &TestClient| client.state.preferred_scale.get(&fractional.id()).copied();
    client.pump_until(&mut c, "enter HEADLESS-1", |st, _| {
        st.has(&format!("surface-enter {s} output {one}"))
    });
    assert_eq!(scale(&client), Some(120));
    assert!(!client.state.has(&format!("surface-enter {s} output {two}")));

    let move_to = |c: &mut Compositor, client: &mut TestClient, to: i32| {
        x.set(to);
        let updates = c.wm(wm).state.updates;
        c.wm(wm).request_update();
        c.run_until("the update", |c| {
            c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update
        });
        c.run_until("the move", |c| c.window_geometry("mover").loc.x == to);
        c.settle();
        client.roundtrip(c).unwrap();
    };
    // Across the seam: on both, at 1.5 (180/120), buffer scale 2.
    move_to(&mut c, &mut client, 1080);
    assert!(client.state.has(&format!("surface-enter {s} output {two}")));
    assert!(!client.state.has(&format!("surface-leave {s} output {one}")));
    assert_eq!(scale(&client), Some(180));
    assert!(client.state.has(&format!("buffer-scale {s} 2")));
    // Wholly on HEADLESS-2.
    move_to(&mut c, &mut client, 1500);
    assert!(client.state.has(&format!("surface-leave {s} output {one}")));
    assert_eq!(scale(&client), Some(180));
    // Back: leaves HEADLESS-2, scale 1 again.
    move_to(&mut c, &mut client, 100);
    assert!(client.state.has(&format!("surface-leave {s} output {two}")));
    assert_eq!(scale(&client), Some(120));
    assert_eq!(
        client
            .state
            .with_prefix(&format!("surface-enter {s} output"))
            .len(),
        3,
        "{:?}",
        client.state.log
    );
}

/// `xdg-output` gives each output's place and logical size, and follows a
/// change of either.
#[test]
fn xdg_output_reports_the_layout() {
    let mut c = two_outputs("outputs-xdg");
    let mut client = TestClient::connect(&mut c);
    let outputs = client.bind_outputs();
    let manager: ZxdgOutputManagerV1 = client.bind(3);
    let xdg: Vec<_> = outputs
        .iter()
        .map(|(_, o)| manager.get_xdg_output(o, &client.qh, ()))
        .collect();
    client.roundtrip(&mut c).unwrap();
    let second = pid(&xdg[1]);
    assert!(
        client
            .state
            .has(&format!("xdg-output {second} position 1280 0"))
    );
    assert!(
        client
            .state
            .has(&format!("xdg-output {second} size 1280 720"))
    );
    assert!(
        client
            .state
            .has(&format!("xdg-output {second} name HEADLESS-2"))
    );
    c.state
        .headless_reconfigure("HEADLESS-2", "1920x1080@2+0+720".parse().unwrap())
        .unwrap();
    client.pump_until(&mut c, "the new place", |s, _| {
        s.has(&format!("xdg-output {second} position 0 720"))
    });
    assert!(
        client
            .state
            .has(&format!("xdg-output {second} size 960 540"))
    );
}

/// `wl_output` globals go with their output and come with a new one; a
/// surface on an output that goes is told it left.
#[test]
fn output_globals_come_and_go() {
    let mut c = Compositor::start_with("outputs-globals", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("1280x720,1280x720").unwrap();
    });
    let mut client = TestClient::connect(&mut c);
    let outputs = client.bind_outputs();
    client.roundtrip(&mut c).unwrap();
    assert_eq!(outputs.len(), 2);
    let window = client.window(&mut c, "w", 0xff0000);
    let s = pid(&window.surface);
    let one = outputs
        .iter()
        .find(|(_, o)| client.output_name(o).as_deref() == Some("HEADLESS-1"))
        .unwrap();
    let (one_global, one_id) = (one.0, pid(&one.1));
    client.pump_until(&mut c, "the window on HEADLESS-1", |st, _| {
        st.has(&format!("surface-enter {s} output {one_id}"))
    });
    c.state.headless_remove_output("HEADLESS-1").unwrap();
    client.pump_until(&mut c, "HEADLESS-1's global removed", |st, _| {
        st.has(&format!("global-remove {one_global}"))
    });
    assert!(
        client
            .state
            .has(&format!("surface-leave {s} output {one_id}"))
    );
    c.state
        .headless_add_output("800x600:name=HEADLESS-7".parse().unwrap())
        .unwrap();
    client.pump_until(&mut c, "a new wl_output", |st, _| {
        st.globals.iter().filter(|g| g.1 == "wl_output").count() == 2
    });
}

/// Found in a soak run: an output plugged in right after another was unplugged
/// got the unplugged one's registry name (wayland-backend reuses the lowest
/// free name), and a client that matched outputs by name took the new one
/// for the gone one. Names are never given again now, also after the
/// removed global is finally dropped, and a bind that crosses the
/// `global_remove` on the wire still succeeds.
#[test]
fn a_new_output_never_gets_a_removed_outputs_name() {
    use wayland_client::protocol::{wl_output::WlOutput, wl_registry::WlRegistry};
    let mut c = Compositor::start_with("outputs-names", |o| {
        o.outputs = limen::output::spec::parse_list("1280x720,1280x720").unwrap();
    });
    let mut client = TestClient::connect(&mut c);
    let outputs = client.bind_outputs();
    client.roundtrip(&mut c).unwrap();
    let one = outputs
        .iter()
        .find(|(_, o)| client.output_name(o).as_deref() == Some("HEADLESS-1"))
        .unwrap()
        .0;
    let names = |client: &TestClient| -> Vec<u32> {
        client
            .state
            .globals
            .iter()
            .filter(|g| g.1 == "wl_output")
            .map(|g| g.0)
            .collect()
    };
    let mut seen: Vec<u32> = client.state.globals.iter().map(|g| g.0).collect();

    c.state.headless_remove_output("HEADLESS-1").unwrap();
    c.state
        .headless_add_output("800x600:name=HEADLESS-7".parse().unwrap())
        .unwrap();
    client.pump_until(&mut c, "the new output's global", |st, _| {
        st.has(&format!("global-remove {one}"))
            && st.globals.iter().filter(|g| g.1 == "wl_output").count() == 2
    });
    let fresh: Vec<u32> = names(&client)
        .into_iter()
        .filter(|n| !seen.contains(n))
        .collect();
    assert_eq!(fresh.len(), 1, "one new wl_output: {:?}", names(&client));
    assert_ne!(fresh[0], one, "the new output got the removed one's name");
    seen.extend(&fresh);

    // A client that had not read the removal yet binds the old name: it
    // gets an output object, not a protocol error.
    let registry: &WlRegistry = &client.registry;
    let late: WlOutput = registry.bind(one, 4, &client.qh, ());
    client
        .roundtrip(&mut c)
        .expect("binding a just-removed output is no error");
    late.release();

    // Once the removed global is gone for good, its name stays taken.
    c.run_for(limen::protocol::output::REMOVE_AFTER + std::time::Duration::from_millis(300));
    c.state.headless_remove_output("HEADLESS-7").unwrap();
    c.state
        .headless_add_output("800x600:name=HEADLESS-8".parse().unwrap())
        .unwrap();
    client.pump_until(&mut c, "the third output's global", |st, _| {
        st.globals
            .iter()
            .any(|g| g.1 == "wl_output" && !seen.contains(&g.0))
    });
    let newest: Vec<u32> = names(&client)
        .into_iter()
        .filter(|n| !seen.contains(n))
        .collect();
    assert_eq!(newest.len(), 1);
    assert!(
        newest[0] > *seen.iter().max().unwrap(),
        "a name was given again: {newest:?} after {seen:?}"
    );
}

/// `xdg_toplevel.set_fullscreen` with an output: the window manager hears
/// which.
#[test]
fn fullscreen_on_a_chosen_output() {
    let mut c = two_outputs("outputs-fullscreen");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("full", qh, (100, 100, 400, 300));
    }));
    let mut client = TestClient::connect(&mut c);
    let outputs = client.bind_outputs();
    client.roundtrip(&mut c).unwrap();
    let window = client.window(&mut c, "full", 0x00ff00);
    let second = outputs
        .iter()
        .find(|(_, o)| client.output_name(o).as_deref() == Some("HEADLESS-2"))
        .unwrap()
        .1
        .clone();
    window.toplevel.set_fullscreen(Some(&second));
    client.roundtrip(&mut c).unwrap();
    c.run_until("the request", |c| {
        !c.wm(wm).state.window("full").fullscreen_requests.is_empty()
    });
    let state = &c.wm(wm).state;
    let asked = state.window("full").fullscreen_requests[0].clone().unwrap();
    let named = state.outputs.iter().find(|o| o.object == asked).unwrap();
    assert_eq!(named.name.as_deref(), Some("HEADLESS-2"));
    // Without an output: none.
    window.toplevel.set_fullscreen(None);
    client.roundtrip(&mut c).unwrap();
    c.run_until("the second request", |c| {
        c.wm(wm).state.window("full").fullscreen_requests.len() == 2
    });
    assert!(c.wm(wm).state.window("full").fullscreen_requests[1].is_none());
}

/// A popup is kept on the output its window is on: one that may slide stops
/// at that output's edge instead of spilling onto the next.
#[test]
fn popups_stay_on_their_output() {
    let mut c = two_outputs("outputs-popup");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("left", qh, (880, 100, 380, 300));
        wm.place("right", qh, (2200, 100, 300, 300));
    }));
    let mut client = TestClient::connect(&mut c);
    let left = client.window(&mut c, "left", 0x303030);
    let right = client.window(&mut c, "right", 0x303030);
    c.wait_for_windows_shown(&["left", "right"]);
    for (window, app, edge) in [(&left, "left", 1280), (&right, "right", 2560)] {
        let g = c.window_geometry(app);
        let positioner = client.positioner((200, 100), (g.size.w - 10, 10, 1, 1));
        positioner.set_anchor(Anchor::TopRight);
        positioner.set_gravity(Gravity::BottomRight);
        positioner.set_constraint_adjustment(ConstraintAdjustment::SlideX);
        let popup = client.popup(&mut c, Some(&window.xdg), &positioner, 0x0000ff, |_| {});
        let [x, _, w, _] = client.popup_configure(&popup.popup);
        assert_eq!(g.loc.x + x + w, edge, "{app}: the popup left its output");
    }
}
