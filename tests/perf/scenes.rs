//! Desktop scenes for the benchmark and the damage checks, built by the
//! test window manager out of its own shell surfaces ("panels": a
//! wallpaper, windows, a terminal, a glass bar, glass frames) and, for the
//! overview, real windows of the stub client shown again through views.
//!
//! Each scene has a change it makes before every frame ([`Change`]): a
//! blinking cursor (one buffer of two, damaging the cursor's cell), a
//! window moved by a spring, a video-like surface (a new full-screen buffer
//! every frame), views moving. Motion runs on the manual clock, one 60 Hz
//! frame per step, so every run draws the same frames.

use std::{
    any::Any,
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    time::{Duration, Instant},
};

use limen_protocols::window_management::client::{
    limen_node_v1::LimenNodeV1,
    limen_shell_surface_v1::LimenShellSurfaceV1,
    limen_view_v1::{self, LimenViewV1},
};
use wayland_client::{
    Connection, Dispatch, QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
};

use crate::{
    harness::{Compositor, TIMEOUT},
    support::wm::{Glass, Property, Tag, WmState},
};

/// One frame of motion time.
pub const FRAME: Duration = Duration::from_micros(16_667);
/// Height of the glass bar, logical pixels.
pub const BAR: i32 = 46;
/// A terminal's character cell.
const CELL: (i32, i32) = (9, 18);

/// What a scene changes before each frame.
#[derive(Debug, Clone)]
pub enum Change {
    /// Nothing: the desktop is idle.
    None,
    /// The panel shows its other buffer, damaging only `rect` (buffer
    /// pixels): a cursor blinking in a terminal.
    Blink {
        panel: String,
        rect: (i32, i32, i32, i32),
    },
    /// The panel shows its next buffer, all of it damaged: a video.
    Video { panel: String },
    /// The nodes move between two positions under the default spring; the
    /// target changes every `period` frames.
    Spring {
        nodes: Vec<String>,
        a: Vec<(i32, i32)>,
        b: Vec<(i32, i32)>,
        period: u32,
    },
}

/// A shell surface of the window manager.
pub struct Panel {
    pub surface: WlSurface,
    pub node: LimenNodeV1,
    pub buffers: Vec<WlBuffer>,
    /// The buffer shown now.
    pub showing: usize,
    pub size: (i32, i32),
    _shell: LimenShellSurfaceV1,
}

/// Requests on the scene's nodes, made in the window manager's next update.
pub type NodeOp = Box<dyn FnOnce(&HashMap<String, LimenNodeV1>)>;

/// What the window manager made, shared between its policy (which runs in
/// its updates) and the test.
#[derive(Default)]
pub struct Objects {
    pub built: bool,
    pub panels: HashMap<String, Panel>,
    /// Nodes by name: panels' nodes and views' nodes.
    pub nodes: HashMap<String, LimenNodeV1>,
    /// Node requests for the next update.
    pub pending: Vec<(String, (i32, i32))>,
    /// Other requests on the nodes for the next update.
    pub ops: Vec<NodeOp>,
    pub keep: Vec<Box<dyn Any>>,
}

pub type Setup = Box<dyn FnMut(&mut WmState, &QueueHandle<WmState>, &mut Objects) -> bool>;

/// A running scene.
pub struct Scene {
    pub name: String,
    pub c: Compositor,
    pub wm: usize,
    pub objects: Rc<RefCell<Objects>>,
    pub change: Change,
    /// Surfaces the scene draws once it is built.
    pub surfaces: usize,
    frame: u32,
}

