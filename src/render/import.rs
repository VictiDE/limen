//! Client buffers into GPU textures.
//!
//! - `wl_shm` buffers in `Argb8888` and `Xrgb8888`: both are B, G, R, A/X
//!   bytes in memory and are uploaded unchanged into a `Bgra8Unorm` texture.
//! - dmabufs (`zwp_linux_dmabuf_v1`): imported once per `wl_buffer` by
//!   [`super::dmabuf::DmabufImporter`] when the client creates the buffer, and
//!   sampled in place; see that module.
//!
//! Either way the result is a [`SurfaceTexture`]; the compose shader decodes
//! sRGB and forces alpha to one for `X` formats, so nothing after import
//! depends on where a buffer came from.
//!
//! A dmabuf is the client's memory: limen must not let the client have it
//! back (`wl_buffer.release`, or the release point of explicit sync) while a
//! submitted frame may still read it. The surface's [`SurfaceTexture`] holds
//! the buffer (smithay's [`Buffer`], whose last drop sends the release); when
//! the surface's buffer changes, the old one goes to the [`Retirement`],
//! which drops it once the GPU has finished every frame submitted so far.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use smithay::{
    backend::renderer::{
        BufferType, buffer_type,
        utils::{Buffer, CommitCounter, RendererSurfaceStateUserData},
    },
    reexports::wayland_server::{
        Resource,
        backend::ObjectId,
        protocol::{wl_buffer::WlBuffer, wl_shm, wl_surface::WlSurface},
    },
    wayland::{
        compositor::with_states,
        dmabuf::get_dmabuf,
        shm::{BufferAccessError, BufferData, with_buffer_contents},
    },
};

use super::{
    GpuDevice,
    dmabuf::{DmabufError, DmabufImporter, DmabufTexture},
};

/// A client buffer on the GPU, ready to be sampled by the compose pass.
#[derive(Debug)]
pub struct SurfaceTexture {
    kind: TextureKind,
    pub bind_group: wgpu::BindGroup,
    pub size: (u32, u32),
    /// The buffer has no alpha channel: sample alpha as one.
    pub opaque: bool,
    /// The first row of the buffer is the bottom one.
    pub y_inverted: bool,
    /// Which buffer contents this texture holds.
    pub source: ImportedFrom,
}

#[derive(Debug)]
enum TextureKind {
    /// A copy of an shm buffer, ours.
    Shm(wgpu::Texture),
    /// The client's dmabuf, and the buffer: it is released when this goes.
    Dmabuf {
        texture: Arc<DmabufTexture>,
        buffer: Buffer,
    },
}

impl SurfaceTexture {
    /// The dmabuf this texture samples, if it is one.
    pub fn dmabuf(&self) -> Option<&Arc<DmabufTexture>> {
        match &self.kind {
            TextureKind::Dmabuf { texture, .. } => Some(texture),
            TextureKind::Shm(_) => None,
        }
    }

    /// The client buffer this texture holds on to (dmabufs only).
    fn held_buffer(&self) -> Option<&Buffer> {
        match &self.kind {
            TextureKind::Dmabuf { buffer, .. } => Some(buffer),
            TextureKind::Shm(_) => None,
        }
    }
}

/// Client buffers waiting for the GPU to finish the frames that read them.
#[derive(Debug, Default)]
pub struct Retirement {
    /// Serial of the last submitted frame.
    submitted: AtomicU64,
    /// Highest serial whose GPU work is known to be done.
    completed: Arc<AtomicU64>,
    pending: Mutex<Vec<(u64, SurfaceTexture)>>,
}

impl Retirement {
    /// Keeps `texture` until every frame submitted so far is done. A shm
    /// texture holds nothing of the client's and goes at once.
    pub fn retire(&self, texture: SurfaceTexture) {
        let submitted = self.submitted.load(Ordering::Relaxed);
        if texture.held_buffer().is_none() || self.completed.load(Ordering::Relaxed) >= submitted {
            return;
        }
        self.pending.lock().unwrap().push((submitted, texture));
    }

    /// Call right after a frame's submission.
    pub fn frame_submitted(&self, gpu: &GpuDevice) {
        let serial = self.submitted.fetch_add(1, Ordering::Relaxed) + 1;
        let completed = Arc::clone(&self.completed);
        // `on_submitted_work_done` submits pending writes first.
        let _submitting = gpu.submission_lock();
        gpu.queue.on_submitted_work_done(move || {
            completed.fetch_max(serial, Ordering::Relaxed);
        });
    }

    /// Releases what the GPU is done with. Returns whether anything is
    /// still waiting.
    pub fn collect(&self, device: &wgpu::Device) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_empty() {
            return false;
        }
        if let Err(err) = device.poll(wgpu::PollType::Poll) {
            tracing::warn!("polling the GPU: {err}");
        }
        let done = self.completed.load(Ordering::Relaxed);
        pending.retain(|(serial, _)| *serial > done);
        !pending.is_empty()
    }

    /// How many buffers are waiting.
    pub fn waiting(&self) -> usize {
        self.pending.lock().unwrap().len()
    }
}

