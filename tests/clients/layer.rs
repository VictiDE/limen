//! Layer-shell arrangement: where layer surfaces go does not depend on the
//! order they were created in. Surfaces with an exclusive zone are arranged
//! first (overlay, top, bottom, background; within a layer in creation
//! order, the earlier nearer the edge), then the others in the area they
//! leave; an unmapped surface reserves nothing, and a zone of -1 ignores
//! every zone.

use smithay::utils::{Logical, Rectangle};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, ZwlrLayerSurfaceV1},
};

use crate::{
    client::{TestClient, pid},
    harness::Compositor,
};

/// A layer surface of the test client.
struct TestLayer {
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
}

/// What a layer surface asks for.
struct Spec {
    namespace: &'static str,
    layer: Layer,
    anchor: Anchor,
    size: (u32, u32),
    zone: i32,
    /// Top, right, bottom, left.
    margin: (i32, i32, i32, i32),
    /// The output asked for (none: the compositor chooses).
    output: Option<wayland_client::protocol::wl_output::WlOutput>,
}

impl Spec {
    fn new(namespace: &'static str, anchor: Anchor, size: (u32, u32), zone: i32) -> Self {
        Self {
            namespace,
            layer: Layer::Top,
            anchor,
            size,
            zone,
            margin: (0, 0, 0, 0),
            output: None,
        }
    }
}

fn bar_edges() -> Anchor {
    Anchor::Top | Anchor::Left | Anchor::Right
}

/// Creates the layer surface and makes its initial commit; waits for the
/// configure. Not mapped yet.
fn create(client: &mut TestClient, c: &mut Compositor, spec: &Spec) -> TestLayer {
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let surface = client.surface();
    let layer = shell.get_layer_surface(
        &surface,
        spec.output.as_ref(),
        spec.layer,
        spec.namespace.into(),
        &client.qh,
        (),
    );
    layer.set_anchor(spec.anchor);
    layer.set_size(spec.size.0, spec.size.1);
    layer.set_exclusive_zone(spec.zone);
    let (top, right, bottom, left) = spec.margin;
    layer.set_margin(top, right, bottom, left);
    surface.commit();
    let key = format!("layer-configure {}", pid(&layer));
    client.pump_until(c, "the layer's first configure", |s, _| {
        s.values.contains_key(&key)
    });
    TestLayer { surface, layer }
}

/// The size of the layer surface's latest configure.
fn configured_size(client: &TestClient, layer: &TestLayer) -> (i32, i32) {
    let prefix = format!("layer-configure {} ", pid(&layer.layer));
    let line = client
        .state
        .with_prefix(&prefix)
        .pop()
        .expect("never configured");
    let mut numbers = line[prefix.len()..]
        .split(' ')
        .map(|n| n.parse::<i32>().unwrap());
    (numbers.next().unwrap(), numbers.next().unwrap())
}

/// Acks the latest configure and attaches a buffer of the configured size.
fn draw(client: &mut TestClient, c: &mut Compositor, layer: &TestLayer, rgb: u32) {
    let serial: u32 = client.state.values[&format!("layer-configure {}", pid(&layer.layer))]
        .parse()
        .unwrap();
    layer.layer.ack_configure(serial);
    let (w, h) = configured_size(client, layer);
    let buffer = client.solid(w, h, rgb);
    layer.surface.attach(Some(&buffer), 0, 0);
    layer.surface.commit();
    client.roundtrip(c).unwrap();
}

/// Creates the layer surface and maps it at the size it is configured to.
fn open(client: &mut TestClient, c: &mut Compositor, spec: &Spec, rgb: u32) -> TestLayer {
    let layer = create(client, c, spec);
    draw(client, c, &layer, rgb);
    layer
}

