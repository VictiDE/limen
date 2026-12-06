//! The pointer's picture: what clients ask for (a surface of their own with
//! a hotspot, a named shape through `wp_cursor_shape_v1`, or nothing), the
//! xcursor theme that named shapes come from, and the quad the frame draws.
//!
//! The cursor is laid over each frame by the present pass, over everything
//! and not composed into the working image (`render::frame`), so captures
//! take the frame with it or without it; where the backend has a cursor
//! plane that takes it, it is on that plane instead (`crate::cursor_plane`,
//! `LIMEN_CURSOR_PLANE`). The headless backend draws it only
//! when asked (`Options::draw_cursor`), so that pictures of tests that move
//! the pointer stay as they were. Captures draw the same picture whether
//! the screen does or not (`crate::capture`).
//!
//! - **Theme.** `XCURSOR_THEME` and `XCURSOR_SIZE` (else the settings'
//!   `[cursor]`, else `default` at 24), loaded with the `xcursor` crate from
//!   the usual search path. A named shape tries its CSS name, then the
//!   older X names (`left_ptr` for `default`, ...). Without any image the
//!   cursor is a built-in arrow.
//! - **Scale.** The cursor's size is in logical pixels; on an output of scale
//!   s the image nearest to size × s pixels (the next larger if there is
//!   one) is drawn at size × s, so the cursor is equally big and sharp on
//!   every scale. A client surface is drawn like any surface, at the
//!   output's scale.
//! - Animated cursors show their first frame. (A client that animates its
//!   own cursor surface commits each image: a new picture each time, on the
//!   plane too.)

use std::collections::HashMap;

use smithay::{
    backend::renderer::utils::CommitCounter,
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_surface::WlSurface},
    utils::{Logical, Point},
    wayland::compositor::with_states,
};

use crate::render::{Renderer, import::ImportedFrom};

/// The default cursor theme and size, when neither the environment nor the
/// settings name one.
pub const DEFAULT_THEME: &str = "default";
pub const DEFAULT_SIZE: u32 = 24;

/// A cursor image ready for the frame: its texture and where it goes.
#[derive(Debug, Clone)]
pub struct CursorDraw {
    pub bind_group: wgpu::BindGroup,
    /// x, y, width, height in global logical coordinates.
    pub dst: [f64; 4],
    /// Identifies the image, for damage.
    pub contents: ImportedFrom,
    /// Which texture coordinates the corners show (a client surface's
    /// viewport and buffer transform; all of a theme image).
    pub uv: crate::render::passes::compose::UvMap,
}

/// One decoded cursor image (premultiplied BGRA, as xcursor files store it).
#[derive(Debug, Clone)]
pub struct CursorImage {
    /// The size the theme made it for, in pixels.
    pub nominal: u32,
    pub width: u32,
    pub height: u32,
    pub hotspot: (u32, u32),
    pub pixels: Vec<u8>,
}

#[derive(Debug)]
struct Uploaded {
    image: CursorImage,
    bind_group: wgpu::BindGroup,
    _texture: wgpu::Texture,
    id: usize,
}

/// The cursor's state; one per seat.
#[derive(Debug)]
pub struct CursorState {
    /// What the client under the pointer asked for (or the default).
    pub status: CursorImageStatus,
    /// Draw the cursor into frames.
    pub draw: bool,
    /// The cursor on the backend's cursor planes (`crate::cursor_plane`).
    pub plane: crate::cursor_plane::PlaneCursors,
    theme_name: String,
    /// Logical pixels.
    size: u32,
    theme: Option<xcursor::CursorTheme>,
    /// Images by shape name and wanted pixel size; `None` when the theme has
    /// none.
    images: HashMap<(&'static str, u32), Option<std::rc::Rc<Uploaded>>>,
    next_id: usize,
}

impl CursorState {
    /// `theme` and `size` are the settings' values; `XCURSOR_THEME` and
    /// `XCURSOR_SIZE` win over them, as they do for clients.
    pub fn new(theme: Option<&str>, size: Option<u32>, draw: bool) -> Self {
        let env_theme = std::env::var("XCURSOR_THEME")
            .ok()
            .filter(|t| !t.is_empty());
        let env_size = std::env::var("XCURSOR_SIZE")
            .ok()
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|s| *s > 0);
        let mut state = Self {
            status: CursorImageStatus::default_named(),
            draw,
            plane: crate::cursor_plane::PlaneCursors::new(
                crate::cursor_plane::PlaneMode::from_env(crate::cursor_plane::PlaneMode::Auto),
            ),
            theme_name: String::new(),
            size: DEFAULT_SIZE,
            theme: None,
            images: HashMap::new(),
            next_id: 1,
        };
        state.set_theme(
            env_theme.as_deref().or(theme).unwrap_or(DEFAULT_THEME),
            env_size.or(size).unwrap_or(DEFAULT_SIZE),
        );
        state
    }

