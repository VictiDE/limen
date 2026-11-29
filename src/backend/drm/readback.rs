//! Reading scan-out images back into 8-bit RGBA: for tests (a frame read
//! through a path independent of the one that drew it) and, later, for
//! screenshots of a DRM output.

use crate::render::{
    GpuDevice,
    capture::{RgbaImage, read_texture_rows},
};

/// Turns rows of a scan-out format into 8-bit RGBA (straight alpha 255).
/// `swap_rb`: the image holds blue where its format says red (see
/// `ScanoutFormat::swap_rb`).
pub fn decode_rows(
    format: wgpu::TextureFormat,
    swap_rb: bool,
    data: &[u8],
    stride: usize,
    size: (u32, u32),
) -> anyhow::Result<RgbaImage> {
    let (w, h) = (size.0 as usize, size.1 as usize);
    anyhow::ensure!(stride >= w * 4, "stride {stride} too small for width {w}");
    anyhow::ensure!(
        data.len() >= stride * (h - 1) + w * 4,
        "the data is too short"
    );
    let mut pixels = Vec::with_capacity(w * h * 4);
    for y in 0..h {
        let row = &data[y * stride..y * stride + w * 4];
        for px in row.as_chunks::<4>().0 {
            let [mut r, g, mut b] = match format {
                wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb => {
                    [px[2], px[1], px[0]]
                }
                wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb => {
                    [px[0], px[1], px[2]]
                }
                wgpu::TextureFormat::Rgb10a2Unorm => {
                    let word = u32::from_le_bytes(*px);
                    let ten = |shift: u32| {
                        let v = (word >> shift) & 0x3ff;
                        ((v * 255 + 511) / 1023) as u8
                    };
                    [ten(0), ten(10), ten(20)]
                }
                other => anyhow::bail!("cannot decode {other:?}"),
            };
            if swap_rb {
                std::mem::swap(&mut r, &mut b);
            }
            pixels.extend_from_slice(&[r, g, b, 255]);
        }
    }
    Ok(RgbaImage {
        width: size.0,
        height: size.1,
        pixels,
    })
}

/// Copies a texture into memory through wgpu and decodes it. Blocks until
/// the GPU is done, at most `GPU_WAIT`.
pub fn read_texture(
    gpu: &GpuDevice,
    texture: &wgpu::Texture,
    swap_rb: bool,
) -> anyhow::Result<RgbaImage> {
    let rows = read_texture_rows(gpu, texture)?;
    decode_rows(
        texture.format(),
        swap_rb,
        &rows.data,
        rows.stride,
        (texture.width(), texture.height()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_formats() {
        let bgra = [0x10, 0x20, 0x30, 0xff, 1, 2, 3, 0, 0xee, 0xee];
        let img = decode_rows(wgpu::TextureFormat::Bgra8Unorm, false, &bgra, 10, (2, 1)).unwrap();
        assert_eq!(img.pixels, vec![0x30, 0x20, 0x10, 255, 3, 2, 1, 255]);
        // Red 1023, green 512, blue 0 in A2B10G10R10.
        let word: u32 = 1023 | (512 << 10) | (3 << 30);
        let img = decode_rows(
            wgpu::TextureFormat::Rgb10a2Unorm,
            false,
            &word.to_le_bytes(),
            4,
            (1, 1),
        )
        .unwrap();
        assert_eq!(img.pixels, vec![255, 128, 0, 255]);
        let img = decode_rows(
            wgpu::TextureFormat::Rgb10a2Unorm,
            true,
            &word.to_le_bytes(),
            4,
            (1, 1),
        )
        .unwrap();
        assert_eq!(img.pixels, vec![0, 128, 255, 255]);
        assert!(decode_rows(wgpu::TextureFormat::R8Unorm, false, &[0; 4], 4, (1, 1)).is_err());
    }
}
