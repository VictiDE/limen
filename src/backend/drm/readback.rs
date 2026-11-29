//! Reading scan-out images back into 8-bit RGBA: for tests (a frame read
//! through a path independent of the one that drew it) and, later, for
//! screenshots of a DRM output.

use anyhow::Context;

use crate::render::capture::RgbaImage;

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
/// the GPU is done.
pub fn read_texture(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    texture: &wgpu::Texture,
    swap_rb: bool,
) -> anyhow::Result<RgbaImage> {
    let (width, height) = (texture.width(), texture.height());
    let row_bytes = width * 4;
    let padded =
        row_bytes.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: Some("scan-out readback"),
        size: u64::from(padded) * u64::from(height),
        usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
        mapped_at_creation: false,
    });
    let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
        label: Some("readback"),
    });
    encoder.copy_texture_to_buffer(
        wgpu::TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: wgpu::Origin3d::ZERO,
            aspect: wgpu::TextureAspect::All,
        },
        wgpu::TexelCopyBufferInfo {
            buffer: &buffer,
            layout: wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    queue.submit([encoder.finish()]);
    let (sender, receiver) = std::sync::mpsc::channel();
    buffer.map_async(wgpu::MapMode::Read, .., move |r| {
        let _ = sender.send(r);
    });
    device
        .poll(wgpu::PollType::wait_indefinitely())
        .context("waiting for the GPU")?;
    receiver
        .recv()
        .context("the readback callback did not run")?
        .context("mapping the readback buffer")?;
    let image = {
        let mapped = buffer
            .get_mapped_range(..)
            .map_err(|e| anyhow::anyhow!("reading the mapped buffer: {e}"))?;
        decode_rows(
            texture.format(),
            swap_rb,
            &mapped,
            padded as usize,
            (width, height),
        )?
    };
    buffer.unmap();
    Ok(image)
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
