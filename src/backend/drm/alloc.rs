//! Scan-out images: allocated by limen, rendered into by wgpu, shown by
//! KMS.
//!
//! The main path allocates with Vulkan: a `VkImage` with
//! `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` and a list of modifiers the
//! plane accepts (the driver picks one), bound to dedicated memory that can
//! be exported as a dmabuf (`VK_KHR_external_memory_fd`). Its modifier and
//! plane layout are read back, the memory is exported as a dmabuf fd, and
//! the image is handed to wgpu with `hal::vulkan::Device::texture_from_raw`
//! and `wgpu::Device::create_texture_from_hal`. KMS gets the dmabuf as a
//! framebuffer (`kms.rs`).
//!
//! The fallback allocates with GBM on the card (`GBM_BO_USE_SCANOUT`, the
//! plane's modifiers) and imports the dmabuf into Vulkan with
//! `hal::vulkan::Device::texture_from_dmabuf_fd` (one memory plane only).
//!
//! wgpu treats both as ordinary textures. Their usage is fixed:
//! `RENDER_ATTACHMENT | COPY_SRC` (the present pass, and reading frames
//! back).

use std::os::fd::{AsFd, OwnedFd};

use anyhow::Context;
use ash::vk;
use drm_fourcc::DrmFourcc;
use smithay::reexports::gbm;
use wgpu::hal::api::Vulkan;

use super::{
    formats::{MOD_INVALID, MOD_LINEAR, ScanoutFormat, modifier_name},
    gpu::VulkanCtx,
};

/// The usage of every scan-out image.
pub const SCANOUT_USAGE: wgpu::TextureUsages =
    wgpu::TextureUsages::RENDER_ATTACHMENT.union(wgpu::TextureUsages::COPY_SRC);
const SCANOUT_HAL_USAGE: wgpu::TextureUses =
    wgpu::TextureUses::COLOR_TARGET.union(wgpu::TextureUses::COPY_SRC);
const SCANOUT_VK_USAGE: vk::ImageUsageFlags = vk::ImageUsageFlags::from_raw(
    vk::ImageUsageFlags::COLOR_ATTACHMENT.as_raw() | vk::ImageUsageFlags::TRANSFER_SRC.as_raw(),
);

/// One memory plane of a dmabuf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmabufPlane {
    pub offset: u32,
    pub stride: u32,
}

/// A dmabuf: one fd for all memory planes (both allocators give one).
#[derive(Debug)]
pub struct Dmabuf {
    pub fd: OwnedFd,
    pub size: (u32, u32),
    pub fourcc: DrmFourcc,
    pub modifier: u64,
    pub planes: Vec<DmabufPlane>,
}

impl Dmabuf {
    pub fn try_clone(&self) -> std::io::Result<Self> {
        Ok(Self {
            fd: self.fd.try_clone()?,
            size: self.size,
            fourcc: self.fourcc,
            modifier: self.modifier,
            planes: self.planes.clone(),
        })
    }
}

/// Who allocated a scan-out image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allocator {
    Vulkan,
    Gbm,
}

impl std::str::FromStr for Allocator {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "vulkan" => Ok(Self::Vulkan),
            "gbm" => Ok(Self::Gbm),
            other => Err(format!(
                "unknown allocator {other:?} (expected vulkan or gbm)"
            )),
        }
    }
}

/// An image that wgpu renders into and KMS can scan out.
pub struct ScanoutImage {
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    pub dmabuf: Dmabuf,
    pub format: ScanoutFormat,
    pub allocator: Allocator,
    /// Keeps a GBM buffer (and its GEM handle on the card) alive.
    pub gbm: Option<gbm::BufferObject<()>>,
    /// The `VkImage` (owned by wgpu-hal), for ownership barriers.
    pub raw: vk::Image,
    /// The memory it takes (Vulkan's requirement; for GBM, its planes'
    /// strides by its height), for the GPU memory report.
    pub allocation_bytes: u64,
}

