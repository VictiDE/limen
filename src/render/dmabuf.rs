//! dmabuf import: client buffers in GPU memory, sampled where they are.
//!
//! What can be imported is asked of the Vulkan device, not written down:
//! for every DRM format limen understands ([`FORMATS`]), the modifiers come
//! from `VkDrmFormatModifierPropertiesListEXT` (those that can be sampled
//! with linear filtering), and each is kept only if
//! `vkGetPhysicalDeviceImageFormatProperties2` says an image with it can be
//! imported from a dmabuf (`VK_EXT_external_memory_dma_buf`). That list is
//! what `zwp_linux_dmabuf_v1` advertises (see `protocol::dmabuf`).
//!
//! An import wraps the client's dmabuf as a `VkImage` with
//! `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` and the plane layouts the client
//! gave (`VkImageDrmFormatModifierExplicitCreateInfoEXT`), binds the dmabuf
//! as the image's dedicated memory (`VkImportMemoryFdInfoKHR`), and hands
//! the image to wgpu with `hal::vulkan::Device::texture_from_raw` and
//! `wgpu::Device::create_texture_from_hal`. No pixel is copied. Each
//! `wl_buffer` is imported once, when the client creates it, and the texture
//! is kept until the buffer is destroyed ([`DmabufImporter::forget`]); a
//! client that cycles through a swapchain of buffers reuses their textures.
//!
//! Formats: 8-bit RGB in every channel order (`ARGB8888`, `XRGB8888`,
//! `ABGR8888`, `XBGR8888`) and 10-bit `ABGR2101010`/`XBGR2101010`. Like shm,
//! the pixels are sRGB-encoded with premultiplied alpha; the image is
//! created with a UNORM format and the compose shader decodes, so a dmabuf
//! and an shm buffer with the same bytes look the same. `X` formats sample
//! alpha as one (`SurfaceTexture::opaque`). Not done yet: `ARGB2101010` and
//! `XRGB2101010` (`VK_FORMAT_A2R10G10B10_UNORM_PACK32` has no wgpu format: it
//! needs a view in `A2B10G10R10` with red and blue swapped in the shader),
//! fp16 (`ABGR16161616F` maps to `Rgba16Float`; what its values mean, sRGB
//! encoded or linear scRGB, is for the colour-management protocol to say),
//! YUV (multi-planar formats and a sampler conversion), and buffers whose
//! planes are in different dmabufs (`VK_IMAGE_CREATE_DISJOINT_BIT`).
//!
//! Ownership: the texture is created in wgpu's `RESOURCE` state (shader
//! read), so wgpu never adds a barrier for it. Around every frame that
//! samples it, limen records its own barriers ([`DmabufImporter::encode_barriers`]):
//! acquire from `VK_QUEUE_FAMILY_FOREIGN_EXT` (layout `GENERAL`, also the
//! first time: a transition from `UNDEFINED` may discard the client's
//! pixels) to `SHADER_READ_ONLY_OPTIMAL` before the frame, release back to
//! the foreign queue family in `GENERAL` after it.
//! Between frames the client's driver owns the image.

