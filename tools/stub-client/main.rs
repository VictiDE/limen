//! stub-client: the test fixture. A minimal Wayland client that shows
//! xdg toplevels filled with solid colours through wl_shm.
//!
//! ```text
//! stub-client [--window APP_ID=COLOR [--pattern NAME] [--material SPEC]...
//!             [--background-effect X,Y,W,H] ...] [--subsurface COLOR]
//!             [--subsurface-offset DX,DY] [--popup COLOR] [--duration SECONDS]
//!             [--layer NAMESPACE=COLOR [--layer-anchor EDGES] [--layer-size WxH]
//!              [--layer-exclusive N] [--layer-layer LAYER] [--layer-keyboard MODE]
//!              [--layer-output NAME] [--layer-remap SECONDS] [--layer-frames]
//!              [--pattern NAME]
//!              [--material SPEC]...] ...
//!             [--dmabuf [--dmabuf-format FOURCC]]
//!             [--gamma R,G,B [--gamma-output NAME]]
//!             [--watch toplevels|workspaces|pointer[,...]]
//! stub-client --cast window:APP_ID|output:NAME [--cast-png PATH] [--duration SECONDS]
//! stub-client --globals FILE
//! ```
//!
//! `--globals FILE` writes the interfaces of the globals limen offers this
//! client to FILE, one a line, and ends.
//!
//! COLOR is `rrggbb` or `aarrggbb` (straight alpha; the client premultiplies).
//! Opaque colours use `Xrgb8888` buffers, translucent ones `Argb8888`;
//! `00000000` gives a fully transparent window, for glass.
//!
//! Options after a `--window` apply to that window:
//!
//! - `--pattern stripes|showcase` paints a test picture instead of the
//!   colour: `stripes` has black and white vertical stripes 8 px wide in the
//!   top half and four colour blocks (red, green, blue, yellow) side by side
//!   in the bottom half; `showcase` is a colourful wallpaper with sharp
//!   detail, for looking at glass.
//! - `--material SPEC` adds a `limen_materials_v1` region, attached with the
//!   window's first buffer. SPEC is `key=value` pairs separated by `;`:
//!   `rect=X,Y,W,H` or `inset=N` (one is required; fractions allowed),
//!   `radius=R` or `radius=TL,TR,BR,BL`, `opacity=A`, `blur=SIGMA`,
//!   `refraction=DEPTH,WIDTH`, `frost=AMOUNT`, `tint=COLOR,AMOUNT`,
//!   `rim=INTENSITY,WIDTH`, and from version 3 `saturation=S` or
//!   `saturation=S,VIBRANCE` and `luminance=FLOOR,CEILING` (linear
//!   luminances, sent as the protocol's sRGB-encoded grey levels; both sent
//!   only when given), and from version 4 `group=G,FILLET` (the region joins
//!   the window's group number G with that fillet; groups are made in the
//!   order their numbers first appear), and from version 5 `shader=PATH`
//!   (a material shader made from that WGSL file, one per region, said
//!   `shader NAME ready` or `shader NAME failed MESSAGE` with NAME the
//!   file's name), `flags=animated+pointer` (either or both),
//!   `param=I,X,Y,Z,W` (repeatable) and `colour=I,AARRGGBB` (a parameter
//!   given as a colour; repeatable), and from version 7 `mask=W,H,PATH`
//!   (the region in the shape of a mask made from that file of W × H
//!   bytes of coverage, said `mask NAME ready` or `mask NAME failed
//!   MESSAGE` with NAME the file's name; `soft=S` makes it with a
//!   softness of S texels). `inset=N`
//!   covers the whole surface but N pixels at each side, and follows the
//!   surface's size: a new size sends the new shape in the same commit as
//!   the new buffer.
//! - `--background-effect X,Y,W,H` sets an `ext-background-effect-v1` blur
//!   region.
//! - `--min-size WxH` and `--max-size WxH` set the window's size hints
//!   (`xdg_toplevel.set_min_size`, `set_max_size`; 0 is no limit) with its
//!   first commit. `--min-size-after SECONDS,WxH` sets a new minimum that
//!   long after the window was first drawn, as an application that learns
//!   what it shows does (`min-size APP W H`).
//!
//! Every window honours the configured size, within its own size hints as
//! a toolkit keeps it (a configure below its minimum draws the minimum); a
//! configure of 0x0 gets 400x300. `--subsurface` puts a 64x64 synchronized subsurface at (16, 16)
//! of the first window, optionally moved by `wl_surface.offset`; `--popup`
//! opens a 120x80 xdg popup anchored at (40, 200) of the first window's
//! geometry once it is mapped.
//!
//! `--layer` opens a wlr-layer-shell surface; the options after it set its
//! anchor (comma-separated `top,bottom,left,right`), requested size (0 in a
//! dimension stretches between anchors), exclusive zone, layer
//! (`background`, `bottom`, `top`, `overlay`; default `top`), keyboard
//! interactivity (`none`, `exclusive`, `on_demand`) and output (the
//! `wl_output` whose name is NAME; default: the compositor chooses). It is
//! drawn at the size
//! the compositor configures. `--pattern` and `--material` after a `--layer`
//! apply to that layer surface as they do to a window (a wallpaper is a
//! background layer with a pattern, a glass bar a transparent layer with a
//! region). `--layer-remap SECONDS` unmaps the layer surface that long after
//! it was first drawn (a null buffer) and maps it again at once, as the
//! protocol says: a commit without a buffer, then a buffer once the
//! compositor configures it again (`layer-unmapped NAMESPACE`,
//! `layer-remap NAMESPACE`). `--layer-frames` makes the layer surface an
//! animating one: every commit asks for a frame callback, and each `done`
//! commits again with a new one, so one is always outstanding
//! (`layer-frame NAMESPACE` at the first `done`).
//!
//! `--layer-menu COLOR` gives the layer surface a menu: a 160x120 xdg
//! popup made without a parent and handed to the layer surface with
//! `zwlr_layer_surface_v1.get_popup`, anchored at `--menu-at X,Y` of the
//! layer surface (default 0,0), opening down and right (flipped and slid to
//! stay on the output). `--layer-submenu COLOR` gives the menu a submenu: a
//! 120x80 popup of the menu's popup (nested), anchored 8 px inside the
//! menu's right edge, 10 px down, opening right (flipped to the left at the
//! output's edge). By default both open as soon as their parent is drawn,
//! without grabs; `--submenu-order before|between|after` makes the
//! submenu's popup before the menu is handed to the layer surface, after
//! that but before the menu's first commit, or once the menu is drawn (the
//! default). `--menu-on-press` opens them on presses instead, with grabs: a
//! press on the layer surface opens the menu grabbing with that press, a
//! press on the menu the submenu with a nested grab. Escape on either
//! closes both, the submenu first (`--menu-parent-first`: the menu first,
//! which xdg-shell forbids), Left the submenu alone; `popup_done` closes
//! the popup it names. Their
//! names in events are `NAMESPACE/menu` and `NAMESPACE/submenu`
//! (`popup-configure NAME X Y W H`, `popup-done NAME`, `popup-closed NAME`).
//!
//! `--dmabuf` puts every buffer in GPU memory instead of wl_shm: a dmabuf
//! allocated and filled with Vulkan on the high-performance GPU (see
//! `gpu.rs`), with a modifier from the compositor's default
//! `zwp_linux_dmabuf_feedback_v1`, attached through `create_immed`. The
//! pixels are the same as with shm. The format is `ARGB8888` (`XRGB8888`
//! for opaque colours and patterns) unless `--dmabuf-format` names one of
//! `AR24`, `XR24`, `AB24`, `XB24`, `AB30`, `XB30`. The client exits with an
//! error if the compositor offers no dmabuf or the GPU cannot make one.
//!
//! `--gamma R,G,B` sets a gamma ramp (`wlr-gamma-control-unstable-v1`) on
//! every output, or only on the one named by `--gamma-output`: each
//! channel's encoded value scaled by its factor (0 to 1), as `wlsunset`
//! and `gammastep` make a warm white point (`1,0.8,0.6`; `0,0,0` is a black
//! screen). The table goes in a memfd of exactly the size the compositor
//! asks for. The ramp holds while the client runs; the compositor takes it
//! away when the client exits. Lines: `gamma-size OUTPUT N`,
//! `gamma-set OUTPUT`, `gamma-failed OUTPUT`. With `--gamma` the client
//! needs no window, and exits (status 0) when every control failed.
//!
//! `--watch WHAT` (comma separated; repeatable) lists what a bar or a
//! taskbar of another project sees, as `lswt` and `wlrctl` would, one line
//! per event: `toplevels` binds `wlr-foreign-toplevel-management` (`toplevel
//! N new`, `toplevel N title T`, `toplevel N app_id A`, `toplevel N state
//! [..]`, `toplevel N output NAME`, `toplevel N done`, `toplevel N closed`),
//! `workspaces` binds `ext-workspace-v1` (`group N`, `group N output NAME`,
//! `workspace N new`, `workspace N id ID`, `workspace N name NAME`,
//! `workspace N coordinates [..]`, `workspace N state BITS`, `workspace N
//! group G`, `workspace N removed`, `workspaces done`), `pointer` makes a
//! `limen_pointer_position_v1` watch (`pointer-output NAME X Y W H`,
//! `pointer X Y OUTPUT OX OY`). With `--watch` the client needs no window
//! and runs until stopped (or `--duration`).
//!
//! `--cast window:APP_ID` or `--cast output:NAME` shares that window or
//! output as a screen cast does, frame after frame, with no window of its
//! own (`cast.rs`; `--cast-png PATH` keeps the latest frame there).
//!
//! `--activate APP` asks (xdg-activation-v1) for the window APP of this
//! client to be activated when the client first gets keyboard focus, with a
//! token made with the serial of that keyboard enter (one the compositor
//! accepts); `--activate-without-serial APP` does the same with a token
//! made without a serial (one it does not).
//!
//! The client prints one line per event on stdout (`configure APP W H`,
//! `frame APP`, `popup-configure X Y W H`, `closed APP`,
//! `layer-configure NAMESPACE W H`, `keyboard-enter NAME`,
//! `keyboard-leave NAME`, `key NAME CODE pressed|released` with the Linux
//! key code, `pointer-enter NAME X Y`, `pointer-motion NAME X Y` (surface
//! coordinates), `pointer-leave NAME`, `button NAME CODE pressed|released`,
//! `axis NAME vertical|horizontal VALUE [v120 N]` (one line per axis and
//! pointer frame), where NAME is the app id or layer namespace, `materials NAME N`
//! once N regions are committed, `contrast normal|high fill RRGGBB`,
//! `activation-requested APP`, and with
//! `--dmabuf`, `dmabuf FOURCC MODIFIER` the first time a buffer with that
//! format and modifier is attached, e.g. `dmabuf XR24 0x300000000606015`)
//! and exits on
//! SIGTERM or SIGINT, after `--duration`, when every window was closed, or
//! when the compositor goes away.

mod cast;
// Shared with the dmabuf tests, which use more of it.
#[allow(dead_code)]
mod gpu;
#[path = "../../tests/support/vram.rs"]
mod vram;