    /// Forgets the uploaded images (made on a GPU device that was lost);
    /// the next frame uploads them again.
    pub fn forget_uploads(&mut self) {
        self.images.clear();
    }

    /// Changes theme and size; the next frame loads the images again.
    pub fn set_theme(&mut self, name: &str, size: u32) {
        if self.theme.is_some() && self.theme_name == name && self.size == size {
            return;
        }
        self.theme_name = name.to_string();
        self.size = size.clamp(8, 256);
        self.theme = Some(xcursor::CursorTheme::load(name));
        self.images.clear();
        tracing::debug!(theme = name, size = self.size, "cursor theme");
    }

    pub fn theme_name(&self) -> &str {
        &self.theme_name
    }

    /// The cursor size in logical pixels.
    pub fn size(&self) -> u32 {
        self.size
    }

    /// The image for `icon` at `scale`, uploaded; loaded the first time.
    fn named(
        &mut self,
        renderer: &Renderer,
        icon: CursorIcon,
        scale: f64,
    ) -> std::rc::Rc<Uploaded> {
        let wanted = (f64::from(self.size) * scale).round().max(1.0) as u32;
        let key = (icon.name(), wanted);
        if let Some(Some(found)) = self.images.get(&key) {
            return found.clone();
        }
        let image = self
            .theme
            .as_ref()
            .and_then(|theme| load_icon(theme, icon, wanted))
            .or_else(|| {
                // The default shape always exists: a built-in arrow when the
                // theme has nothing.
                (icon != CursorIcon::Default)
                    .then(|| {
                        self.theme
                            .as_ref()
                            .and_then(|t| load_icon(t, CursorIcon::Default, wanted))
                    })
                    .flatten()
            })
            .unwrap_or_else(|| builtin_arrow(wanted));
        let uploaded = std::rc::Rc::new(upload(renderer, image, self.next_id));
        self.next_id += 1;
        self.images.insert(key, Some(uploaded.clone()));
        uploaded
    }

    /// The theme's image for `icon` at `scale`, and how much it is
    /// magnified on screen (logical pixels per image pixel).
    pub fn named_image(
        &mut self,
        renderer: &Renderer,
        icon: CursorIcon,
        scale: f64,
    ) -> (CursorImage, f64) {
        let uploaded = self.named(renderer, icon, scale);
        let factor = f64::from(self.size) / f64::from(uploaded.image.nominal.max(1));
        (uploaded.image.clone(), factor)
    }

    /// The named cursor's quad at the pointer, `None` for a client surface
    /// (drawn as a surface, see [`CursorState::surface`]) or a hidden cursor.
    pub fn draw_named(
        &mut self,
        renderer: &Renderer,
        pointer: [f64; 2],
        scale: f64,
    ) -> Option<CursorDraw> {
        let icon = match &self.status {
            CursorImageStatus::Named(icon) => *icon,
            // Drawn as a surface unless it may not be (see
            // `Limen::frame_overlays`): then the default arrow.
            CursorImageStatus::Surface(_) => CursorIcon::Default,
            CursorImageStatus::Hidden => return None,
        };
        let uploaded = self.named(renderer, icon, scale);
        let image = &uploaded.image;
        // The image is made for `nominal` pixels; it is drawn so that the
        // nominal size is the cursor size in logical pixels.
        let factor = f64::from(self.size) / f64::from(image.nominal.max(1));
        let hot = [
            f64::from(image.hotspot.0) * factor,
            f64::from(image.hotspot.1) * factor,
        ];
        Some(CursorDraw {
            bind_group: uploaded.bind_group.clone(),
            dst: [
                pointer[0] - hot[0],
                pointer[1] - hot[1],
                f64::from(image.width) * factor,
                f64::from(image.height) * factor,
            ],
            contents: ImportedFrom {
                buffer: ObjectId::null(),
                commit: CommitCounter::from(uploaded.id),
            },
            uv: crate::render::passes::compose::UvMap::rect([0.0, 0.0, 1.0, 1.0]),
        })
    }