use std::{
    collections::HashMap,
    os::fd::{AsFd, AsRawFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ash::vk;
use smithay::backend::allocator::{
    Buffer as _, Format, Fourcc, Modifier,
    dmabuf::{Dmabuf, WeakDmabuf},
};
use wgpu::hal::{api::Vulkan, vulkan as hal_vk};

use super::GpuDevice;

/// A DRM format limen imports, and what it is in Vulkan and wgpu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatMapping {
    pub fourcc: Fourcc,
    pub vk: vk::Format,
    pub wgpu: wgpu::TextureFormat,
    /// The format has no alpha channel (`X...`): alpha is sampled as one.
    pub opaque: bool,
}

/// Every format limen can import, if the device can.
pub const FORMATS: &[FormatMapping] = &[
    FormatMapping {
        fourcc: Fourcc::Argb8888,
        vk: vk::Format::B8G8R8A8_UNORM,
        wgpu: wgpu::TextureFormat::Bgra8Unorm,
        opaque: false,
    },
    FormatMapping {
        fourcc: Fourcc::Xrgb8888,
        vk: vk::Format::B8G8R8A8_UNORM,
        wgpu: wgpu::TextureFormat::Bgra8Unorm,
        opaque: true,
    },
    FormatMapping {
        fourcc: Fourcc::Abgr8888,
        vk: vk::Format::R8G8B8A8_UNORM,
        wgpu: wgpu::TextureFormat::Rgba8Unorm,
        opaque: false,
    },
    FormatMapping {
        fourcc: Fourcc::Xbgr8888,
        vk: vk::Format::R8G8B8A8_UNORM,
        wgpu: wgpu::TextureFormat::Rgba8Unorm,
        opaque: true,
    },
    FormatMapping {
        fourcc: Fourcc::Abgr2101010,
        vk: vk::Format::A2B10G10R10_UNORM_PACK32,
        wgpu: wgpu::TextureFormat::Rgb10a2Unorm,
        opaque: false,
    },
    FormatMapping {
        fourcc: Fourcc::Xbgr2101010,
        vk: vk::Format::A2B10G10R10_UNORM_PACK32,
        wgpu: wgpu::TextureFormat::Rgb10a2Unorm,
        opaque: true,
    },
];

/// The mapping of a DRM format, if limen knows it.
pub fn format_mapping(fourcc: Fourcc) -> Option<FormatMapping> {
    FORMATS.iter().copied().find(|f| f.fourcc == fourcc)
}

/// One importable modifier of a format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifierInfo {
    pub modifier: u64,
    /// Memory planes a buffer with this modifier has.
    pub planes: u32,
    /// The largest image Vulkan can import with it.
    pub max_extent: (u32, u32),
}

/// What the device can import.
#[derive(Debug, Clone)]
pub struct DmabufSupport {
    /// The render node's device number: the main device of the feedback.
    pub main_device: libc::dev_t,
    pub render_node: std::path::PathBuf,
    /// Per format, its importable modifiers (none: the format is left out).
    pub formats: Vec<(FormatMapping, Vec<ModifierInfo>)>,
}

impl DmabufSupport {
    /// Asks the device. `Err` says why dmabufs cannot be imported at all.
    pub fn query(gpu: &GpuDevice) -> Result<Self, String> {
        let drm = gpu
            .drm
            .ok_or("the Vulkan device names no DRM node (VK_EXT_physical_device_drm)")?;
        let (main_device, render_node) = drm
            .render_dev()
            .zip(drm.render_path())
            .ok_or("the Vulkan device has no DRM render node")?;
        // SAFETY: only queries are made through the hal device.
        let hal = unsafe { gpu.hal_device() };
        let enabled = hal.enabled_device_extensions();
        for needed in [
            ash::khr::external_memory_fd::NAME,
            ash::ext::external_memory_dma_buf::NAME,
            ash::ext::image_drm_format_modifier::NAME,
        ] {
            if !enabled.contains(&needed) {
                return Err(format!(
                    "the Vulkan device lacks {}",
                    needed.to_string_lossy()
                ));
            }
        }
        let instance = hal.shared_instance().raw_instance();
        let physical = hal.raw_physical_device();

        let formats: Vec<_> = FORMATS
            .iter()
            .map(|mapping| {
                // SAFETY: `physical` belongs to `instance`, and the
                // extensions whose structures are chained are supported.
                let modifiers = unsafe { importable_modifiers(instance, physical, mapping.vk) };
                (*mapping, modifiers)
            })
            .collect();
        if formats.iter().all(|(_, m)| m.is_empty()) {
            return Err("the Vulkan device can import no dmabuf format limen knows".into());
        }
        Ok(Self {
            main_device,
            render_node,
            formats,
        })
    }

