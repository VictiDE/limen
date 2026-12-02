//! Shell extras: modal dialogs, toplevel icons, xdg-foreign parents, the
//! system bell; security contexts hiding privileged globals.

use std::os::{
    fd::{AsFd, OwnedFd},
    unix::net::{UnixListener, UnixStream},
};

use limen::protocol::shell_ext::window_extras;
use wayland_client::{Connection, Dispatch, QueueHandle, delegate_noop};
use wayland_protocols::{
    wp::security_context::v1::client::{
        wp_security_context_manager_v1::WpSecurityContextManagerV1,
        wp_security_context_v1::WpSecurityContextV1,
    },
    xdg::{
        dialog::v1::client::{xdg_dialog_v1::XdgDialogV1, xdg_wm_dialog_v1::XdgWmDialogV1},
        foreign::zv2::client::{
            zxdg_exported_v2::{self, ZxdgExportedV2},
            zxdg_exporter_v2::ZxdgExporterV2,
            zxdg_imported_v2::ZxdgImportedV2,
            zxdg_importer_v2::ZxdgImporterV2,
        },
        system_bell::v1::client::xdg_system_bell_v1::XdgSystemBellV1,
        toplevel_icon::v1::client::{
            xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1,
            xdg_toplevel_icon_v1::XdgToplevelIconV1,
        },
    },
};

use crate::{
    client::{ClientState, TestClient},
    harness::Compositor,
};

fn server_surface(
    c: &Compositor,
    app_id: &str,
) -> smithay::reexports::wayland_server::protocol::wl_surface::WlSurface {
    c.state
        .scene
        .toplevels()
        .find(|n| n.app_id().as_deref() == Some(app_id))
        .unwrap()
        .wl_surface()
        .clone()
}

/// A dialog's modal hint is kept for the window manager.
#[test]
fn dialogs_say_whether_they_are_modal() {
    let mut c = Compositor::start_fallback("dialog");
    let mut client = TestClient::connect(&mut c);
    let wm_dialog: XdgWmDialogV1 = client.bind(1);
    let window = client.window(&mut c, "question", 0x808080);
    let dialog = wm_dialog.get_xdg_dialog(&window.toplevel, &client.qh, ());
    dialog.set_modal();
    client.roundtrip(&mut c).unwrap();
    let server = server_surface(&c, "question");
    assert!(window_extras(&server).modal);
    assert_eq!(c.state.debug_state()["windows"][0]["modal"], true);
    dialog.unset_modal();
    client.roundtrip(&mut c).unwrap();
    assert!(!window_extras(&server).modal);
}

/// A toplevel's icon (a name and buffers) applies with its next commit.
#[test]
fn toplevel_icons_apply_on_commit() {
    let mut c = Compositor::start_fallback("icon");
    let mut client = TestClient::connect(&mut c);
    let manager: XdgToplevelIconManagerV1 = client.bind(1);
    let window = client.window(&mut c, "app", 0x808080);
    let icon = manager.create_icon(&client.qh, ());
    icon.set_name("utilities-terminal".into());
    let buffer = client.solid(32, 32, 0x00ff00);
    icon.add_buffer(&buffer, 1);
    manager.set_icon(&window.toplevel, Some(&icon));
    // As Qt 6 does: the icon, then its buffer, are destroyed at once. The
    // icon was copied; the client stays connected.
    icon.destroy();
    buffer.destroy();
    client.roundtrip(&mut c).unwrap();
    let server = server_surface(&c, "app");
    assert_eq!(
        window_extras(&server).icon_name,
        None,
        "applied before the commit"
    );
    window.surface.commit();
    client.roundtrip(&mut c).unwrap();
    let extras = window_extras(&server);
    assert_eq!(extras.icon_name.as_deref(), Some("utilities-terminal"));
    assert_eq!(extras.icon_buffers, [1]);
}

