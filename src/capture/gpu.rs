//! The GPU side of capture: client buffers as render targets, the
//! conversion pass, and copies that finish without blocking the loop.
//!
//! A capture converts a working image (linear light, `Rgba16Float`: the
//! output's last frame, or a window drawn alone) into the client's buffer
//! with the present pass, the same pass and pipeline that make the output's
//! own image, so a capture is what the output shows:
//!
//! - **dmabuf**: the client's buffer is imported as a `VkImage` with the
//!   client's modifier and plane layout, usable as a colour attachment, and
//!   the present pass draws straight into it: no copy at all. For 8-bit
//!   formats the image is created with `MUTABLE_FORMAT` and drawn through an
//!   `*_SRGB` view where the device allows it for the modifier, so the
//!   hardware encodes exactly as it does for the headless output (whose
//!   format is `Rgba8UnormSrgb`); otherwise the shader encodes (within 2 of
//!   8 bits). Ownership moves from `VK_QUEUE_FAMILY_FOREIGN_EXT` before the
//!   pass and back after it, in the same submission, as for scan-out images.
//!   Imports are kept per buffer until the buffer is destroyed.
//! - **shm**: the pass draws into a staging texture in the buffer's byte
//!   order (`Bgra8UnormSrgb`), which is copied into a mappable buffer, and
//!   from there into the client's memory: one readback.
//!
//! Every capture is its own submission. Its completion is noticed by
//! polling the device without waiting (`PollType::Poll`, from a 1 ms timer
//! while anything is in flight): `on_submitted_work_done` for dmabufs (so
//! `ready` is sent only once the GPU has written the buffer: no implicit
//! fences are needed, which NVIDIA does not provide), the buffer mapping for
//! shm. A capture the GPU has not finished within [`DEADLINE`] fails.
//!
//! On a device other threads use too (tests share one), the raw Vulkan
//! calls here are safe without a lock: the importer creates, binds and
//! destroys only its own images and memory, and records barriers into
//! encoders wgpu hands out one at a time. Submissions go through
//! `GpuDevice::submit` (see `render::device`).

use std::{
    collections::HashMap,
    os::fd::{AsFd, AsRawFd},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use ash::vk;
use smithay::{
    backend::allocator::{
        Buffer as _, Fourcc,
        dmabuf::{Dmabuf, WeakDmabuf},
    },
    reexports::wayland_server::protocol::{wl_buffer::WlBuffer, wl_shm},
    wayland::shm,
};
use wgpu::hal::{api::Vulkan, vulkan as hal_vk};

use crate::render::{GpuDevice, OutputEncoding, Renderer, frame::LastFrame};

/// How long the GPU may take for one capture.
pub const DEADLINE: Duration = Duration::from_secs(2);

/// A DRM format captures can be written in, and what it is in Vulkan and wgpu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetFormat {
    pub fourcc: Fourcc,
    pub vk: vk::Format,
    pub wgpu: wgpu::TextureFormat,
    /// The `*_SRGB` variant, to draw through when the device allows.
    pub srgb: Option<(vk::Format, wgpu::TextureFormat)>,
    /// The memory holds blue where the Vulkan format says red (DRM
    /// `XRGB2101010` drawn as `A2B10G10R10`): the shader swaps them.
    pub swap_rb: bool,
}

const BGRA_SRGB: Option<(vk::Format, wgpu::TextureFormat)> = Some((
    vk::Format::B8G8R8A8_SRGB,
    wgpu::TextureFormat::Bgra8UnormSrgb,
));
const RGBA_SRGB: Option<(vk::Format, wgpu::TextureFormat)> = Some((
    vk::Format::R8G8B8A8_SRGB,
    wgpu::TextureFormat::Rgba8UnormSrgb,
));

/// Every dmabuf format a capture can be written in, if the device can.
/// Alpha is always one: a capture is opaque (see `crate::capture`).
pub const TARGET_FORMATS: &[TargetFormat] = &[
    TargetFormat {
        fourcc: Fourcc::Xrgb8888,
        vk: vk::Format::B8G8R8A8_UNORM,
        wgpu: wgpu::TextureFormat::Bgra8Unorm,
        srgb: BGRA_SRGB,
        swap_rb: false,
    },
    TargetFormat {
        fourcc: Fourcc::Argb8888,
        vk: vk::Format::B8G8R8A8_UNORM,
        wgpu: wgpu::TextureFormat::Bgra8Unorm,
        srgb: BGRA_SRGB,
        swap_rb: false,
    },
    TargetFormat {
        fourcc: Fourcc::Xbgr8888,
        vk: vk::Format::R8G8B8A8_UNORM,
        wgpu: wgpu::TextureFormat::Rgba8Unorm,
        srgb: RGBA_SRGB,
        swap_rb: false,
    },
    TargetFormat {
        fourcc: Fourcc::Abgr8888,
        vk: vk::Format::R8G8B8A8_UNORM,
        wgpu: wgpu::TextureFormat::Rgba8Unorm,
        srgb: RGBA_SRGB,
        swap_rb: false,
    },
    TargetFormat {
        fourcc: Fourcc::Xbgr2101010,
        vk: vk::Format::A2B10G10R10_UNORM_PACK32,
        wgpu: wgpu::TextureFormat::Rgb10a2Unorm,
        srgb: None,
        swap_rb: false,
    },
    TargetFormat {
        fourcc: Fourcc::Abgr2101010,
        vk: vk::Format::A2B10G10R10_UNORM_PACK32,
        wgpu: wgpu::TextureFormat::Rgb10a2Unorm,
        srgb: None,
        swap_rb: false,
    },
    TargetFormat {
        fourcc: Fourcc::Xrgb2101010,
        vk: vk::Format::A2B10G10R10_UNORM_PACK32,
        wgpu: wgpu::TextureFormat::Rgb10a2Unorm,
        srgb: None,
        swap_rb: true,
    },
    TargetFormat {
        fourcc: Fourcc::Argb2101010,
        vk: vk::Format::A2B10G10R10_UNORM_PACK32,
        wgpu: wgpu::TextureFormat::Rgb10a2Unorm,
        srgb: None,
        swap_rb: true,
    },
];

