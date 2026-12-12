//! `limen_screen_colour_manager_v1`: each output's frame as eight by eight
//! average colours for trusted clients. The cells are the frame's own, averaged in
//! linear light; secret windows, protected prompts, layer surfaces that
//! take the keyboard exclusively and glass that reads any of them count as
//! neutral grey; nothing is drawn for a watch and an idle screen is not
//! sampled again; samples come at most ten times a second and the last
//! frame is never missed; nothing is sampled or sent while locked.

use std::{cell::RefCell, rc::Rc, time::Duration};

use limen::render::capture::RgbaImage;
use limen_protocols::{
    screen_colour::client::{
        limen_screen_colour_manager_v1::LimenScreenColourManagerV1,
        limen_screen_colour_watch_v1::{self, LimenScreenColourWatchV1},
    },
    window_management::client::limen_decoration_v1,
};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, protocol::wl_output::WlOutput};
use wayland_protocols::ext::session_lock::v1::client::ext_session_lock_manager_v1::ExtSessionLockManagerV1;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{Anchor, KeyboardInteractivity},
};

use crate::{
    client::{ClientState, TestClient, Window, pid},
    harness::Compositor,
    support::wm::{Glass, Tag},
};

const GRID: usize = 8;

/// The output: 320 x 240, so that a cell is 40 x 30 pixels.
fn start(name: &str) -> Compositor {
    let mut c = Compositor::start_with(name, |o| {
        o.outputs = limen::output::spec::parse_list("320x240").unwrap();
    });
    c.settle();
    c
}

/// Where a window goes: its app id and its rectangle (x, y, width, height).
type Place = (&'static str, (i32, i32, i32, i32));

/// A window manager that puts each window where `places` says (by app
/// id) and marks the windows of `secret` secret.
fn manage(c: &mut Compositor, places: &'static [Place], secret: &'static [&'static str]) -> usize {
    let wm = c.connect_wm();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        for (app_id, rect) in places {
            if wm.window_index(app_id).is_none() {
                continue;
            }
            wm.place(app_id, qh, *rect);
            wm.window(app_id)
                .object
                .set_secret(u32::from(secret.contains(app_id)));
        }
    }));
    wm
}

/// The last cells told for `output`, as R, G, B per cell.
fn cells(client: &TestClient, output: &str) -> Option<Vec<[u8; 3]>> {
    let line = client
        .state
        .with_prefix(&format!("colour {output} "))
        .pop()?;
    let hex = line.rsplit(' ').next().unwrap();
    let bytes: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    Some(bytes.as_chunks::<3>().0.to_vec())
}

fn told(client: &TestClient) -> usize {
    told_in(&client.state)
}

fn told_in(s: &ClientState) -> usize {
    s.log.iter().filter(|l| l.starts_with("colour ")).count()
}

/// Whether the last cells told for `output` start with the cell `hex`.
fn first_cell_is(s: &ClientState, output: &str, hex: &str) -> bool {
    s.log
        .iter()
        .rev()
        .find(|l| l.starts_with(&format!("colour {output} ")))
        .is_some_and(|l| l.rsplit(' ').next().unwrap().starts_with(hex))
}

fn to_linear(v: u8) -> f64 {
    let c = f64::from(v) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn to_srgb(v: f64) -> u8 {
    let e = if v <= 0.003_130_8 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    };
    (e * 255.0).round().clamp(0.0, 255.0) as u8
}

/// The cells `frame` should give with the pixels inside `blank` (x0, y0,
/// x1, y1) counted as sRGB 128.
fn expected(frame: &RgbaImage, blank: &[(u32, u32, u32, u32)]) -> Vec<[u8; 3]> {
    let (w, h) = (frame.width, frame.height);
    let mut out = Vec::new();
    for row in 0..GRID as u32 {
        for col in 0..GRID as u32 {
            let (x0, x1) = (col * w / 8, (col + 1) * w / 8);
            let (y0, y1) = (row * h / 8, (row + 1) * h / 8);
            let mut sum = [0.0f64; 3];
            let mut n = 0.0;
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = frame.pixel(x, y);
                    let hidden = blank
                        .iter()
                        .any(|b| x >= b.0 && y >= b.1 && x < b.2 && y < b.3);
                    for (c, s) in sum.iter_mut().enumerate() {
                        *s += to_linear(if hidden { 128 } else { p[c] });
                    }
                    n += 1.0;
                }
            }
            out.push(sum.map(|s| to_srgb(s / n)));
        }
    }
    out
}

