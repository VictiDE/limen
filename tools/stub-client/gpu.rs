//! GPU buffers for test clients: dmabufs allocated and filled with Vulkan,
//! the way a client that renders on the GPU makes them.
//!
//! The stub client (`--dmabuf`) and the dmabuf tests share this module. An
//! image is created with `VK_IMAGE_TILING_DRM_FORMAT_MODIFIER_EXT` from the
//! modifiers the compositor offers (and this device can fill and export),
//! its memory is exported as a dmabuf (`vkGetMemoryFdKHR`), and the chosen
//! modifier and the plane layouts are read back from the driver. Pixels go
//! in with a copy from a staging buffer (wgpu's `write_texture`), between an
//! acquire from and a release to `VK_QUEUE_FAMILY_FOREIGN_EXT`, and the
//! client waits for the GPU before it attaches the buffer, so no fences
//! are needed.
//!
//! The device is opened by `limen::render::GpuDevice`, which enables
//! `VK_EXT_queue_family_foreign`. The stub client opens its own; the dmabuf
//! tests hand in the second device of the test process
//! ([`GpuAllocator::with_gpu`]), which other test threads may use too:
//! the raw Vulkan calls here only touch objects this module made, and
//! submissions go through `GpuDevice::submit`.

use std::{
    os::fd::{FromRawFd, OwnedFd},
    os::unix::fs::FileExt,
    sync::Arc,
    time::Duration,
};

use ash::vk;
use limen::render::{GpuDevice, device::GPU_WAIT, dmabuf::format_mapping};
use smithay::backend::allocator::Fourcc;
use wgpu::hal::{api::Vulkan, vulkan as hal_vk};

/// One plane of a buffer, as `zwp_linux_buffer_params_v1.add` takes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaneLayout {
    pub offset: u32,
    pub stride: u32,
}

/// A dmabuf in GPU memory.
#[derive(Debug)]
pub struct GpuBuffer {
    pub fourcc: Fourcc,
    pub modifier: u64,
    pub size: (u32, u32),
    pub planes: Vec<PlaneLayout>,
    /// The exported dmabuf.
    pub fd: OwnedFd,
    /// Owns the image and its memory.
    texture: wgpu::Texture,
    image: vk::Image,
    /// Written at least once (afterwards the foreign queue family owns it).
    written: bool,
}

/// A Vulkan device that makes and fills dmabufs.
pub struct GpuAllocator {
    pub gpu: Arc<GpuDevice>,
    device: ash::Device,
    instance: ash::Instance,
    physical: vk::PhysicalDevice,
    external_memory_fd: ash::khr::external_memory_fd::Device,
    drm_modifier: ash::ext::image_drm_format_modifier::Device,
    memory_properties: vk::PhysicalDeviceMemoryProperties,
    queue_family: u32,
    foreign_queue_family: u32,
}

impl std::fmt::Debug for GpuAllocator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GpuAllocator")
            .field("adapter", &self.gpu.info.name)
            .finish_non_exhaustive()
    }
}

/// Reads a `zwp_linux_dmabuf_feedback_v1` format table: pairs of a fourcc
/// and a modifier, 16 bytes each.
pub fn read_format_table(fd: &OwnedFd, size: u32) -> Result<Vec<(u32, u64)>, String> {
    let file = std::fs::File::from(fd.try_clone().map_err(|e| e.to_string())?);
    let mut bytes = vec![0u8; size as usize];
    file.read_exact_at(&mut bytes, 0)
        .map_err(|e| format!("reading the format table: {e}"))?;
    Ok(bytes
        .as_chunks::<16>()
        .0
        .iter()
        .map(|entry| {
            let format = u32::from_ne_bytes(entry[0..4].try_into().unwrap());
            let modifier = u64::from_ne_bytes(entry[8..16].try_into().unwrap());
            (format, modifier)
        })
        .collect())
}

impl GpuAllocator {
    /// Opens the high-performance GPU, waiting up to `patience` for video
    /// memory other processes hold. Fails on a device that cannot export
    /// dmabufs.
    pub fn new(patience: Duration) -> Result<Self, String> {
        let gpu =
            crate::vram::retry_while_out_of_memory("the client's GPU device", patience, || {
                GpuDevice::new_headless_bounded(false)
            })?;
        Self::with_gpu(Arc::new(gpu))
    }