/// A window exported by one client becomes the parent of another client's
/// window (what portals do for their dialogs).
#[test]
fn xdg_foreign_parents_across_clients() {
    let mut c = Compositor::start_fallback("foreign");
    let mut owner = TestClient::connect(&mut c);
    let mut portal = TestClient::connect(&mut c);
    let exporter: ZxdgExporterV2 = owner.bind(1);
    let main = owner.window(&mut c, "main", 0x404040);
    let exported = exporter.export_toplevel(&main.surface, &owner.qh, ());
    owner.pump_until(&mut c, "the handle", |s, _| {
        s.values.contains_key("exported")
    });
    let handle = owner.state.values["exported"].clone();
    let _ = exported;

    let importer: ZxdgImporterV2 = portal.bind(1);
    let dialog = portal.window(&mut c, "file-chooser", 0x808080);
    let imported = importer.import_toplevel(handle, &portal.qh, ());
    imported.set_parent_of(&dialog.surface);
    portal.roundtrip(&mut c).unwrap();
    let parent = c
        .state
        .scene
        .toplevels()
        .find(|n| n.app_id().as_deref() == Some("file-chooser"))
        .unwrap()
        .toplevel()
        .parent();
    assert_eq!(parent, Some(server_surface(&c, "main")));
    let state = c.state.debug_state();
    let chooser = state["windows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["app_id"] == "file-chooser")
        .unwrap()
        .clone();
    assert_eq!(chooser["parent"], c.window_id("main").0);
}

/// The system bell is counted with the surface it rang for.
#[test]
fn the_system_bell_rings() {
    let mut c = Compositor::start_fallback("bell");
    let mut client = TestClient::connect(&mut c);
    let bell: XdgSystemBellV1 = client.bind(1);
    let window = client.window(&mut c, "noisy", 0x808080);
    bell.ring(Some(&window.surface));
    bell.ring(None);
    client.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.clients.shell.bells, 2);
    assert_eq!(c.state.debug_state()["bells"], 2);
}

/// A client connecting through a security context's socket does not see
/// data control, the input method, the virtual keyboard, the security
/// context manager or screen capture; an ordinary client does.
/// The window manager hears what a window says beyond xdg-shell: that it
/// is a modal dialog, its icon (the name, and the copied pixels in a file
/// descriptor), the bell rung for it; and a tag it gave a window is told
/// to the next window manager.
#[test]
fn the_window_manager_hears_modality_icons_and_the_bell() {
    let mut c = Compositor::start("shell-wm");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("app", qh, (0, 0, 300, 200));
    }));
    let mut client = TestClient::connect(&mut c);
    let wm_dialog: XdgWmDialogV1 = client.bind(1);
    let icons: XdgToplevelIconManagerV1 = client.bind(1);
    let bell: XdgSystemBellV1 = client.bind(1);
    let window = client.window(&mut c, "app", 0x808080);
    let dialog = wm_dialog.get_xdg_dialog(&window.toplevel, &client.qh, ());
    dialog.set_modal();
    let icon = icons.create_icon(&client.qh, ());
    icon.set_name("utilities-terminal".into());
    let buffer = client.solid(16, 16, 0x00ff00);
    icon.add_buffer(&buffer, 2);
    icons.set_icon(&window.toplevel, Some(&icon));
    window.surface.commit();
    bell.ring(Some(&window.surface));
    client.roundtrip(&mut c).unwrap();
    c.run_until("the window manager to hear it all", |c| {
        let log = &c.wm(wm).state.log;
        log.iter().any(|l| l.contains("Modal { modal: 1 }"))
            && log.iter().any(|l| l.contains("IconImage"))
            && log.iter().any(|l| l.starts_with("Bell"))
    });
    let log = c.wm(wm).state.log.clone();
    let line = |what: &str| log.iter().find(|l| l.contains(what)).cloned().unwrap();
    assert!(
        line("window Icon {").contains("utilities-terminal"),
        "{log:?}"
    );
    let image = line("IconImage");
    assert!(
        image.contains("size: 16") && image.contains("scale: 2"),
        "{image}"
    );
    assert!(line("Bell").contains("Some(LimenWindowV1"), "{log:?}");

    // A tag, kept for the next window manager.
    c.wm(wm).state.windows[0]
        .object
        .set_tag("workspace=2".into());
    let _ = c.wm(wm).queue.flush();
    c.run_for(std::time::Duration::from_millis(50));
    c.disconnect_wm(wm);
    c.run_for(std::time::Duration::from_millis(50));
    let next = c.connect_wm();
    c.run_until("the tag", |c| {
        c.wm(next)
            .state
            .log
            .iter()
            .any(|l| l.contains("Tag { tag: \"workspace=2\" }"))
    });
    // A modal dialog is told so at once; the icon too.
    let log = c.wm(next).state.log.clone();
    assert!(
        log.iter().any(|l| l.contains("Modal { modal: 1 }")),
        "{log:?}"
    );
    assert!(log.iter().any(|l| l.contains("window Icon {")), "{log:?}");
}