    /// Every format and modifier pair, as the feedback's format table.
    pub fn feedback_formats(&self) -> Vec<Format> {
        self.formats
            .iter()
            .flat_map(|(mapping, modifiers)| {
                modifiers.iter().map(|m| Format {
                    code: mapping.fourcc,
                    modifier: Modifier::from(m.modifier),
                })
            })
            .collect()
    }

    /// What is known about `fourcc` with `modifier`, if it can be imported.
    pub fn lookup(&self, fourcc: Fourcc, modifier: u64) -> Option<(FormatMapping, ModifierInfo)> {
        self.formats
            .iter()
            .find(|(mapping, _)| mapping.fourcc == fourcc)
            .and_then(|(mapping, modifiers)| {
                modifiers
                    .iter()
                    .find(|m| m.modifier == modifier)
                    .map(|m| (*mapping, *m))
            })
    }
}

/// The modifiers of `format` that can be sampled and imported from a dmabuf.
///
/// # Safety
///
/// `physical` must belong to `instance`, and support
/// `VK_EXT_image_drm_format_modifier` and `VK_EXT_external_memory_dma_buf`.
unsafe fn importable_modifiers(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<ModifierInfo> {
    let mut count_list = vk::DrmFormatModifierPropertiesListEXT::default();
    {
        let mut properties = vk::FormatProperties2::default().push_next(&mut count_list);
        // SAFETY: as the caller promises; the list has no array yet, so the
        // driver only writes the count.
        unsafe {
            instance.get_physical_device_format_properties2(physical, format, &mut properties)
        };
    }
    let count = count_list.drm_format_modifier_count as usize;
    let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
    {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut entries);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: as above; the array has room for `count` entries.
        unsafe {
            instance.get_physical_device_format_properties2(physical, format, &mut properties)
        };
    }

    let wanted =
        vk::FormatFeatureFlags::SAMPLED_IMAGE | vk::FormatFeatureFlags::SAMPLED_IMAGE_FILTER_LINEAR;
    entries
        .iter()
        .filter(|e| e.drm_format_modifier_tiling_features.contains(wanted))
        .filter_map(|e| {
            let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                .drm_format_modifier(e.drm_format_modifier)
                .sharing_mode(vk::SharingMode::EXCLUSIVE);
            let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
                .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let info = vk::PhysicalDeviceImageFormatInfo2::default()
                .format(format)
                .ty(vk::ImageType::TYPE_2D)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .push_next(&mut external_info)
                .push_next(&mut modifier_info);
            let mut external = vk::ExternalImageFormatProperties::default();
            let extent = {
                let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external);
                // SAFETY: as the caller promises.
                unsafe {
                    instance.get_physical_device_image_format_properties2(
                        physical,
                        &info,
                        &mut properties,
                    )
                }
                .ok()?;
                properties.image_format_properties.max_extent
            };
            let importable = external
                .external_memory_properties
                .external_memory_features
                .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE);
            importable.then_some(ModifierInfo {
                modifier: e.drm_format_modifier,
                planes: e.drm_format_modifier_plane_count,
                max_extent: (extent.width, extent.height),
            })
        })
        .collect()
}

/// Why a dmabuf was not imported.
#[derive(Debug, thiserror::Error)]
pub enum DmabufError {
    #[error("format {0:?} with modifier {1:#x} cannot be imported")]
    Unsupported(Fourcc, u64),
    #[error("{0}x{1} is larger than the device can import ({2}x{3})")]
    TooLarge(u32, u32, u32, u32),
    #[error("the modifier has {expected} memory planes, the buffer {got}")]
    PlaneCount { expected: u32, got: usize },
    #[error("the planes are in different dmabufs (disjoint images are not supported)")]
    Disjoint,
    #[error("Vulkan: {0}")]
    Vulkan(vk::Result),
    #[error("no memory type of the image fits the dmabuf")]
    MemoryType,
    #[error("cannot duplicate the dmabuf fd: {0}")]
    Fd(std::io::Error),
    #[error("the dmabuf has {0} bytes, the image needs {1}")]
    TooSmall(u64, u64),
}

