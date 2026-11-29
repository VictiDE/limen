//! Pixel formats and modifiers of scan-out buffers.
//!
//! A scan-out buffer has a DRM format (fourcc) that the primary plane
//! accepts, a Vulkan/wgpu format the present pass renders into, and a
//! modifier (the memory layout) that both the plane (`IN_FORMATS`) and the
//! Vulkan driver (`VK_EXT_image_drm_format_modifier`) support.

use std::collections::BTreeMap;

use ash::vk;
use drm_fourcc::DrmFourcc;

/// `DRM_FORMAT_MOD_LINEAR`.
pub const MOD_LINEAR: u64 = 0;
/// `DRM_FORMAT_MOD_INVALID`: "the driver picks", an implicit modifier.
pub const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;

/// A DRM format the present pass can render, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScanoutFormat {
    pub fourcc: DrmFourcc,
    /// What wgpu renders into.
    pub wgpu: wgpu::TextureFormat,
    /// The Vulkan format of the image (the format of `wgpu`).
    pub vk: vk::Format,
    /// The present pass writes red into the blue channel and back: the
    /// image is in `wgpu`'s channel order, the plane reads the other one.
    pub swap_rb: bool,
    /// Bits per colour channel.
    pub depth: u8,
}

/// The scan-out formats limen can render, by fourcc.
pub fn scanout_format(fourcc: DrmFourcc) -> Option<ScanoutFormat> {
    use DrmFourcc as F;
    let (wgpu, vk, swap_rb, depth) = match fourcc {
        // Little-endian B, G, R, X bytes.
        F::Xrgb8888 | F::Argb8888 => (
            wgpu::TextureFormat::Bgra8Unorm,
            vk::Format::B8G8R8A8_UNORM,
            false,
            8,
        ),
        F::Xbgr8888 | F::Abgr8888 => (
            wgpu::TextureFormat::Rgba8Unorm,
            vk::Format::R8G8B8A8_UNORM,
            false,
            8,
        ),
        // A 32-bit word, red in the low bits: wgpu's Rgb10a2Unorm.
        F::Xbgr2101010 | F::Abgr2101010 => (
            wgpu::TextureFormat::Rgb10a2Unorm,
            vk::Format::A2B10G10R10_UNORM_PACK32,
            false,
            10,
        ),
        // Blue in the low bits. wgpu has no such format; the same memory
        // layout with red and blue swapped by the present pass.
        F::Xrgb2101010 | F::Argb2101010 => (
            wgpu::TextureFormat::Rgb10a2Unorm,
            vk::Format::A2B10G10R10_UNORM_PACK32,
            true,
            10,
        ),
        _ => return None,
    };
    Some(ScanoutFormat {
        fourcc,
        wgpu,
        vk,
        swap_rb,
        depth,
    })
}

/// Which scan-out formats to try, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FormatPreference {
    /// 10 bits per channel where the plane has it, else 8.
    #[default]
    Auto,
    /// 8 bits per channel only.
    Eight,
    /// Exactly this format.
    Exact(DrmFourcc),
}

impl FormatPreference {
    /// Formats to try, best first.
    pub fn candidates(self) -> Vec<DrmFourcc> {
        use DrmFourcc as F;
        let eight = [F::Xrgb8888, F::Xbgr8888, F::Argb8888, F::Abgr8888];
        match self {
            Self::Auto => [F::Xbgr2101010, F::Xrgb2101010]
                .into_iter()
                .chain(eight)
                .collect(),
            Self::Eight => eight.to_vec(),
            Self::Exact(f) => vec![f],
        }
    }
}

impl std::str::FromStr for FormatPreference {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        use DrmFourcc as F;
        Ok(match s.to_ascii_lowercase().as_str() {
            "auto" => Self::Auto,
            "8" | "8bit" => Self::Eight,
            "xrgb8888" => Self::Exact(F::Xrgb8888),
            "argb8888" => Self::Exact(F::Argb8888),
            "xbgr8888" => Self::Exact(F::Xbgr8888),
            "abgr8888" => Self::Exact(F::Abgr8888),
            "xrgb2101010" => Self::Exact(F::Xrgb2101010),
            "xbgr2101010" => Self::Exact(F::Xbgr2101010),
            other => {
                return Err(format!(
                    "unknown scan-out format {other:?} (expected auto, 8bit, xrgb8888, \
                     argb8888, xbgr8888, abgr8888, xrgb2101010 or xbgr2101010)"
                ));
            }
        })
    }
}