/// An shm buffer of `size` whose pixel at (x, y) is `pixel(x, y)`: sRGB
/// with straight alpha. `Xrgb8888` when `opaque`.
pub fn buffer(
    wm: &WmState,
    qh: &QueueHandle<WmState>,
    size: (i32, i32),
    opaque: bool,
    pixel: impl Fn(i32, i32) -> [u8; 4],
) -> WlBuffer {
    use std::os::fd::AsFd;
    let (w, h) = size;
    let stride = w * 4;
    let len = (stride * h) as usize;
    let mut data = vec![0u8; len];
    for y in 0..h {
        for x in 0..w {
            let [r, g, b, a] = pixel(x, y);
            let a = if opaque { 255 } else { a };
            let pm = |c: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
            let i = ((y * w + x) * 4) as usize;
            data[i..i + 4].copy_from_slice(&[pm(b), pm(g), pm(r), a]);
        }
    }
    let fd = rustix::fs::memfd_create("perf", rustix::fs::MemfdFlags::CLOEXEC).expect("memfd");
    let mut file = std::fs::File::from(fd);
    std::io::Write::write_all(&mut file, &data).expect("writing the buffer");
    let pool = wm
        .shm
        .as_ref()
        .unwrap()
        .create_pool(file.as_fd(), len as i32, qh, Tag);
    let format = if opaque {
        wl_shm::Format::Xrgb8888
    } else {
        wl_shm::Format::Argb8888
    };
    let buffer = pool.create_buffer(0, w, h, stride, format, qh, Tag);
    pool.destroy();
    buffer
}

/// A small hash for patterns.
fn hash(x: i32, y: i32, seed: u32) -> u32 {
    let mut h = (x as u32).wrapping_mul(0x9E37_79B1) ^ (y as u32).wrapping_mul(0x85EB_CA77) ^ seed;
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h
}

/// A colourful wallpaper with sharp detail: smooth colour fields and a grid
/// of small bright marks.
pub fn wallpaper(size: (i32, i32)) -> impl Fn(i32, i32) -> [u8; 4] {
    move |x, y| {
        let fx = x as f32 / size.0 as f32;
        let fy = y as f32 / size.1 as f32;
        let wave = |a: f32, b: f32, p: f32| 0.5 + 0.5 * (a * fx * 6.3 + b * fy * 6.3 + p).sin();
        let mut c = [
            (40.0 + 180.0 * wave(1.0, 0.4, 0.0)) as u8,
            (30.0 + 150.0 * wave(0.3, 1.1, 2.0)) as u8,
            (60.0 + 170.0 * wave(-0.7, 0.8, 4.0)) as u8,
            255,
        ];
        if x % 48 < 3 && y % 48 < 3 {
            c = [250, 250, 240, 255];
        }
        c
    }
}

/// A window of light text lines.
pub fn document(seed: u32) -> impl Fn(i32, i32) -> [u8; 4] {
    move |x, y| {
        let line = y / 22;
        let in_line = y % 22 >= 4 && y % 22 < 16;
        let word = (x + (hash(line, 0, seed) % 40) as i32) / 46;
        let ink = in_line
            && x > 24
            && !hash(word, line, seed).is_multiple_of(5)
            && (x + line * 7) % 46 > 6;
        if y < 32 {
            [210, 214, 222, 255]
        } else if ink {
            [60, 64, 72, 255]
        } else {
            [246, 246, 244, 255]
        }
    }
}

/// A terminal: light glyphs on dark, `cursor` (column, row) as a block.
pub fn terminal(cursor: Option<(i32, i32)>) -> impl Fn(i32, i32) -> [u8; 4] {
    move |x, y| {
        let (col, row) = (x / CELL.0, y / CELL.1);
        if cursor == Some((col, row)) {
            return [220, 220, 210, 255];
        }
        let (cx, cy) = (x % CELL.0, y % CELL.1);
        let glyph = !hash(col, row, 7).is_multiple_of(4) && row % 9 != 8;
        let ink = glyph && cx > 0 && cx < 8 && cy > 3 && cy < 15 && hash(x, y, 3).is_multiple_of(3);
        if ink {
            [190, 200, 190, 255]
        } else {
            [28, 30, 36, 255]
        }
    }
}

/// The glass bar's material, as in the materials bench.
pub fn bar_glass(width: i32) -> Glass {
    Glass {
        rect: (0.0, 0.0, f64::from(width), f64::from(BAR)),
        radius: 0.0,
        opacity: 1.0,
        blur: 22.0,
        tint: Some(([255, 255, 255, 255], 0.1)),
        refraction: (0.0, 0.0),
        rim: (0.45, 1.5),
    }
}

