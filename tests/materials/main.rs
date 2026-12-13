//! Materials: the `limen_materials_v1` protocol server and the glass it
//! draws, against the headless compositor and the stub client.
//!
//! Pictures land in `target/scenarios/`; the showcase pictures for people
//! to look at in `target/showcase/`.

// The harness is shared with the scenario tests; not every helper is used
// here.
#![allow(dead_code)]

#[path = "../scenarios/harness.rs"]
mod harness;
#[path = "../scenarios/reference.rs"]
mod reference;
#[path = "../support/mod.rs"]
mod support;
// The watchdog's own test, so that this target is shown to be watched too.
#[path = "../scenarios/watchdog.rs"]
mod watchdog;

mod bench;
mod dmabuf;
mod groups;
mod masks;
mod pictures;
mod protocol;
mod shaders;
mod showcase;
mod tone;
mod window_fx;
mod wm;

use harness::Compositor;
use limen::{Options, render::capture::RgbaImage, render::color::srgb_to_linear};
use smithay::utils::{Logical, Rectangle};

/// A rectangle in output (= logical, scale 1) pixels.
pub fn rect(x: i32, y: i32, w: i32, h: i32) -> Rectangle<i32, Logical> {
    Rectangle::new((x, y).into(), (w, h).into())
}

/// One window of a glass scene: app id, stub-client arguments after
/// `--window APP=COLOR`, and where it goes.
pub struct SceneWindow<'a> {
    pub app_id: &'a str,
    pub colour: &'a str,
    pub args: Vec<String>,
    pub geometry: Rectangle<i32, Logical>,
    /// How many material regions it commits.
    pub regions: usize,
}

impl<'a> SceneWindow<'a> {
    /// A full-output window with a test pattern.
    pub fn backdrop(pattern: &str, size: (u32, u32)) -> Self {
        Self {
            app_id: "backdrop",
            colour: "000000",
            args: vec!["--pattern".into(), pattern.into()],
            geometry: rect(0, 0, size.0 as i32, size.1 as i32),
            regions: 0,
        }
    }

    /// A fully transparent window with material regions.
    pub fn glass(app_id: &'a str, geometry: Rectangle<i32, Logical>, materials: &[&str]) -> Self {
        let mut args = Vec::new();
        for m in materials {
            args.push("--material".to_string());
            args.push(m.to_string());
        }
        Self {
            app_id,
            colour: "00000000",
            args,
            geometry,
            regions: materials.len(),
        }
    }
}

/// Starts a compositor of `size` without a window manager, opens `windows`
/// (bottom to top) in one stub client, puts each where it says, and waits
/// until a frame shows them with their materials. The scenes with a window
/// manager are in `wm.rs`.
pub fn glass_scene(
    name: &str,
    size: (u32, u32),
    configure: impl FnOnce(&mut Options),
    windows: &[SceneWindow<'_>],
) -> Compositor {
    glass_scene_with_client_args(name, size, configure, windows, &[])
}

/// [`glass_scene`], with `client_args` given to the stub client as well
/// (for example `--dmabuf`).
pub fn glass_scene_with_client_args(
    name: &str,
    size: (u32, u32),
    configure: impl FnOnce(&mut Options),
    windows: &[SceneWindow<'_>],
    client_args: &[&str],
) -> Compositor {
    // No window manager here: the test places the windows itself.
    let mut compositor = Compositor::start_with(name, |o| {
        o.size = size;
        o.fallback_placement = true;
        configure(o);
    });
    let mut args: Vec<String> = client_args.iter().map(|a| a.to_string()).collect();
    for w in windows {
        args.push("--window".into());
        args.push(format!("{}={}", w.app_id, w.colour));
        args.extend(w.args.iter().cloned());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let client = compositor.spawn_client(&arg_refs);
    let app_ids: Vec<&str> = windows.iter().map(|w| w.app_id).collect();
    compositor.wait_for_windows(&app_ids);
    for w in windows {
        place(&mut compositor, w.app_id, w.geometry);
    }
    compositor.wait_for_windows(&app_ids);
    for w in windows.iter().filter(|w| w.regions > 0) {
        let line = format!("materials {} {}", w.app_id, w.regions);
        compositor.run_until(&line, |c| c.client(client).has_line(&line));
    }
    compositor.settle();
    compositor
}

/// Moves the window with `app_id` to `geometry`.
pub fn place(compositor: &mut Compositor, app_id: &str, geometry: Rectangle<i32, Logical>) {
    let id = compositor
        .state
        .scene
        .toplevels()
        .find(|n| n.app_id().as_deref() == Some(app_id))
        .unwrap_or_else(|| panic!("no window {app_id}"))
        .id;
    compositor.state.set_window_geometry(id, geometry);
}

/// The pixel at (x, y) in linear light.
pub fn linear(image: &RgbaImage, x: u32, y: u32) -> [f32; 3] {
    let p = image.pixel(x, y);
    [0, 1, 2].map(|i| srgb_to_linear(f32::from(p[i]) / 255.0))
}

/// Linear luminance-free grey value: the mean of the three channels.
pub fn grey(image: &RgbaImage, x: u32, y: u32) -> f32 {
    let [r, g, b] = linear(image, x, y);
    (r + g + b) / 3.0
}

/// Mean of each linear channel over a rectangle.
pub fn mean(image: &RgbaImage, area: Rectangle<i32, Logical>) -> [f32; 3] {
    let mut sum = [0.0f64; 3];
    let mut n = 0.0;
    for y in area.loc.y..area.loc.y + area.size.h {
        for x in area.loc.x..area.loc.x + area.size.w {
            let p = linear(image, x as u32, y as u32);
            for i in 0..3 {
                sum[i] += f64::from(p[i]);
            }
            n += 1.0;
        }
    }
    sum.map(|s| (s / n) as f32)
}

/// Largest minus smallest grey value along a row segment.
pub fn row_contrast(image: &RgbaImage, y: u32, x0: u32, x1: u32) -> f32 {
    let values: Vec<f32> = (x0..x1).map(|x| grey(image, x, y)).collect();
    let max = values.iter().copied().fold(f32::MIN, f32::max);
    let min = values.iter().copied().fold(f32::MAX, f32::min);
    max - min
}
