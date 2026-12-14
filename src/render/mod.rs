//! The renderer: own code on wgpu (Vulkan); smithay's renderers are not used.
//!
//! A frame is composed in linear light into a floating-point working image
//! ([`WORKING_FORMAT`]) and then converted into the output's format by the
//! present pass. See `docs/architecture.md` for the order of passes.

pub mod accounting;
pub mod capture;
pub mod color;
pub mod damage;
pub mod device;
pub mod dmabuf;
pub mod effects;
pub mod errors;
pub mod frame;
pub mod import;
pub mod mask;
pub mod memory;
pub mod passes;
pub mod profile;
pub mod verify;

use std::sync::Arc;

pub use device::GpuDevice;

use dmabuf::{DmabufImporter, DmabufSupport};
use import::Retirement;
use passes::{
    backdrop::BackdropPass, compose::ComposePass, material::MaterialPass, present::PresentPass,
};
use profile::{FrameStats, GpuTimer};

/// The working format frames are blended in: linear light, half floats.
pub const WORKING_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba16Float;

/// Where a frame goes: the output's image for this frame.
#[derive(Debug, Clone, Copy)]
pub struct RenderTarget<'a> {
    pub view: &'a wgpu::TextureView,
    /// The image itself, where the backend has it: the damage check
    /// ([`verify`]) reads it back.
    pub texture: Option<&'a wgpu::Texture>,
    pub format: wgpu::TextureFormat,
    pub size: (u32, u32),
    pub encoding: OutputEncoding,
    /// What the image holds (buffer age): 1, the output's last rendered
    /// frame; 2, the one before; ...; 0, nothing known (it is presented in
    /// full).
    pub age: u32,
    /// The image is one of the output's images that `age` counts in (its
    /// swapchain). False for an image drawn outside it (the DRM backend's
    /// off-screen fallback): that frame's damage is then carried into the
    /// next frame of the swapchain, which the frame never reached
    /// (it used to take a history entry of its own, and the next image
    /// of age N got the wrong N - 1 entries).
    pub chained: bool,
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
    /// Keep the working image's alpha, premultiplied (each colour encoded
    /// unpremultiplied, then premultiplied again): for an image that is
    /// blended over others by the display, the cursor plane's. Otherwise
    /// alpha is 1.
    pub keep_alpha: bool,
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
    /// Window animations drawn through the user's shaders.
    pub effects: effects::EffectPass,
    /// dmabuf import, when the device can do it (see [`dmabuf`]).
    pub dmabuf: Option<DmabufImporter>,
    /// Client buffers waiting for the GPU before they are released.
    pub retirement: Retirement,
    /// The largest blur σ a material may have, in logical pixels
    /// (`[render] max_blur_radius`).
    pub max_blur_sigma: Option<f32>,
    /// Solid rectangles drawn over everything in the next frame, in global
    /// logical coordinates, with their colour (linear, opaque): the sign
    /// that another program's surface holds the keyboard
    /// (`input::exclusive`'s `keyboard_sign`). Set for each output's frame.
    pub signs: Vec<([f64; 4], [f32; 3])>,
    /// What the frames so far have cost (see [`profile`]).
    pub frame_stats: FrameStats,
    /// Bytes of shm pixels uploaded (imports happen outside a frame's
    /// borrow of the renderer); added into `frame_stats` by every frame.
    pub(crate) uploaded: std::sync::atomic::AtomicU64,
    /// Memory shm pixels are copied through on their way to the GPU.
    pub(crate) upload_scratch: std::sync::Mutex<import::UploadScratch>,
    /// GPU time per frame, when a benchmark asked for it.
    pub gpu_timer: Option<GpuTimer>,
    /// Render every frame a second time in full and compare
    /// (`LIMEN_VERIFY_DAMAGE`, see [`verify`]).
    pub verify_damage: bool,
    /// Set while the reference render of [`verify`] runs: everything is
    /// drawn, nothing skipped or reused.
    pub(crate) reference: bool,
    /// Frames the damage check compared.
    pub verified_frames: u64,
    /// The GPU errors met so far (see [`errors`]).
    pub gpu_errors: errors::GpuErrors,
    /// Surface commits that made the GPU reject what drew them: not drawn
    /// until the surface commits again (`docs/gpu-errors.md`).
    pub(crate) quarantine: std::sync::Mutex<Vec<Quarantined>>,
    /// Imports that raised a GPU error in this frame (collected by the
    /// importer, recorded by the frame).
    pub(crate) import_errors: std::sync::Mutex<Vec<(Quarantined, String)>>,
    /// Test hook: a draw the GPU must reject ([`Renderer::inject_invalid_draw`]).
    pub(crate) invalid_draw: std::sync::Mutex<Option<InvalidDraw>>,
    /// What the card had no memory for, and what is done meanwhile
    /// ([`memory`]).
    pub memory: memory::CardMemory,
}