/// Whether two sets of cells agree to within `tolerance` in every channel.
fn close(a: &[[u8; 3]], b: &[[u8; 3]], tolerance: u8) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(a, b)| (0..3).all(|i| a[i].abs_diff(b[i]) <= tolerance))
}

fn watch(client: &mut TestClient, c: &mut Compositor) -> LimenScreenColourWatchV1 {
    let manager: LimenScreenColourManagerV1 = client.bind(1);
    let watch = manager.get_watch(&client.qh, ());
    client.roundtrip(c).unwrap();
    watch
}

fn recolour(
    client: &mut TestClient,
    c: &mut Compositor,
    window: &Window,
    size: (i32, i32),
    rgb: u32,
) {
    let buffer = client.solid(size.0, size.1, rgb);
    window.surface.attach(Some(&buffer), 0, 0);
    window.surface.damage_buffer(0, 0, size.0, size.1);
    window.surface.commit();
    client.roundtrip(c).unwrap();
}

const QUADRANTS: &[Place] = &[
    ("plain", (0, 0, 160, 120)),
    ("keeper", (160, 0, 160, 120)),
    ("pinentry-qt", (0, 120, 160, 120)),
];

/// The cells are the frame averaged in linear light; a window marked
/// secret, a protected prompt (by its app id alone) and a layer surface
/// that takes the keyboard exclusively count as grey, whatever they show;
/// a second watch hears the values at once, without a new sample.
#[test]
fn cells_average_the_frame_with_secret_windows_prompts_and_exclusive_layers_grey() {
    let mut c = start("colour-cells");
    let _wm = manage(&mut c, QUADRANTS, &["keeper"]);
    let mut app = TestClient::connect(&mut c);
    let _plain = app.window(&mut c, "plain", 0xc03030);
    let _secret = app.window(&mut c, "keeper", 0x30c030);
    let _prompt = app.window(&mut c, "pinentry-qt", 0x3030c0);
    // An overlay that takes the keyboard (a shell's own prompt).
    let shell: ZwlrLayerShellV1 = app.bind(4);
    let surface = app.surface();
    let layer =
        shell.get_layer_surface(&surface, None, Layer::Overlay, "prompt".into(), &app.qh, ());
    layer.set_anchor(Anchor::Bottom | Anchor::Right);
    layer.set_size(160, 120);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    let key = format!("layer-configure {}", pid(&layer));
    app.pump_until(&mut c, "the layer's configure", |s, _| {
        s.values.contains_key(&key)
    });
    layer.ack_configure(app.state.values[&key].parse().unwrap());
    let yellow = app.solid(160, 120, 0xc0c030);
    surface.attach(Some(&yellow), 0, 0);
    surface.commit();
    app.roundtrip(&mut c).unwrap();
    c.settle();
    let frame = c.output_frame("HEADLESS-1");
    let rendered = c.state.stats.rendered;

    let mut bar = TestClient::connect(&mut c);
    let _watch = watch(&mut bar, &mut c);
    bar.pump_until(&mut c, "the first cells", |s, _| {
        s.log
            .iter()
            .any(|l| l.starts_with("colour HEADLESS-1 8x8 "))
    });
    let got = cells(&bar, "HEADLESS-1").unwrap();
    let blank = [(160, 0, 320, 120), (0, 120, 160, 240), (160, 120, 320, 240)];
    let want = expected(&frame, &blank);
    assert!(close(&got, &want, 2), "got {got:?}\nwant {want:?}");
    // The plain window shows; the rest is exactly grey.
    assert_eq!(got[0], [0xc0, 0x30, 0x30]);
    for (i, cell) in got.iter().enumerate() {
        let (row, col) = (i / GRID, i % GRID);
        if row >= 4 || col >= 4 {
            assert_eq!(*cell, [128, 128, 128], "cell {row},{col}");
        }
    }
    assert_eq!(
        c.state.stats.rendered, rendered,
        "a frame was drawn for the watch"
    );
    let samples = c.state.screen_colour.samples;
    assert_eq!(samples, 1);

    // A second watch hears the same at once, from the same sample.
    let mut other = TestClient::connect(&mut c);
    let _second = watch(&mut other, &mut c);
    other.pump_until(&mut c, "the second watch's cells", |s, _| {
        s.log.iter().any(|l| l.starts_with("colour HEADLESS-1 "))
    });
    assert_eq!(cells(&other, "HEADLESS-1").unwrap(), got);
    assert_eq!(c.state.screen_colour.samples, samples);
}

