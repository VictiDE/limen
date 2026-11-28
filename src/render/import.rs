//! Client buffers into GPU textures.
//!
//! Only `wl_shm` buffers in `Argb8888` and `Xrgb8888` exist so far. Both are
//! B, G, R, A/X bytes in memory and are uploaded unchanged into a
//! `Bgra8Unorm` texture; the compose shader decodes sRGB and forces alpha to
//! one for `Xrgb8888`.
//!
//! dmabuf import goes into [`import_buffer`] as a second arm: wrap the planes
//! as a Vulkan image with `VK_EXT_image_drm_format_modifier` and
//! `VK_EXT_external_memory_dma_buf` (wgpu-hal's
//! `vulkan::Device::texture_from_dmabuf_fd` does this for single-plane
//! buffers), then `wgpu::Device::create_texture_from_hal`. The result is the
//! same [`SurfaceTexture`], so nothing after import changes.

use std::sync::Mutex;

use smithay::{
    backend::renderer::{BufferType, buffer_type, utils::CommitCounter},
    reexports::wayland_server::{
        Resource,
        backend::ObjectId,
        protocol::{wl_buffer::WlBuffer, wl_shm},
    },
    wayland::shm::{BufferAccessError, BufferData, with_buffer_contents},
};

use super::GpuDevice;

/// A client buffer on the GPU, ready to be sampled by the compose pass.
#[derive(Debug)]
pub struct SurfaceTexture {
    texture: wgpu::Texture,
    pub bind_group: wgpu::BindGroup,
    pub size: (u32, u32),
    /// The buffer has no alpha channel: sample alpha as one.
    pub opaque: bool,
    /// Which buffer contents this texture holds.
    pub source: ImportedFrom,
}

/// Identifies the buffer contents a texture was made from. A new buffer, or
/// new damage on the same buffer, gives a different value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedFrom {
    pub buffer: ObjectId,
    pub commit: CommitCounter,
}

/// Stored in the surface's data map; holds the imported texture so that it
/// lives exactly as long as the surface.
pub type SurfaceTextureSlot = Mutex<Option<SurfaceTexture>>;

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0} buffers are not supported yet")]
    Unsupported(&'static str),
    #[error("unknown buffer type")]
    Unknown,
    #[error("shm format {0:?} is not supported")]
    ShmFormat(wl_shm::Format),
    #[error("the shm buffer does not fit in its pool")]
    ShmBounds,
    #[error("cannot access the shm buffer: {0}")]
    ShmAccess(#[from] BufferAccessError),
}

/// The pieces of the renderer import needs.
#[derive(Debug, Clone, Copy)]
pub struct Importer<'a> {
    pub gpu: &'a GpuDevice,
    pub layout: &'a wgpu::BindGroupLayout,
    pub sampler: &'a wgpu::Sampler,
}

impl Importer<'_> {
    /// Uploads `buffer`, reusing `previous` when its size and kind still fit.
    pub fn import_buffer(
        &self,
        buffer: &WlBuffer,
        commit: CommitCounter,
        previous: Option<SurfaceTexture>,
    ) -> Result<SurfaceTexture, ImportError> {
        let source = ImportedFrom {
            buffer: buffer.id(),
            commit,
        };
        match buffer_type(buffer) {
            Some(BufferType::Shm) => self.import_shm(buffer, source, previous),
            Some(BufferType::Dma) => Err(ImportError::Unsupported("dmabuf")),
            Some(BufferType::SinglePixel) => Err(ImportError::Unsupported("single-pixel")),
            _ => Err(ImportError::Unknown),
        }
    }

    fn import_shm(
        &self,
        buffer: &WlBuffer,
        source: ImportedFrom,
        previous: Option<SurfaceTexture>,
    ) -> Result<SurfaceTexture, ImportError> {
        let (pixels, data) = with_buffer_contents(buffer, |ptr, len, data| {
            copy_shm_pixels(ptr, len, data).map(|pixels| (pixels, data))
        })??;
        let opaque = match data.format {
            wl_shm::Format::Argb8888 => false,
            wl_shm::Format::Xrgb8888 => true,
            other => return Err(ImportError::ShmFormat(other)),
        };
        let size = (data.width as u32, data.height as u32);

        let texture = match previous {
            Some(previous) if previous.size == size => previous.texture,
            _ => self.gpu.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("shm surface"),
                size: wgpu::Extent3d {
                    width: size.0,
                    height: size.1,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: wgpu::TextureFormat::Bgra8Unorm,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            }),
        };
        // Damage tracking per region comes later; the whole buffer is uploaded.
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(data.stride as u32),
                rows_per_image: Some(size.1),
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );

        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = self
            .gpu
            .device
            .create_bind_group(&wgpu::BindGroupDescriptor {
                label: Some("shm surface"),
                layout: self.layout,
                entries: &[
                    wgpu::BindGroupEntry {
                        binding: 0,
                        resource: wgpu::BindingResource::TextureView(&view),
                    },
                    wgpu::BindGroupEntry {
                        binding: 1,
                        resource: wgpu::BindingResource::Sampler(self.sampler),
                    },
                ],
            });
        Ok(SurfaceTexture {
            texture,
            bind_group,
            size,
            opaque,
            source,
        })
    }
}

/// Copies the rows of a 4-byte-per-pixel shm buffer out of its pool.
fn copy_shm_pixels(
    ptr: *const u8,
    pool_len: usize,
    data: BufferData,
) -> Result<Vec<u8>, ImportError> {
    if !matches!(
        data.format,
        wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888
    ) {
        return Err(ImportError::ShmFormat(data.format));
    }
    let (offset, width, height, stride) = (
        usize::try_from(data.offset).map_err(|_| ImportError::ShmBounds)?,
        usize::try_from(data.width).map_err(|_| ImportError::ShmBounds)?,
        usize::try_from(data.height).map_err(|_| ImportError::ShmBounds)?,
        usize::try_from(data.stride).map_err(|_| ImportError::ShmBounds)?,
    );
    if width == 0 || height == 0 || stride < width * 4 || stride % 4 != 0 {
        return Err(ImportError::ShmBounds);
    }
    // The last row only needs `width * 4` bytes, not a full stride.
    let len = stride * (height - 1) + width * 4;
    if offset.checked_add(len).is_none_or(|end| end > pool_len) {
        return Err(ImportError::ShmBounds);
    }
    let mut pixels = vec![0u8; len];
    // SAFETY: smithay keeps the pool mapped while this closure runs and
    // `pool_len` is the size of that mapping; the range was checked against
    // it above. The client may write to the pool at any time, so no Rust
    // reference into it is created (smithay's docs on `with_buffer_contents`
    // warn that a slice would be undefined behaviour); the bytes are copied
    // out with a raw copy instead, and a torn read only gives wrong pixels.
    unsafe {
        std::ptr::copy_nonoverlapping(ptr.add(offset), pixels.as_mut_ptr(), len);
    }
    Ok(pixels)
}