/// Where the compositor puts the layer surface of `namespace` (global
/// coordinates), with the size it was given or drew.
fn geometry(c: &Compositor, namespace: &str) -> Rectangle<i32, Logical> {
    let scene = &c.state.scene;
    let layer = scene
        .layers()
        .find(|l| l.surface.namespace() == namespace)
        .unwrap_or_else(|| panic!("no layer surface {namespace}"));
    scene.layer_geometry(layer)
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

/// The bar comes after a notification popup (top-right, zone 0) and an
/// unmapped launcher (centered, zone 0) in creation order, as when the bar
/// is restarted; both are still placed below it.
#[test]
fn a_bar_created_last_still_pushes_the_others_down() {
    let mut c = Compositor::start_fallback("layer-bar-last");
    let mut client = TestClient::connect(&mut c);
    let mut popup = Spec::new("notification", Anchor::Top | Anchor::Right, (300, 80), 0);
    popup.margin = (4, 4, 0, 0);
    let popup = open(&mut client, &mut c, &popup, 0x2040ff);
    let launcher = Spec::new("launcher", Anchor::empty(), (600, 400), 0);
    let _launcher = create(&mut client, &mut c, &launcher);
    assert_eq!(geometry(&c, "notification"), rect(976, 4, 300, 80));
    assert_eq!(geometry(&c, "launcher"), rect(340, 160, 600, 400));

    let _bar = open(
        &mut client,
        &mut c,
        &Spec::new("bar", bar_edges(), (0, 40), 40),
        0x00ff00,
    );
    client.roundtrip(&mut c).unwrap();
    assert_eq!(geometry(&c, "bar"), rect(0, 0, 1280, 40));
    assert_eq!(c.state.scene.usable_area(), rect(0, 40, 1280, 680));
    assert_eq!(geometry(&c, "notification"), rect(976, 44, 300, 80));
    assert_eq!(geometry(&c, "launcher"), rect(340, 180, 600, 400));
    assert_eq!(configured_size(&client, &popup), (300, 80));
}

/// A frame round the screen made of thin surfaces, one per edge (left, top
/// and bottom, each anchored along its whole edge with an exclusive zone):
/// their zones add up in the usable area, each edge on its own, whatever
/// order they come in; the ones of later edges are laid out inside what
/// the earlier ones left (a left strip pushes the bottom strip right).
/// What metator's `[layout.struts]` and `set-struts` do from one surface.
#[test]
fn thin_surfaces_on_several_edges_reserve_each_its_own() {
    let mut c = Compositor::start_fallback("layer-frame-edges");
    let mut client = TestClient::connect(&mut c);
    let _left = open(
        &mut client,
        &mut c,
        &Spec::new(
            "frame-left",
            Anchor::Top | Anchor::Bottom | Anchor::Left,
            (12, 0),
            12,
        ),
        0x202020,
    );
    let _bottom = open(
        &mut client,
        &mut c,
        &Spec::new(
            "frame-bottom",
            Anchor::Left | Anchor::Right | Anchor::Bottom,
            (0, 16),
            16,
        ),
        0x202020,
    );
    let _top = open(
        &mut client,
        &mut c,
        &Spec::new("frame-top", bar_edges(), (0, 30), 30),
        0x202020,
    );
    client.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.scene.usable_area(), rect(12, 30, 1268, 674));
    assert_eq!(geometry(&c, "frame-left"), rect(0, 0, 12, 720));
    assert_eq!(geometry(&c, "frame-bottom").size.h, 16);
    assert_eq!(geometry(&c, "frame-top").size.h, 30);
}

