//! Showcase pictures for people to judge the glass by: a colourful
//! wallpaper at 1920x1080 with panels of different materials, glass on
//! glass, and the same scene in high contrast; and a desktop placed by a
//! window manager: a glass bar over two windows, one with a glass frame.
//! They go to `target/showcase/`; the tests only check that they were made
//! and that the glass on glass took its captures.

use std::{cell::RefCell, path::PathBuf, rc::Rc};

use limen_protocols::window_management::client::limen_decoration_v1;

use crate::{
    SceneWindow, glass_scene,
    harness::Compositor,
    rect,
    support::wm::{Glass, Tag},
};

const SIZE: (u32, u32) = (1920, 1080);

/// The panels: (what they show, material).
pub const PANELS: &[(&str, &str)] = &[
    (
        "bar: blur, faint white tint, rim",
        "rect=0,0,1920,46;radius=0,0,18,18;blur=22;tint=ffffff,0.10;rim=0.45,1.5",
    ),
    (
        "card: blur with refraction and rim",
        "rect=140,120,600,360;radius=30;blur=22;refraction=16,30;tint=ffffff,0.06;rim=0.6,1.5",
    ),
    (
        "round clear lens over the checkerboard",
        "rect=860,200,240,240;radius=120;refraction=30,80;rim=0.8,2",
    ),
    (
        "frosted panel",
        "rect=1240,90,460,300;radius=26;blur=10;frost=0.85;tint=ffffff,0.16;rim=0.4,1.2",
    ),
    (
        "clear pill lens over the text",
        "rect=260,880,440,120;radius=60;refraction=22,48;rim=0.7,1.5",
    ),
    (
        "dark smoked glass over the stripes",
        "rect=60,560,520,260;radius=22;blur=30;tint=000000,0.45;refraction=8,18;rim=0.3,1",
    ),
    (
        "blue tinted glass over the grid",
        "rect=1180,560,420,380;radius=34;blur=14;tint=4a6cff,0.28;refraction=10,22;rim=0.5,1.5",
    ),
    (
        "nearly clear slab over the grid",
        "rect=1640,600,220,400;radius=40;blur=1;refraction=20,44;rim=0.6,1.5",
    ),
];

/// A small glass popup over the card: glass on glass.
pub const POPUP: &str =
    "rect=0,0,380,210;radius=24;blur=12;refraction=12,26;tint=ffffff,0.10;rim=0.65,1.5";

fn showcase_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/showcase")
}

fn windows() -> Vec<SceneWindow<'static>> {
    let materials: Vec<&str> = PANELS.iter().map(|(_, m)| *m).collect();
    vec![
        SceneWindow::backdrop("showcase", SIZE),
        SceneWindow::glass("panels", rect(0, 0, 1920, 1080), &materials),
        SceneWindow::glass("popup", rect(520, 330, 380, 210), &[POPUP]),
    ]
}

#[test]
fn showcase_pictures() {
    let dir = showcase_dir();

    let mut compositor = glass_scene("showcase", SIZE, |_| {}, &windows());
    let frame = compositor.frame();
    let path = dir.join("glass.png");
    frame.save_png(&path).expect("saving the showcase");
    eprintln!("showcase: {}", path.display());
    // Glass on glass: the popup needs a capture of its own.
    assert!(compositor.state.renderer.material_stats().captures >= 2);

    // The backdrop alone, for comparison.
    compositor.state.set_high_contrast(false);
    let empty = glass_scene(
        "showcase-backdrop",
        SIZE,
        |_| {},
        &[SceneWindow::backdrop("showcase", SIZE)],
    );
    empty
        .frame()
        .save_png(&dir.join("backdrop.png"))
        .expect("saving the backdrop");

    compositor.state.set_high_contrast(true);
    compositor.settle();
    compositor
        .frame()
        .save_png(&dir.join("glass-high-contrast.png"))
        .expect("saving the high-contrast showcase");
}

/// The desktop: a showcase wallpaper on a background layer, a glass bar on
/// the top layer, an editor window (translucent, so its glass frame shows
/// through it) with a glass frame decoration whose title area slides under
/// the bar, and an opaque terminal over the editor's corner. Placed by the
/// test window manager, which also draws the frame.
#[test]
fn desktop_showcase() {
    let mut c = Compositor::start_with("showcase-desktop", |o| o.size = SIZE);
    let wm = c.connect_wm();
    let kept: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::new(RefCell::new(Vec::new()));
    let policy_kept = kept.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        wm.place("editor", qh, (200, 64, 1000, 640));
        wm.place("terminal", qh, (1060, 380, 720, 500));
        let Some(index) = wm.window_index("editor") else {
            return;
        };
        if !policy_kept.borrow().is_empty() {
            return;
        }
        // The frame: 14 px at the sides and bottom, a 40 px title area.
        let (w, h) = (1000 + 28, 640 + 54);
        let surface = wm.compositor.as_ref().unwrap().create_surface(qh, Tag);
        let decoration = wm.windows[index].object.get_decoration(
            &surface,
            limen_decoration_v1::Placement::Below,
            qh,
            Tag,
        );
        decoration.set_offset(-14, -40);
        let glass = Glass {
            radius: 20.0,
            tint: Some(([255, 255, 255, 255], 0.12)),
            refraction: (10.0, 20.0),
            rim: (0.55, 1.5),
            ..Glass::new((0, 0, w, h), 24.0)
        };
        let objects = wm.glass(qh, &surface, &[glass]);
        let buffer = wm.buffer(qh, (w, h), [0, 0, 0, 0]);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, w, h);
        surface.commit();
        policy_kept
            .borrow_mut()
            .push(Box::new((surface, decoration, objects, buffer)));
    }));
    let client = c.spawn_client(&[
        "--layer",
        "wallpaper=000000",
        "--pattern",
        "showcase",
        "--layer-layer",
        "background",
        "--layer-anchor",
        "top,bottom,left,right",
        "--layer",
        "bar=00000000",
        "--layer-anchor",
        "top,left,right",
        "--layer-size",
        "0x44",
        "--layer-exclusive",
        "44",
        "--material",
        "rect=0,0,1920,44;blur=22;tint=ffffff,0.10;rim=0.45,1.5",
        "--window",
        "editor=b0101828",
        "--window",
        "terminal=1a1f2b",
    ]);
    c.run_until("the bar's glass", |c| {
        c.client(client).has_line("materials bar 1")
    });
    c.wait_for_windows(&["editor", "terminal"]);
    c.run_until("both glasses", |c| {
        c.state.renderer.material_stats().glass_regions >= 2
    });
    // One more frame, to count its captures.
    let before = c.state.renderer.material_stats();
    c.wm(wm).state.policy = Some(Box::new(|wm, qh| {
        wm.place("terminal", qh, (1040, 380, 720, 500));
    }));
    let updates = c.wm(wm).state.updates;
    c.wm(wm).request_update();
    c.run_until("the update", |c| c.wm(wm).state.updates > updates);
    c.settle();
    let after = c.state.renderer.material_stats();
    assert!(after.frames > before.frames);
    // The bar over the frame's title area: a second capture every frame.
    assert_eq!(
        after.captures - before.captures,
        2 * (after.frames - before.frames)
    );

    let path = showcase_dir().join("desktop.png");
    c.frame()
        .save_png(&path)
        .expect("saving the desktop showcase");
    eprintln!("showcase: {}", path.display());
    drop(kept);
}
