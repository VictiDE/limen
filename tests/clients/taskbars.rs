//! What a bar or taskbar of another project needs from limen: the windows
//! (`wlr-foreign-toplevel-management-unstable-v1`), the window manager's
//! workspaces (`ext-workspace-v1`), and the pointer anywhere for trusted
//! clients (`limen_pointer_position_v1`); and what the window manager hears
//! of them: requests as its windows' own, workspace requests on its
//! `limen_workspace_v1`, each output's transform and modes once asked.

use std::time::Duration;

use limen::backend::TestInput;
use limen_protocols::{
    pointer_position::client::{
        limen_pointer_position_manager_v1::LimenPointerPositionManagerV1,
        limen_pointer_watch_v1::{self, LimenPointerWatchV1},
    },
    window_management::client::{
        limen_window_manager_v1::Capabilities, limen_window_v1::States,
        limen_workspace_v1::LimenWorkspaceV1,
    },
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, WEnum};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
        ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
    },
    workspace::v1::client::{
        ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
        ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
        ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
    },
};
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};

use crate::{
    client::{ClientState, TestClient, pid},
    harness::Compositor,
    shell::sandboxed_client,
    support::wm::Tag,
};

/// A window manager that places every window side by side and keeps the
/// window whose app id is in `minimized` minimized.
fn place_all(c: &mut Compositor, minimized: &'static [&'static str]) -> usize {
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let ids: Vec<String> = wm
            .windows
            .iter()
            .filter(|w| !w.closed)
            .filter_map(|w| w.app_id.clone())
            .collect();
        for (i, app_id) in ids.iter().enumerate() {
            wm.place(app_id, qh, (20 + 300 * i as i32, 20, 260, 200));
            let window = wm.window(app_id);
            let states = if minimized.contains(&app_id.as_str()) {
                States::Minimized
            } else {
                States::None
            };
            window.object.set_states(states);
        }
    }));
    wm
}

fn toplevel_lines(client: &TestClient, handle: &ZwlrForeignToplevelHandleV1) -> Vec<String> {
    client.state.with_prefix(&format!("wlr {} ", pid(handle)))
}

/// The handle whose last title is `title`.
fn handle_titled(client: &TestClient, title: &str) -> ZwlrForeignToplevelHandleV1 {
    let line = client
        .state
        .log
        .iter()
        .rev()
        .find(|l| l.starts_with("wlr ") && l.ends_with(&format!(" title {title}")))
        .unwrap_or_else(|| panic!("no toplevel titled {title}: {:?}", client.state.log));
    let id: u32 = line.split(' ').nth(1).unwrap().parse().unwrap();
    WLR_HANDLES.with(|h| {
        h.borrow()
            .iter()
            .find(|h| pid(*h) == id)
            .cloned()
            .expect("the handle is kept")
    })
}