/// Makes a panel: a shell surface with `buffers` (the first shown), at
/// `position`, on top of what is there, with `glass` regions.
#[allow(clippy::too_many_arguments)]
pub fn panel(
    wm: &WmState,
    qh: &QueueHandle<WmState>,
    objects: &mut Objects,
    name: &str,
    position: (i32, i32),
    size: (i32, i32),
    buffers: Vec<WlBuffer>,
    glass: &[Glass],
    instant: bool,
) {
    let surface = wm.compositor.as_ref().unwrap().create_surface(qh, Tag);
    let shell = wm.manager().get_shell_surface(&surface, qh, Tag);
    let node = shell.get_node(qh, Tag);
    if instant {
        node.set_motion_instant(Property::all());
    }
    node.set_position(position.0, position.1);
    node.place_top();
    if !glass.is_empty() {
        let (materials, regions) = wm.glass(qh, &surface, glass);
        objects.keep.push(Box::new((materials, regions)));
    }
    surface.attach(Some(&buffers[0]), 0, 0);
    surface.damage_buffer(0, 0, size.0, size.1);
    surface.commit();
    objects.nodes.insert(name.to_string(), node.clone());
    objects.panels.insert(
        name.to_string(),
        Panel {
            surface,
            node,
            buffers,
            showing: 0,
            size,
            _shell: shell,
        },
    );
}

/// A window-like panel of the document pattern.
fn document_panel(
    wm: &WmState,
    qh: &QueueHandle<WmState>,
    objects: &mut Objects,
    name: &str,
    rect: (i32, i32, i32, i32),
    seed: u32,
    instant: bool,
) {
    let size = (rect.2, rect.3);
    let b = buffer(wm, qh, size, true, document(seed));
    panel(
        wm,
        qh,
        objects,
        name,
        (rect.0, rect.1),
        size,
        vec![b],
        &[],
        instant,
    );
}

/// A transparent panel that is all glass: a window's frame.
pub fn glass_panel(
    wm: &WmState,
    qh: &QueueHandle<WmState>,
    objects: &mut Objects,
    name: &str,
    rect: (i32, i32, i32, i32),
    glass: Glass,
    instant: bool,
) {
    let size = (rect.2, rect.3);
    let b = wm.buffer(qh, size, [0, 0, 0, 0]);
    let g = Glass {
        rect: (0.0, 0.0, f64::from(size.0), f64::from(size.1)),
        ..glass
    };
    panel(
        wm,
        qh,
        objects,
        name,
        (rect.0, rect.1),
        size,
        vec![b],
        &[g],
        instant,
    );
}

impl Scene {
    /// Starts a compositor with `outputs` (a `--outputs` list), a window
    /// manager whose first update runs `setup`, and waits until the scene
    /// shows `surfaces` surfaces and is current.
    pub fn start(
        name: &str,
        outputs: &str,
        configure: impl FnOnce(&mut limen::Options),
        clients: &[&[&str]],
        surfaces: usize,
        mut setup: Setup,
        change: Change,
    ) -> Self {
        let mut c = Compositor::start_with(name, |o| {
            o.outputs =
                limen::output::spec::parse_list(&with_refresh(outputs)).expect("output specs");
            o.manual_clock = true;
            configure(o);
        });
        let wm = c.connect_wm();
        for args in clients {
            c.spawn_client(args);
        }
        let objects = Rc::new(RefCell::new(Objects::default()));
        let shared = objects.clone();
        c.wm(wm).state.policy = Some(Box::new(move |wm, qh| {
            let mut objects = shared.borrow_mut();
            if !objects.built {
                objects.built = setup(wm, qh, &mut objects);
            }
            for (name, (x, y)) in std::mem::take(&mut objects.pending) {
                if let Some(node) = objects.nodes.get(&name) {
                    node.set_position(x, y);
                }
            }
            for op in std::mem::take(&mut objects.ops) {
                op(&objects.nodes);
            }
        }));
        let built = objects.clone();
        let deadline = Instant::now() + TIMEOUT;
        loop {
            c.wm(wm).request_update();
            c.run_for(Duration::from_millis(20));
            if built.borrow().built
                && c.state.frame_is_current()
                && c.state.scene.visible_surfaces().len() >= surfaces
            {
                break;
            }
            assert!(Instant::now() < deadline, "scene {name} was not built");
        }
        // Everything settled at its place.
        for _ in 0..60 {
            c.step(FRAME);
        }
        c.settle();
        Self {
            name: name.to_string(),
            c,
            wm,
            objects,
            change,
            surfaces,
            frame: 0,
        }
    }

