//! Getting a finished frame onto the host.
//!
//! Every frame is rendered by the normal pipeline into limen's own frame
//! texture: 8-bit, not `*Srgb`, so the present pass encodes linear light to
//! sRGB itself, as on DRM (an `*Srgb` format is taken only when a surface
//! offers nothing else, and then the hardware encodes instead of the shader:
//! never both). The texture is then handed over in one of two ways:
//!
//! - [`Wsi`]: Vulkan's Wayland WSI on the host `wl_surface` (`wgpu::Surface`
//!   from the raw `wl_display` and `wl_surface`). The frame is copied into
//!   the acquired swapchain image and presented; the driver attaches and
//!   commits. Present mode Mailbox, else Immediate, else FIFO: the frame
//!   clock is limen's own frame callback (requested on the surface right
//!   before the present, so it rides on the driver's commit), so presenting
//!   never has to wait for the host.
//! - [`Shm`]: the fallback for drivers or hosts without a usable WSI. The
//!   frame is copied into memory and written into a `wl_shm` buffer
//!   (`XRGB8888`, up to three, reused when the host releases them); limen
//!   attaches and commits itself.

use std::time::Duration;

use anyhow::Context;
use wayland_client::{
    QueueHandle,
    protocol::{wl_shm, wl_shm::WlShm, wl_surface::WlSurface},
};

use super::{
    host::{Host, SlotTag},
    shm::ShmBuffer,
};

/// What `--nested-present` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PresentChoice {
    /// WSI if the adapter can present to the window, else shm.
    #[default]
    Auto,
    Wsi,
    Shm,
}

impl std::str::FromStr for PresentChoice {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "wsi" | "vulkan" => Ok(Self::Wsi),
            "shm" => Ok(Self::Shm),
            other => Err(format!(
                "unknown presentation path {other:?} (expected auto, wsi or shm)"
            )),
        }
    }
}

/// How one present went.
#[derive(Debug)]
pub enum PresentOutcome {
    /// Committed to the host; its frame callback will come.
    Committed,
    /// Not shown; try again after this long.
    Retry(Duration),
    /// Not shown: every buffer is with the host; try again when one comes
    /// back.
    WaitForBuffer,
}

#[derive(Debug)]
pub enum Presenter {
    Wsi(Wsi),
    Shm(Shm),
}

impl Presenter {
    /// The format of the frame texture.
    pub fn format(&self) -> wgpu::TextureFormat {
        match self {
            Self::Wsi(w) => w.config.format,
            Self::Shm(_) => SHM_FORMAT,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Wsi(_) => "wsi",
            Self::Shm(_) => "shm",
        }
    }

    /// Whether presenting never waits for the host's frame callback: shm,
    /// or WSI in Mailbox or Immediate mode (FIFO may block in the driver
    /// until the host sends the callback).
    pub fn never_waits(&self) -> bool {
        match self {
            Self::Wsi(w) => w.config.present_mode != wgpu::PresentMode::Fifo,
            Self::Shm(_) => true,
        }
    }

    /// The window has a new size in buffer pixels.
    pub fn resize(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        match self {
            Self::Wsi(w) => w.resize(device, size),
            Self::Shm(s) => s.resize(size),
        }
    }

    /// Hands `frame` to the host. `before_commit` runs just before the
    /// commit that shows it (to ack a configure and ask for the frame
    /// callback and presentation feedback of this frame).
    pub fn present(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &wgpu::Texture,
        surface: &WlSurface,
        qh: &QueueHandle<Host>,
        before_commit: impl FnOnce(),
    ) -> anyhow::Result<PresentOutcome> {
        match self {
            Self::Wsi(w) => w.present(device, queue, frame, before_commit),
            Self::Shm(s) => s.present(device, queue, frame, surface, qh, before_commit),
        }
    }

    /// The host gave shm buffer `slot` back.
    pub fn released(&mut self, slot: usize) {
        if let Self::Shm(s) = self {
            s.released(slot);
        }
    }

    pub fn describe(&self) -> serde_json::Value {
        match self {
            Self::Wsi(w) => serde_json::json!({
                "path": "wsi",
                "format": format!("{:?}", w.config.format),
                "present_mode": format!("{:?}", w.config.present_mode),
                "alpha_mode": format!("{:?}", w.config.alpha_mode),
            }),
            Self::Shm(s) => serde_json::json!({
                "path": "shm",
                "format": "XRGB8888",
                "buffers": s.slots.iter().flatten().count(),
            }),
        }
    }
}

/// Formats for the frame and the swapchain, best first: not `*Srgb` (the
/// present pass encodes), then `*Srgb` (the hardware does).
const WSI_FORMATS: [wgpu::TextureFormat; 4] = [
    wgpu::TextureFormat::Bgra8Unorm,
    wgpu::TextureFormat::Rgba8Unorm,
    wgpu::TextureFormat::Bgra8UnormSrgb,
    wgpu::TextureFormat::Rgba8UnormSrgb,
];