/// The bar goes away and comes back with another height (a crash, a new
/// setting): the dock beside it, the notification under it and the usable
/// area the window manager is told follow each time, and the dock, whose
/// height depends on the bar, is configured again.
#[test]
fn a_recreated_bar_moves_and_reconfigures_the_others() {
    let mut c = Compositor::start("layer-bar-recreated");
    let wm = c.connect_wm();
    let mut client = TestClient::connect(&mut c);
    let mut bar_client = TestClient::connect(&mut c);
    let bar = open(
        &mut bar_client,
        &mut c,
        &Spec::new("bar", bar_edges(), (0, 40), 40),
        0x00ff00,
    );
    let dock = Spec::new(
        "dock",
        Anchor::Top | Anchor::Bottom | Anchor::Left,
        (60, 0),
        0,
    );
    let dock = open(&mut client, &mut c, &dock, 0x808080);
    let mut popup = Spec::new("notification", Anchor::Top | Anchor::Right, (300, 80), 0);
    popup.margin = (4, 4, 0, 0);
    let _popup = open(&mut client, &mut c, &popup, 0x2040ff);
    assert_eq!(configured_size(&client, &dock), (60, 680));
    assert_eq!(geometry(&c, "dock").loc, (0, 40).into());
    assert_eq!(geometry(&c, "notification").loc, (976, 44).into());
    c.run_until("the usable area with the bar", |c| {
        c.wm(wm).state.outputs[0].usable_area == Some((0, 40, 1280, 680))
    });

    // The bar goes away.
    bar.layer.destroy();
    bar.surface.destroy();
    bar_client.roundtrip(&mut c).unwrap();
    client.pump_until(&mut c, "the dock's configure without the bar", |s, _| {
        s.has(&format!("layer-configure {} 60 720", pid(&dock.layer)))
    });
    draw(&mut client, &mut c, &dock, 0x808080);
    assert_eq!(geometry(&c, "dock"), rect(0, 0, 60, 720));
    assert_eq!(geometry(&c, "notification").loc, (976, 4).into());
    c.run_until("the usable area without the bar", |c| {
        c.wm(wm).state.outputs[0].usable_area == Some((0, 0, 1280, 720))
    });

    // It comes back, 30 tall, after the others in creation order.
    let _bar = open(
        &mut bar_client,
        &mut c,
        &Spec::new("bar", bar_edges(), (0, 30), 30),
        0x00ff00,
    );
    assert_eq!(geometry(&c, "bar"), rect(0, 0, 1280, 30));
    client.pump_until(&mut c, "the dock's configure under the new bar", |s, _| {
        s.has(&format!("layer-configure {} 60 690", pid(&dock.layer)))
    });
    draw(&mut client, &mut c, &dock, 0x808080);
    assert_eq!(geometry(&c, "dock"), rect(0, 30, 60, 690));
    assert_eq!(geometry(&c, "notification").loc, (976, 34).into());
    assert_eq!(c.state.scene.usable_area(), rect(0, 30, 1280, 690));
    c.run_until("the usable area with the new bar", |c| {
        c.wm(wm).state.outputs[0].usable_area == Some((0, 30, 1280, 690))
    });
}

/// A layer surface that asks for an exclusive zone but has no buffer (a
/// closed launcher the shell keeps) reserves nothing until it maps, and
/// nothing again once it unmaps.
#[test]
fn an_unmapped_layer_surface_reserves_nothing() {
    let mut c = Compositor::start_fallback("layer-unmapped-zone");
    let mut client = TestClient::connect(&mut c);
    let hidden = create(
        &mut client,
        &mut c,
        &Spec::new("panel", bar_edges(), (0, 40), 40),
    );
    let mut popup = Spec::new("notification", Anchor::Top | Anchor::Right, (300, 80), 0);
    popup.margin = (4, 4, 0, 0);
    open(&mut client, &mut c, &popup, 0x2040ff);
    assert_eq!(configured_size(&client, &hidden), (1280, 40));
    assert_eq!(c.state.scene.usable_area(), rect(0, 0, 1280, 720));
    assert_eq!(geometry(&c, "notification").loc, (976, 4).into());

    // Mapped: it reserves its zone.
    draw(&mut client, &mut c, &hidden, 0x00ff00);
    assert_eq!(c.state.scene.usable_area(), rect(0, 40, 1280, 680));
    assert_eq!(geometry(&c, "notification").loc, (976, 44).into());

    // Unmapped again (a null buffer): the zone is free again.
    hidden.surface.attach(None, 0, 0);
    hidden.surface.commit();
    client.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.scene.usable_area(), rect(0, 0, 1280, 720));
    assert_eq!(geometry(&c, "notification").loc, (976, 4).into());
}

/// A zone of -1 (a wallpaper, a full-screen overlay) covers the whole
/// output whatever reserves space and whenever it was created.
#[test]
fn a_zone_of_minus_one_covers_the_whole_output() {
    let mut c = Compositor::start_fallback("layer-dont-care");
    let mut client = TestClient::connect(&mut c);
    let all = Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right;
    let mut wallpaper = Spec::new("wallpaper", all, (0, 0), -1);
    wallpaper.layer = Layer::Background;
    let wallpaper = open(&mut client, &mut c, &wallpaper, 0x103050);
    open(
        &mut client,
        &mut c,
        &Spec::new("bar", bar_edges(), (0, 40), 40),
        0x00ff00,
    );
    let mut overlay = Spec::new("overlay", all, (0, 0), -1);
    overlay.layer = Layer::Overlay;
    let overlay = open(&mut client, &mut c, &overlay, 0x000000);
    assert_eq!(c.state.scene.usable_area(), rect(0, 40, 1280, 680));
    assert_eq!(geometry(&c, "wallpaper"), rect(0, 0, 1280, 720));
    assert_eq!(geometry(&c, "overlay"), rect(0, 0, 1280, 720));
    assert_eq!(configured_size(&client, &wallpaper), (1280, 720));
    assert_eq!(configured_size(&client, &overlay), (1280, 720));
}

