//! Showcase pictures for people to judge the glass by: a colourful
//! wallpaper at 1920x1080 with panels of different materials, glass on
//! glass, and the same scene in high contrast. They go to
//! `target/showcase/`; the test only checks that they were made.

use std::path::PathBuf;

use crate::{SceneWindow, glass_scene, rect};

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
