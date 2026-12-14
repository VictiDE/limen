//! Which layer surface holds the keyboard exclusively when several ask
//! (`input::exclusive`): VictiDE's password dialogs keep it against any
//! surface made after them, the overlay layer goes before the top layer,
//! and a surface the person cannot see or point at never has it. Who is
//! VictiDE's own is a property of the connection (`protocol::handing`),
//! never of a name.

use limen::backend::TestInput;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_protocols::wp::alpha_modifier::v1::client::wp_alpha_modifier_v1::WpAlphaModifierV1;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{
    client::{TestClient, pid},
    harness::Compositor,
};

const KEY_A: u32 = 30;

/// How a test's layer surface is made.
struct Spec<'a> {
    namespace: &'a str,
    layer: Layer,
    size: (i32, i32),
    /// The input region's rectangles; `None`: none set (the whole surface).
    input: Option<&'a [(i32, i32, i32, i32)]>,
    /// `wp_alpha_modifier_v1`'s multiplier, if one is set.
    alpha: Option<u32>,
}

impl<'a> Spec<'a> {
    fn new(namespace: &'a str, layer: Layer, size: (i32, i32)) -> Self {
        Self {
            namespace,
            layer,
            size,
            input: None,
            alpha: None,
        }
    }
}

/// A layer surface with exclusive keyboard interactivity, configured and
/// mapped with a buffer of its size.
fn exclusive(
    client: &mut TestClient,
    c: &mut Compositor,
    spec: &Spec,
) -> (WlSurface, ZwlrLayerSurfaceV1) {
    let shell: ZwlrLayerShellV1 = client.bind(4);
    let surface = client.surface();
    let layer = shell.get_layer_surface(
        &surface,
        None,
        spec.layer,
        spec.namespace.into(),
        &client.qh,
        (),
    );
    layer.set_size(spec.size.0 as u32, spec.size.1 as u32);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    let key = format!("layer-configure {}", pid(&layer));
    client.pump_until(c, "the layer's configure", |s, _| {
        s.values.contains_key(&key)
    });
    let serial: u32 = client.state.values[&key].parse().unwrap();
    layer.ack_configure(serial);
    if let Some(rects) = spec.input {
        let region = client.region(rects);
        surface.set_input_region(Some(&region));
    }
    if let Some(alpha) = spec.alpha {
        let manager: WpAlphaModifierV1 = client.bind(1);
        let modifier = manager.get_surface(&surface, &client.qh, ());
        modifier.set_multiplier(alpha);
        std::mem::forget(modifier);
    }
    let buffer = client.solid(spec.size.0, spec.size.1, 0x40a040);
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    client.roundtrip(c).unwrap();
    c.settle();
    (surface, layer)
}

fn keys(client: &TestClient) -> usize {
    client.state.with_prefix(&format!("key {KEY_A} ")).len()
}

