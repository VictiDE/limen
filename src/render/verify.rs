//! A test mode that checks damage tracking: with `LIMEN_VERIFY_DAMAGE` set
//! in the environment, every frame is rendered a second time, in full,
//! into images of its own (a reference render: no damage, nothing hidden
//! skipped, no capture reused), and the two working images and the two
//! targets are compared byte for byte. A difference panics with where it
//! is, so any test run in this mode fails on the first frame that partial
//! repaint got wrong.
//!
//! Slow (two frames and four readbacks per frame); for tests only.

use super::{
    RenderTarget, Renderer,
    capture::{TextureRows, read_texture_rows},
};

/// Whether the mode is on (read once per renderer).
pub fn enabled_from_env() -> bool {
    std::env::var_os("LIMEN_VERIFY_DAMAGE").is_some_and(|v| !v.is_empty() && v != "0")
}

/// Makes `slot` hold an image like `like` (size, format) for the
/// reference render, and returns a target of it.
pub(crate) fn reference_target<'a>(
    device: &wgpu::Device,
    slot: &'a mut Option<(wgpu::Texture, wgpu::TextureView)>,
    like: &RenderTarget<'_>,
) -> RenderTarget<'a> {
    let fits = slot
        .as_ref()
        .is_some_and(|(t, _)| (t.width(), t.height()) == like.size && t.format() == like.format);
    if !fits {
        let texture = crate::render::accounting::texture(
            device,
            crate::render::accounting::Kind::Verify,
            "damage check",
            "reference target",
            &wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: like.size.0,
                    height: like.size.1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: like.format,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        *slot = Some((texture, view));
    }
    let (texture, view) = slot.as_ref().unwrap();
    RenderTarget {
        view,
        texture: Some(texture),
        format: like.format,
        size: like.size,
        encoding: like.encoding,
        age: 0,
        chained: true,
    }
}

/// Compares two textures of the same size and format byte for byte.
pub(crate) fn compare(
    renderer: &Renderer,
    what: &str,
    tracked: &wgpu::Texture,
    reference: &wgpu::Texture,
) -> Result<(), String> {
    if (tracked.width(), tracked.height(), tracked.format())
        != (reference.width(), reference.height(), reference.format())
    {
        return Err(format!(
            "{what}: {}x{} {:?} against {}x{} {:?}",
            tracked.width(),
            tracked.height(),
            tracked.format(),
            reference.width(),
            reference.height(),
            reference.format()
        ));
    }
    let read = |t: &wgpu::Texture| -> Result<TextureRows, String> {
        read_texture_rows(&renderer.gpu, t).map_err(|e| format!("{what}: reading back: {e:#}"))
    };
    let (a, b) = (read(tracked)?, read(reference)?);
    let texel = tracked.format().block_copy_size(None).unwrap_or(4) as usize;
    let (w, h) = (tracked.width() as usize, tracked.height() as usize);
    let mut differing = 0u64;
    let mut first = None;
    let mut bbox = [usize::MAX, usize::MAX, 0, 0];
    for y in 0..h {
        let ra = &a.data[y * a.stride..y * a.stride + w * texel];
        let rb = &b.data[y * b.stride..y * b.stride + w * texel];
        if ra == rb {
            continue;
        }
        for x in 0..w {
            let (pa, pb) = (
                &ra[x * texel..(x + 1) * texel],
                &rb[x * texel..(x + 1) * texel],
            );
            if pa != pb {
                differing += 1;
                first.get_or_insert((x, y, pa.to_vec(), pb.to_vec()));
                bbox = [
                    bbox[0].min(x),
                    bbox[1].min(y),
                    bbox[2].max(x + 1),
                    bbox[3].max(y + 1),
                ];
            }
        }
    }
    match first {
        None => Ok(()),
        Some((x, y, pa, pb)) => Err(format!(
            "{what}: {differing} pixels differ from the full repaint, within {bbox:?}; first at \
             ({x}, {y}): {pa:?} instead of {pb:?}"
        )),
    }
}

/// Whether a target can be read back for the comparison.
pub(crate) fn readable(texture: Option<&wgpu::Texture>) -> Option<&wgpu::Texture> {
    texture.filter(|t| {
        t.usage().contains(wgpu::TextureUsages::COPY_SRC)
            && matches!(t.format().block_copy_size(None), Some(4 | 8))
    })
}