/// Which way a scan-out image's ownership moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ownership {
    /// From KMS (the foreign queue family, `GENERAL`) to wgpu's queue,
    /// `COLOR_ATTACHMENT_OPTIMAL`: before a frame draws into it.
    Acquire,
    /// Back to KMS after the frame (and its cursor) were drawn.
    Release,
}

/// A command buffer with the ownership barriers of `images`.
///
/// wgpu tracks scan-out images as render targets and never moves them out
/// of `COLOR_ATTACHMENT_OPTIMAL` (they are only drawn into, read back only
/// in tests and for a screenshot at exit). Between frames KMS owns them:
/// limen releases each image to the foreign queue family in `GENERAL`
/// after the frame that drew it, in the same submission, and acquires it
/// back before the next frame that draws into it, so wgpu finds it as it
/// left it. As for client dmabufs (`render::dmabuf`), the barriers are
/// recorded on an encoder of their own.
pub fn ownership_barriers(
    ctx: &VulkanCtx,
    device: &wgpu::Device,
    images: &[vk::Image],
    direction: Ownership,
) -> wgpu::CommandBuffer {
    let range = vk::ImageSubresourceRange {
        aspect_mask: vk::ImageAspectFlags::COLOR,
        base_mip_level: 0,
        level_count: 1,
        base_array_layer: 0,
        layer_count: 1,
    };
    let barriers: Vec<vk::ImageMemoryBarrier<'_>> = images
        .iter()
        .map(|&image| {
            let barrier = vk::ImageMemoryBarrier::default()
                .image(image)
                .subresource_range(range);
            match direction {
                Ownership::Acquire => barrier
                    .src_queue_family_index(ctx.foreign_family)
                    .dst_queue_family_index(ctx.queue_family)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_READ
                            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    ),
                Ownership::Release => barrier
                    .src_queue_family_index(ctx.queue_family)
                    .dst_queue_family_index(ctx.foreign_family)
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty()),
            }
        })
        .collect();
    let (src_stage, dst_stage) = match direction {
        Ownership::Acquire => (
            vk::PipelineStageFlags::TOP_OF_PIPE,
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
        ),
        Ownership::Release => (
            vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            vk::PipelineStageFlags::BOTTOM_OF_PIPE,
        ),
    };
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some(match direction {
            Ownership::Acquire => "scan-out acquire",
            Ownership::Release => "scan-out release",
        }),
    });
    // SAFETY: the encoder is used only through the raw API; the images are
    // kept alive by their wgpu textures, and their layouts are the ones the
    // previous barrier (or wgpu's render pass) left.
    unsafe {
        encoder.as_hal_mut::<Vulkan, _, _>(|hal| {
            let hal = hal.expect("the encoder is recording");
            ctx.device.cmd_pipeline_barrier(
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

/// The `VkImage` behind a wgpu texture.
fn raw_image(texture: &wgpu::Texture) -> vk::Image {
    // SAFETY: the handle is only stored; the texture keeps it alive.
    unsafe { texture.as_hal::<Vulkan>().map(|t| t.raw_handle()) }.unwrap_or_default()
}

impl std::fmt::Debug for ScanoutImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScanoutImage")
            .field("dmabuf", &self.dmabuf)
            .field("format", &self.format.fourcc)
            .field("allocator", &self.allocator)
            .finish_non_exhaustive()
    }
}

/// What the Vulkan driver can do with one modifier of a format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModifierSupport {
    pub modifier: u64,
    pub memory_planes: u32,
    pub features: vk::FormatFeatureFlags,
    /// Renderable and exportable as a dmabuf at the asked size, with the
    /// scan-out usage.
    pub exportable: bool,
    /// Importable from a dmabuf with the scan-out usage.
    pub importable: bool,
}

impl VulkanCtx {
    /// Every modifier the driver lists for `format`, with what it supports.
    pub fn modifier_support(&self, format: vk::Format, size: (u32, u32)) -> Vec<ModifierSupport> {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default();
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: plain queries; the arrays are sized by the first call.
        unsafe {
            self.instance
                .get_physical_device_format_properties2(self.physical, format, &mut props)
        };
        let count = list.drm_format_modifier_count as usize;
        if count == 0 {
            return Vec::new();
        }
        let mut entries = vec![vk::DrmFormatModifierPropertiesEXT::default(); count];
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut entries);
        let mut props = vk::FormatProperties2::default().push_next(&mut list);
        unsafe {
            self.instance
                .get_physical_device_format_properties2(self.physical, format, &mut props)
        };
        let count = list.drm_format_modifier_count as usize;
        entries.truncate(count);
        entries
            .iter()
            .map(|e| {
                let renderable = e.drm_format_modifier_tiling_features.contains(
                    vk::FormatFeatureFlags::COLOR_ATTACHMENT | vk::FormatFeatureFlags::TRANSFER_SRC,
                );
                let ext = |feature| {
                    renderable
                        && self
                            .external_features(format, e.drm_format_modifier, size)
                            .is_some_and(|f| f.contains(feature))
                };
                ModifierSupport {
                    modifier: e.drm_format_modifier,
                    memory_planes: e.drm_format_modifier_plane_count,
                    features: e.drm_format_modifier_tiling_features,
                    exportable: ext(vk::ExternalMemoryFeatureFlags::EXPORTABLE),
                    importable: ext(vk::ExternalMemoryFeatureFlags::IMPORTABLE),
                }
            })
            .collect()
    }

    /// Modifiers of `format` that limen can render into and export at
    /// `size`.
    pub fn exportable_modifiers(&self, format: &ScanoutFormat, size: (u32, u32)) -> Vec<u64> {
        self.modifier_support(format.vk, size)
            .into_iter()
            .filter(|m| m.exportable)
            .map(|m| m.modifier)
            .collect()
    }

    /// The external-memory features of a dmabuf image of this format,
    /// modifier and size with the scan-out usage; `None` if such an image
    /// cannot exist.
    fn external_features(
        &self,
        format: vk::Format,
        modifier: u64,
        size: (u32, u32),
    ) -> Option<vk::ExternalMemoryFeatureFlags> {
        let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
            .drm_format_modifier(modifier)
            .sharing_mode(vk::SharingMode::EXCLUSIVE);
        let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
        let info = vk::PhysicalDeviceImageFormatInfo2::default()
            .format(format)
            .ty(vk::ImageType::TYPE_2D)
            .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
            .usage(SCANOUT_VK_USAGE)
            .push_next(&mut modifier_info)
            .push_next(&mut external_info);
        let mut external_props = vk::ExternalImageFormatProperties::default();
        let mut props = vk::ImageFormatProperties2::default().push_next(&mut external_props);
        // SAFETY: plain query.
        let result = unsafe {
            self.instance.get_physical_device_image_format_properties2(
                self.physical,
                &info,
                &mut props,
            )
        };
        result.ok()?;
        let max = props.image_format_properties.max_extent;
        if size.0 > max.width || size.1 > max.height {
            return None;
        }
        Some(
            external_props
                .external_memory_properties
                .external_memory_features,
        )
    }

    fn memory_type(&self, bits: u32, preferred: vk::MemoryPropertyFlags) -> Option<u32> {
        // SAFETY: plain query.
        let props = unsafe {
            self.instance
                .get_physical_device_memory_properties(self.physical)
        };
        let types = &props.memory_types[..props.memory_type_count as usize];
        let allowed = |i: usize| bits & (1 << i) != 0;
        types
            .iter()
            .enumerate()
            .find(|(i, t)| allowed(*i) && t.property_flags.contains(preferred))
            .or_else(|| types.iter().enumerate().find(|(i, _)| allowed(*i)))
            .map(|(i, _)| i as u32)
    }
}

