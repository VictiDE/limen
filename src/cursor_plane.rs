//! The cursor on the CRTC's cursor plane, so that a pointer moving over a
//! still desktop draws no frames.
//!
//! The backend offers a cursor plane per output (DRM: the CRTC's cursor
//! plane with two CPU-filled buffers, `backend::drm::cursor`; headless: a
//! made-up one for tests, `Limen::headless_fake_cursor_plane`; nested:
//! none). The compositor hands it a picture and a position
//! ([`PlaneCursor`]); the backend says whether it takes it. Where it does,
//! the cursor is left out of that output's frame; where it does not, it is
//! composed into the frame as before (`crate::cursor`), and the plane shows
//! nothing there, in the same commit: never two cursors, never none.
//!
//! - **The picture** is made on the CPU from what the composed cursor
//!   draws: the theme's image at the output's scale (resampled where the
//!   theme has no image of exactly that size, as the composed one is
//!   scaled), or the client's `wl_shm` cursor surface at its logical size
//!   times the scale (`capture::cursor` makes the same pictures for cursor
//!   capture sessions). It is turned for the output's transform (the plane
//!   cannot rotate) and encoded for the output's transfer function
//!   ([`encode`]: values stay sRGB-encoded, premultiplied, as the display
//!   engine blends them). A client cursor in a dmabuf, a buffer transform
//!   or a viewport is composed instead ([`Fallback`]).
//! - **Where**: the same rectangle the composed cursor covers (its top-left
//!   corner rounded to the output's pixels as the frame rounds it), in the
//!   mode's orientation ([`plane_position`]).
//! - **Motion**: a pointer that only moves asks for no frame. After each
//!   dispatch ([`Limen::cursor_plane_after_dispatch`]) every output whose
//!   last frame did not compose the cursor gets the new position on its
//!   plane, a commit of that plane alone (the backend makes it at once, or
//!   at the next page flip if one is pending, or with the next frame). No
//!   output is rendered and no frame callback is sent. Anything else makes
//!   frames as before: the picture changed (a new shape, the client's new
//!   buffer, another output's scale), the pointer crossed onto another
//!   output (its cursor surface must hear which output it is on), the
//!   cursor must be composed somewhere (it was or will be), a drag icon
//!   follows the pointer (composed), or a capture waits for a frame or
//!   follows the cursor (it paints the cursor itself, from its own frame).
//! - **Captures and screenshots** compose the cursor themselves, as before
//!   (`crate::capture`); a debug screenshot of the screen lays the plane's
//!   picture over the frame as the display engine does ([`blend_over`]).
//! - **Switch**: `LIMEN_CURSOR_PLANE=off|on|auto` ([`PlaneMode`]).
//!
//! The composed cursor blends in linear light; the plane blends encoded
//! values in the display engine. Pixels where the cursor is opaque or
//! transparent are the same; its antialiased edge differs (up to 48 levels
//! for a half-covered pixel of the arrow's outline: `docs/performance.md`).

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    output::Output,
    reexports::wayland_server::{Resource, protocol::wl_surface::WlSurface},
    utils::Transform,
    wayland::compositor::with_states,
};

use crate::{Limen, render::Transfer};

/// The environment variable that switches the cursor plane.
pub const ENV: &str = "LIMEN_CURSOR_PLANE";

/// Whether the cursor plane is used (`LIMEN_CURSOR_PLANE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PlaneMode {
    /// Never: the cursor is always composed (the old behaviour).
    Off,
    /// Wherever the backend has a cursor plane that takes the picture;
    /// every time it does not, a warning says why.
    On,
    /// Wherever the backend has a cursor plane that takes the picture;
    /// each reason it does not is logged once.
    #[default]
    Auto,
}

impl PlaneMode {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "off" | "0" | "no" => Some(Self::Off),
            "on" | "1" | "yes" => Some(Self::On),
            "auto" | "" => Some(Self::Auto),
            _ => None,
        }
    }

    /// From `LIMEN_CURSOR_PLANE`; `default` when it is not set.
    pub fn from_env(default: Self) -> Self {
        match std::env::var(ENV) {
            Ok(value) => Self::parse(&value).unwrap_or_else(|| {
                tracing::warn!("{ENV}={value:?} is not off, on or auto; auto");
                Self::Auto
            }),
            Err(_) => default,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::On => "on",
            Self::Auto => "auto",
        }
    }
}