/// The formats and modifiers a plane accepts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaneFormats {
    /// Modifiers by fourcc code, in the order the kernel lists them.
    /// [`MOD_INVALID`] alone means "implicit modifier only" (no
    /// `IN_FORMATS` property).
    pub formats: BTreeMap<u32, Vec<u64>>,
}

impl PlaneFormats {
    /// For a plane without `IN_FORMATS`: its format list, implicit modifier.
    pub fn implicit(formats: impl IntoIterator<Item = u32>) -> Self {
        Self {
            formats: formats
                .into_iter()
                .map(|f| (f, vec![MOD_INVALID]))
                .collect(),
        }
    }

    pub fn modifiers(&self, fourcc: DrmFourcc) -> &[u64] {
        self.formats
            .get(&(fourcc as u32))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn has(&self, fourcc: DrmFourcc) -> bool {
        !self.modifiers(fourcc).is_empty()
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum FormatBlobError {
    #[error("the IN_FORMATS blob is too short ({0} bytes)")]
    Short(usize),
    #[error("unknown IN_FORMATS blob version {0}")]
    Version(u32),
    #[error("the IN_FORMATS blob's arrays lie outside it")]
    OutOfBounds,
}

/// Parses an `IN_FORMATS` blob (`struct drm_format_modifier_blob`).
pub fn parse_in_formats(blob: &[u8]) -> Result<PlaneFormats, FormatBlobError> {
    let u32_at = |offset: usize| -> Result<u32, FormatBlobError> {
        blob.get(offset..offset + 4)
            .map(|b| u32::from_ne_bytes(b.try_into().unwrap()))
            .ok_or(FormatBlobError::OutOfBounds)
    };
    let u64_at = |offset: usize| -> Result<u64, FormatBlobError> {
        blob.get(offset..offset + 8)
            .map(|b| u64::from_ne_bytes(b.try_into().unwrap()))
            .ok_or(FormatBlobError::OutOfBounds)
    };
    if blob.len() < 24 {
        return Err(FormatBlobError::Short(blob.len()));
    }
    let version = u32_at(0)?;
    if version != 1 {
        return Err(FormatBlobError::Version(version));
    }
    let count_formats = u32_at(8)? as usize;
    let formats_offset = u32_at(12)? as usize;
    let count_modifiers = u32_at(16)? as usize;
    let modifiers_offset = u32_at(20)? as usize;

    let formats: Vec<u32> = (0..count_formats)
        .map(|i| u32_at(formats_offset + 4 * i))
        .collect::<Result<_, _>>()?;
    let mut out = PlaneFormats::default();
    for &f in &formats {
        out.formats.entry(f).or_default();
    }
    // struct drm_format_modifier { u64 formats; u32 offset; u32 pad; u64 modifier; }
    for i in 0..count_modifiers {
        let base = modifiers_offset + 24 * i;
        let mask = u64_at(base)?;
        let offset = u32_at(base + 8)? as usize;
        let modifier = u64_at(base + 16)?;
        for bit in 0..64 {
            if mask & (1 << bit) == 0 {
                continue;
            }
            let Some(&format) = formats.get(offset + bit) else {
                return Err(FormatBlobError::OutOfBounds);
            };
            let list = out.formats.entry(format).or_default();
            if !list.contains(&modifier) {
                list.push(modifier);
            }
        }
    }
    Ok(out)
}

/// Builds an `IN_FORMATS` blob; the inverse of [`parse_in_formats`], for
/// tests and fakes.
pub fn build_in_formats(formats: &[(u32, Vec<u64>)]) -> Vec<u8> {
    let fourccs: Vec<u32> = formats.iter().map(|(f, _)| *f).collect();
    let mut modifiers: Vec<u64> = Vec::new();
    for (_, mods) in formats {
        for m in mods {
            if !modifiers.contains(m) {
                modifiers.push(*m);
            }
        }
    }
    let formats_offset = 24u32;
    let modifiers_offset = (formats_offset + 4 * fourccs.len() as u32).next_multiple_of(8);
    let mut blob = Vec::new();
    for v in [
        1u32,
        0,
        fourccs.len() as u32,
        formats_offset,
        modifiers.len() as u32,
        modifiers_offset,
    ] {
        blob.extend_from_slice(&v.to_ne_bytes());
    }
    for f in &fourccs {
        blob.extend_from_slice(&f.to_ne_bytes());
    }
    blob.resize(modifiers_offset as usize, 0);
    for m in &modifiers {
        let mut mask = 0u64;
        for (i, (_, mods)) in formats.iter().enumerate() {
            if mods.contains(m) {
                mask |= 1 << i;
            }
        }
        blob.extend_from_slice(&mask.to_ne_bytes());
        blob.extend_from_slice(&0u32.to_ne_bytes());
        blob.extend_from_slice(&0u32.to_ne_bytes());
        blob.extend_from_slice(&m.to_ne_bytes());
    }
    blob
}

/// The modifiers both sides support, in the plane's order. An implicit
/// plane ([`MOD_INVALID`] only) intersects with nothing: such a plane needs
/// a buffer allocated by GBM without an explicit modifier.
pub fn intersect_modifiers(plane: &[u64], vulkan: &[u64]) -> Vec<u64> {
    plane
        .iter()
        .copied()
        .filter(|m| *m != MOD_INVALID && vulkan.contains(m))
        .collect()
}

/// The format and modifiers chosen for an output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatChoice {
    pub format: ScanoutFormat,
    /// Modifiers both the plane and Vulkan support, the driver picks one of
    /// them when the image is created. Empty when only an implicit
    /// modifier is possible (GBM).
    pub modifiers: Vec<u64>,
    /// The plane's own list for this format (for GBM allocation).
    pub plane_modifiers: Vec<u64>,
}

/// Picks the first preferred format that the plane accepts and Vulkan can
/// render and export with a modifier the plane accepts. `vulkan` gives the
/// renderable, exportable modifiers of a Vulkan format.
///
/// When no format has a common modifier, the first format the plane accepts
/// is returned with an empty `modifiers` (only a GBM buffer can work).
pub fn choose_format(
    plane: &PlaneFormats,
    preference: FormatPreference,
    vulkan: impl Fn(&ScanoutFormat) -> Vec<u64>,
) -> Option<FormatChoice> {
    let candidates: Vec<ScanoutFormat> = preference
        .candidates()
        .into_iter()
        .filter(|f| plane.has(*f))
        .filter_map(scanout_format)
        .collect();
    for format in &candidates {
        let plane_modifiers = plane.modifiers(format.fourcc).to_vec();
        let modifiers = intersect_modifiers(&plane_modifiers, &vulkan(format));
        if !modifiers.is_empty() {
            return Some(FormatChoice {
                format: *format,
                modifiers,
                plane_modifiers,
            });
        }
    }
    candidates.first().map(|format| FormatChoice {
        format: *format,
        modifiers: Vec::new(),
        plane_modifiers: plane.modifiers(format.fourcc).to_vec(),
    })
}

/// A readable name for a modifier.
pub fn modifier_name(modifier: u64) -> String {
    match modifier {
        MOD_LINEAR => "LINEAR".to_string(),
        MOD_INVALID => "INVALID (implicit)".to_string(),
        m => {
            let vendor = (m >> 56) as u8;
            let vendor_name = match vendor {
                0x01 => "INTEL",
                0x02 => "AMD",
                0x03 => "NVIDIA",
                0x04 => "SAMSUNG",
                0x05 => "QCOM",
                0x06 => "VIVANTE",
                0x07 => "BROADCOM",
                0x08 => "ARM",
                0x09 => "ALLWINNER",
                0x0a => "AMLOGIC",
                _ => "vendor?",
            };
            if vendor == 0x03 && m & 0x10 != 0 {
                // DRM_FORMAT_MOD_NVIDIA_BLOCK_LINEAR_2D(c, s, g, k, h)
                let h = m & 0xf;
                let k = (m >> 12) & 0xff;
                let g = (m >> 20) & 0x3;
                let s = (m >> 22) & 0x1;
                let c = (m >> 23) & 0x7;
                format!(
                    "{m:#018x} (NVIDIA block-linear: height {h}, kind {k:#x}, gob {g}, sector {s}, compression {c})"
                )
            } else {
                format!("{m:#018x} ({vendor_name})")
            }
        }
    }
}

pub fn fourcc_name(code: u32) -> String {
    match DrmFourcc::try_from(code) {
        Ok(f) => format!("{f}"),
        Err(_) => format!("{code:#010x}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NV_BL: u64 = 0x0300_0000_0060_6014;

    #[test]
    fn maps_formats() {
        let f = scanout_format(DrmFourcc::Xrgb8888).unwrap();
        assert_eq!(f.wgpu, wgpu::TextureFormat::Bgra8Unorm);
        assert!(!f.swap_rb);
        let f = scanout_format(DrmFourcc::Xrgb2101010).unwrap();
        assert_eq!(f.wgpu, wgpu::TextureFormat::Rgb10a2Unorm);
        assert!(f.swap_rb);
        assert_eq!(f.depth, 10);
        assert!(!scanout_format(DrmFourcc::Xbgr2101010).unwrap().swap_rb);
        assert!(scanout_format(DrmFourcc::Nv12).is_none());
    }

    #[test]
    fn in_formats_round_trip() {
        let formats = vec![
            (DrmFourcc::Xrgb8888 as u32, vec![MOD_LINEAR, NV_BL]),
            (DrmFourcc::Argb8888 as u32, vec![MOD_LINEAR]),
            (DrmFourcc::Xrgb2101010 as u32, vec![NV_BL]),
            (DrmFourcc::Nv12 as u32, vec![]),
        ];
        let parsed = parse_in_formats(&build_in_formats(&formats)).unwrap();
        assert_eq!(parsed.modifiers(DrmFourcc::Xrgb8888), &[MOD_LINEAR, NV_BL]);
        assert_eq!(parsed.modifiers(DrmFourcc::Argb8888), &[MOD_LINEAR]);
        assert_eq!(parsed.modifiers(DrmFourcc::Xrgb2101010), &[NV_BL]);
        // A format without modifiers is listed but unusable.
        assert!(parsed.formats.contains_key(&(DrmFourcc::Nv12 as u32)));
        assert!(!parsed.has(DrmFourcc::Nv12));
        assert!(!parsed.has(DrmFourcc::Xbgr8888));
    }

    #[test]
    fn rejects_bad_blobs() {
        assert_eq!(parse_in_formats(&[0; 8]), Err(FormatBlobError::Short(8)));
        let mut blob = build_in_formats(&[(DrmFourcc::Xrgb8888 as u32, vec![MOD_LINEAR])]);
        blob[0] = 2;
        assert_eq!(parse_in_formats(&blob), Err(FormatBlobError::Version(2)));
        let blob = build_in_formats(&[(DrmFourcc::Xrgb8888 as u32, vec![MOD_LINEAR])]);
        assert_eq!(
            parse_in_formats(&blob[..blob.len() - 4]),
            Err(FormatBlobError::OutOfBounds)
        );
    }

    #[test]
    fn modifier_masks_beyond_64_formats_use_the_offset() {
        // 70 formats: the kernel splits the mask with `offset`.
        let mut formats: Vec<(u32, Vec<u64>)> = (0..70).map(|i| (0x1000 + i, vec![])).collect();
        formats[66].1.push(NV_BL);
        let fourccs: Vec<u32> = formats.iter().map(|f| f.0).collect();
        // Hand-built blob: one modifier entry with offset 64, bit 2.
        let mut blob = Vec::new();
        let formats_offset = 24u32;
        let modifiers_offset = formats_offset + 4 * 70;
        for v in [1u32, 0, 70, formats_offset, 1, modifiers_offset] {
            blob.extend_from_slice(&v.to_ne_bytes());
        }
        for f in &fourccs {
            blob.extend_from_slice(&f.to_ne_bytes());
        }
        blob.extend_from_slice(&(1u64 << 2).to_ne_bytes());
        blob.extend_from_slice(&64u32.to_ne_bytes());
        blob.extend_from_slice(&0u32.to_ne_bytes());
        blob.extend_from_slice(&NV_BL.to_ne_bytes());
        let parsed = parse_in_formats(&blob).unwrap();
        assert_eq!(parsed.formats[&0x1042], vec![NV_BL]);
        assert_eq!(parsed.formats.values().filter(|m| !m.is_empty()).count(), 1);
    }

    #[test]
    fn intersects_modifiers_in_plane_order() {
        let plane = [NV_BL, MOD_LINEAR, 0x0300_0000_0060_6015];
        let vulkan = [MOD_LINEAR, NV_BL, 0x0300_0000_0060_6013];
        assert_eq!(
            intersect_modifiers(&plane, &vulkan),
            vec![NV_BL, MOD_LINEAR]
        );
        assert!(intersect_modifiers(&[MOD_INVALID], &[MOD_INVALID, MOD_LINEAR]).is_empty());
    }

    fn plane(formats: &[(DrmFourcc, &[u64])]) -> PlaneFormats {
        PlaneFormats {
            formats: formats
                .iter()
                .map(|(f, m)| (*f as u32, m.to_vec()))
                .collect(),
        }
    }

    #[test]
    fn chooses_ten_bit_when_both_sides_have_it() {
        let plane = plane(&[
            (DrmFourcc::Xrgb8888, &[MOD_LINEAR, NV_BL]),
            (DrmFourcc::Xrgb2101010, &[NV_BL]),
        ]);
        let choice = choose_format(&plane, FormatPreference::Auto, |_| vec![NV_BL]).unwrap();
        assert_eq!(choice.format.fourcc, DrmFourcc::Xrgb2101010);
        assert_eq!(choice.modifiers, vec![NV_BL]);

        // 8 bits only when asked.
        let choice = choose_format(&plane, FormatPreference::Eight, |_| vec![NV_BL]).unwrap();
        assert_eq!(choice.format.fourcc, DrmFourcc::Xrgb8888);

        // Vulkan cannot do 10 bits with a common modifier: 8 bits.
        let choice = choose_format(&plane, FormatPreference::Auto, |f| {
            if f.depth == 10 {
                vec![]
            } else {
                vec![MOD_LINEAR]
            }
        })
        .unwrap();
        assert_eq!(choice.format.fourcc, DrmFourcc::Xrgb8888);
        assert_eq!(choice.modifiers, vec![MOD_LINEAR]);
    }

    #[test]
    fn falls_back_to_an_implicit_format() {
        let implicit = PlaneFormats::implicit([DrmFourcc::Xrgb8888 as u32]);
        let choice =
            choose_format(&implicit, FormatPreference::Auto, |_| vec![MOD_LINEAR]).unwrap();
        assert_eq!(choice.format.fourcc, DrmFourcc::Xrgb8888);
        assert!(choice.modifiers.is_empty());
        assert_eq!(choice.plane_modifiers, vec![MOD_INVALID]);

        let nv12 = plane(&[(DrmFourcc::Nv12, &[MOD_LINEAR])]);
        assert!(choose_format(&nv12, FormatPreference::Auto, |_| vec![MOD_LINEAR]).is_none());
    }

    #[test]
    fn parses_preferences() {
        assert_eq!("auto".parse(), Ok(FormatPreference::Auto));
        assert_eq!("8bit".parse(), Ok(FormatPreference::Eight));
        assert_eq!(
            "XRGB2101010".parse(),
            Ok(FormatPreference::Exact(DrmFourcc::Xrgb2101010))
        );
        assert!("rgb565".parse::<FormatPreference>().is_err());
    }

    #[test]
    fn names_modifiers() {
        assert_eq!(modifier_name(MOD_LINEAR), "LINEAR");
        assert!(modifier_name(NV_BL).contains("NVIDIA block-linear: height 4"));
        assert_eq!(fourcc_name(DrmFourcc::Xrgb8888 as u32), "XR24");
    }
}
