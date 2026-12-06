//! Window animations drawn through the user's shaders
//! (`docs/animation-shaders.md`).
//!
//! - [`shader`]: the user's function checked and wrapped into a module.
//! - [`EffectPass`]: the pipelines made from them, the uniforms, and the
//!   draw of one animation from its layers into the working image.
//! - [`EffectLayers`]: an output's two offscreen pictures, made by a frame
//!   with an animation and dropped by the first frame without one.
//! - [`Snapshot`]: a window's surfaces kept to be drawn without the client
//!   (a window closing, the old picture of a resize): clones of their
//!   textures and what drawing them needs, no pixels copied.
//! - [`FrameEffect`]: what the scene asks one frame to draw.

pub mod material;
pub mod shader;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use bytemuck::{Pod, Zeroable};
use smithay::{
    backend::renderer::utils::RendererSurfaceStateUserData,
    reexports::wayland_server::{Resource, backend::ObjectId},
    utils::{Logical, Rectangle},
    wayland::compositor::with_states,
};

use super::{
    GpuDevice, WORKING_FORMAT,
    damage::Rect,
    import::{SurfaceTexture, SurfaceTextureSlot},
    passes::compose::UvMap,
    profile::FrameStats,
};
use crate::{
    protocol::materials::{MaterialRegion, SurfaceBackgroundEffect, SurfaceMaterials},
    scene::{SceneClip, SceneSurface},
};

/// The three animations a shader can draw, and a window drawn through its
/// window shader (`scene::fx`, `docs/window-effects.md`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum EffectKind {
    Open,
    Close,
    Resize,
    /// Not an animation: a window's own shader, by the effect's program.
    Window,
}

impl EffectKind {
    /// The animations (`[motion.shaders]`).
    pub const ALL: [EffectKind; 3] = [EffectKind::Open, EffectKind::Close, EffectKind::Resize];

    pub fn index(self) -> usize {
        self as usize
    }

    /// Its key in `[motion.shaders]`.
    pub fn name(self) -> &'static str {
        match self {
            EffectKind::Open => "open",
            EffectKind::Close => "close",
            EffectKind::Resize => "resize",
            EffectKind::Window => "window",
        }
    }
}

/// The most animations one frame draws through shaders; others are drawn
/// without (an opening or resizing window as it is, a closing one not at
/// all).
pub const MAX_EFFECTS_PER_FRAME: usize = 16;

/// Uniform slots are this far apart (the dynamic offset alignment every
/// device supports).
const UNIFORM_STRIDE: u64 = 256;

/// One surface of a [`Snapshot`].
#[derive(Debug, Clone)]
pub struct FrozenSurface {
    /// The surface it was (its key in the frame's damage description).
    pub id: ObjectId,
    pub texture: SurfaceTexture,
    /// x, y, width, height relative to the node's content corner, before
    /// the node's box fitting and scale.
    pub local: [f64; 4],
    pub logical_size: [f64; 2],
    /// The viewport's source rectangle (for the damage description).
    pub src: Rectangle<f64, Logical>,
    pub uv: UvMap,
    /// `wp_alpha_modifier_v1`.
    pub alpha: f32,
    /// The node's clip applies (content and subsurfaces).
    pub clipped: bool,
    /// The node's confinement applies (all but popups).
    pub confined: bool,
    pub regions: Vec<MaterialRegion>,
    pub blur: Vec<Rectangle<i32, Logical>>,
    /// What it got of its window's effects (`scene::fx`), in its own
    /// pixels.
    pub fx: Option<Arc<crate::scene::fx::SurfaceFx>>,
}

/// A window's surfaces as they were at one moment, ready to be drawn again
/// without the client.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub surfaces: Vec<Arc<FrozenSurface>>,
    /// The content size (window geometry) then, logical pixels.
    pub content: [f64; 2],
}

