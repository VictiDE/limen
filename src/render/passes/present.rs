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
use wgpu::util::DeviceExt;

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

#[derive(Debug)]
pub struct PresentPass {
    shader: wgpu::ShaderModule,
    pub layout: wgpu::BindGroupLayout,
    pipeline_layout: wgpu::PipelineLayout,
    pipelines: HashMap<(wgpu::TextureFormat, OutputEncoding), wgpu::RenderPipeline>,
}

impl PresentPass {
    pub fn new(device: &wgpu::Device) -> Self {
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
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("present"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        Self {
            shader,
            layout,
            pipeline_layout,
            pipelines: HashMap::new(),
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
        let uniform = device.create_buffer_init(&wgpu::util::BufferInitDescriptor {
            label: Some("present params"),
            contents: &bytes,
            usage: wgpu::BufferUsages::UNIFORM,
        });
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
    /// target), keeping the rest of what the target holds.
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
    ) {
        if only.is_some_and(|r| r.is_empty()) {
            return;
        }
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
