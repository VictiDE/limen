//! stub-client: the test fixture. A minimal Wayland client that shows
//! xdg toplevels filled with solid colours through wl_shm.
//!
//! ```text
//! stub-client [--window APP_ID=COLOR ...] [--subsurface COLOR]
//!             [--subsurface-offset DX,DY] [--popup COLOR] [--duration SECONDS]
//!             [--layer NAMESPACE=COLOR [--layer-anchor EDGES] [--layer-size WxH]
//!              [--layer-exclusive N] [--layer-layer LAYER] [--layer-keyboard MODE]] ...
//! ```
//!
//! COLOR is `rrggbb` or `aarrggbb` (straight alpha; the client premultiplies).
//! Opaque colours use `Xrgb8888` buffers, translucent ones `Argb8888`.
//! Every window honours the configured size; a configure of 0x0 gets
//! 400x300. `--subsurface` puts a 64x64 synchronized subsurface at (16, 16)
//! of the first window, optionally moved by `wl_surface.offset`; `--popup`
//! opens a 120x80 xdg popup anchored at (40, 200) of the first window's
//! geometry once it is mapped.
//!
//! `--layer` opens a wlr-layer-shell surface; the options after it set its
//! anchor (comma-separated `top,bottom,left,right`), requested size (0 in a
//! dimension stretches between anchors), exclusive zone, layer
//! (`background`, `bottom`, `top`, `overlay`; default `top`) and keyboard
//! interactivity (`none`, `exclusive`, `on_demand`). It is drawn at the size
//! the compositor configures.
//!
//! The client prints one line per event on stdout (`configure APP W H`,
//! `frame APP`, `popup-configure X Y W H`, `closed APP`,
//! `layer-configure NAMESPACE W H`, `keyboard-enter NAME`,
//! `keyboard-leave NAME`, `key NAME CODE pressed|released` with the Linux
//! key code, where NAME is the app id or layer namespace) and exits on
//! SIGTERM or SIGINT, after `--duration`, when every window was closed, or
//! when the compositor goes away.

use std::{
    io::Write,
    os::fd::{AsFd, OwnedFd},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::xdg::{
    decoration::zv1::client::{
        zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
        zxdg_toplevel_decoration_v1::{self, ZxdgToplevelDecorationV1},
    },
    shell::client::{
        xdg_popup::{self, XdgPopup},
        xdg_positioner::{self, XdgPositioner},
        xdg_surface::{self, XdgSurface},
        xdg_toplevel::{self, XdgToplevel},
        xdg_wm_base::{self, XdgWmBase},
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{self, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, ZwlrLayerSurfaceV1},
};

const DEFAULT_SIZE: (i32, i32) = (400, 300);
const SUBSURFACE_SIZE: (i32, i32) = (64, 64);
const SUBSURFACE_POSITION: (i32, i32) = (16, 16);
const POPUP_SIZE: (i32, i32) = (120, 80);
const POPUP_ANCHOR: (i32, i32) = (40, 200);

/// A straight-alpha colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Argb {
    a: u8,
    r: u8,
    g: u8,
    b: u8,
}

impl Argb {
    fn parse(s: &str) -> Result<Self, String> {
        let hex = s.strip_prefix('#').unwrap_or(s);
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16);
        let bad = || format!("{s:?} is not a colour (expected rrggbb or aarrggbb)");
        if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(bad());
        }
        match hex.len() {
            6 => Ok(Self {
                a: 255,
                r: byte(0).map_err(|_| bad())?,
                g: byte(2).map_err(|_| bad())?,
                b: byte(4).map_err(|_| bad())?,
            }),
            8 => Ok(Self {
                a: byte(0).map_err(|_| bad())?,
                r: byte(2).map_err(|_| bad())?,
                g: byte(4).map_err(|_| bad())?,
                b: byte(6).map_err(|_| bad())?,
            }),
            _ => Err(bad()),
        }
    }

    fn opaque(self) -> bool {
        self.a == 255
    }

    /// The pixel as stored in an `Argb8888`/`Xrgb8888` buffer: premultiplied,
    /// little-endian 0xAARRGGBB.
    fn pixel_bytes(self) -> [u8; 4] {
        let premultiply = |c: u8| ((u16::from(c) * u16::from(self.a) + 127) / 255) as u8;
        [
            premultiply(self.b),
            premultiply(self.g),
            premultiply(self.r),
            self.a,
        ]
    }
}