impl Snapshot {
    /// The snapshot of a window whose surfaces, drawn with the identity
    /// transform from its content corner, are `local` (as
    /// `Scene::window_local_surfaces` gives them: `clip` and `bounds` mark
    /// the surfaces they apply to). Surfaces without a texture on the GPU of
    /// `device` are left out; `None` if nothing is left.
    ///
    /// A surface whose client is gone still has its state here (the handle
    /// keeps it): a client that dies has its objects destroyed in id order,
    /// and its window is taken from `CompositorHandler::destroyed` of its
    /// root surface (before smithay empties its tree) or from
    /// `toplevel_destroyed`, whichever comes first.
    pub fn take(local: &[SceneSurface], content: [f64; 2], device: u64) -> Option<Self> {
        let mut surfaces = Vec::with_capacity(local.len());
        for s in local {
            let frozen = with_states(&s.surface, |states| {
                let renderer_state = states.data_map.get::<RendererSurfaceStateUserData>()?;
                let renderer_state = renderer_state.lock().unwrap();
                let view = renderer_state.view()?;
                let buffer_size = renderer_state.buffer_size()?;
                let transform = renderer_state.buffer_transform();
                let slot = states.data_map.get::<SurfaceTextureSlot>()?;
                let texture = slot.lock().unwrap().clone()?;
                if texture.device != device {
                    return None;
                }
                let uv =
                    super::frame::surface_uv(view.src, buffer_size, transform, texture.y_inverted);
                let regions = if states.cached_state.has::<SurfaceMaterials>() {
                    states
                        .cached_state
                        .get::<SurfaceMaterials>()
                        .current()
                        .regions
                        .clone()
                } else {
                    Vec::new()
                };
                let blur = if states.cached_state.has::<SurfaceBackgroundEffect>() {
                    states
                        .cached_state
                        .get::<SurfaceBackgroundEffect>()
                        .current()
                        .blur
                        .clone()
                } else {
                    Vec::new()
                };
                Some(FrozenSurface {
                    id: s.surface.id(),
                    texture,
                    local: s.dst,
                    logical_size: s.logical_size,
                    src: view.src,
                    uv,
                    alpha: crate::protocol::surface::alpha_multiplier(states),
                    clipped: s.clip.is_some(),
                    confined: s.bounds.is_some(),
                    regions,
                    blur,
                    fx: s.fx.clone(),
                })
            });
            if let Some(frozen) = frozen {
                surfaces.push(Arc::new(frozen));
            }
        }
        (!surfaces.is_empty()).then_some(Snapshot { surfaces, content })
    }
}

/// A frozen surface placed for one frame.
#[derive(Debug, Clone)]
pub struct FrozenDraw {
    pub surface: Arc<FrozenSurface>,
    /// Global logical coordinates, as `SceneSurface::dst`.
    pub dst: [f64; 4],
    pub opacity: f32,
    pub clip: Option<SceneClip>,
    pub bounds: Option<[f64; 4]>,
}

/// What a shader is told about an animation, beyond where it is.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct EffectValues {
    pub progress: f32,
    pub progress_raw: f32,
    pub time: f32,
    pub seed: f32,
    /// Logical pixels.
    pub size: [f32; 2],
    pub size_from: [f32; 2],
    pub size_to: [f32; 2],
}

/// One animation in one frame.
#[derive(Debug, Clone)]
pub struct FrameEffect {
    pub kind: EffectKind,
    /// The window's own surfaces in the frame's list, drawn into the
    /// picture (empty for a closing window).
    pub live: std::ops::Range<usize>,
    /// Where `frozen` and `prev` go in the frame's list: before the surface
    /// of this index.
    pub at: usize,
    /// A closing window's picture.
    pub frozen: Vec<FrozenDraw>,
    /// A resize's old picture.
    pub prev: Vec<FrozenDraw>,
    /// The window geometry as drawn now, global logical coordinates.
    pub geometry: [f64; 4],
    pub values: EffectValues,
    /// A window shader's id (`EffectKind::Window`).
    pub program: Option<u64>,
}