/// The marking is looked at when a sample is taken: a window marked
/// secret after it was drawn is grey from the next frame's sample on, and
/// shows again once unmarked.
#[test]
fn a_window_marked_secret_later_is_grey_from_the_next_sample() {
    let mut c = start("colour-marked-later");
    let wm = manage(&mut c, QUADRANTS, &[]);
    let mut app = TestClient::connect(&mut c);
    let plain = app.window(&mut c, "plain", 0xc03030);
    let _keeper = app.window(&mut c, "keeper", 0x30c030);
    c.settle();
    let mut bar = TestClient::connect(&mut c);
    let _watch = watch(&mut bar, &mut c);
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) > 0);
    assert_eq!(cells(&bar, "HEADLESS-1").unwrap()[7], [0x30, 0xc0, 0x30]);

    c.wm(wm).state.window("keeper").object.set_secret(1);
    let before = told(&bar);
    recolour(&mut app, &mut c, &plain, (160, 120), 0xc04040);
    bar.pump_until(&mut c, "the next cells", |s, _| told_in(s) > before);
    let got = cells(&bar, "HEADLESS-1").unwrap();
    assert_eq!(got[0], [0xc0, 0x40, 0x40]);
    assert_eq!(got[7], [128, 128, 128], "the secret window shows");

    c.wm(wm).state.window("keeper").object.set_secret(0);
    let before = told(&bar);
    recolour(&mut app, &mut c, &plain, (160, 120), 0xc03030);
    bar.pump_until(&mut c, "the cells after unmarking", |s, _| {
        told_in(s) > before
    });
    assert_eq!(cells(&bar, "HEADLESS-1").unwrap()[7], [0x30, 0xc0, 0x30]);
}

/// Glass beside a secret window reads it through its blur: the glass is
/// grey too.
#[test]
fn glass_that_reads_a_secret_window_is_grey() {
    let mut c = start("colour-glass");
    let wm = c.connect_wm();
    // A glass frame around the plain window, reaching to the secret one,
    // made in an update as a window manager makes its decorations.
    let keep: Rc<RefCell<Vec<Box<dyn std::any::Any>>>> = Rc::new(RefCell::new(Vec::new()));
    let kept = keep.clone();
    c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
        for (app_id, rect) in [
            ("plain", (40, 20, 100, 200)),
            ("keeper", (160, 0, 160, 240)),
        ] {
            if wm.window_index(app_id).is_some() {
                wm.place(app_id, qh, rect);
                wm.window(app_id)
                    .object
                    .set_secret(u32::from(app_id == "keeper"));
            }
        }
        let Some(index) = wm.window_index("plain") else {
            return;
        };
        if !kept.borrow().is_empty() || wm.windows[index].dimensions.is_none() {
            return;
        }
        let surface = wm.compositor.as_ref().unwrap().create_surface(qh, Tag);
        let decoration = wm.windows[index].object.get_decoration(
            &surface,
            limen_decoration_v1::Placement::Below,
            qh,
            Tag,
        );
        decoration.set_offset(-20, -20);
        let glass = wm.glass(qh, &surface, &[Glass::new((0, 0, 140, 240), 8.0)]);
        let buffer = wm.buffer(qh, (140, 240), [0, 0, 0, 0]);
        surface.attach(Some(&buffer), 0, 0);
        surface.damage_buffer(0, 0, 140, 240);
        surface.commit();
        let mut k = kept.borrow_mut();
        k.push(Box::new(surface));
        k.push(Box::new(decoration));
        k.push(Box::new(glass));
        k.push(Box::new(buffer));
    }));
    let mut app = TestClient::connect(&mut c);
    let _plain = app.window(&mut c, "plain", 0xc03030);
    let _keeper = app.window(&mut c, "keeper", 0xf0f0f0);
    c.run_until("the glass frame", |_| !keep.borrow().is_empty());
    c.run_for(Duration::from_millis(50));
    c.settle();

    let mut bar = TestClient::connect(&mut c);
    let _watch = watch(&mut bar, &mut c);
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) > 0);
    let got = cells(&bar, "HEADLESS-1").unwrap();
    for row in 0..GRID {
        // Column 3 (x 120 to 160): glass and the plain window; 4 on: the
        // secret window.
        for col in 3..GRID {
            assert_eq!(got[row * GRID + col], [128, 128, 128], "cell {row},{col}");
        }
    }
}