    /// The client's cursor surface and where its origin goes (the pointer
    /// minus the hotspot), if the cursor is one.
    pub fn surface(&self, pointer: [f64; 2]) -> Option<(WlSurface, Point<i32, Logical>)> {
        let CursorImageStatus::Surface(surface) = &self.status else {
            return None;
        };
        if !surface.is_alive() {
            return None;
        }
        let hotspot = with_states(surface, |states| {
            states
                .data_map
                .get::<std::sync::Mutex<CursorImageAttributes>>()
                .map(|a| a.lock().unwrap().hotspot)
                .unwrap_or_default()
        });
        // The hotspot is the client's number (`wl_pointer.set_cursor`), any
        // i32: kept within reach of the screen, so that nothing overflows.
        let limit = crate::protocol::compositor::COORDINATE_LIMIT;
        let origin = Point::from((
            pointer[0].floor() as i32 - hotspot.x.clamp(-limit, limit),
            pointer[1].floor() as i32 - hotspot.y.clamp(-limit, limit),
        ));
        Some((surface.clone(), origin))
    }

    /// The name of what is shown, for the debug state.
    pub fn describe(&self) -> String {
        match &self.status {
            CursorImageStatus::Hidden => "hidden".into(),
            CursorImageStatus::Named(icon) => icon.name().into(),
            CursorImageStatus::Surface(_) => "surface".into(),
        }
    }
}

/// Older names for the CSS cursor names, as themes still ship them.
fn fallback_names(icon: CursorIcon) -> &'static [&'static str] {
    use CursorIcon as C;
    match icon {
        C::Default => &["left_ptr", "arrow", "top_left_arrow"],
        C::Pointer => &["hand2", "hand1", "pointing_hand"],
        C::Text => &["xterm", "ibeam"],
        C::Wait => &["watch"],
        C::Progress => &["left_ptr_watch", "watch"],
        C::Crosshair => &["cross", "tcross"],
        C::Move | C::AllScroll => &["fleur", "size_all"],
        C::Grab => &["openhand", "hand1"],
        C::Grabbing => &["closedhand", "fleur"],
        C::NotAllowed | C::NoDrop => &["crossed_circle", "forbidden"],
        C::EResize => &["right_side"],
        C::WResize => &["left_side"],
        C::NResize => &["top_side"],
        C::SResize => &["bottom_side"],
        C::NeResize => &["top_right_corner"],
        C::NwResize => &["top_left_corner"],
        C::SeResize => &["bottom_right_corner"],
        C::SwResize => &["bottom_left_corner"],
        C::EwResize | C::ColResize => &["sb_h_double_arrow", "h_double_arrow"],
        C::NsResize | C::RowResize => &["sb_v_double_arrow", "v_double_arrow"],
        C::NeswResize => &["fd_double_arrow", "size_bdiag"],
        C::NwseResize => &["bd_double_arrow", "size_fdiag"],
        C::Help => &["question_arrow", "left_ptr_help"],
        C::ContextMenu => &["left_ptr"],
        C::Cell => &["plus"],
        C::VerticalText => &["xterm"],
        C::Alias => &["link"],
        C::Copy => &["copy"],
        C::ZoomIn => &["zoom-in"],
        C::ZoomOut => &["zoom-out"],
        _ => &["left_ptr"],
    }
}

/// Loads `icon` from the theme named `theme` (see [`load_icon`]).
pub fn load_named(theme: &str, icon: CursorIcon, wanted: u32) -> Option<CursorImage> {
    load_icon(&xcursor::CursorTheme::load(theme), icon, wanted)
}

/// Loads `icon` from `theme`, the image nearest to `wanted` pixels.
pub fn load_icon(
    theme: &xcursor::CursorTheme,
    icon: CursorIcon,
    wanted: u32,
) -> Option<CursorImage> {
    let path = std::iter::once(icon.name())
        .chain(fallback_names(icon).iter().copied())
        .find_map(|name| theme.load_icon(name))?;
    let bytes = std::fs::read(&path).ok()?;
    let images = xcursor::parser::parse_xcursor(&bytes)?;
    // The smallest nominal size at least as big as wanted, else the biggest.
    let nominal = images
        .iter()
        .map(|i| i.size)
        .filter(|s| *s >= wanted)
        .min()
        .or_else(|| images.iter().map(|i| i.size).max())?;
    let image = images.into_iter().find(|i| i.size == nominal)?;
    if image.width == 0 || image.height == 0 {
        return None;
    }
    Some(CursorImage {
        nominal: image.size,
        width: image.width,
        height: image.height,
        hotspot: (image.xhot, image.yhot),
        // The file's byte order: B, G, R, A, premultiplied.
        pixels: image.pixels_rgba,
    })
}