/// Where a quad of a frame with animations is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayerTarget {
    Working,
    /// The picture (the new one of a resize).
    Next,
    /// The old picture of a resize.
    Prev,
}

/// One animation's draw, as the frame recorded it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectDraw {
    pub kind: EffectKind,
    /// A window shader's id (`EffectKind::Window`).
    pub program: Option<u64>,
    /// Its uniforms' slot.
    pub slot: u32,
    /// What it covers in the working image.
    pub canvas: Rect,
}

/// What `material::encode_layers` needs to draw a frame with animations.
pub struct EffectEncode<'a> {
    /// Per quad.
    pub targets: &'a [LayerTarget],
    /// Per quad: the animation (an index into `draws`) whose last quad it
    /// is.
    pub ends: &'a [Option<usize>],
    pub draws: &'a [EffectDraw],
    pub layers: &'a EffectLayers,
}

impl EffectEncode<'_> {
    pub fn view(&self, target: LayerTarget) -> Option<&wgpu::TextureView> {
        match target {
            LayerTarget::Working => None,
            LayerTarget::Next => Some(&self.layers.next_view),
            LayerTarget::Prev => Some(&self.layers.prev_view),
        }
    }
}

/// The uniforms of one animation (`LimenEffect` in the shader).
#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
pub struct EffectUniform {
    pub canvas: [f32; 4],
    pub geometry: [f32; 4],
    pub image: [f32; 4],
    pub timing: [f32; 4],
    pub sizes: [f32; 4],
    pub sizes_to: [f32; 4],
}

/// An output's two offscreen pictures.
#[derive(Debug)]
pub struct EffectLayers {
    pub size: (u32, u32),
    _next: wgpu::Texture,
    pub next_view: wgpu::TextureView,
    _prev: wgpu::Texture,
    pub prev_view: wgpu::TextureView,
    pub bind_group: wgpu::BindGroup,
    count: Arc<AtomicUsize>,
}

