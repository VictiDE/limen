//! Screen colour's sample (`protocol::screen_colour`): an output's working
//! image averaged into [`BLOCKS`] × [`BLOCKS`] blocks on the GPU
//! (`shaders/sample.wgsl`), read back without waiting, and summed into the
//! cells on the CPU ([`cells`]).
//!
//! One small pass over a frame that was drawn anyway: nothing is composed
//! for it and the working image is only read. Each block is read two
//! pixels by two (a filtered tap at their shared corner), so the pass reads
//! a quarter as many texels as the frame has pixels; the readback is
//! `BLOCKS² × 16` bytes (64 KiB). The pass, its target and its buffers
//! exist only while some client watches (`ScreenColourState` makes them on
//! the first sample and drops them with the last watch).

use std::sync::{Arc, Mutex};

use crate::render::{
    GpuDevice,
    accounting::{self, Kind},
};

/// Blocks across and down: eight to a cell.
pub const BLOCKS: u32 = 64;

/// Cells across and down.
pub const GRID: usize = limen_protocols::screen_colour::GRID as usize;

/// The most rectangles the shader takes; more are joined into one.
pub const MAX_RECTS: usize = 32;

/// The target's format: mean colour and pixel count, exactly.
const FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba32Float;

/// A row of the readback: `BLOCKS` texels of 16 bytes (a multiple of 256).
const ROW: u32 = BLOCKS * 16;

/// The uniform block (`Params` in the shader).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct Params {
    origin: [f32; 2],
    size: [f32; 2],
    texel: [f32; 2],
    blocks: [f32; 2],
    count: u32,
    pad: [u32; 3],
    rects: [[f32; 4]; MAX_RECTS],
}

impl Params {
    fn bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(48 + MAX_RECTS * 16);
        for v in self
            .origin
            .iter()
            .chain(&self.size)
            .chain(&self.texel)
            .chain(&self.blocks)
        {
            out.extend_from_slice(&v.to_ne_bytes());
        }
        out.extend_from_slice(&self.count.to_ne_bytes());
        for p in self.pad {
            out.extend_from_slice(&p.to_ne_bytes());
        }
        for r in &self.rects {
            for v in r {
                out.extend_from_slice(&v.to_ne_bytes());
            }
        }
        out
    }
}

/// What a sample reads: the working image and where the output's upright
/// frame is in it.
#[derive(Debug, Clone, Copy)]
pub struct Source<'a> {
    pub view: &'a wgpu::TextureView,
    /// The working image's size.
    pub working: (u32, u32),
    /// The frame's top-left corner in it, and its size.
    pub offset: (u32, u32),
    pub size: (u32, u32),
}

/// A sample on its way back from the GPU.
#[derive(Debug)]
pub struct Readback {
    buffer: wgpu::Buffer,
    mapped: Arc<Mutex<Option<Result<(), wgpu::BufferAsyncError>>>>,
    /// When it was submitted.
    pub submitted: std::time::Instant,
}

impl Readback {
    /// The blocks, once the GPU has written them: `Some(Ok)` with
    /// `BLOCKS²` (mean r, g, b, pixels), `Some(Err)` if the mapping failed,
    /// `None` while it has not finished. Never waits.
    pub fn take(&self) -> Option<Result<Vec<[f32; 4]>, String>> {
        match self.mapped.lock().unwrap().take()? {
            Err(e) => Some(Err(format!("mapping the screen colour readback: {e}"))),
            Ok(()) => {
                let blocks = self
                    .buffer
                    .slice(..)
                    .get_mapped_range()
                    .map(|data| {
                        data.as_chunks::<16>()
                            .0
                            .iter()
                            .map(|t| {
                                let f = |i: usize| {
                                    f32::from_ne_bytes(t[i * 4..i * 4 + 4].try_into().unwrap())
                                };
                                [f(0), f(1), f(2), f(3)]
                            })
                            .collect()
                    })
                    .map_err(|e| format!("reading the screen colour readback: {e}"));
                self.buffer.unmap();
                Some(blocks)
            }
        }
    }
}

