//! A pointer that does not move: the surface under it changes by itself (a
//! surface maps or unmaps, a layer surface slides in, a window slides under
//! it) and the surfaces hear of it as if the pointer had moved there
//! (`Limen::repick_pointer`): `enter` with the surface-local point, `leave`,
//! `motion` when the same surface moved under it. Not during a held button;
//! nothing when nothing under the pointer changed; and the window manager
//! hears no pointer motion, so focus follows only a real mouse.

use std::{cell::Cell, rc::Rc, time::Duration};

use limen::backend::TestInput;

use crate::{harness::Compositor, support::wm::Property};

const BTN_LEFT: u32 = 0x110;
const FRAME: Duration = Duration::from_micros(16_667);

fn wait_for_line(c: &mut Compositor, client: usize, line: &str) {
    c.run_until(&format!("the client to print {line:?}"), |c| {
        c.client(client).has_line(line)
    });
}

/// The client's pointer lines (`pointer-…`) from `mark` on.
fn pointer_lines(c: &mut Compositor, client: usize, mark: usize) -> Vec<String> {
    c.client(client).lines()[mark..]
        .iter()
        .filter(|l| l.starts_with("pointer-"))
        .cloned()
        .collect()
}

/// How many pointer positions the window manager was told.
fn positions_told(c: &mut Compositor, wm: usize) -> usize {
    c.wm(wm)
        .state
        .log
        .iter()
        .filter(|l| l.contains("PointerPosition"))
        .count()
}

/// A layer surface mapped under a pointer that is not moving gets `enter`
/// at once, with the point in its own coordinates, and no motion before.
#[test]
fn a_surface_mapped_under_a_still_pointer_is_entered() {
    let mut c = Compositor::start("still-pointer-map");
    c.state.pointer_to(300.0, 20.0);
    c.settle();
    let bar = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
    ]);
    wait_for_line(&mut c, bar, "pointer-enter bar 300 20");
    c.settle();
    assert_eq!(pointer_lines(&mut c, bar, 0), ["pointer-enter bar 300 20"]);
}

/// A surface that goes from under a still pointer hands it to the one
/// below: the window under a bar gets `enter` again when the bar unmaps,
/// and when it goes for good, at the right place.
#[test]
fn an_unmapped_surface_hands_the_pointer_to_the_one_below() {
    let mut c = Compositor::start_fallback("still-pointer-unmap");
    let window = c.spawn_client(&["--window", "below=3060c0"]);
    c.wait_for_windows(&["below"]);
    let g = c.window_geometry("below");
    let (x, y) = (g.loc.x + 50, 100);
    c.state.pointer_to(f64::from(x), f64::from(y));
    let local = format!("pointer-enter below 50 {}", y - g.loc.y);
    wait_for_line(&mut c, window, &local);

    // A tall bar over it, unmapped (a null buffer) a moment after it is
    // drawn, then mapped again by its client.
    let bar = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x200",
        "--layer-layer",
        "overlay",
        "--layer-remap",
        "0.5",
    ]);
    let entered = format!("pointer-enter bar {x} {y}");
    wait_for_line(&mut c, bar, &entered);
    wait_for_line(&mut c, window, "pointer-leave below");
    wait_for_line(&mut c, bar, "layer-unmapped bar");
    c.run_until("the window to have the pointer again", |c| {
        c.client(window)
            .lines()
            .iter()
            .filter(|l| **l == local)
            .count()
            == 2
    });
    // Mapped again: the bar has it again.
    c.run_until("the bar to have the pointer again", |c| {
        c.client(bar)
            .lines()
            .iter()
            .filter(|l| **l == entered)
            .count()
            == 2
    });

    // The bar's client goes: the window, a third time.
    c.client(bar).terminate();
    c.run_until("the window to have the pointer a third time", |c| {
        c.client(window)
            .lines()
            .iter()
            .filter(|l| **l == local)
            .count()
            == 3
    });
    // No motion was made up on the way.
    assert!(
        !pointer_lines(&mut c, window, 0)
            .iter()
            .any(|l| l.starts_with("pointer-motion")),
        "{:?}",
        c.client(window).lines()
    );
}