/// Nothing is drawn for a watch, and an idle screen is not sampled again:
/// no sample, no timer, no poll, no event, no frame while nothing changes.
#[test]
fn an_idle_screen_is_not_sampled_again() {
    let mut c = start("colour-idle");
    let _wm = manage(&mut c, QUADRANTS, &[]);
    let mut app = TestClient::connect(&mut c);
    let _plain = app.window(&mut c, "plain", 0xc03030);
    c.settle();
    // No watch: nothing is sampled, nothing made.
    c.run_for(Duration::from_millis(200));
    assert_eq!(c.state.screen_colour.samples, 0);
    assert_eq!(c.state.screen_colour.json()["pass"], false);

    let mut bar = TestClient::connect(&mut c);
    let watch = watch(&mut bar, &mut c);
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) > 0);
    c.run_for(Duration::from_millis(150));
    bar.roundtrip(&mut c).unwrap();
    let rendered = c.state.stats.rendered;
    let samples = c.state.screen_colour.samples;
    let events = told(&bar);
    c.run_for(Duration::from_millis(1000));
    bar.roundtrip(&mut c).unwrap();
    let json = c.state.screen_colour.json();
    assert_eq!(c.state.stats.rendered, rendered, "frames drawn while idle");
    assert_eq!(c.state.screen_colour.samples, samples, "sampled while idle");
    assert_eq!(told(&bar), events, "cells sent while idle");
    assert_eq!(json["timers"], 0, "{json}");
    assert_eq!(json["polling"], false, "{json}");
    assert_eq!(samples, 1);

    // The last watch gone: the pass goes too.
    watch.destroy();
    bar.roundtrip(&mut c).unwrap();
    c.dispatch(Duration::ZERO);
    assert_eq!(c.state.screen_colour.json()["pass"], false);
}

/// A screen that changes all the time is sampled at most ten times a
/// second, however many watches there are, and the last frame is sampled
/// when the changes stop.
#[test]
fn samples_come_at_most_ten_times_a_second_and_the_last_frame_counts() {
    let mut c = start("colour-rate");
    let _wm = manage(&mut c, QUADRANTS, &[]);
    let mut app = TestClient::connect(&mut c);
    let plain = app.window(&mut c, "plain", 0x000000);
    c.settle();
    let mut bar = TestClient::connect(&mut c);
    let _watches: Vec<_> = (0..8).map(|_| watch(&mut bar, &mut c)).collect();
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) >= 8);
    let samples = c.state.screen_colour.samples;
    let rendered = c.state.stats.rendered;
    let start = std::time::Instant::now();
    let mut shade = 0u32;
    while start.elapsed() < Duration::from_millis(1000) {
        shade = (shade + 7) % 200;
        recolour(&mut app, &mut c, &plain, (160, 120), shade << 16);
        c.dispatch(Duration::from_millis(5));
    }
    let elapsed = start.elapsed();
    let frames = c.state.stats.rendered - rendered;
    let taken = c.state.screen_colour.samples - samples;
    let limit = (elapsed.as_millis() / 100) as u64 + 2;
    assert!(frames > 20, "only {frames} frames");
    assert!(
        taken <= limit,
        "{taken} samples in {elapsed:?} ({frames} frames)"
    );
    assert!(taken >= 5, "only {taken} samples in {elapsed:?}");
    // The last frame's colour arrives once the interval ends.
    let last = format!("{shade:02x}0000");
    bar.pump_until(&mut c, "the last frame's cells", |s, _| {
        first_cell_is(s, "HEADLESS-1", &last)
    });
}

