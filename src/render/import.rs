//! Client buffers into GPU textures.
//!
//! - `wl_shm` buffers in `Argb8888` and `Xrgb8888`: both are B, G, R, A/X
//!   bytes in memory and are uploaded unchanged into a `Bgra8Unorm` texture.
//!   The surface's texture is reused while the size stays, and then only
//!   what the client damaged since the contents it holds is uploaded.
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
///
/// A clone shares the GPU objects and holds the client's dmabuf too: the
/// buffer is released only when the last clone goes (the frame keeps one
/// while it imports a newer buffer, to fall back on: `render::memory`).
#[derive(Debug, Clone)]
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
    /// The device it was made on ([`GpuDevice::id`]): after a device loss
    /// the surface's buffer is imported again on the new one.
    pub device: u64,
}

#[derive(Debug, Clone)]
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
    /// Test hook: the GPU is taken for busy, nothing is released.
    held: std::sync::atomic::AtomicBool,
}

impl Retirement {
    /// Keeps `texture` until every frame submitted so far is done. A shm
    /// texture holds nothing of the client's and goes at once.
    pub fn retire(&self, texture: SurfaceTexture) {
        let submitted = self.submitted.load(Ordering::Relaxed);
        let held = self.held.load(Ordering::Relaxed);
        if texture.held_buffer().is_none()
            || (!held && self.completed.load(Ordering::Relaxed) >= submitted)
        {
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
    /// still waiting. On a lost device everything is released: the GPU
    /// will never read those buffers again (this poll used to
    /// panic there).
    pub fn collect(&self, gpu: &GpuDevice) -> bool {
        let mut pending = self.pending.lock().unwrap();
        if pending.is_empty() {
            return false;
        }
        if !gpu.poll() {
            pending.clear();
            return false;
        }
        if self.held.load(Ordering::Relaxed) {
            return true;
        }
        let done = self.completed.load(Ordering::Relaxed);
        pending.retain(|(serial, _)| *serial > done);
        !pending.is_empty()
    }

    /// How many buffers are waiting.
    pub fn waiting(&self) -> usize {
        self.pending.lock().unwrap().len()
    }

    /// Test hook: while set, the GPU counts as busy with every frame, so a
    /// test can see what waits for it.
    pub fn hold_for_test(&self, held: bool) {
        self.held.store(held, Ordering::Relaxed);
    }
}

/// Called when `surface` is destroyed: the client buffer its texture holds
/// is retired like a replaced one, released when the GPU is done with the
/// frames that read it (it went with the surface's data, at
/// once, while a submitted frame might still sample it, and the client may
/// reuse a released buffer at once).
pub fn surface_destroyed(surface: &WlSurface, retirement: &Retirement) {
    let texture = with_states(surface, |states| {
        states
            .data_map
            .get::<SurfaceTextureSlot>()
            .and_then(|slot| slot.lock().unwrap().take())
    });
    if let Some(texture) = texture {
        retirement.retire(texture);
    }
}

/// Called after `surface` committed: if the texture limen keeps for it holds
/// a client buffer that is no longer the surface's current buffer (a new
/// one was attached, or none), that buffer is retired, so the client gets
/// it back even while the surface is not drawn.
pub fn surface_committed(surface: &WlSurface, retirement: &Retirement) {
    with_states(surface, |states| {
        // The renderer state first, then the slot, as `prepare_surface`
        // takes them (the other order is an AB-BA deadlock as
        // soon as surfaces are touched from more than one thread).
        let current = states
            .data_map
            .get::<RendererSurfaceStateUserData>()
            .and_then(|s| s.lock().unwrap().buffer().map(|b| b.id()));
        let Some(slot) = states.data_map.get::<SurfaceTextureSlot>() else {
            return;
        };
        let mut slot = slot.lock().unwrap();
        let Some(held) = slot.as_ref().and_then(|t| t.held_buffer()) else {
            return;
        };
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
    #[error("the buffer is {0}x{1}, more than the device's textures ({2})")]
    TooLarge(u32, u32, u32),
    #[error("cannot access the shm buffer: {0}")]
    ShmAccess(#[from] BufferAccessError),
    #[error("dmabufs cannot be imported on this device")]
    NoDmabuf,
    #[error("dmabuf: {0}")]
    Dmabuf(#[from] DmabufError),
}

/// The pieces of the renderer import needs.
/// Memory shm pixels are copied through on their way to the GPU, kept
/// between uploads so that a client drawing every frame does not have it
/// made anew each time. It grows to the largest upload; once uploads have
/// stayed under a quarter of it for [`Self::SMALL_FOR`] imports in a row,
/// a scratch larger than [`Self::KEEP`] is given back (before, one large
/// window, a 4K one at 33 MB, kept that much for the rest of the session).
#[derive(Debug, Default)]
pub struct UploadScratch {
    pub bytes: Vec<u8>,
    /// Imports in a row that used under a quarter of it.
    small: u32,
}

impl UploadScratch {
    /// What is kept whatever the uploads.
    pub const KEEP: usize = 4 << 20;
    /// Small imports in a row after which a larger scratch goes (two
    /// seconds of a client drawing at 60 Hz).
    pub const SMALL_FOR: u32 = 120;

    /// An import copied at most `used` bytes through it at a time.
    pub fn used(&mut self, used: usize) {
        let capacity = self.bytes.capacity();
        if capacity <= Self::KEEP || used.saturating_mul(4) > capacity {
            self.small = 0;
            return;
        }
        self.small += 1;
        if self.small >= Self::SMALL_FOR {
            self.bytes = Vec::new();
            self.small = 0;
        }
    }

    /// The bytes it holds.
    pub fn capacity(&self) -> usize {
        self.bytes.capacity()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Importer<'a> {
    pub gpu: &'a GpuDevice,
    pub layout: &'a wgpu::BindGroupLayout,
    pub sampler: &'a wgpu::Sampler,
    pub dmabuf: Option<&'a DmabufImporter>,
    pub retirement: &'a Retirement,
    /// Counts the bytes uploaded (`Renderer::stats`).
    pub uploaded: &'a AtomicU64,
    /// Memory the shm pixels are copied through, kept between uploads.
    pub scratch: &'a Mutex<UploadScratch>,
    /// Surface commits not to draw (their draw made the GPU reject a frame,
    /// see `render::errors`), and imports that raised a GPU error now.
    pub quarantine: &'a Mutex<Vec<super::Quarantined>>,
    pub import_errors: &'a Mutex<Vec<(super::Quarantined, String)>>,
    /// The test hook `Renderer::inject_invalid_draw`.
    pub invalid_draw: &'a Mutex<Option<super::InvalidDraw>>,
    /// The card out of memory (`render::memory`).
    pub memory: &'a super::memory::CardMemory,
}

impl Importer<'_> {
    /// Makes a texture of `buffer`: uploads an shm buffer, reusing
    /// `previous` when its size and kind still fit, or takes a dmabuf's
    /// imported texture. `damage` is what the client damaged since the
    /// contents `previous` holds (buffer pixels: x, y, width, height), if
    /// it is known: only that is uploaded into a reused texture.
    pub fn import_buffer(
        &self,
        owner: &str,
        buffer: &Buffer,
        commit: CommitCounter,
        previous: Option<SurfaceTexture>,
        damage: Option<&[[i32; 4]]>,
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
                self.import_shm(owner, buffer, source, previous, damage)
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
                self.import_single_pixel(owner, buffer, source)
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
            device: self.gpu.id,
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
        owner: &str,
        buffer: &WlBuffer,
        source: ImportedFrom,
    ) -> Result<SurfaceTexture, ImportError> {
        let pixel = smithay::wayland::single_pixel_buffer::get_single_pixel_buffer(buffer)
            .map_err(|_| ImportError::Unknown)?;
        let [r, g, b, a] = pixel.rgba8888();
        let opaque = !pixel.has_alpha();
        let texture = self.create_texture(owner, (1, 1));
        self.write(&texture, &[b, g, r, a], [0, 0, 1, 1], 4);
        Ok(self.shm_texture(texture, None, (1, 1), opaque, source))
    }

    fn create_texture(&self, owner: &str, size: (u32, u32)) -> wgpu::Texture {
        crate::render::accounting::texture(
            &self.gpu.device,
            crate::render::accounting::Kind::Surface,
            owner,
            "shm surface",
            &wgpu::TextureDescriptor {
                label: None,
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
            },
        )
    }

    /// Writes BGRA rows (`stride` bytes apart) into the rectangle x, y,
    /// width, height of `texture`.
    fn write(&self, texture: &wgpu::Texture, pixels: &[u8], rect: [u32; 4], stride: u32) {
        let [x, y, w, h] = rect;
        self.uploaded
            .fetch_add(u64::from(w) * u64::from(h) * 4, Ordering::Relaxed);
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture,
                mip_level: 0,
                origin: wgpu::Origin3d { x, y, z: 0 },
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(stride),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
    }

    /// Wraps a texture limen owns (shm copy, single pixel) for the compose
    /// pass, with `bind_group` if it already has one.
    fn shm_texture(
        &self,
        texture: wgpu::Texture,
        bind_group: Option<wgpu::BindGroup>,
        size: (u32, u32),
        opaque: bool,
        source: ImportedFrom,
    ) -> SurfaceTexture {
        let bind_group = bind_group.unwrap_or_else(|| {
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            self.gpu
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
                })
        });
        SurfaceTexture {
            kind: TextureKind::Shm(texture),
            bind_group,
            size,
            opaque,
            y_inverted: false,
            source,
            device: self.gpu.id,
        }
    }

    /// Uploads an shm buffer: into `previous` if it is an shm texture of
    /// the same size (only the rectangles of `damage`, when given), else
    /// into a new texture.
    fn import_shm(
        &self,
        owner: &str,
        buffer: &WlBuffer,
        source: ImportedFrom,
        previous: Option<SurfaceTexture>,
        damage: Option<&[[i32; 4]]>,
    ) -> Result<SurfaceTexture, ImportError> {
        let data = smithay::wayland::shm::with_buffer_contents(buffer, |_, _, data| data)?;
        let opaque = match data.format {
            wl_shm::Format::Argb8888 => false,
            wl_shm::Format::Xrgb8888 => true,
            other => return Err(ImportError::ShmFormat(other)),
        };
        let size = (data.width.max(0) as u32, data.height.max(0) as u32);
        // A texture beyond the device's limit is invalid, and wgpu then
        // refuses every frame that samples it: one client's buffer froze
        // the whole screen. Such a buffer is not
        // shown.
        let max = self.gpu.device.limits().max_texture_dimension_2d;
        if size.0 > max || size.1 > max {
            return Err(ImportError::TooLarge(size.0, size.1, max));
        }
        let reused = match previous {
            Some(SurfaceTexture {
                kind: TextureKind::Shm(texture),
                size: previous_size,
                bind_group,
                device,
                ..
            }) if previous_size == size && device == self.gpu.id => Some((texture, bind_group)),
            _ => None,
        };
        let whole = [0, 0, size.0 as i32, size.1 as i32];
        // A reused texture holds the surface's previous contents: only what
        // the client damaged since then differs.
        let rects: Vec<[u32; 4]> = match (&reused, damage) {
            (Some(_), Some(damage)) => damage.iter().filter_map(|r| clip_rect(*r, size)).collect(),
            _ => clip_rect(whole, size).into_iter().collect(),
        };
        let (texture, bind_group) = match reused {
            Some((t, b)) => (t, Some(b)),
            None => (self.create_texture(owner, size), None),
        };
        let mut scratch = self.scratch.lock().unwrap();
        let mut largest = 0;
        for rect in rects {
            with_buffer_contents(buffer, |ptr, len, data| {
                copy_shm_rect(ptr, len, data, rect, &mut scratch.bytes)
            })??;
            largest = largest.max(scratch.bytes.len());
            self.write(&texture, &scratch.bytes, rect, rect[2] * 4);
        }
        scratch.used(largest);
        drop(scratch);
        Ok(self.shm_texture(texture, bind_group, size, opaque, source))
    }
}

/// `r` (x, y, width, height) inside a buffer of `size`, if anything is
/// left.
fn clip_rect(r: [i32; 4], size: (u32, u32)) -> Option<[u32; 4]> {
    let x0 = r[0].max(0) as u32;
    let y0 = r[1].max(0) as u32;
    let x1 = (r[0].saturating_add(r[2]).max(0) as u32).min(size.0);
    let y1 = (r[1].saturating_add(r[3]).max(0) as u32).min(size.1);
    (x1 > x0 && y1 > y0).then_some([x0, y0, x1 - x0, y1 - y0])
}

/// Copies the rectangle `rect` (x, y, width, height, inside the buffer) of
/// a 4-byte-per-pixel shm buffer out of its pool into `out`, rows packed.
fn copy_shm_rect(
    ptr: *const u8,
    pool_len: usize,
    data: BufferData,
    rect: [u32; 4],
    out: &mut Vec<u8>,
) -> Result<(), ImportError> {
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
    let [x, y, w, h] = rect.map(|v| v as usize);
    if x + w > width || y + h > height {
        return Err(ImportError::ShmBounds);
    }
    let row = w * 4;
    out.clear();
    out.reserve(row * h);
    for r in 0..h {
        let from = offset + (y + r) * stride + x * 4;
        // SAFETY: smithay keeps the pool mapped while this closure runs and
        // `pool_len` is the size of that mapping; the buffer's rows were
        // checked against it above and the rectangle against the buffer.
        // The client may write to the pool at any time, so no Rust
        // reference into it is created (smithay's docs on
        // `with_buffer_contents` warn that a slice would be undefined
        // behaviour); the bytes are copied out with a raw copy instead, and
        // a torn read only gives wrong pixels.
        // `out` has room for `row * h` bytes (reserved above) and row `r`
        // lies inside that; the bytes are written before the length
        // covers them.
        unsafe {
            std::ptr::copy_nonoverlapping(ptr.add(from), out.as_mut_ptr().add(r * row), row);
        }
    }
    // SAFETY: every byte up to `row * h` was written by the loop.
    unsafe { out.set_len(row * h) };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::UploadScratch;

    #[test]
    fn a_large_upload_scratch_goes_once_uploads_stay_small() {
        let mut s = UploadScratch::default();
        // A full-screen 4K buffer once.
        s.bytes.reserve(3840 * 2160 * 4);
        s.used(3840 * 2160 * 4);
        let large = s.capacity();
        // A blinking cursor's rectangles from then on.
        for _ in 0..UploadScratch::SMALL_FOR - 1 {
            s.used(16 * 20 * 4);
        }
        assert_eq!(s.capacity(), large, "kept while it may still be needed");
        // A large one in between starts over.
        s.used(large / 2);
        for _ in 0..UploadScratch::SMALL_FOR - 1 {
            s.used(16 * 20 * 4);
        }
        assert_eq!(s.capacity(), large, "the streak started over");
        s.used(16 * 20 * 4);
        assert_eq!(
            s.capacity(),
            0,
            "given back after a streak of small uploads"
        );
    }

    #[test]
    fn a_scratch_under_the_kept_size_stays() {
        let mut s = UploadScratch::default();
        s.bytes.reserve(UploadScratch::KEEP);
        let kept = s.capacity();
        for _ in 0..UploadScratch::SMALL_FOR * 2 {
            s.used(64);
        }
        assert_eq!(s.capacity(), kept);
    }
}
