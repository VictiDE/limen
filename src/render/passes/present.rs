//! Present: the linear working image into the output's format and transfer
//! function, turned into the mode's orientation by the output's transform.
//! One pipeline per output format, made on first use.
//!
//! The working image is composed upright (the output's logical
//! orientation) and may be larger than the output: an output with a
//! neighbour composes a margin of the neighbour's side too, so that glass
//! near the seam sees what is behind it there (`render::frame`). Where in
//! the working image the output's frame is, and its transform, are fixed
//! for each working image and travel with its bind group
//! ([`PresentParams`]), so captures converted from the same image are
//! turned the same way.

use std::collections::HashMap;

use smithay::utils::Transform;

use crate::render::{OutputEncoding, Transfer, damage::Rect};

/// Where the output's frame is in a working image, and how it is turned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentParams {
    /// The output's transform: the frame in the mode's orientation is the
    /// upright frame turned by it (as a buffer is its surface turned by
    /// its buffer transform).
    pub transform: Transform,
    /// The upright frame's top-left corner in the working image, in pixels.
    pub offset: (u32, u32),
    /// The upright frame's size in pixels.
    pub size: (u32, u32),
}

impl PresentParams {
    /// A frame that is the whole working image, upright.
    pub fn whole(size: (u32, u32)) -> Self {
        Self {
            transform: Transform::Normal,
            offset: (0, 0),
            size,
        }
    }

    /// The size of the frame in the mode's orientation: what the present
    /// pass writes.
    pub fn target_size(&self) -> (u32, u32) {
        let s = self.transform.transform_size(
            smithay::utils::Size::<u32, smithay::utils::Logical>::from(self.size),
        );
        (s.w, s.h)
    }
}

/// The cursor the present pass lays over the frame: the pointer's picture
/// is not composed into the working image, so that captures can take the
/// frame with it or without it (`crate::capture`), and a moving pointer
/// repaints only where it was and is.
#[derive(Debug, Clone)]
pub struct PresentCursor {
    /// The cursor's texture, with the compose pass's texture layout.
    pub texture: wgpu::BindGroup,
    /// x0, y0, x1, y1 in the working image's pixels.
    pub rect: [f32; 4],
    pub uv: super::compose::UvMap,
}

#[derive(Debug)]
pub struct PresentPass {
    shader: wgpu::ShaderModule,
    pub layout: wgpu::BindGroupLayout,
    cursor_layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<(wgpu::TextureFormat, OutputEncoding), wgpu::RenderPipeline>,
    /// A transparent texel and the disabled cursor, for frames without one.
    no_cursor: (wgpu::BindGroup, wgpu::BindGroup),
}

impl PresentPass {
    /// `texture_layout` and `sampler` are the compose pass's: a cursor's
    /// texture is a surface texture.
    pub fn new(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        texture_layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
    ) -> Self {
        let shader = device.create_shader_module(wgpu::include_wgsl!("../shaders/present.wgsl"));
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("present input"),
            entries: &[
                wgpu::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Texture {
                        sample_type: wgpu::TextureSampleType::Float { filterable: false },
                        view_dimension: wgpu::TextureViewDimension::D2,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 1,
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
        let cursor_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("present cursor"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("present"),
            bind_group_layouts: &[Some(&layout), Some(texture_layout), Some(&cursor_layout)],
            immediate_size: 0,
        });
        // A transparent texel to bind where there is no cursor.
        let blank = crate::render::accounting::texture(
            device,
            crate::render::accounting::Kind::Renderer,
            "present pass",
            "no cursor",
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
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            },
        );
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &blank,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &[0, 0, 0, 0],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let blank_view = blank.create_view(&wgpu::TextureViewDescriptor::default());
        let blank_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("no cursor"),
            layout: texture_layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&blank_view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        let disabled = cursor_params(device, &cursor_layout, None, &[]);
        Self {
            shader,
            layout,
            cursor_layout,
            pipeline_layout,
            pipelines: HashMap::new(),
            no_cursor: (blank_group, disabled),
        }
    }