/// Nothing is sampled or sent while the session is locked (the values
/// freeze); frames after the unlock are sampled again.
#[test]
fn nothing_is_sampled_or_sent_while_locked() {
    let mut c = start("colour-locked");
    let _wm = manage(&mut c, QUADRANTS, &[]);
    let mut app = TestClient::connect(&mut c);
    let plain = app.window(&mut c, "plain", 0xc03030);
    c.settle();
    let mut bar = TestClient::connect(&mut c);
    let _watch = watch(&mut bar, &mut c);
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) > 0);

    let mut lock = TestClient::connect(&mut c);
    let output: WlOutput = lock.bind(4);
    let manager: ExtSessionLockManagerV1 = lock.bind(1);
    let session_lock = manager.lock(&lock.qh, ());
    let lock_surface = lock.surface();
    let role = session_lock.get_lock_surface(&lock_surface, &output, &lock.qh, ());
    lock.pump_until(&mut c, "the lock surface's configure", |s, _| {
        s.values.contains_key("lock-configure")
    });
    let configure = lock.state.values["lock-configure"].clone();
    let mut parts = configure.split(' ').map(|v| v.parse::<i32>().unwrap());
    let (serial, w, h) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    role.ack_configure(serial as u32);
    let blue = lock.solid(w, h, 0x0000ff);
    lock_surface.attach(Some(&blue), 0, 0);
    lock_surface.commit();
    lock.pump_until(&mut c, "locked", |s, _| s.has("session-locked"));
    c.settle();
    c.run_for(Duration::from_millis(150));
    bar.roundtrip(&mut c).unwrap();
    let samples = c.state.screen_colour.samples;
    let events = told(&bar);
    // The lock changes and the session's window changes: nothing.
    for rgb in [0x0000c0, 0x000080, 0x0000ff] {
        let b = lock.solid(w, h, rgb);
        lock_surface.attach(Some(&b), 0, 0);
        lock_surface.damage_buffer(0, 0, w, h);
        lock_surface.commit();
        recolour(&mut app, &mut c, &plain, (160, 120), rgb << 8);
        c.run_for(Duration::from_millis(150));
    }
    bar.roundtrip(&mut c).unwrap();
    assert_eq!(
        c.state.screen_colour.samples, samples,
        "sampled while locked"
    );
    assert_eq!(told(&bar), events, "cells sent while locked");
    assert!(
        !bar.state
            .log
            .iter()
            .any(|l| l.contains("0000ff") || l.contains("0000c0")),
        "the lock's colours were told"
    );

    session_lock.unlock_and_destroy();
    lock.roundtrip(&mut c).unwrap();
    recolour(&mut app, &mut c, &plain, (160, 120), 0x30c0c0);
    bar.pump_until(&mut c, "cells after the unlock", |s, _| {
        first_cell_is(s, "HEADLESS-1", "30c0c0")
    });
}

/// A client that makes more watches than limen keeps gets silent ones;
/// watches made and dropped in a loop do not sample more often.
#[test]
fn watch_floods_neither_sample_more_nor_grow() {
    let mut c = start("colour-flood");
    let _wm = manage(&mut c, QUADRANTS, &[]);
    let mut app = TestClient::connect(&mut c);
    let plain = app.window(&mut c, "plain", 0xc03030);
    c.settle();
    let mut bar = TestClient::connect(&mut c);
    let manager: LimenScreenColourManagerV1 = bar.bind(1);
    let watches: Vec<_> = (0..100).map(|_| manager.get_watch(&bar.qh, ())).collect();
    bar.roundtrip(&mut c).unwrap();
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) >= 64);
    c.run_for(Duration::from_millis(50));
    bar.roundtrip(&mut c).unwrap();
    assert_eq!(c.state.screen_colour.watches(), 64);
    assert_eq!(told(&bar), 64, "the watches past 64 are silent");
    drop(watches);

    // Made and dropped in a loop while the screen changes.
    let start = std::time::Instant::now();
    let samples = c.state.screen_colour.samples;
    let mut n = 0u32;
    while start.elapsed() < Duration::from_millis(500) {
        let w = manager.get_watch(&bar.qh, ());
        n += 1;
        recolour(&mut app, &mut c, &plain, (160, 120), (n % 200) << 16);
        bar.roundtrip(&mut c).unwrap();
        w.destroy();
        c.dispatch(Duration::from_millis(2));
    }
    let taken = c.state.screen_colour.samples - samples;
    let limit = (start.elapsed().as_millis() / 100) as u64 + 2;
    assert!(taken <= limit, "{taken} samples for {n} watches");
}