/// A client of a security context (as Flatpak makes one) that `ordinary`
/// creates; the returned stream keeps the context open.
pub fn sandboxed_client(c: &mut Compositor, ordinary: &mut TestClient) -> (TestClient, UnixStream) {
    let manager: WpSecurityContextManagerV1 = ordinary.bind(1);
    let path = c.state.socket_path.with_file_name("flatpak-app");
    let listener = UnixListener::bind(&path).expect("binding the app's socket");
    let (close_ours, close_theirs) = UnixStream::pair().unwrap();
    let context = manager.create_listener(listener.as_fd(), close_theirs.as_fd(), &ordinary.qh, ());
    context.set_sandbox_engine("org.flatpak".into());
    context.set_app_id("org.example.App".into());
    context.set_instance_id("1".into());
    context.commit();
    ordinary.roundtrip(c).unwrap();
    drop(OwnedFd::from(close_theirs));
    (TestClient::connect_to(c, &path), close_ours)
}

#[test]
fn security_contexts_hide_privileged_globals() {
    const PRIVILEGED: [&str; 18] = [
        // Sandboxed clients cannot lock.
        "ext_session_lock_manager_v1",
        // Nor cover everything, take the keyboard or imitate dialogs.
        "zwlr_layer_shell_v1",
        "zwlr_output_manager_v1",
        // Nor power the monitors off.
        "zwlr_output_power_manager_v1",
        "zwlr_data_control_manager_v1",
        "ext_data_control_manager_v1",
        "zwp_input_method_manager_v2",
        "zwp_virtual_keyboard_manager_v1",
        "wp_security_context_manager_v1",
        "ext_image_copy_capture_manager_v1",
        "ext_output_image_capture_source_manager_v1",
        "ext_foreign_toplevel_image_capture_source_manager_v1",
        "zwlr_screencopy_manager_v1",
        "ext_foreign_toplevel_list_v1",
        // A gamma ramp can black out the screen.
        "zwlr_gamma_control_manager_v1",
        // Every window and workspace, acted on; the pointer anywhere.
        "zwlr_foreign_toplevel_manager_v1",
        "ext_workspace_manager_v1",
        "limen_pointer_position_manager_v1",
    ];
    let mut c = Compositor::start_fallback("security");
    let mut sandbox = TestClient::connect(&mut c);
    for global in PRIVILEGED {
        assert!(
            sandbox.has_global(global),
            "an ordinary client lacks {global}"
        );
    }
    let (mut app, close_ours) = sandboxed_client(&mut c, &mut sandbox);
    for global in PRIVILEGED {
        assert!(!app.has_global(global), "a sandboxed client sees {global}");
    }
    for global in [
        "wl_compositor",
        "xdg_wm_base",
        "wl_seat",
        "wl_data_device_manager",
    ] {
        assert!(app.has_global(global), "a sandboxed client lacks {global}");
    }
    // It is an ordinary client otherwise: it can show a window.
    app.window(&mut c, "sandboxed", 0x00ff00);
    drop(close_ours);
}

impl Dispatch<ZxdgExportedV2, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZxdgExportedV2,
        event: zxdg_exported_v2::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_exported_v2::Event::Handle { handle } = event {
            state.values.insert("exported".into(), handle);
        }
    }
}