/// A layer surface to open.
#[derive(Debug, Clone)]
struct LayerArgs {
    namespace: String,
    colour: Argb,
    anchor: zwlr_layer_surface_v1::Anchor,
    size: (u32, u32),
    exclusive: i32,
    layer: zwlr_layer_shell_v1::Layer,
    keyboard: zwlr_layer_surface_v1::KeyboardInteractivity,
}

#[derive(Debug, Default)]
struct Args {
    windows: Vec<(String, Argb)>,
    subsurface: Option<Argb>,
    subsurface_offset: Option<(i32, i32)>,
    popup: Option<Argb>,
    duration: Option<Duration>,
    layers: Vec<LayerArgs>,
}

fn parse_pair<T: std::str::FromStr>(v: &str, separator: char) -> Option<(T, T)> {
    let (a, b) = v.split_once(separator)?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--window" => {
                let v = value("--window")?;
                let (app_id, colour) = v
                    .split_once('=')
                    .ok_or(format!("--window wants APP_ID=COLOR, got {v:?}"))?;
                out.windows.push((app_id.to_string(), Argb::parse(colour)?));
            }
            "--subsurface" => out.subsurface = Some(Argb::parse(&value("--subsurface")?)?),
            "--subsurface-offset" => {
                let v = value("--subsurface-offset")?;
                let parsed = v
                    .split_once(',')
                    .and_then(|(x, y)| Some((x.parse().ok()?, y.parse().ok()?)));
                out.subsurface_offset = Some(parsed.ok_or(format!("bad offset {v:?}"))?);
            }
            "--popup" => out.popup = Some(Argb::parse(&value("--popup")?)?),
            "--duration" => {
                let v = value("--duration")?;
                let secs: f64 = v.parse().map_err(|_| format!("bad duration {v:?}"))?;
                out.duration = Some(Duration::from_secs_f64(secs));
            }
            "--layer" => {
                let v = value("--layer")?;
                let (namespace, colour) = v
                    .split_once('=')
                    .ok_or(format!("--layer wants NAMESPACE=COLOR, got {v:?}"))?;
                out.layers.push(LayerArgs {
                    namespace: namespace.to_string(),
                    colour: Argb::parse(colour)?,
                    anchor: zwlr_layer_surface_v1::Anchor::empty(),
                    size: (0, 0),
                    exclusive: 0,
                    layer: zwlr_layer_shell_v1::Layer::Top,
                    keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
                });
            }
            option @ ("--layer-anchor" | "--layer-size" | "--layer-exclusive" | "--layer-layer"
            | "--layer-keyboard") => {
                let v = value(option)?;
                let layer = out
                    .layers
                    .last_mut()
                    .ok_or(format!("{option} needs a --layer before it"))?;
                match option {
                    "--layer-anchor" => {
                        use zwlr_layer_surface_v1::Anchor;
                        for edge in v.split(',').filter(|e| !e.is_empty()) {
                            layer.anchor |= match edge {
                                "top" => Anchor::Top,
                                "bottom" => Anchor::Bottom,
                                "left" => Anchor::Left,
                                "right" => Anchor::Right,
                                other => return Err(format!("unknown edge {other:?}")),
                            };
                        }
                    }
                    "--layer-size" => {
                        layer.size = parse_pair(&v, 'x').ok_or(format!("bad size {v:?}"))?;
                    }
                    "--layer-exclusive" => {
                        layer.exclusive = v.parse().map_err(|_| format!("bad zone {v:?}"))?;
                    }
                    "--layer-layer" => {
                        use zwlr_layer_shell_v1::Layer;
                        layer.layer = match v.as_str() {
                            "background" => Layer::Background,
                            "bottom" => Layer::Bottom,
                            "top" => Layer::Top,
                            "overlay" => Layer::Overlay,
                            other => return Err(format!("unknown layer {other:?}")),
                        };
                    }
                    _ => {
                        use zwlr_layer_surface_v1::KeyboardInteractivity as K;
                        layer.keyboard = match v.as_str() {
                            "none" => K::None,
                            "exclusive" => K::Exclusive,
                            "on_demand" => K::OnDemand,
                            other => return Err(format!("unknown keyboard mode {other:?}")),
                        };
                    }
                }
            }
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if out.windows.is_empty() && out.layers.is_empty() {
        return Err(
            "at least one --window APP_ID=COLOR or --layer NAMESPACE=COLOR is needed".to_string(),
        );
    }
    Ok(out)
}