/// One surface commit kept from being drawn: the surface and the commit.
pub(crate) type Quarantined = (
    smithay::reexports::wayland_server::backend::ObjectId,
    smithay::backend::renderer::utils::CommitCounter,
);

/// A deliberately invalid draw, for tests of what a rejected frame does
/// ([`Renderer::inject_invalid_draw`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidDraw {
    /// The next import of this surface's buffer makes a texture wgpu
    /// refuses (larger than the device allows), as a client's oversized
    /// buffer would.
    Import(smithay::reexports::wayland_server::backend::ObjectId),
    /// The next frame records one scissor outside its target: an error of
    /// limen's own that no surface caused.
    Scissor,
    /// Every frame draws this surface with a bind group wgpu refuses, until
    /// the surface commits again: a broken texture that passed its import.
    Draw(smithay::reexports::wayland_server::backend::ObjectId),
}

impl Renderer {
    /// Creates the passes. `dmabuf: false` leaves dmabuf import off even
    /// where the device could do it.
    pub fn new(gpu: Arc<GpuDevice>, dmabuf: bool) -> Self {
        let compose = ComposePass::new(&gpu.device);
        let present = PresentPass::new(
            &gpu.device,
            &gpu.queue,
            &compose.texture_layout,
            &compose.sampler,
        );
        let backdrop = BackdropPass::new(&gpu.device);
        let material = MaterialPass::new(&gpu);
        let effects = effects::EffectPass::new(&gpu.device);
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
            effects,
            dmabuf,
            retirement: Retirement::default(),
            max_blur_sigma: None,
            signs: Vec::new(),
            frame_stats: FrameStats::default(),
            uploaded: std::sync::atomic::AtomicU64::new(0),
            upload_scratch: std::sync::Mutex::new(import::UploadScratch::default()),
            gpu_timer: None,
            verify_damage: verify::enabled_from_env(),
            reference: false,
            verified_frames: 0,
            gpu_errors: errors::GpuErrors::from_env(),
            quarantine: std::sync::Mutex::new(Vec::new()),
            import_errors: std::sync::Mutex::new(Vec::new()),
            invalid_draw: std::sync::Mutex::new(None),
            memory: memory::CardMemory::default(),
        }
    }

    /// Whether a commit of `surface` is kept from being drawn because the
    /// GPU rejected it (see [`Self::quarantine`]).
    pub fn is_quarantined(
        &self,
        surface: &smithay::reexports::wayland_server::backend::ObjectId,
    ) -> bool {
        self.quarantine
            .lock()
            .unwrap()
            .iter()
            .any(|(q, _)| q == surface)
    }

    /// Test hook: makes the GPU reject a draw (see [`InvalidDraw`]), so a
    /// test can show that one bad surface or one bad frame never freezes an
    /// output. The errors it causes are recorded like any other
    /// ([`Self::gpu_errors`]).
    pub fn inject_invalid_draw(&self, draw: InvalidDraw) {
        *self.invalid_draw.lock().unwrap() = Some(draw);
    }

    /// Times every frame on the GPU from now on (benchmarks). Returns
    /// whether the device can.
    pub fn enable_gpu_timer(&mut self) -> bool {
        if self.gpu_timer.is_none() {
            self.gpu_timer = GpuTimer::new(&self.gpu);
        }
        self.gpu_timer.is_some()
    }

    /// The GPU time of each frame rendered since the last call (with
    /// [`Self::enable_gpu_timer`]); waits for the GPU.
    pub fn read_gpu_times(&mut self) -> anyhow::Result<Vec<std::time::Duration>> {
        match &mut self.gpu_timer {
            Some(timer) => timer.read(&self.gpu),
            None => Ok(Vec::new()),
        }
    }

    /// Every glass ladder with its full-resolution levels, read or not
    /// (tests: the picture is the same without them;
    /// `passes::material::MaterialPass::fine_ladder`).
    pub fn set_fine_ladder(&mut self, on: bool) {
        self.material.fine_ladder = on;
    }

    /// The work counters, with the uploads made so far.
    /// The bytes shm pixels are copied through, kept between uploads
    /// (`import::UploadScratch`).
    pub fn upload_scratch_bytes(&self) -> usize {
        self.upload_scratch.lock().unwrap().capacity()
    }

    pub fn stats(&self) -> FrameStats {
        let mut stats = self.frame_stats;
        stats.upload_bytes = self.uploaded.load(std::sync::atomic::Ordering::Relaxed);
        stats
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
