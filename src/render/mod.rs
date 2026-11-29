//! The renderer: own code on wgpu (Vulkan); smithay's renderers are not used.
//!
//! A frame is composed in linear light into a floating-point working image
//! ([`WORKING_FORMAT`]) and then converted into the output's format by the
//! present pass. See `docs/architecture.md` for the order of passes.

pub mod capture;
pub mod color;
pub mod damage;
pub mod device;
pub mod dmabuf;
pub mod frame;
pub mod import;
pub mod passes;

use std::sync::Arc;

pub use device::GpuDevice;

use dmabuf::{DmabufImporter, DmabufSupport};
use import::Retirement;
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
    /// Shared only when the caller hands one device to several compositors
    /// (tests do, see [`crate::Options::gpu`]).
    pub gpu: Arc<GpuDevice>,
    pub(crate) compose: ComposePass,
    pub(crate) present: PresentPass,
    pub(crate) backdrop: BackdropPass,
    pub(crate) material: MaterialPass,
    /// dmabuf import, when the device can do it (see [`dmabuf`]).
    pub dmabuf: Option<DmabufImporter>,
    /// Client buffers waiting for the GPU before they are released.
    pub retirement: Retirement,
    /// The largest blur σ a material may have, in logical pixels
    /// (`[render] max_blur_radius`).
    pub max_blur_sigma: Option<f32>,
}

impl Renderer {
    /// Creates the passes. `dmabuf: false` leaves dmabuf import off even
    /// where the device could do it.
    pub fn new(gpu: Arc<GpuDevice>, dmabuf: bool) -> Self {
        let compose = ComposePass::new(&gpu.device);
        let present = PresentPass::new(&gpu.device);
        let backdrop = BackdropPass::new(&gpu.device);
        let material = MaterialPass::new(&gpu.device);
        let dmabuf = if dmabuf {
            match DmabufSupport::query(&gpu) {
                Ok(support) => {
                    tracing::info!(
                        main_device = support.main_device,
                        render_node = %support.render_node.display(),
                        formats = ?support
                            .formats
                            .iter()
                            .map(|(f, m)| (f.fourcc, m.len()))
                            .collect::<Vec<_>>(),
                        "dmabuf import available"
                    );
                    Some(DmabufImporter::new(&gpu, support))
                }
                Err(reason) => {
                    tracing::info!("no dmabuf import: {reason}");
                    None
                }
            }
        } else {
            None
        };
        Self {
            gpu,
            compose,
            present,
            backdrop,
            material,
            dmabuf,
            retirement: Retirement::default(),
            max_blur_sigma: None,
        }
    }

    /// Imports a client dmabuf, so that a failure is known when the client
    /// creates the buffer, not when it is first drawn.
    pub fn import_dmabuf(
        &self,
        dmabuf: &smithay::backend::allocator::dmabuf::Dmabuf,
    ) -> Result<(), import::ImportError> {
        let importer = self.dmabuf.as_ref().ok_or(import::ImportError::NoDmabuf)?;
        importer.import(
            &self.gpu,
            &self.compose.texture_layout,
            &self.compose.sampler,
            dmabuf,
        )?;
        Ok(())
    }
}