/// Called after `surface` committed: if the texture limen keeps for it holds
/// a client buffer that is no longer the surface's current buffer (a new
/// one was attached, or none), that buffer is retired, so the client gets
/// it back even while the surface is not drawn.
pub fn surface_committed(surface: &WlSurface, retirement: &Retirement) {
    with_states(surface, |states| {
        let Some(slot) = states.data_map.get::<SurfaceTextureSlot>() else {
            return;
        };
        let mut slot = slot.lock().unwrap();
        let Some(held) = slot.as_ref().and_then(|t| t.held_buffer()) else {
            return;
        };
        let current = states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|s| s.lock().unwrap().buffer().map(|b| b.id()));
        if current.as_ref() != Some(&held.id()) {
            retirement.retire(slot.take().unwrap());
        }
    });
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
    #[error("dmabufs cannot be imported on this device")]
    NoDmabuf,
    #[error("dmabuf: {0}")]
    Dmabuf(#[from] DmabufError),
}

/// The pieces of the renderer import needs.
#[derive(Debug, Clone, Copy)]
pub struct Importer<'a> {
    pub gpu: &'a GpuDevice,
    pub layout: &'a wgpu::BindGroupLayout,
    pub sampler: &'a wgpu::Sampler,
    pub dmabuf: Option<&'a DmabufImporter>,
    pub retirement: &'a Retirement,
    /// Counts the bytes uploaded (`Renderer::stats`).
    pub uploaded: &'a AtomicU64,
}

impl Importer<'_> {
    /// Makes a texture of `buffer`: uploads an shm buffer, reusing
    /// `previous` when its size and kind still fit, or takes a dmabuf's
    /// imported texture.
    pub fn import_buffer(
        &self,
        buffer: &Buffer,
        commit: CommitCounter,
        previous: Option<SurfaceTexture>,
    ) -> Result<SurfaceTexture, ImportError> {
        let source = ImportedFrom {
            buffer: buffer.id(),
            commit,
        };
        match buffer_type(buffer) {
            Some(BufferType::Shm) => {
                let previous = match previous {
                    Some(p) if p.held_buffer().is_some() => {
                        self.retirement.retire(p);
                        None
                    }
                    p => p,
                };
                self.import_shm(buffer, source, previous)
            }
            Some(BufferType::Dma) => {
                // Even the same wl_buffer committed again: the previous
                // attachment is released only when the GPU is done with it.
                if let Some(p) = previous {
                    self.retirement.retire(p);
                }
                self.import_dmabuf(buffer, source)
            }
            Some(BufferType::SinglePixel) => {
                if let Some(p) = previous {
                    self.retirement.retire(p);
                }
                self.import_single_pixel(buffer, source)
            }
            _ => Err(ImportError::Unknown),
        }
    }

    fn import_dmabuf(
        &self,
        buffer: &Buffer,
        source: ImportedFrom,
    ) -> Result<SurfaceTexture, ImportError> {
        let importer = self.dmabuf.ok_or(ImportError::NoDmabuf)?;
        let dmabuf = get_dmabuf(buffer).map_err(|_| ImportError::Unknown)?;
        let texture = importer.import(self.gpu, self.layout, self.sampler, dmabuf)?;
        Ok(SurfaceTexture {
            bind_group: texture.bind_group.clone(),
            size: texture.size,
            opaque: texture.opaque,
            y_inverted: texture.y_inverted,
            source,
            kind: TextureKind::Dmabuf {
                texture,
                buffer: buffer.clone(),
            },
        })
    }

    /// `wp_single_pixel_buffer_v1`: a 1x1 texture of the buffer's colour
    /// (premultiplied, like every client pixel).
    fn import_single_pixel(
        &self,
        buffer: &WlBuffer,
        source: ImportedFrom,
    ) -> Result<SurfaceTexture, ImportError> {
        let pixel = smithay::wayland::single_pixel_buffer::get_single_pixel_buffer(buffer)
            .map_err(|_| ImportError::Unknown)?;
        let [r, g, b, a] = pixel.rgba8888();
        let opaque = !pixel.has_alpha();
        let texture = self.upload(&[b, g, r, a], (1, 1), 4, None);
        Ok(self.shm_texture(texture, (1, 1), opaque, source))
    }

    /// Copies BGRA rows into a texture, reusing `previous` if it is given.
    fn upload(
        &self,
        pixels: &[u8],
        size: (u32, u32),
        stride: u32,
        previous: Option<wgpu::Texture>,
    ) -> wgpu::Texture {
        self.uploaded
            .fetch_add(u64::from(size.0) * u64::from(size.1) * 4, Ordering::Relaxed);
        let texture = previous.unwrap_or_else(|| {
            self.gpu.device.create_texture(&wgpu::TextureDescriptor {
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
            })
        });
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(size.1),
            },
            wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
        );
        texture
    }

    /// Wraps a texture limen owns (shm copy, single pixel) for the compose
    /// pass.
    fn shm_texture(
        &self,
        texture: wgpu::Texture,
        size: (u32, u32),
        opaque: bool,
        source: ImportedFrom,
    ) -> SurfaceTexture {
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
        SurfaceTexture {
            kind: TextureKind::Shm(texture),
            bind_group,
            size,
            opaque,
            y_inverted: false,
            source,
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

        let previous = match previous {
            Some(SurfaceTexture {
                kind: TextureKind::Shm(texture),
                size: previous_size,
                ..
            }) if previous_size == size => Some(texture),
            _ => None,
        };
        // Damage tracking per region comes later; the whole buffer is uploaded.
        let texture = self.upload(&pixels, size, data.stride as u32, previous);
        Ok(self.shm_texture(texture, size, opaque, source))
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