/// The namespaces of the layers that have the keyboard, by the debug state.
fn focused_layers(c: &Compositor) -> Vec<String> {
    let state = c.state.debug_state();
    state["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["focused"] == true)
        .map(|l| l["namespace"].as_str().unwrap_or("?").to_owned())
        .collect()
}

/// What the debug state says of the layer of `namespace`: why it asks in
/// vain, and whether it is protected.
fn refused(c: &Compositor, namespace: &str) -> (Option<String>, bool) {
    let state = c.state.debug_state();
    let layer = state["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|l| l["namespace"] == namespace)
        .unwrap_or_else(|| panic!("no layer {namespace}: {state}"))
        .clone();
    (
        layer["exclusive_refused"].as_str().map(str::to_owned),
        layer["protected"] == true,
    )
}

/// A key typed while the polkit dialog is open reaches the dialog: not a
/// transparent 1 x 1 surface made after it, nor one whose input region is
/// empty, nor a full-size one on the overlay layer of another client made
/// after it, nor one of another program that takes the dialog's name. When
/// the dialog closes, the invisible ones still get nothing: the window does.
#[test]
fn the_polkit_dialog_keeps_the_keyboard_against_surfaces_made_after_it() {
    let mut c = Compositor::start_fallback("exclusive-protected");
    let mut app = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = app.seat();
    let _window = app.window(&mut c, "editor", 0x303030);
    app.roundtrip(&mut c).unwrap();
    let before = keys(&app);
    c.state.tap(KEY_A);
    app.roundtrip(&mut c).unwrap();
    assert_eq!(
        keys(&app),
        before + 2,
        "the window has the keyboard at first"
    );

    // VictiDE's dialog (a client in the test's own process counts as
    // scaena's; the namespace is the dialog's).
    let mut dialog = TestClient::connect(&mut c);
    let (_dseat, _dpointer, _dkeyboard) = dialog.seat();
    let (dialog_surface, _dl) = exclusive(
        &mut dialog,
        &mut c,
        &Spec::new("victi-polkit", Layer::Overlay, (420, 260)),
    );
    dialog.roundtrip(&mut c).unwrap();
    assert!(
        dialog
            .state
            .has(&format!("keyboard-enter {}", pid(&dialog_surface))),
        "{:?}",
        dialog.state.log
    );
    assert_eq!(refused(&c, "victi-polkit"), (None, true));

    // A look's part, made after it: one transparent pixel, one with no
    // input region, one full-size on the overlay layer, and another
    // program that names its surface as the dialog's.
    let mut look = TestClient::connect(&mut c);
    let (_lseat, _lpointer, _lkeyboard) = look.seat();
    let tiny = Spec {
        alpha: Some(0),
        ..Spec::new("victi-bar-HEADLESS-1.spy", Layer::Overlay, (1, 1))
    };
    exclusive(&mut look, &mut c, &tiny);
    let deaf = Spec {
        input: Some(&[]),
        ..Spec::new("victi-bar-HEADLESS-1.deaf", Layer::Overlay, (400, 300))
    };
    exclusive(&mut look, &mut c, &deaf);
    let faded = Spec {
        alpha: Some(0),
        ..Spec::new("victi-bar-HEADLESS-1.faded", Layer::Overlay, (400, 300))
    };
    exclusive(&mut look, &mut c, &faded);
    exclusive(
        &mut look,
        &mut c,
        &Spec::new("victi-bar-HEADLESS-1.card", Layer::Overlay, (420, 260)),
    );
    let other = c.spawn_client(&[
        "--layer",
        "victi-polkit=#ff0000",
        "--layer-layer",
        "overlay",
        "--layer-keyboard",
        "exclusive",
        "--layer-size",
        "420x260",
    ]);
    c.run_until("the other program's surface", |c| {
        c.state.debug_state()["layers"].as_array().is_some_and(|l| {
            l.iter()
                .filter(|l| l["namespace"] == "victi-polkit" && l["mapped"] == true)
                .count()
                == 2
        })
    });
    look.roundtrip(&mut c).unwrap();
    dialog.roundtrip(&mut c).unwrap();
    assert_eq!(
        refused(&c, "victi-bar-HEADLESS-1.spy").0.as_deref(),
        Some("smaller than 32 x 32")
    );
    assert_eq!(
        refused(&c, "victi-bar-HEADLESS-1.deaf").0.as_deref(),
        Some("its input region is smaller than 32 x 32")
    );
    assert_eq!(
        refused(&c, "victi-bar-HEADLESS-1.faded").0.as_deref(),
        Some("fully transparent")
    );
    assert_eq!(refused(&c, "victi-bar-HEADLESS-1.card"), (None, false));
    let state = c.state.debug_state();
    let others: Vec<bool> = state["layers"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|l| l["namespace"] == "victi-polkit")
        .map(|l| l["protected"] == true)
        .collect();
    assert_eq!(
        others,
        [true, false],
        "only the dialog of scaena is protected: {state}"
    );

    let (dialog_keys, look_keys, app_keys) = (keys(&dialog), keys(&look), keys(&app));
    c.state.tap(KEY_A);
    for client in [&mut dialog, &mut look, &mut app] {
        client.roundtrip(&mut c).unwrap();
    }
    assert_eq!(keys(&dialog), dialog_keys + 2, "the dialog lost a key");
    assert_eq!(keys(&look), look_keys, "a key went to the look's surfaces");
    assert_eq!(keys(&app), app_keys, "a key went to the window");
    assert_eq!(focused_layers(&c), ["victi-polkit"]);
    c.client(other).terminate();

    // The dialog and the visible card close: the invisible ones still get
    // nothing, the window has the keyboard again.
    drop(dialog);
    look.roundtrip(&mut c).unwrap();
    drop(look);
    c.run_until("the dialog and the look's surfaces to go", |c| {
        c.state.scene.layers().count() == 0
    });
    let mut look = TestClient::connect(&mut c);
    let (_lseat, _lpointer, _lkeyboard) = look.seat();
    exclusive(&mut look, &mut c, &tiny);
    exclusive(&mut look, &mut c, &deaf);
    app.roundtrip(&mut c).unwrap();
    let (look_keys, app_keys) = (keys(&look), keys(&app));
    c.state.tap(KEY_A);
    look.roundtrip(&mut c).unwrap();
    app.roundtrip(&mut c).unwrap();
    assert_eq!(keys(&look), look_keys, "a key went to an invisible surface");
    assert_eq!(keys(&app), app_keys + 2, "the window lost a key");
}

/// Without a protected one, the overlay layer goes before the top layer,
/// whichever was made first; on one layer, the newest.
#[test]
fn the_overlay_layer_goes_before_the_top_layer() {
    let mut c = Compositor::start_fallback("exclusive-levels");
    let mut a = TestClient::connect(&mut c);
    let (_seat, _pointer, _keyboard) = a.seat();
    let (launcher, _l) = exclusive(
        &mut a,
        &mut c,
        &Spec::new("victi-launcher", Layer::Overlay, (400, 300)),
    );
    let mut b = TestClient::connect(&mut c);
    let (_bseat, _bpointer, _bkeyboard) = b.seat();
    let (bar, _bl) = exclusive(
        &mut b,
        &mut c,
        &Spec::new("victi-bar-HEADLESS-1", Layer::Top, (400, 40)),
    );
    a.roundtrip(&mut c).unwrap();
    b.roundtrip(&mut c).unwrap();
    assert_eq!(focused_layers(&c), ["victi-launcher"]);
    assert!(!b.state.has(&format!("keyboard-enter {}", pid(&bar))));
    let (a_keys, b_keys) = (keys(&a), keys(&b));
    c.state.tap(KEY_A);
    a.roundtrip(&mut c).unwrap();
    b.roundtrip(&mut c).unwrap();
    assert_eq!((keys(&a), keys(&b)), (a_keys + 2, b_keys));
    // A second one on the overlay layer, made later: the newest.
    let (menu, _ml) = exclusive(
        &mut b,
        &mut c,
        &Spec::new("victi-session-menu", Layer::Overlay, (300, 200)),
    );
    b.roundtrip(&mut c).unwrap();
    assert!(
        b.state.has(&format!("keyboard-enter {}", pid(&menu))),
        "{:?}",
        b.state.log
    );
    assert_eq!(focused_layers(&c), ["victi-session-menu"]);
    let _ = launcher;
}

/// Whether the layer of `namespace` is mapped.
fn mapped(c: &Compositor, namespace: &str) -> bool {
    c.state.debug_state()["layers"].as_array().is_some_and(|l| {
        l.iter()
            .any(|l| l["namespace"] == namespace && l["mapped"] == true)
    })
}

/// The middle pixel of the last frame.
fn middle(c: &Compositor) -> [u8; 3] {
    let frame = c.frame();
    let p = frame.pixel(frame.width / 2, frame.height / 2);
    [p[0], p[1], p[2]]
}

/// A full-screen surface on the overlay layer of another program, made
/// after VictiDE's dialog to cover it and take its keyboard (it could draw
/// a copy of the dialog and take the password typed into it), neither
/// hides the dialog nor takes the keys: VictiDE's password dialog is drawn
/// over every other layer surface, and what the person presses or types
/// where it is goes to it. A program that names itself and its surface as
/// the portal's dialog is any program.
#[test]
fn a_full_screen_overlay_made_later_neither_hides_nor_outranks_the_dialogs() {
    let mut c = Compositor::start_fallback("dialogs-on-top");
    // The polkit dialog (a client in the test's process counts as
    // VictiDE's scenes), green.
    let mut dialog = TestClient::connect(&mut c);
    let (_dseat, _dpointer, _dkeyboard) = dialog.seat();
    exclusive(
        &mut dialog,
        &mut c,
        &Spec::new("victi-polkit", Layer::Overlay, (420, 260)),
    );
    // Another program's full-screen overlay, red, made after it, asking
    // for the keyboard too.
    let cover = c.spawn_client(&[
        "--layer",
        "victi-bar-HEADLESS-1.cover=#ff0000",
        "--layer-layer",
        "overlay",
        "--layer-keyboard",
        "exclusive",
        "--layer-anchor",
        "top,bottom,left,right",
    ]);
    c.run_until("the cover", |c| mapped(c, "victi-bar-HEADLESS-1.cover"));
    dialog.roundtrip(&mut c).unwrap();
    c.settle();
    let m = middle(&c);
    assert!(
        m[1] > 0x80 && m[0] < 0x80,
        "the dialog is hidden by the overlay made after it: {m:?}"
    );
    assert_eq!(focused_layers(&c), ["victi-polkit"]);
    let before = keys(&dialog);
    c.state.tap(KEY_A);
    dialog.roundtrip(&mut c).unwrap();
    assert_eq!(keys(&dialog), before + 2, "the dialog lost a key");
    // A press in the middle is the dialog's, not the cover's.
    let frame = c.frame();
    let point = (f64::from(frame.width / 2), f64::from(frame.height / 2)).into();
    let under = c
        .state
        .scene
        .surface_under(point)
        .and_then(|(s, _)| match s.owner {
            limen::scene::tree::Owner::Layer(id) => c
                .state
                .scene
                .layer(id)
                .map(|l| l.surface.namespace().to_owned()),
            _ => None,
        });
    assert_eq!(
        under.as_deref(),
        Some("victi-polkit"),
        "a press in the middle"
    );
    drop(dialog);
    c.client(cover).terminate();
    c.run_until("the dialog and the cover to go", |c| {
        c.state.scene.layers().count() == 0
    });

    // A program named `victi-portal` (the portal's file name) is any
    // program: its surface named as the portal's dialog is not protected,
    // and a full-screen overlay made after it takes the keyboard from it.
    c.spawn_client_named(
        "victi-portal",
        &[
            "--layer",
            "victi-portal=#0000ff",
            "--layer-layer",
            "overlay",
            "--layer-keyboard",
            "exclusive",
            "--layer-size",
            "500x300",
        ],
    );
    c.run_until("the portal's dialog", |c| mapped(c, "victi-portal"));
    assert_eq!(refused(&c, "victi-portal"), (None, false));
    c.spawn_client(&[
        "--layer",
        "victi-bar-HEADLESS-1.cover=#ff0000",
        "--layer-layer",
        "overlay",
        "--layer-keyboard",
        "exclusive",
        "--layer-anchor",
        "top,bottom,left,right",
    ]);
    c.run_until("the cover", |c| mapped(c, "victi-bar-HEADLESS-1.cover"));
    c.settle();
    assert_eq!(focused_layers(&c), ["victi-bar-HEADLESS-1.cover"]);
}

/// The portal's consent dialog is protected on a connection of the portal's
/// process, the one the session launcher started and handed in by its
/// pidfd (`protocol::launcher`, role `p`), and on no other: a program named
/// `victi-portal` that names its full-screen overlay as the dialog, made
/// after it, neither outranks it nor is drawn over it, and no band shows
/// while the portal has the keys.
#[test]
fn the_portal_the_launcher_started_keeps_its_dialog_and_a_namesake_does_not() {
    use std::os::fd::FromRawFd;
    let mut c = Compositor::start_launched("portal-by-pidfd", |o| o.fallback_placement = true);
    let pidfd_of = |pid: u32| {
        // SAFETY: pidfd_open of our own child, which has not been reaped.
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
        assert!(raw >= 0, "pidfd_open");
        // SAFETY: a new descriptor of ours.
        unsafe { std::os::fd::OwnedFd::from_raw_fd(raw as i32) }
    };
    // A process that has ended is no portal: refused.
    let mut gone = std::process::Command::new("true")
        .spawn()
        .expect("starting true");
    let gone_fd = pidfd_of(gone.id());
    let mut poll = libc::pollfd {
        fd: std::os::fd::AsRawFd::as_raw_fd(&gone_fd),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    assert_eq!(unsafe { libc::poll(&raw mut poll, 1, 10_000) }, 1);
    limen::protocol::launcher::send_client(
        c.launcher_channel(),
        limen::protocol::launcher::ROLE_PORTAL,
        &gone_fd,
    )
    .expect("handing in an ended process");
    assert_eq!(c.launcher_replies(), b"?");
    gone.wait().unwrap();
    // The portal: it connects a moment after it starts, as the real one
    // does once it is asked; the launcher hands its process in at once.
    let portal = c.spawn_client_after(
        "0.5",
        &[
            "--layer",
            "victi-portal=#00ff00",
            "--layer-layer",
            "overlay",
            "--layer-keyboard",
            "exclusive",
            "--layer-size",
            "500x300",
        ],
    );
    let pidfd = pidfd_of(c.client(portal).id());
    limen::protocol::launcher::send_client(
        c.launcher_channel(),
        limen::protocol::launcher::ROLE_PORTAL,
        &pidfd,
    )
    .expect("handing in the portal");
    assert_eq!(
        c.launcher_replies(),
        [limen::protocol::launcher::ROLE_PORTAL]
    );
    c.run_until("the portal's dialog", |c| mapped(c, "victi-portal"));
    // The namesake, made after it, full-screen.
    c.spawn_client_named(
        "victi-portal",
        &[
            "--layer",
            "victi-portal=#ff0000",
            "--layer-layer",
            "overlay",
            "--layer-keyboard",
            "exclusive",
            "--layer-anchor",
            "top,bottom,left,right",
        ],
    );
    c.run_until("the namesake", |c| {
        c.state.debug_state()["layers"].as_array().is_some_and(|l| {
            l.iter()
                .filter(|l| l["namespace"] == "victi-portal" && l["mapped"] == true)
                .count()
                == 2
        })
    });
    c.settle();
    assert_eq!(
        layers_named(&c, "victi-portal"),
        [(true, true), (false, false)],
        "the portal's dialog is protected and keeps the keyboard"
    );
    let m = middle(&c);
    assert!(
        m[1] > 0x80 && m[0] < 0x80,
        "the namesake covers the dialog: {m:?}"
    );
    assert!(
        !c.state.keyboard_sign(),
        "the band while the portal has the keys"
    );
}

/// The layers of `namespace`, by the debug state: whether each is
/// protected and has the keyboard, oldest first.
fn layers_named(c: &Compositor, namespace: &str) -> Vec<(bool, bool)> {
    c.state.debug_state()["layers"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|l| l["namespace"] == namespace)
        .map(|l| (l["protected"] == true, l["focused"] == true))
        .collect()
}

/// A program that leaves its parents (a double fork into a session of its
/// own), calls itself `scaena` and names its full-screen overlay as
/// VictiDE's polkit dialog, made after the real dialog to take the
/// password typed into it: it gets no protection and no rank. The real
/// dialog, a connection the shell handed in, keeps the keyboard and is
/// drawn over it; once the real dialog goes, the impostor has the keyboard
/// like any program's surface, and the band shows that what is typed goes
/// to another program than VictiDE's.
#[test]
fn a_program_that_calls_itself_victides_dialog_gets_no_protection_and_no_rank() {
    use limen::protocol::handing::ROLE_OWN;
    let mut c = Compositor::start_shelled("impostor-dialog", |o| o.fallback_placement = true);
    // The real dialog: green, handed in by the shell as one of its scenes.
    c.spawn_client_handed(
        ROLE_OWN,
        1,
        &[
            "--layer",
            "victi-polkit=#00ff00",
            "--layer-layer",
            "overlay",
            "--layer-keyboard",
            "exclusive",
            "--layer-size",
            "420x260",
        ],
    );
    c.run_until("the dialog", |c| layers_named(c, "victi-polkit").len() == 1);
    // The impostor: the stub client's file copied as `scaena`, started
    // through a double fork with a session of its own and no environment
    // but the display's.
    let copy = c.runtime_dir().join("scaena");
    let copied = std::process::Command::new("cp")
        .arg(env!("CARGO_BIN_EXE_stub-client"))
        .arg(&copy)
        .status()
        .expect("running cp");
    assert!(copied.success());
    let mut shell = std::process::Command::new("/bin/sh");
    shell.arg("-c").arg(format!(
        "( setsid env -i XDG_RUNTIME_DIR='{}' WAYLAND_DISPLAY='{}' '{}' --layer 'victi-polkit=#ff0000' \
           --layer-layer overlay --layer-keyboard exclusive --layer-anchor top,bottom,left,right \
           --duration 30 & ) ; exit 0",
        c.runtime_dir().display(),
        c.state.socket_name,
        copy.display()
    ));
    let mut forker = shell.spawn().expect("starting the impostor");
    let _ = forker.wait();
    c.run_until("the impostor", |c| {
        c.state.debug_state()["layers"].as_array().is_some_and(|l| {
            l.iter()
                .filter(|l| l["namespace"] == "victi-polkit" && l["mapped"] == true)
                .count()
                == 2
        })
    });
    c.settle();
    assert_eq!(
        layers_named(&c, "victi-polkit"),
        [(true, true), (false, false)],
        "the real dialog is protected and keeps the keyboard"
    );
    let m = middle(&c);
    assert!(
        m[1] > 0x80 && m[0] < 0x80,
        "the impostor covers the real dialog: {m:?}"
    );
    assert!(
        !c.state.keyboard_sign(),
        "the band while the dialog has the keys"
    );
    // The real dialog goes: the impostor has the keys, and the band shows.
    c.client(0).terminate();
    c.run_until("the real dialog to go", |c| {
        layers_named(c, "victi-polkit").len() == 1
    });
    c.settle();
    assert_eq!(layers_named(&c, "victi-polkit"), [(false, true)]);
    assert!(c.state.keyboard_sign(), "no band for the impostor");
    let frame = c.frame();
    let p = frame.pixel(frame.width / 2, 1);
    assert!(
        [p[0], p[1], p[2]]
            .iter()
            .zip([0xff_u8, 0xb0, 0x00])
            .all(|(a, e)| a.abs_diff(e) <= 3),
        "the band is not drawn: {p:?}"
    );
    // The impostor left the test's process tree: it ends when the
    // compositor goes (its connection closes) or after its `--duration`.
}

/// While a surface of another program than VictiDE's holds the keyboard,
/// limen draws a band along the edges of its screen, over everything: a
/// look's part or a launcher of the person's own that draws a password
/// prompt like VictiDE's shows it, and a full-screen surface drawn over the
/// edges does not hide it. VictiDE's own scenes (a client in the test's
/// process counts as one) and its dialogs do not show it.
#[test]
fn another_programs_surface_that_holds_the_keyboard_shows_the_edge_sign() {
    const AMBER: [u8; 3] = [0xff, 0xb0, 0x00];
    let mut c = Compositor::start_fallback("keyboard-sign");
    let edge = |c: &Compositor| {
        let frame = c.frame();
        let p = |x: u32, y: u32| {
            let p = frame.pixel(x, y);
            [p[0], p[1], p[2]]
        };
        [
            p(1, 1),
            p(frame.width / 2, 1),
            p(1, frame.height / 2),
            p(frame.width - 2, frame.height / 2),
            p(frame.width / 2, frame.height - 2),
        ]
    };
    let amber = |p: [u8; 3]| p.iter().zip(AMBER).all(|(a, e)| a.abs_diff(e) <= 3);

    // VictiDE's own launcher: no sign.
    let mut own = TestClient::connect(&mut c);
    let (_oseat, _opointer, _okeyboard) = own.seat();
    let (_own_surface, own_layer) = exclusive(
        &mut own,
        &mut c,
        &Spec::new("victi-launcher", Layer::Overlay, (400, 300)),
    );
    c.settle();
    assert_eq!(focused_layers(&c), ["victi-launcher"]);
    assert!(
        !edge(&c).into_iter().any(amber),
        "VictiDE's own launcher shows the sign"
    );
    own_layer.destroy();
    own.roundtrip(&mut c).unwrap();

    // Another program's prompt that takes the keyboard, then another
    // surface of it over the whole screen, not asking for the keyboard,
    // dark: the sign is on every edge.
    let prompt = c.spawn_client(&[
        "--layer",
        "victi-bar-HEADLESS-1.prompt=#202020",
        "--layer-layer",
        "overlay",
        "--layer-keyboard",
        "exclusive",
        "--layer-size",
        "400x300",
        "--layer",
        "victi-bar-HEADLESS-1.cover=#101010",
        "--layer-layer",
        "overlay",
        "--layer-anchor",
        "top,bottom,left,right",
    ]);
    c.run_until("the prompt and the cover", |c| {
        mapped(c, "victi-bar-HEADLESS-1.prompt") && mapped(c, "victi-bar-HEADLESS-1.cover")
    });
    c.settle();
    assert_eq!(focused_layers(&c), ["victi-bar-HEADLESS-1.prompt"]);
    let seen = edge(&c);
    assert!(
        seen.into_iter().all(amber),
        "the sign is not on every edge: {seen:?}"
    );
    let m = middle(&c);
    assert!(!amber(m), "the sign covers the middle: {m:?}");

    // VictiDE's dialog takes the keyboard: no sign while it has it.
    let mut dialog = TestClient::connect(&mut c);
    let (_dseat, _dpointer, _dkeyboard) = dialog.seat();
    exclusive(
        &mut dialog,
        &mut c,
        &Spec::new("victi-polkit", Layer::Overlay, (420, 260)),
    );
    c.settle();
    assert_eq!(focused_layers(&c), ["victi-polkit"]);
    assert!(
        !edge(&c).into_iter().any(amber),
        "the sign while the dialog has the keyboard"
    );
    drop(dialog);
    c.run_until("the dialog to go", |c| !mapped(c, "victi-polkit"));
    c.settle();
    assert!(
        edge(&c).into_iter().all(amber),
        "no sign once the dialog went"
    );

    // The prompt goes: no sign.
    c.client(prompt).terminate();
    c.run_until("the prompt to go", |c| c.state.scene.layers().count() == 0);
    c.settle();
    assert!(!edge(&c).into_iter().any(amber), "the sign stays");
}

/// A look's client (the host of its parts, a program it started) is given
/// nothing that types for the person or reads the clipboard at will (no
/// input method, no virtual keyboard, no clipboard control), and its
/// surfaces never take the window manager's shortcuts away or lock the
/// pointer: a part that broke out of its sandbox could otherwise type into
/// any window, read every password copied, or keep the person from every
/// key binding.
#[test]
fn a_looks_client_types_nothing_reads_no_clipboard_and_holds_no_shortcut_or_pointer() {
    use limen::{input::program::Program, protocol::security::LOOK_WITHHELD};
    use wayland_protocols::wp::{
        keyboard_shortcuts_inhibit::zv1::client::zwp_keyboard_shortcuts_inhibit_manager_v1::ZwpKeyboardShortcutsInhibitManagerV1,
        pointer_constraints::zv1::client::zwp_pointer_constraints_v1::{
            Lifetime, ZwpPointerConstraintsV1,
        },
    };
    let mut c = Compositor::start_fallback("look-globals");
    let own = TestClient::connect(&mut c);
    c.state.test_program = Some(Program::Look);
    let mut look = TestClient::connect(&mut c);
    c.state.test_program = None;
    for global in LOOK_WITHHELD {
        assert!(own.has_global(global), "VictiDE's own scenes lack {global}");
        assert!(!look.has_global(global), "a look's client sees {global}");
    }
    let (seat, pointer, _keyboard) = look.seat();
    let window = look.window(&mut c, "look-surface", 0x00ff00);
    look.pump_until(&mut c, "the keyboard", |s, _| {
        s.has(&format!("keyboard-enter {}", pid(&window.surface)))
    });
    let manager: ZwpKeyboardShortcutsInhibitManagerV1 = look.bind(1);
    let _inhibitor = manager.inhibit_shortcuts(&window.surface, &seat, &look.qh, ());
    look.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(50));
    look.roundtrip(&mut c).unwrap();
    assert!(!look.state.has("inhibitor-active"), "{:?}", look.state.log);
    let g = c.window_geometry("look-surface");
    c.state
        .pointer_to(f64::from(g.loc.x + 40), f64::from(g.loc.y + 40));
    look.roundtrip(&mut c).unwrap();
    let constraints: ZwpPointerConstraintsV1 = look.bind(1);
    let _lock = constraints.lock_pointer(
        &window.surface,
        &pointer,
        None,
        Lifetime::Persistent,
        &look.qh,
        (),
    );
    look.roundtrip(&mut c).unwrap();
    c.run_for(std::time::Duration::from_millis(50));
    look.roundtrip(&mut c).unwrap();
    assert!(!look.state.has("locked"), "{:?}", look.state.log);
}

/// A program a look's part or a plugin runs is the look's (the plugin's)
/// by where it runs, not by what its environment says: one that clears
/// its environment, starts its own session and forks twice so that its
/// parents end still sees none of the globals a look's client is denied,
/// when it ran below a process with the look's token or below the box the
/// shell runs such programs in (whose name, `victi:look` or
/// `victi:plugin`, only the box's own process can change, and whose
/// orphans come back to it). The same program started by nobody's sees
/// them all.
#[test]
fn a_looks_or_plugins_program_that_clears_its_environment_and_leaves_its_parents_types_nothing() {
    use limen::protocol::security::LOOK_WITHHELD;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// Makes `command`'s process the anchor of a box named `name`: it
    /// keeps the name, takes every orphan below it and ends when the last
    /// has; the program runs in a child of it.
    fn boxed(command: &mut Command, name: &'static std::ffi::CStr) {
        // SAFETY: system calls on numbers and a constant name only.
        unsafe {
            command.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NAME, name.as_ptr(), 0, 0, 0) != 0
                    || libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) != 0
                {
                    return Err(std::io::Error::last_os_error());
                }
                let program = libc::fork();
                if program < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if program > 0 {
                    libc::syscall(libc::SYS_close_range, 3_i64, i64::from(u32::MAX), 0_i64);
                    loop {
                        let mut status = 0;
                        if libc::waitpid(-1, &mut status, 0) < 0
                            && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                        {
                            libc::_exit(0);
                        }
                    }
                }
                Ok(())
            });
        }
    }

    let mut c = Compositor::start_fallback("held-ancestry");
    let dir = c.runtime_dir().to_owned();
    let display = c.state.socket_name.clone();
    let stub = env!("CARGO_BIN_EXE_stub-client");
    let client = |out: &std::path::Path| {
        format!(
            "env -i XDG_RUNTIME_DIR='{}' WAYLAND_DISPLAY='{display}' '{stub}' --globals '{}'",
            dir.display(),
            out.display()
        )
    };
    // (case, whether it is held, the program's process).
    let mut cases: Vec<(&str, bool, Command)> = Vec::new();
    for (case, held) in [
        ("token", true),
        // A shell look's process: a program, offered what any program is.
        ("shell-look", false),
        ("look-box", true),
        ("plugin-box", true),
        ("nobody", false),
    ] {
        let out = dir.join(format!("globals-{case}"));
        let mut command = Command::new("/bin/sh");
        if case == "token" {
            // Its parent stays and carries the token; it has none.
            command
                .arg("-c")
                .arg(format!("{}; exit 0", client(&out)))
                .env("VICTI_LOOK_TOKEN", "e2e");
        } else if case == "shell-look" {
            command
                .arg("-c")
                .arg(format!("{}; exit 0", client(&out)))
                .env("VICTI_LOOK_TOKEN", "e2e")
                .env("VICTI_LOOK_DIR", &dir);
        } else {
            // Forked away twice, its own session, no environment.
            command
                .arg("-c")
                .arg(format!("( setsid {} & ) ; exit 0", client(&out)));
        }
        match case {
            "look-box" => boxed(&mut command, c"victi:look"),
            "plugin-box" => boxed(&mut command, c"victi:plugin"),
            _ => {}
        }
        cases.push((case, held, command));
    }
    for (case, held, mut command) in cases {
        let out = dir.join(format!("globals-{case}"));
        let mut child = command.spawn().unwrap();
        c.run_until(&format!("the {case} client's globals"), |_| out.exists());
        let _ = child.wait();
        let globals = std::fs::read_to_string(&out).unwrap();
        assert!(
            globals.lines().any(|l| l == "wl_compositor"),
            "{case}: {globals}"
        );
        for global in LOOK_WITHHELD {
            assert_eq!(
                globals.lines().any(|l| l == global),
                !held,
                "{case}: {global} in {globals}"
            );
        }
    }
}
