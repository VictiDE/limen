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
        compose::{Quad, QuadClip},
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
    uv: [f32; 4],
    drawn: DrawnSurface,
    /// The client dmabuf it samples, which needs ownership barriers.
    dmabuf: Option<std::sync::Arc<DmabufTexture>>,
}

/// Renders `surfaces` (back to front) over `background` into `target`,
/// unless the frame would equal the last one.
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
    render(renderer, state, size, None, scale, background, surfaces)
}

fn render(
    renderer: &mut Renderer,
    state: &mut OutputRenderState,
    size: (u32, u32),
    target: Option<RenderTarget<'_>>,
    scale: f64,
    background: LinearRgba,
    surfaces: &[SceneSurface],
) -> FrameOutcome {
    let importer = Importer {
        gpu: &renderer.gpu,
        layout: &renderer.compose.texture_layout,
        sampler: &renderer.compose.sampler,
        dmabuf: renderer.dmabuf.as_ref(),
        retirement: &renderer.retirement,
    };
    let high_contrast = renderer.material.high_contrast;
    let prepared: Vec<Prepared> = surfaces
        .iter()
        .filter_map(|surface| prepare_surface(&importer, surface, scale, high_contrast))
        .collect();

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
    renderer.gpu.queue.submit(buffers);
    renderer.retirement.frame_submitted(&renderer.gpu.queue);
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

        // Logical to physical pixels of the output.
        let physical = |v: f64| (v * scale) as f32;
        let dst = surface.dst.map(physical);
        let clip = surface.clip.map(|c| QuadClip {
            rect: c.rect.map(physical),
            radii: c.radii.map(physical),
        });
        let (bw, bh) = (f64::from(buffer_size.w), f64::from(buffer_size.h));
        let mut uv = [
            (view.src.loc.x / bw) as f32,
            (view.src.loc.y / bh) as f32,
            (view.src.size.w / bw) as f32,
            (view.src.size.h / bh) as f32,
        ];
        if texture.y_inverted {
            // Rows are stored bottom to top: walk v the other way.
            uv[1] = 1.0 - uv[1];
            uv[3] = -uv[3];
        }
        Some(Prepared {
            bind_group: texture.bind_group.clone(),
            opaque: texture.opaque,
            dmabuf: texture.dmabuf().cloned(),
            uv,
            drawn: DrawnSurface {
                contents: texture.source.clone(),
                dst,
                src: view.src,
                opacity: surface.opacity,
                clip,
                glass: material::surface_glass(
                    states,
                    SurfaceMapping {
                        dst,
                        logical: surface.logical_size,
                        opacity: surface.opacity,
                        clip,
                    },
                    high_contrast,
                ),
            },
        })
    })
}