    /// A bind group that reads the frame `params` says out of `working`.
    pub fn input(
        &self,
        device: &wgpu::Device,
        working: &wgpu::TextureView,
        params: PresentParams,
    ) -> wgpu::BindGroup {
        // As `Params` in present.wgsl: the transform index at 0, the
        // offset at 8 and the size at 16 (a vec2<u32> is aligned to 8),
        // padded to 32 bytes.
        let words: [u32; 8] = [
            crate::output::transform_index(params.transform),
            0,
            params.offset.0,
            params.offset.1,
            params.size.0,
            params.size.1,
            0,
            0,
        ];
        let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
        let uniform = crate::render::accounting::buffer_init(
            device,
            crate::render::accounting::Kind::Output,
            "present pass",
            "present params",
            &wgpu::util::BufferInitDescriptor {
                label: None,
                contents: &bytes,
                usage: wgpu::BufferUsages::UNIFORM,
            },
        );
        device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("present input"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(working),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: uniform.as_entire_binding(),
                },
            ],
        })
    }

    fn pipeline(
        &mut self,
        device: &wgpu::Device,
        format: wgpu::TextureFormat,
        encoding: OutputEncoding,
    ) -> &wgpu::RenderPipeline {
        self.pipelines.entry((format, encoding)).or_insert_with(|| {
            let Transfer::Srgb = encoding.transfer;
            let encode_srgb = if format.is_srgb() { 0.0 } else { 1.0 };
            let swap_rb = if encoding.swap_rb { 1.0 } else { 0.0 };
            let keep_alpha = if encoding.keep_alpha { 1.0 } else { 0.0 };
            let constants = [
                ("ENCODE_SRGB", encode_srgb),
                ("SWAP_RB", swap_rb),
                ("KEEP_ALPHA", keep_alpha),
            ];
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some("present"),
                layout: Some(&self.pipeline_layout),
                vertex: wgpu::VertexState {
                    module: &self.shader,
                    entry_point: Some("vs_main"),
                    compilation_options: Default::default(),
                    buffers: &[],
                },
                primitive: wgpu::PrimitiveState::default(),
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                fragment: Some(wgpu::FragmentState {
                    module: &self.shader,
                    entry_point: Some("fs_main"),
                    compilation_options: wgpu::PipelineCompilationOptions {
                        constants: &constants,
                        ..Default::default()
                    },
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend: None,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                }),
                multiview_mask: None,
                cache: None,
            })
        })
    }

    /// Records the pass from `input` (see [`Self::input`]) into `target`
    /// (of `size`): all of it, or only inside `only` (rectangles inside the
    /// target), keeping the rest of what the target holds; with `cursor`
    /// laid over the frame, and `plates` (rectangles of the working image)
    /// shown as a plain plate under it.
    #[allow(clippy::too_many_arguments)]
    pub fn encode(
        &mut self,
        device: &wgpu::Device,
        encoder: &mut wgpu::CommandEncoder,
        input: &wgpu::BindGroup,
        target: &wgpu::TextureView,
        format: wgpu::TextureFormat,
        encoding: OutputEncoding,
        only: Option<&[Rect]>,
        size: (u32, u32),
        cursor: Option<&PresentCursor>,
        plates: &[[f32; 4]],
    ) {
        if only.is_some_and(|r| r.is_empty()) {
            return;
        }
        let params = (cursor.is_some() || !plates.is_empty())
            .then(|| cursor_params(device, &self.cursor_layout, cursor, plates));
        let cursor_texture = cursor.map_or(&self.no_cursor.0, |c| &c.texture);
        let cursor_params = params.as_ref().unwrap_or(&self.no_cursor.1);
        let (cursor_texture, cursor_params) = (cursor_texture.clone(), cursor_params.clone());
        let pipeline = self.pipeline(device, format, encoding);
        let load = match only {
            None => wgpu::LoadOp::Clear(wgpu::Color::BLACK),
            Some(_) => wgpu::LoadOp::Load,
        };
        let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            label: Some("present"),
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
        pass.set_pipeline(pipeline);
        pass.set_bind_group(0, input, &[]);
        pass.set_bind_group(1, &cursor_texture, &[]);
        pass.set_bind_group(2, &cursor_params, &[]);
        match only {
            None => pass.draw(0..3, 0..1),
            Some(rects) => {
                for r in rects {
                    if super::set_scissor(&mut pass, r, size) {
                        pass.draw(0..3, 0..1);
                    }
                }
            }
        }
    }
}