struct Window {
    app_id: String,
    colour: Argb,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    decoration: Option<ZxdgToplevelDecorationV1>,
    pending_size: (i32, i32),
    size: Option<(i32, i32)>,
    mapped: bool,
    closed: bool,
}

struct Layer {
    args: LayerArgs,
    surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    size: Option<(i32, i32)>,
    closed: bool,
}

struct Subsurface {
    _surface: WlSurface,
    _subsurface: WlSubsurface,
}

struct Popup {
    surface: WlSurface,
    _xdg_surface: XdgSurface,
    _popup: XdgPopup,
    colour: Argb,
    pending_size: (i32, i32),
    size: Option<(i32, i32)>,
}

struct App {
    compositor: WlCompositor,
    shm: WlShm,
    wm_base: XdgWmBase,
    subcompositor: Option<WlSubcompositor>,
    windows: Vec<Window>,
    subsurface_colour: Option<Argb>,
    subsurface_offset: Option<(i32, i32)>,
    subsurface: Option<Subsurface>,
    popup_colour: Option<Argb>,
    popup: Option<Popup>,
    layers: Vec<Layer>,
    _keyboard: Option<WlKeyboard>,
    /// Name (app id or namespace) of the surface with keyboard focus.
    keyboard_focus: Option<String>,
    failed: Option<String>,
}

/// User data of layer surface objects: the index in `App::layers`.
struct LayerTag(usize);

/// User data of objects that belong to the popup.
struct PopupTag;

fn main() -> ExitCode {
    let args = match parse_args(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("stub-client: {message}");
            return ExitCode::from(2);
        }
    };
    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("stub-client: {message}");
            ExitCode::FAILURE
        }
    }
}