/// Why the cursor is composed into an output's frame instead of being on
/// its cursor plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Fallback {
    /// `LIMEN_CURSOR_PLANE=off`.
    Off,
    /// The backend has no cursor plane for this output (none on the CRTC,
    /// no buffer could be made, the nested or headless backend).
    NoPlane,
    /// The picture is bigger than the plane's buffer.
    TooLarge,
    /// The client's cursor surface is not a `wl_shm` `ARGB8888`/`XRGB8888`
    /// buffer (a dmabuf: the CPU cannot read it).
    ClientBuffer,
    /// The client's cursor surface has a buffer transform or a viewport.
    ClientTransform,
    /// The output's transfer function is one the plane's 8-bit picture
    /// cannot be encoded for.
    Transfer,
    /// The driver refused the plane in a `TEST_ONLY` commit.
    Refused,
    /// A commit with the plane failed.
    CommitFailed,
    /// The band that another program has the keyboard is drawn
    /// (`input::exclusive`): the cursor is composed under it, never laid
    /// over it.
    Sign,
}

impl Fallback {
    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::NoPlane => "no cursor plane",
            Self::TooLarge => "larger than the plane",
            Self::ClientBuffer => "client cursor not in shm",
            Self::ClientTransform => "client cursor transformed",
            Self::Transfer => "transfer function",
            Self::Refused => "refused by the driver",
            Self::CommitFailed => "commit failed",
            Self::Sign => "the keyboard band is drawn",
        }
    }
}

/// A picture for the cursor plane, in the mode's orientation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanePicture {
    /// Tells pictures apart (shape, client buffer, scale, transform).
    pub key: u64,
    /// Width and height in pixels.
    pub size: (u32, u32),
    /// `ARGB8888` as it lies in memory (little-endian): B, G, R, A per
    /// pixel, premultiplied, encoded for the output; rows without padding.
    pub pixels: Vec<u8>,
}

/// What the cursor plane of an output shows.
#[derive(Debug, Clone)]
pub struct PlaneCursor {
    pub picture: Rc<PlanePicture>,
    /// The picture's top-left corner on the CRTC (the mode's pixels); may
    /// be beyond its top or left edge.
    pub position: (i32, i32),
}

/// The same picture (by its key) at the same place.
impl PartialEq for PlaneCursor {
    fn eq(&self, other: &Self) -> bool {
        self.picture.key == other.picture.key && self.position == other.position
    }
}

impl Eq for PlaneCursor {}

/// The cursor's picture upright, at one scale, before it is turned.
#[derive(Debug, Clone)]
struct Upright {
    size: (u32, u32),
    /// Where the picture's top-left corner is from the pointer, in logical
    /// pixels (the hotspot, as the composed cursor places it).
    hot: [f64; 2],
    /// The client's cursor surface: placed from the pointer rounded down,
    /// as `CursorState::surface` places it.
    floor_pointer: bool,
    pixels: Vec<u8>,
}

/// A picture made for the plane: where it goes from the pointer, and the
/// turned, encoded picture.
#[derive(Debug)]
struct Made {
    size: (u32, u32),
    hot: [f64; 2],
    floor_pointer: bool,
    turned: Rc<PlanePicture>,
}

/// Per output: how its last frame showed the cursor.
#[derive(Debug, Clone, Default)]
struct OutputPlane {
    /// The frame composed the cursor (no plane, or the plane refused it):
    /// moving it needs a frame.
    composed: bool,
    /// The backend has a cursor plane for it.
    available: bool,
    /// What the plane was last told to show.
    shown: Option<PlaneCursor>,
    /// Why the cursor was last composed here (logged when it changes).
    reason: Option<Fallback>,
}

/// The cursor plane's state in the compositor (one per seat, in
/// `CursorState`).
#[derive(Debug, Default)]
pub struct PlaneCursors {
    pub mode: PlaneMode,
    outputs: HashMap<String, OutputPlane>,
    /// The pointer moved since the last dispatch: the planes follow after
    /// it ([`Limen::cursor_plane_after_dispatch`]).
    motion_due: bool,
    /// The output the pointer was on at the last plane update.
    pointer_output: Option<String>,
    /// Turned pictures, by source, scale and transform (a few: one per
    /// kind of output).
    pictures: Vec<(u64, Result<Rc<Made>, Fallback>)>,
    /// Reasons already logged (each once, unless the mode is `on`).
    logged: HashSet<Fallback>,
    /// Cursor-only updates made without a frame.
    pub moves: u64,
    /// Motions that needed frames after all.
    pub motion_frames: u64,
    /// Fallbacks to the composed cursor, by reason.
    pub fallbacks: HashMap<Fallback, u64>,
}

impl PlaneCursors {
    pub fn new(mode: PlaneMode) -> Self {
        Self {
            mode,
            ..Default::default()
        }
    }