/// Picks the swapchain format from what the surface offers.
pub fn choose_wsi_format(offered: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    WSI_FORMATS.into_iter().find(|f| offered.contains(f))
}

/// Picks the present mode: one that never makes a present wait for the
/// host (limen paces itself on frame callbacks), else FIFO.
pub fn choose_present_mode(offered: &[wgpu::PresentMode]) -> wgpu::PresentMode {
    [wgpu::PresentMode::Mailbox, wgpu::PresentMode::Immediate]
        .into_iter()
        .find(|m| offered.contains(m))
        .unwrap_or(wgpu::PresentMode::Fifo)
}

/// Vulkan's Wayland WSI.
pub struct Wsi {
    surface: wgpu::Surface<'static>,
    pub config: wgpu::SurfaceConfiguration,
}

impl std::fmt::Debug for Wsi {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wsi").field("config", &self.config).finish()
    }
}

impl Wsi {
    /// Configures `surface` for `adapter`'s device at `size`; fails if the
    /// adapter cannot present to it in a way limen can use.
    pub fn new(
        surface: wgpu::Surface<'static>,
        adapter: &wgpu::Adapter,
        device: &wgpu::Device,
        size: (u32, u32),
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            adapter.is_surface_supported(&surface),
            "the adapter cannot present to the window"
        );
        let caps = surface.get_capabilities(adapter);
        let format = choose_wsi_format(&caps.formats).with_context(|| {
            format!(
                "the window offers no 8-bit RGBA format ({:?})",
                caps.formats
            )
        })?;
        anyhow::ensure!(
            caps.usages.contains(wgpu::TextureUsages::COPY_DST),
            "swapchain images cannot be copied into ({:?})",
            caps.usages
        );
        let alpha_mode = if caps.alpha_modes.contains(&wgpu::CompositeAlphaMode::Opaque) {
            wgpu::CompositeAlphaMode::Opaque
        } else {
            // The present pass writes alpha 1 everywhere, so any mode shows
            // the same.
            caps.alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto)
        };
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_DST,
            format,
            // 8-bit formats: sRGB, standard dynamic range.
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.0.max(1),
            height: size.1.max(1),
            present_mode: choose_present_mode(&caps.present_modes),
            desired_maximum_frame_latency: 2,
            alpha_mode,
            view_formats: Vec::new(),
        };
        surface.configure(device, &config);
        tracing::info!(
            ?format,
            present_mode = ?config.present_mode,
            ?alpha_mode,
            offered_modes = ?caps.present_modes,
            "nested: presenting through Vulkan's Wayland WSI"
        );
        Ok(Self { surface, config })
    }

    fn resize(&mut self, device: &wgpu::Device, size: (u32, u32)) {
        let size = (size.0.max(1), size.1.max(1));
        if (self.config.width, self.config.height) == size {
            return;
        }
        self.config.width = size.0;
        self.config.height = size.1;
        self.surface.configure(device, &self.config);
    }

    fn present(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &wgpu::Texture,
        before_commit: impl FnOnce(),
    ) -> anyhow::Result<PresentOutcome> {
        use wgpu::CurrentSurfaceTexture as C;
        let mut reconfigured = false;
        let texture = loop {
            match self.surface.get_current_texture() {
                C::Success(t) | C::Suboptimal(t) => break t,
                C::Outdated | C::Lost if !reconfigured => {
                    self.surface.configure(device, &self.config);
                    reconfigured = true;
                }
                C::Outdated | C::Lost => {
                    tracing::warn!("nested: the swapchain is lost; trying again shortly");
                    return Ok(PresentOutcome::Retry(Duration::from_millis(100)));
                }
                C::Timeout | C::Occluded => {
                    return Ok(PresentOutcome::Retry(Duration::from_millis(16)));
                }
                C::Validation => anyhow::bail!("acquiring a swapchain image failed validation"),
            }
        };
        let size = wgpu::Extent3d {
            width: frame.width().min(texture.texture.width()),
            height: frame.height().min(texture.texture.height()),
            depth_or_array_layers: 1,
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nested present"),
        });
        encoder.copy_texture_to_texture(
            frame.as_image_copy(),
            texture.texture.as_image_copy(),
            size,
        );
        queue.submit([encoder.finish()]);
        before_commit();
        queue.present(texture);
        Ok(PresentOutcome::Committed)
    }
}

/// The frame format of the shm path: the bytes of `wl_shm` `XRGB8888`.
pub const SHM_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8Unorm;

/// Most shm buffers alive at once.
const SHM_BUFFERS: usize = 3;

struct Slot {
    buffer: ShmBuffer,
    /// With the host until it sends `release`.
    busy: bool,
}

/// `wl_shm` buffers, filled from the frame through memory.
pub struct Shm {
    shm: WlShm,
    slots: Vec<Option<Slot>>,
    size: (u32, u32),
    /// Copy target of the frame; rows padded to wgpu's alignment.
    staging: Option<(wgpu::Buffer, (u32, u32), u32)>,
}