/// A dock that the window manager slides up from below the screen, step by
/// step, under a pointer held still: entered when its edge reaches the
/// pointer, told the pointer's new place in it as it goes on, left when it
/// slides away. The window manager is told no pointer motion meanwhile.
#[test]
fn a_dock_sliding_under_a_still_pointer() {
    let mut c = Compositor::start("still-pointer-dock");
    let wm = c.connect_wm();
    let y = Rc::new(Cell::new(720));
    let policy_y = y.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, _| {
        if let Some(layer) = wm.layers.first() {
            layer.object.set_position(440, policy_y.get());
        }
    }));
    c.state.pointer_to(640.0, 300.0);
    let dock = c.spawn_client(&[
        "--layer",
        "dock=4060a0",
        "--layer-anchor",
        "bottom",
        "--layer-size",
        "400x60",
    ]);
    wait_for_line(&mut c, dock, "layer-configure dock 400 60");
    let slide = |c: &mut Compositor, to: i32| {
        y.set(to);
        c.wm(wm).request_update();
        c.run_until(&format!("the dock at {to}"), |c| {
            c.state
                .scene
                .layers()
                .next()
                .is_some_and(|l| l.position_override == Some((440, to).into()))
                && !c.wm(wm).state.in_update
                && c.state.frame_done()
        });
    };
    slide(&mut c, 720);
    c.settle();
    let told = positions_told(&mut c, wm);
    let mark = c.client(dock).lines().len();
    for to in [600, 500, 400, 320] {
        slide(&mut c, to);
    }
    c.run_for(Duration::from_millis(50));
    assert_eq!(pointer_lines(&mut c, dock, mark), Vec::<String>::new());
    slide(&mut c, 300);
    wait_for_line(&mut c, dock, "pointer-enter dock 200 0");
    slide(&mut c, 270);
    wait_for_line(&mut c, dock, "pointer-motion dock 200 30");
    slide(&mut c, 250);
    wait_for_line(&mut c, dock, "pointer-motion dock 200 50");
    // And away again.
    slide(&mut c, 300);
    wait_for_line(&mut c, dock, "pointer-motion dock 200 0");
    slide(&mut c, 350);
    wait_for_line(&mut c, dock, "pointer-leave dock");
    c.settle();
    assert_eq!(
        pointer_lines(&mut c, dock, mark),
        [
            "pointer-enter dock 200 0",
            "pointer-motion dock 200 30",
            "pointer-motion dock 200 50",
            "pointer-motion dock 200 0",
            "pointer-leave dock",
        ]
    );
    assert_eq!(
        positions_told(&mut c, wm),
        told,
        "the window manager was told the pointer moved"
    );
}

/// A window the window manager slides with a spring under a still pointer
/// (a scrolling strip): entered in the frame its edge reaches the pointer,
/// then a motion per frame as it slides on, the last at its resting place;
/// the window manager hears of the window under the pointer, never of
/// pointer motion.
#[test]
fn a_window_sliding_under_a_still_pointer() {
    let mut c = Compositor::start_with("still-pointer-spring", |o| {
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    let x = Rc::new(Cell::new(800));
    let policy_x = x.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        let Some(index) = wm.window_index("w") else {
            return;
        };
        let node = wm.node(index, qh);
        node.set_motion_spring(Property::Position, 400.0, 1.0);
        node.set_position(policy_x.get(), 100);
        wm.windows[index].object.propose_size(300, 200);
    }));
    let window = c.spawn_client(&["--window", "w=ff0000"]);
    c.wait_for_windows_shown(&["w"]);
    c.state.pointer_to(250.0, 200.0);
    c.settle();
    let mark = c.client(window).lines().len();
    x.set(0);
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
    // That update told the pointer's move to (250, 200); from now on the
    // pointer does not move.
    let told = positions_told(&mut c, wm);
    let id = c.window_id("w");
    let mut entered_at = None;
    for frame in 0..120 {
        c.step(FRAME);
        let drawn = c
            .state
            .scene
            .drawn_geometry(c.state.scene.node(id).unwrap());
        if entered_at.is_none() && drawn.loc.x <= 250 {
            entered_at = Some((frame, drawn.loc.x));
            let line = format!("pointer-enter w {} 100", 250 - drawn.loc.x);
            wait_for_line(&mut c, window, &line);
        }
    }
    assert!(c.state.frame_is_current(), "still moving");
    let (_, first_x) = entered_at.expect("the window never reached the pointer");
    assert!(first_x > 0, "entered only at rest");
    c.run_for(Duration::from_millis(100));
    let lines = pointer_lines(&mut c, window, mark);
    assert!(lines[0].starts_with("pointer-enter w "), "{lines:?}");
    assert_eq!(
        lines.last().unwrap(),
        "pointer-motion w 250 100",
        "{lines:?}"
    );
    assert!(
        lines[1..]
            .iter()
            .all(|l| l.starts_with("pointer-motion w ")),
        "{lines:?}"
    );
    // One motion per frame that moved it at most.
    assert!(lines.len() <= 120, "{lines:?}");
    assert_eq!(positions_told(&mut c, wm), told);
}

