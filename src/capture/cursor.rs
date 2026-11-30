//! The cursor as cursor capture sessions hand it out: the picture the
//! screen shows (a theme shape, or the client's cursor surface), as an
//! image of its own in the source's buffer pixels, with its hotspot.
//!
//! It is made on the CPU (`ARGB8888`, premultiplied, the cursor image
//! session's only format), so that it needs no GPU and no dmabuf: a theme
//! image is copied, or resampled where the scale asks for another size; a
//! client's cursor surface is read from its `wl_shm` buffer. A cursor
//! surface in a dmabuf (rare: toolkits draw cursors into shm) is handed out
//! as the theme's default arrow instead.

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    input::pointer::{CursorIcon, CursorImageAttributes, CursorImageStatus},
    reexports::wayland_server::{Resource, protocol::wl_shm},
    wayland::{compositor::with_states, shm},
};

use crate::Limen;

/// A cursor image for a cursor session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Picture {
    /// Tells pictures apart: a new shape, a new client buffer, another size.
    pub key: u64,
    pub size: (u32, u32),
    /// The hotspot, from the image's top-left corner, in its pixels.
    pub hotspot: (i32, i32),
    /// Bytes B, G, R, A (premultiplied, sRGB-encoded), rows without padding.
    pub pixels: Vec<u8>,
}

fn key_of(parts: impl std::hash::Hash) -> u64 {
    use std::hash::Hasher;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut hasher);
    hasher.finish()
}

/// Resamples premultiplied BGRA `pixels` of `from` to `to` (bilinear,
/// pixel centres).
pub fn resample(pixels: &[u8], from: (u32, u32), to: (u32, u32)) -> Vec<u8> {
    if from == to {
        return pixels.to_vec();
    }
    let mut out = Vec::with_capacity((to.0 * to.1 * 4) as usize);
    let at = |x: i64, y: i64, c: usize| -> f64 {
        let x = x.clamp(0, i64::from(from.0) - 1) as u32;
        let y = y.clamp(0, i64::from(from.1) - 1) as u32;
        f64::from(pixels[((y * from.0 + x) * 4) as usize + c])
    };
    for y in 0..to.1 {
        let sy = (f64::from(y) + 0.5) * f64::from(from.1) / f64::from(to.1) - 0.5;
        let (y0, fy) = (sy.floor() as i64, sy - sy.floor());
        for x in 0..to.0 {
            let sx = (f64::from(x) + 0.5) * f64::from(from.0) / f64::from(to.0) - 0.5;
            let (x0, fx) = (sx.floor() as i64, sx - sx.floor());
            for c in 0..4 {
                let top = at(x0, y0, c) * (1.0 - fx) + at(x0 + 1, y0, c) * fx;
                let bottom = at(x0, y0 + 1, c) * (1.0 - fx) + at(x0 + 1, y0 + 1, c) * fx;
                out.push((top * (1.0 - fy) + bottom * fy).round().clamp(0.0, 255.0) as u8);
            }
        }
    }
    out
}

/// The pixels of a `wl_shm` buffer as premultiplied BGRA rows without
/// padding (`XRGB8888` made opaque); `None` for other buffers.
pub(crate) fn shm_pixels(
    buffer: &smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer,
) -> Option<((u32, u32), Vec<u8>)> {
    shm::with_buffer_contents(buffer, |ptr, len, data| {
        let opaque = match data.format {
            wl_shm::Format::Argb8888 => false,
            wl_shm::Format::Xrgb8888 => true,
            _ => return None,
        };
        let (w, h) = (data.width.max(0) as u32, data.height.max(0) as u32);
        let (offset, stride) = (data.offset.max(0) as usize, data.stride.max(0) as usize);
        if w == 0 || h == 0 || offset + stride * (h as usize - 1) + w as usize * 4 > len {
            return None;
        }
        // SAFETY: smithay maps the pool for the closure; the range was
        // checked against its length.
        let bytes = unsafe { std::slice::from_raw_parts(ptr, len) };
        let mut out = Vec::with_capacity((w * h * 4) as usize);
        for row in 0..h as usize {
            let start = offset + row * stride;
            let line = &bytes[start..start + w as usize * 4];
            if opaque {
                for p in line.as_chunks::<4>().0 {
                    out.extend_from_slice(&[p[0], p[1], p[2], 255]);
                }
            } else {
                out.extend_from_slice(line);
            }
        }
        Some(((w, h), out))
    })
    .ok()
    .flatten()
}