    /// Makes the scene's change for the next frame (without running the
    /// compositor).
    pub fn change(&mut self) {
        let frame = self.frame;
        self.frame += 1;
        match &self.change {
            Change::None => {}
            Change::Blink { panel, rect } => {
                let mut objects = self.objects.borrow_mut();
                let p = objects.panels.get_mut(panel).unwrap();
                p.showing = 1 - p.showing;
                p.surface.attach(Some(&p.buffers[p.showing]), 0, 0);
                p.surface.damage_buffer(rect.0, rect.1, rect.2, rect.3);
                p.surface.commit();
            }
            Change::Video { panel } => {
                let mut objects = self.objects.borrow_mut();
                let p = objects.panels.get_mut(panel).unwrap();
                p.showing = (p.showing + 1) % p.buffers.len();
                p.surface.attach(Some(&p.buffers[p.showing]), 0, 0);
                p.surface.damage_buffer(0, 0, p.size.0, p.size.1);
                p.surface.commit();
            }
            Change::Spring {
                nodes,
                a,
                b,
                period,
            } => {
                if frame.is_multiple_of(*period) {
                    let to = if (frame / period).is_multiple_of(2) {
                        b
                    } else {
                        a
                    };
                    let mut objects = self.objects.borrow_mut();
                    for (n, p) in nodes.iter().zip(to) {
                        objects.pending.push((n.clone(), *p));
                    }
                    drop(objects);
                    self.c.wm(self.wm).request_update();
                }
            }
        }
        let _ = self.c.wm(self.wm).conn.flush();
    }

    /// Advances motion by one frame and runs the compositor until every
    /// output has looked at the change (rendered, or found nothing to do).
    pub fn advance(&mut self) {
        let looked = |c: &Compositor| c.state.stats.rendered + c.state.stats.unchanged;
        let before = looked(&self.c);
        self.c.state.advance_clock(FRAME);
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.c.dispatch(Duration::from_millis(1));
            let changed = !matches!(self.change, Change::None);
            if (!changed || looked(&self.c) > before) && self.c.state.frame_done() {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "scene {}: no frame after the change",
                self.name
            );
        }
    }

    /// One frame: the change, then the compositor.
    pub fn frame(&mut self) {
        self.change();
        self.advance();
    }

    /// The compositor's side of the panel's surface: the visible surface of
    /// the window manager's connection with the same protocol id and the
    /// panel's size.
    pub fn server_surface(
        &self,
        panel: &str,
    ) -> smithay::reexports::wayland_server::protocol::wl_surface::WlSurface {
        use smithay::reexports::wayland_server::Resource as _;
        use wayland_client::Proxy as _;
        let objects = self.objects.borrow();
        let p = &objects.panels[panel];
        let id = p.surface.id().protocol_id();
        self.c
            .state
            .scene
            .visible_surfaces()
            .into_iter()
            .find(|s| {
                s.surface.id().protocol_id() == id
                    && s.dst[2] == f64::from(p.size.0)
                    && s.dst[3] == f64::from(p.size.1)
            })
            .unwrap_or_else(|| panic!("panel {panel} is not shown"))
            .surface
    }
}