impl std::fmt::Debug for Shm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shm")
            .field("size", &self.size)
            .field("buffers", &self.slots.iter().flatten().count())
            .finish()
    }
}

impl Shm {
    pub fn new(shm: WlShm, size: (u32, u32)) -> Self {
        tracing::info!("nested: presenting through wl_shm buffers");
        Self {
            shm,
            slots: Vec::new(),
            size,
            staging: None,
        }
    }

    fn resize(&mut self, size: (u32, u32)) {
        self.size = size;
        // Free buffers of the old size go now, busy ones when released.
        for slot in &mut self.slots {
            if slot
                .as_ref()
                .is_some_and(|s| !s.busy && s.buffer.size != size)
            {
                *slot = None;
            }
        }
    }

    fn released(&mut self, index: usize) {
        let Some(entry) = self.slots.get_mut(index) else {
            return;
        };
        match entry {
            Some(slot) if slot.buffer.size == self.size => slot.busy = false,
            _ => *entry = None,
        }
    }

    /// A free buffer of the current size, made if needed.
    fn free_slot(&mut self, qh: &QueueHandle<Host>) -> anyhow::Result<Option<usize>> {
        let size = self.size;
        if let Some(i) = self
            .slots
            .iter()
            .position(|s| s.as_ref().is_some_and(|s| !s.busy && s.buffer.size == size))
        {
            return Ok(Some(i));
        }
        if self.slots.iter().flatten().count() >= SHM_BUFFERS {
            return Ok(None);
        }
        let index = match self.slots.iter().position(Option::is_none) {
            Some(i) => i,
            None => {
                self.slots.push(None);
                self.slots.len() - 1
            }
        };
        let buffer = ShmBuffer::new(
            &self.shm,
            qh,
            size,
            wl_shm::Format::Xrgb8888,
            SlotTag(index),
        )?;
        self.slots[index] = Some(Slot {
            buffer,
            busy: false,
        });
        Ok(Some(index))
    }

    fn present(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        frame: &wgpu::Texture,
        surface: &WlSurface,
        qh: &QueueHandle<Host>,
        before_commit: impl FnOnce(),
    ) -> anyhow::Result<PresentOutcome> {
        let size = (frame.width(), frame.height());
        if size != self.size {
            self.resize(size);
        }
        let Some(index) = self.free_slot(qh)? else {
            return Ok(PresentOutcome::WaitForBuffer);
        };

        let padded = (size.0 * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        if self.staging.as_ref().is_none_or(|(_, s, _)| *s != size) {
            let buffer = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("nested shm staging"),
                size: u64::from(padded) * u64::from(size.1),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
            self.staging = Some((buffer, size, padded));
        }
        let (staging, _, padded) = self.staging.as_ref().unwrap();
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("nested shm copy"),
        });
        encoder.copy_texture_to_buffer(
            frame.as_image_copy(),
            wgpu::TexelCopyBufferInfo {
                buffer: staging,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(*padded),
                    rows_per_image: Some(size.1),
                },
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
        let index_submitted = queue.submit([encoder.finish()]);
        let slice = staging.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(index_submitted),
                timeout: Some(Duration::from_secs(2)),
            })
            .map_err(|e| anyhow::anyhow!("waiting for the frame copy: {e}"))?;
        let slot = self.slots[index].as_mut().unwrap();
        {
            let data = slice
                .get_mapped_range()
                .map_err(|e| anyhow::anyhow!("reading the frame copy: {e}"))?;
            slot.buffer.write_rows(&data, *padded as usize)?;
        }
        staging.unmap();

        surface.attach(Some(&slot.buffer.buffer), 0, 0);
        surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        before_commit();
        surface.commit();
        slot.busy = true;
        Ok(PresentOutcome::Committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::{PresentMode as M, TextureFormat as F};

    #[test]
    fn the_present_pass_does_the_encoding_where_it_can() {
        assert_eq!(
            choose_wsi_format(&[F::Bgra8UnormSrgb, F::Bgra8Unorm]),
            Some(F::Bgra8Unorm)
        );
        assert_eq!(
            choose_wsi_format(&[F::Rgba8UnormSrgb, F::Rgba16Float]),
            Some(F::Rgba8UnormSrgb)
        );
        assert_eq!(choose_wsi_format(&[F::Rgba16Float]), None);
    }

    #[test]
    fn presenting_never_waits_for_the_host_where_it_can() {
        assert_eq!(
            choose_present_mode(&[M::Fifo, M::Mailbox, M::Immediate]),
            M::Mailbox
        );
        assert_eq!(choose_present_mode(&[M::Fifo, M::Immediate]), M::Immediate);
        assert_eq!(choose_present_mode(&[M::Fifo]), M::Fifo);
        assert!("shm".parse::<PresentChoice>().is_ok());
        assert!("x11".parse::<PresentChoice>().is_err());
    }
}