/// The wl_shm formats captures are written in: both are bytes B, G, R, A
/// (or X), the byte order of `Bgra8UnormSrgb`.
pub const SHM_FORMATS: &[wl_shm::Format] = &[wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888];

const SHM_STAGING: wgpu::TextureFormat = wgpu::TextureFormat::Bgra8UnormSrgb;

/// One modifier a capture can be drawn into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetModifier {
    pub modifier: u64,
    pub planes: u32,
    pub max_extent: (u32, u32),
    /// An `*_SRGB` view can be drawn through.
    pub srgb: bool,
}

/// What dmabufs the device can draw captures into.
#[derive(Debug, Clone)]
pub struct TargetSupport {
    /// The render node's device number: what `dmabuf_device` names.
    pub device: libc::dev_t,
    pub formats: Vec<(TargetFormat, Vec<TargetModifier>)>,
}

impl TargetSupport {
    /// Asks the device; `None` when it cannot share dmabufs at all (no DRM
    /// node, lavapipe) or dmabufs are off.
    pub fn query(renderer: &Renderer) -> Option<Self> {
        let importer = renderer.dmabuf.as_ref()?;
        let gpu = &renderer.gpu;
        // SAFETY: only queries are made through the hal device.
        let hal = unsafe { gpu.hal_device() };
        let instance = hal.shared_instance().raw_instance();
        let physical = hal.raw_physical_device();
        let formats: Vec<_> = TARGET_FORMATS
            .iter()
            .map(|format| {
                // SAFETY: the importer exists, so the device has the
                // modifier and dma-buf extensions the queries chain.
                let modifiers = unsafe { renderable_modifiers(instance, physical, format) };
                (*format, modifiers)
            })
            .filter(|(_, m)| !m.is_empty())
            .collect();
        if formats.is_empty() {
            return None;
        }
        Some(Self {
            device: importer.support.main_device,
            formats,
        })
    }

    pub fn lookup(&self, fourcc: Fourcc, modifier: u64) -> Option<(TargetFormat, TargetModifier)> {
        self.formats
            .iter()
            .find(|(f, _)| f.fourcc == fourcc)
            .and_then(|(f, ms)| ms.iter().find(|m| m.modifier == modifier).map(|m| (*f, *m)))
    }
}

/// The modifiers of `format` that can be imported from a dmabuf and drawn
/// into.
///
/// # Safety
///
/// `physical` must belong to `instance` and support
/// `VK_EXT_image_drm_format_modifier` and `VK_EXT_external_memory_dma_buf`.
unsafe fn renderable_modifiers(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: &TargetFormat,
) -> Vec<TargetModifier> {
    // SAFETY: as the caller promises.
    let entries = unsafe { modifier_properties(instance, physical, format.vk) };
    let srgb_entries = format
        .srgb
        // SAFETY: as above.
        .map(|(vk_srgb, _)| unsafe { modifier_properties(instance, physical, vk_srgb) })
        .unwrap_or_default();
    let wanted = vk::FormatFeatureFlags::COLOR_ATTACHMENT;
    entries
        .iter()
        .filter(|e| e.drm_format_modifier_tiling_features.contains(wanted))
        .filter_map(|e| {
            let modifier = e.drm_format_modifier;
            // SAFETY: as the caller promises.
            let max_extent =
                unsafe { import_extent(instance, physical, format.vk, modifier, None) }?;
            let srgb = format.srgb.is_some_and(|(vk_srgb, _)| {
                let renders = srgb_entries.iter().any(|s| {
                    s.drm_format_modifier == modifier
                        && s.drm_format_modifier_tiling_features.contains(wanted)
                });
                // SAFETY: as above.
                renders
                    && unsafe {
                        import_extent(
                            instance,
                            physical,
                            format.vk,
                            modifier,
                            Some(&[format.vk, vk_srgb]),
                        )
                    }
                    .is_some()
            });
            Some(TargetModifier {
                modifier,
                planes: e.drm_format_modifier_plane_count,
                max_extent,
                srgb,
            })
        })
        .collect()
}

/// # Safety
///
/// As [`renderable_modifiers`].
unsafe fn modifier_properties(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
) -> Vec<vk::DrmFormatModifierPropertiesEXT> {
    let mut count_list = vk::DrmFormatModifierPropertiesListEXT::default();
    {
        let mut properties = vk::FormatProperties2::default().push_next(&mut count_list);
        // SAFETY: as the caller promises; no array yet, only the count.
        unsafe {
            instance.get_physical_device_format_properties2(physical, format, &mut properties)
        };
    }
    let mut entries = vec![
        vk::DrmFormatModifierPropertiesEXT::default();
        count_list.drm_format_modifier_count as usize
    ];
    {
        let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
            .drm_format_modifier_properties(&mut entries);
        let mut properties = vk::FormatProperties2::default().push_next(&mut list);
        // SAFETY: as above; the array has room for every entry.
        unsafe {
            instance.get_physical_device_format_properties2(physical, format, &mut properties)
        };
    }
    entries
}