thread_local! {
    static WLR_HANDLES: std::cell::RefCell<Vec<ZwlrForeignToplevelHandleV1>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static EXT_WORKSPACES: std::cell::RefCell<Vec<ExtWorkspaceHandleV1>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Taskbars see every mapped window with its title, app id, output and
/// states, the same windows `ext-foreign-toplevel-list-v1` lists; what they
/// ask reaches the window manager as the window's own requests would
/// (activation also for bringing back a minimized one), and `close` reaches
/// the window.
#[test]
fn taskbars_see_windows_and_ask_through_the_window_manager() {
    let mut c = Compositor::start("taskbars");
    let wm = place_all(&mut c, &["minimized"]);
    let mut app = TestClient::connect(&mut c);
    let shown = app.window(&mut c, "shown", 0x3060c0);
    shown.toplevel.set_title("Shown".into());
    let _min = app.window(&mut c, "minimized", 0x30c060);
    _min.toplevel.set_title("Put away".into());
    app.roundtrip(&mut c).unwrap();

    let mut bar = TestClient::connect(&mut c);
    assert!(bar.has_global("zwlr_foreign_toplevel_manager_v1"));
    let outputs = bar.bind_outputs();
    let _manager: ZwlrForeignToplevelManagerV1 = bar.bind(3);
    let _list: ExtForeignToplevelListV1 = bar.bind(1);
    bar.roundtrip(&mut c).unwrap();
    bar.pump_until(&mut c, "both windows listed", |s, _| {
        s.log.iter().any(|l| l.ends_with(" title Shown"))
            && s.log.iter().any(|l| l.ends_with(" title Put away"))
    });
    let shown_handle = handle_titled(&bar, "Shown");
    let min_handle = handle_titled(&bar, "Put away");
    let lines = toplevel_lines(&bar, &shown_handle);
    assert!(lines.contains(&format!("wlr {} app_id shown", pid(&shown_handle))));
    let output = &outputs[0].1;
    assert!(
        lines.contains(&format!("wlr {} enter {}", pid(&shown_handle), pid(output))),
        "{lines:?}"
    );
    let min_states = toplevel_lines(&bar, &min_handle);
    assert!(
        min_states.iter().any(|l| l.contains(" state [1")),
        "the minimized bit is told: {min_states:?}"
    );
    // The same windows in ext-foreign-toplevel-list.
    let ext: Vec<String> = bar.state.with_prefix("ext-title ");
    assert!(ext.contains(&"ext-title Shown".to_string()), "{ext:?}");
    assert!(ext.contains(&"ext-title Put away".to_string()), "{ext:?}");

    // Requests reach the window manager as the windows' own.
    let mark = c.wm(wm).state.log.len();
    shown_handle.set_maximized();
    shown_handle.set_fullscreen(Some(output));
    min_handle.unset_minimized();
    shown_handle.unset_minimized(); // not minimized: nothing
    min_handle.set_minimized();
    bar.roundtrip(&mut c).unwrap();
    c.run_until("the requests", |c| {
        c.wm(wm).state.log[mark..]
            .iter()
            .any(|l| l.contains("MinimizeRequested"))
    });
    let log: Vec<String> = c.wm(wm).state.log[mark..].to_vec();
    assert!(
        log.iter().any(|l| l.contains("MaximizeRequested")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l.contains("FullscreenRequested") && l.contains("Some")),
        "{log:?}"
    );
    assert_eq!(
        log.iter()
            .filter(|l| l.contains("ActivationRequested"))
            .count(),
        1,
        "{log:?}"
    );

    // Close: the window is asked.
    shown_handle.close();
    bar.roundtrip(&mut c).unwrap();
    app.pump_until(&mut c, "the close", |s, _| {
        s.has(&format!("close {}", pid(&shown.toplevel)))
    });

    // A window that goes is closed for the taskbar.
    shown.toplevel.destroy();
    shown.surface.destroy();
    app.roundtrip(&mut c).unwrap();
    bar.pump_until(&mut c, "the window's handle closed", |s, _| {
        s.has(&format!("wlr {} closed", pid(&shown_handle)))
    });
    c.run_for(Duration::from_millis(10));
}

/// A window the window manager marks secret (a password manager's, a
/// private browsing window) is told to taskbars, in both protocols, with no
/// title: a look's bar listing windows learns that the program runs, never
/// which file or site it shows. Its app id stays (the dock's icon). A
/// window marked later loses its title for them at once.
#[test]
fn a_secret_windows_title_is_told_to_no_taskbar() {
    let mut c = Compositor::start("taskbars-secret");
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let ids: Vec<String> = wm
            .windows
            .iter()
            .filter(|w| !w.closed)
            .filter_map(|w| w.app_id.clone())
            .collect();
        for (i, app_id) in ids.iter().enumerate() {
            wm.place(app_id, qh, (20 + 300 * i as i32, 20, 260, 200));
            if app_id == "keeper" {
                wm.window(app_id).object.set_secret(1);
            }
        }
    }));
    let mut app = TestClient::connect(&mut c);
    let keeper = app.window(&mut c, "keeper", 0x30c030);
    keeper
        .toplevel
        .set_title("Passwords.kdbx - KeePassXC".into());
    let browser = app.window(&mut c, "browser", 0x3060c0);
    browser
        .toplevel
        .set_title("Private Browsing - bank.example".into());
    let editor = app.window(&mut c, "editor", 0xc06030);
    editor.toplevel.set_title("notes.txt".into());
    app.roundtrip(&mut c).unwrap();
    c.settle();

    let mut bar = TestClient::connect(&mut c);
    let _manager: ZwlrForeignToplevelManagerV1 = bar.bind(3);
    let _list: ExtForeignToplevelListV1 = bar.bind(1);
    bar.pump_until(&mut c, "the windows listed", |s, _| {
        s.log.iter().any(|l| l.ends_with(" title notes.txt"))
            && s.log.iter().any(|l| l == "ext-title notes.txt")
            && s.log
                .iter()
                .any(|l| l.ends_with(" title Private Browsing - bank.example"))
    });
    let told = |bar: &TestClient, what: &str| bar.state.log.iter().any(|l| l.contains(what));
    assert!(!told(&bar, "Passwords.kdbx"), "{:?}", bar.state.log);
    assert!(
        told(&bar, " app_id keeper"),
        "the app id stays: {:?}",
        bar.state.log
    );
    assert!(
        bar.state.log.iter().any(|l| l == "ext-title "),
        "{:?}",
        bar.state.log
    );

    // Marked later: the title is taken back at once, in both.
    let mark = bar.state.log.len();
    c.wm(wm).state.window("browser").object.set_secret(1);
    bar.pump_until(&mut c, "the browser's title taken back", |s, _| {
        s.log[mark..]
            .iter()
            .any(|l| l.starts_with("wlr ") && l.ends_with(" title "))
            && s.log[mark..].iter().any(|l| l == "ext-title ")
    });
    // A change of title of a secret window is not told either.
    keeper.toplevel.set_title("Other.kdbx - KeePassXC".into());
    app.roundtrip(&mut c).unwrap();
    c.settle();
    bar.roundtrip(&mut c).unwrap();
    assert!(!told(&bar, "Other.kdbx"), "{:?}", bar.state.log);
    assert!(
        !bar.state.log[mark..]
            .iter()
            .any(|l| l.contains("bank.example"))
    );
}