/// The outputs' refresh rate, `LIMEN_BENCH_HZ` (1000 by default): how often a
/// scene may draw. Measured frames follow each other as fast as the outputs
/// take them, so a high rate keeps the GPU busy and its clock steady.
fn with_refresh(outputs: &str) -> String {
    let hz: u32 = std::env::var("LIMEN_BENCH_HZ")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    outputs
        .split(',')
        .map(|spec| {
            if spec.contains(":hz=") {
                spec.to_string()
            } else {
                format!("{spec}:hz={hz}")
            }
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The output's logical size for a `WxH` spec at scale 1.
fn size_of(spec: &str) -> (i32, i32) {
    let s = limen::output::spec::parse_list(spec).unwrap()[0].size;
    (s.0 as i32, s.1 as i32)
}

/// A desktop: wallpaper, three windows, a terminal near the top (its first
/// line within reach of the bar's blur) and, with `bar`, a glass bar over
/// the top edge. The terminal's cursor blinks.
pub fn desktop(name: &str, outputs: &str, with_bar: bool, change_cursor: bool) -> Scene {
    let what = if change_cursor {
        Blinking::Cursor
    } else {
        Blinking::Nothing
    };
    desktop_with(name, outputs, with_bar, what)
}

/// What blinks on the desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Blinking {
    Nothing,
    /// The terminal's cursor.
    Cursor,
    /// The clock on the glass bar (its own surface, over its glass).
    Clock,
}

/// The desktop with the bar, whose clock changes every frame.
pub fn clock(name: &str, outputs: &str) -> Scene {
    desktop_with(name, outputs, true, Blinking::Clock)
}

fn desktop_with(name: &str, outputs: &str, with_bar: bool, what: Blinking) -> Scene {
    let size = size_of(outputs);
    let (w, h) = size;
    let term = (
        w / 16,
        BAR + 10,
        (w * 9 / 16) / CELL.0 * CELL.0,
        (h * 6 / 10) / CELL.1 * CELL.1,
    );
    let cursor = (2, 0);
    let rect = (cursor.0 * CELL.0, cursor.1 * CELL.1, CELL.0, CELL.1);
    let setup: Setup = Box::new(move |wm, qh, o| {
        let wp = buffer(wm, qh, size, true, wallpaper(size));
        panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
        document_panel(
            wm,
            qh,
            o,
            "doc1",
            (w / 2, h / 5, w * 4 / 10, h * 6 / 10),
            1,
            true,
        );
        document_panel(
            wm,
            qh,
            o,
            "doc2",
            (w / 3, h / 3, w * 4 / 10, h / 2),
            2,
            true,
        );
        document_panel(
            wm,
            qh,
            o,
            "doc3",
            (w * 6 / 10, h / 2, w * 3 / 10, h * 4 / 10),
            3,
            true,
        );
        let tsize = (term.2, term.3);
        let a = buffer(wm, qh, tsize, true, terminal(None));
        let b = buffer(wm, qh, tsize, true, terminal(Some(cursor)));
        panel(
            wm,
            qh,
            o,
            "terminal",
            (term.0, term.1),
            tsize,
            vec![a, b],
            &[],
            true,
        );
        if with_bar {
            let bar = wm.buffer(qh, (w, BAR), [0, 0, 0, 0]);
            // The clock: light digits at the right end of the bar, two
            // readings.
            let digits = |seed: u32| {
                move |x: i32, y: i32| {
                    let (cx, cy) = (x - (w - 120), y - 12);
                    let on = (0..96).contains(&cx)
                        && (0..22).contains(&cy)
                        && cx % 16 < 12
                        && !hash(cx / 4, cy / 4, seed).is_multiple_of(3);
                    if on {
                        [240, 240, 240, 255]
                    } else {
                        [0, 0, 0, 0]
                    }
                }
            };
            let other = buffer(wm, qh, (w, BAR), false, digits(1));
            let first = buffer(wm, qh, (w, BAR), false, digits(2));
            let buffers = if what == Blinking::Clock {
                vec![first, other]
            } else {
                vec![bar]
            };
            panel(
                wm,
                qh,
                o,
                "bar",
                (0, 0),
                (w, BAR),
                buffers,
                &[bar_glass(w)],
                true,
            );
        }
        true
    });
    let change = match what {
        Blinking::Nothing => Change::None,
        Blinking::Cursor => Change::Blink {
            panel: "terminal".into(),
            rect,
        },
        Blinking::Clock => Change::Blink {
            panel: "bar".into(),
            rect: (w - 120, 12, 96, 22),
        },
    };
    Scene::start(
        name,
        outputs,
        |_| {},
        &[],
        5 + usize::from(with_bar),
        setup,
        change,
    )
}

/// A terminal at the output's left edge whose cursor cell (at
/// the edge) blinks, under a glass window that hangs `off` pixels off the
/// left edge (and `off_top` off the top). The glass's capture is kept and
/// brought up to date around the cell every frame.
pub fn glass_at_the_edge(name: &str, outputs: &str, off: i32, off_top: i32) -> Scene {
    let size = size_of(outputs);
    let (w, h) = size;
    let term = (0, 0, (w / 2) / CELL.0 * CELL.0, (h / 2) / CELL.1 * CELL.1);
    let cursor = (0, 2);
    let rect = (cursor.0 * CELL.0, cursor.1 * CELL.1, CELL.0, CELL.1);
    let setup: Setup = Box::new(move |wm, qh, o| {
        let wp = buffer(wm, qh, size, true, wallpaper(size));
        panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
        let tsize = (term.2, term.3);
        let a = buffer(wm, qh, tsize, true, terminal(None));
        let b = buffer(wm, qh, tsize, true, terminal(Some(cursor)));
        panel(
            wm,
            qh,
            o,
            "terminal",
            (term.0, term.1),
            tsize,
            vec![a, b],
            &[],
            true,
        );
        glass_panel(
            wm,
            qh,
            o,
            "glass",
            (-off, -off_top, w / 3 + off, h / 3 + off_top),
            Glass {
                radius: 12.0,
                ..Glass::new((0, 0, 1, 1), 16.0)
            },
            true,
        );
        true
    });
    Scene::start(
        name,
        outputs,
        |_| {},
        &[],
        3,
        setup,
        Change::Blink {
            panel: "terminal".into(),
            rect,
        },
    )
}

/// The desktop with the bar, and a window moving under the default spring
/// across it.
pub fn spring(name: &str, outputs: &str) -> Scene {
    let size = size_of(outputs);
    let (w, h) = size;
    let a = (w / 10, h / 4);
    let b = (w / 10 + w / 3, h / 4 + h / 10);
    let setup: Setup = Box::new(move |wm, qh, o| {
        let wp = buffer(wm, qh, size, true, wallpaper(size));
        panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
        document_panel(
            wm,
            qh,
            o,
            "doc1",
            (w / 2, h / 5, w * 4 / 10, h * 6 / 10),
            1,
            true,
        );
        document_panel(wm, qh, o, "moving", (a.0, a.1, w * 4 / 10, h / 2), 4, false);
        let bar = wm.buffer(qh, (w, BAR), [0, 0, 0, 0]);
        panel(
            wm,
            qh,
            o,
            "bar",
            (0, 0),
            (w, BAR),
            vec![bar],
            &[bar_glass(w)],
            true,
        );
        true
    });
    let change = Change::Spring {
        nodes: vec!["moving".into()],
        a: vec![a],
        b: vec![b],
        period: 12,
    };
    Scene::start(name, outputs, |_| {}, &[], 4, setup, change)
}

/// A full-screen surface with a new buffer every frame (three, in turn).
pub fn video(name: &str, outputs: &str) -> Scene {
    video_over(name, outputs, false)
}

/// A full-screen surface with a new buffer every frame, over the desktop:
/// with `desktop`, a wallpaper, a window and the glass bar under it (all
/// hidden by it).
pub fn video_over(name: &str, outputs: &str, desktop: bool) -> Scene {
    let size = size_of(outputs);
    let (w, h) = size;
    let setup: Setup = Box::new(move |wm, qh, o| {
        if desktop {
            let wp = buffer(wm, qh, size, true, wallpaper(size));
            panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
            document_panel(wm, qh, o, "doc1", (w / 4, h / 4, w / 2, h / 2), 1, true);
            let bar = wm.buffer(qh, (w, BAR), [0, 0, 0, 0]);
            panel(
                wm,
                qh,
                o,
                "bar",
                (0, 0),
                (w, BAR),
                vec![bar],
                &[bar_glass(w)],
                true,
            );
        }
        let buffers = (0..3)
            .map(|i| {
                let base = wallpaper(size);
                buffer(wm, qh, size, true, move |x, y| base(x + i * 40, y + i * 13))
            })
            .collect();
        panel(wm, qh, o, "video", (0, 0), size, buffers, &[], true);
        true
    });
    Scene::start(
        name,
        outputs,
        |_| {},
        &[],
        if desktop { 4 } else { 1 },
        setup,
        Change::Video {
            panel: "video".into(),
        },
    )
}

/// Twenty windows, each over a glass frame (a transparent panel 12 px
/// larger at every side, all of it glass of σ 16 with round corners); the
/// top one and its frame move under the spring.
pub fn glass_frames(name: &str, outputs: &str) -> Scene {
    let size = size_of(outputs);
    let (w, h) = size;
    let (cols, rows) = (5, 4);
    let (ww, wh) = (w / 4, h / 3);
    let frame = Glass {
        rect: (0.0, 0.0, 0.0, 0.0),
        radius: 14.0,
        opacity: 1.0,
        blur: 16.0,
        tint: Some(([230, 235, 255, 255], 0.15)),
        refraction: (0.0, 0.0),
        rim: (0.4, 1.0),
    };
    let place = move |i: i32| {
        let (c, r) = (i % cols, i / cols);
        (
            40 + c * (w - ww - 80) / (cols - 1),
            BAR + 30 + r * (h - wh - BAR - 60) / (rows - 1),
        )
    };
    let last = cols * rows - 1;
    let a = place(last);
    let b = (a.0 - w / 3, a.1 - h / 4);
    let setup: Setup = Box::new(move |wm, qh, o| {
        let wp = buffer(wm, qh, size, true, wallpaper(size));
        panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
        for i in 0..=last {
            let (x, y) = place(i);
            let instant = i != last;
            glass_panel(
                wm,
                qh,
                o,
                &format!("frame{i}"),
                (x - 12, y - 12, ww + 24, wh + 24),
                frame,
                instant,
            );
            document_panel(
                wm,
                qh,
                o,
                &format!("win{i}"),
                (x, y, ww, wh),
                i as u32,
                instant,
            );
        }
        true
    });
    let change = Change::Spring {
        nodes: vec![format!("frame{last}"), format!("win{last}")],
        a: vec![(a.0 - 12, a.1 - 12), a],
        b: vec![(b.0 - 12, b.1 - 12), b],
        period: 12,
    };
    Scene::start(
        name,
        outputs,
        |_| {},
        &[],
        1 + 2 * (last as usize + 1),
        setup,
        change,
    )
}

/// An overview: twelve windows of the stub client, a dimming panel over
/// them and a view of each at a quarter of its size in a grid, moving
/// between two arrangements under the spring.
pub fn overview(name: &str, outputs: &str) -> Scene {
    let size = size_of(outputs);
    let (w, h) = size;
    const N: usize = 12;
    let ids: Vec<String> = (0..N).map(|i| format!("v{i}")).collect();
    let mut args: Vec<String> = Vec::new();
    for id in &ids {
        args.push("--window".into());
        args.push(format!("{id}=ffffff"));
        args.push("--pattern".into());
        args.push("showcase".into());
    }
    let (ww, wh) = (w / 2, h / 2);
    let grid = move |i: usize, shift: i32| {
        let (c, r) = ((i % 4) as i32, (i / 4) as i32);
        (60 + c * (w - 120) / 4 + shift, 120 + r * (h - 200) / 3)
    };
    let ids_setup = ids.clone();
    let setup: Setup = Box::new(move |wm, qh, o| {
        if ids_setup.iter().any(|id| {
            wm.window_index(id)
                .is_none_or(|i| wm.windows[i].dimensions.is_none())
        }) {
            for (i, id) in ids_setup.iter().enumerate() {
                wm.place(id, qh, (40 * i as i32, 40 * i as i32, ww, wh));
            }
            return false;
        }
        let wp = buffer(wm, qh, size, true, wallpaper(size));
        panel(wm, qh, o, "wallpaper", (0, 0), size, vec![wp], &[], true);
        if let Some(n) = o.nodes.get("wallpaper") {
            n.place_bottom();
        }
        let dim = wm.buffer(qh, size, [0, 0, 0, 150]);
        panel(wm, qh, o, "dim", (0, 0), size, vec![dim], &[], true);
        for (i, id) in ids_setup.iter().enumerate() {
            let index = wm.window_index(id).unwrap();
            let view = wm.windows[index].object.get_view(qh, Tag);
            let node = view.get_node(qh, Tag);
            let (x, y) = grid(i, 0);
            node.set_position(x, y);
            node.set_size(ww / 2, wh / 2);
            node.set_clip(0, 0, ww / 2, wh / 2, 12.0, 12.0, 12.0, 12.0);
            node.place_top();
            o.nodes.insert(format!("view{i}"), node.clone());
            o.keep.push(Box::new(view));
        }
        true
    });
    let change = Change::Spring {
        nodes: (0..N).map(|i| format!("view{i}")).collect(),
        a: (0..N).map(|i| grid(i, 0)).collect(),
        b: (0..N).map(|i| grid(i, w / 20)).collect(),
        period: 12,
    };
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    Scene::start(
        name,
        outputs,
        |_| {},
        &[&arg_refs],
        2 + 2 * N,
        setup,
        change,
    )
}

/// Two outputs side by side, each with its wallpaper and glass bar; the
/// terminal's cursor blinks on the first.
pub fn two_outputs(name: &str, one: (i32, i32), two: (i32, i32)) -> Scene {
    let outputs = format!("{}x{}+0+0,{}x{}+{}+0", one.0, one.1, two.0, two.1, one.0);
    let outputs = outputs.as_str();
    let x2 = one.0;
    let term = (
        one.0 / 16,
        BAR + 10,
        (one.0 * 9 / 16) / CELL.0 * CELL.0,
        (one.1 * 6 / 10) / CELL.1 * CELL.1,
    );
    let cursor = (2, 0);
    let rect = (cursor.0 * CELL.0, cursor.1 * CELL.1, CELL.0, CELL.1);
    let setup: Setup = Box::new(move |wm, qh, o| {
        let wp = buffer(wm, qh, one, true, wallpaper(one));
        panel(wm, qh, o, "wallpaper1", (0, 0), one, vec![wp], &[], true);
        let wp = buffer(wm, qh, two, true, wallpaper(two));
        panel(wm, qh, o, "wallpaper2", (x2, 0), two, vec![wp], &[], true);
        let doc1 = (one.0 / 2, one.1 / 5, one.0 * 4 / 10, one.1 / 2);
        document_panel(wm, qh, o, "doc1", doc1, 1, true);
        let doc2 = (x2 + two.0 / 10, two.1 / 6, two.0 * 6 / 10, two.1 * 6 / 10);
        document_panel(wm, qh, o, "doc2", doc2, 2, true);
        let tsize = (term.2, term.3);
        let a = buffer(wm, qh, tsize, true, terminal(None));
        let b = buffer(wm, qh, tsize, true, terminal(Some(cursor)));
        panel(
            wm,
            qh,
            o,
            "terminal",
            (term.0, term.1),
            tsize,
            vec![a, b],
            &[],
            true,
        );
        let bar = wm.buffer(qh, (one.0, BAR), [0, 0, 0, 0]);
        panel(
            wm,
            qh,
            o,
            "bar1",
            (0, 0),
            (one.0, BAR),
            vec![bar],
            &[bar_glass(one.0)],
            true,
        );
        let bar = wm.buffer(qh, (two.0, BAR), [0, 0, 0, 0]);
        panel(
            wm,
            qh,
            o,
            "bar2",
            (x2, 0),
            (two.0, BAR),
            vec![bar],
            &[bar_glass(two.0)],
            true,
        );
        true
    });
    Scene::start(
        name,
        outputs,
        |_| {},
        &[],
        7,
        setup,
        Change::Blink {
            panel: "terminal".into(),
            rect,
        },
    )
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