/// The largest image of `format` with `modifier`, usable as a colour
/// attachment, that can be imported from a dmabuf; with `view_formats`,
/// created `MUTABLE_FORMAT` for those views. `None` if there is none.
///
/// # Safety
///
/// As [`renderable_modifiers`].
unsafe fn import_extent(
    instance: &ash::Instance,
    physical: vk::PhysicalDevice,
    format: vk::Format,
    modifier: u64,
    view_formats: Option<&[vk::Format]>,
) -> Option<(u32, u32)> {
    let mut modifier_info = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
        .drm_format_modifier(modifier)
        .sharing_mode(vk::SharingMode::EXCLUSIVE);
    let mut external_info = vk::PhysicalDeviceExternalImageFormatInfo::default()
        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
    let mut list =
        vk::ImageFormatListCreateInfo::default().view_formats(view_formats.unwrap_or(&[]));
    let mut info = vk::PhysicalDeviceImageFormatInfo2::default()
        .format(format)
        .ty(vk::ImageType::TYPE_2D)
        .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
        .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
        .push_next(&mut external_info)
        .push_next(&mut modifier_info);
    if view_formats.is_some() {
        info = info
            .flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
            .push_next(&mut list);
    }
    let mut external = vk::ExternalImageFormatProperties::default();
    let mut properties = vk::ImageFormatProperties2::default().push_next(&mut external);
    // SAFETY: as the caller promises.
    unsafe {
        instance.get_physical_device_image_format_properties2(physical, &info, &mut properties)
    }
    .ok()?;
    let extent = properties.image_format_properties.max_extent;
    external
        .external_memory_properties
        .external_memory_features
        .contains(vk::ExternalMemoryFeatureFlags::IMPORTABLE)
        .then_some((extent.width, extent.height))
}

/// Why a buffer cannot take a capture.
#[derive(Debug, thiserror::Error)]
pub enum TargetError {
    /// The buffer does not fit what the session advertised.
    #[error("the buffer does not fit the constraints: {0}")]
    Constraints(String),
    /// Something else went wrong; the client may retry.
    #[error("{0}")]
    Other(String),
}

/// A client dmabuf imported as a render target.
pub struct DmabufTarget {
    /// Owns the image and the imported memory (the view refers to it).
    _texture: wgpu::Texture,
    view: wgpu::TextureView,
    /// The view's format (the `*_SRGB` variant where possible).
    format: wgpu::TextureFormat,
    encoding: OutputEncoding,
    image: vk::Image,
    pub size: (u32, u32),
    pub fourcc: Fourcc,
    pub modifier: u64,
    /// Counted in the GPU memory report as the capturing client's memory.
    _accounting: crate::render::accounting::ExternalToken,
}

impl std::fmt::Debug for DmabufTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DmabufTarget")
            .field("size", &self.size)
            .field("fourcc", &self.fourcc)
            .field("modifier", &format_args!("{:#x}", self.modifier))
            .field("format", &self.format)
            .finish_non_exhaustive()
    }
}

/// Imports client dmabufs as render targets and keeps them per buffer.
pub struct TargetImporter {
    pub support: TargetSupport,
    device: ash::Device,
    external_memory_fd: ash::khr::external_memory_fd::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    queue_family: u32,
    foreign_queue_family: u32,
    cache: HashMap<WeakDmabuf, Arc<DmabufTarget>>,
    imports: u64,
}

impl std::fmt::Debug for TargetImporter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TargetImporter")
            .field("support", &self.support)
            .field("cached", &self.cache.len())
            .finish_non_exhaustive()
    }
}

