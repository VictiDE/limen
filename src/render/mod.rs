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
    pub encoding: OutputEncoding,
}

/// How the present pass encodes the linear working image for an output,
/// beyond what the target format says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct OutputEncoding {
    pub transfer: Transfer,
    /// Write red into the blue channel and blue into red: for a scan-out
    /// format whose channel order wgpu has no format for (DRM
    /// `XRGB2101010` is rendered as `Rgb10a2Unorm`).
    pub swap_rb: bool,
}

/// The output's transfer function.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Transfer {
    /// SDR: values clamped to [0, 1], sRGB-encoded (by the format or the
    /// shader).
    #[default]
    Srgb,
    // HDR outputs will add PQ (and the output's luminance range) here; the
    // present pass then encodes with it and the DRM backend sets
    // `HDR_OUTPUT_METADATA` and `Colorspace` to match.
}

/// Everything that lives as long as the GPU device: pipelines, layouts, samplers.
#[derive(Debug)]
pub struct Renderer {
    pub gpu: GpuDevice,
    pub(crate) compose: ComposePass,
    pub(crate) present: PresentPass,
    pub(crate) backdrop: BackdropPass,
    pub(crate) material: MaterialPass,
}

impl Renderer {
    pub fn new(gpu: GpuDevice) -> Self {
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
