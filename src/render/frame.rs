//! Builds and submits one frame for one output.

use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData, reexports::wayland_server::Resource,
    wayland::compositor::with_states,
};

use super::{
    RenderTarget, Renderer, WORKING_FORMAT,
    color::LinearRgba,
    damage::{Damage, DamageTracker, DrawnSurface, FrameDescription},
    dmabuf::{DmabufTexture, Ownership},
    import::{ImportedFrom, Importer, SurfaceTextureSlot},
    passes::{
        compose::{Quad, QuadClip, UvMap},
        material::{self, GlassOutputState, SurfaceMapping, Working},
    },
};
use crate::scene::SceneSurface;

/// What the renderer keeps per output between frames.
#[derive(Debug, Default)]
pub struct OutputRenderState {
    working: Option<WorkingImage>,
    damage: DamageTracker,
    glass: GlassOutputState,
}

impl OutputRenderState {
    /// Makes the next frame paint in full.
    pub fn reset_damage(&mut self) {
        self.damage.reset();
    }

    /// Makes the next frame paint in full and drops the glass backdrop
    /// images, which keep pixels of earlier frames outside the area a
    /// capture writes. They are made again (cleared) by the next capture.
    pub fn forget(&mut self) {
        self.damage.reset();
        self.glass = GlassOutputState::default();
    }

    /// The working image of the last rendered frame (linear light) and the
    /// present pass's bind group that reads it: what screen capture
    /// converts into clients' buffers (`crate::capture`).
    pub fn last_frame(&self) -> Option<LastFrame<'_>> {
        self.working.as_ref().map(|w| LastFrame {
            size: w.size,
            present_input: &w.present_input,
        })
    }
}

/// See [`OutputRenderState::last_frame`].
#[derive(Debug, Clone, Copy)]
pub struct LastFrame<'a> {
    pub size: (u32, u32),
    pub present_input: &'a wgpu::BindGroup,
}