fn run(args: Args) -> Result<(), String> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [signal_hook::consts::SIGTERM, signal_hook::consts::SIGINT] {
        signal_hook::flag::register(signal, Arc::clone(&stop)).map_err(|e| e.to_string())?;
    }

    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect: {e}"))?;
    let (globals, mut queue): (GlobalList, EventQueue<App>) =
        registry_queue_init(&conn).map_err(|e| format!("registry: {e}"))?;
    let qh = queue.handle();

    fn bind_err(name: &'static str) -> impl Fn(wayland_client::globals::BindError) -> String {
        move |e| format!("{name}: {e}")
    }
    let compositor: WlCompositor = globals
        .bind(&qh, 5..=6, ())
        .map_err(bind_err("wl_compositor"))?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ()).map_err(bind_err("wl_shm"))?;
    let wm_base: XdgWmBase = globals
        .bind(&qh, 1..=6, ())
        .map_err(bind_err("xdg_wm_base"))?;
    let subcompositor: Option<WlSubcompositor> = globals.bind(&qh, 1..=1, ()).ok();
    let decorations: Option<ZxdgDecorationManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let seat: Option<WlSeat> = globals.bind(&qh, 1..=7, ()).ok();
    let layer_shell: Option<ZwlrLayerShellV1> = if args.layers.is_empty() {
        None
    } else {
        Some(
            globals
                .bind(&qh, 1..=4, ())
                .map_err(bind_err("zwlr_layer_shell_v1"))?,
        )
    };
    if args.subsurface.is_some() && subcompositor.is_none() {
        return Err("the compositor has no wl_subcompositor".to_string());
    }

    let windows = args
        .windows
        .iter()
        .enumerate()
        .map(|(index, (app_id, colour))| {
            let surface = compositor.create_surface(&qh, ());
            let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, index);
            let toplevel = xdg_surface.get_toplevel(&qh, index);
            toplevel.set_app_id(app_id.clone());
            toplevel.set_title(format!("stub {app_id}"));
            let decoration = decorations.as_ref().map(|manager| {
                let decoration = manager.get_toplevel_decoration(&toplevel, &qh, index);
                decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
                decoration
            });
            surface.commit();
            Window {
                app_id: app_id.clone(),
                colour: *colour,
                surface,
                xdg_surface,
                toplevel,
                decoration,
                pending_size: (0, 0),
                size: None,
                mapped: false,
                closed: false,
            }
        })
        .collect();

    let layers = args
        .layers
        .iter()
        .enumerate()
        .map(|(index, layer)| {
            let shell = layer_shell.as_ref().unwrap();
            let surface = compositor.create_surface(&qh, ());
            let layer_surface = shell.get_layer_surface(
                &surface,
                None,
                layer.layer,
                layer.namespace.clone(),
                &qh,
                LayerTag(index),
            );
            layer_surface.set_anchor(layer.anchor);
            layer_surface.set_size(layer.size.0, layer.size.1);
            layer_surface.set_exclusive_zone(layer.exclusive);
            layer_surface.set_keyboard_interactivity(layer.keyboard);
            surface.commit();
            Layer {
                args: layer.clone(),
                surface,
                layer_surface,
                size: None,
                closed: false,
            }
        })
        .collect();

    let keyboard = seat.as_ref().map(|seat| seat.get_keyboard(&qh, ()));

    let mut app = App {
        compositor,
        shm,
        wm_base,
        subcompositor,
        windows,
        subsurface_colour: args.subsurface,
        subsurface_offset: args.subsurface_offset,
        subsurface: None,
        popup_colour: args.popup,
        popup: None,
        layers,
        _keyboard: keyboard,
        keyboard_focus: None,
        failed: None,
    };

    let deadline = args.duration.map(|d| Instant::now() + d);
    loop {
        if stop.load(Ordering::Relaxed)
            || deadline.is_some_and(|d| Instant::now() >= d)
            || (app.windows.iter().all(|w| w.closed) && app.layers.iter().all(|l| l.closed))
        {
            break;
        }
        if let Some(message) = app.failed.take() {
            return Err(message);
        }
        queue
            .dispatch_pending(&mut app)
            .map_err(|e| format!("dispatch: {e}"))?;
        queue.flush().map_err(|e| format!("flush: {e}"))?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let readable = {
            let fd = guard.connection_fd();
            let mut fds = [rustix::event::PollFd::new(
                &fd,
                rustix::event::PollFlags::IN,
            )];
            let timeout = rustix::event::Timespec {
                tv_sec: 0,
                tv_nsec: 50_000_000,
            };
            match rustix::event::poll(&mut fds, Some(&timeout)) {
                Ok(n) => n > 0,
                Err(rustix::io::Errno::INTR) => false,
                Err(e) => return Err(format!("poll: {e}")),
            }
        };
        if readable {
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(e))
                    if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => return Err(format!("the compositor went away: {e}")),
            }
        }
    }
    // Send whatever the last dispatch queued (for example destroyed windows).
    let _ = conn.flush();
    Ok(())
}