impl TargetImporter {
    pub fn new(gpu: &GpuDevice, support: TargetSupport) -> Self {
        // SAFETY: the handles taken here are used only while `gpu` (owned
        // by the same `Limen`) lives.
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
            cache: HashMap::new(),
            imports: 0,
        }
    }

    /// How many buffers were imported so far (each once).
    pub fn imports(&self) -> u64 {
        self.imports
    }

    /// Forgets imports whose buffers the clients destroyed.
    pub fn cleanup(&mut self) {
        self.cache.retain(|weak, _| !weak.is_gone());
    }

    /// The render target of `dmabuf`, importing it the first time.
    pub fn import(
        &mut self,
        gpu: &GpuDevice,
        dmabuf: &Dmabuf,
    ) -> Result<Arc<DmabufTarget>, TargetError> {
        let key = dmabuf.weak();
        if let Some(target) = self.cache.get(&key) {
            return Ok(Arc::clone(target));
        }
        // What the card had no memory for is not kept (`render::memory`):
        // every later capture into this buffer would use it.
        let (made, oom) =
            crate::render::memory::catch_oom(&gpu.device, || self.create(gpu, dmabuf));
        if oom {
            return Err(TargetError::Other(OUT_OF_MEMORY.into()));
        }
        let target = Arc::new(made?);
        self.imports += 1;
        self.cleanup();
        self.cache.insert(key, Arc::clone(&target));
        Ok(target)
    }

    fn create(&self, gpu: &GpuDevice, dmabuf: &Dmabuf) -> Result<DmabufTarget, TargetError> {
        let constraints = |s: String| TargetError::Constraints(s);
        let format = dmabuf.format();
        let modifier = u64::from(format.modifier);
        let (mapping, info) = self.support.lookup(format.code, modifier).ok_or_else(|| {
            constraints(format!(
                "{:?} with modifier {modifier:#x} was not offered",
                format.code
            ))
        })?;
        let (width, height) = (dmabuf.width(), dmabuf.height());
        if width == 0 || height == 0 || width > info.max_extent.0 || height > info.max_extent.1 {
            return Err(constraints(format!("{width}x{height} is too large")));
        }
        let planes = dmabuf.num_planes();
        if planes != info.planes as usize {
            return Err(constraints(format!(
                "the modifier has {} planes, the buffer {planes}",
                info.planes
            )));
        }
        let handles: Vec<_> = dmabuf.handles().collect();
        let stat = |fd| rustix::fs::fstat(fd).map_err(|e| TargetError::Other(e.to_string()));
        let first = stat(handles[0])?;
        for handle in &handles[1..] {
            let s = stat(*handle)?;
            if (s.st_dev, s.st_ino) != (first.st_dev, first.st_ino) {
                return Err(constraints("planes in different dmabufs".into()));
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
        let srgb = mapping.srgb.filter(|_| info.srgb);
        let view_formats_vk: Vec<vk::Format> = match srgb {
            Some((vk_srgb, _)) => vec![mapping.vk, vk_srgb],
            None => Vec::new(),
        };
        let vulkan = |e: vk::Result| TargetError::Other(format!("Vulkan: {e}"));

        // SAFETY: the structures are filled as the Vulkan spec asks for an
        // imported dmabuf image (and the support query said this format,
        // modifier, usage and flags can be imported); the image is destroyed
        // on every error path before wgpu owns it.
        let (image, memory) = unsafe {
            let mut explicit = vk::ImageDrmFormatModifierExplicitCreateInfoEXT::default()
                .drm_format_modifier(modifier)
                .plane_layouts(&layouts);
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut list = vk::ImageFormatListCreateInfo::default().view_formats(&view_formats_vk);
            let mut create = vk::ImageCreateInfo::default()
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
                .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut external)
                .push_next(&mut explicit);
            if srgb.is_some() {
                create = create
                    .flags(vk::ImageCreateFlags::MUTABLE_FORMAT)
                    .push_next(&mut list);
            }
            let image = self.device.create_image(&create, None).map_err(vulkan)?;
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
        let view_formats: Vec<wgpu::TextureFormat> = srgb.map(|(_, f)| f).into_iter().collect();
        let hal_descriptor = wgpu::hal::TextureDescriptor {
            label: Some("capture target"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: mapping.wgpu,
            usage: wgpu::TextureUses::COLOR_TARGET,
            memory_flags: wgpu::hal::MemoryFlags::empty(),
            view_formats: view_formats.clone(),
        };
        // SAFETY: the image was created from exactly this description (2D,
        // one level and layer, the format, colour attachment only, and
        // MUTABLE_FORMAT with these view formats if any); wgpu-hal owns the
        // image and its dedicated memory from here on.
        let hal_texture = unsafe {
            gpu.hal_device().texture_from_raw(
                image,
                &hal_descriptor,
                None,
                hal_vk::TextureMemory::Dedicated(memory),
            )
        };
        // SAFETY: made on this device from `hal_descriptor`. Its initial
        // state is declared as `COLOR_TARGET`: limen's own barriers put it
        // in COLOR_ATTACHMENT_OPTIMAL before every use by wgpu (see
        // `ownership_barriers`), and wgpu only ever draws into it.
        let texture = unsafe {
            gpu.device.create_texture_from_hal::<Vulkan>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("capture target"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: mapping.wgpu,
                    usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                    view_formats: &view_formats,
                },
                wgpu::TextureUses::COLOR_TARGET,
            )
        };
        let view_format = srgb.map_or(mapping.wgpu, |(_, f)| f);
        let view = texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(view_format),
            ..Default::default()
        });
        tracing::debug!(
            format = ?format.code,
            modifier = format_args!("{modifier:#x}"),
            width,
            height,
            srgb_view = srgb.is_some(),
            "imported a capture target"
        );
        let accounting = gpu.external.add(crate::render::accounting::External {
            kind: crate::render::accounting::Kind::Capture,
            owner: "a capturing client's dmabuf".into(),
            what: "capture target (imported)".into(),
            format: format!("{:?}", format.code),
            size: (width, height),
            bytes: crate::render::accounting::image_bytes((width, height), 4),
            ours: false,
        });
        Ok(DmabufTarget {
            _accounting: accounting,
            _texture: texture,
            view,
            format: view_format,
            encoding: OutputEncoding {
                swap_rb: mapping.swap_rb,
                ..OutputEncoding::default()
            },
            image,
            size: (width, height),
            fourcc: format.code,
            modifier,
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
    ) -> Result<vk::DeviceMemory, TargetError> {
        let vulkan = |e: vk::Result| TargetError::Other(format!("Vulkan: {e}"));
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
        .map_err(vulkan)?;
        let types = requirements.memory_type_bits & fd_properties.memory_type_bits;
        let type_index = (0..self.memory_properties.memory_type_count)
            .find(|i| types & (1 << i) != 0)
            .ok_or_else(|| TargetError::Other("no memory type fits the dmabuf".into()))?;
        // A capture target smaller than the image would be written past its
        // end by a driver that does not check.
        let real = crate::render::dmabuf::dmabuf_size(fd)
            .map_err(|e| TargetError::Other(e.to_string()))?;
        if real < requirements.size {
            return Err(TargetError::Other(format!(
                "the dmabuf has {real} bytes, the image needs {}",
                requirements.size
            )));
        }
        let owned = fd
            .try_clone_to_owned()
            .map_err(|e| TargetError::Other(e.to_string()))?;
        let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
        let mut import = vk::ImportMemoryFdInfoKHR::default()
            .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT)
            .fd(owned.as_raw_fd());
        let allocate = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(type_index)
            .push_next(&mut import)
            .push_next(&mut dedicated);
        // SAFETY: the chain describes a dedicated import of `owned`.
        let memory = match unsafe { self.device.allocate_memory(&allocate, None) } {
            Ok(memory) => memory,
            Err(err) => {
                crate::render::dmabuf::drop_unless_closed(owned);
                return Err(vulkan(err));
            }
        };
        // The memory owns the fd now.
        std::mem::forget(owned);
        // SAFETY: the memory was allocated for this image, at offset 0.
        if let Err(err) = unsafe { self.device.bind_image_memory(image, memory, 0) } {
            // SAFETY: nothing uses the memory yet.
            unsafe { self.device.free_memory(memory, None) };
            return Err(vulkan(err));
        }
        Ok(memory)
    }

    /// The ownership barriers of `target`: before the pass from the
    /// client's driver (contents discarded: the pass draws every pixel),
    /// after it back in `GENERAL`.
    fn ownership_barrier(
        &self,
        device: &wgpu::Device,
        target: &DmabufTarget,
        acquire: bool,
    ) -> wgpu::CommandBuffer {
        let barrier = vk::ImageMemoryBarrier::default()
            .image(target.image)
            .subresource_range(vk::ImageSubresourceRange {
                aspect_mask: vk::ImageAspectFlags::COLOR,
                base_mip_level: 0,
                level_count: 1,
                base_array_layer: 0,
                layer_count: 1,
            });
        let (barrier, src_stage, dst_stage) = if acquire {
            (
                barrier
                    .src_queue_family_index(self.foreign_queue_family)
                    .dst_queue_family_index(self.queue_family)
                    .old_layout(vk::ImageLayout::UNDEFINED)
                    .new_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .src_access_mask(vk::AccessFlags::empty())
                    .dst_access_mask(
                        vk::AccessFlags::COLOR_ATTACHMENT_READ
                            | vk::AccessFlags::COLOR_ATTACHMENT_WRITE,
                    ),
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
            )
        } else {
            (
                barrier
                    .src_queue_family_index(self.queue_family)
                    .dst_queue_family_index(self.foreign_queue_family)
                    .old_layout(vk::ImageLayout::COLOR_ATTACHMENT_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::COLOR_ATTACHMENT_WRITE)
                    .dst_access_mask(vk::AccessFlags::empty()),
                vk::PipelineStageFlags::COLOR_ATTACHMENT_OUTPUT,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            )
        };
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some(if acquire {
                "capture target acquire"
            } else {
                "capture target release"
            }),
        });
        // SAFETY: the encoder is used only through the raw API; the image is
        // kept alive by its texture, which the job holds until the GPU is
        // done; the layouts are the ones the previous barrier or wgpu's
        // render pass left.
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
                    &[barrier],
                );
            });
        }
        encoder.finish()
    }
}