/// A window manager that enabled `capture_identifiers` is told, for each
/// window, the identifier `ext-foreign-toplevel-list-v1` gives it (what the
/// shell captures a window by); one that did not is told nothing.
#[test]
fn capture_identifiers_name_the_windows_of_the_toplevel_list() {
    let mut c = Compositor::start("capture-identifiers");
    let wm = place_all(&mut c, &[]);
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    let mut app = TestClient::connect(&mut c);
    let first = app.window(&mut c, "first", 0x3060c0);
    first.toplevel.set_title("Same".into());
    app.roundtrip(&mut c).unwrap();
    c.run_for(Duration::from_millis(100));
    let said = |c: &mut Compositor| -> Vec<String> {
        c.wm(wm)
            .state
            .log
            .iter()
            .filter(|l| l.contains("CaptureIdentifier"))
            .cloned()
            .collect()
    };
    assert!(said(&mut c).is_empty(), "told before it was asked for");
    c.wm(wm)
        .state
        .manager()
        .enable_features(Capabilities::CaptureIdentifiers);
    c.run_until("the first window's", |c| !said(c).is_empty());
    let second = app.window(&mut c, "second", 0x30c060);
    second.toplevel.set_title("Same".into());
    app.roundtrip(&mut c).unwrap();
    c.run_until("the second window's", |c| said(c).len() == 2);
    c.run_for(Duration::from_millis(100));
    assert_eq!(said(&mut c).len(), 2, "once each: {:?}", said(&mut c));

    let mut bar = TestClient::connect(&mut c);
    let _list: ExtForeignToplevelListV1 = bar.bind(1);
    bar.roundtrip(&mut c).unwrap();
    bar.pump_until(&mut c, "both listed", |s, _| {
        s.log
            .iter()
            .filter(|l| l.starts_with("ext-identifier "))
            .count()
            == 2
    });
    let listed: Vec<String> = bar.state.with_prefix("ext-identifier ");
    for line in said(&mut c) {
        assert!(
            listed
                .iter()
                .any(|l| line.contains(&format!("\"{}\"", &l["ext-identifier ".len()..]))),
            "{line} is not one of {listed:?}"
        );
    }
    // Two windows of the same title: two identifiers.
    assert_ne!(listed[0], listed[1]);
}

