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
    GpuDevice, WORKING_FORMAT, color::LinearRgba, damage::Rect, profile::FrameStats,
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
    /// A window's effects on this quad (`scene::fx`).
    pub fx: QuadFx,
}

/// What a quad draws beyond its texture: nothing, a window's colour
/// operations, or a window's shadow (then no texture is read). Values are
/// in the working image's pixels and linear light.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum QuadFx {
    #[default]
    None,
    /// Saturation, brightness, tint (rgb, amount), dim (rgb, amount).
    Color {
        saturation: f32,
        brightness: f32,
        tint: [f32; 4],
        dim: [f32; 4],
    },
    /// The shape that casts it is the quad's clip; σ, spread and offset in
    /// pixels, the colour premultiplied.
    Shadow {
        sigma: f32,
        spread: f32,
        offset: [f32; 2],
        color: [f32; 4],
    },
}

impl QuadFx {
    /// `params.w` and the three vectors of the instance.
    fn encode(&self) -> (f32, [[f32; 4]; 3]) {
        match *self {
            QuadFx::None => (0.0, [[0.0; 4]; 3]),
            QuadFx::Color {
                saturation,
                brightness,
                tint,
                dim,
            } => (1.0, [[saturation, brightness, 0.0, 0.0], tint, dim]),
            QuadFx::Shadow {
                sigma,
                spread,
                offset,
                color,
            } => (
                2.0,
                [[sigma, spread, offset[0], offset[1]], color, [0.0; 4]],
            ),
        }
    }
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
    /// [`QuadFx`], locations 6 to 8.
    fx: [[f32; 4]; 3],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Pod, Zeroable)]
struct Globals {
    output_size: [f32; 2],
    _pad: [f32; 2],
    /// The background the fill writes, linear light premultiplied, each
    /// channel exactly representable in the working image's half floats.
    fill: [f32; 4],
}

/// A value rounded to the nearest half float (ties to even), as a float:
/// the background is written exactly, whether by a clear or by the fill.
pub fn to_half_precision(x: f32) -> f32 {
    if !x.is_finite() || x == 0.0 {
        return x;
    }
    if x.abs() < 6.103_515_6e-5 {
        // Below the smallest normal half: steps of 2^-24.
        return (x * 16_777_216.0).round_ties_even() / 16_777_216.0;
    }
    let bits = x.to_bits();
    let lsb = (bits >> 13) & 1;
    f32::from_bits((bits + 0x0fff + lsb) & !0x1fff)
}

/// Pipelines and buffers of the compose pass; one per renderer.
#[derive(Debug)]
pub struct ComposePass {
    pipeline: wgpu::RenderPipeline,
    /// The same without blending, for quads that are opaque everywhere
    /// (alpha 1, opacity 1, no clip): blending would give the source
    /// exactly, but read the target first.
    replace_pipeline: wgpu::RenderPipeline,
    /// Writes the background over whatever is there, no blending.
    fill_pipeline: wgpu::RenderPipeline,
    globals: wgpu::Buffer,
    globals_group: wgpu::BindGroup,
    /// Layout of a surface texture's bind group: texture and sampler.
    pub texture_layout: wgpu::BindGroupLayout,
    pub sampler: wgpu::Sampler,
    instances: Option<wgpu::Buffer>,
    /// A transparent texel's bind group, for quads that read no texture
    /// (a window's shadow).
    pub blank: wgpu::BindGroup,
}