delegate_noop!(ClientState: ignore XdgWmDialogV1);
delegate_noop!(ClientState: ignore XdgDialogV1);
delegate_noop!(ClientState: ignore XdgToplevelIconManagerV1);
delegate_noop!(ClientState: ignore XdgToplevelIconV1);
delegate_noop!(ClientState: ignore ZxdgExporterV2);
delegate_noop!(ClientState: ignore ZxdgImporterV2);
delegate_noop!(ClientState: ignore ZxdgImportedV2);
delegate_noop!(ClientState: ignore XdgSystemBellV1);
delegate_noop!(ClientState: ignore WpSecurityContextManagerV1);
delegate_noop!(ClientState: ignore WpSecurityContextV1);

/// One process gets at most
/// `limits::CONNECTIONS_PER_PROCESS` connections at a time; the next is
/// closed at once, and limen goes on serving the others.
#[test]
fn one_process_gets_a_limited_number_of_connections() {
    let mut c = Compositor::start_fallback("limits-connections");
    let limit = limen::protocol::limits::CONNECTIONS_PER_PROCESS;
    let mut clients: Vec<TestClient> = (0..limit).map(|_| TestClient::connect(&mut c)).collect();
    let extra = UnixStream::connect(&c.state.socket_path).unwrap();
    c.run_for(std::time::Duration::from_millis(50));
    extra
        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
        .unwrap();
    let mut byte = [0u8; 1];
    let read = std::io::Read::read(&mut &extra, &mut byte);
    assert!(
        matches!(read, Ok(0)),
        "a connection over the limit was served: {read:?}"
    );
    for client in &mut clients {
        client.roundtrip(&mut c).unwrap();
    }
    // One goes, another may come.
    clients.pop().unwrap().die();
    c.run_for(std::time::Duration::from_millis(50));
    let mut again = TestClient::connect(&mut c);
    again.roundtrip(&mut c).unwrap();
}

/// A client holds a descriptor in limen per shm pool;
/// pools and shm buffers together are limited per client. One over the
/// limit is disconnected; limen goes on.
#[test]
fn a_client_gets_a_limited_number_of_shm_objects() {
    use wayland_client::protocol::wl_shm::{Format, WlShm};
    let mut c = Compositor::start_fallback("limits-shm");
    let mut greedy = TestClient::connect(&mut c);
    let shm: WlShm = greedy.bind(1);
    let fd: OwnedFd = rustix::fs::memfd_create("limits", rustix::fs::MemfdFlags::CLOEXEC).unwrap();
    rustix::fs::ftruncate(&fd, 4096).unwrap();
    let pool = shm.create_pool(fd.as_fd(), 4096, &greedy.qh, ());
    let limit = limen::protocol::limits::SHM_OBJECTS_PER_CLIENT;
    let mut broke = None;
    for i in 0..limit + 10 {
        let _ = pool.create_buffer(0, 1, 1, 4, Format::Argb8888, &greedy.qh, ());
        if i % 64 == 0 && greedy.roundtrip(&mut c).is_err() {
            broke = Some(i);
            break;
        }
    }
    if broke.is_none() && greedy.roundtrip(&mut c).is_err() {
        broke = Some(limit + 10);
    }
    let broke = broke.expect("a client over the shm limit was not disconnected");
    assert!(
        broke + 64 >= limit,
        "disconnected too early, after {broke} buffers"
    );
    let mut other = TestClient::connect(&mut c);
    other.window(&mut c, "still-served", 0x00ff00);
}

/// A toplevel icon's images are limited (an edge of at
/// most 512 pixels, a scale of at least 1): an icon over that is a protocol
/// error, not a heap copy without bound.
#[test]
fn icon_images_are_limited() {
    for (edge, scale) in [(600, 1), (16, 0)] {
        let mut c = Compositor::start_fallback("shell-icon-limits");
        let mut client = TestClient::connect(&mut c);
        let icons: XdgToplevelIconManagerV1 = client.bind(1);
        let icon = icons.create_icon(&client.qh, ());
        let buffer = client.solid(edge, edge, 0x00ff00);
        icon.add_buffer(&buffer, scale);
        assert!(
            client.roundtrip(&mut c).is_err(),
            "an icon image of {edge} pixels at scale {scale} was taken"
        );
    }
}