/// The size of a dmabuf (`lseek(SEEK_END)`), for checking it against what
/// an image of the client's layout needs before Vulkan imports it: a driver
/// that does not check would read (or, for capture targets, write) past
/// its end.
/// Drops a descriptor handed to a failed Vulkan import, unless the driver
/// closed it already. The spec says the import owns it only on success; a
/// driver that closes it on failure too (seen on the RTX 4060 with a
/// dmabuf smaller than its image) made the drop a second close, which
/// aborts a debug build and in a release build may close another
/// descriptor that took the number.
pub fn drop_unless_closed(fd: std::os::fd::OwnedFd) {
    if rustix::io::fcntl_getfd(&fd).is_err() {
        std::mem::forget(fd);
    }
}

pub fn dmabuf_size(fd: std::os::fd::BorrowedFd<'_>) -> std::io::Result<u64> {
    Ok(rustix::fs::seek(fd, rustix::fs::SeekFrom::End(0))?)
}

impl DmabufError {
    /// The client got the buffer's planes wrong (the protocol's `incomplete`).
    pub fn is_incomplete(&self) -> bool {
        matches!(self, Self::PlaneCount { .. })
    }
}

/// A client dmabuf as a wgpu texture.
#[derive(Debug)]
pub struct DmabufTexture {
    pub texture: wgpu::Texture,
    pub bind_group: wgpu::BindGroup,
    pub size: (u32, u32),
    pub opaque: bool,
    /// The client set `Y_INVERT`: the first row is the bottom one.
    pub y_inverted: bool,
    pub format: Fourcc,
    pub modifier: u64,
    /// The image wgpu owns, for the ownership barriers.
    image: vk::Image,
    /// An acquire barrier has been recorded for it (the frame's first
    /// acquires are forgotten again when the frame fails).
    acquired: AtomicBool,
    /// Counted in the GPU memory report as a client's memory.
    _accounting: super::accounting::ExternalToken,
}

impl DmabufTexture {
    /// Whether an acquire barrier has been recorded for it.
    pub(crate) fn was_acquired(&self) -> bool {
        self.acquired.load(Ordering::Relaxed)
    }

    /// The submission that held its first acquire was rejected (the frame
    /// failed, `render::errors`): the barrier never ran, so the next
    /// acquire is again the first.
    pub(crate) fn forget_acquire(&self) {
        self.acquired.store(false, Ordering::Relaxed);
    }
}

/// Imports dmabufs and keeps them per `wl_buffer`.
pub struct DmabufImporter {
    pub support: DmabufSupport,
    device: ash::Device,
    external_memory_fd: ash::khr::external_memory_fd::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    queue_family: u32,
    foreign_queue_family: u32,
    cache: Mutex<HashMap<WeakDmabuf, Arc<DmabufTexture>>>,
    /// Imports made so far (each a new `VkImage`).
    imports: AtomicU64,
}

impl std::fmt::Debug for DmabufImporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmabufImporter")
            .field("support", &self.support)
            .field("cached", &self.cached())
            .finish_non_exhaustive()
    }
}

/// Which way the ownership barriers go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// From the client's driver to limen, before sampling.
    Acquire,
    /// Back to the client's driver, after the frame.
    Release,
}

impl DmabufImporter {
    pub fn new(gpu: &GpuDevice, support: DmabufSupport) -> Self {
        // SAFETY: the function tables and handles taken here are used only
        // while `gpu` (owned by the same `Renderer`) lives.
        let hal = unsafe { gpu.hal_device() };
        let device = hal.raw_device().clone();
        let instance = hal.shared_instance().raw_instance();
        let external_memory_fd = ash::khr::external_memory_fd::Device::new(instance, &device);
        // SAFETY: the physical device belongs to the instance.
        let memory_properties =
            unsafe { instance.get_physical_device_memory_properties(hal.raw_physical_device()) };
        Self {
            support,
            device,
            external_memory_fd,
            memory_properties,
            queue_family: hal.queue_family_index(),
            foreign_queue_family: if gpu.foreign_queue_family {
                vk::QUEUE_FAMILY_FOREIGN_EXT
            } else {
                vk::QUEUE_FAMILY_EXTERNAL
            },
            cache: Mutex::new(HashMap::new()),
            imports: AtomicU64::new(0),
        }
    }