impl ComposePass {
    pub fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../shaders/compose.wgsl"));
        let globals_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("compose globals"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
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
        let quad_pipeline = |blend: Option<wgpu::BlendState>| {
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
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
                            6 => Float32x4,
                            7 => Float32x4,
                            8 => Float32x4,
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
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        };
        let pipeline = quad_pipeline(Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING));
        let replace_pipeline = quad_pipeline(None);
        let fill_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("compose fill"),
            bind_group_layouts: &[Some(&globals_layout)],
            immediate_size: 0,
        });
        let fill_pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("compose fill"),
            layout: Some(&fill_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_fill"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_fill"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: WORKING_FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            multiview_mask: None,
            cache: None,
        });
        let globals = crate::render::accounting::buffer(
            device,
            crate::render::accounting::Kind::Renderer,
            "compose pass",
            "compose globals",
            &wgpu::BufferDescriptor {
                label: None,
                size: std::mem::size_of::<Globals>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        );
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
        let blank_texture = crate::render::accounting::texture(
            device,
            crate::render::accounting::Kind::Renderer,
            "compose pass",
            "blank texel",
            &wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: 1,
                    height: 1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Rgba8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            },
        );
        let blank_view = blank_texture.create_view(&wgpu::TextureViewDescriptor::default());
        let blank = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("blank texel"),
            layout: &texture_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&blank_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&sampler),
                },
            ],
        });
        Self {
            pipeline,
            replace_pipeline,
            fill_pipeline,
            globals,
            globals_group,
            texture_layout,
            sampler,
            instances: None,
            blank,
        }
    }

    /// Uploads the frame's quads and background; [`Self::draw`] then draws
    /// ranges of them. The material pass uses the two to put glass between
    /// surfaces.
    pub fn upload(
        &mut self,
        gpu: &GpuDevice,
        size: (u32, u32),
        background: LinearRgba,
        quads: &[Quad<'_>],
    ) {
        let (device, queue) = (&gpu.device, &gpu.queue);
        let globals = Globals {
            output_size: [size.0 as f32, size.1 as f32],
            _pad: [0.0; 2],
            fill: [background.r, background.g, background.b, background.a].map(to_half_precision),
        };
        queue.write_buffer(&self.globals, 0, bytemuck::bytes_of(&globals));

        let instances: Vec<QuadInstance> = quads
            .iter()
            .map(|q| {
                let (mode, fx) = q.fx.encode();
                QuadInstance {
                    dst: q.dst,
                    src: [q.src.origin[0], q.src.origin[1], q.src.x[0], q.src.x[1]],
                    src_y: [q.src.y[0], q.src.y[1], 0.0, 0.0],
                    params: [
                        q.opacity,
                        if q.opaque { 1.0 } else { 0.0 },
                        if q.clip.is_some() { 1.0 } else { 0.0 },
                        mode,
                    ],
                    clip_rect: q.clip.map(|c| c.rect).unwrap_or_default(),
                    clip_radii: q.clip.map(|c| c.radii).unwrap_or_default(),
                    fx,
                }
            })
            .collect();
        let bytes: &[u8] = bytemuck::cast_slice(&instances);
        if !bytes.is_empty() {
            let fits = self
                .instances
                .as_ref()
                .is_some_and(|b| b.size() >= bytes.len() as u64);
            if !fits {
                self.instances = Some(crate::render::accounting::buffer(
                    device,
                    crate::render::accounting::Kind::Renderer,
                    "compose pass",
                    "compose quads",
                    &wgpu::BufferDescriptor {
                        label: None,
                        size: (bytes.len() as u64).next_power_of_two().max(1024),
                        usage: wgpu::BufferUsages::VERTEX | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    },
                ));
            }
            queue.write_buffer(self.instances.as_ref().unwrap(), 0, bytes);
        }
    }

    /// Records one pass into `target` (of `size` pixels): first the
    /// background, cleared over all of it (`clear`) or filled into each
    /// rectangle of `fill`, then `quads[range]` (as uploaded), each inside
    /// its scissor rectangles `scissors[i]` only (nothing where it has
    /// none). Pixels outside every rectangle keep what they hold. Records
    /// nothing if there is nothing to draw.
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &self,
        encoder: &mut wgpu::CommandEncoder,
        target: &wgpu::TextureView,
        size: (u32, u32),
        clear: Option<LinearRgba>,
        fill: &[Rect],
        range: std::ops::Range<usize>,
        quads: &[Quad<'_>],
        scissors: &Scissors,
        stats: &mut FrameStats,
    ) {
        let any = clear.is_some()
            || !fill.is_empty()
            || range.clone().any(|i| !scissors.of(i).is_empty());
        if !any {
            return;
        }
        // The clear value rounded as the fill rounds it: both write the
        // same half floats.
        let load = match clear {
            Some(c) => {
                stats.pixels += u64::from(size.0) * u64::from(size.1);
                wgpu::LoadOp::Clear(wgpu::Color {
                    r: f64::from(to_half_precision(c.r)),
                    g: f64::from(to_half_precision(c.g)),
                    b: f64::from(to_half_precision(c.b)),
                    a: f64::from(to_half_precision(c.a)),
                })
            }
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
        stats.pass();
        pass.set_bind_group(0, &self.globals_group, &[]);
        if !fill.is_empty() {
            pass.set_pipeline(&self.fill_pipeline);
            for r in fill {
                if super::set_scissor(&mut pass, r, size) {
                    pass.draw(0..3, 0..1);
                    stats.draw(r.area());
                }
            }
        }
        if range.is_empty() || self.instances.is_none() {
            return;
        }
        pass.set_vertex_buffer(0, self.instances.as_ref().unwrap().slice(..));
        let whole = Rect::of_size(size);
        let mut replacing = None;
        for (i, quad) in quads.iter().enumerate().take(range.end).skip(range.start) {
            let rects = scissors.of(i);
            if rects.is_empty() {
                continue;
            }
            let replace = quad.opaque
                && quad.opacity >= 1.0
                && quad.clip.is_none()
                && !matches!(quad.fx, QuadFx::Shadow { .. });
            if replacing != Some(replace) {
                pass.set_pipeline(if replace {
                    &self.replace_pipeline
                } else {
                    &self.pipeline
                });
                replacing = Some(replace);
            }
            let dst = Rect::around(quad.dst);
            pass.set_bind_group(1, quad.bind_group, &[]);
            for r in rects {
                if !super::set_scissor(&mut pass, r, size) {
                    continue;
                }
                pass.draw(0..4, i as u32..i as u32 + 1);
                let drawn = dst.intersect(r).and_then(|d| d.intersect(&whole));
                stats.draw(drawn.map_or(0, |d| d.area()));
            }
        }
    }
}

/// Scissor rectangles of many draws in one list: draw `i` has
/// `rects[ranges[i]]`. Kept between frames so that a frame allocates
/// nothing once the lists have grown.
#[derive(Debug, Default, Clone)]
pub struct Scissors {
    rects: Vec<Rect>,
    ranges: Vec<std::ops::Range<u32>>,
}

impl Scissors {
    /// Empties the list for `n` draws, none with rectangles yet.
    pub fn reset(&mut self, n: usize) {
        self.rects.clear();
        self.ranges.clear();
        self.ranges.resize(n, 0..0);
    }

    /// Sets the rectangles of draw `i` (once per draw).
    pub fn set(&mut self, i: usize, rects: impl IntoIterator<Item = Rect>) {
        let start = self.rects.len() as u32;
        self.rects.extend(rects);
        self.ranges[i] = start..self.rects.len() as u32;
    }

    pub fn of(&self, i: usize) -> &[Rect] {
        match self.ranges.get(i) {
            Some(r) => &self.rects[r.start as usize..r.end as usize],
            None => &[],
        }
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn half_precision_rounds_to_nearest_even() {
        for x in [0.0f32, 1.0, 0.5, 0.25, 2.0, 65504.0] {
            assert_eq!(to_half_precision(x), x);
        }
        // 1 + 2^-11 lies halfway between 1 and 1 + 2^-10: to even, 1.
        assert_eq!(to_half_precision(1.0 + 2f32.powi(-11)), 1.0);
        // 1 + 3 * 2^-11: halfway between 1 + 2^-10 and 1 + 2^-9: to even.
        assert_eq!(
            to_half_precision(1.0 + 3.0 * 2f32.powi(-11)),
            1.0 + 2f32.powi(-9)
        );
        assert_eq!(
            to_half_precision(1.0 + 0.6 * 2f32.powi(-10)),
            1.0 + 2f32.powi(-10)
        );
        // Below the normals, steps of 2^-24.
        assert_eq!(
            to_half_precision(3.4 * 2f32.powi(-24)),
            3.0 * 2f32.powi(-24)
        );
        let v = to_half_precision(0.012_345);
        assert!((v - 0.012_345).abs() < 0.012_345 / 1024.0);
        assert_eq!(to_half_precision(v), v);
    }
}