/// The pass: made on the first sample, dropped with the last watch.
#[derive(Debug)]
pub struct SamplePass {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    target: wgpu::Texture,
    target_view: wgpu::TextureView,
    uniform: wgpu::Buffer,
}

impl SamplePass {
    pub fn new(device: &wgpu::Device) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../shaders/sample.wgsl"));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("screen colour"),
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
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("screen colour"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("screen colour"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format: FORMAT,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("screen colour"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            ..Default::default()
        });
        let target = accounting::texture(
            device,
            Kind::Capture,
            "screen colour",
            "blocks",
            &wgpu::TextureDescriptor {
                label: None,
                size: wgpu::Extent3d {
                    width: BLOCKS,
                    height: BLOCKS,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            },
        );
        let target_view = target.create_view(&wgpu::TextureViewDescriptor::default());
        let uniform = accounting::buffer(
            device,
            Kind::Capture,
            "screen colour",
            "parameters",
            &wgpu::BufferDescriptor {
                label: None,
                size: (48 + MAX_RECTS * 16) as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        );
        Self {
            pipeline,
            layout,
            sampler,
            target,
            target_view,
            uniform,
        }
    }

    /// Averages `source` into the blocks, with `blanks` (rectangles in the
    /// frame's pixels) counted as neutral, and starts reading them back.
    pub fn sample(&self, gpu: &GpuDevice, source: Source<'_>, blanks: &[[f32; 4]]) -> Readback {
        let device = &gpu.device;
        let rects = even_rects(blanks);
        let mut params = Params {
            origin: [source.offset.0 as f32, source.offset.1 as f32],
            size: [source.size.0 as f32, source.size.1 as f32],
            texel: [
                1.0 / source.working.0.max(1) as f32,
                1.0 / source.working.1.max(1) as f32,
            ],
            blocks: [BLOCKS as f32; 2],
            count: rects.len() as u32,
            pad: [0; 3],
            rects: [[0.0; 4]; MAX_RECTS],
        };
        params.rects[..rects.len()].copy_from_slice(&rects);
        gpu.queue.write_buffer(&self.uniform, 0, &params.bytes());
        let bind = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("screen colour"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source.view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.uniform.as_entire_binding(),
                },
            ],
        });
        let buffer = accounting::buffer(
            device,
            Kind::Capture,
            "screen colour",
            "readback",
            &wgpu::BufferDescriptor {
                label: None,
                size: u64::from(ROW * BLOCKS),
                usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            },
        );
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("screen colour"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("screen colour"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &self.target_view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bind, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &self.target,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(ROW),
                    rows_per_image: Some(BLOCKS),
                },
            },
            wgpu::Extent3d {
                width: BLOCKS,
                height: BLOCKS,
                depth_or_array_layers: 1,
            },
        );
        gpu.submit([encoder.finish()]);
        let mapped = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&mapped);
        buffer.map_async(wgpu::MapMode::Read, .., move |result| {
            *sink.lock().unwrap() = Some(result);
        });
        Readback {
            buffer,
            mapped,
            submitted: std::time::Instant::now(),
        }
    }
}

/// `blanks` grown outwards to even pixels (the shader reads two by two),
/// at most [`MAX_RECTS`] of them: those past the limit are joined into one
/// rectangle around them all.
pub fn even_rects(blanks: &[[f32; 4]]) -> Vec<[f32; 4]> {
    let even = |r: &[f32; 4]| {
        [
            (r[0] / 2.0).floor() * 2.0,
            (r[1] / 2.0).floor() * 2.0,
            (r[2] / 2.0).ceil() * 2.0,
            (r[3] / 2.0).ceil() * 2.0,
        ]
    };
    let mut out: Vec<[f32; 4]> = blanks
        .iter()
        .filter(|r| r[2] > r[0] && r[3] > r[1])
        .map(even)
        .collect();
    if out.len() > MAX_RECTS {
        let rest = out.split_off(MAX_RECTS - 1);
        let joined = rest.iter().fold(rest[0], |a, r| {
            [
                a[0].min(r[0]),
                a[1].min(r[1]),
                a[2].max(r[2]),
                a[3].max(r[3]),
            ]
        });
        out.push(joined);
    }
    out
}