    /// How many dmabufs were imported so far; a buffer that is reused is
    /// counted once.
    pub fn imports(&self) -> u64 {
        self.imports.load(Ordering::Relaxed)
    }

    /// How many buffers are imported now.
    pub fn cached(&self) -> usize {
        self.cache.lock().unwrap().len()
    }

    /// The texture of `dmabuf`, importing it the first time.
    pub fn import(
        &self,
        gpu: &GpuDevice,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        dmabuf: &Dmabuf,
    ) -> Result<Arc<DmabufTexture>, DmabufError> {
        let key = dmabuf.weak();
        if let Some(texture) = self.cache.lock().unwrap().get(&key) {
            return Ok(Arc::clone(texture));
        }
        let texture = Arc::new(self.create(gpu, layout, sampler, dmabuf)?);
        self.imports.fetch_add(1, Ordering::Relaxed);
        let mut cache = self.cache.lock().unwrap();
        cache.retain(|weak, _| !weak.is_gone());
        cache.insert(key, Arc::clone(&texture));
        Ok(texture)
    }

    /// Drops the texture of a buffer the client destroyed. Surfaces that
    /// still show it keep their reference until they get a new buffer.
    pub fn forget(&self, dmabuf: &Dmabuf) {
        self.cache.lock().unwrap().remove(&dmabuf.weak());
    }

