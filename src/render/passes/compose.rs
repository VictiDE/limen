//! Compose: the background and every surface, back to front, into the linear
//! working image.
//!
//! Each surface is one instanced quad: where it lands (position, and size
//! including any box fitting and node scale), which part of its texture it
//! shows, its opacity (the node's, applied to the premultiplied colour) and
//! an optional rounded clip with per-corner radii, evaluated per pixel with
//! one pixel of anti-aliasing.

use bytemuck::{Pod, Zeroable};

use crate::render::{
    GpuDevice, WORKING_FORMAT,
    color::LinearRgba,
    profile::{FrameStats, clipped_area},
};

/// One textured rectangle.
#[derive(Debug)]
pub struct Quad<'a> {
    pub bind_group: &'a wgpu::BindGroup,
    /// x, y, width, height in output pixels.
    pub dst: [f32; 4],
    /// Which texture coordinates the quad's corners show.
    pub src: UvMap,
    pub opacity: f32,
    /// The texture has no alpha channel.
    pub opaque: bool,
    pub clip: Option<QuadClip>,
}

/// The texture coordinates across a quad, an affine map: the top-left
/// corner shows `origin`, moving across the quad's width adds `x`, down its
/// height adds `y`. A plain crop has `x = (w, 0)`, `y = (0, h)`; buffer
/// transforms (rotations, flips) and `Y_INVERT` swap and negate them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UvMap {
    pub origin: [f32; 2],
    pub x: [f32; 2],
    pub y: [f32; 2],
}

impl UvMap {
    /// The axis-aligned rectangle u, v, width, height.
    pub fn rect(r: [f32; 4]) -> Self {
        Self {
            origin: [r[0], r[1]],
            x: [r[2], 0.0],
            y: [0.0, r[3]],
        }
    }
}

/// A rounded rectangle that clips a quad, in output pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QuadClip {
    /// x, y, width, height.
    pub rect: [f32; 4],
    /// top-left, top-right, bottom-right, bottom-left.
    pub radii: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct QuadInstance {
    dst: [f32; 4],
    /// origin u, v; then u, v along the width.
    src: [f32; 4],
    params: [f32; 4],
    clip_rect: [f32; 4],
    clip_radii: [f32; 4],
    /// u, v along the height; unused. Last, as location 5.
    src_y: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Globals {
    output_size: [f32; 2],
    _pad: [f32; 2],
}

#[derive(Debug)]
pub struct ComposePass {
    pipeline: wgpu::RenderPipeline,
    globals: wgpu::Buffer,
    globals_group: wgpu::BindGroup,
    /// Layout of a surface texture's bind group: texture and sampler.
    pub texture_layout: wgpu::BindGroupLayout,
    pub sampler: wgpu::Sampler,
    instances: Option<wgpu::Buffer>,
}

impl ComposePass {
    pub fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../shaders/compose.wgsl"));
        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compose globals"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let texture_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("surface texture"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
            ],
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compose"),
            bind_group_layouts: &[Some(&globals_layout), Some(&texture_layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("compose"),
            layout: Some(&layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[Some(wgpu::VertexBufferLayout {
                    array_stride: std::mem::size_of::<QuadInstance>() as u64,
                    step_mode: wgpu::VertexStepMode::Instance,
                    attributes: &wgpu::vertex_attr_array![
                        0 => Float32x4,
                        1 => Float32x4,
                        2 => Float32x4,
                        3 => Float32x4,
                        4 => Float32x4,
                        5 => Float32x4,
                    ],
                })],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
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
        let globals = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("compose globals"),
            size: std::mem::size_of::<Globals>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let globals_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("compose globals"),
            layout: &globals_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: globals.as_entire_binding(),
            }],
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("surface"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        Self {
            pipeline,
            globals,
            globals_group,
            texture_layout,
            sampler,
            instances: None,
        }
    }

    /// Records the pass: clear `target` to `background`, then draw `quads`
    /// in order.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        gpu: &GpuDevice,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
        background: LinearRgba,
        quads: &[Quad<'_>],
        stats: &mut FrameStats,
    ) {
        self.upload(gpu, size, quads);
        self.draw(
            encoder,
            target,
            size,
            Some(background),
            0..quads.len(),
            quads,
            stats,
        );
    }

    /// Uploads the frame's quads; [`Self::draw`] then draws ranges of them.
    /// The material pass uses the two to put glass between surfaces.
    pub fn upload(&mut self, gpu: &GpuDevice, size: (u32, u32), quads: &[Quad<'_>]) {
        let (device, queue) = (&gpu.device, &gpu.queue);
        let globals = Globals {
            output_size: [size.0 as f32, size.1 as f32],
            _pad: [0.0; 2],
        };
        queue.write_buffer(&self.globals, 0, bytemuck::bytes_of(&globals));

        let instances: Vec<QuadInstance> = quads
            .iter()
            .map(|q| QuadInstance {
                dst: q.dst,
                src: [q.src.origin[0], q.src.origin[1], q.src.x[0], q.src.x[1]],
                src_y: [q.src.y[0], q.src.y[1], 0.0, 0.0],
                params: [
                    q.opacity,
                    if q.opaque { 1.0 } else { 0.0 },
                    if q.clip.is_some() { 1.0 } else { 0.0 },
                    0.0,
                ],
                clip_rect: q.clip.map(|c| c.rect).unwrap_or_default(),
                clip_radii: q.clip.map(|c| c.radii).unwrap_or_default(),
            })
            .collect();
        let bytes: &[u8] = bytemuck::cast_slice(&instances);
        if !bytes.is_empty() {
            let fits = self
                .instances
                .as_ref()
                .is_some_and(|b| b.size() >= bytes.len() as u64);
            if !fits {
                self.instances = Some(device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("compose quads"),
                    size: (bytes.len() as u64).next_power_of_two().max(1024),
                    usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                }));
            }
            queue.write_buffer(self.instances.as_ref().unwrap(), 0, bytes);
        }
    }

    /// Records drawing `quads[range]` (as uploaded) into `target` (of
    /// `size` pixels), after clearing it to `clear` if given.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
        clear: Option<LinearRgba>,
        range: std::ops::Range<usize>,
        quads: &[Quad<'_>],
        stats: &mut FrameStats,
    ) {
        stats.pass();
        if clear.is_some() {
            // The clear writes every pixel.
            stats.pixels += u64::from(size.0) * u64::from(size.1);
        }
        let load = match clear {
            Some(background) => wgpu::LoadOp::Clear(background.to_wgpu()),
            None => wgpu::LoadOp::Load,
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("compose"),
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: target,
                depth_slice: None,
                resolve_target: None,
                ops: wgpu::Operations {
                    load,
                    store: wgpu::StoreOp::Store,
                },
            })],
            ..Default::default()
        });
        if range.is_empty() {
            return;
        }
        pass.set_pipeline(&self.pipeline);
        pass.set_bind_group(0, &self.globals_group, &[]);
        pass.set_vertex_buffer(0, self.instances.as_ref().unwrap().slice(..));
        for (i, quad) in quads.iter().enumerate().take(range.end).skip(range.start) {
            let i = i as u32;
            pass.set_bind_group(1, quad.bind_group, &[]);
            pass.draw(0..4, i..i + 1);
            stats.draw(clipped_area(quad.dst, size));
        }
    }
}