fn wgpu_descriptor(
    size: (u32, u32),
    format: wgpu::TextureFormat,
) -> wgpu::TextureDescriptor<'static> {
    wgpu::TextureDescriptor {
        label: Some("scan-out"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage: SCANOUT_USAGE,
        view_formats: &[],
    }
}

fn hal_descriptor(
    size: (u32, u32),
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUses,
) -> wgpu::hal::TextureDescriptor<'static> {
    wgpu::hal::TextureDescriptor {
        label: Some("scan-out"),
        size: wgpu::Extent3d {
            width: size.0,
            height: size.1,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format,
        usage,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    }
}

/// Allocates a scan-out image with Vulkan. `modifiers` must be non-empty
/// and supported (see [`VulkanCtx::exportable_modifiers`]); the driver
/// picks one.
pub fn allocate_vulkan(
    ctx: &VulkanCtx,
    size: (u32, u32),
    format: &ScanoutFormat,
    modifiers: &[u64],
) -> anyhow::Result<ScanoutImage> {
    anyhow::ensure!(!modifiers.is_empty(), "no modifier to allocate with");
    let device = &ctx.device;
    let mut modifier_list =
        vk::ImageDrmFormatModifierListCreateInfoEXT::default().drm_format_modifiers(modifiers);
    let mut external = vk::ExternalMemoryImageCreateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let info = vk::ImageCreateInfo::default()
        .image_type(vk::ImageType::TYPE_2D)
        .format(format.vk)
        .extent(vk::Extent3D {
            width: size.0,
            height: size.1,
            depth: 1,
        })
        .mip_levels(1)
        .array_layers(1)
        .samples(vk::SampleCountFlags::TYPE_1)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(SCANOUT_VK_USAGE)
        .sharing_mode(vk::SharingMode::EXCLUSIVE)
        .initial_layout(vk::ImageLayout::UNDEFINED)
        .push_next(&mut external)
        .push_next(&mut modifier_list);
    // SAFETY: valid create info; the image is destroyed on every error path
    // below or handed to wgpu-hal, which destroys it.
    let image = unsafe { device.create_image(&info, None) }.context("vkCreateImage")?;
    let destroy_image = || unsafe { device.destroy_image(image, None) };

    let requirements = unsafe { device.get_image_memory_requirements(image) };
    let Some(memory_type) = ctx.memory_type(
        requirements.memory_type_bits,
        vk::MemoryPropertyFlags::DEVICE_LOCAL,
    ) else {
        destroy_image();
        anyhow::bail!("no memory type for the scan-out image");
    };
    let mut export = vk::ExportMemoryAllocateInfo::default()
        .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
    let alloc = vk::MemoryAllocateInfo::default()
        .allocation_size(requirements.size)
        .memory_type_index(memory_type)
        .push_next(&mut export)
        .push_next(&mut dedicated);
    let memory = match unsafe { device.allocate_memory(&alloc, None) } {
        Ok(m) => m,
        Err(e) => {
            destroy_image();
            // The Vulkan result stays in the chain: an out-of-memory one is
            // tried again after freeing (`oom`).
            return Err(anyhow::Error::new(e).context("vkAllocateMemory for the scan-out image"));
        }
    };
    let cleanup = || unsafe {
        device.destroy_image(image, None);
        device.free_memory(memory, None);
    };
    if let Err(e) = unsafe { device.bind_image_memory(image, memory, 0) } {
        cleanup();
        anyhow::bail!("vkBindImageMemory: {e}");
    }

    // Which modifier the driver picked, and the plane layout.
    let mut modifier_props = vk::ImageDrmFormatModifierPropertiesEXT::default();
    if let Err(e) = unsafe {
        ctx.modifiers
            .get_image_drm_format_modifier_properties(image, &mut modifier_props)
    } {
        cleanup();
        anyhow::bail!("vkGetImageDrmFormatModifierPropertiesEXT: {e}");
    }
    let modifier = modifier_props.drm_format_modifier;
    let memory_planes = ctx
        .modifier_support(format.vk, size)
        .iter()
        .find(|m| m.modifier == modifier)
        .map(|m| m.memory_planes)
        .unwrap_or(1);
    let plane_aspects = [
        vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
        vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
    ];
    if memory_planes as usize > plane_aspects.len() {
        cleanup();
        anyhow::bail!("modifier {modifier:#x} has {memory_planes} memory planes");
    }
    let planes: Vec<DmabufPlane> = plane_aspects[..memory_planes as usize]
        .iter()
        .map(|&aspect| {
            let layout = unsafe {
                device.get_image_subresource_layout(
                    image,
                    vk::ImageSubresource {
                        aspect_mask: aspect,
                        mip_level: 0,
                        array_layer: 0,
                    },
                )
            };
            DmabufPlane {
                offset: layout.offset as u32,
                stride: layout.row_pitch as u32,
            }
        })
        .collect();

    let fd_info = vk::MemoryGetFdInfoKHR::default()
        .memory(memory)
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let fd = match unsafe { ctx.memory_fd.get_memory_fd(&fd_info) } {
        Ok(fd) => fd,
        Err(e) => {
            cleanup();
            anyhow::bail!("vkGetMemoryFdKHR (dmabuf export): {e}");
        }
    };
    // SAFETY: vkGetMemoryFdKHR returns a new fd that we own.
    let fd = unsafe { <OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };

    // Hand the image to wgpu: wgpu-hal owns image and memory from here on
    // and frees them when the texture is dropped and the GPU is done.
    let wgpu_device = ctx.wgpu_device();
    let hal_texture = {
        // SAFETY: the guard lives for this block only.
        let hal = unsafe { wgpu_device.as_hal::<Vulkan>() }.context("not a Vulkan device")?;
        // SAFETY: the image was created as the descriptor says (same format,
        // size, usage, no view formats), memory is bound and dedicated.
        unsafe {
            hal.texture_from_raw(
                image,
                &hal_descriptor(size, format.wgpu, SCANOUT_HAL_USAGE),
                None,
                wgpu::hal::vulkan::TextureMemory::Dedicated(memory),
            )
        }
    };
    // SAFETY: created from this device; contents undefined, so the first
    // barrier comes from UNDEFINED.
    let texture = unsafe {
        wgpu_device.create_texture_from_hal::<Vulkan>(
            hal_texture,
            &wgpu_descriptor(size, format.wgpu),
            wgpu::TextureUses::UNINITIALIZED,
        )
    };
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    tracing::debug!(
        modifier = %modifier_name(modifier),
        ?planes,
        "allocated a scan-out image with Vulkan"
    );
    Ok(ScanoutImage {
        texture,
        view,
        dmabuf: Dmabuf {
            fd,
            size,
            fourcc: format.fourcc,
            modifier,
            planes,
        },
        format: *format,
        allocator: Allocator::Vulkan,
        gbm: None,
        raw: image,
        allocation_bytes: requirements.size,
    })
}