/// A window manager that enabled `toplevel_management` hears what a
/// taskbar asks as `taskbar_request`, close included (the window is not
/// asked by limen then).
#[test]
fn an_enabled_window_manager_hears_taskbar_requests_as_such() {
    let mut c = Compositor::start("taskbar-requests");
    let wm = place_all(&mut c, &[]);
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    c.wm(wm)
        .state
        .manager()
        .enable_features(Capabilities::ToplevelManagement);
    let mut app = TestClient::connect(&mut c);
    let window = app.window(&mut c, "asked", 0x3060c0);
    window.toplevel.set_title("Asked".into());
    app.roundtrip(&mut c).unwrap();
    let mut bar = TestClient::connect(&mut c);
    let outputs = bar.bind_outputs();
    let _manager: ZwlrForeignToplevelManagerV1 = bar.bind(3);
    bar.pump_until(&mut c, "the window listed", |s, _| {
        s.log.iter().any(|l| l.ends_with(" title Asked"))
    });
    let handle = handle_titled(&bar, "Asked");
    let mark = c.wm(wm).state.log.len();
    let seat: wayland_client::protocol::wl_seat::WlSeat = bar.bind(9);
    handle.activate(&seat);
    handle.set_minimized();
    handle.unset_minimized();
    handle.set_maximized();
    handle.set_fullscreen(Some(&outputs[0].1));
    handle.close();
    bar.roundtrip(&mut c).unwrap();
    c.run_until("the requests", |c| {
        c.wm(wm).state.log[mark..]
            .iter()
            .filter(|l| l.contains("TaskbarRequest"))
            .count()
            == 6
    });
    let asked: Vec<String> = c.wm(wm).state.log[mark..]
        .iter()
        .filter(|l| l.contains("TaskbarRequest"))
        .cloned()
        .collect();
    for (i, what) in [
        "Activate",
        "Minimize",
        "Unminimize",
        "Maximize",
        "Fullscreen",
        "Close",
    ]
    .iter()
    .enumerate()
    {
        assert!(asked[i].contains(what), "{asked:?}");
    }
    assert!(asked[4].contains("output: Some"), "{asked:?}");
    assert!(
        !asked.iter().any(|l| l.contains("ActivationRequested")),
        "{asked:?}"
    );
    app.roundtrip(&mut c).unwrap();
    assert!(
        !app.state.has(&format!("close {}", pid(&window.toplevel))),
        "limen closed the window itself"
    );
}