/// Where a capture is written.
#[derive(Debug, Clone)]
pub enum Target {
    /// A client dmabuf, the size of the source image.
    Dmabuf(Arc<DmabufTarget>),
    /// A wl_shm buffer of the crop's size (or the image's).
    Shm(WlBuffer),
}

/// The part of the source image a capture takes, in its pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Crop {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// The cursor painted into a capture: the screen's picture, laid over the
/// frame by the present pass as on the screen.
pub type CursorDraw = crate::render::passes::present::PresentCursor;

/// How a capture went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    Ready,
    /// The buffer went away or did not fit; the client may retry.
    Failed(String),
}

/// One capture on the GPU, with what it is for.
pub struct Job<T> {
    pub tag: T,
    done: Arc<AtomicBool>,
    readback: Option<Readback>,
    deadline: Instant,
    /// Keeps the target alive until the GPU is done with it.
    _target: Option<Arc<DmabufTarget>>,
    /// Failed before anything was submitted (the card had no memory for
    /// its images): handed back by the next [`CaptureGpu::poll`].
    failed: Option<String>,
}

struct Readback {
    buffer: wgpu::Buffer,
    mapped: Arc<Mutex<Option<Result<(), wgpu::BufferAsyncError>>>>,
    wl_buffer: WlBuffer,
    padded_row: u32,
    width: u32,
    height: u32,
}

/// The GPU state of capture: targets, staging and the
/// captures in flight.
pub struct CaptureGpu<T> {
    pub targets: Option<TargetImporter>,
    staging: HashMap<(u32, u32), (wgpu::Texture, wgpu::TextureView)>,
    /// Mappable buffers by size, free for reuse.
    readbacks: Vec<wgpu::Buffer>,
    jobs: Vec<Job<T>>,
}

impl<T> std::fmt::Debug for CaptureGpu<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureGpu")
            .field("targets", &self.targets)
            .field("jobs", &self.jobs.len())
            .finish_non_exhaustive()
    }
}