use std::{
    cell::RefCell,
    collections::HashMap,
    io::Write,
    os::fd::{AsFd, OwnedFd},
    process::ExitCode,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use limen_protocols::materials::client::{
    limen_material_group_v1::LimenMaterialGroupV1,
    limen_material_manager_v1::{self, LimenMaterialManagerV1},
    limen_material_mask_v1::{self, LimenMaterialMaskV1},
    limen_material_region_v1::LimenMaterialRegionV1,
    limen_material_shader_v1::{self, LimenMaterialShaderV1},
    limen_surface_materials_v1::LimenSurfaceMaterialsV1,
};
use smithay::backend::allocator::Fourcc;
use wayland_client::protocol::wl_region::WlRegion;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_callback::{self, WlCallback},
        wl_compositor::WlCompositor,
        wl_keyboard::{self, WlKeyboard},
        wl_output::WlOutput,
        wl_pointer::{self, WlPointer},
        wl_registry::WlRegistry,
        wl_seat::{self, WlSeat},
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_subcompositor::WlSubcompositor,
        wl_subsurface::WlSubsurface,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::ExtBackgroundEffectManagerV1,
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_protocols::ext::workspace::v1::client::{
    ext_workspace_group_handle_v1::{self, ExtWorkspaceGroupHandleV1},
    ext_workspace_handle_v1::{self, ExtWorkspaceHandleV1},
    ext_workspace_manager_v1::{self, ExtWorkspaceManagerV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{self, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::xdg::{
    activation::v1::client::{
        xdg_activation_token_v1::{self, XdgActivationTokenV1},
        xdg_activation_v1::XdgActivationV1,
    },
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
use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
};
use wayland_protocols_wlr::gamma_control::v1::client::{
    zwlr_gamma_control_manager_v1::ZwlrGammaControlManagerV1,
    zwlr_gamma_control_v1::{self, ZwlrGammaControlV1},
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

/// A test picture for a window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pattern {
    Stripes,
    Showcase,
}

impl Pattern {
    fn parse(s: &str) -> Result<Self, String> {
        match s {
            "stripes" => Ok(Self::Stripes),
            "showcase" => Ok(Self::Showcase),
            other => Err(format!(
                "unknown pattern {other:?} (expected stripes or showcase)"
            )),
        }
    }
}

/// One `--material` region.
#[derive(Debug, Clone, PartialEq)]
struct MaterialSpec {
    rect: (f64, f64, f64, f64),
    /// Instead of `rect`: the surface's size less this at each side.
    inset: Option<f64>,
    radii: [f64; 4],
    opacity: f64,
    blur: f64,
    refraction: (f64, f64),
    frost: f64,
    tint: Option<(Argb, f64)>,
    rim: (f64, f64),
    /// Saturation and vibrance, if given (version 3).
    saturation: Option<(f64, f64)>,
    /// Luminance floor and ceiling, linear, if given (version 3).
    luminance: Option<(f64, f64)>,
    /// The window's group number and the fillet (version 4).
    group: Option<(u32, f64)>,
    /// A material shader's file and flags (version 5).
    shader: Option<(String, u32)>,
    /// Shader parameters: index and four numbers, or a colour.
    params: Vec<(u32, [f32; 4])>,
    colours: Vec<(u32, Argb)>,
    /// A mask's size and file of coverage (version 7).
    mask: Option<(u32, u32, String)>,
    /// Its height's blur in texels (0: none).
    soft: f64,
}

impl MaterialSpec {
    fn parse(spec: &str) -> Result<Self, String> {
        let bad = |what: &str| format!("bad {what} in material {spec:?}");
        let numbers = |v: &str, what: &str| -> Result<Vec<f64>, String> {
            v.split(',')
                .map(|n| n.trim().parse::<f64>().map_err(|_| bad(what)))
                .collect()
        };
        let mut out = Self {
            rect: (0.0, 0.0, 0.0, 0.0),
            inset: None,
            radii: [0.0; 4],
            opacity: 1.0,
            blur: 0.0,
            refraction: (0.0, 0.0),
            frost: 0.0,
            tint: None,
            rim: (0.0, 0.0),
            saturation: None,
            luminance: None,
            group: None,
            shader: None,
            params: Vec::new(),
            colours: Vec::new(),
            mask: None,
            soft: 0.0,
        };
        let mut has_rect = false;
        let mut flags = 0;
        for pair in spec.split(';').filter(|p| !p.trim().is_empty()) {
            let (key, value) = pair.split_once('=').ok_or_else(|| bad("pair"))?;
            match key.trim() {
                "rect" => {
                    let n = numbers(value, "rect")?;
                    let [x, y, w, h] = n[..] else {
                        return Err(bad("rect"));
                    };
                    out.rect = (x, y, w, h);
                    has_rect = true;
                }
                "inset" => {
                    out.inset = Some(numbers(value, "inset")?[0]);
                    has_rect = true;
                }
                "radius" => {
                    out.radii = match numbers(value, "radius")?[..] {
                        [r] => [r; 4],
                        [a, b, c, d] => [a, b, c, d],
                        _ => return Err(bad("radius")),
                    }
                }
                "opacity" => out.opacity = numbers(value, "opacity")?[0],
                "blur" => out.blur = numbers(value, "blur")?[0],
                "frost" => out.frost = numbers(value, "frost")?[0],
                "refraction" => {
                    let [d, w] = numbers(value, "refraction")?[..] else {
                        return Err(bad("refraction"));
                    };
                    out.refraction = (d, w);
                }
                "rim" => {
                    let [i, w] = numbers(value, "rim")?[..] else {
                        return Err(bad("rim"));
                    };
                    out.rim = (i, w);
                }
                "saturation" => {
                    out.saturation = match numbers(value, "saturation")?[..] {
                        [s] => Some((s, 0.0)),
                        [s, v] => Some((s, v)),
                        _ => return Err(bad("saturation")),
                    }
                }
                "luminance" => {
                    let [floor, ceiling] = numbers(value, "luminance")?[..] else {
                        return Err(bad("luminance"));
                    };
                    out.luminance = Some((floor, ceiling));
                }
                "group" => {
                    let [g, fillet] = numbers(value, "group")?[..] else {
                        return Err(bad("group"));
                    };
                    out.group = Some((g as u32, fillet));
                }
                "shader" => out.shader = Some((value.trim().to_string(), 0)),
                "mask" => {
                    let mut parts = value.splitn(3, ',');
                    let mut size = || -> Result<u32, String> {
                        parts
                            .next()
                            .and_then(|n| n.trim().parse::<u32>().ok())
                            .ok_or_else(|| bad("mask"))
                    };
                    let (w, h) = (size()?, size()?);
                    let path = parts.next().ok_or_else(|| bad("mask"))?;
                    out.mask = Some((w, h, path.trim().to_string()));
                }
                "soft" => {
                    out.soft = value.trim().parse().map_err(|_| bad("soft"))?;
                }
                "flags" => {
                    for f in value.split('+') {
                        flags |= match f.trim() {
                            "animated" => 1,
                            "pointer" => 2,
                            "paced" => 4,
                            _ => return Err(bad("flags")),
                        };
                    }
                }
                "param" => {
                    let [i, x, y, z, w] = numbers(value, "param")?[..] else {
                        return Err(bad("param"));
                    };
                    out.params
                        .push((i as u32, [x as f32, y as f32, z as f32, w as f32]));
                }
                "colour" => {
                    let (i, colour) = value.split_once(',').ok_or_else(|| bad("colour"))?;
                    let i = i.trim().parse::<u32>().map_err(|_| bad("colour"))?;
                    out.colours.push((i, Argb::parse(colour.trim())?));
                }
                "tint" => {
                    let (colour, amount) = value.split_once(',').ok_or_else(|| bad("tint"))?;
                    let amount = amount.trim().parse::<f64>().map_err(|_| bad("tint"))?;
                    out.tint = Some((Argb::parse(colour.trim())?, amount));
                }
                other => return Err(format!("unknown material key {other:?}")),
            }
        }
        if !has_rect {
            return Err(format!("material {spec:?} has no rect"));
        }
        if let Some((_, f)) = &mut out.shader {
            *f = flags;
        }
        Ok(out)
    }

    /// The region's rectangle on a surface of `size`.
    fn rect_on(&self, size: (i32, i32)) -> (f64, f64, f64, f64) {
        let (w, h) = (f64::from(size.0), f64::from(size.1));
        match self.inset {
            Some(n) => (n, n, (w - 2.0 * n).max(0.0), (h - 2.0 * n).max(0.0)),
            None => self.rect,
        }
    }

    fn set_shape(&self, region: &LimenMaterialRegionV1, size: (i32, i32)) {
        let (x, y, w, h) = self.rect_on(size);
        let [tl, tr, br, bl] = self.radii;
        region.set_rounded_rect(x, y, w, h, tl, tr, br, bl);
    }
}

/// What the arguments say about one window.
#[derive(Debug, Clone)]
struct WindowArgs {
    app_id: String,
    colour: Argb,
    pattern: Option<Pattern>,
    materials: Vec<MaterialSpec>,
    background_effect: Option<(i32, i32, i32, i32)>,
    /// `--min-size`, `--max-size` (0: no limit).
    min_size: (i32, i32),
    max_size: (i32, i32),
    /// `--min-size-after`: a new minimum, this long after the first draw.
    min_size_after: Option<(Duration, (i32, i32))>,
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
    pattern: Option<Pattern>,
    materials: Vec<MaterialSpec>,
    /// `--layer-output`: the name of the `wl_output` to put it on.
    output: Option<String>,
    /// `--layer-remap`: unmap this long after the first draw, then map
    /// again.
    remap: Option<Duration>,
    /// `--layer-frames`: always a frame callback outstanding.
    frames: bool,
    /// `--layer-menu`, `--layer-submenu`: the colours of its menu and the
    /// menu's submenu.
    menu: Option<Argb>,
    submenu: Option<Argb>,
    /// `--menu-at`: where the menu is anchored on the layer surface.
    menu_at: (i32, i32),
    /// `--submenu-order`.
    submenu_order: SubmenuOrder,
    /// `--menu-on-press`: menus open on presses, with grabs.
    menu_on_press: bool,
    /// `--menu-parent-first`: Escape destroys the menu before its submenu.
    menu_parent_first: bool,
}

/// When the submenu's popup is made, relative to the menu's adoption by
/// the layer surface (`--submenu-order`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SubmenuOrder {
    /// On the menu's popup before `get_popup` gives it its parent.
    Before,
    /// After `get_popup`, before the menu's first commit.
    Between,
    /// Once the menu is drawn.
    #[default]
    After,
}

#[derive(Debug, Default)]
struct Args {
    windows: Vec<WindowArgs>,
    subsurface: Option<Argb>,
    subsurface_offset: Option<(i32, i32)>,
    popup: Option<Argb>,
    duration: Option<Duration>,
    layers: Vec<LayerArgs>,
    /// Windows to ask activation for, and whether with a serial.
    activate: Vec<(String, bool)>,
    /// `--dmabuf`, with the `--dmabuf-format` if given.
    dmabuf: Option<Option<Fourcc>>,
    /// `--gamma`: the factor of each channel.
    gamma: Option<[f64; 3]>,
    /// `--gamma-output`: only this output.
    gamma_output: Option<String>,
    /// `--watch`: toplevels, workspaces, pointer.
    watch: Vec<String>,
    /// `--materials-version`: bind `limen_material_manager_v1` at most at
    /// this version (as an older client would).
    materials_version: Option<u32>,
    /// `--cast`: what to share, as a screen cast.
    cast: Option<cast::Target>,
    /// `--cast-png`: where the latest frame of the cast goes.
    cast_png: Option<std::path::PathBuf>,
    /// `--globals FILE`: write the globals limen offers (one interface a
    /// line) to FILE, then end.
    globals: Option<std::path::PathBuf>,
}

fn parse_pair<T: std::str::FromStr>(v: &str, separator: char) -> Option<(T, T)> {
    let (a, b) = v.split_once(separator)?;
    Some((a.parse().ok()?, b.parse().ok()?))
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
    let mut out = Args::default();
    // Whether the latest `--window` or `--layer` was a layer: `--material`
    // applies to that one.
    let mut layer_last = false;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let mut value = |name: &str| args.next().ok_or(format!("{name} needs a value"));
        match arg.as_str() {
            "--dmabuf" => out.dmabuf = Some(out.dmabuf.flatten()),
            "--globals" => out.globals = Some(std::path::PathBuf::from(value("--globals")?)),
            "--dmabuf-format" => {
                let v = value("--dmabuf-format")?;
                let code = v
                    .as_bytes()
                    .try_into()
                    .map(u32::from_le_bytes)
                    .map_err(|_| format!("{v:?} is not a fourcc"))?;
                let fourcc = Fourcc::try_from(code).map_err(|_| format!("unknown fourcc {v:?}"))?;
                if gpu::convert_bgra(&[0; 4], fourcc).is_err() {
                    return Err(format!("--dmabuf-format {v} is not supported"));
                }
                out.dmabuf = Some(Some(fourcc));
            }
            "--window" => {
                let v = value("--window")?;
                let (app_id, colour) = v
                    .split_once('=')
                    .ok_or(format!("--window wants APP_ID=COLOR, got {v:?}"))?;
                layer_last = false;
                out.windows.push(WindowArgs {
                    app_id: app_id.to_string(),
                    colour: Argb::parse(colour)?,
                    pattern: None,
                    materials: Vec::new(),
                    background_effect: None,
                    min_size: (0, 0),
                    max_size: (0, 0),
                    min_size_after: None,
                });
            }
            "--pattern" => {
                let pattern = Some(Pattern::parse(&value("--pattern")?)?);
                let target = if layer_last {
                    out.layers.last_mut().map(|l| &mut l.pattern)
                } else {
                    out.windows.last_mut().map(|w| &mut w.pattern)
                };
                *target.ok_or("--pattern comes after a --window or --layer")? = pattern;
            }
            "--materials-version" => {
                out.materials_version = Some(
                    value("--materials-version")?
                        .parse()
                        .map_err(|_| "--materials-version takes a number")?,
                );
            }
            "--material" => {
                let spec = MaterialSpec::parse(&value("--material")?)?;
                let materials = if layer_last {
                    out.layers.last_mut().map(|l| &mut l.materials)
                } else {
                    out.windows.last_mut().map(|w| &mut w.materials)
                };
                materials
                    .ok_or("--material comes after a --window or --layer")?
                    .push(spec);
            }
            "--background-effect" => {
                let v = value("--background-effect")?;
                let n: Vec<i32> = v
                    .split(',')
                    .map(|n| n.trim().parse().map_err(|_| format!("bad region {v:?}")))
                    .collect::<Result<_, _>>()?;
                let [x, y, w, h] = n[..] else {
                    return Err(format!("bad region {v:?}"));
                };
                out.windows
                    .last_mut()
                    .ok_or("--background-effect comes after a --window")?
                    .background_effect = Some((x, y, w, h));
            }
            option @ ("--min-size" | "--max-size") => {
                let v = value(option)?;
                let size =
                    parse_pair::<i32>(&v, 'x').ok_or(format!("{option} wants WxH, got {v:?}"))?;
                let window = out
                    .windows
                    .last_mut()
                    .ok_or(format!("{option} comes after a --window"))?;
                if option == "--min-size" {
                    window.min_size = size;
                } else {
                    window.max_size = size;
                }
            }
            "--min-size-after" => {
                let v = value("--min-size-after")?;
                let bad = || format!("--min-size-after wants SECONDS,WxH, got {v:?}");
                let (secs, size) = v.split_once(',').ok_or_else(bad)?;
                let secs: f64 = secs.trim().parse().map_err(|_| bad())?;
                let size = parse_pair::<i32>(size.trim(), 'x').ok_or_else(bad)?;
                out.windows
                    .last_mut()
                    .ok_or("--min-size-after comes after a --window")?
                    .min_size_after = Some((Duration::from_secs_f64(secs), size));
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
            "--activate" => out.activate.push((value("--activate")?, true)),
            "--activate-without-serial" => out
                .activate
                .push((value("--activate-without-serial")?, false)),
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
                layer_last = true;
                out.layers.push(LayerArgs {
                    namespace: namespace.to_string(),
                    colour: Argb::parse(colour)?,
                    anchor: zwlr_layer_surface_v1::Anchor::empty(),
                    size: (0, 0),
                    exclusive: 0,
                    layer: zwlr_layer_shell_v1::Layer::Top,
                    keyboard: zwlr_layer_surface_v1::KeyboardInteractivity::None,
                    pattern: None,
                    materials: Vec::new(),
                    output: None,
                    remap: None,
                    frames: false,
                    menu: None,
                    submenu: None,
                    menu_at: (0, 0),
                    submenu_order: SubmenuOrder::default(),
                    menu_on_press: false,
                    menu_parent_first: false,
                });
            }
            option @ ("--menu-on-press" | "--menu-parent-first") => {
                let layer = out
                    .layers
                    .last_mut()
                    .ok_or(format!("{option} needs a --layer before it"))?;
                match option {
                    "--menu-on-press" => layer.menu_on_press = true,
                    _ => layer.menu_parent_first = true,
                }
            }
            option @ ("--layer-menu" | "--layer-submenu" | "--menu-at" | "--submenu-order") => {
                let v = value(option)?;
                let layer = out
                    .layers
                    .last_mut()
                    .ok_or(format!("{option} needs a --layer before it"))?;
                match option {
                    "--layer-menu" => layer.menu = Some(Argb::parse(&v)?),
                    "--layer-submenu" => layer.submenu = Some(Argb::parse(&v)?),
                    "--menu-at" => {
                        layer.menu_at = parse_pair(&v, ',').ok_or(format!("bad point {v:?}"))?;
                    }
                    _ => {
                        layer.submenu_order = match v.as_str() {
                            "before" => SubmenuOrder::Before,
                            "between" => SubmenuOrder::Between,
                            "after" => SubmenuOrder::After,
                            other => return Err(format!("unknown submenu order {other:?}")),
                        };
                    }
                }
            }
            "--layer-frames" => {
                out.layers
                    .last_mut()
                    .ok_or("--layer-frames needs a --layer before it")?
                    .frames = true;
            }
            option @ ("--layer-anchor" | "--layer-size" | "--layer-exclusive" | "--layer-layer"
            | "--layer-keyboard" | "--layer-output" | "--layer-remap") => {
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
                    "--layer-output" => layer.output = Some(v),
                    "--layer-remap" => {
                        let secs: f64 = v.parse().map_err(|_| format!("bad remap {v:?}"))?;
                        layer.remap = Some(Duration::from_secs_f64(secs));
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
            "--gamma" => {
                let v = value("--gamma")?;
                let factors: Vec<f64> = v
                    .split(',')
                    .map(|f| f.parse::<f64>())
                    .collect::<Result<_, _>>()
                    .map_err(|_| format!("--gamma wants R,G,B, got {v:?}"))?;
                let [r, g, b] = factors[..] else {
                    return Err(format!("--gamma wants R,G,B, got {v:?}"));
                };
                if [r, g, b].iter().any(|f| !(0.0..=1.0).contains(f)) {
                    return Err(format!("--gamma factors are 0 to 1, got {v:?}"));
                }
                out.gamma = Some([r, g, b]);
            }
            "--gamma-output" => out.gamma_output = Some(value("--gamma-output")?),
            "--watch" => {
                for what in value("--watch")?.split(',') {
                    if !["toplevels", "workspaces", "pointer"].contains(&what) {
                        return Err(format!(
                            "--watch takes toplevels, workspaces, pointer; got {what:?}"
                        ));
                    }
                    out.watch.push(what.to_string());
                }
            }
            "--cast" => out.cast = Some(cast::Target::parse(&value("--cast")?)?),
            "--cast-png" => out.cast_png = Some(value("--cast-png")?.into()),
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    if out.cast.is_some() {
        if !(out.windows.is_empty()
            && out.layers.is_empty()
            && out.gamma.is_none()
            && out.watch.is_empty())
        {
            return Err(
                "--cast shares what is there: no --window, --layer, --gamma or --watch with it"
                    .into(),
            );
        }
        return Ok(out);
    }
    if out.cast_png.is_some() {
        return Err("--cast-png goes with --cast".into());
    }
    if out.windows.is_empty()
        && out.layers.is_empty()
        && out.gamma.is_none()
        && out.watch.is_empty()
        && out.globals.is_none()
    {
        return Err(
            "at least one --window APP_ID=COLOR, --layer NAMESPACE=COLOR or --gamma R,G,B is needed"
                .to_string(),
        );
    }
    Ok(out)
}

struct Window {
    app_id: String,
    colour: Argb,
    pattern: Option<Pattern>,
    materials: Vec<MaterialSpec>,
    background_effect: Option<(i32, i32, i32, i32)>,
    /// Set once the regions are created and committed.
    material_objects: Option<(LimenSurfaceMaterialsV1, Vec<LimenMaterialRegionV1>)>,
    effect_object: Option<ExtBackgroundEffectSurfaceV1>,
    surface: WlSurface,
    xdg_surface: XdgSurface,
    toplevel: XdgToplevel,
    decoration: Option<ZxdgToplevelDecorationV1>,
    pending_size: (i32, i32),
    size: Option<(i32, i32)>,
    mapped: bool,
    closed: bool,
    /// Its size hints now (0: no limit).
    min_size: (i32, i32),
    max_size: (i32, i32),
    /// `--min-size-after`: the new minimum, and when it is due once drawn.
    min_size_after: Option<(Duration, (i32, i32))>,
    min_size_at: Option<Instant>,
}

struct Layer {
    args: LayerArgs,
    surface: WlSurface,
    layer_surface: ZwlrLayerSurfaceV1,
    size: Option<(i32, i32)>,
    /// Set once the regions are created and committed.
    material_objects: Option<(LimenSurfaceMaterialsV1, Vec<LimenMaterialRegionV1>)>,
    closed: bool,
    /// `--layer-remap`: when to unmap, once drawn; done once.
    remap_at: Option<Instant>,
    remapped: bool,
    /// `--layer-frames`: a `done` was seen.
    framed: bool,
    /// `--layer-menu` and `--layer-submenu`, while open.
    menu: Option<MenuPopup>,
    submenu: Option<MenuPopup>,
}

/// A menu or submenu of a layer surface.
struct MenuPopup {
    surface: WlSurface,
    xdg_surface: XdgSurface,
    popup: XdgPopup,
    pending_size: (i32, i32),
    size: Option<(i32, i32)>,
}

impl MenuPopup {
    fn destroy(self) {
        self.popup.destroy();
        self.xdg_surface.destroy();
        self.surface.destroy();
    }
}

/// User data of a layer surface's menu objects: the layer's index and
/// whether it is the submenu.
#[derive(Debug, Clone, Copy)]
struct MenuTag {
    layer: usize,
    sub: bool,
}

const MENU_SIZE: (i32, i32) = (160, 120);
const SUBMENU_SIZE: (i32, i32) = (120, 80);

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
    material_manager: Option<LimenMaterialManagerV1>,
    effect_manager: Option<ExtBackgroundEffectManagerV1>,
    layers: Vec<Layer>,
    _keyboard: Option<WlKeyboard>,
    seat: Option<WlSeat>,
    activation: Option<XdgActivationV1>,
    /// Activations still to ask for, on the first keyboard enter.
    activate: Vec<(String, bool)>,
    /// Name (app id or namespace) of the surface with keyboard focus.
    keyboard_focus: Option<String>,
    _pointer: Option<WlPointer>,
    /// Name of the surface under the pointer.
    pointer_focus: Option<String>,
    /// The surface under the pointer.
    pointer_surface: Option<WlSurface>,
    /// Axis values and wheel steps of the pointer frame being read.
    axis: [(f64, Option<i32>); 2],
    failed: Option<String>,
    /// With `--dmabuf`: where buffers come from.
    gpu: Option<GpuBuffers>,
    /// `--gamma`: the factors and a control per output.
    gamma: Option<[f64; 3]>,
    gamma_controls: Vec<GammaControl>,
    /// `--watch`: something is watched (the client runs until stopped),
    /// and the outputs' names by their `wl_output` protocol id.
    watching: bool,
    output_names: Vec<(u32, String)>,
}

/// `--gamma`: one output's control.
struct GammaControl {
    output: String,
    _object: ZwlrGammaControlV1,
    failed: bool,
}

/// `--dmabuf`: the GPU, the compositor's formats and the live buffers.
struct GpuBuffers {
    allocator: gpu::GpuAllocator,
    dmabuf: ZwpLinuxDmabufV1,
    /// The format to use, or `None` for ARGB8888/XRGB8888 by opacity.
    format: Option<Fourcc>,
    /// Format and modifier pairs of the default feedback's tranches.
    offered: Vec<(u32, u64)>,
    /// Buffers until the compositor releases them.
    live: RefCell<HashMap<wayland_client::backend::ObjectId, gpu::GpuBuffer>>,
    /// Surfaces whose first dmabuf was announced.
    announced: RefCell<Vec<String>>,
}

/// Collects the default dmabuf feedback.
#[derive(Default)]
struct Feedback {
    table: Vec<(u32, u64)>,
    offered: Vec<(u32, u64)>,
    done: bool,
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
    if let Some(target) = args.cast {
        return cast::run(target, args.cast_png, stop, args.duration);
    }

    let conn = Connection::connect_to_env().map_err(|e| format!("cannot connect: {e}"))?;
    let (globals, mut queue): (GlobalList, EventQueue<App>) =
        registry_queue_init(&conn).map_err(|e| format!("registry: {e}"))?;
    if let Some(path) = &args.globals {
        let mut list: Vec<String> = globals
            .contents()
            .clone_list()
            .into_iter()
            .map(|g| g.interface)
            .collect();
        list.sort();
        list.dedup();
        // Written whole, then renamed: the reader never sees half of it.
        let part = path.with_extension("part");
        std::fs::write(&part, list.join("\n") + "\n").map_err(|e| e.to_string())?;
        std::fs::rename(&part, path).map_err(|e| e.to_string())?;
        return Ok(());
    }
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
    // Version 4 only for groups: the other tests see the client they did.
    let wants_groups = args
        .windows
        .iter()
        .flat_map(|w| &w.materials)
        .chain(args.layers.iter().flat_map(|l| &l.materials))
        .any(|m| m.group.is_some());
    // Version 5 only for shaders.
    let wants_shaders = args
        .windows
        .iter()
        .flat_map(|w| &w.materials)
        .chain(args.layers.iter().flat_map(|l| &l.materials))
        .any(|m| m.shader.is_some() || m.mask.is_some());
    let material_manager: Option<LimenMaterialManagerV1> = globals
        .bind(
            &qh,
            if let Some(v) = args.materials_version {
                1..=v.max(1)
            } else if wants_shaders {
                1..=limen_protocols::materials::VERSION
            } else if wants_groups {
                1..=4
            } else {
                1..=3
            },
            (),
        )
        .ok();
    let effect_manager: Option<ExtBackgroundEffectManagerV1> = globals.bind(&qh, 1..=1, ()).ok();
    let wants_materials = args.windows.iter().any(|w| !w.materials.is_empty())
        || args.layers.iter().any(|l| !l.materials.is_empty());
    if wants_materials && material_manager.is_none() {
        return Err("the compositor has no limen_material_manager_v1".to_string());
    }
    if args.windows.iter().any(|w| w.background_effect.is_some()) && effect_manager.is_none() {
        return Err("the compositor has no ext_background_effect_manager_v1".to_string());
    }
    let seat: Option<WlSeat> = globals.bind(&qh, 1..=8, ()).ok();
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
        .map(|(index, window)| {
            let app_id = &window.app_id;
            let surface = compositor.create_surface(&qh, ());
            let xdg_surface = wm_base.get_xdg_surface(&surface, &qh, index);
            let toplevel = xdg_surface.get_toplevel(&qh, index);
            toplevel.set_app_id(app_id.clone());
            toplevel.set_title(format!("stub {app_id}"));
            if window.min_size != (0, 0) {
                toplevel.set_min_size(window.min_size.0, window.min_size.1);
            }
            if window.max_size != (0, 0) {
                toplevel.set_max_size(window.max_size.0, window.max_size.1);
            }
            let decoration = decorations.as_ref().map(|manager| {
                let decoration = manager.get_toplevel_decoration(&toplevel, &qh, index);
                decoration.set_mode(zxdg_toplevel_decoration_v1::Mode::ServerSide);
                decoration
            });
            surface.commit();
            Window {
                app_id: app_id.clone(),
                colour: window.colour,
                pattern: window.pattern,
                materials: window.materials.clone(),
                background_effect: window.background_effect,
                material_objects: None,
                effect_object: None,
                surface,
                xdg_surface,
                toplevel,
                decoration,
                pending_size: (0, 0),
                size: None,
                mapped: false,
                closed: false,
                min_size: window.min_size,
                max_size: window.max_size,
                min_size_after: window.min_size_after,
                min_size_at: None,
            }
        })
        .collect();

    // Outputs by name, for `--layer-output`.
    let outputs = if args.layers.iter().any(|l| l.output.is_some()) {
        output_names(&conn, &globals)?
    } else {
        Vec::new()
    };
    let layers = args
        .layers
        .iter()
        .enumerate()
        .map(|(index, layer)| {
            let shell = layer_shell.as_ref().unwrap();
            let surface = compositor.create_surface(&qh, ());
            let output = layer.output.as_ref().and_then(|name| {
                outputs
                    .iter()
                    .find(|(_, n)| n.as_deref() == Some(name.as_str()))
                    .map(|(o, _)| o.clone())
            });
            if let Some(name) = &layer.output
                && output.is_none()
            {
                say(format_args!("no output {name}"));
            }
            let layer_surface = shell.get_layer_surface(
                &surface,
                output.as_ref(),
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
                material_objects: None,
                closed: false,
                remap_at: None,
                remapped: false,
                framed: false,
                menu: None,
                submenu: None,
            }
        })
        .collect();

    let keyboard = seat.as_ref().map(|seat| seat.get_keyboard(&qh, ()));
    let activation: Option<XdgActivationV1> = if args.activate.is_empty() {
        None
    } else {
        Some(
            globals
                .bind(&qh, 1..=1, ())
                .map_err(bind_err("xdg_activation_v1"))?,
        )
    };
    let pointer = seat.as_ref().map(|seat| seat.get_pointer(&qh, ()));
    let gpu = match args.dmabuf {
        Some(format) => Some(open_gpu(&conn, &globals, &qh, format)?),
        None => None,
    };

    // `--gamma`: a control per output (or the one named).
    let gamma_manager: Option<ZwlrGammaControlManagerV1> = match args.gamma {
        Some(_) => Some(
            globals
                .bind(&qh, 1..=1, ())
                .map_err(bind_err("zwlr_gamma_control_manager_v1"))?,
        ),
        None => None,
    };
    let mut gamma_controls = Vec::new();
    if let Some(manager) = &gamma_manager {
        for (output, name) in output_names(&conn, &globals)? {
            let name = name.unwrap_or_else(|| "?".to_string());
            if args.gamma_output.as_ref().is_some_and(|n| *n != name) {
                continue;
            }
            let index = gamma_controls.len();
            gamma_controls.push(GammaControl {
                output: name,
                _object: manager.get_gamma_control(&output, &qh, index),
                failed: false,
            });
        }
        if gamma_controls.is_empty() {
            return Err("no output to set a gamma ramp on".to_string());
        }
    }

    // `--watch`: what bars and taskbars of other projects see.
    let watched_names: Vec<(u32, String)> = if args.watch.is_empty() {
        Vec::new()
    } else {
        output_names(&conn, &globals)?
            .into_iter()
            .map(|(o, n)| (o.id().protocol_id(), n.unwrap_or_else(|| "?".to_string())))
            .collect()
    };
    for what in &args.watch {
        match what.as_str() {
            "toplevels" => {
                let _: ZwlrForeignToplevelManagerV1 = globals
                    .bind(&qh, 1..=3, ())
                    .map_err(bind_err("zwlr_foreign_toplevel_manager_v1"))?;
            }
            "workspaces" => {
                let _: ExtWorkspaceManagerV1 = globals
                    .bind(&qh, 1..=1, ())
                    .map_err(bind_err("ext_workspace_manager_v1"))?;
            }
            _ => {
                let manager: limen_protocols::pointer_position::client::limen_pointer_position_manager_v1::LimenPointerPositionManagerV1 = globals
                    .bind(&qh, 1..=1, ())
                    .map_err(bind_err("limen_pointer_position_manager_v1"))?;
                manager.get_watch(&qh, ());
            }
        }
    }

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
        material_manager,
        effect_manager,
        layers,
        _keyboard: keyboard,
        seat,
        activation,
        activate: args.activate.clone(),
        keyboard_focus: None,
        _pointer: pointer,
        pointer_focus: None,
        pointer_surface: None,
        axis: [(0.0, None); 2],
        failed: None,
        gpu,
        gamma: args.gamma,
        gamma_controls,
        watching: !args.watch.is_empty(),
        output_names: watched_names,
    };

    let deadline = args.duration.map(|d| Instant::now() + d);
    loop {
        if stop.load(Ordering::Relaxed)
            || deadline.is_some_and(|d| Instant::now() >= d)
            || (!app.watching
                && app.windows.iter().all(|w| w.closed)
                && app.layers.iter().all(|l| l.closed)
                && app.gamma_controls.iter().all(|c| c.failed))
        {
            break;
        }
        if let Some(message) = app.failed.take() {
            return Err(message);
        }
        app.remap_layers();
        app.change_hints(&qh);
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
    let pixel = colour.pixel_bytes();
    let row: Vec<u8> = pixel
        .iter()
        .copied()
        .cycle()
        .take((w * 4) as usize)
        .collect();
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for _ in 0..h {
        data.extend_from_slice(&row);
    }
    shm_buffer(app, qh, size, &data, colour.opaque())
}

/// Creates an opaque buffer of `size` showing `pattern`.
fn pattern_buffer(
    app: &App,
    qh: &QueueHandle<App>,
    size: (i32, i32),
    pattern: Pattern,
) -> Result<WlBuffer, String> {
    let (w, h) = size;
    let mut data = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let [r, g, b] = match pattern {
                Pattern::Stripes => stripes_pixel(x, y, w, h),
                Pattern::Showcase => showcase_pixel(x, y, w, h),
            };
            data.extend_from_slice(&[b, g, r, 255]);
        }
    }
    shm_buffer(app, qh, size, &data, true)
}

/// The `stripes` pattern: black and white stripes 8 px wide over the top
/// half, red, green, blue and yellow blocks over the bottom half.
fn stripes_pixel(x: i32, y: i32, w: i32, h: i32) -> [u8; 3] {
    if y < h / 2 {
        if x % 16 < 8 {
            [0, 0, 0]
        } else {
            [255, 255, 255]
        }
    } else {
        match (x * 4 / w.max(1)).min(3) {
            0 => [255, 0, 0],
            1 => [0, 255, 0],
            2 => [0, 0, 255],
            _ => [255, 255, 0],
        }
    }
}

fn srgb_to_linear(c: f32) -> f32 {
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

fn hex_linear(rgb: u32) -> [f32; 3] {
    [16, 8, 0].map(|s| srgb_to_linear(((rgb >> s) & 0xff) as f32 / 255.0))
}

/// The `showcase` pattern: a colourful wallpaper (a four-colour gradient
/// with soft glowing blobs) with sharp things on it: a sun, stripes, a
/// checkerboard, a thin grid and rows of "text".
fn showcase_pixel(x: i32, y: i32, w: i32, h: i32) -> [u8; 3] {
    let (fx, fy) = (x as f32 / w as f32, y as f32 / h as f32);
    let corners = [0x14_1e_5c, 0xb8_2a_78, 0xf2_9a_38, 0x0f_8f_8a].map(hex_linear);
    let mut c = [0.0f32; 3];
    for i in 0..3 {
        let top = corners[0][i] * (1.0 - fx) + corners[1][i] * fx;
        let bottom = corners[3][i] * (1.0 - fx) + corners[2][i] * fx;
        c[i] = top * (1.0 - fy) + bottom * fy;
    }
    let scale = h as f32;
    let mut glow = |cx: f32, cy: f32, radius: f32, colour: u32, strength: f32| {
        let (dx, dy) = ((fx - cx) * w as f32 / scale, fy - cy);
        let d2 = (dx * dx + dy * dy) / (radius * radius);
        let k = strength * (-d2).exp();
        let colour = hex_linear(colour);
        for i in 0..3 {
            c[i] = c[i] * (1.0 - k) + colour[i] * k;
        }
    };
    glow(0.22, 0.30, 0.22, 0x38_d8_ff, 0.85);
    glow(0.70, 0.68, 0.26, 0xff_4f_9a, 0.75);
    glow(0.86, 0.22, 0.16, 0xff_e0_4a, 0.9);
    glow(0.45, 0.85, 0.18, 0x7c_ff_8a, 0.6);

    let mut put = |rgb: [f32; 3], k: f32| {
        for i in 0..3 {
            c[i] = c[i] * (1.0 - k) + rgb[i] * k;
        }
    };
    let px = |v: f32| v * scale;
    let (xf, yf) = (x as f32, y as f32);
    // A sharp sun.
    let (sx, sy, sr) = (fx * 0.0 + w as f32 * 0.62, px(0.24), px(0.085));
    let d = ((xf - sx).powi(2) + (yf - sy).powi(2)).sqrt();
    put(hex_linear(0xff_f4_d6), (sr - d + 0.5).clamp(0.0, 1.0));
    // Diagonal black and white stripes in a band.
    if yf > px(0.56) && yf < px(0.72) && xf > w as f32 * 0.05 && xf < w as f32 * 0.36 {
        let stripe = ((xf + yf) / px(0.018)).floor() as i32 % 2 == 0;
        put(if stripe { [0.0; 3] } else { [1.0; 3] }, 0.92);
    }
    // A checkerboard.
    if yf > px(0.08) && yf < px(0.34) && xf > w as f32 * 0.38 && xf < w as f32 * 0.52 {
        let cell = px(0.03);
        let on = ((xf / cell).floor() as i32 + (yf / cell).floor() as i32) % 2 == 0;
        put(if on { [0.9; 3] } else { [0.02; 3] }, 1.0);
    }
    // A thin white grid over the right part.
    if xf > w as f32 * 0.58 && yf > px(0.45) {
        let cell = px(0.05);
        if (xf % cell) < 1.0 || (yf % cell) < 1.0 {
            put([1.0; 3], 0.7);
        }
    }
    // Rows of "text": short bars of varying length.
    let (tx0, ty0) = (w as f32 * 0.06, px(0.80));
    if xf > tx0 && xf < w as f32 * 0.40 && yf > ty0 && yf < px(0.97) {
        let line = px(0.034);
        let row = ((yf - ty0) / line).floor() as i32;
        let in_row = (yf - ty0) % line;
        if in_row > line * 0.25 && in_row < line * 0.7 {
            let word = ((xf - tx0) / px(0.05)).floor() as i32;
            let len = 0.35 + 0.6 * hash01(row * 97 + word * 13);
            let at = ((xf - tx0) % px(0.05)) / px(0.05);
            if at < len {
                put([0.97; 3], 0.95);
            }
        }
    }
    c.map(|v| (linear_to_srgb(v) * 255.0).round() as u8)
}

fn hash01(n: i32) -> f32 {
    let mut v = n as u32;
    v = v.wrapping_mul(747_796_405).wrapping_add(2_891_336_453);
    v = ((v >> ((v >> 28) + 4)) ^ v).wrapping_mul(277_803_737);
    v = (v >> 22) ^ v;
    (v % 10_000) as f32 / 10_000.0
}

/// Opens the GPU and reads the compositor's default dmabuf feedback.
fn open_gpu(
    conn: &Connection,
    globals: &GlobalList,
    qh: &QueueHandle<App>,
    format: Option<Fourcc>,
) -> Result<GpuBuffers, String> {
    let dmabuf: ZwpLinuxDmabufV1 = globals
        .bind(qh, 4..=5, ())
        .map_err(|e| format!("zwp_linux_dmabuf_v1 (version 4 or later): {e}"))?;
    let mut queue = conn.new_event_queue::<Feedback>();
    let feedback = dmabuf.get_default_feedback(&queue.handle(), ());
    let mut state = Feedback::default();
    while !state.done {
        queue
            .blocking_dispatch(&mut state)
            .map_err(|e| format!("reading the dmabuf feedback: {e}"))?;
    }
    feedback.destroy();
    // Less than the tests wait for a window (30 s), so that they see why.
    let allocator = gpu::GpuAllocator::new(std::time::Duration::from_secs(20))?;
    Ok(GpuBuffers {
        allocator,
        dmabuf,
        format,
        offered: state.offered,
        live: RefCell::new(HashMap::new()),
        announced: RefCell::new(Vec::new()),
    })
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for Feedback {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwp_linux_dmabuf_feedback_v1::Event;
        match event {
            Event::FormatTable { fd, size } => match gpu::read_format_table(&fd, size) {
                Ok(table) => state.table = table,
                Err(message) => eprintln!("stub-client: {message}"),
            },
            Event::TrancheFormats { indices } => {
                for index in indices.as_chunks::<2>().0 {
                    let index = u16::from_ne_bytes([index[0], index[1]]) as usize;
                    if let Some(entry) = state.table.get(index) {
                        state.offered.push(*entry);
                    }
                }
            }
            Event::Done => state.done = true,
            _ => {}
        }
    }
}

delegate_noop!(Feedback: ignore ZwpLinuxDmabufV1);
delegate_noop!(App: ignore ZwpLinuxDmabufV1);
delegate_noop!(App: ignore ZwpLinuxBufferParamsV1);

/// Creates a dmabuf buffer from B, G, R, A rows without padding.
fn dmabuf_buffer(
    gpu: &GpuBuffers,
    qh: &QueueHandle<App>,
    size: (i32, i32),
    data: &[u8],
    opaque: bool,
) -> Result<(WlBuffer, Fourcc, u64), String> {
    let fourcc = gpu.format.unwrap_or(if opaque {
        Fourcc::Xrgb8888
    } else {
        Fourcc::Argb8888
    });
    let modifiers: Vec<u64> = gpu
        .offered
        .iter()
        .filter(|(f, _)| *f == fourcc as u32)
        .map(|(_, m)| *m)
        .collect();
    let mut buffer = gpu
        .allocator
        .allocate(fourcc, &modifiers, (size.0 as u32, size.1 as u32))?;
    gpu.allocator
        .write(&mut buffer, &gpu::convert_bgra(data, fourcc)?)?;
    let params = gpu.dmabuf.create_params(qh, ());
    for (index, plane) in buffer.planes.iter().enumerate() {
        params.add(
            buffer.fd.as_fd(),
            index as u32,
            plane.offset,
            plane.stride,
            (buffer.modifier >> 32) as u32,
            buffer.modifier as u32,
        );
    }
    let wl_buffer = params.create_immed(
        size.0,
        size.1,
        fourcc as u32,
        zwp_linux_buffer_params_v1::Flags::empty(),
        qh,
        (),
    );
    params.destroy();
    let modifier = buffer.modifier;
    gpu.live.borrow_mut().insert(wl_buffer.id(), buffer);
    Ok((wl_buffer, fourcc, modifier))
}

/// Creates a buffer from B, G, R, A rows without padding: wl_shm, or a
/// dmabuf with `--dmabuf`.
fn shm_buffer(
    app: &App,
    qh: &QueueHandle<App>,
    size: (i32, i32),
    data: &[u8],
    opaque: bool,
) -> Result<WlBuffer, String> {
    if let Some(gpu) = &app.gpu {
        let (buffer, fourcc, modifier) = dmabuf_buffer(gpu, qh, size, data, opaque)?;
        let line = format!("{fourcc} {modifier:#x}");
        let mut announced = gpu.announced.borrow_mut();
        if !announced.contains(&line) {
            say(format_args!("dmabuf {line}"));
            announced.push(line);
        }
        return Ok(buffer);
    }
    let (w, h) = size;
    let stride = w * 4;
    let len = (stride * h) as usize;
    let fd: OwnedFd = rustix::fs::memfd_create("stub-client", rustix::fs::MemfdFlags::CLOEXEC)
        .map_err(|e| format!("memfd_create: {e}"))?;
    let mut file = std::fs::File::from(fd);
    file.write_all(data)
        .map_err(|e| format!("writing the buffer: {e}"))?;

    let format = if opaque {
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
        // Within its own hints, as a toolkit keeps a window.
        let within = |v: i32, min: i32, max: i32| {
            let v = if max > 0 { v.min(max) } else { v };
            v.max(min)
        };
        let (w, h) = (
            within(w, window.min_size.0, window.max_size.0),
            within(h, window.min_size.1, window.max_size.1),
        );
        if window.size == Some((w, h)) {
            // Same size: the old buffer still fits, only the ack is new.
            window.surface.commit();
            return;
        }
        let buffer = match window.pattern {
            Some(pattern) => pattern_buffer(self, qh, (w, h), pattern),
            None => solid_buffer(self, qh, (w, h), window.colour),
        };
        let buffer = match buffer {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        if index == 0 && self.subsurface.is_none() {
            self.create_subsurface(qh);
        }
        // Materials go with the first buffer, in the same commit; regions
        // that follow the size get their new shape with every new buffer.
        let announce = self.attach_materials(index, (w, h), qh);
        let window = &mut self.windows[index];
        if announce.is_none()
            && let Some((_, regions)) = &window.material_objects
        {
            for (spec, region) in window.materials.iter().zip(regions) {
                if spec.inset.is_some() {
                    spec.set_shape(region, (w, h));
                }
            }
        }
        window.surface.attach(Some(&buffer), 0, 0);
        window.surface.damage_buffer(0, 0, w, h);
        window.surface.frame(qh, index);
        window.surface.commit();
        window.size = Some((w, h));
        if let Some(count) = announce {
            say(format_args!("materials {} {count}", window.app_id));
        }
        let first_map = !window.mapped;
        window.mapped = true;
        if first_map && let Some((after, _)) = window.min_size_after {
            window.min_size_at = Some(Instant::now() + after);
        }
        if index == 0 && first_map {
            self.create_popup(qh);
        }
    }

    /// Creates the window's material regions and background effect, if it
    /// asks for them and has none yet; they apply with the next commit.
    /// Returns the number of regions created.
    fn attach_materials(
        &mut self,
        index: usize,
        size: (i32, i32),
        qh: &QueueHandle<App>,
    ) -> Option<usize> {
        let window = &self.windows[index];
        let wanted = window
            .background_effect
            .filter(|_| window.effect_object.is_none());
        if let (Some((x, y, w, h)), Some(manager)) = (wanted, &self.effect_manager) {
            let effect = manager.get_background_effect(&self.windows[index].surface, qh, ());
            let region: WlRegion = self.compositor.create_region(qh, ());
            region.add(x, y, w, h);
            effect.set_blur_region(Some(&region));
            region.destroy();
            self.windows[index].effect_object = Some(effect);
        }
        let window = &self.windows[index];
        if window.materials.is_empty() || window.material_objects.is_some() {
            return None;
        }
        let manager = self.material_manager.as_ref()?;
        let (materials, regions) =
            create_regions(manager, &window.surface, &window.materials, size, qh);
        let count = regions.len();
        self.windows[index].material_objects = Some((materials, regions));
        Some(count)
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
            if layer.args.frames {
                layer.surface.frame(qh, LayerFrame(index));
            }
            layer.surface.commit();
            return;
        }
        let buffer = match layer.args.pattern {
            Some(pattern) => pattern_buffer(self, qh, size, pattern),
            None => solid_buffer(self, qh, size, layer.args.colour),
        };
        let buffer = match buffer {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        // Materials go with the first buffer, in the same commit.
        let announce = self.attach_layer_materials(index, size, qh);
        let layer = &mut self.layers[index];
        layer.surface.attach(Some(&buffer), 0, 0);
        layer.surface.damage_buffer(0, 0, size.0, size.1);
        if layer.args.frames {
            layer.surface.frame(qh, LayerFrame(index));
        }
        layer.surface.commit();
        layer.size = Some(size);
        if !layer.remapped
            && layer.remap_at.is_none()
            && let Some(after) = layer.args.remap
        {
            layer.remap_at = Some(Instant::now() + after);
        }
        if let Some(count) = announce {
            say(format_args!("materials {} {count}", layer.args.namespace));
        }
        let layer = &self.layers[index];
        if layer.menu.is_none() && !layer.args.menu_on_press && layer.args.menu.is_some() {
            self.open_menu(index, None, qh);
        }
    }

    /// Opens the menu of layer `index` (`--layer-menu`), grabbing with
    /// `grab` (a press's serial) if given; the submenu too, when
    /// `--submenu-order` makes it before the menu's first commit.
    fn open_menu(&mut self, index: usize, grab: Option<u32>, qh: &QueueHandle<App>) {
        let args = self.layers[index].args.clone();
        let positioner: XdgPositioner = self.wm_base.create_positioner(qh, ());
        positioner.set_size(MENU_SIZE.0, MENU_SIZE.1);
        positioner.set_anchor_rect(args.menu_at.0, args.menu_at.1, 1, 1);
        positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        positioner.set_constraint_adjustment(
            xdg_positioner::ConstraintAdjustment::FlipY
                | xdg_positioner::ConstraintAdjustment::SlideX
                | xdg_positioner::ConstraintAdjustment::SlideY,
        );
        let tag = MenuTag {
            layer: index,
            sub: false,
        };
        let surface = self.compositor.create_surface(qh, ());
        let xdg_surface = self.wm_base.get_xdg_surface(&surface, qh, tag);
        let popup = xdg_surface.get_popup(None, &positioner, qh, tag);
        positioner.destroy();
        self.layers[index].menu = Some(MenuPopup {
            surface,
            xdg_surface,
            popup,
            pending_size: MENU_SIZE,
            size: None,
        });
        let early = args.submenu.is_some() && !args.menu_on_press;
        if early && args.submenu_order == SubmenuOrder::Before {
            self.open_submenu(index, None, qh, false);
        }
        let layer = &self.layers[index];
        let menu = layer.menu.as_ref().unwrap();
        layer.layer_surface.get_popup(&menu.popup);
        if let (Some(serial), Some(seat)) = (grab, &self.seat) {
            menu.popup.grab(seat, serial);
        }
        if early && args.submenu_order == SubmenuOrder::Between {
            self.open_submenu(index, None, qh, false);
        }
        self.layers[index].menu.as_ref().unwrap().surface.commit();
        if let Some(submenu) = &self.layers[index].submenu {
            submenu.surface.commit();
        }
    }

    /// Opens the submenu of layer `index`'s menu, grabbing with `grab` if
    /// given; committed now if `commit`.
    fn open_submenu(
        &mut self,
        index: usize,
        grab: Option<u32>,
        qh: &QueueHandle<App>,
        commit: bool,
    ) {
        let Some(menu) = &self.layers[index].menu else {
            return;
        };
        let positioner: XdgPositioner = self.wm_base.create_positioner(qh, ());
        positioner.set_size(SUBMENU_SIZE.0, SUBMENU_SIZE.1);
        positioner.set_anchor_rect(MENU_SIZE.0 - 8, 10, 1, 1);
        positioner.set_anchor(xdg_positioner::Anchor::TopLeft);
        positioner.set_gravity(xdg_positioner::Gravity::BottomRight);
        positioner.set_constraint_adjustment(
            xdg_positioner::ConstraintAdjustment::FlipX
                | xdg_positioner::ConstraintAdjustment::SlideY,
        );
        let tag = MenuTag {
            layer: index,
            sub: true,
        };
        let surface = self.compositor.create_surface(qh, ());
        let xdg_surface = self.wm_base.get_xdg_surface(&surface, qh, tag);
        let popup = xdg_surface.get_popup(Some(&menu.xdg_surface), &positioner, qh, tag);
        positioner.destroy();
        if let (Some(serial), Some(seat)) = (grab, &self.seat) {
            popup.grab(seat, serial);
        }
        if commit {
            surface.commit();
        }
        self.layers[index].submenu = Some(MenuPopup {
            surface,
            xdg_surface,
            popup,
            pending_size: SUBMENU_SIZE,
            size: None,
        });
    }

    /// Draws a menu or submenu at its configured size (or just acks).
    fn draw_menu(&mut self, tag: MenuTag, qh: &QueueHandle<App>) {
        let layer = &self.layers[tag.layer];
        let (popup, colour) = if tag.sub {
            (layer.submenu.as_ref(), layer.args.submenu)
        } else {
            (layer.menu.as_ref(), layer.args.menu)
        };
        let (Some(popup), Some(colour)) = (popup, colour) else {
            return;
        };
        let size = popup.pending_size;
        if popup.size == Some(size) {
            popup.surface.commit();
            return;
        }
        let buffer = match solid_buffer(self, qh, size, colour) {
            Ok(buffer) => buffer,
            Err(message) => {
                self.failed = Some(message);
                return;
            }
        };
        let layer = &mut self.layers[tag.layer];
        let popup = if tag.sub {
            layer.submenu.as_mut()
        } else {
            layer.menu.as_mut()
        }
        .unwrap();
        let first = popup.size.is_none();
        popup.surface.attach(Some(&buffer), 0, 0);
        popup.surface.damage_buffer(0, 0, size.0, size.1);
        popup.surface.commit();
        popup.size = Some(size);
        let args = &layer.args;
        if first
            && !tag.sub
            && layer.submenu.is_none()
            && args.submenu.is_some()
            && !args.menu_on_press
            && args.submenu_order == SubmenuOrder::After
        {
            self.open_submenu(tag.layer, None, qh, true);
        }
    }

    /// Closes the menus of layer `index`: the submenu first, unless
    /// `--menu-parent-first` (`sub_only`: the submenu alone).
    fn close_menus(&mut self, index: usize, sub_only: bool) {
        let layer = &mut self.layers[index];
        let name = layer.args.namespace.clone();
        let submenu = layer.submenu.take();
        let menu = if sub_only { None } else { layer.menu.take() };
        let mut order = vec![(submenu, "submenu"), (menu, "menu")];
        if layer.args.menu_parent_first {
            order.reverse();
        }
        for (popup, what) in order {
            if let Some(popup) = popup {
                popup.destroy();
                say(format_args!("popup-closed {name}/{what}"));
            }
        }
    }

    /// `--min-size-after`: sets the new minimum of the windows whose time
    /// has come and draws them within it at once (an application that
    /// learns what it shows grows before the compositor answers).
    fn change_hints(&mut self, qh: &QueueHandle<App>) {
        let now = Instant::now();
        for index in 0..self.windows.len() {
            let window = &mut self.windows[index];
            if window.closed || !window.min_size_at.is_some_and(|t| t <= now) {
                continue;
            }
            window.min_size_at = None;
            let Some((_, (w, h))) = window.min_size_after.take() else {
                continue;
            };
            window.min_size = (w, h);
            window.toplevel.set_min_size(w, h);
            say(format_args!("min-size {} {w} {h}", window.app_id));
            self.draw_window(index, qh);
        }
    }

    /// `--layer-remap`: unmaps the layer surfaces whose time has come and
    /// asks for them to be mapped again: a null buffer, then a commit
    /// without a buffer (the initial commit again); the compositor's
    /// configure draws them.
    fn remap_layers(&mut self) {
        let now = Instant::now();
        for layer in &mut self.layers {
            if layer.closed || !layer.remap_at.is_some_and(|t| t <= now) {
                continue;
            }
            layer.remap_at = None;
            layer.remapped = true;
            layer.surface.attach(None, 0, 0);
            layer.surface.commit();
            layer.size = None;
            say(format_args!("layer-unmapped {}", layer.args.namespace));
            layer.surface.commit();
            say(format_args!("layer-remap {}", layer.args.namespace));
        }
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
            .or_else(|| {
                self.layers.iter().find_map(|l| {
                    let is =
                        |p: &Option<MenuPopup>| p.as_ref().is_some_and(|p| &p.surface == surface);
                    if is(&l.menu) {
                        Some(format!("{}/menu", l.args.namespace))
                    } else if is(&l.submenu) {
                        Some(format!("{}/submenu", l.args.namespace))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// Creates the layer's material regions, if it asks for them and has
    /// none yet; they apply with the next commit. Returns the number of
    /// regions created.
    fn attach_layer_materials(
        &mut self,
        index: usize,
        size: (i32, i32),
        qh: &QueueHandle<App>,
    ) -> Option<usize> {
        let layer = &self.layers[index];
        if layer.args.materials.is_empty() || layer.material_objects.is_some() {
            return None;
        }
        let manager = self.material_manager.as_ref()?;
        let objects = create_regions(manager, &layer.surface, &layer.args.materials, size, qh);
        let count = objects.1.len();
        self.layers[index].material_objects = Some(objects);
        Some(count)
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

/// Creates a `limen_surface_materials_v1` for `surface` with one region per
/// spec, bottom to top. The state applies with the surface's next commit.
fn create_regions(
    manager: &LimenMaterialManagerV1,
    surface: &WlSurface,
    specs: &[MaterialSpec],
    size: (i32, i32),
    qh: &QueueHandle<App>,
) -> (LimenSurfaceMaterialsV1, Vec<LimenMaterialRegionV1>) {
    let materials = manager.get_surface_materials(surface, qh, ());
    let channel = |c: u8| u32::from(c) * 0x0101_0101;
    let mut groups: Vec<(u32, LimenMaterialGroupV1)> = Vec::new();
    let regions = specs
        .iter()
        .map(|spec| {
            let region = materials.get_region(qh, ());
            spec.set_shape(&region, size);
            if spec.opacity != 1.0 {
                region.set_opacity(spec.opacity);
            }
            region.set_blur(spec.blur);
            region.set_refraction(spec.refraction.0, spec.refraction.1);
            region.set_frost(spec.frost);
            if let Some((colour, amount)) = spec.tint {
                region.set_tint(
                    channel(colour.r),
                    channel(colour.g),
                    channel(colour.b),
                    channel(colour.a),
                    amount,
                );
            }
            region.set_rim_light(spec.rim.0, spec.rim.1);
            // Version 3: only on a manager bound at 3 or later.
            if region.version() >= 3 {
                if let Some((saturation, vibrance)) = spec.saturation {
                    region.set_saturation(saturation, vibrance);
                }
                if let Some((floor, ceiling)) = spec.luminance {
                    region.set_luminance_range(grey_level(floor), grey_level(ceiling));
                }
            }
            if let Some((number, fillet)) = spec.group {
                let group = match groups.iter().find(|(n, _)| *n == number) {
                    Some((_, g)) => g.clone(),
                    None => {
                        let g = materials.get_group(qh, ());
                        groups.push((number, g.clone()));
                        g
                    }
                };
                region.set_group(Some(&group), fillet);
            }
            // Version 5: the shader and its parameters.
            if let Some((path, flags)) = &spec.shader
                && region.version() >= 5
            {
                let name = std::path::Path::new(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match std::fs::File::open(path).and_then(|f| f.metadata().map(|m| (f, m))) {
                    Ok((file, meta)) => {
                        use std::os::fd::AsFd;
                        let shader = manager.create_shader(
                            name.clone(),
                            file.as_fd(),
                            meta.len() as u32,
                            limen_material_manager_v1::ShaderFlags::from_bits_truncate(*flags),
                            qh,
                            name,
                        );
                        region.set_shader(Some(&shader));
                    }
                    Err(e) => say(format_args!("shader {name} unreadable {e}")),
                }
                for (i, v) in &spec.params {
                    let [x, y, z, w] = v.map(f32::to_bits);
                    region.set_parameter(*i, x, y, z, w);
                }
                for (i, c) in &spec.colours {
                    region.set_parameter_colour(
                        *i,
                        channel(c.r),
                        channel(c.g),
                        channel(c.b),
                        channel(c.a),
                    );
                }
            }
            // Version 7: the mask, made from the file as it is.
            if let Some((w, h, path)) = &spec.mask
                && region.version() >= 7
            {
                let name = std::path::Path::new(path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                match std::fs::File::open(path) {
                    Ok(file) => {
                        use std::os::fd::AsFd;
                        let mask =
                            manager.create_mask(file.as_fd(), *w, *h, *w, spec.soft, qh, name);
                        region.set_mask(Some(&mask));
                    }
                    Err(e) => say(format_args!("mask {name} unreadable {e}")),
                }
            }
            region
        })
        .collect();
    (materials, regions)
}

/// A linear luminance as the protocol's grey level: sRGB-encoded, 32-bit.
fn grey_level(luminance: f64) -> u32 {
    let l = luminance.clamp(0.0, 1.0);
    let encoded = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        1.055 * l.powf(1.0 / 2.4) - 0.055
    };
    (encoded.clamp(0.0, 1.0) * f64::from(u32::MAX)).round() as u32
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
                if let Some((materials, regions)) = window.material_objects.take() {
                    for region in regions {
                        region.destroy();
                    }
                    materials.destroy();
                }
                if let Some(effect) = window.effect_object.take() {
                    effect.destroy();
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

impl Dispatch<XdgSurface, MenuTag> for App {
    fn event(
        app: &mut Self,
        xdg_surface: &XdgSurface,
        event: xdg_surface::Event,
        tag: &MenuTag,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            xdg_surface.ack_configure(serial);
            app.draw_menu(*tag, qh);
        }
    }
}

impl Dispatch<XdgPopup, MenuTag> for App {
    fn event(
        app: &mut Self,
        _: &XdgPopup,
        event: xdg_popup::Event,
        tag: &MenuTag,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let layer = &mut app.layers[tag.layer];
        let what = if tag.sub { "submenu" } else { "menu" };
        let name = format!("{}/{what}", layer.args.namespace);
        match event {
            xdg_popup::Event::Configure {
                x,
                y,
                width,
                height,
            } => {
                let popup = if tag.sub {
                    layer.submenu.as_mut()
                } else {
                    layer.menu.as_mut()
                };
                if let Some(popup) = popup {
                    popup.pending_size = (width.max(1), height.max(1));
                }
                say(format_args!(
                    "popup-configure {name} {x} {y} {width} {height}"
                ));
            }
            xdg_popup::Event::PopupDone => {
                say(format_args!("popup-done {name}"));
                app.close_menus(tag.layer, tag.sub);
            }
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

/// The frame callback of a layer surface with `--layer-frames` (its index).
struct LayerFrame(usize);

impl Dispatch<WlCallback, LayerFrame> for App {
    fn event(
        app: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        index: &LayerFrame,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            let layer = &mut app.layers[index.0];
            if !layer.framed {
                layer.framed = true;
                say(format_args!("layer-frame {}", layer.args.namespace));
            }
            if layer.closed || layer.size.is_none() {
                return;
            }
            layer.surface.frame(qh, LayerFrame(index.0));
            layer.surface.commit();
        }
    }
}

impl Dispatch<WlBuffer, ()> for App {
    fn event(
        app: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
            if let Some(gpu) = &app.gpu {
                gpu.live.borrow_mut().remove(&buffer.id());
            }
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

impl Dispatch<LimenMaterialManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &LimenMaterialManagerV1,
        event: limen_material_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let limen_material_manager_v1::Event::Contrast {
            contrast,
            fill_red,
            fill_green,
            fill_blue,
        } = event
        {
            let contrast = match contrast {
                WEnum::Value(limen_material_manager_v1::Contrast::High) => "high",
                WEnum::Value(limen_material_manager_v1::Contrast::Normal) => "normal",
                _ => "unknown",
            };
            let byte = |c: u32| c >> 24;
            say(format_args!(
                "contrast {contrast} fill {:02x}{:02x}{:02x}",
                byte(fill_red),
                byte(fill_green),
                byte(fill_blue)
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
                if let Some((materials, regions)) = layer.material_objects.take() {
                    for region in regions {
                        region.destroy();
                    }
                    materials.destroy();
                }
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
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_keyboard::Event::Enter {
                serial, surface, ..
            } => {
                let name = app.surface_name(&surface);
                say(format_args!("keyboard-enter {name}"));
                app.keyboard_focus = Some(name);
                if let Some(activation) = &app.activation {
                    for (target, with_serial) in std::mem::take(&mut app.activate) {
                        let token = activation.get_activation_token(qh, target);
                        if with_serial && let Some(seat) = &app.seat {
                            token.set_serial(serial, seat);
                        }
                        token.set_surface(&surface);
                        token.commit();
                    }
                }
            }
            wl_keyboard::Event::Leave { surface, .. } => {
                let name = app.surface_name(&surface);
                say(format_args!("keyboard-leave {name}"));
                app.keyboard_focus = None;
            }
            wl_keyboard::Event::Key { key, state, .. } => {
                let pressed = matches!(state, WEnum::Value(wl_keyboard::KeyState::Pressed));
                let state = if pressed { "pressed" } else { "released" };
                let name = app.keyboard_focus.clone().unwrap_or_else(|| "none".into());
                say(format_args!("key {name} {key} {state}"));
                // Escape on a menu closes the menus, Left the submenu.
                const KEY_ESC: u32 = 1;
                const KEY_LEFT: u32 = 105;
                if (key == KEY_ESC || key == KEY_LEFT)
                    && pressed
                    && let Some(index) = app.layers.iter().position(|l| {
                        name == format!("{}/menu", l.args.namespace)
                            || name == format!("{}/submenu", l.args.namespace)
                    })
                {
                    app.close_menus(index, key == KEY_LEFT);
                }
            }
            // The keymap's file descriptor is closed when the event drops.
            _ => {}
        }
    }
}

impl App {
    /// `--menu-on-press`: a press on a layer surface opens its menu, a
    /// press on its menu the submenu, each grabbing with the press.
    fn menu_press(&mut self, serial: u32, qh: &QueueHandle<App>) {
        let Some(surface) = self.pointer_surface.clone() else {
            return;
        };
        let Some(index) = self.layers.iter().position(|l| {
            l.args.menu_on_press
                && (l.surface == surface || l.menu.as_ref().is_some_and(|m| m.surface == surface))
        }) else {
            return;
        };
        let layer = &self.layers[index];
        if layer.surface == surface {
            if layer.menu.is_none() && layer.args.menu.is_some() {
                self.open_menu(index, Some(serial), qh);
            }
        } else if layer.submenu.is_none() && layer.args.submenu.is_some() {
            self.open_submenu(index, Some(serial), qh, true);
        }
    }
}

impl Dispatch<WlPointer, ()> for App {
    fn event(
        app: &mut Self,
        _: &WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let axis_index = |axis: WEnum<wl_pointer::Axis>| match axis {
            WEnum::Value(wl_pointer::Axis::HorizontalScroll) => 1,
            _ => 0,
        };
        match event {
            wl_pointer::Event::Enter {
                surface,
                surface_x,
                surface_y,
                ..
            } => {
                let name = app.surface_name(&surface);
                say(format_args!("pointer-enter {name} {surface_x} {surface_y}"));
                app.pointer_focus = Some(name);
                app.pointer_surface = Some(surface);
            }
            wl_pointer::Event::Leave { surface, .. } => {
                let name = app.surface_name(&surface);
                say(format_args!("pointer-leave {name}"));
                app.pointer_focus = None;
                app.pointer_surface = None;
            }
            wl_pointer::Event::Motion {
                surface_x,
                surface_y,
                ..
            } => {
                let name = app.pointer_focus.as_deref().unwrap_or("none");
                say(format_args!(
                    "pointer-motion {name} {surface_x} {surface_y}"
                ));
            }
            wl_pointer::Event::Button {
                serial,
                button,
                state,
                ..
            } => {
                let pressed = matches!(state, WEnum::Value(wl_pointer::ButtonState::Pressed));
                let state = if pressed { "pressed" } else { "released" };
                let name = app.pointer_focus.as_deref().unwrap_or("none");
                say(format_args!("button {name} {button} {state}"));
                if pressed {
                    app.menu_press(serial, qh);
                }
            }
            wl_pointer::Event::Axis { axis, value, .. } => {
                app.axis[axis_index(axis)].0 += value;
            }
            wl_pointer::Event::AxisValue120 { axis, value120 } => {
                let steps = &mut app.axis[axis_index(axis)].1;
                *steps = Some(steps.unwrap_or(0) + value120);
            }
            wl_pointer::Event::Frame => {
                let name = app.pointer_focus.clone().unwrap_or_else(|| "none".into());
                for (axis, (value, steps)) in ["vertical", "horizontal"]
                    .into_iter()
                    .zip(std::mem::take(&mut app.axis))
                {
                    if value == 0.0 && steps.is_none() {
                        continue;
                    }
                    match steps {
                        Some(n) => say(format_args!("axis {name} {axis} {value} v120 {n}")),
                        None => say(format_args!("axis {name} {axis} {value}")),
                    }
                }
            }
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
delegate_noop!(App: ignore ZwlrGammaControlManagerV1);

impl Dispatch<ZwlrGammaControlV1, usize> for App {
    fn event(
        app: &mut Self,
        control: &ZwlrGammaControlV1,
        event: zwlr_gamma_control_v1::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let name = app.gamma_controls[*index].output.clone();
        match event {
            zwlr_gamma_control_v1::Event::GammaSize { size } => {
                say(format_args!("gamma-size {name} {size}"));
                match gamma_table(size, app.gamma.unwrap_or([1.0; 3])) {
                    Ok(fd) => {
                        control.set_gamma(fd.as_fd());
                        say(format_args!("gamma-set {name}"));
                    }
                    Err(e) => app.failed = Some(format!("the gamma table: {e}")),
                }
            }
            zwlr_gamma_control_v1::Event::Failed => {
                say(format_args!("gamma-failed {name}"));
                app.gamma_controls[*index].failed = true;
            }
            _ => {}
        }
    }
}

/// A memfd with the gamma table of `size` entries per channel: each
/// channel's input scaled by its factor.
fn gamma_table(size: u32, factors: [f64; 3]) -> std::io::Result<OwnedFd> {
    let n = size.max(2) as usize;
    let mut bytes = Vec::with_capacity(n * 6);
    for f in factors {
        for i in 0..n {
            let v = (65535.0 * i as f64 / (n - 1) as f64 * f).round() as u16;
            bytes.extend_from_slice(&v.to_ne_bytes());
        }
    }
    let fd = rustix::fs::memfd_create("stub-client-gamma", rustix::fs::MemfdFlags::CLOEXEC)?;
    let mut written = 0;
    while written < bytes.len() {
        written += rustix::io::pwrite(&fd, &bytes[written..], written as u64)?;
    }
    Ok(fd)
}
delegate_noop!(App: ignore XdgActivationV1);

/// A token for activating the window named by the user data: once it is
/// made, the window is asked to be activated with it.
impl Dispatch<XdgActivationTokenV1, String> for App {
    fn event(
        app: &mut Self,
        token: &XdgActivationTokenV1,
        event: xdg_activation_token_v1::Event,
        target: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_activation_token_v1::Event::Done { token: value } = event {
            let surface = app
                .windows
                .iter()
                .find(|w| &w.app_id == target)
                .map(|w| w.surface.clone());
            if let (Some(activation), Some(surface)) = (&app.activation, surface) {
                activation.activate(value, &surface);
                say(format_args!("activation-requested {target}"));
            }
            token.destroy();
        }
    }
}
delegate_noop!(App: ignore WlCompositor);
delegate_noop!(App: ignore WlRegion);
delegate_noop!(App: ignore ExtBackgroundEffectManagerV1);
delegate_noop!(App: ExtBackgroundEffectSurfaceV1);
delegate_noop!(App: LimenSurfaceMaterialsV1);

impl Dispatch<LimenMaterialShaderV1, String> for App {
    fn event(
        _: &mut Self,
        _: &LimenMaterialShaderV1,
        event: limen_material_shader_v1::Event,
        name: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            limen_material_shader_v1::Event::Ready => say(format_args!("shader {name} ready")),
            limen_material_shader_v1::Event::Failed { message } => {
                say(format_args!("shader {name} failed {message}"))
            }
            _ => {}
        }
    }
}
impl Dispatch<LimenMaterialMaskV1, String> for App {
    fn event(
        _: &mut Self,
        _: &LimenMaterialMaskV1,
        event: limen_material_mask_v1::Event,
        name: &String,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            limen_material_mask_v1::Event::Ready => say(format_args!("mask {name} ready")),
            limen_material_mask_v1::Event::Failed { message } => {
                say(format_args!("mask {name} failed {message}"))
            }
            _ => {}
        }
    }
}
delegate_noop!(App: LimenMaterialRegionV1);
delegate_noop!(App: LimenMaterialGroupV1);
delegate_noop!(App: ignore WlSurface);
delegate_noop!(App: ignore WlShm);
delegate_noop!(App: ignore WlShmPool);
delegate_noop!(App: ignore WlSubcompositor);
delegate_noop!(App: ignore WlSubsurface);
delegate_noop!(App: ignore XdgPositioner);
delegate_noop!(App: ignore ZxdgDecorationManagerV1);

/// Every `wl_output` with the name it says (`wl_output.name`, version 4),
/// bound on a queue of its own.
fn output_names(
    conn: &Connection,
    globals: &GlobalList,
) -> Result<
    Vec<(
        wayland_client::protocol::wl_output::WlOutput,
        Option<String>,
    )>,
    String,
> {
    use wayland_client::protocol::wl_output::{self, WlOutput};
    struct Names(Vec<(WlOutput, Option<String>)>);
    impl Dispatch<WlOutput, ()> for Names {
        fn event(
            state: &mut Self,
            output: &WlOutput,
            event: wl_output::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_output::Event::Name { name } = event
                && let Some(entry) = state.0.iter_mut().find(|(o, _)| o == output)
            {
                entry.1 = Some(name);
            }
        }
    }
    let mut queue = conn.new_event_queue::<Names>();
    let qh = queue.handle();
    let registry = globals.registry();
    let mut names = Names(Vec::new());
    for global in globals.contents().clone_list() {
        if global.interface == "wl_output" {
            let output: WlOutput = registry.bind(global.name, global.version.min(4), &qh, ());
            names.0.push((output, None));
        }
    }
    queue
        .roundtrip(&mut names)
        .map_err(|e| format!("reading the outputs: {e}"))?;
    Ok(names.0)
}

// `--watch` ----------------------------------------------------------------

impl App {
    /// The name of an output by its `wl_output`.
    fn output_name(&self, output: &WlOutput) -> String {
        let id = output.id().protocol_id();
        self.output_names
            .iter()
            .find(|(o, _)| *o == id)
            .map_or_else(|| format!("wl_output@{id}"), |(_, n)| n.clone())
    }
}

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            say(format_args!("toplevel {} new", toplevel.id().protocol_id()));
        }
    }

    wayland_client::event_created_child!(App, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for App {
    fn event(
        app: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use zwlr_foreign_toplevel_handle_v1::Event;
        let n = handle.id().protocol_id();
        match event {
            Event::Title { title } => say(format_args!("toplevel {n} title {title}")),
            Event::AppId { app_id } => say(format_args!("toplevel {n} app_id {app_id}")),
            Event::State { state } => {
                let names: Vec<&str> = state
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| match u32::from_ne_bytes(*b) {
                        0 => "maximized",
                        1 => "minimized",
                        2 => "activated",
                        3 => "fullscreen",
                        _ => "?",
                    })
                    .collect();
                say(format_args!("toplevel {n} state {names:?}"));
            }
            Event::OutputEnter { output } => say(format_args!(
                "toplevel {n} output {}",
                app.output_name(&output)
            )),
            Event::OutputLeave { output } => say(format_args!(
                "toplevel {n} left {}",
                app.output_name(&output)
            )),
            Event::Parent { parent } => say(format_args!(
                "toplevel {n} parent {}",
                parent.map_or(0, |p| p.id().protocol_id())
            )),
            Event::Done => say(format_args!("toplevel {n} done")),
            Event::Closed => say(format_args!("toplevel {n} closed")),
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceManagerV1, ()> for App {
    fn event(
        _: &mut Self,
        _: &ExtWorkspaceManagerV1,
        event: ext_workspace_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_manager_v1::Event;
        match event {
            Event::WorkspaceGroup { workspace_group } => {
                say(format_args!("group {}", workspace_group.id().protocol_id()))
            }
            Event::Workspace { workspace } => say(format_args!(
                "workspace {} new",
                workspace.id().protocol_id()
            )),
            Event::Done => say(format_args!("workspaces done")),
            Event::Finished => say(format_args!("workspaces finished")),
            _ => {}
        }
    }

    wayland_client::event_created_child!(App, ExtWorkspaceManagerV1, [
        ext_workspace_manager_v1::EVT_WORKSPACE_GROUP_OPCODE => (ExtWorkspaceGroupHandleV1, ()),
        ext_workspace_manager_v1::EVT_WORKSPACE_OPCODE => (ExtWorkspaceHandleV1, ()),
    ]);
}

impl Dispatch<ExtWorkspaceGroupHandleV1, ()> for App {
    fn event(
        app: &mut Self,
        group: &ExtWorkspaceGroupHandleV1,
        event: ext_workspace_group_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_group_handle_v1::Event;
        let n = group.id().protocol_id();
        match event {
            Event::OutputEnter { output } => say(format_args!(
                "group {n} output {}",
                app.output_name(&output)
            )),
            Event::WorkspaceEnter { workspace } => say(format_args!(
                "workspace {} group {n}",
                workspace.id().protocol_id()
            )),
            Event::WorkspaceLeave { workspace } => say(format_args!(
                "workspace {} left {n}",
                workspace.id().protocol_id()
            )),
            Event::Removed => say(format_args!("group {n} removed")),
            _ => {}
        }
    }
}

impl Dispatch<ExtWorkspaceHandleV1, ()> for App {
    fn event(
        _: &mut Self,
        ws: &ExtWorkspaceHandleV1,
        event: ext_workspace_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_workspace_handle_v1::Event;
        let n = ws.id().protocol_id();
        match event {
            Event::Id { id } => say(format_args!("workspace {n} id {id}")),
            Event::Name { name } => say(format_args!("workspace {n} name {name}")),
            Event::Coordinates { coordinates } => {
                let c: Vec<u32> = coordinates
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|b| u32::from_ne_bytes(*b))
                    .collect();
                say(format_args!("workspace {n} coordinates {c:?}"))
            }
            Event::State { state } => {
                let bits = match state {
                    wayland_client::WEnum::Value(v) => v.bits(),
                    wayland_client::WEnum::Unknown(v) => v,
                };
                say(format_args!("workspace {n} state {bits}"))
            }
            Event::Capabilities { capabilities } => {
                let bits = match capabilities {
                    wayland_client::WEnum::Value(v) => v.bits(),
                    wayland_client::WEnum::Unknown(v) => v,
                };
                say(format_args!("workspace {n} capabilities {bits}"))
            }
            Event::Removed => say(format_args!("workspace {n} removed")),
            _ => {}
        }
    }
}

impl Dispatch<limen_protocols::pointer_position::client::limen_pointer_position_manager_v1::LimenPointerPositionManagerV1, ()>
    for App
{
    fn event(
        _: &mut Self,
        _: &limen_protocols::pointer_position::client::limen_pointer_position_manager_v1::LimenPointerPositionManagerV1,
        _: limen_protocols::pointer_position::client::limen_pointer_position_manager_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl
    Dispatch<
        limen_protocols::pointer_position::client::limen_pointer_watch_v1::LimenPointerWatchV1,
        (),
    > for App
{
    fn event(
        _: &mut Self,
        _: &limen_protocols::pointer_position::client::limen_pointer_watch_v1::LimenPointerWatchV1,
        event: limen_protocols::pointer_position::client::limen_pointer_watch_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use limen_protocols::pointer_position::client::limen_pointer_watch_v1::Event;
        match event {
            Event::Output {
                name,
                x,
                y,
                width,
                height,
            } => say(format_args!(
                "pointer-output {name} {x} {y} {width} {height}"
            )),
            Event::Position {
                x,
                y,
                output,
                output_x,
                output_y,
            } => say(format_args!(
                "pointer {x} {y} {output} {output_x} {output_y}"
            )),
            _ => {}
        }
    }
}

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
        assert_eq!(args.windows[1].app_id, "blue");
        assert_eq!(args.duration, Some(Duration::from_millis(1500)));
        assert!(parse_args(Vec::<String>::new()).is_err());
        assert!(parse_args(["--window", "nocolour"].map(String::from)).is_err());
        assert!(parse_args(["--material", "rect=0,0,1,1"].map(String::from)).is_err());
    }

    #[test]
    fn parses_materials() {
        let args = parse_args(
            [
                "--window",
                "glass=00000000",
                "--pattern",
                "stripes",
                "--material",
                "rect=10,20.5,300,40;radius=12,12,0,6.5;opacity=0.5;blur=24.5;refraction=8,16;frost=0.25;tint=80ffffff,0.5;rim=0.75,1.5",
                "--material",
                "rect=0,0,5,5",
            ]
            .map(String::from),
        )
        .unwrap();
        let window = &args.windows[0];
        assert_eq!(window.pattern, Some(Pattern::Stripes));
        assert_eq!(window.materials.len(), 2);
        let m = &window.materials[0];
        assert_eq!(m.rect, (10.0, 20.5, 300.0, 40.0));
        assert_eq!(m.radii, [12.0, 12.0, 0.0, 6.5]);
        assert_eq!(m.opacity, 0.5);
        assert_eq!(window.materials[1].opacity, 1.0);
        assert_eq!(m.blur, 24.5);
        assert_eq!(m.refraction, (8.0, 16.0));
        assert_eq!(m.frost, 0.25);
        assert_eq!(m.tint, Some((Argb::parse("80ffffff").unwrap(), 0.5)));
        assert_eq!(m.rim, (0.75, 1.5));
        assert_eq!(window.materials[1].radii, [0.0; 4]);
        assert!(MaterialSpec::parse("blur=3").is_err());
        assert!(MaterialSpec::parse("rect=1,2,3;").is_err());
        let inset = MaterialSpec::parse("inset=8;blur=4").unwrap();
        assert_eq!(inset.rect_on((400, 300)), (8.0, 8.0, 384.0, 284.0));
        assert_eq!(inset.rect_on((10, 10)), (8.0, 8.0, 0.0, 0.0));
    }

    #[test]
    fn stripes_pattern() {
        assert_eq!(stripes_pixel(0, 0, 400, 300), [0, 0, 0]);
        assert_eq!(stripes_pixel(8, 0, 400, 300), [255, 255, 255]);
        assert_eq!(stripes_pixel(16, 149, 400, 300), [0, 0, 0]);
        assert_eq!(stripes_pixel(0, 150, 400, 300), [255, 0, 0]);
        assert_eq!(stripes_pixel(399, 299, 400, 300), [255, 255, 0]);
    }

    #[test]
    fn parses_dmabuf_options() {
        let parse = |args: &[&str]| parse_args(args.iter().map(|s| s.to_string()));
        assert_eq!(parse(&["--window", "a=ff0000"]).unwrap().dmabuf, None);
        assert_eq!(
            parse(&["--window", "a=ff0000", "--dmabuf"]).unwrap().dmabuf,
            Some(None)
        );
        assert_eq!(
            parse(&[
                "--dmabuf",
                "--dmabuf-format",
                "AB24",
                "--window",
                "a=ff0000"
            ])
            .unwrap()
            .dmabuf,
            Some(Some(Fourcc::Abgr8888))
        );
        assert!(parse(&["--window", "a=ff0000", "--dmabuf-format", "NV12"]).is_err());
        assert!(parse(&["--window", "a=ff0000", "--dmabuf-format", "XR2"]).is_err());
    }

    #[test]
    fn converts_pixels_for_dmabufs() {
        let bgra = [0x10, 0x20, 0x30, 0xff];
        assert_eq!(gpu::convert_bgra(&bgra, Fourcc::Xrgb8888).unwrap(), bgra);
        assert_eq!(
            gpu::convert_bgra(&bgra, Fourcc::Abgr8888).unwrap(),
            [0x30, 0x20, 0x10, 0xff]
        );
        // 10 bits: R in the low bits, then G, B, and 2 bits of alpha.
        let white = gpu::convert_bgra(&[0xff; 4], Fourcc::Xbgr2101010).unwrap();
        assert_eq!(u32::from_le_bytes(white.try_into().unwrap()), u32::MAX);
        let red = gpu::convert_bgra(&[0, 0, 0xff, 0xff], Fourcc::Abgr2101010).unwrap();
        assert_eq!(u32::from_le_bytes(red.try_into().unwrap()), 0xc000_03ff);
    }

    #[test]
    fn parses_layers() {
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
                "--material",
                "rect=0,0,1280,32;blur=20",
                "--window",
                "w=ff0000",
                "--material",
                "rect=0,0,10,10",
            ]
            .map(String::from),
        )
        .unwrap();
        let layer = &args.layers[0];
        assert_eq!(layer.namespace, "bar");
        assert_eq!(layer.size, (0, 32));
        assert_eq!(layer.exclusive, 32);
        assert!(layer.anchor.contains(zwlr_layer_surface_v1::Anchor::Left));
        // `--material` belongs to the latest window or layer.
        assert_eq!(layer.materials.len(), 1);
        assert_eq!(layer.materials[0].rect, (0.0, 0.0, 1280.0, 32.0));
        assert_eq!(args.windows[0].materials.len(), 1);
        assert!(parse_args(["--layer-size", "1x1"].map(String::from)).is_err());
    }

    #[test]
    fn parses_layer_menus() {
        let args = parse_args(
            [
                "--layer",
                "panel=303030",
                "--layer-menu",
                "4060a0",
                "--layer-submenu",
                "a06040",
                "--menu-at",
                "20,30",
                "--submenu-order",
                "before",
                "--menu-on-press",
            ]
            .map(String::from),
        )
        .unwrap();
        let layer = &args.layers[0];
        assert_eq!(layer.menu, Some(Argb::parse("4060a0").unwrap()));
        assert_eq!(layer.submenu, Some(Argb::parse("a06040").unwrap()));
        assert_eq!(layer.menu_at, (20, 30));
        assert_eq!(layer.submenu_order, SubmenuOrder::Before);
        assert!(layer.menu_on_press && !layer.menu_parent_first);
        assert!(parse_args(["--layer-menu", "ffffff"].map(String::from)).is_err());
        let bad = ["--layer", "a=ffffff", "--submenu-order", "sideways"];
        assert!(parse_args(bad.map(String::from)).is_err());
    }

    #[test]
    fn size_hints_belong_to_the_latest_window() {
        let args = parse_args(
            [
                "--window",
                "a=ff0000",
                "--min-size",
                "800x600",
                "--max-size",
                "0x900",
                "--min-size-after",
                "1.5,1000x600",
            ]
            .map(String::from),
        )
        .unwrap();
        let window = &args.windows[0];
        assert_eq!((window.min_size, window.max_size), ((800, 600), (0, 900)));
        assert_eq!(
            window.min_size_after,
            Some((Duration::from_millis(1500), (1000, 600)))
        );
        assert!(parse_args(["--min-size", "8x6"].map(String::from)).is_err());
        assert!(parse_args(["--window", "a=ff0000", "--max-size", "8"].map(String::from)).is_err());
    }
}