    fn create(
        &self,
        gpu: &GpuDevice,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        dmabuf: &Dmabuf,
    ) -> Result<DmabufTexture, DmabufError> {
        let format = dmabuf.format();
        let modifier = u64::from(format.modifier);
        let (mapping, info) = self
            .support
            .lookup(format.code, modifier)
            .ok_or(DmabufError::Unsupported(format.code, modifier))?;
        let (width, height) = (dmabuf.width(), dmabuf.height());
        // What Vulkan can import, and what wgpu takes as a texture: a
        // texture beyond wgpu's limit is invalid and makes every frame that
        // samples it fail.
        let wgpu_max = gpu.device.limits().max_texture_dimension_2d;
        let max = (
            info.max_extent.0.min(wgpu_max),
            info.max_extent.1.min(wgpu_max),
        );
        if width == 0 || height == 0 || width > max.0 || height > max.1 {
            return Err(DmabufError::TooLarge(width, height, max.0, max.1));
        }
        let planes = dmabuf.num_planes();
        if planes != info.planes as usize {
            return Err(DmabufError::PlaneCount {
                expected: info.planes,
                got: planes,
            });
        }
        // All planes must live in one dmabuf: the image gets one memory.
        let handles: Vec<_> = dmabuf.handles().collect();
        let first = rustix::fs::fstat(handles[0]).map_err(|e| DmabufError::Fd(e.into()))?;
        for handle in &handles[1..] {
            let stat = rustix::fs::fstat(handle).map_err(|e| DmabufError::Fd(e.into()))?;
            if (stat.st_dev, stat.st_ino) != (first.st_dev, first.st_ino) {
                return Err(DmabufError::Disjoint);
            }
        }
        let layouts: Vec<vk::SubresourceLayout> = dmabuf
            .offsets()
            .zip(dmabuf.strides())
            .map(|(offset, stride)| vk::SubresourceLayout {
                offset: u64::from(offset),
                size: 0,
                row_pitch: u64::from(stride),
                array_pitch: 0,
                depth_pitch: 0,
            })
            .collect();

        // SAFETY: every structure below is filled as the Vulkan spec asks
        // for an imported dmabuf image; the image is destroyed on every
        // error path before it is handed to wgpu, and the memory only owns
        // the duplicated fd once vkAllocateMemory succeeded.
        let (image, memory) = unsafe {
            let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(modifier)
                .plane_layouts(&layouts);
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let create = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(mapping.vk)
                .extent(vk::Extent3D {
                    width,
                    height,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut external)
                .push_next(&mut explicit);
            let image = self
                .device
                .create_image(&create, None)
                .map_err(DmabufError::Vulkan)?;
            match self.bind_memory(image, handles[0].as_fd()) {
                Ok(memory) => (image, memory),
                Err(err) => {
                    self.device.destroy_image(image, None);
                    return Err(err);
                }
            }
        };

        let size = wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        };
        let hal_descriptor = wgpu::hal::TextureDescriptor {
            label: Some("dmabuf surface"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: mapping.wgpu,
            usage: wgpu::TextureUses::RESOURCE,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: Vec::new(),
        };
        // SAFETY: the image was created from exactly this description
        // (2D, one level and layer, the format, sampled only, no
        // MUTABLE_FORMAT, so no view formats); wgpu-hal takes ownership of
        // the image and of its dedicated memory and frees both when wgpu
        // destroys the texture.
        let hal_texture = unsafe {
            gpu.hal_device().texture_from_raw(
                image,
                &hal_descriptor,
                None,
                hal_vk::TextureMemory::Dedicated(memory),
            )
        };
        // SAFETY: the texture was made on this device from `hal_descriptor`,
        // its memory holds the client's pixels (initialized), and its
        // initial state is declared as `RESOURCE`: limen's own barriers put
        // it in SHADER_READ_ONLY_OPTIMAL before every use by wgpu (see
        // `encode_barriers`), and wgpu only ever samples it.
        let texture = unsafe {
            gpu.device.create_texture_from_hal::<Vulkan>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("dmabuf surface"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: mapping.wgpu,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                wgpu::TextureUses::RESOURCE,
            )
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let bind_group = gpu.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("dmabuf surface"),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
            ],
        });
        tracing::debug!(
            format = ?format.code,
            modifier = format_args!("{modifier:#x}"),
            width,
            height,
            planes,
            "imported a dmabuf"
        );
        let accounting = gpu.external.add(super::accounting::External {
            kind: super::accounting::Kind::Surface,
            owner: "a client's dmabuf".into(),
            what: "dmabuf surface (imported)".into(),
            format: format!("{:?}", format.code),
            size: (width, height),
            bytes: super::accounting::image_bytes((width, height), 4),
            ours: false,
        });
        Ok(DmabufTexture {
            _accounting: accounting,
            texture,
            bind_group,
            size: (width, height),
            opaque: mapping.opaque,
            y_inverted: dmabuf.y_inverted(),
            format: format.code,
            modifier,
            image,
            acquired: AtomicBool::new(false),
        })
    }

    /// Imports `fd` as the dedicated memory of `image` and binds it.
    ///
    /// # Safety
    ///
    /// `image` must be an unbound image of this device created for dmabuf
    /// import, and `fd` the dmabuf it describes.
    unsafe fn bind_memory(
        &self,
        image: vk::Image,
        fd: std::os::fd::BorrowedFd<'_>,
    ) -> Result<vk::DeviceMemory, DmabufError> {
        // SAFETY: as the caller promises.
        let requirements = unsafe { self.device.get_image_memory_requirements(image) };
        let mut fd_properties = vk::MemoryFdPropertiesKHR::default();
        // SAFETY: `fd` is a valid dmabuf fd for the duration of the call.
        unsafe {
            self.external_memory_fd.get_memory_fd_properties(
                vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT,
                fd.as_raw_fd(),
                &mut fd_properties,
            )
        }
        .map_err(DmabufError::Vulkan)?;
        let types = requirements.memory_type_bits & fd_properties.memory_type_bits;
        let type_index = (0..self.memory_properties.memory_type_count)
            .find(|i| types & (1 << i) != 0)
            .ok_or(DmabufError::MemoryType)?;
        let real = dmabuf_size(fd).map_err(DmabufError::Fd)?;
        if real < requirements.size {
            return Err(DmabufError::TooSmall(real, requirements.size));
        }

        // Vulkan takes ownership of the fd only on success.
        let owned = fd.try_clone_to_owned().map_err(DmabufError::Fd)?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(owned.as_raw_fd());
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(type_index)
            .push_next(&mut import)
            .push_next(&mut dedicated);
        // SAFETY: the chain describes a dedicated import of `owned` for
        // `image`.
        let memory = match unsafe { self.device.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(err) => {
                drop_unless_closed(owned);
                return Err(DmabufError::Vulkan(err));
            }
        };
        // The memory owns the fd now.
        std::mem::forget(owned);
        // SAFETY: the memory was allocated for this image, at offset 0.
        if let Err(err) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: nothing uses the memory yet.
            unsafe { self.device.free_memory(memory, None) };
            return Err(DmabufError::Vulkan(err));
        }
        Ok(memory)
    }

    /// A command buffer with the ownership barriers of `textures`, to be
    /// submitted right before (acquire) or after (release) the frame that
    /// samples them, in the same `Queue::submit`.
    pub fn encode_barriers(
        &self,
        device: &wgpu::Device,
        textures: &[&DmabufTexture],
        direction: Ownership,
    ) -> wgpu::CommandBuffer {
        let barriers: Vec<vk::ImageMemoryBarrier<'_>> = textures
            .iter()
            .map(|texture| {
                let barrier = vk::ImageMemoryBarrier::default()
                    .image(texture.image)
                    .subresource_range(vk::ImageSubresourceRange {
                        aspect_mask: vk::ImageAspectFlags::COLOR,
                        base_mip_level: 0,
                        level_count: 1,
                        base_array_layer: 0,
                        layer_count: 1,
                    });
                match direction {
                    Ownership::Acquire => {
                        // `GENERAL` every time, also the first:
                        // what the producer's release to the foreign
                        // queue family leaves, as limen's own release does.
                        // A transition from `UNDEFINED` may discard the
                        // contents, which here are the client's frame.
                        texture.acquired.store(true, Ordering::Relaxed);
                        barrier
                            .src_queue_family_index(self.foreign_queue_family)
                            .dst_queue_family_index(self.queue_family)
                            .old_layout(vk::ImageLayout::GENERAL)
                            .new_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                            .src_access_mask(vk::AccessFlags::empty())
                            .dst_access_mask(vk::AccessFlags::SHADER_READ)
                    }
                    Ownership::Release => barrier
                        .src_queue_family_index(self.queue_family)
                        .dst_queue_family_index(self.foreign_queue_family)
                        .old_layout(vk::ImageLayout::SHADER_READ_ONLY_OPTIMAL)
                        .new_layout(vk::ImageLayout::GENERAL)
                        .src_access_mask(vk::AccessFlags::empty())
                        .dst_access_mask(vk::AccessFlags::empty()),
                }
            })
            .collect();
        let (src_stage, dst_stage) = match direction {
            Ownership::Acquire => (
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::FRAGMENT_SHADER,
            ),
            Ownership::Release => (
                vk::PipelineStageFlags::FRAGMENT_SHADER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            ),
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some(match direction {
                Ownership::Acquire => "dmabuf acquire",
                Ownership::Release => "dmabuf release",
            }),
        });
        // SAFETY: the encoder is used only through the raw API (wgpu does
        // not allow mixing); the barriers name images wgpu keeps alive while
        // the frame that references them runs, and their layouts are the
        // ones limen's previous barriers left (see the module docs).
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|hal| {
                let hal = hal.expect("the encoder is recording");
                self.device.cmd_pipeline_barrier(
                    hal.raw_handle(),
                    src_stage,
                    dst_stage,
                    vk::DependencyFlags::empty(),
                    &[],
                    &[],
                    &barriers,
                );
            });
        }
        encoder.finish()
    }
}