impl<T> CaptureGpu<T> {
    pub fn new(renderer: &Renderer) -> Self {
        let targets = TargetSupport::query(renderer).map(|support| {
            tracing::info!(
                device = support.device,
                formats = ?support
                    .formats
                    .iter()
                    .map(|(f, m)| (f.fourcc, m.len(), m.iter().filter(|m| m.srgb).count()))
                    .collect::<Vec<_>>(),
                "captures can be written into dmabufs"
            );
            TargetImporter::new(&renderer.gpu, support)
        });
        Self {
            targets,
            staging: HashMap::new(),
            readbacks: Vec::new(),
            jobs: Vec::new(),
        }
    }

    /// Captures in flight.
    pub fn in_flight(&self) -> usize {
        self.jobs.len()
    }

    /// Whether any job is tagged with something `f` accepts.
    pub fn any(&self, f: impl Fn(&T) -> bool) -> bool {
        self.jobs.iter().any(|j| f(&j.tag))
    }

    /// The target a client's buffer is written through, after checking it
    /// against the constraints: `size` and, for shm, the formats.
    pub fn target(
        &mut self,
        gpu: &GpuDevice,
        memory: &crate::render::memory::CardMemory,
        buffer: &WlBuffer,
        size: (u32, u32),
        dmabuf_allowed: bool,
    ) -> Result<Target, TargetError> {
        let constraints = TargetError::Constraints;
        if let Ok(dmabuf) = smithay::wayland::dmabuf::get_dmabuf(buffer) {
            let targets = self
                .targets
                .as_mut()
                .filter(|_| dmabuf_allowed)
                .ok_or_else(|| constraints("dmabufs were not offered".into()))?;
            if (dmabuf.width(), dmabuf.height()) != size {
                return Err(constraints(format!(
                    "a {}x{} dmabuf for a {}x{} image",
                    dmabuf.width(),
                    dmabuf.height(),
                    size.0,
                    size.1
                )));
            }
            let target = targets.import(gpu, dmabuf);
            if let Err(TargetError::Other(why)) = &target
                && why == OUT_OF_MEMORY
            {
                memory.refused(
                    crate::render::memory::AllocClass::Capture,
                    "a capture's dmabuf target",
                );
            }
            return target.map(Target::Dmabuf);
        }
        shm_fits(buffer, size)?;
        Ok(Target::Shm(buffer.clone()))
    }