/// What a dmabuf's planes take: each plane's stride by the height, from
/// its offset (the last plane's end; an estimate where the driver pads).
fn dmabuf_bytes(dmabuf: &Dmabuf) -> u64 {
    dmabuf
        .planes
        .iter()
        .map(|p| u64::from(p.offset) + u64::from(p.stride) * u64::from(dmabuf.size.1))
        .max()
        .unwrap_or(0)
}

/// Imports a single-plane dmabuf as a wgpu texture. `initial` is the state
/// wgpu assumes the image is in: `UNINITIALIZED` for a render target whose
/// contents do not matter, `COPY_SRC` to read existing contents without a
/// layout transition.
pub fn import_dmabuf(
    device: &wgpu::Device,
    dmabuf: &Dmabuf,
    format: wgpu::TextureFormat,
    usage: wgpu::TextureUsages,
    initial: wgpu::TextureUses,
) -> anyhow::Result<wgpu::Texture> {
    anyhow::ensure!(
        dmabuf.planes.len() == 1,
        "wgpu-hal imports single-plane dmabufs only; this one has {} planes",
        dmabuf.planes.len()
    );
    anyhow::ensure!(
        dmabuf.modifier != MOD_INVALID,
        "a dmabuf with an implicit modifier cannot be imported into Vulkan"
    );
    let fd = dmabuf.fd.try_clone().context("duplicating the dmabuf fd")?;
    let mut hal_usage = wgpu::TextureUses::empty();
    if usage.contains(wgpu::TextureUsages::RENDER_ATTACHMENT) {
        hal_usage |= wgpu::TextureUses::COLOR_TARGET;
    }
    if usage.contains(wgpu::TextureUsages::COPY_SRC) {
        hal_usage |= wgpu::TextureUses::COPY_SRC;
    }
    if usage.contains(wgpu::TextureUsages::COPY_DST) {
        hal_usage |= wgpu::TextureUses::COPY_DST;
    }
    if usage.contains(wgpu::TextureUsages::TEXTURE_BINDING) {
        hal_usage |= wgpu::TextureUses::RESOURCE;
    }
    let hal_texture = {
        // SAFETY: the guard lives for this block only.
        let hal = unsafe { device.as_hal::<Vulkan>() }.context("not a Vulkan device")?;
        // SAFETY: the fd is a dmabuf of this size and layout.
        unsafe {
            hal.texture_from_dmabuf_fd(
                fd,
                &hal_descriptor(dmabuf.size, format, hal_usage),
                dmabuf.modifier,
                u64::from(dmabuf.planes[0].stride),
                u64::from(dmabuf.planes[0].offset),
            )
        }
        .context("importing the dmabuf into Vulkan")?
    };
    let desc = wgpu::TextureDescriptor {
        usage,
        ..wgpu_descriptor(dmabuf.size, format)
    };
    // SAFETY: created from this device as `desc` says.
    Ok(unsafe { device.create_texture_from_hal::<Vulkan>(hal_texture, &desc, initial) })
}