impl Dispatch<LimenScreenColourManagerV1, ()> for ClientState {
    fn event(
        _: &mut Self,
        _: &LimenScreenColourManagerV1,
        _: <LimenScreenColourManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<LimenScreenColourWatchV1, ()> for ClientState {
    fn event(
        state: &mut Self,
        _: &LimenScreenColourWatchV1,
        event: limen_screen_colour_watch_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            limen_screen_colour_watch_v1::Event::Cells {
                output,
                columns,
                rows,
                cells,
            } => {
                let hex: String = cells.iter().map(|b| format!("{b:02x}")).collect();
                state
                    .log
                    .push(format!("colour {output} {columns}x{rows} {hex}"));
            }
            limen_screen_colour_watch_v1::Event::OutputRemoved { output } => {
                state.log.push(format!("colour-removed {output}"));
            }
            _ => {}
        }
    }
}

/// What a sample costs on a 1920 x 1080 output (docs/performance.md, "The
/// screen's colours"): recording and submitting the pass, reading the blocks
/// back and summing them, and the time from the frame to the numbers, each
/// the mean over the samples of three seconds of a window redrawn as fast
/// as it can be; and what a frame costs with and without a watch. Run by
/// hand: `cargo test --test clients colour_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, run by hand"]
fn colour_cost_at_1920x1080() {
    const PLACES: &[Place] = &[("plain", (0, 0, 1920, 1080))];
    let mut c = Compositor::start_with("colour-cost", |o| {
        o.outputs = limen::output::spec::parse_list("1920x1080").unwrap();
    });
    c.settle();
    let _wm = manage(&mut c, PLACES, &[]);
    let mut app = TestClient::connect(&mut c);
    let plain = app.window(&mut c, "plain", 0x000000);
    c.settle();
    let mut shade = 0u32;
    let mut frames = |c: &mut Compositor, app: &mut TestClient, watched: bool| {
        let rendered = c.state.stats.rendered;
        let start = std::time::Instant::now();
        let mut costs = Vec::new();
        let mut last = c.state.screen_colour.samples;
        while start.elapsed() < Duration::from_secs(3) {
            shade = (shade + 7) % 200;
            recolour(app, c, &plain, (1920, 1080), shade << 8);
            c.dispatch(Duration::from_millis(1));
            if watched
                && c.state.screen_colour.samples != last
                && c.state.screen_colour.json()["polling"] == false
            {
                last = c.state.screen_colour.samples;
                let j = c.state.screen_colour.json();
                costs.push([
                    j["record_us"].as_f64().unwrap(),
                    j["sum_us"].as_f64().unwrap(),
                    j["latency_us"].as_f64().unwrap(),
                ]);
            }
        }
        let n = c.state.stats.rendered - rendered;
        (start.elapsed().as_secs_f64() * 1000.0 / n as f64, n, costs)
    };
    let (alone, n0, _) = frames(&mut c, &mut app, false);
    let mut bar = TestClient::connect(&mut c);
    let _watch = watch(&mut bar, &mut c);
    bar.pump_until(&mut c, "the first cells", |s, _| told_in(s) > 0);
    let (watched, n1, costs) = frames(&mut c, &mut app, true);
    let mean = |k: usize| costs.iter().map(|v| v[k]).sum::<f64>() / costs.len().max(1) as f64;
    println!(
        "colour cost 1920x1080: {} samples; record {:.0} us, read and sum {:.0} us, frame to numbers {:.0} us; \
         a frame every {alone:.2} ms without a watch ({n0} frames), {watched:.2} ms with one ({n1} frames)",
        costs.len(),
        mean(0),
        mean(1),
        mean(2)
    );
    assert!(!costs.is_empty());
}