/// Bars see the window manager's workspaces: one group per output, the
/// workspaces in it with id, name, coordinates, state and capabilities, all
/// changes of an update in one `done`; a committed `activate` reaches the
/// window manager's workspace, an `activate` it does not allow does not; a
/// workspace the window manager destroys leaves its group and is removed.
#[test]
fn bars_see_workspaces_and_ask_the_window_manager() {
    let mut c = Compositor::start_with("bar-workspaces", |o| {
        o.outputs = limen::output::spec::parse_list("320x240,320x240").unwrap();
    });
    let wm = c.connect_wm();
    c.run_until("the capabilities", |c| {
        c.wm(wm).state.capabilities.is_some()
    });
    let caps = c.wm(wm).state.capabilities.unwrap();
    assert!(caps & Capabilities::Workspaces.bits() != 0);
    // Two workspaces on the first output: "1" shown, "2" not; "3" on the
    // second without the activate capability.
    let made: std::rc::Rc<std::cell::RefCell<Vec<LimenWorkspaceV1>>> = Default::default();
    let kept = made.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let mut made = kept.borrow_mut();
        if made.is_empty() && wm.outputs.len() == 2 {
            for (i, (name, output, state, caps)) in [("1", 0, 1, 1), ("2", 0, 0, 1), ("3", 1, 1, 0)]
                .into_iter()
                .enumerate()
            {
                let ws = wm.manager().get_workspace(format!("ws-{name}"), qh, Tag);
                ws.set_name(name.into());
                ws.set_coordinates((i as u32).to_ne_bytes().to_vec());
                ws.set_state(
                    limen_protocols::window_management::client::limen_workspace_v1::State::from_bits_truncate(state),
                );
                ws.set_capabilities(
                    limen_protocols::window_management::client::limen_workspace_v1::Capabilities::from_bits_truncate(caps),
                );
                ws.set_output(Some(&wm.outputs[output].object));
                made.push(ws);
            }
        }
    }));
    c.wm(wm).request_update();
    c.run_until("the workspaces made", |_| made.borrow().len() == 3);
    c.run_for(Duration::from_millis(20));

    let mut bar = TestClient::connect(&mut c);
    assert!(bar.has_global("ext_workspace_manager_v1"));
    let _outputs = bar.bind_outputs();
    let manager: ExtWorkspaceManagerV1 = bar.bind(1);
    bar.roundtrip(&mut c).unwrap();
    bar.pump_until(&mut c, "the workspaces", |s, _| {
        s.with_prefix("ws-done").len() == 1 && s.with_prefix("ws-name ").len() == 3
    });
    let log = bar.state.log.clone();
    assert_eq!(
        bar.state
            .with_prefix("group ")
            .iter()
            .filter(|l| l.ends_with(" created"))
            .count(),
        2,
        "{log:?}"
    );
    assert_eq!(bar.state.with_prefix("group-output ").len(), 2, "{log:?}");
    assert_eq!(
        bar.state.with_prefix("group-workspace-enter ").len(),
        3,
        "{log:?}"
    );
    assert!(bar.state.has("ws-id ws-1"), "{log:?}");
    assert!(
        bar.state
            .with_prefix("ws-state ")
            .iter()
            .any(|l| l.ends_with(" 1")),
        "{log:?}"
    );

    let handle = |name: &str| {
        let line = bar
            .state
            .log
            .iter()
            .find(|l| l.starts_with("ws-name ") && l.ends_with(&format!(" {name}")))
            .cloned()
            .unwrap();
        let id: u32 = line.split(' ').nth(1).unwrap().parse().unwrap();
        EXT_WORKSPACES.with(|w| w.borrow().iter().find(|w| pid(*w) == id).cloned().unwrap())
    };
    let two = handle("2");
    let three = handle("3");

    // Activate "2" and "3" (not allowed), then commit.
    let mark = c.wm(wm).state.log.len();
    two.activate();
    three.activate();
    manager.commit();
    bar.roundtrip(&mut c).unwrap();
    c.run_until("the request", |c| {
        c.wm(wm).state.log[mark..]
            .iter()
            .any(|l| l.contains("ActivateRequested"))
    });
    let asked: Vec<String> = c.wm(wm).state.log[mark..]
        .iter()
        .filter(|l| l.starts_with("workspace "))
        .cloned()
        .collect();
    let id_two = pid(&made.borrow()[1]);
    assert_eq!(asked, [format!("workspace {id_two} ActivateRequested")]);

    // The window manager shows "2" and drops "1": one batch.
    let done_before = bar.state.with_prefix("ws-done").len();
    let kept = made.clone();
    c.wm(wm).state.policy = Some(Box::new(move |_, _| {
        let made = kept.borrow();
        if made[0].is_alive() {
            made[1].set_state(
                limen_protocols::window_management::client::limen_workspace_v1::State::Active,
            );
            made[0].destroy();
        }
    }));
    c.wm(wm).request_update();
    bar.pump_until(&mut c, "the next batch", |s, _| {
        s.with_prefix("ws-done").len() > done_before
    });
    let one = pid(&EXT_WORKSPACES.with(|w| w.borrow()[0].clone()));
    assert!(
        bar.state.has(&format!("group-workspace-leave {one}")),
        "{:?}",
        bar.state.log
    );
    assert!(
        bar.state.has(&format!("ws-removed {one}")),
        "{:?}",
        bar.state.log
    );
    assert_eq!(bar.state.with_prefix("ws-done").len(), done_before + 1);
}