#[derive(Debug)]
struct WorkingImage {
    size: (u32, u32),
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    present_input: wgpu::BindGroup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameOutcome {
    /// A frame was rendered and submitted to the target.
    Rendered,
    /// Nothing changed since the last frame; the target was not touched.
    Unchanged,
}

/// One surface ready to draw.
struct Prepared {
    bind_group: wgpu::BindGroup,
    opaque: bool,
    uv: UvMap,
    drawn: DrawnSurface,
    /// The client dmabuf it samples, which needs ownership barriers.
    dmabuf: Option<std::sync::Arc<DmabufTexture>>,
}

/// Renders `surfaces` (back to front) over `background` into `target`,
/// unless the frame would equal the last one. `scale` is the output's
/// integer scale; see [`render_frame_scaled`] for fractional scales and the
/// cursor.
pub fn render_frame(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: RenderTarget<'_>,
    scale: f64,
    background: LinearRgba,
    surfaces: &[SceneSurface],
) -> FrameOutcome {
    render(
        renderer,
        state,
        target.size,
        Some(target),
        scale,
        background,
        surfaces,
        None,
    )
}

/// [`render_frame`] with the cursor drawn last, over everything
/// (`crate::cursor`).
pub fn render_frame_with_cursor(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    target: RenderTarget<'_>,
    scale: f64,
    background: LinearRgba,
    surfaces: &[SceneSurface],
    cursor: Option<&crate::cursor::CursorDraw>,
) -> FrameOutcome {
    render(
        renderer,
        state,
        target.size,
        Some(target),
        scale,
        background,
        surfaces,
        cursor,
    )
}

/// Like [`render_frame`] without the present pass: composes `surfaces` into
/// the working image of `state` only, for an image that is not an output's
/// (a window captured alone, see `crate::capture`).
pub fn render_working(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    size: (u32, u32),
    scale: f64,
    background: LinearRgba,
    surfaces: &[SceneSurface],
) -> FrameOutcome {
    render(
        renderer, state, size, None, scale, background, surfaces, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn render(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    size: (u32, u32),
    target: Option<RenderTarget<'_>>,
    scale: f64,
    background: LinearRgba,
    surfaces: &[SceneSurface],
    cursor: Option<&crate::cursor::CursorDraw>,
) -> FrameOutcome {
    let importer = Importer {
        gpu: &renderer.gpu,
        layout: &renderer.compose.texture_layout,
        sampler: &renderer.compose.sampler,
        dmabuf: renderer.dmabuf.as_ref(),
        retirement: &renderer.retirement,
    };
    let high_contrast = renderer.material.high_contrast;
    let mut prepared: Vec<Prepared> = surfaces
        .iter()
        .filter_map(|surface| prepare_surface(&importer, surface, scale, high_contrast))
        .collect();
    if let Some(max) = renderer.max_blur_sigma {
        for glass in prepared.iter_mut().flat_map(|p| p.drawn.glass.iter_mut()) {
            glass.sigma = glass.sigma.min(max * glass.scale);
        }
    }
    if let Some(cursor) = cursor {
        prepared.push(cursor_quad(cursor, scale));
    }

    let description = FrameDescription {
        size,
        background: [background.r, background.g, background.b, background.a],
        surfaces: prepared.iter().map(|p| p.drawn.clone()).collect(),
    };
    if state.damage.damage(description) == Damage::None {
        return FrameOutcome::Unchanged;
    }

    if state.working.as_ref().is_none_or(|w| w.size != size) {
        state.working = Some(create_working_image(renderer, size));
    }
    let working = state.working.as_ref().unwrap();

    let quads: Vec<Quad<'_>> = prepared
        .iter()
        .map(|p| Quad {
            bind_group: &p.bind_group,
            dst: p.drawn.dst,
            src: p.uv,
            opacity: p.drawn.opacity,
            opaque: p.opaque,
            clip: p.drawn.clip,
        })
        .collect();

    let mut encoder = renderer
        .gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame"),
        });
    let glass: Vec<&[material::GlassRegion]> =
        prepared.iter().map(|p| p.drawn.glass.as_slice()).collect();
    material::encode_layers(
        renderer,
        &mut state.glass,
        &mut encoder,
        Working {
            texture: &working.texture,
            view: &working.view,
            size,
        },
        background,
        &quads,
        &glass,
    );
    if let Some(target) = target {
        renderer.present.encode(
            &renderer.gpu.device,
            &mut encoder,
            &working.present_input,
            target.view,
            target.format,
            target.encoding,
        );
    }

    // Client dmabufs come from the client's driver before the frame and go
    // back after it, in the same submission (see `render::dmabuf`).
    let mut dmabufs: Vec<&DmabufTexture> = Vec::new();
    for texture in prepared.iter().filter_map(|p| p.dmabuf.as_deref()) {
        if !dmabufs.iter().any(|t| std::ptr::eq(*t, texture)) {
            dmabufs.push(texture);
        }
    }
    let mut buffers = Vec::with_capacity(3);
    let barriers = renderer.dmabuf.as_ref().filter(|_| !dmabufs.is_empty());
    if let Some(importer) = barriers {
        buffers.push(importer.encode_barriers(&renderer.gpu.device, &dmabufs, Ownership::Acquire));
    }
    buffers.push(encoder.finish());
    if let Some(importer) = barriers {
        buffers.push(importer.encode_barriers(&renderer.gpu.device, &dmabufs, Ownership::Release));
    }
    renderer.gpu.submit(buffers);
    renderer.retirement.frame_submitted(&renderer.gpu);
    FrameOutcome::Rendered
}

fn create_working_image(renderer: &Renderer, size: (u32, u32)) -> WorkingImage {
    let texture = renderer
        .gpu
        .device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("working image"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: WORKING_FORMAT,
            // COPY_SRC: the backdrop is copied out of it.
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                | wgpu::TextureUsages::TEXTURE_BINDING
                | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    let present_input = renderer.present.input(&renderer.gpu.device, &view);
    WorkingImage {
        size,
        texture,
        view,
        present_input,
    }
}

/// Imports the surface's current buffer if it is not on the GPU yet, and
/// works out where it lands.
fn prepare_surface(
    importer: &Importer<'_>,
    surface: &SceneSurface,
    scale: f64,
    high_contrast: bool,
) -> Option<Prepared> {
    with_states(&surface.surface, |states| {
        let renderer_state = states.data_map.get::<RendererSurfaceStateUserData>()?;
        let renderer_state = renderer_state.lock().unwrap();
        let view = renderer_state.view()?;
        let buffer = renderer_state.buffer()?;
        let buffer_size = renderer_state.buffer_size()?;
        if buffer_size.w <= 0 || buffer_size.h <= 0 || view.dst.w <= 0 || view.dst.h <= 0 {
            return None;
        }
        if surface.opacity <= 0.0 || surface.dst[2] <= 0.0 || surface.dst[3] <= 0.0 {
            return None;
        }
        let commit = renderer_state.current_commit();

        states
            .data_map
            .insert_if_missing_threadsafe(SurfaceTextureSlot::default);
        let mut slot = states.data_map.get::<SurfaceTextureSlot>()?.lock().unwrap();
        let wanted = ImportedFrom {
            buffer: buffer.id(),
            commit,
        };
        if slot.as_ref().map(|t| &t.source) != Some(&wanted) {
            match importer.import_buffer(buffer, commit, slot.take()) {
                Ok(texture) => *slot = Some(texture),
                Err(err) => {
                    tracing::warn!(surface = ?surface.surface.id(), "cannot import buffer: {err}");
                    return None;
                }
            }
        }
        let texture = slot.as_ref()?;

        // Logical to physical pixels of the output; edges land on whole
        // pixels so that fractional scales stay sharp.
        let dst = physical_rect(surface.dst, scale);
        let clip = surface.clip.map(|c| QuadClip {
            rect: c.rect.map(|v| (v * scale) as f32),
            radii: c.radii.map(|v| (v * scale) as f32),
        });
        let uv = surface_uv(
            view.src,
            buffer_size,
            renderer_state.buffer_transform(),
            texture.y_inverted,
        );
        let opacity = surface.opacity * crate::protocol::surface::alpha_multiplier(states);
        Some(Prepared {
            bind_group: texture.bind_group.clone(),
            opaque: texture.opaque,
            dmabuf: texture.dmabuf().cloned(),
            uv,
            drawn: DrawnSurface {
                contents: texture.source.clone(),
                dst,
                src: view.src,
                opacity,
                clip,
                glass: material::surface_glass(
                    states,
                    SurfaceMapping {
                        dst,
                        logical: surface.logical_size,
                        opacity,
                        clip,
                    },
                    high_contrast,
                ),
            },
        })
    })
}

/// A rectangle in global logical coordinates to output pixels, with each
/// edge rounded to the nearest pixel (exact at integer scales).
fn physical_rect(r: [f64; 4], scale: f64) -> [f32; 4] {
    let x0 = (r[0] * scale).round();
    let y0 = (r[1] * scale).round();
    let x1 = ((r[0] + r[2]) * scale).round();
    let y1 = ((r[1] + r[3]) * scale).round();
    [x0 as f32, y0 as f32, (x1 - x0) as f32, (y1 - y0) as f32]
}

/// Which texture coordinates a surface's corners show: the viewport's
/// source rectangle (surface coordinates, smithay's `SurfaceView::src`),
/// through the buffer transform, upside down for `Y_INVERT` buffers.
fn surface_uv(
    src: smithay::utils::Rectangle<f64, smithay::utils::Logical>,
    buffer_size: smithay::utils::Size<i32, smithay::utils::Logical>,
    transform: smithay::utils::Transform,
    y_inverted: bool,
) -> UvMap {
    let (bw, bh) = (f64::from(buffer_size.w), f64::from(buffer_size.h));
    let map = |x: f64, y: f64| {
        let [u, v] = crate::protocol::surface::surface_to_buffer_uv(transform, [x / bw, y / bh]);
        // Rows are stored bottom to top: walk v the other way.
        [u, if y_inverted { 1.0 - v } else { v }]
    };
    let (x, y, w, h) = (src.loc.x, src.loc.y, src.size.w, src.size.h);
    let origin = map(x, y);
    let across = map(x + w, y);
    let down = map(x, y + h);
    UvMap {
        origin: [origin[0] as f32, origin[1] as f32],
        x: [
            (across[0] - origin[0]) as f32,
            (across[1] - origin[1]) as f32,
        ],
        y: [(down[0] - origin[0]) as f32, (down[1] - origin[1]) as f32],
    }
}

/// The cursor as the frame's last quad.
fn cursor_quad(cursor: &crate::cursor::CursorDraw, scale: f64) -> Prepared {
    let dst = physical_rect(cursor.dst, scale);
    Prepared {
        bind_group: cursor.bind_group.clone(),
        opaque: false,
        uv: UvMap::rect([0.0, 0.0, 1.0, 1.0]),
        dmabuf: None,
        drawn: DrawnSurface {
            contents: cursor.contents.clone(),
            dst,
            src: smithay::utils::Rectangle::default(),
            opacity: 1.0,
            clip: None,
            glass: Vec::new(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smithay::utils::{Rectangle, Size, Transform};

    #[test]
    fn edges_round_to_pixels() {
        assert_eq!(
            physical_rect([10.0, 20.0, 30.0, 40.0], 1.0),
            [10.0, 20.0, 30.0, 40.0]
        );
        assert_eq!(
            physical_rect([10.0, 20.0, 30.0, 40.0], 2.0),
            [20.0, 40.0, 60.0, 80.0]
        );
        // 1.5: 15, 30 to 60, 90.
        assert_eq!(
            physical_rect([10.0, 20.0, 30.0, 40.0], 1.5),
            [15.0, 30.0, 45.0, 60.0]
        );
        // 1.25: 12.5 rounds to 13 (half away from zero), 50 to 50.
        assert_eq!(
            physical_rect([10.0, 0.0, 30.0, 8.0], 1.25),
            [13.0, 0.0, 37.0, 10.0]
        );
    }

    #[test]
    fn crops_and_transforms_pick_texture_coordinates() {
        let size = Size::from((100, 50));
        let whole = Rectangle::new((0.0, 0.0).into(), (100.0, 50.0).into());
        assert_eq!(
            surface_uv(whole, size, Transform::Normal, false),
            UvMap::rect([0.0, 0.0, 1.0, 1.0])
        );
        let crop = Rectangle::new((25.0, 10.0).into(), (50.0, 25.0).into());
        assert_eq!(
            surface_uv(crop, size, Transform::Normal, false),
            UvMap::rect([0.25, 0.2, 0.5, 0.5])
        );
        assert_eq!(
            surface_uv(whole, size, Transform::Normal, true),
            UvMap {
                origin: [0.0, 1.0],
                x: [1.0, 0.0],
                y: [0.0, -1.0],
            }
        );
        // 90: across the surface walks down the buffer, down the surface
        // walks right to left.
        assert_eq!(
            surface_uv(whole, size, Transform::_90, false),
            UvMap {
                origin: [1.0, 0.0],
                x: [0.0, 1.0],
                y: [-1.0, 0.0],
            }
        );
    }
}