    /// Makes dmabufs on `gpu`. Fails on a device that cannot export them.
    pub fn with_gpu(gpu: Arc<GpuDevice>) -> Result<Self, String> {
        // SAFETY: only function tables and handles are taken; they are used
        // while `gpu` lives, and only on objects this allocator makes.
        let (device, instance, physical, queue_family) = unsafe {
            let hal = gpu.hal_device();
            for needed in [
                ash::khr::external_memory_fd::NAME,
                ash::ext::external_memory_dma_buf::NAME,
                ash::ext::image_drm_format_modifier::NAME,
            ] {
                if !hal.enabled_device_extensions().contains(&needed) {
                    return Err(format!(
                        "the GPU ({}) lacks {}",
                        gpu.info.name,
                        needed.to_string_lossy()
                    ));
                }
            }
            (
                hal.raw_device().clone(),
                hal.shared_instance().raw_instance().clone(),
                hal.raw_physical_device(),
                hal.queue_family_index(),
            )
        };
        let external_memory_fd = ash::khr::external_memory_fd::Device::new(&instance, &device);
        let drm_modifier = ash::ext::image_drm_format_modifier::Device::new(&instance, &device);
        // SAFETY: the physical device belongs to the instance.
        let memory_properties = unsafe { instance.get_physical_device_memory_properties(physical) };
        let foreign_queue_family = if gpu.foreign_queue_family {
            vk::QUEUE_FAMILY_FOREIGN_EXT
        } else {
            vk::QUEUE_FAMILY_EXTERNAL
        };
        Ok(Self {
            gpu,
            device,
            instance,
            physical,
            external_memory_fd,
            drm_modifier,
            memory_properties,
            queue_family,
            foreign_queue_family,
        })
    }

    /// The modifiers of `format` this device can fill (copy into) and
    /// export as a dmabuf, with their memory plane counts.
    pub fn exportable_modifiers(&self, fourcc: Fourcc) -> Vec<(u64, u32)> {
        let Some(mapping) = format_mapping(fourcc) else {
            return Vec::new();
        };
        let mut count = vk::DrmFormatModifierPropertiesListEXT::default();
        {
            let mut properties = vk::FormatProperties2::default().push_next(&mut count);
            // SAFETY: the physical device supports the chained extension.
            unsafe {
                self.instance.get_physical_device_format_properties2(
                    self.physical,
                    mapping.vk,
                    &mut properties,
                )
            };
        }
        let mut entries = vec![
            vk::DrmFormatModifierPropertiesEXT::default();
            count.drm_format_modifier_count as usize
        ];
        {
            let mut list = vk::DrmFormatModifierPropertiesListEXT::default()
                .drm_format_modifier_properties(&mut entries);
            let mut properties = vk::FormatProperties2::default().push_next(&mut list);
            // SAFETY: as above; the array has room for every entry.
            unsafe {
                self.instance.get_physical_device_format_properties2(
                    self.physical,
                    mapping.vk,
                    &mut properties,
                )
            };
        }
        entries
            .iter()
            .filter(|e| {
                e.drm_format_modifier_tiling_features
                    .contains(vk::FormatFeatureFlags::TRANSFER_DST)
            })
            .filter(|e| {
                let mut modifier = vk::PhysicalDeviceImageDrmFormatModifierInfoEXT::default()
                    .drm_format_modifier(e.drm_format_modifier)
                    .sharing_mode(vk::SharingMode::EXCLUSIVE);
                let mut external = vk::PhysicalDeviceExternalImageFormatInfo::default()
                    .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
                let info = vk::PhysicalDeviceImageFormatInfo2::default()
                    .format(mapping.vk)
                    .ty(vk::ImageType::TYPE_2D)
                    .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                    .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                    .push_next(&mut external)
                    .push_next(&mut modifier);
                let mut external_properties = vk::ExternalImageFormatProperties::default();
                let ok = {
                    let mut properties =
                        vk::ImageFormatProperties2::default().push_next(&mut external_properties);
                    // SAFETY: the physical device supports the chained
                    // extensions.
                    unsafe {
                        self.instance.get_physical_device_image_format_properties2(
                            self.physical,
                            &info,
                            &mut properties,
                        )
                    }
                    .is_ok()
                };
                ok && external_properties
                    .external_memory_properties
                    .external_memory_features
                    .contains(vk::ExternalMemoryFeatureFlags::EXPORTABLE)
            })
            .map(|e| (e.drm_format_modifier, e.drm_format_modifier_plane_count))
            .collect()
    }