/// The most plates the present pass takes; more are merged into one.
pub const MAX_PLATES: usize = 16;

/// `plates` as at most [`MAX_PLATES`]: the last ones merged into the
/// rectangle round them (a plate too large hides more, never less).
pub fn fit_plates(plates: &[[f32; 4]]) -> Vec<[f32; 4]> {
    let mut out: Vec<[f32; 4]> = plates.iter().take(MAX_PLATES).copied().collect();
    if plates.len() > MAX_PLATES {
        let last = &mut out[MAX_PLATES - 1];
        for r in &plates[MAX_PLATES..] {
            *last = [
                last[0].min(r[0]),
                last[1].min(r[1]),
                last[2].max(r[2]),
                last[3].max(r[3]),
            ];
        }
    }
    out
}

/// The cursor's uniform (`Cursor` in present.wgsl): the rectangle at 0,
/// origin at 16, across at 24, down at 32, enabled at 40, the number of
/// plates at 44, the plates from 48; 304 bytes.
fn cursor_params(
    device: &wgpu::Device,
    layout: &wgpu::BindGroupLayout,
    cursor: Option<&PresentCursor>,
    plates: &[[f32; 4]],
) -> wgpu::BindGroup {
    let mut words = [0u32; 12 + 4 * MAX_PLATES];
    let plates = fit_plates(plates);
    words[11] = plates.len() as u32;
    for (i, r) in plates.iter().enumerate() {
        for (k, v) in r.iter().enumerate() {
            words[12 + 4 * i + k] = v.to_bits();
        }
    }
    if let Some(c) = cursor {
        let floats = [
            c.rect[0],
            c.rect[1],
            c.rect[2],
            c.rect[3],
            c.uv.origin[0],
            c.uv.origin[1],
            c.uv.x[0],
            c.uv.x[1],
            c.uv.y[0],
            c.uv.y[1],
        ];
        for (w, f) in words.iter_mut().zip(floats) {
            *w = f.to_bits();
        }
        words[10] = 1;
    } else {
        // A rectangle of one pixel keeps the shader's divisions finite.
        words[2] = 1.0f32.to_bits();
        words[3] = 1.0f32.to_bits();
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_ne_bytes()).collect();
    let uniform = crate::render::accounting::buffer_init(
        device,
        crate::render::accounting::Kind::Cursor,
        "present pass",
        "present cursor",
        &wgpu::util::BufferInitDescriptor {
            label: None,
            contents: &bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        },
    );
    device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("present cursor"),
        layout,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: uniform.as_entire_binding(),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plates_past_the_most_are_merged_never_dropped() {
        let few = [[0.0, 0.0, 10.0, 10.0], [20.0, 20.0, 30.0, 30.0]];
        assert_eq!(fit_plates(&few), few.to_vec());
        let many: Vec<[f32; 4]> = (0..20)
            .map(|i| [i as f32 * 10.0, 0.0, i as f32 * 10.0 + 5.0, 5.0])
            .collect();
        let fitted = fit_plates(&many);
        assert_eq!(fitted.len(), MAX_PLATES);
        assert_eq!(fitted[..MAX_PLATES - 1], many[..MAX_PLATES - 1]);
        assert_eq!(fitted[MAX_PLATES - 1], [150.0, 0.0, 195.0, 5.0]);
    }
}