/// While a button is held (an implicit grab) the pointer's surface stays
/// put: a bar mapped under the pointer is entered only once the button is
/// let go.
#[test]
fn nothing_changes_while_a_button_is_held() {
    let mut c = Compositor::start_fallback("still-pointer-held");
    let window = c.spawn_client(&["--window", "below=3060c0"]);
    c.wait_for_windows(&["below"]);
    let g = c.window_geometry("below");
    let (x, y) = (g.loc.x + 50, 100);
    c.state.pointer_to(f64::from(x), f64::from(y));
    c.state.button(BTN_LEFT, true);
    wait_for_line(&mut c, window, "button below 272 pressed");
    let bar = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x200",
        "--layer-layer",
        "overlay",
    ]);
    wait_for_line(&mut c, bar, "layer-configure bar 1280 200");
    c.settle();
    c.run_for(Duration::from_millis(100));
    assert_eq!(pointer_lines(&mut c, bar, 0), Vec::<String>::new());
    assert!(!c.client(window).has_line("pointer-leave below"));
    c.state.button(BTN_LEFT, false);
    wait_for_line(&mut c, window, "button below 272 released");
    wait_for_line(&mut c, bar, &format!("pointer-enter bar {x} {y}"));
    wait_for_line(&mut c, window, "pointer-leave below");
}

/// A window animating far from the pointer changes nothing under it:
/// neither the window under the pointer nor the moving one hears anything.
#[test]
fn motion_away_from_the_pointer_sends_nothing() {
    let mut c = Compositor::start_with("still-pointer-elsewhere", |o| {
        o.manual_clock = true;
        o.refresh_mhz = 1_000_000;
    });
    let wm = c.connect_wm();
    let x = Rc::new(Cell::new(700));
    let policy_x = x.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("still", qh, (0, 0, 300, 300));
        let Some(index) = wm.window_index("moving") else {
            return;
        };
        let node = wm.node(index, qh);
        node.set_motion_spring(Property::Position, 400.0, 1.0);
        node.set_position(policy_x.get(), 400);
        wm.windows[index].object.propose_size(300, 200);
    }));
    let client = c.spawn_client(&["--window", "still=3060c0", "--window", "moving=ff0000"]);
    c.wait_for_windows_shown(&["still", "moving"]);
    c.state.pointer_to(100.0, 100.0);
    // Entered at (0, 0) where the pointer was when it mapped, then moved.
    wait_for_line(&mut c, client, "pointer-motion still 100 100");
    c.settle();
    let mark = c.client(client).lines().len();
    x.set(900);
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| {
        c.wm(wm).state.updates > updates && !c.wm(wm).state.in_update && c.state.frame_done()
    });
    for _ in 0..120 {
        c.step(FRAME);
    }
    assert!(c.state.frame_is_current(), "still moving");
    c.run_for(Duration::from_millis(100));
    assert_eq!(pointer_lines(&mut c, client, mark), Vec::<String>::new());
}

/// Monitors powered off (`output::power`) with the pointer still: a bar
/// that maps under it while they are dark is entered as on a lit screen
/// (hit testing does not depend on power); the motion that wakes them is
/// the pointer's own news, after the re-pick: on the bar a `motion` at the
/// new point and no second `enter`, off it a `leave` and nothing after.
/// No `enter` with a point the pointer has left.
#[test]
fn waking_the_monitors_by_motion_sends_no_stale_enter() {
    let mut c = Compositor::start("still-pointer-power");
    c.state.pointer_to(300.0, 20.0);
    c.settle();
    let output = c.state.scene.outputs()[0].clone();
    c.state.power_off_monitors("a test");
    assert!(!c.state.backend.output_presents(&output));
    let bar = c.spawn_client(&[
        "--layer",
        "bar=00ff00",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x40",
    ]);
    wait_for_line(&mut c, bar, "pointer-enter bar 300 20");
    c.run_for(Duration::from_millis(100));
    assert!(!c.state.backend.output_presents(&output), "woken by a map");

    // Woken by motion on the bar: one motion there, no enter.
    let mark = c.client(bar).lines().len();
    c.state.pointer_to(310.0, 25.0);
    c.settle();
    c.run_for(Duration::from_millis(100));
    assert!(c.state.backend.output_presents(&output));
    assert_eq!(
        pointer_lines(&mut c, bar, mark),
        ["pointer-motion bar 310 25"]
    );

    // Dark again, woken by motion off the bar: it hears it left, and
    // nothing after.
    c.state.power_off_monitors("a test");
    assert!(!c.state.backend.output_presents(&output));
    let mark = c.client(bar).lines().len();
    c.state.pointer_to(310.0, 300.0);
    c.settle();
    c.run_for(Duration::from_millis(100));
    assert!(c.state.backend.output_presents(&output));
    assert_eq!(pointer_lines(&mut c, bar, mark), ["pointer-leave bar"]);
}