/// Exclusive surfaces on one edge stack by layer (overlay nearest the
/// edge, then top, bottom, background), and within a layer in creation
/// order; a surface that changes its zone keeps its place.
#[test]
fn exclusive_surfaces_on_one_edge_stack_in_a_stable_order() {
    let mut c = Compositor::start_fallback("layer-stacked-zones");
    let mut client = TestClient::connect(&mut c);
    let first = open(
        &mut client,
        &mut c,
        &Spec::new("first", bar_edges(), (0, 30), 30),
        0xff0000,
    );
    let mut overlay = Spec::new("overlay-bar", bar_edges(), (0, 20), 20);
    overlay.layer = Layer::Overlay;
    open(&mut client, &mut c, &overlay, 0x0000ff);
    open(
        &mut client,
        &mut c,
        &Spec::new("second", bar_edges(), (0, 10), 10),
        0x00ff00,
    );
    assert_eq!(geometry(&c, "overlay-bar"), rect(0, 0, 1280, 20));
    assert_eq!(geometry(&c, "first"), rect(0, 20, 1280, 30));
    assert_eq!(geometry(&c, "second"), rect(0, 50, 1280, 10));
    assert_eq!(c.state.scene.usable_area(), rect(0, 60, 1280, 660));

    // The first grows: it stays where it is, the second moves down.
    first.layer.set_size(0, 45);
    first.layer.set_exclusive_zone(45);
    first.surface.commit();
    client.pump_until(&mut c, "the first's new configure", |s, _| {
        s.has(&format!("layer-configure {} 1280 45", pid(&first.layer)))
    });
    draw(&mut client, &mut c, &first, 0xff0000);
    assert_eq!(geometry(&c, "overlay-bar"), rect(0, 0, 1280, 20));
    assert_eq!(geometry(&c, "first"), rect(0, 20, 1280, 45));
    assert_eq!(geometry(&c, "second"), rect(0, 65, 1280, 10));
    assert_eq!(c.state.scene.usable_area(), rect(0, 75, 1280, 645));
}