    /// Allocates a `size` buffer in `fourcc` with one of `modifiers` (the
    /// driver picks), exported as a dmabuf. Its contents are undefined until
    /// [`Self::write`].
    pub fn allocate(
        &self,
        fourcc: Fourcc,
        modifiers: &[u64],
        size: (u32, u32),
    ) -> Result<GpuBuffer, String> {
        let mapping = format_mapping(fourcc).ok_or(format!("no Vulkan format for {fourcc:?}"))?;
        let exportable = self.exportable_modifiers(fourcc);
        let usable: Vec<u64> = modifiers
            .iter()
            .copied()
            .filter(|m| exportable.iter().any(|(e, _)| e == m))
            .collect();
        if usable.is_empty() {
            return Err(format!(
                "no modifier of {fourcc:?} both offered ({modifiers:x?}) and exportable ({exportable:x?})"
            ));
        }

        // SAFETY: the structures are filled as the spec asks for an
        // exportable DRM-modifier image; the image and memory are owned by
        // the wgpu texture made at the end, or destroyed on error.
        unsafe {
            let mut list = vk::ImageDrmFormatModifierListCreateInfoEXT::default()
                .drm_format_modifiers(&usable);
            let mut external = vk::ExternalMemoryImageCreateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let create = vk::ImageCreateInfo::default()
                .image_type(vk::ImageType::TYPE_2D)
                .format(mapping.vk)
                .extent(vk::Extent3D {
                    width: size.0,
                    height: size.1,
                    depth: 1,
                })
                .mip_levels(1)
                .array_layers(1)
                .samples(vk::SampleCountFlags::TYPE_1)
                .tiling(vk::ImageTiling::DRM_FORMAT_MODIFIER_EXT)
                .usage(vk::ImageUsageFlags::TRANSFER_DST | vk::ImageUsageFlags::SAMPLED)
                .sharing_mode(vk::SharingMode::EXCLUSIVE)
                .initial_layout(vk::ImageLayout::UNDEFINED)
                .push_next(&mut external)
                .push_next(&mut list);
            let image = self
                .device
                .create_image(&create, None)
                .map_err(|e| format!("vkCreateImage: {e}"))?;
            let fail = |message: String| {
                self.device.destroy_image(image, None);
                message
            };

            let requirements = self.device.get_image_memory_requirements(image);
            let type_index = (0..self.memory_properties.memory_type_count)
                .filter(|i| requirements.memory_type_bits & (1 << i) != 0)
                .max_by_key(|i| {
                    self.memory_properties.memory_types[*i as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
                })
                .ok_or_else(|| fail("no memory type for the image".into()))?;
            let mut export = vk::ExportMemoryAllocateInfo::default()
                .handle_types(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT);
            let mut dedicated = vk::MemoryDedicatedAllocateInfo::default().image(image);
            let allocate = vk::MemoryAllocateInfo::default()
                .allocation_size(requirements.size)
                .memory_type_index(type_index)
                .push_next(&mut export)
                .push_next(&mut dedicated);
            let memory = self
                .device
                .allocate_memory(&allocate, None)
                .map_err(|e| fail(format!("vkAllocateMemory: {e}")))?;
            let fail = |message: String| {
                self.device.free_memory(memory, None);
                fail(message)
            };
            self.device
                .bind_image_memory(image, memory, 0)
                .map_err(|e| fail(format!("vkBindImageMemory: {e}")))?;

            let mut chosen = vk::ImageDrmFormatModifierPropertiesEXT::default();
            self.drm_modifier
                .get_image_drm_format_modifier_properties(image, &mut chosen)
                .map_err(|e| fail(format!("vkGetImageDrmFormatModifierPropertiesEXT: {e}")))?;
            let modifier = chosen.drm_format_modifier;
            let plane_count = exportable
                .iter()
                .find(|(m, _)| *m == modifier)
                .map(|(_, planes)| *planes)
                .unwrap_or(1);
            let aspects = [
                vk::ImageAspectFlags::MEMORY_PLANE_0_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_1_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_2_EXT,
                vk::ImageAspectFlags::MEMORY_PLANE_3_EXT,
            ];
            let planes: Vec<PlaneLayout> = aspects[..plane_count as usize]
                .iter()
                .map(|aspect| {
                    let layout = self.device.get_image_subresource_layout(
                        image,
                        vk::ImageSubresource {
                            aspect_mask: *aspect,
                            mip_level: 0,
                            array_layer: 0,
                        },
                    );
                    PlaneLayout {
                        offset: layout.offset as u32,
                        stride: layout.row_pitch as u32,
                    }
                })
                .collect();

            let fd = self
                .external_memory_fd
                .get_memory_fd(
                    &vk::MemoryGetFdInfoKHR::default()
                        .memory(memory)
                        .handle_type(vk::ExternalMemoryHandleTypeFlags::DMA_BUF_EXT),
                )
                .map_err(|e| fail(format!("vkGetMemoryFdKHR: {e}")))?;
            let fd = OwnedFd::from_raw_fd(fd);

            let extent = wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            };
            let hal_texture = self.gpu.hal_device().texture_from_raw(
                image,
                &wgpu::hal::TextureDescriptor {
                    label: Some("client dmabuf"),
                    size: extent,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: mapping.wgpu,
                    usage: wgpu::TextureUses::COPY_DST | wgpu::TextureUses::RESOURCE,
                    memory_flags: wgpu::hal::MemoryFlags::empty(),
                    view_formats: Vec::new(),
                },
                None,
                hal_vk::TextureMemory::Dedicated(memory),
            );
            let texture = self.gpu.device.create_texture_from_hal::<Vulkan>(
                hal_texture,
                &wgpu::TextureDescriptor {
                    label: Some("client dmabuf"),
                    size: extent,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: mapping.wgpu,
                    usage: wgpu::TextureUsages::COPY_DST | wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                wgpu::TextureUses::UNINITIALIZED,
            );
            Ok(GpuBuffer {
                fourcc,
                modifier,
                size,
                planes,
                fd,
                texture,
                image,
                written: false,
            })
        }
    }

    /// Fills `buffer` with `pixels` (rows of `size.0` pixels without
    /// padding, in the format's byte order) and waits for the GPU, so the
    /// buffer can be attached at once.
    pub fn write(&self, buffer: &mut GpuBuffer, pixels: &[u8]) -> Result<(), String> {
        let (w, h) = buffer.size;
        let bytes = buffer.texture.format().block_copy_size(None).unwrap_or(4);
        if pixels.len() != (w * h * bytes) as usize {
            return Err(format!(
                "{} bytes do not fill a {w}x{h} buffer",
                pixels.len()
            ));
        }
        if buffer.written {
            // Take it back from the compositor's side.
            self.gpu.submit([self.barrier(buffer.image, true)]);
        }
        self.gpu.queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &buffer.texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            pixels,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w * bytes),
                rows_per_image: Some(h),
            },
            buffer.texture.size(),
        );
        // The copy is flushed before the release barrier, in this submit.
        let release = self.gpu.submit([self.barrier(buffer.image, false)]);
        buffer.written = true;
        self.gpu
            .wait_for(Some(release), GPU_WAIT)
            .map_err(|e| format!("{e:#}"))?;
        Ok(())
    }

    /// Acquire from (`true`) or release to the foreign queue family, in the
    /// layout wgpu's copy uses.
    fn barrier(&self, image: vk::Image, acquire: bool) -> wgpu::CommandBuffer {
        let range = vk::ImageSubresourceRange {
            aspect_mask: vk::ImageAspectFlags::COLOR,
            base_mip_level: 0,
            level_count: 1,
            base_array_layer: 0,
            layer_count: 1,
        };
        let barrier = vk::ImageMemoryBarrier::default()
            .image(image)
            .subresource_range(range);
        let (barrier, src, dst) = if acquire {
            (
                barrier
                    .src_queue_family_index(self.foreign_queue_family)
                    .dst_queue_family_index(self.queue_family)
                    .old_layout(vk::ImageLayout::GENERAL)
                    .new_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .dst_access_mask(vk::AccessFlags::TRANSFER_WRITE),
                vk::PipelineStageFlags::TOP_OF_PIPE,
                vk::PipelineStageFlags::TRANSFER,
            )
        } else {
            (
                barrier
                    .src_queue_family_index(self.queue_family)
                    .dst_queue_family_index(self.foreign_queue_family)
                    .old_layout(vk::ImageLayout::TRANSFER_DST_OPTIMAL)
                    .new_layout(vk::ImageLayout::GENERAL)
                    .src_access_mask(vk::AccessFlags::TRANSFER_WRITE),
                vk::PipelineStageFlags::TRANSFER,
                vk::PipelineStageFlags::BOTTOM_OF_PIPE,
            )
        };
        let mut encoder = self
            .gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("client dmabuf ownership"),
            });
        // SAFETY: a raw-only encoder; the image is alive (its texture is
        // owned by a `GpuBuffer` the caller holds) and in the old layout.
        unsafe {
            encoder.as_hal_mut::<Vulkan, _, _>(|hal| {
                let hal = hal.expect("the encoder is recording");
                self.device.cmd_pipeline_barrier(
                    hal.raw_handle(),
                    src,
                    dst,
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

/// Converts rows of `B, G, R, A` bytes (shm's `Argb8888`) into `fourcc`'s
/// byte order.
pub fn convert_bgra(bgra: &[u8], fourcc: Fourcc) -> Result<Vec<u8>, String> {
    let pixels = bgra.as_chunks::<4>().0.iter();
    Ok(match fourcc {
        Fourcc::Argb8888 | Fourcc::Xrgb8888 => bgra.to_vec(),
        Fourcc::Abgr8888 | Fourcc::Xbgr8888 => {
            pixels.flat_map(|p| [p[2], p[1], p[0], p[3]]).collect()
        }
        Fourcc::Abgr2101010 | Fourcc::Xbgr2101010 => pixels
            .flat_map(|p| {
                let ten = |c: u8| (u32::from(c) * 1023 + 127) / 255;
                let alpha = (u32::from(p[3]) * 3 + 127) / 255;
                let v = ten(p[2]) | ten(p[1]) << 10 | ten(p[0]) << 20 | alpha << 30;
                v.to_le_bytes()
            })
            .collect(),
        other => return Err(format!("cannot convert pixels to {other:?}")),
    })
}