/// Creates a buffer of `size` filled with `colour`.
fn solid_buffer(
    app: &App,
    qh: &QueueHandle<App>,
    size: (i32, i32),
    colour: Argb,
) -> Result<WlBuffer, String> {
    let (w, h) = size;
    let stride = w * 4;
    let len = (stride * h) as usize;
    let fd: OwnedFd = rustix::fs::memfd_create("stub-client", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|e| format!("memfd_create: {e}"))?;
    let mut file = std::fs::File::from(fd);
    let pixel = colour.pixel_bytes();
    let row: Vec<u8> = pixel
        .iter()
        .copied()
        .cycle()
        .take(stride as usize)
        .collect();
    let mut data = Vec::with_capacity(len);
    for _ in 0..h {
        data.extend_from_slice(&row);
    }
    file.write_all(&data)
        .map_err(|e| format!("writing the buffer: {e}"))?;

    let format = if colour.opaque() {
        wl_shm::Format::Xrgb8888
    } else {
        wl_shm::Format::Argb8888
    };
    let pool = app.shm.create_pool(file.as_fd(), len as i32, qh, ());
    let buffer = pool.create_buffer(0, w, h, stride, format, qh, ());
    pool.destroy();
    Ok(buffer)
}

impl App {
    fn draw_window(&mut self, index: usize, qh: &QueueHandle<App>) {
        let window = &self.windows[index];
        let (w, h) = match window.pending_size {
            (0, _) | (_, 0) => DEFAULT_SIZE,
            size => size,
        };
        if window.size == Some((w, h)) {
            // Same size: the old buffer still fits, only the ack is new.
            window.surface.commit();
            return;
        }
        let buffer = match solid_buffer(self, qh, (w, h), window.colour) {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        if index == 0 && self.subsurface.is_none() {
            self.create_subsurface(qh);
        }
        let window = &mut self.windows[index];
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage_buffer(0, 0, w, h);
        window.surface.frame(qh, index);
        window.surface.commit();
        window.size = Some((w, h));
        let first_map = !window.mapped;
        window.mapped = true;
        if index == 0 && first_map {
            self.create_popup(qh);
        }
    }

    fn draw_layer(&mut self, index: usize, size: (u32, u32), qh: &QueueHandle<App>) {
        let layer = &self.layers[index];
        let size = (
            if size.0 > 0 {
                size.0
            } else {
                layer.args.size.0.max(1)
            } as i32,
            if size.1 > 0 {
                size.1
            } else {
                layer.args.size.1.max(1)
            } as i32,
        );
        if layer.size == Some(size) {
            layer.surface.commit();
            return;
        }
        let buffer = match solid_buffer(self, qh, size, layer.args.colour) {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        let layer = &mut self.layers[index];
        layer.surface.attach(Some(&buffer), 0, 0);
        layer.surface.damage_buffer(0, 0, size.0, size.1);
        layer.surface.commit();
        layer.size = Some(size);
    }

    /// The app id or namespace of a surface of this client.
    fn surface_name(&self, surface: &WlSurface) -> String {
        self.windows
            .iter()
            .find(|w| &w.surface == surface)
            .map(|w| w.app_id.clone())
            .or_else(|| {
                self.layers
                    .iter()
                    .find(|l| &l.surface == surface)
                    .map(|l| l.args.namespace.clone())
            })
            .unwrap_or_else(|| "unknown".to_string())
    }

    fn create_subsurface(&mut self, qh: &QueueHandle<App>) {
        let (Some(colour), Some(subcompositor)) = (self.subsurface_colour, &self.subcompositor)
        else {
            return;
        };
        let parent = &self.windows[0].surface;
        let surface = self.compositor.create_surface(qh, ());
        let subsurface = subcompositor.get_subsurface(&surface, parent, qh, ());
        subsurface.set_position(SUBSURFACE_POSITION.0, SUBSURFACE_POSITION.1);
        let buffer = match solid_buffer(self, qh, SUBSURFACE_SIZE, colour) {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        surface.attach(Some(&buffer), 0, 0);
        if let Some((dx, dy)) = self.subsurface_offset {
            surface.offset(dx, dy);
        }
        surface.damage_buffer(0, 0, SUBSURFACE_SIZE.0, SUBSURFACE_SIZE.1);
        // Synchronized: shows up with the parent's next commit.
        surface.commit();
        self.subsurface = Some(Subsurface {
            _surface: surface,
            _subsurface: subsurface,
        });
    }

    fn create_popup(&mut self, qh: &QueueHandle<App>) {
        let Some(colour) = self.popup_colour else {
            return;
        };
        let positioner: XdgPositioner = self.wm_base.create_positioner(qh, ());
        positioner.set_size(POPUP_SIZE.0, POPUP_SIZE.1);
        positioner.set_anchor_rect(POPUP_ANCHOR.0, POPUP_ANCHOR.1, 1, 1);
        positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        let surface = self.compositor.create_surface(qh, ());
        let xdg_surface = self.wm_base.get_xdg_surface(&surface, qh, usize::MAX);
        let popup = xdg_surface.get_popup(
            Some(&self.windows[0].xdg_surface),
            &positioner,
            qh,
            PopupTag,
        );
        positioner.destroy();
        surface.commit();
        self.popup = Some(Popup {
            surface,
            _xdg_surface: xdg_surface,
            _popup: popup,
            colour,
            pending_size: POPUP_SIZE,
            size: None,
        });
    }

    fn draw_popup(&mut self, qh: &QueueHandle<App>) {
        let Some(popup) = &self.popup else {
            return;
        };
        let size = popup.pending_size;
        if popup.size == Some(size) {
            popup.surface.commit();
            return;
        }
        let buffer = match solid_buffer(self, qh, size, popup.colour) {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        let popup = self.popup.as_mut().unwrap();
        popup.surface.attach(Some(&buffer), 0, 0);
        popup.surface.damage_buffer(0, 0, size.0, size.1);
        popup.surface.commit();
        popup.size = Some(size);
    }
}

fn say(line: std::fmt::Arguments<'_>) {
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

impl Dispatch<WlRegistry, GlobalListContents> for App {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as wayland_client::Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for App {
    fn event(
        _: &mut Self,
        wm_base: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            wm_base.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, usize> for App {
    fn event(
        app: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        index: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            if *index == usize::MAX {
                app.draw_popup(qh);
            } else {
                app.draw_window(*index, qh);
            }
        }
    }
}

impl Dispatch<XdgToplevel, usize> for App {
    fn event(
        app: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let window = &mut app.windows[*index];
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } => {
                window.pending_size = (width, height);
                say(format_args!("configure {} {width} {height}", window.app_id));
            }
            xdg_toplevel::Event::Close => {
                // Destroy the window; the decoration object has to go first.
                if let Some(decoration) = window.decoration.take() {
                    decoration.destroy();
                }
                window.toplevel.destroy();
                window.xdg_surface.destroy();
                window.surface.destroy();
                window.closed = true;
                say(format_args!("closed {}", window.app_id));
            }
            _ => {}
        }
    }
}

impl Dispatch<XdgPopup, PopupTag> for App {
    fn event(
        app: &mut Self,
        _: &XdgPopup,
        event: xdg_popup::Event,
        _: &PopupTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => {
                if let Some(popup) = &mut app.popup {
                    popup.pending_size = (width.max(1), height.max(1));
                }
                say(format_args!("popup-configure {x} {y} {width} {height}"));
            }
            xdg_popup::Event::PopupDone => say(format_args!("popup-done")),
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, usize> for App {
    fn event(
        app: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            say(format_args!("frame {}", app.windows[*index].app_id));
        }
    }
}

impl Dispatch<WlBuffer, ()> for App {
    fn event(
        _: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

impl Dispatch<ZxdgToplevelDecorationV1, usize> for App {
    fn event(
        app: &mut Self,
        _: &ZxdgToplevelDecorationV1,
        event: zxdg_toplevel_decoration_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zxdg_toplevel_decoration_v1::Event::Configure { mode } = event {
            let mode = match mode {
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ServerSide) => "server-side",
                WEnum::Value(zxdg_toplevel_decoration_v1::Mode::ClientSide) => "client-side",
                _ => "unknown",
            };
            say(format_args!(
                "decoration {} {mode}",
                app.windows[*index].app_id
            ));
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, LayerTag> for App {
    fn event(
        app: &mut Self,
        layer_surface: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        tag: &LayerTag,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer_surface.ack_configure(serial);
                say(format_args!(
                    "layer-configure {} {width} {height}",
                    app.layers[tag.0].args.namespace
                ));
                app.draw_layer(tag.0, (width, height), qh);
            }
            zwlr_layer_surface_v1::Event::Closed => {
                let layer = &mut app.layers[tag.0];
                layer.layer_surface.destroy();
                layer.surface.destroy();
                layer.closed = true;
                say(format_args!("layer-closed {}", layer.args.namespace));
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, ()> for App {
    fn event(
        app: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter { surface, .. } => {
                let name = app.surface_name(&surface);
                say(format_args!("keyboard-enter {name}"));
                app.keyboard_focus = Some(name);
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let name = app.surface_name(&surface);
                say(format_args!("keyboard-leave {name}"));
                app.keyboard_focus = None;
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                let state = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => "pressed",
                    _ => "released",
                };
                let name = app.keyboard_focus.as_deref().unwrap_or("none");
                say(format_args!("key {name} {key} {state}"));
            }
            // The keymap's file descriptor is closed when the event drops.
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for App {
    fn event(
        _: &mut Self,
        _: &WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(App: ignore ZwlrLayerShellV1);
delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlSubcompositor);
delegate_noop!(App: ignore WlSubsurface);
delegate_noop!(App: ignore XdgPositioner);
delegate_noop!(App: ignore ZxdgDecorationManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colours_are_premultiplied() {
        let c = Argb::parse("80ff0000").unwrap();
        assert!(!c.opaque());
        assert_eq!(c.pixel_bytes(), [0, 0, 128, 128]);
        let c = Argb::parse("#0000ff").unwrap();
        assert!(c.opaque());
        assert_eq!(c.pixel_bytes(), [255, 0, 0, 255]);
        assert!(Argb::parse("12345").is_err());
    }

    #[test]
    fn parses_arguments() {
        let args = parse_args(
            [
                "--window",
                "red=ff0000",
                "--window",
                "blue=0000ff",
                "--duration",
                "1.5",
            ]
            .map(String::from),
        )
        .unwrap();
        assert_eq!(args.windows.len(), 2);
        assert_eq!(args.windows[1].0, "blue");
        assert_eq!(args.duration, Some(Duration::from_millis(1500)));
        assert!(parse_args(Vec::<String>::new()).is_err());
        assert!(parse_args(["--window", "nocolour"].map(String::from)).is_err());

        let args = parse_args(
            [
                "--layer",
                "bar=00ff00",
                "--layer-anchor",
                "top,left,right",
                "--layer-size",
                "0x32",
                "--layer-exclusive",
                "32",
            ]
            .map(String::from),
        )
        .unwrap();
        let layer = &args.layers[0];
        assert_eq!(layer.namespace, "bar");
        assert_eq!(layer.size, (0, 32));
        assert_eq!(layer.exclusive, 32);
        assert!(layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Left));
        assert!(parse_args(["--layer-size", "1x1"].map(String::from)).is_err());
    }
}