/// A window manager that asks for output details hears each output's
/// transform, modes and current mode; one that does not hears none.
#[test]
fn output_details_come_once_asked() {
    let mut c = Compositor::start_with("output-details", |o| {
        o.outputs = limen::output::spec::parse_list("640x480").unwrap();
    });
    let wm = c.connect_wm();
    c.run_for(Duration::from_millis(20));
    assert!(
        !c.wm(wm).state.log.iter().any(|l| l.contains("Transform")),
        "details before they were asked for"
    );
    c.wm(wm)
        .state
        .manager()
        .enable_features(Capabilities::OutputDetails);
    c.wm(wm).request_update();
    c.run_until("the details", |c| {
        c.wm(wm)
            .state
            .log
            .iter()
            .any(|l| l.contains("Mode { width"))
    });
    let log = c.wm(wm).state.log.clone();
    assert!(
        log.iter().any(|l| l.contains("Transform { transform: 0 }")),
        "{log:?}"
    );
    assert!(
        log.iter()
            .any(|l| l.contains("Mode { width: 640, height: 480")),
        "{log:?}"
    );
    assert!(log.iter().any(|l| l.contains("Modes { modes:")), "{log:?}");
}

/// A pointer watch hears the outputs and the position at once, then moves,
/// at most one position per frame period (the latest), nothing while the
/// pointer rests, and none at all without a watch.
#[test]
fn pointer_watches_hear_moves_and_nothing_else() {
    let mut c = Compositor::start_with("pointer-watch", |o| {
        o.outputs = limen::output::spec::parse_list("320x240,320x240").unwrap();
    });
    c.settle();
    // No watch: nothing is counted as sent.
    c.state.pointer_to(10.0, 10.0);
    c.run_for(Duration::from_millis(30));
    assert_eq!(c.state.pointer_position.sent, 0);

    let mut client = TestClient::connect(&mut c);
    assert!(client.has_global("limen_pointer_position_manager_v1"));
    let manager: LimenPointerPositionManagerV1 = client.bind(1);
    let _watch = manager.get_watch(&client.qh, ());
    client.roundtrip(&mut c).unwrap();
    assert_eq!(
        client.state.with_prefix("pp-output "),
        [
            "pp-output HEADLESS-1 0 0 320 240",
            "pp-output HEADLESS-2 320 0 320 240"
        ]
    );
    assert!(
        client.state.has("pp-position 10 10 HEADLESS-1 10 10"),
        "{:?}",
        client.state.log
    );

    // Many moves at once: at most one more now, the latest at the latest
    // when the period ends.
    let before = client.state.with_prefix("pp-position").len();
    for x in 0..20 {
        c.state.pointer_to(330.0 + f64::from(x), 20.0);
        c.dispatch(Duration::ZERO);
    }
    client.pump_until(&mut c, "the latest position", |s, _| {
        s.has("pp-position 349 20 HEADLESS-2 29 20")
    });
    let sent = client.state.with_prefix("pp-position").len() - before;
    assert!(
        sent <= 3,
        "{sent} positions for one frame's moves: {:?}",
        client.state.log
    );

    // Resting: nothing more.
    let before = client.state.with_prefix("pp-position").len();
    c.run_for(Duration::from_millis(60));
    client.roundtrip(&mut c).unwrap();
    assert_eq!(client.state.with_prefix("pp-position").len(), before);
}