    /// Whether the cursor is on planes: some output has one and composed
    /// no cursor in its last frame.
    pub fn in_use(&self) -> bool {
        self.outputs.values().any(|o| o.available && !o.composed)
    }

    /// The pointer moved and the planes have not followed yet (they do
    /// after the dispatch).
    pub fn motion_due(&self) -> bool {
        self.motion_due
    }

    /// What `output`'s plane was last told to show.
    pub fn shown(&self, output: &str) -> Option<&PlaneCursor> {
        self.outputs.get(output)?.shown.as_ref()
    }

    /// Forgets an output (it went away).
    pub fn forget_output(&mut self, output: &str) {
        self.outputs.remove(output);
    }

    /// The outputs it keeps a state for.
    pub fn output_names(&self) -> impl Iterator<Item = &String> {
        self.outputs.keys()
    }

    /// The cursor is composed on `output` for `reason`: counted; logged
    /// when the output's reason changes (`on`: a warning each time;
    /// `auto`: once per reason). A missing plane is the backend's to say
    /// (DRM says why, once per CRTC; headless and nested have none).
    fn fallback(&mut self, output: &str, reason: Fallback) {
        *self.fallbacks.entry(reason).or_default() += 1;
        let entry = self.outputs.entry(output.to_string()).or_default();
        if entry.reason == Some(reason) {
            return;
        }
        entry.reason = Some(reason);
        let first = self.logged.insert(reason);
        match (self.mode, reason) {
            (_, Fallback::Off) => {}
            (_, Fallback::Sign) => {
                tracing::debug!(
                    output,
                    "the keyboard band is drawn: the cursor is composed under it"
                )
            }
            (_, Fallback::NoPlane) => {
                tracing::debug!(output, "no cursor plane: the cursor is composed")
            }
            (PlaneMode::On, _) => {
                tracing::warn!(
                    output,
                    reason = reason.name(),
                    "cursor composed, not on its plane"
                )
            }
            _ if first => tracing::info!(
                output,
                reason = reason.name(),
                "cursor composed, not on its plane (logged once per reason)"
            ),
            _ => {}
        }
    }

    pub fn describe(&self) -> serde_json::Value {
        let mut outputs: Vec<_> = self.outputs.iter().collect();
        outputs.sort_by_key(|(name, _)| name.as_str());
        serde_json::json!({
            "mode": self.mode.name(),
            "moves": self.moves,
            "motion_frames": self.motion_frames,
            "fallbacks": self
                .fallbacks
                .iter()
                .map(|(reason, n)| (reason.name().to_string(), serde_json::json!(n)))
                .collect::<serde_json::Map<_, _>>(),
            "outputs": outputs
                .into_iter()
                .map(|(name, o)| {
                    (
                        name.clone(),
                        serde_json::json!({
                            "composed": o.composed,
                            "shown": o.shown.as_ref().map(|c| serde_json::json!({
                                "size": [c.picture.size.0, c.picture.size.1],
                                "position": [c.position.0, c.position.1],
                            })),
                        }),
                    )
                })
                .collect::<serde_json::Map<_, _>>(),
        })
    }
}