impl Limen {
    /// The cursor the screen shows, for a cursor session of a source of
    /// `scale`; `None` while it is hidden.
    pub(crate) fn cursor_picture(&mut self, scale: f64) -> Option<Picture> {
        let status = self.clients.cursor.status.clone();
        if let CursorImageStatus::Surface(surface) = &status
            && surface.is_alive()
            && let Some(picture) = surface_picture(surface, scale)
        {
            return Some(picture);
        }
        let icon = match status {
            CursorImageStatus::Hidden => return None,
            CursorImageStatus::Named(icon) => icon,
            CursorImageStatus::Surface(_) => CursorIcon::Default,
        };
        let renderer = &self.renderer;
        let (image, factor) = self.clients.cursor.named_image(renderer, icon, scale);
        let size = (
            ((f64::from(image.width) * factor * scale).round() as u32).max(1),
            ((f64::from(image.height) * factor * scale).round() as u32).max(1),
        );
        let hotspot = (
            (f64::from(image.hotspot.0) * factor * scale).round() as i32,
            (f64::from(image.hotspot.1) * factor * scale).round() as i32,
        );
        Some(Picture {
            key: key_of((icon.name(), image.nominal, size)),
            size,
            hotspot,
            pixels: resample(&image.pixels, (image.width, image.height), size),
        })
    }
}

/// A client's cursor surface as a picture at `scale`: its buffer (shm
/// only), at its logical size times the scale, hotspot scaled with it.
fn surface_picture(
    surface: &smithay::reexports::wayland_server::protocol::wl_surface::WlSurface,
    scale: f64,
) -> Option<Picture> {
    let (buffer, logical, commit) = with_states(surface, |states| {
        let state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let state = state.lock().unwrap();
        Some((
            state.buffer()?.clone(),
            state.view()?.dst,
            state.current_commit(),
        ))
    })?;
    let hotspot = with_states(surface, |states| {
        states
            .data_map
            .get::<std::sync::Mutex<CursorImageAttributes>>()
            .map(|a| a.lock().unwrap().hotspot)
            .unwrap_or_default()
    });
    let (from, pixels) = shm_pixels(&buffer)?;
    let size = (
        ((f64::from(logical.w) * scale).round() as u32).max(1),
        ((f64::from(logical.h) * scale).round() as u32).max(1),
    );
    Some(Picture {
        key: key_of((buffer.id(), format!("{commit:?}"), size)),
        size,
        hotspot: (
            (f64::from(hotspot.x) * scale).round() as i32,
            (f64::from(hotspot.y) * scale).round() as i32,
        ),
        pixels: resample(&pixels, from, size),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_flat_colour_and_doubles_detail() {
        // A 2x1 image, white then clear.
        let pixels = [255, 255, 255, 255, 0, 0, 0, 0];
        assert_eq!(resample(&pixels, (2, 1), (2, 1)), pixels);
        let big = resample(&pixels, (2, 1), (4, 2));
        assert_eq!(big.len(), 4 * 2 * 4);
        // The outer columns keep their colour, the inner ones mix.
        assert_eq!(&big[0..4], &[255, 255, 255, 255]);
        assert_eq!(&big[12..16], &[0, 0, 0, 0]);
        assert!(big[4] > big[8] && big[4] < 255);
    }
}