/// Sandboxed clients see none of these globals.
#[test]
fn sandboxed_clients_see_no_taskbar_globals() {
    let mut c = Compositor::start_fallback("taskbars-sandbox");
    let mut ordinary = TestClient::connect(&mut c);
    let (app, close) = sandboxed_client(&mut c, &mut ordinary);
    for global in [
        "zwlr_foreign_toplevel_manager_v1",
        "ext_workspace_manager_v1",
        "limen_pointer_position_manager_v1",
        "limen_screen_colour_manager_v1",
    ] {
        assert!(
            ordinary.has_global(global),
            "an ordinary client lacks {global}"
        );
        assert!(!app.has_global(global), "a sandboxed client sees {global}");
    }
    drop(close);
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            state.log.push(format!("wlr {} new", pid(&toplevel)));
            WLR_HANDLES.with(|h| h.borrow_mut().push(toplevel));
        }
    }

    wayland_client::event_created_child!(ClientState, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        let id = pid(handle);
        let line = match event {
            Event::Title { title } => format!("title {title}"),
            Event::AppId { app_id } => format!("app_id {app_id}"),
            Event::OutputEnter { output } => format!("enter {}", pid(&output)),
            Event::OutputLeave { output } => format!("leave {}", pid(&output)),
            Event::State { state: s } => {
                let values: Vec<u32> = s
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32::from_ne_bytes(*b))
                    .collect();
                format!("state {values:?}")
            }
            Event::Done => "done".into(),
            Event::Closed => "closed".into(),
            Event::Parent { parent } => format!("parent {:?}", parent.map(|p| pid(&p))),
            _ => return,
        };
        state.log.push(format!("wlr {id} {line}"));
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for ClientState {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    wayland_client::event_created_child!(ClientState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                state.log.push(format!("ext-title {title}"));
            }
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                state.log.push(format!("ext-identifier {identifier}"));
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_manager_v1::Event;
        match event {
            Event::WorkspaceGroup { workspace_group } => {
                state
                    .log
                    .push(format!("group {} created", pid(&workspace_group)));
            }
            Event::Workspace { workspace } => {
                state.log.push(format!("ws {} created", pid(&workspace)));
                EXT_WORKSPACES.with(|w| w.borrow_mut().push(workspace));
            }
            Event::Done => state.log.push("ws-done".into()),
            Event::Finished => state.log.push("ws-finished".into()),
            _ => {}
        }
    }

    wayland_client::event_created_child!(ClientState, ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
    ]);
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        group: &ExtWorkspaceGroupHandleV1,
        event: ext_workspace_group_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_group_handle_v1::Event;
        let line = match event {
            Event::OutputEnter { output } => {
                format!("group-output {} {}", pid(group), pid(&output))
            }
            Event::WorkspaceEnter { workspace } => {
                format!("group-workspace-enter {}", pid(&workspace))
            }
            Event::WorkspaceLeave { workspace } => {
                format!("group-workspace-leave {}", pid(&workspace))
            }
            Event::Removed => format!("group-removed {}", pid(group)),
            _ => return,
        };
        state.log.push(line);
    }
}

impl Dispatch<ExtWorkspaceHandleV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        ws: &ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_handle_v1::Event;
        let id = pid(ws);
        let line = match event {
            Event::Id { id } => format!("ws-id {id}"),
            Event::Name { name } => format!("ws-name {id} {name}"),
            Event::Coordinates { coordinates } => format!("ws-coordinates {id} {coordinates:?}"),
            Event::State { state: s } => {
                let bits = match s {
                    WEnum::Value(v) => v.bits(),
                    WEnum::Unknown(v) => v,
                };
                format!("ws-state {id} {bits}")
            }
            Event::Capabilities { capabilities } => {
                format!("ws-capabilities {id} {capabilities:?}")
            }
            Event::Removed => format!("ws-removed {id}"),
            _ => return,
        };
        state.log.push(line);
    }
}

impl Dispatch<LimenPointerPositionManagerV1, ()> for ClientState {
    fn event(
        _: &mut Self,
        _: &LimenPointerPositionManagerV1,
        _: limen_protocols::pointer_position::client::limen_pointer_position_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<LimenPointerWatchV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &LimenPointerWatchV1,
        event: limen_pointer_watch_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use limen_pointer_watch_v1::Event;
        let line = match event {
            Event::Output {
                name,
                x,
                y,
                width,
                height,
            } => format!("pp-output {name} {x} {y} {width} {height}"),
            Event::OutputsDone => "pp-outputs-done".into(),
            Event::Position {
                x,
                y,
                output,
                output_x,
                output_y,
            } => format!("pp-position {x} {y} {output} {output_x} {output_y}"),
            _ => return,
        };
        state.log.push(line);
    }
}
