//! Which proposal a committed size answers (`limen_window_v1.dimensions`'s
//! serial, the sixth revision): a client that acknowledges an older
//! configure answers the older proposal, one that resizes itself answers
//! none (0), an answer of the same size to a newer proposal is reported
//! without holding the buffer, a proposal that changes nothing stands for
//! the configure the window has not acknowledged yet, and a new window
//! manager hears 0 for what an earlier one proposed.

use std::{cell::RefCell, rc::Rc};

use wayland_client::Proxy;

use crate::{
    client::{TestClient, Window},
    harness::Compositor,
};

/// Commits a buffer of `size` on `window`.
fn commit(c: &mut Compositor, client: &mut TestClient, window: &Window, size: (i32, i32)) {
    let buffer = client.solid(size.0, size.1, 0x406080);
    window.surface.attach(Some(&buffer), 0, 0);
    window.surface.damage_buffer(0, 0, size.0, size.1);
    window.surface.commit();
    client.roundtrip(c).unwrap();
}

/// The dimensions events window 0 of window manager `wm` got.
fn told(c: &mut Compositor, wm: usize) -> Vec<(i32, i32, u32)> {
    c.wm(wm).state.windows[0].dimension_events.clone()
}

/// Waits until window 0 of `wm` was told `want` last.
fn wait_told(c: &mut Compositor, wm: usize, want: (i32, i32, u32)) {
    c.run_until("the dimensions", |c| {
        c.wm(wm)
            .state
            .windows
            .first()
            .and_then(|w| w.dimension_events.last())
            == Some(&want)
    });
}

#[test]
fn dimensions_say_which_proposal_a_size_answers() {
    let mut c = Compositor::start("proposals");
    let wm = c.connect_wm();
    // Proposals the test asks for, made in the next update.
    let queue: Rc<RefCell<Vec<(i32, i32)>>> = Rc::default();
    let asked = queue.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        if wm.windows.is_empty() {
            return;
        }
        if wm.windows[0].node.is_none() {
            let node = wm.node(0, qh);
            node.set_position(100, 100);
            wm.propose(0, 300, 200);
        }
        for (w, h) in asked.borrow_mut().drain(..) {
            wm.propose(0, w, h);
        }
    }));
    let propose = |c: &mut Compositor, size: (i32, i32)| {
        queue.borrow_mut().push(size);
        c.wm(wm).request_update();
        c.run_until("the proposal", |c| {
            queue.borrow().is_empty() && !c.wm(wm).state.in_update
        });
        c.wm(wm).state.last_proposal
    };

    // The first configure carries proposal 1; the window answers it.
    let mut client = TestClient::connect(&mut c);
    let window = client.toplevel(&mut c, "w");
    assert_eq!(client.configured_size(&window.toplevel), (300, 200));
    commit(&mut c, &mut client, &window, (300, 200));
    wait_told(&mut c, wm, (300, 200, 1));

    // Two proposals go out before a slow window answers either.
    let id = window.xdg.id();
    let configure_of = |c: &mut Compositor, client: &mut TestClient, size: (i32, i32)| {
        client.pump_until(c, "the configure", |s, _| {
            s.configure.get(&window.toplevel.id()).map(|v| (v[0], v[1])) == Some(size)
                && s.to_ack.contains_key(&id)
        });
        client.state.to_ack.remove(&id).unwrap()
    };
    assert_eq!(propose(&mut c, (500, 400)), 2);
    let second = configure_of(&mut c, &mut client, (500, 400));
    assert_eq!(propose(&mut c, (800, 600)), 3);
    let third = configure_of(&mut c, &mut client, (800, 600));
    // It answers the older one: a late answer, serial 2.
    window.xdg.ack_configure(second);
    commit(&mut c, &mut client, &window, (500, 400));
    wait_told(&mut c, wm, (500, 400, 2));
    // Then the newest, rounded to its cells: serial 3 with its own size.
    window.xdg.ack_configure(third);
    commit(&mut c, &mut client, &window, (790, 600));
    wait_told(&mut c, wm, (790, 600, 3));
    // A size of its own, nothing acknowledged: 0.
    commit(&mut c, &mut client, &window, (700, 500));
    wait_told(&mut c, wm, (700, 500, 0));

    // A proposal it cannot take: it answers with the size it has. Reported,
    // and the buffer is not held.
    assert_eq!(propose(&mut c, (640, 480)), 4);
    let fourth = configure_of(&mut c, &mut client, (640, 480));
    window.xdg.ack_configure(fourth);
    c.wm(wm).state.auto_finish = false;
    commit(&mut c, &mut client, &window, (700, 500));
    c.run_until("the update that reports it", |c| c.wm(wm).state.in_update);
    assert_eq!(c.state.wm.held(), 0, "a commit of the same size was held");
    assert_eq!(told(&mut c, wm).last(), Some(&(700, 500, 4)));
    c.wm(wm).finish_update();
    c.wm(wm).state.auto_finish = true;
    // The same commit again tells nothing new.
    let before = told(&mut c, wm).len();
    commit(&mut c, &mut client, &window, (700, 500));
    c.settle();
    assert_eq!(told(&mut c, wm).len(), before);

    // Proposed twice before the window acknowledges: the second changes
    // nothing it was told, so it stands for the first one's configure.
    assert_eq!(propose(&mut c, (600, 400)), 5);
    let fifth = configure_of(&mut c, &mut client, (600, 400));
    assert_eq!(propose(&mut c, (600, 400)), 6);
    client.roundtrip(&mut c).unwrap();
    assert!(
        !client.state.to_ack.contains_key(&id),
        "a configure for nothing new"
    );
    window.xdg.ack_configure(fifth);
    commit(&mut c, &mut client, &window, (600, 400));
    wait_told(&mut c, wm, (600, 400, 6));

    // A new window manager: what the earlier one proposed counts as none.
    c.disconnect_wm(wm);
    c.settle();
    let second_wm = c.connect_wm();
    c.run_until("the window announced", |c| {
        c.wm(second_wm)
            .state
            .windows
            .first()
            .is_some_and(|w| !w.dimension_events.is_empty())
    });
    assert_eq!(told(&mut c, second_wm), [(600, 400, 0)]);
}
