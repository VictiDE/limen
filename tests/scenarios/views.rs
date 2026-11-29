//! Views (`limen_window_v1.get_view`): a window's content shown a second
//! time through a node of its own, as a switcher thumbnail inside a shell
//! surface's card. Pictures go to `target/scenarios/`.

use std::{cell::RefCell, rc::Rc};

use limen::scene::tree::Owner;
use limen_protocols::window_management::client::limen_view_v1::{self, LimenViewV1};
use smithay::utils::Point;
use wayland_client::{Connection, Dispatch, QueueHandle};

use crate::{
    harness::{Compositor, assert_pixel},
    support::wm::{Property, Tag, WmState},
};

const CARD: [u8; 3] = [40, 40, 60];

/// The objects the test window manager keeps.
#[derive(Default)]
struct Objects {
    keep: Vec<Box<dyn std::any::Any>>,
    window_node: Option<limen_protocols::window_management::client::limen_node_v1::LimenNodeV1>,
    view_node: Option<limen_protocols::window_management::client::limen_node_v1::LimenNodeV1>,
    view: Option<LimenViewV1>,
}

/// A window with the stripes pattern, and a card (a shell surface) with a
/// view of it at half size, clipped with round corners, stacked above the
/// card: the view shows the window's pixels scaled into its box, keeps
/// showing them live while the window's own node is hidden (a minimized
/// window's thumbnail), and never takes the pointer.
#[test]
fn a_view_shows_a_window_a_second_time() {
    let mut c = Compositor::start("views");
    let wm = c.connect_wm();
    let objects = Rc::new(RefCell::new(Objects::default()));
    let made = objects.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("src", qh, (40, 40, 400, 300));
        let Some(index) = wm.window_index("src") else {
            return;
        };
        let mut objects = made.borrow_mut();
        if objects.window_node.is_some() || wm.windows[index].dimensions.is_none() {
            return;
        }
        objects.window_node = Some(wm.node(index, qh));
        // The card.
        let (surface, buffer) = wm.solid_surface(qh, (400, 260), CARD);
        let shell = wm.manager().get_shell_surface(&surface, qh, Tag);
        let shell_node = shell.get_node(qh, Tag);
        shell_node.set_motion_instant(Property::all());
        shell_node.set_position(600, 100);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 400, 260);
        surface.commit();
        // The thumbnail: 200 x 150 at (20, 20) of the card, above it.
        let view = wm.windows[index].object.get_view(qh, Tag);
        let node = view.get_node(qh, Tag);
        node.set_motion_instant(Property::all());
        node.set_position(620, 120);
        node.set_size(200, 150);
        node.set_clip(0, 0, 200, 150, 12.0, 12.0, 12.0, 12.0);
        node.place_above(&shell_node);
        objects.view_node = Some(node);
        objects.view = Some(view.clone());
        objects
            .keep
            .push(Box::new((surface, buffer, shell, shell_node, view)));
    }));
    c.spawn_client(&["--window", "src=ffffff", "--pattern", "stripes"]);
    c.wait_for_windows(&["src"]);
    c.run_until("the view", |c| {
        c.state
            .scene
            .visible_surfaces()
            .iter()
            .any(|s| matches!(s.owner, Owner::View(_)))
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "thumbnail");

    // The window itself, and the view at half size: blocks of 100 px in
    // the window are 50 px in the view, its bottom half from y 120 + 75.
    assert_pixel(&frame, 40 + 50, 40 + 225, [255, 0, 0], 0);
    for (i, colour) in [[255, 0, 0], [0, 255, 0], [0, 0, 255], [255, 255, 0]]
        .into_iter()
        .enumerate()
    {
        assert_pixel(&frame, 620 + 25 + 50 * i as u32, 120 + 112, colour, 1);
    }
    // Stripes of 8 px are 4 px in the view: black at 636..640, white at
    // 640..644 (sampled in the middle of a stripe).
    assert_pixel(&frame, 638, 120 + 30, [0, 0, 0], 8);
    assert_pixel(&frame, 642, 120 + 30, [255, 255, 255], 8);
    // The clip's round corner (12 px, in box coordinates) lets the card
    // show; beyond the view's box, the card.
    assert_pixel(&frame, 621, 121, CARD, 2);
    assert_pixel(&frame, 900, 300, CARD, 0);

    // The view never takes the pointer: the card is under it.
    let under = c.state.scene.surface_under(Point::from((700.0, 200.0)));
    assert!(
        matches!(under.as_ref().map(|(s, _)| s.owner), Some(Owner::Shell(_))),
        "{:?}",
        under.map(|(s, _)| s.owner)
    );

    // The window's own node hidden: the view still shows it.
    let hide = objects.clone();
    c.wm(wm).state.policy = Some(Box::new(move |_, _| {
        if let Some(node) = hide.borrow().window_node.as_ref() {
            node.hide();
        }
    }));
    c.wm(wm).request_update();
    c.run_until("the window hidden", |c| {
        c.state.scene.toplevels().all(|n| n.props.hidden)
    });
    c.settle();
    let frame = c.frame();
    c.save(&frame, "thumbnail-of-hidden");
    assert_ne!(
        frame.pixel(40 + 50, 40 + 225)[..3],
        [255, 0, 0],
        "the window is still drawn"
    );
    assert_pixel(&frame, 620 + 25, 120 + 112, [255, 0, 0], 1);

    // Destroying the view takes it away.
    let gone = objects.clone();
    c.wm(wm).state.policy = Some(Box::new(move |_, _| {
        let mut objects = gone.borrow_mut();
        if let Some(node) = objects.view_node.take() {
            node.destroy();
        }
        if let Some(view) = objects.view.take() {
            view.destroy();
        }
        objects.keep.clear();
    }));
    c.wm(wm).request_update();
    c.run_until("the view gone", |c| {
        !c.state
            .scene
            .visible_surfaces()
            .iter()
            .any(|s| matches!(s.owner, Owner::View(_)))
    });
    assert!(c.wm(wm).conn.protocol_error().is_none());
}

/// A second node for a view while it has one is `node_exists`.
#[test]
fn a_view_has_one_node() {
    let mut c = Compositor::start("views-node-exists");
    let wm = c.connect_wm();
    let keep: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::new(RefCell::new(Vec::new()));
    let made = keep.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("src", qh, (40, 40, 200, 100));
        let Some(index) = wm.window_index("src") else {
            return;
        };
        if !made.borrow().is_empty() {
            return;
        }
        let view = wm.windows[index].object.get_view(qh, Tag);
        let first = view.get_node(qh, Tag);
        let second = view.get_node(qh, Tag);
        made.borrow_mut().push(Box::new((view, first, second)));
    }));
    c.spawn_client(&["--window", "src=ff0000"]);
    c.run_until("the protocol error", |c| {
        c.wm(wm).conn.protocol_error().is_some()
    });
    let error = c.wm(wm).conn.protocol_error().unwrap();
    assert_eq!(error.object_interface, "limen_view_v1");
    assert_eq!(error.code, limen_view_v1::Error::NodeExists as u32);
}

impl Dispatch<LimenViewV1, Tag> for WmState {
    fn event(
        _: &mut Self,
        _: &LimenViewV1,
        _: limen_view_v1::Event,
        _: &Tag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
