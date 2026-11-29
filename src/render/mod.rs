//! The renderer: own code on wgpu (Vulkan); smithay's renderers are not used.
//!
//! A frame is composed in linear light into a floating-point working image
//! ([`WORKING_FORMAT`]) and then converted into the output's format by the
//! present pass. See `docs/architecture.md` for the order of passes.

pub mod capture;
pub mod color;
pub mod damage;
pub mod device;
pub mod frame;
pub mod import;
pub mod passes;

use std::sync::Arc;

pub use device::GpuDevice;

use passes::{
    backdrop::BackdropPass, compose::ComposePass, material::MaterialPass, present::PresentPass,
};

/// The working format frames are blended in: linear light, half floats.
pub const WORKING_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// Where a frame goes: the output's image for this frame.
#[derive(Debug, Clone, Copy)]
pub struct RenderTarget<'a> {
    pub view: &'a wgpu::TextureView,
    pub format: wgpu::TextureFormat,
    pub size: (u32, u32),
}

/// Everything that lives as long as the GPU device: pipelines, layouts, samplers.
#[derive(Debug)]
pub struct Renderer {
    /// Shared only when the caller hands one device to several compositors
    /// (tests do, see [`crate::Options::gpu`]).
    pub gpu: Arc<GpuDevice>,
    pub(crate) compose: ComposePass,
    pub(crate) present: PresentPass,
    pub(crate) backdrop: BackdropPass,
    pub(crate) material: MaterialPass,
}

impl Renderer {
    pub fn new(gpu: Arc<GpuDevice>) -> Self {
        let compose = ComposePass::new(&gpu.device);
        let present = PresentPass::new(&gpu.device);
        let backdrop = BackdropPass::new(&gpu.device);
        let material = MaterialPass::new(&gpu.device);
        Self {
            gpu,
            compose,
            present,
            backdrop,
            material,
        }
    }
}