    /// Converts `input` (cut to `crop`, for shm targets) into `target` with
    /// the screen's cursor laid over it if asked and `plates` (rectangles
    /// of the working image) shown as plain plates, submits, and keeps the
    /// job until [`Self::poll`] finds it done.
    #[allow(clippy::too_many_arguments)]
    pub fn submit(
        &mut self,
        renderer: &mut Renderer,
        input: LastFrame<'_>,
        target: Target,
        crop: Option<Crop>,
        cursor: Option<CursorDraw>,
        plates: &[[f32; 4]],
        tag: T,
    ) {
        let device = &renderer.gpu.device;
        let queue = &renderer.gpu.queue;
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("capture"),
        });
        let done = Arc::new(AtomicBool::new(false));
        let mut job = Job {
            tag,
            done: Arc::clone(&done),
            readback: None,
            deadline: Instant::now() + DEADLINE,
            _target: None,
            failed: None,
        };
        match target {
            Target::Dmabuf(target) => {
                renderer.present.encode(
                    device,
                    &mut encoder,
                    input.present_input,
                    &target.view,
                    target.format,
                    target.encoding,
                    None,
                    input.size,
                    cursor.as_ref(),
                    plates,
                );
                let importer = self
                    .targets
                    .as_ref()
                    .expect("a dmabuf target has an importer");
                let acquire = importer.ownership_barrier(device, &target, true);
                let release = importer.ownership_barrier(device, &target, false);
                renderer.gpu.submit([acquire, encoder.finish(), release]);
                job._target = Some(target);
            }
            Target::Shm(wl_buffer) => {
                let mut crop = crop.unwrap_or(Crop {
                    x: 0,
                    y: 0,
                    width: input.size.0,
                    height: input.size.1,
                });
                // The crop was worked out for the output's mode when the
                // client asked; the mode may have shrunk since. A copy
                // reaching outside the image would make wgpu drop the
                // whole submission: only what is inside is copied.
                let wanted = crate::render::damage::Rect::new(
                    crop.x as i32,
                    crop.y as i32,
                    (crop.x + crop.width) as i32,
                    (crop.y + crop.height) as i32,
                );
                match crate::render::passes::clip(&wanted, input.size) {
                    Some(r) => {
                        crop = Crop {
                            x: r.x0 as u32,
                            y: r.y0 as u32,
                            width: r.width(),
                            height: r.height(),
                        }
                    }
                    // Nothing of it is left: one pixel, so that the frame
                    // still completes.
                    None => {
                        crop = Crop {
                            x: 0,
                            y: 0,
                            width: 1,
                            height: 1,
                        }
                    }
                }
                let padded_row = (crop.width * 4).div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
                    * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
                let size = u64::from(padded_row) * u64::from(crop.height);
                // Its images are made first, under an out-of-memory scope:
                // what the card had no memory for is neither used nor kept
                // for the next capture (`render::memory`); the capture
                // fails to its client.
                let staged = self.staging.contains_key(&input.size);
                let pooled = self.readbacks.iter().position(|b| b.size() == size);
                let ((), oom) = crate::render::memory::catch_oom(device, || {
                    if !staged {
                        let made = make_staging(device, input.size);
                        self.staging.insert(input.size, made);
                    }
                    if pooled.is_none() {
                        self.readbacks.push(crate::render::accounting::buffer(
                            device,
                            crate::render::accounting::Kind::Capture,
                            "screen capture",
                            "capture readback",
                            &wgpu::BufferDescriptor {
                                label: None,
                                size,
                                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                                mapped_at_creation: false,
                            },
                        ));
                    }
                });
                let fault = (!staged || pooled.is_none())
                    && renderer
                        .memory
                        .take_fault(crate::render::memory::AllocClass::Capture);
                if oom || fault {
                    if !staged {
                        self.staging.remove(&input.size);
                    }
                    if pooled.is_none() {
                        self.readbacks.pop();
                    }
                    renderer.memory.refused(
                        crate::render::memory::AllocClass::Capture,
                        "a capture's staging image",
                    );
                    job.failed = Some(OUT_OF_MEMORY.into());
                    self.jobs.push(job);
                    return;
                }
                let (texture, view) = self
                    .staging
                    .entry(input.size)
                    .or_insert_with(|| make_staging(device, input.size));
                let (texture, view) = (texture.clone(), view.clone());
                renderer.present.encode(
                    device,
                    &mut encoder,
                    input.present_input,
                    &view,
                    SHM_STAGING,
                    OutputEncoding::default(),
                    None,
                    input.size,
                    cursor.as_ref(),
                    plates,
                );
                let buffer = match self.readbacks.iter().position(|b| b.size() == size) {
                    Some(i) => self.readbacks.swap_remove(i),
                    None => crate::render::accounting::buffer(
                        device,
                        crate::render::accounting::Kind::Capture,
                        "screen capture",
                        "capture readback",
                        &wgpu::BufferDescriptor {
                            label: None,
                            size,
                            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                            mapped_at_creation: false,
                        },
                    ),
                };
                encoder.copy_texture_to_buffer(
                    wgpu::TexelCopyTextureInfo {
                        texture: &texture,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: crop.x,
                            y: crop.y,
                            z: 0,
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::TexelCopyBufferInfo {
                        buffer: &buffer,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(padded_row),
                            rows_per_image: Some(crop.height),
                        },
                    },
                    wgpu::Extent3d {
                        width: crop.width,
                        height: crop.height,
                        depth_or_array_layers: 1,
                    },
                );
                renderer.gpu.submit([encoder.finish()]);
                let mapped = Arc::new(Mutex::new(None));
                let sink = Arc::clone(&mapped);
                buffer.map_async(wgpu::MapMode::Read, .., move |result| {
                    *sink.lock().unwrap() = Some(result);
                });
                job.readback = Some(Readback {
                    buffer,
                    mapped,
                    wl_buffer,
                    padded_row,
                    width: crop.width,
                    height: crop.height,
                });
            }
        }
        {
            // It submits pending writes first (see `GpuDevice::submission_lock`).
            let _submitting = renderer.gpu.submission_lock();
            queue.on_submitted_work_done(move || done.store(true, Ordering::Release));
        }
        self.jobs.push(job);
    }

    /// Cancels every capture in flight and returns their tags: nothing of
    /// them reaches a client. A shm result is dropped unread; a dmabuf
    /// target is cleared to black by a pass queued after its copy, so the
    /// client's buffer ends black whatever the copy wrote.
    pub fn cancel_all(&mut self, renderer: &mut Renderer) -> Vec<T> {
        let device = &renderer.gpu.device;
        let mut buffers = Vec::new();
        for job in &self.jobs {
            let (Some(target), Some(importer)) = (&job._target, &self.targets) else {
                continue;
            };
            let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("capture cancelled"),
            });
            encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("capture cancelled"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target.view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            buffers.push(importer.ownership_barrier(device, target, true));
            buffers.push(encoder.finish());
            buffers.push(importer.ownership_barrier(device, target, false));
        }
        if !buffers.is_empty() {
            renderer.gpu.submit(buffers);
        }
        // Readback buffers go with their jobs (not back to the pool: a
        // mapping may be pending).
        self.jobs.drain(..).map(|job| job.tag).collect()
    }

    /// Gives up every job in flight (the device is lost): each fails, and
    /// nothing of them is touched on the GPU again.
    pub fn abandon(&mut self) -> Vec<(T, JobResult)> {
        self.readbacks.clear();
        self.jobs
            .drain(..)
            .map(|job| (job.tag, JobResult::Failed("the GPU device was lost".into())))
            .collect()
    }

    /// Takes the jobs the GPU has finished (writing shm buffers on the way)
    /// and those past their deadline. Never waits.
    pub fn poll(&mut self, gpu: &crate::render::GpuDevice) -> Vec<(T, JobResult)> {
        if self.jobs.is_empty() {
            return Vec::new();
        }
        let mut failed = Vec::new();
        let mut i = 0;
        while i < self.jobs.len() {
            if self.jobs[i].failed.is_some() {
                let job = self.jobs.swap_remove(i);
                failed.push((job.tag, JobResult::Failed(job.failed.unwrap())));
            } else {
                i += 1;
            }
        }
        if !failed.is_empty() {
            return failed;
        }
        if !gpu.poll() {
            // Lost (this poll used to panic): nothing in
            // flight will finish.
            return self.abandon();
        }
        let now = Instant::now();
        let mut finished = Vec::new();
        let mut i = 0;
        while i < self.jobs.len() {
            let job = &self.jobs[i];
            let state = match &job.readback {
                None => job.done.load(Ordering::Acquire).then_some(Ok(())),
                Some(readback) => readback.mapped.lock().unwrap().take(),
            };
            let result = match state {
                Some(Ok(())) => {
                    let job = self.jobs.swap_remove(i);
                    let result = match job.readback {
                        Some(readback) => {
                            let result = write_shm(&readback);
                            readback.buffer.unmap();
                            self.readbacks.push(readback.buffer);
                            self.readbacks.truncate(8);
                            result
                        }
                        None => JobResult::Ready,
                    };
                    finished.push((job.tag, result));
                    continue;
                }
                Some(Err(err)) => Some(JobResult::Failed(format!("mapping the readback: {err}"))),
                None if now >= job.deadline => {
                    tracing::warn!("a capture took the GPU longer than {DEADLINE:?}");
                    Some(JobResult::Failed("the GPU did not finish in time".into()))
                }
                None => None,
            };
            match result {
                Some(result) => {
                    let job = self.jobs.swap_remove(i);
                    finished.push((job.tag, result));
                }
                None => i += 1,
            }
        }
        if let Some(targets) = &mut self.targets {
            targets.cleanup();
        }
        finished
    }
}