/// The arrow drawn when no theme has a cursor: white with a black outline,
/// `size` pixels tall, the tip at the top-left.
pub fn builtin_arrow(size: u32) -> CursorImage {
    // The outline in arrow units, 20 units tall.
    const ARROW: [(f32, f32); 7] = [
        (0.5, 0.5),
        (0.5, 16.0),
        (4.5, 12.5),
        (7.5, 18.5),
        (10.0, 17.5),
        (7.0, 11.5),
        (12.0, 11.5),
    ];
    let unit = size as f32 / 20.0;
    let width = (14.0 * unit).ceil() as u32;
    let height = size;
    let mut pixels = vec![0u8; (width * height * 4) as usize];
    for y in 0..height {
        for x in 0..width {
            // 4x4 samples per pixel.
            let (mut fill, mut edge) = (0.0f32, 0.0f32);
            for sy in 0..4 {
                for sx in 0..4 {
                    let p = (
                        (x as f32 + (sx as f32 + 0.5) / 4.0) / unit,
                        (y as f32 + (sy as f32 + 0.5) / 4.0) / unit,
                    );
                    let d = polygon_distance(&ARROW, p) * unit;
                    if d < 0.0 {
                        fill += 1.0 / 16.0;
                    }
                    if d < 1.2 {
                        edge += 1.0 / 16.0;
                    }
                }
            }
            let i = ((y * width + x) * 4) as usize;
            let white = (fill * 255.0).round() as u8;
            pixels[i..i + 4].copy_from_slice(&[white, white, white, (edge * 255.0).round() as u8]);
        }
    }
    CursorImage {
        nominal: size,
        width,
        height,
        hotspot: (0, 0),
        pixels,
    }
}

/// Signed distance to a polygon, negative inside.
fn polygon_distance(v: &[(f32, f32)], p: (f32, f32)) -> f32 {
    let sub = |a: (f32, f32), b: (f32, f32)| (a.0 - b.0, a.1 - b.1);
    let dot = |a: (f32, f32), b: (f32, f32)| a.0 * b.0 + a.1 * b.1;
    let mut d = dot(sub(p, v[0]), sub(p, v[0]));
    let mut s = 1.0;
    let mut j = v.len() - 1;
    for i in 0..v.len() {
        let e = sub(v[j], v[i]);
        let w = sub(p, v[i]);
        let t = (dot(w, e) / dot(e, e)).clamp(0.0, 1.0);
        let b = (w.0 - e.0 * t, w.1 - e.1 * t);
        d = d.min(dot(b, b));
        let c = [p.1 >= v[i].1, p.1 < v[j].1, e.0 * w.1 > e.1 * w.0];
        if c.iter().all(|c| *c) || c.iter().all(|c| !*c) {
            s = -s;
        }
        j = i;
    }
    s * d.sqrt()
}

fn upload(renderer: &Renderer, image: CursorImage, id: usize) -> Uploaded {
    let device = &renderer.gpu.device;
    let size = wgpu::Extent3d {
        width: image.width,
        height: image.height,
        depth_or_array_layers: 1,
    };
    let texture = crate::render::accounting::texture(
        device,
        crate::render::accounting::Kind::Cursor,
        "pointer",
        "cursor",
        &wgpu::TextureDescriptor {
            label: None,
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Bgra8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        },
    );
    renderer.gpu.queue.write_texture(
        wgpu::TexelCopyTextureInfo {
            texture: &texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        &image.pixels,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(image.width * 4),
            rows_per_image: Some(image.height),
        },
        size,
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("cursor"),
        layout: &renderer.compose.texture_layout,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::Sampler(&renderer.compose.sampler),
            },
        ],
    });
    Uploaded {
        image,
        bind_group,
        _texture: texture,
        id,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_builtin_arrow_has_a_tip_and_an_outline() {
        let arrow = builtin_arrow(24);
        assert_eq!(arrow.height, 24);
        let at = |x: u32, y: u32| {
            let i = ((y * arrow.width + x) * 4) as usize;
            [arrow.pixels[i], arrow.pixels[i + 3]]
        };
        // Inside the body: white and opaque.
        assert_eq!(at(3, 10), [255, 255]);
        // Far right of the tip row: nothing.
        assert_eq!(at(arrow.width - 1, 1), [0, 0]);
        // The outline along the left edge: mostly covered, darker than the
        // body.
        let [white, alpha] = at(0, 10);
        assert!(white < 255 && alpha > 128, "{white} {alpha}");
    }
}