fn key_of(parts: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

/// Turns an upright picture (B, G, R, A rows of `size`) into the mode's
/// orientation for an output of `transform`: the plane shows it as the
/// present pass shows the upright frame (`output::upright_pixel`).
pub fn turn(pixels: &[u8], size: (u32, u32), transform: Transform) -> (Vec<u8>, (u32, u32)) {
    if transform == Transform::Normal {
        return (pixels.to_vec(), size);
    }
    let turned = transform.transform_size(
        smithay::utils::Size::<i32, smithay::utils::Logical>::from((size.0 as i32, size.1 as i32)),
    );
    let turned = (turned.w as u32, turned.h as u32);
    let mut out = vec![0u8; (turned.0 * turned.1 * 4) as usize];
    for y in 0..turned.1 {
        for x in 0..turned.0 {
            let (ux, uy) = crate::output::upright_pixel(transform, (x, y), turned);
            let from = ((uy * size.0 + ux) * 4) as usize;
            let to = ((y * turned.0 + x) * 4) as usize;
            out[to..to + 4].copy_from_slice(&pixels[from..from + 4]);
        }
    }
    (out, turned)
}

/// Encodes a picture's premultiplied, sRGB-encoded B, G, R, A values for
/// an output of `transfer`, as the plane's 8-bit `ARGB8888` buffer must
/// hold them: the display engine blends them as they are over the primary
/// plane's encoded values. `None` where the plane cannot show the cursor
/// as the composed one looks.
pub fn encode(pixels: Vec<u8>, transfer: Transfer) -> Option<Vec<u8>> {
    match transfer {
        // The output is sRGB-encoded: the values are already what it
        // shows. (8 and 10 bits alike: the display engine widens the 8-bit
        // cursor to the pipe's depth.)
        Transfer::Srgb => Some(pixels),
    }
}

/// The upright rectangle (x, y, width, height in the output's pixels, from
/// its top-left corner) the cursor covers: its top-left corner where the
/// composed cursor's is (`render::frame::physical_rect` rounds it the same
/// way), its size the picture's.
pub fn upright_rect(
    pointer: [f64; 2],
    hot: [f64; 2],
    floor_pointer: bool,
    origin: [f64; 2],
    scale: f64,
    size: (u32, u32),
) -> [i32; 4] {
    let p = if floor_pointer {
        [pointer[0].floor(), pointer[1].floor()]
    } else {
        pointer
    };
    [
        ((p[0] - hot[0] - origin[0]) * scale).round() as i32,
        ((p[1] - hot[1] - origin[1]) * scale).round() as i32,
        size.0 as i32,
        size.1 as i32,
    ]
}

/// Where the plane puts the turned picture: the top-left corner, in the
/// mode's orientation, of the upright rectangle `rect` on an output whose
/// upright frame is `upright` pixels. `None` if the rectangle misses the
/// output.
pub fn plane_position(
    rect: [i32; 4],
    transform: Transform,
    upright: (u32, u32),
) -> Option<(i32, i32)> {
    let [x, y, w, h] = rect;
    if w <= 0
        || h <= 0
        || x >= upright.0 as i32
        || y >= upright.1 as i32
        || x + w <= 0
        || y + h <= 0
    {
        return None;
    }
    let r = crate::output::frame_rect(
        transform,
        crate::render::damage::Rect::new(x, y, x + w, y + h),
        upright,
    );
    Some((r.x0, r.y0))
}

/// Lays the plane's picture over a frame read back from the output (RGBA,
/// the mode's orientation), as the display engine blends it: premultiplied
/// encoded values, `out = cursor + frame × (1 − alpha)`.
pub fn blend_over(frame: &mut crate::render::capture::RgbaImage, cursor: &PlaneCursor) {
    let (w, h) = cursor.picture.size;
    for y in 0..h {
        let fy = cursor.position.1 + y as i32;
        if fy < 0 || fy >= frame.height as i32 {
            continue;
        }
        for x in 0..w {
            let fx = cursor.position.0 + x as i32;
            if fx < 0 || fx >= frame.width as i32 {
                continue;
            }
            let c = &cursor.picture.pixels[((y * w + x) * 4) as usize..][..4];
            let i = ((fy as u32 * frame.width + fx as u32) * 4) as usize;
            let a = u32::from(c[3]);
            let over = |cursor: u8, frame: u8| {
                (u32::from(cursor) + (u32::from(frame) * (255 - a) + 127) / 255).min(255) as u8
            };
            let px = &mut frame.pixels[i..i + 4];
            px[0] = over(c[2], px[0]);
            px[1] = over(c[1], px[1]);
            px[2] = over(c[0], px[2]);
        }
    }
}

/// What the cursor shows, for telling pictures apart cheaply.
enum Source {
    Hidden,
    Named(CursorIcon),
    Surface(WlSurface),
}

impl Limen {
    /// What the screen's cursor shows now: as `Limen::cursor_draw` decides
    /// (`Limen::cursor_surface_allowed`, else the arrow).
    fn cursor_source(&self) -> Source {
        match &self.clients.cursor.status {
            CursorImageStatus::Hidden => Source::Hidden,
            CursorImageStatus::Named(icon) => Source::Named(*icon),
            CursorImageStatus::Surface(surface) => {
                let allowed =
                    self.clients
                        .cursor
                        .surface(self.input.pointer)
                        .is_some_and(|(s, origin)| {
                            &s == surface && self.cursor_surface_allowed(&s, origin)
                        });
                if allowed {
                    Source::Surface(surface.clone())
                } else {
                    Source::Named(CursorIcon::Default)
                }
            }
        }
    }

    /// The cursor's picture for an output of `scale`, `transform` and
    /// `transfer`; `Ok(None)` while it is hidden. Kept while the source
    /// stays (a few at a time).
    fn plane_picture(
        &mut self,
        scale: f64,
        transform: Transform,
        transfer: Transfer,
    ) -> Result<Option<Rc<Made>>, Fallback> {
        let source = self.cursor_source();
        let cursor = &self.clients.cursor;
        let source_key = match &source {
            Source::Hidden => return Ok(None),
            Source::Named(icon) => key_of((icon.name(), cursor.theme_name(), cursor.size())),
            Source::Surface(surface) => {
                // A new buffer, transform or viewport, or a new hotspot
                // (`set_cursor` again).
                let (commit, hotspot) = with_states(surface, |states| {
                    // Its buffer, buffer transform and viewport.
                    let commit = states
                        .data_map
                        .get::<RendererSurfaceStateUserData>()
                        .map(|s| {
                            let s = s.lock().unwrap();
                            format!(
                                "{:?} {:?} {:?}",
                                s.current_commit(),
                                s.buffer_transform(),
                                s.view()
                            )
                        });
                    let hotspot = states
                        .data_map
                        .get::<std::sync::Mutex<CursorImageAttributes>>()
                        .map(|a| {
                            let h = a.lock().unwrap().hotspot;
                            (h.x, h.y)
                        });
                    (commit, hotspot)
                });
                key_of((surface.id(), commit, hotspot))
            }
        };
        let key = key_of((source_key, scale.to_bits(), transform as u32, transfer));
        if let Some((_, found)) = self
            .clients
            .cursor
            .plane
            .pictures
            .iter()
            .find(|(k, _)| *k == key)
        {
            return found.clone().map(Some);
        }
        let made = self.make_upright(&source, scale).and_then(|upright| {
            let (pixels, size) = turn(&upright.pixels, upright.size, transform);
            let pixels = encode(pixels, transfer).ok_or(Fallback::Transfer)?;
            Ok(Rc::new(Made {
                size: upright.size,
                hot: upright.hot,
                floor_pointer: upright.floor_pointer,
                turned: Rc::new(PlanePicture { key, size, pixels }),
            }))
        });
        let pictures = &mut self.clients.cursor.plane.pictures;
        if pictures.len() >= 4 {
            let _ = pictures.remove(0);
        }
        pictures.push((key, made.clone()));
        made.map(Some)
    }

    fn make_upright(&mut self, source: &Source, scale: f64) -> Result<Upright, Fallback> {
        match source {
            Source::Hidden => Err(Fallback::NoPlane),
            Source::Named(icon) => {
                let (image, factor) = self
                    .clients
                    .cursor
                    .named_image(&self.renderer, *icon, scale);
                // As `CursorState::draw_named` places it and
                // `capture::cursor` sizes it.
                let size = (
                    ((f64::from(image.width) * factor * scale).round() as u32).max(1),
                    ((f64::from(image.height) * factor * scale).round() as u32).max(1),
                );
                Ok(Upright {
                    size,
                    hot: [
                        f64::from(image.hotspot.0) * factor,
                        f64::from(image.hotspot.1) * factor,
                    ],
                    floor_pointer: false,
                    pixels: crate::capture::cursor::resample(
                        &image.pixels,
                        (image.width, image.height),
                        size,
                    ),
                })
            }
            Source::Surface(surface) => surface_upright(surface, scale),
        }
    }

    /// The cursor plane of `output` for the frame being made: called by
    /// `output_due` with the cursor quads the frame would compose
    /// (`cursors`). Where the plane takes the cursor, the quads are taken
    /// out and true is returned; the frame's commit (or, if nothing else
    /// changed, a commit of the plane alone: `Backend::cursor_plane_commit`)
    /// carries the plane's picture and position. Otherwise the plane shows
    /// nothing and the cursor is composed, in the same commit.
    pub(crate) fn cursor_plane_frame(
        &mut self,
        output: &Output,
        cursors: &mut Vec<crate::cursor::CursorDraw>,
        lost: bool,
    ) -> bool {
        let name = output.name();
        let mode = self.clients.cursor.plane.mode;
        let available = mode != PlaneMode::Off
            && self.clients.cursor.draw
            && !lost
            && self.backend.cursor_plane_available(output);
        if !available {
            if mode != PlaneMode::Off && self.clients.cursor.draw && !cursors.is_empty() {
                self.clients.cursor.plane.fallback(&name, Fallback::NoPlane);
            }
            let entry = self.clients.cursor.plane.outputs.entry(name).or_default();
            entry.composed = !cursors.is_empty();
            entry.available = false;
            entry.shown = None;
            return false;
        }
        let target = if cursors.is_empty() {
            Ok(None)
        } else if self.keyboard_sign() {
            Err(Fallback::Sign)
        } else {
            self.plane_target(output)
        };
        let result = match target {
            Ok(Some(cursor)) => match self.backend.cursor_plane_show(output, Some(&cursor)) {
                Ok(()) => Ok(Some(cursor)),
                Err(reason) => Err(reason),
            },
            Ok(None) => Ok(None),
            Err(reason) => Err(reason),
        };
        let on_plane = match result {
            Ok(Some(cursor)) => {
                cursors.clear();
                Some(cursor)
            }
            Ok(None) => {
                let _ = self.backend.cursor_plane_show(output, None);
                None
            }
            Err(reason) => {
                let _ = self.backend.cursor_plane_show(output, None);
                self.clients.cursor.plane.fallback(&name, reason);
                None
            }
        };
        let taken = on_plane.is_some();
        let entry = self.clients.cursor.plane.outputs.entry(name).or_default();
        entry.composed = !cursors.is_empty();
        entry.available = true;
        if on_plane.is_some() {
            entry.reason = None;
        }
        entry.shown = on_plane;
        self.clients.cursor.plane.pointer_output = self.pointer_output_name();
        taken
    }

    fn pointer_output_name(&self) -> Option<String> {
        self.scene
            .output_at((self.input.pointer[0], self.input.pointer[1]).into())
            .map(Output::name)
    }

    /// Where the cursor goes on `output`'s plane now: `Ok(None)` when it is
    /// hidden or not on this output.
    fn plane_target(&mut self, output: &Output) -> Result<Option<PlaneCursor>, Fallback> {
        let scale = output.current_scale().fractional_scale();
        let transform = output.current_transform();
        let transfer = Transfer::Srgb;
        let Some(picture) = self.plane_picture(scale, transform, transfer)? else {
            return Ok(None);
        };
        let area = crate::output::logical_area(output);
        let rect = upright_rect(
            self.input.pointer,
            picture.hot,
            picture.floor_pointer,
            [f64::from(area.loc.x), f64::from(area.loc.y)],
            scale,
            picture.size,
        );
        let size = crate::output::upright_pixel_size(output);
        Ok(
            plane_position(rect, transform, size).map(|position| PlaneCursor {
                picture: picture.turned.clone(),
                position,
            }),
        )
    }

    /// The pointer moved: with the cursor on planes, the planes follow
    /// after the dispatch without a frame; otherwise a frame, as before.
    /// Returns whether the planes take it.
    pub(crate) fn cursor_plane_moved(&mut self) -> bool {
        let plane = &self.clients.cursor.plane;
        if plane.mode == PlaneMode::Off || !plane.in_use() {
            return false;
        }
        self.clients.cursor.plane.motion_due = true;
        true
    }

    /// After every dispatch: a pointer that moved goes to the planes'
    /// new positions, each a commit of that plane alone, if nothing else
    /// needs a frame; otherwise the frames are asked for.
    pub(crate) fn cursor_plane_after_dispatch(&mut self) {
        if !std::mem::take(&mut self.clients.cursor.plane.motion_due) {
            return;
        }
        if self.cursor_plane_follow() {
            self.clients.cursor.plane.moves += 1;
        } else {
            self.clients.cursor.plane.motion_frames += 1;
            self.mark_changed();
        }
    }

    /// Moves the cursor on every output's plane without a frame. False if
    /// a frame is needed (and then nothing was changed that the frame does
    /// not make right).
    fn cursor_plane_follow(&mut self) -> bool {
        if self.clients.selection.dnd_icon.is_some()
            || self.capture.wants_pointer_frames()
            || self.renderer.gpu.is_lost()
            || self.pointer_output_name() != self.clients.cursor.plane.pointer_output
        {
            return false;
        }
        let outputs: Vec<Output> = self
            .scene
            .outputs()
            .iter()
            .filter(|o| self.backend.output_presents(o))
            .cloned()
            .collect();
        let mut moves = Vec::new();
        for output in &outputs {
            let name = output.name();
            let Some(state) = self.clients.cursor.plane.outputs.get(&name) else {
                return false;
            };
            if state.composed {
                return false;
            }
            if self.frame_due(output) {
                // A frame of it is coming: that carries the cursor.
                continue;
            }
            let shown = state.shown.clone();
            let target = match self.plane_target(output) {
                Ok(target) => target,
                Err(_) => return false,
            };
            if target == shown {
                continue;
            }
            if target.as_ref().map(|c| c.picture.key) != shown.as_ref().map(|c| c.picture.key)
                && target.is_some()
            {
                // A new picture on this plane: the frame path tries it (and
                // composes it if the plane refuses).
                return false;
            }
            moves.push((output.clone(), target));
        }
        for (output, target) in moves {
            if self
                .backend
                .cursor_plane_show(&output, target.as_ref())
                .is_err()
            {
                return false;
            }
            self.backend.cursor_plane_commit(&output);
            if let Some(state) = self.clients.cursor.plane.outputs.get_mut(&output.name()) {
                state.shown = target;
            }
        }
        true
    }

    /// The picture the plane of `output` shows over the frame read back
    /// from it (debug screenshots), if any.
    pub fn cursor_plane_shown(&self, output: &Output) -> Option<PlaneCursor> {
        self.clients.cursor.plane.shown(&output.name()).cloned()
    }
}

/// A client's cursor surface upright at `scale`: its `wl_shm` buffer at its
/// logical size times the scale (resampled as the composed one is scaled),
/// hotspot at the pointer rounded down.
fn surface_upright(surface: &WlSurface, scale: f64) -> Result<Upright, Fallback> {
    let (buffer, logical, plain) = with_states(surface, |states| {
        let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let state = state.lock().unwrap();
        let view = state.view()?;
        let buffer_size = state.buffer_size()?;
        // The whole buffer, unturned: what the CPU copy can show.
        let whole = view.src.loc.x == 0.0
            && view.src.loc.y == 0.0
            && (view.src.size.w - f64::from(buffer_size.w)).abs() < 1e-6
            && (view.src.size.h - f64::from(buffer_size.h)).abs() < 1e-6;
        Some((
            state.buffer()?.clone(),
            view.dst,
            whole && state.buffer_transform() == Transform::Normal,
        ))
    })
    .ok_or(Fallback::ClientBuffer)?;
    if !plain {
        return Err(Fallback::ClientTransform);
    }
    let hotspot = with_states(surface, |states| {
        states
            .data_map
            .get::<std::sync::Mutex<CursorImageAttributes>>()
            .map(|a| a.lock().unwrap().hotspot)
            .unwrap_or_default()
    });
    let (from, pixels) =
        crate::capture::cursor::shm_pixels(&buffer).ok_or(Fallback::ClientBuffer)?;
    let size = (
        ((f64::from(logical.w) * scale).round() as u32).max(1),
        ((f64::from(logical.h) * scale).round() as u32).max(1),
    );
    let limit = crate::protocol::compositor::COORDINATE_LIMIT;
    Ok(Upright {
        size,
        hot: [
            f64::from(hotspot.x.clamp(-limit, limit)),
            f64::from(hotspot.y.clamp(-limit, limit)),
        ],
        floor_pointer: true,
        pixels: crate::capture::cursor::resample(&pixels, from, size),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture whose every pixel says where it came from: B = x, G = y.
    fn numbered(size: (u32, u32)) -> Vec<u8> {
        let mut out = Vec::new();
        for y in 0..size.1 {
            for x in 0..size.0 {
                out.extend_from_slice(&[x as u8, y as u8, 7, 255]);
            }
        }
        out
    }

    const ALL: [Transform; 8] = [
        Transform::Normal,
        Transform::_90,
        Transform::_180,
        Transform::_270,
        Transform::Flipped,
        Transform::Flipped90,
        Transform::Flipped180,
        Transform::Flipped270,
    ];

    /// The turned picture at its plane position shows every pixel where
    /// the present pass shows the composed cursor's pixel: the upright
    /// frame turned as a whole (`output::frame_pixel`), for every
    /// transform, also with the cursor half off the output.
    #[test]
    fn a_turned_picture_lands_where_the_frame_shows_the_cursor() {
        let upright_output = (40u32, 30u32);
        let size = (5u32, 3u32);
        let pixels = numbered(size);
        for transform in ALL {
            for at in [(10, 7), (-2, 4), (37, 28), (0, 0)] {
                let rect = [at.0, at.1, size.0 as i32, size.1 as i32];
                let Some(position) = plane_position(rect, transform, upright_output) else {
                    panic!("{transform:?} {at:?}: missed the output");
                };
                let (turned, tsize) = turn(&pixels, size, transform);
                for y in 0..size.1 {
                    for x in 0..size.0 {
                        let (ux, uy) = (at.0 + x as i32, at.1 + y as i32);
                        if ux < 0
                            || uy < 0
                            || ux >= upright_output.0 as i32
                            || uy >= upright_output.1 as i32
                        {
                            continue;
                        }
                        let (fx, fy) = crate::output::frame_pixel(
                            transform,
                            (ux as u32, uy as u32),
                            upright_output,
                        );
                        let (px, py) = (fx as i32 - position.0, fy as i32 - position.1);
                        assert!(
                            px >= 0 && py >= 0 && (px as u32) < tsize.0 && (py as u32) < tsize.1,
                            "{transform:?} {at:?}: pixel {x},{y} falls off the plane picture"
                        );
                        let i = ((py as u32 * tsize.0 + px as u32) * 4) as usize;
                        assert_eq!(
                            &turned[i..i + 2],
                            &[x as u8, y as u8],
                            "{transform:?} {at:?}: pixel {x},{y}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_cursor_off_the_output_is_not_on_its_plane() {
        let out = (100, 50);
        let t = Transform::Normal;
        assert_eq!(plane_position([100, 10, 24, 24], t, out), None);
        assert_eq!(plane_position([-24, 10, 24, 24], t, out), None);
        assert_eq!(plane_position([10, 50, 24, 24], t, out), None);
        assert_eq!(plane_position([-23, -23, 24, 24], t, out), Some((-23, -23)));
        // Turned: a rotated output of 50x100 upright (the mode 100x50).
        assert_eq!(
            plane_position([0, 0, 10, 20], Transform::_90, (50, 100)),
            Some((80, 0))
        );
    }

    /// The rectangle's corner is rounded as the frame rounds the composed
    /// cursor's (`physical_rect`), at fractional scales too.
    #[test]
    fn the_corner_is_where_the_composed_cursor_is() {
        // Scale 1: pointer minus hotspot.
        assert_eq!(
            upright_rect([100.7, 20.2], [4.0, 2.0], false, [0.0, 0.0], 1.0, (24, 24)),
            [97, 18, 24, 24]
        );
        // A client surface: from the pointer rounded down.
        assert_eq!(
            upright_rect([100.7, 20.2], [4.0, 2.0], true, [0.0, 0.0], 1.0, (16, 16)),
            [96, 18, 16, 16]
        );
        // Scale 1.25 on a second output at x = 1920: (2000.5 - 3 - 1920)
        // × 1.25 = 96.875 → 97.
        assert_eq!(
            upright_rect(
                [2000.5, 10.0],
                [3.0, 0.0],
                false,
                [1920.0, 0.0],
                1.25,
                (30, 30)
            ),
            [97, 13, 30, 30]
        );
        // Scale 2: whole pixels doubled.
        assert_eq!(
            upright_rect([10.0, 10.0], [1.5, 0.5], false, [0.0, 0.0], 2.0, (48, 48)),
            [17, 19, 48, 48]
        );
    }

    #[test]
    fn srgb_outputs_take_the_encoded_values_as_they_are() {
        let pixels: Vec<u8> = (0..=255u8).flat_map(|v| [v, v, v, v]).collect();
        assert_eq!(encode(pixels.clone(), Transfer::Srgb), Some(pixels));
        // Decoding to linear light and encoding for an sRGB output again
        // gives the same 8-bit values: nothing is lost by not doing it.
        use crate::render::color::{linear_to_srgb, srgb_to_linear};
        for v in 0..=255u8 {
            let c = f32::from(v) / 255.0;
            assert_eq!((linear_to_srgb(srgb_to_linear(c)) * 255.0).round() as u8, v);
        }
    }

    #[test]
    fn blending_is_premultiplied_over() {
        let mut frame = crate::render::capture::RgbaImage {
            width: 3,
            height: 1,
            pixels: vec![100, 150, 200, 255, 100, 150, 200, 255, 100, 150, 200, 255],
        };
        let cursor = PlaneCursor {
            picture: Rc::new(PlanePicture {
                key: 1,
                size: (3, 1),
                // B, G, R, A: opaque red, transparent, half white.
                pixels: vec![0, 0, 255, 255, 0, 0, 0, 0, 128, 128, 128, 128],
            }),
            position: (0, 0),
        };
        blend_over(&mut frame, &cursor);
        assert_eq!(&frame.pixels[0..4], &[255, 0, 0, 255]);
        assert_eq!(&frame.pixels[4..8], &[100, 150, 200, 255]);
        // 128 + 100 × 127 / 255 = 128 + 49.8.
        assert_eq!(&frame.pixels[8..12], &[178, 203, 228, 255]);
        // Off the frame: nothing, no panic.
        let off = PlaneCursor {
            position: (-2, 5),
            ..cursor
        };
        blend_over(&mut frame, &off);
    }

    #[test]
    fn modes_parse() {
        assert_eq!(PlaneMode::parse("off"), Some(PlaneMode::Off));
        assert_eq!(PlaneMode::parse("on"), Some(PlaneMode::On));
        assert_eq!(PlaneMode::parse("auto"), Some(PlaneMode::Auto));
        assert_eq!(PlaneMode::parse("maybe"), None);
        assert_eq!(PlaneMode::default(), PlaneMode::Auto);
    }
}