/// Two outputs arrange their layer surfaces each on its own: a bar on
/// each reserves its own output's top, a notification made before the bar
/// of its output is still placed below it, and a bar going away or an
/// output changing scale arranges only that output again.
#[test]
fn each_output_arranges_its_own_layer_surfaces() {
    let mut c = Compositor::start_with("layer-two-outputs", |o| {
        o.fallback_placement = true;
        o.outputs = limen::output::spec::parse_list("1280x720,1920x1080@1.5").unwrap();
    });
    let mut client = TestClient::connect(&mut c);
    let outputs = client.bind_outputs();
    client.roundtrip(&mut c).unwrap();
    let on = |client: &TestClient, name: &str| {
        outputs
            .iter()
            .find(|(_, o)| client.output_name(o).as_deref() == Some(name))
            .map(|(_, o)| o.clone())
    };
    let (one, two) = (on(&client, "HEADLESS-1"), on(&client, "HEADLESS-2"));
    let mut popup = Spec::new("notification", Anchor::Top | Anchor::Right, (300, 80), 0);
    popup.margin = (4, 4, 0, 0);
    popup.output = two.clone();
    let _popup = open(&mut client, &mut c, &popup, 0x2040ff);
    let mut left_bar = Spec::new("left-bar", bar_edges(), (0, 30), 30);
    left_bar.output = one;
    let _left_bar = open(&mut client, &mut c, &left_bar, 0x00ff00);
    let mut right_bar = Spec::new("right-bar", bar_edges(), (0, 40), 40);
    right_bar.output = two;
    let right_bar = open(&mut client, &mut c, &right_bar, 0x00ff00);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(geometry(&c, "left-bar"), rect(0, 0, 1280, 30));
    assert_eq!(geometry(&c, "right-bar"), rect(1280, 0, 1280, 40));
    assert_eq!(geometry(&c, "notification"), rect(1280 + 976, 44, 300, 80));
    let usable = |c: &Compositor, name: &str| {
        let output = c.state.scene.output_named(name).unwrap().clone();
        c.state.scene.usable_area_of(&output)
    };
    assert_eq!(usable(&c, "HEADLESS-1"), rect(0, 30, 1280, 690));
    assert_eq!(usable(&c, "HEADLESS-2"), rect(1280, 40, 1280, 680));

    // HEADLESS-2's bar goes: only HEADLESS-2 is arranged again.
    right_bar.layer.destroy();
    right_bar.surface.destroy();
    client.roundtrip(&mut c).unwrap();
    assert_eq!(geometry(&c, "notification"), rect(1280 + 976, 4, 300, 80));
    assert_eq!(usable(&c, "HEADLESS-2"), rect(1280, 0, 1280, 720));
    assert_eq!(usable(&c, "HEADLESS-1"), rect(0, 30, 1280, 690));

    // HEADLESS-1 at scale 2: its bar is configured to the new width.
    c.state
        .headless_reconfigure("HEADLESS-1", "1280x720@2".parse().unwrap())
        .unwrap();
    client.roundtrip(&mut c).unwrap();
    assert_eq!(geometry(&c, "left-bar").loc, (0, 0).into());
    assert_eq!(usable(&c, "HEADLESS-1"), rect(0, 30, 640, 330));
    assert_eq!(
        client
            .state
            .with_prefix("layer-configure ")
            .last()
            .map(|l| l.ends_with(" 640 30")),
        Some(true),
        "{:?}",
        client.state.with_prefix("layer-configure ")
    );
}

/// A sandboxed client cannot make layer surfaces, and
/// nothing it can make, a window (asking for full screen) or a popup with
/// a grab, is drawn or hit above an unsandboxed client's overlay layer
/// surface (as the portal's consent dialog is). Layer order decides it:
/// top and overlay layers come after every window and its popups.
#[test]
fn nothing_of_a_sandboxed_client_goes_above_an_overlay_layer() {
    use limen::backend::TestInput;
    let mut c = Compositor::start_fallback("layer-sandbox");
    let mut shell = TestClient::connect(&mut c);
    let mut spec = Spec::new("consent", Anchor::Top | Anchor::Left, (200, 100), 0);
    spec.layer = Layer::Overlay;
    let _dialog = open(&mut shell, &mut c, &spec, 0xff0000);
    let (mut app, _context) = crate::shell::sandboxed_client(&mut c, &mut shell);
    assert!(!app.has_global("zwlr_layer_shell_v1"));
    let (seat, _pointer, _keyboard) = app.seat();
    let window = app.window(&mut c, "sandboxed", 0x00ff00);
    window.toplevel.set_fullscreen(None);
    window.surface.commit();
    app.roundtrip(&mut c).unwrap();
    // A popup over the dialog's corner, grabbed with the app's own click.
    let g = c.window_geometry("sandboxed");
    c.state
        .pointer_to(f64::from(g.loc.x + 400), f64::from(g.loc.y + 300));
    c.state.button(0x110, true);
    app.pump_until(&mut c, "the press", |s, _| s.has("button 272 pressed"));
    let serial = app.state.input_serial;
    c.state.button(0x110, false);
    let positioner = app.positioner((150, 150), (0, 0, 1, 1));
    let popup = app.popup(&mut c, Some(&window.xdg), &positioner, 0x0000ff, |p| {
        p.grab(&seat, serial)
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "sandbox-under-overlay");
    // The dialog's pixels are its own, everywhere.
    for (x, y) in [(5, 5), (100, 50), (195, 95)] {
        crate::harness::assert_pixel(&frame, x, y, [255, 0, 0], 1);
        let owner = c
            .state
            .scene
            .surface_under((f64::from(x), f64::from(y)).into())
            .map(|(s, _)| s.owner);
        assert!(
            matches!(owner, Some(limen::scene::Owner::Layer(_))),
            "{owner:?} is above the overlay at {x},{y}"
        );
    }
    drop(popup);
}