/// The blocks summed into the cells: each cell the mean of its blocks'
/// pixels (each block weighted by how many it has), sRGB-encoded, row by
/// row, three bytes a cell. A cell without pixels (an output narrower than
/// sixteen pixels) is the neutral grey.
pub fn cells(blocks: &[[f32; 4]]) -> Vec<u8> {
    let per = BLOCKS as usize / GRID;
    let mut out = Vec::with_capacity(GRID * GRID * 3);
    for row in 0..GRID {
        for col in 0..GRID {
            let mut sum = [0.0f64; 3];
            let mut n = 0.0f64;
            for by in row * per..(row + 1) * per {
                for bx in col * per..(col + 1) * per {
                    let Some(b) = blocks.get(by * BLOCKS as usize + bx) else {
                        continue;
                    };
                    let w = f64::from(b[3]);
                    // No weight, or none to speak of (NaN): not counted.
                    if w.is_nan() || w <= 0.0 {
                        continue;
                    }
                    for c in 0..3 {
                        sum[c] += f64::from(b[c]) * w;
                    }
                    n += w;
                }
            }
            for s in sum {
                let v = if n > 0.0 {
                    s / n
                } else {
                    f64::from(srgb_to_linear(limen_protocols::screen_colour::NEUTRAL))
                };
                out.push(linear_to_srgb(v));
            }
        }
    }
    out
}

/// sRGB-encoded 8 bits to linear light.
pub fn srgb_to_linear(v: u8) -> f32 {
    let c = f32::from(v) / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

/// Linear light to sRGB-encoded 8 bits, rounded.
pub fn linear_to_srgb(v: f64) -> u8 {
    let c = v.clamp(0.0, 1.0);
    let e = if c <= 0.003_130_8 {
        c * 12.92
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    };
    (e * 255.0).round() as u8
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A cell is the mean of its blocks weighted by their pixels, and the
    /// value round-trips through linear light.
    #[test]
    fn cells_are_weighted_means_in_linear_light() {
        let n = (BLOCKS * BLOCKS) as usize;
        let red = srgb_to_linear(200);
        let mut blocks = vec![[red, 0.0, 0.0, 16.0]; n];
        // The first cell: half its pixels black, in blocks of other sizes.
        for by in 0..8 {
            for bx in 0..8 {
                if bx < 4 {
                    blocks[by * BLOCKS as usize + bx] = [0.0, 0.0, 0.0, 16.0];
                }
            }
        }
        let c = cells(&blocks);
        assert_eq!(c.len(), GRID * GRID * 3);
        assert_eq!(&c[3..6], &[200, 0, 0], "a whole red cell");
        let half = linear_to_srgb(f64::from(red) / 2.0);
        assert_eq!(
            &c[0..3],
            &[half, 0, 0],
            "half black, averaged in linear light"
        );
        // A block's weight counts.
        blocks[0] = [0.0, 0.0, 0.0, 16.0 * 60.0];
        assert!(cells(&blocks)[0] < half);
        // No pixels: neutral.
        let none = vec![[1.0, 1.0, 1.0, 0.0]; n];
        assert_eq!(&cells(&none)[0..3], &[128, 128, 128]);
        for v in [0u8, 1, 10, 50, 128, 200, 255] {
            assert_eq!(linear_to_srgb(f64::from(srgb_to_linear(v))), v);
        }
    }

    /// Rectangles grow outwards to even pixels; past the limit the rest are
    /// joined into one around them, so none is left out.
    #[test]
    fn blank_rectangles_grow_to_even_pixels_and_are_never_dropped() {
        assert_eq!(even_rects(&[[3.0, 1.5, 7.0, 9.0]]), [[2.0, 0.0, 8.0, 10.0]]);
        assert!(even_rects(&[[5.0, 5.0, 5.0, 9.0]]).is_empty());
        let many: Vec<[f32; 4]> = (0..40)
            .map(|i| {
                let x = 10.0 * i as f32;
                [x, 0.0, x + 4.0, 4.0]
            })
            .collect();
        let r = even_rects(&many);
        assert_eq!(r.len(), MAX_RECTS);
        assert_eq!(r[MAX_RECTS - 1], [310.0, 0.0, 394.0, 4.0]);
    }
}