impl Drop for EffectLayers {
    fn drop(&mut self) {
        self.count.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A user shader made into a pipeline.
#[derive(Debug)]
struct Program {
    source: Arc<str>,
    pipeline: wgpu::RenderPipeline,
}

/// The pipelines of the animation shaders, and their draw.
#[derive(Debug)]
pub struct EffectPass {
    layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    sampler: wgpu::Sampler,
    uniforms: wgpu::Buffer,
    programs: [Option<Program>; 3],
    /// Window shaders (`limen_window_shader_v1`), by id.
    window_programs: std::collections::HashMap<u64, Program>,
    /// Window shaders drawn by the frames since [`Self::take_window_drawn`],
    /// and whether one of them is animated.
    window_drawn: Vec<u64>,
    /// Layers alive, all outputs together.
    images: Arc<AtomicUsize>,
    /// Kinds whose frame the GPU rejected (switched off until their source
    /// changes; `Limen` reports them).
    pub rejected: [bool; 3],
    /// Animations drawn through a shader so far.
    pub drawn: u64,
    /// Window shaders whose frame the GPU rejected (switched off; `Limen`
    /// reports them).
    pub window_refused: Vec<u64>,
}

impl EffectPass {
    pub fn new(device: &wgpu::Device) -> Self {
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("window animation"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: true,
                        min_binding_size: wgpu::BufferSize::new(
                            std::mem::size_of::<EffectUniform>() as u64,
                        ),
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                texture_entry(2),
                texture_entry(3),
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("window animation"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("window animation"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let uniforms = super::accounting::buffer(
            device,
            super::accounting::Kind::Effects,
            "renderer",
            "window animation uniforms",
            &wgpu::BufferDescriptor {
                label: None,
                size: UNIFORM_STRIDE * MAX_EFFECTS_PER_FRAME as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        );
        Self {
            layout,
            pipeline_layout,
            sampler,
            uniforms,
            programs: [None, None, None],
            window_programs: std::collections::HashMap::new(),
            window_drawn: Vec::new(),
            images: Arc::new(AtomicUsize::new(0)),
            rejected: [false; 3],
            drawn: 0,
            window_refused: Vec::new(),
        }
    }

    /// Makes the pipeline of `kind` from a module [`shader::wrap`] gave
    /// (`None`: no shader for it). Inside an error scope: a module the
    /// device refuses is an error, and `kind` then has none.
    pub fn set_program(
        &mut self,
        gpu: &GpuDevice,
        kind: EffectKind,
        source: Option<Arc<str>>,
    ) -> Result<(), String> {
        let slot = &mut self.programs[kind.index()];
        self.rejected[kind.index()] = false;
        let Some(source) = source else {
            *slot = None;
            return Ok(());
        };
        if slot.as_ref().is_some_and(|p| p.source == source) {
            return Ok(());
        }
        *slot = None;
        let pipeline = self.pipeline(gpu, kind.name(), &source)?;
        self.programs[kind.index()] = Some(Program { source, pipeline });
        Ok(())
    }

    /// A pipeline from a wrapped module, inside an error scope.
    fn pipeline(
        &self,
        gpu: &GpuDevice,
        label: &str,
        source: &str,
    ) -> Result<wgpu::RenderPipeline, String> {
        let device = &gpu.device;
        let scope = super::errors::Scope::push(device);
        let module = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some(label),
            source: wgpu::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(source)),
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("window animation"),
            layout: Some(&self.pipeline_layout),
            vertex: wgpu::VertexState {
                module: &module,
                entry_point: Some(shader::VERTEX_ENTRY),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &module,
                entry_point: Some(shader::FRAGMENT_ENTRY),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: WORKING_FORMAT,
                    blend: Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let errors = scope.pop();
        if !errors.is_empty() {
            return Err(errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; "));
        }
        Ok(pipeline)
    }

    /// Whether `kind` has a pipeline the GPU has not rejected.
    pub fn has(&self, kind: EffectKind) -> bool {
        kind != EffectKind::Window
            && self.programs[kind.index()].is_some()
            && !self.rejected[kind.index()]
    }

    /// Whether this effect can be drawn: its animation's or its window
    /// shader's pipeline is there.
    pub fn has_effect(&self, e: &FrameEffect) -> bool {
        match e.program {
            Some(id) => self.window_programs.contains_key(&id),
            None => self.has(e.kind),
        }
    }

    /// Makes the pipeline of window shader `id` from a module
    /// [`shader::wrap_window`] gave, inside an error scope.
    pub fn set_window_program(
        &mut self,
        gpu: &GpuDevice,
        id: u64,
        source: Arc<str>,
    ) -> Result<(), String> {
        if self
            .window_programs
            .get(&id)
            .is_some_and(|p| p.source == source)
        {
            return Ok(());
        }
        self.window_programs.remove(&id);
        let pipeline = self.pipeline(gpu, "window shader", &source)?;
        self.window_programs
            .insert(id, Program { source, pipeline });
        Ok(())
    }

    /// Window shader `id` is drawn no more (destroyed, switched off).
    pub fn remove_window_program(&mut self, id: u64) {
        self.window_programs.remove(&id);
    }

    /// The window shaders' sources, to make them again on a new device.
    pub fn window_sources(&self) -> Vec<(u64, Arc<str>)> {
        self.window_programs
            .iter()
            .map(|(id, p)| (*id, p.source.clone()))
            .collect()
    }

    /// The window shaders drawn since the last call.
    pub fn take_window_drawn(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.window_drawn)
    }

    /// The sources of the pipelines, to make them again on a new device.
    pub fn sources(&self) -> [Option<Arc<str>>; 3] {
        std::array::from_fn(|i| self.programs[i].as_ref().map(|p| p.source.clone()))
    }

    /// Layers alive now, on every output.
    pub fn live_layers(&self) -> usize {
        self.images.load(Ordering::Relaxed)
    }

    /// An output's layers of `size`, made now (`None` if the card has no
    /// memory for them).
    pub fn make_layers(
        &self,
        device: &wgpu::Device,
        owner: &str,
        size: (u32, u32),
    ) -> Option<EffectLayers> {
        let ((next, prev), oom) = super::memory::catch_oom(device, || {
            let make = |what| {
                super::accounting::texture(
                    device,
                    super::accounting::Kind::Effects,
                    owner,
                    what,
                    &wgpu::TextureDescriptor {
                        label: None,
                        size: wgpu::Extent3d {
                            width: size.0,
                            height: size.1,
                            depth_or_array_layers: 1,
                        },
                        mip_level_count: 1,
                        sample_count: 1,
                        dimension: wgpu::TextureDimension::D2,
                        format: WORKING_FORMAT,
                        usage: wgpu::TextureUsages::RENDER_ATTACHMENT
                            | wgpu::TextureUsages::TEXTURE_BINDING,
                        view_formats: &[],
                    },
                )
            };
            (
                make("window animation picture"),
                make("window animation old picture"),
            )
        });
        if oom {
            return None;
        }
        let next_view = next.create_view(&Default::default());
        let prev_view = prev.create_view(&Default::default());
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("window animation"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer: &self.uniforms,
                        offset: 0,
                        size: wgpu::BufferSize::new(std::mem::size_of::<EffectUniform>() as u64),
                    }),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::TextureView(&next_view),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: wgpu::BindingResource::TextureView(&prev_view),
                },
            ],
        });
        self.images.fetch_add(1, Ordering::Relaxed);
        Some(EffectLayers {
            size,
            _next: next,
            next_view,
            _prev: prev,
            prev_view,
            bind_group,
            count: self.images.clone(),
        })
    }

    /// Writes the frame's uniforms, slot by slot.
    pub fn upload(&self, gpu: &GpuDevice, uniforms: &[EffectUniform]) {
        for (i, u) in uniforms.iter().enumerate().take(MAX_EFFECTS_PER_FRAME) {
            gpu.queue.write_buffer(
                &self.uniforms,
                i as u64 * UNIFORM_STRIDE,
                bytemuck::bytes_of(u),
            );
        }
    }

    /// Clears both layers to transparent.
    pub fn clear_layers(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        layers: &EffectLayers,
        stats: &mut FrameStats,
    ) {
        for view in [&layers.next_view, &layers.prev_view] {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("window animation clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            stats.pass();
        }
    }

    /// Draws one animation from `layers` into `target` (the working image,
    /// of `size` pixels), over what is there.
    /// A window shader's pass is timed with `timestamps` (the material
    /// shaders' watchdog, `passes::material::Watch`), when given.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
        layers: &EffectLayers,
        draw: &EffectDraw,
        stats: &mut FrameStats,
        timestamps: Option<wgpu::RenderPassTimestampWrites<'_>>,
    ) {
        let program = match draw.program {
            Some(id) => self.window_programs.get(&id),
            None => self.programs[draw.kind.index()].as_ref(),
        };
        let Some(program) = program else {
            return;
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("window animation"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            timestamp_writes: timestamps,
            ..Default::default()
        });
        stats.pass();
        if !super::passes::set_scissor(&mut pass, &draw.canvas, size) {
            return;
        }
        pass.set_pipeline(&program.pipeline);
        pass.set_bind_group(
            0,
            &layers.bind_group,
            &[(u64::from(draw.slot) * UNIFORM_STRIDE) as u32],
        );
        pass.draw(0..4, 0..1);
        stats.draw(draw.canvas.area());
        self.drawn += 1;
        if let Some(id) = draw.program
            && !self.window_drawn.contains(&id)
        {
            self.window_drawn.push(id);
        }
    }
}

fn texture_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}