/// Why a capture failed when the card had no memory for its images.
const OUT_OF_MEMORY: &str = "the card is out of memory";

/// A staging image for shm captures of `size`, and its view.
fn make_staging(device: &wgpu::Device, size: (u32, u32)) -> (wgpu::Texture, wgpu::TextureView) {
    let texture = crate::render::accounting::texture(
        device,
        crate::render::accounting::Kind::Capture,
        "screen capture",
        "capture staging",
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
            format: SHM_STAGING,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        },
    );
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    (texture, view)
}

/// Checks that `buffer` is a wl_shm buffer of `size` in a format captures
/// are written in.
pub fn shm_fits(buffer: &WlBuffer, size: (u32, u32)) -> Result<(), TargetError> {
    let fits = shm::with_buffer_contents(buffer, |_, _, data| {
        if !SHM_FORMATS.contains(&data.format) {
            return Err(format!("shm format {:?} was not offered", data.format));
        }
        if (data.width as u32, data.height as u32) != size {
            return Err(format!(
                "a {}x{} buffer for a {}x{} image",
                data.width, data.height, size.0, size.1
            ));
        }
        if data.stride < data.width * 4 {
            return Err(format!("stride {} below the width", data.stride));
        }
        Ok(())
    });
    match fits {
        Ok(Ok(())) => Ok(()),
        Ok(Err(why)) => Err(TargetError::Constraints(why)),
        Err(err) => Err(TargetError::Constraints(format!(
            "not a shm or dmabuf buffer: {err:?}"
        ))),
    }
}

/// Copies a finished readback into the client's shm buffer.
fn write_shm(readback: &Readback) -> JobResult {
    let mapped = match readback.buffer.get_mapped_range(..) {
        Ok(mapped) => mapped,
        Err(err) => return JobResult::Failed(format!("reading the mapped buffer: {err}")),
    };
    let row_bytes = (readback.width * 4) as usize;
    let written = shm::with_buffer_contents_mut(&readback.wl_buffer, |ptr, len, data| {
        let stride = data.stride as usize;
        let offset = data.offset as usize;
        let height = readback.height as usize;
        if (data.width as u32, data.height as u32) != (readback.width, readback.height)
            || offset + stride * (height - 1) + row_bytes > len
        {
            return Err("the buffer changed size".to_string());
        }
        for (y, row) in mapped
            .chunks_exact(readback.padded_row as usize)
            .take(height)
            .enumerate()
        {
            // SAFETY: the range was checked against the pool's length above;
            // smithay keeps the mapping alive for the closure.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    row.as_ptr(),
                    ptr.add(offset + y * stride),
                    row_bytes,
                );
            }
        }
        Ok(())
    });
    match written {
        Ok(Ok(())) => JobResult::Ready,
        Ok(Err(why)) => JobResult::Failed(why),
        Err(err) => JobResult::Failed(format!("the shm buffer is gone: {err:?}")),
    }
}

/// Writes `pixels` (rows of `size.0` ARGB8888 pixels, no padding) into a
/// wl_shm buffer of that size: the cursor image, made on the CPU.
pub fn write_shm_pixels(buffer: &WlBuffer, size: (u32, u32), pixels: &[u8]) -> JobResult {
    let row_bytes = (size.0 * 4) as usize;
    let written = shm::with_buffer_contents_mut(buffer, |ptr, len, data| {
        let stride = data.stride as usize;
        let offset = data.offset as usize;
        let height = size.1 as usize;
        if (data.width as u32, data.height as u32) != size
            || offset + stride * (height - 1) + row_bytes > len
        {
            return Err("the buffer does not fit".to_string());
        }
        for (y, row) in pixels.chunks_exact(row_bytes).enumerate() {
            // SAFETY: as in `write_shm`.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    row.as_ptr(),
                    ptr.add(offset + y * stride),
                    row_bytes,
                );
            }
        }
        Ok(())
    });
    match written {
        Ok(Ok(())) => JobResult::Ready,
        Ok(Err(why)) => JobResult::Failed(why),
        Err(err) => JobResult::Failed(format!("the shm buffer is gone: {err:?}")),
    }
}