/// Allocates a scan-out image with GBM and imports it into Vulkan.
/// `modifiers` are the plane's (with `MOD_INVALID` meaning an implicit
/// modifier: the buffer is then made linear, the only layout Vulkan can
/// import without knowing it).
pub fn allocate_gbm<T: AsFd>(
    gbm_device: &gbm::Device<T>,
    wgpu_device: &wgpu::Device,
    size: (u32, u32),
    format: &ScanoutFormat,
    modifiers: &[u64],
) -> anyhow::Result<ScanoutImage> {
    let explicit: Vec<u64> = modifiers
        .iter()
        .copied()
        .filter(|m| *m != MOD_INVALID)
        .collect();
    let bo = if explicit.is_empty() {
        gbm_device.create_buffer_object::<()>(
            size.0,
            size.1,
            format.fourcc,
            gbm::BufferObjectFlags::SCANOUT
                | gbm::BufferObjectFlags::RENDERING
                | gbm::BufferObjectFlags::LINEAR,
        )
    } else {
        gbm_device.create_buffer_object_with_modifiers2::<()>(
            size.0,
            size.1,
            format.fourcc,
            explicit.iter().map(|&m| gbm::Modifier::from(m)),
            gbm::BufferObjectFlags::SCANOUT | gbm::BufferObjectFlags::RENDERING,
        )
    }
    .context("gbm_bo_create")?;
    let modifier = match u64::from(bo.modifier()) {
        MOD_INVALID if explicit.is_empty() => MOD_LINEAR,
        m => m,
    };
    let plane_count = bo.plane_count();
    let planes: Vec<DmabufPlane> = (0..plane_count as i32)
        .map(|p| DmabufPlane {
            offset: bo.offset(p),
            stride: bo.stride_for_plane(p),
        })
        .collect();
    let fd = bo.fd().context("exporting the GBM buffer as a dmabuf")?;
    let dmabuf = Dmabuf {
        fd,
        size,
        fourcc: format.fourcc,
        modifier,
        planes,
    };
    let texture = import_dmabuf(
        wgpu_device,
        &dmabuf,
        format.wgpu,
        SCANOUT_USAGE,
        wgpu::TextureUses::UNINITIALIZED,
    )?;
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    tracing::debug!(
        modifier = %modifier_name(modifier),
        planes = ?dmabuf.planes,
        "allocated a scan-out image with GBM"
    );
    let allocation_bytes = dmabuf_bytes(&dmabuf);
    Ok(ScanoutImage {
        raw: raw_image(&texture),
        texture,
        view,
        dmabuf,
        format: *format,
        allocator: Allocator::Gbm,
        gbm: Some(bo),
        allocation_bytes,
    })
}
