//! Reading frames back: screenshots for tests now, screencopy and the portal
//! later (those will hand out GPU images instead of copying through memory).

use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::File,
    io::BufWriter,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use anyhow::Context;

use super::{GpuDevice, device::GPU_WAIT};

/// An 8-bit RGBA image, rows top to bottom, no padding. Colour values are
/// sRGB-encoded, alpha is straight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}

impl RgbaImage {
    pub fn pixel(&self, x: u32, y: u32) -> [u8; 4] {
        assert!(
            x < self.width && y < self.height,
            "pixel ({x}, {y}) is outside the image"
        );
        let i = ((y * self.width + x) * 4) as usize;
        self.pixels[i..i + 4].try_into().unwrap()
    }

    /// Writes the image as a PNG. The file appears whole or not at all
    /// (written beside it under a unique name, then renamed), so a reader,
    /// or another process saving to the same path, never sees half of it.
    pub fn save_png(&self, path: &Path) -> anyhow::Result<()> {
        static SAVES: AtomicU64 = AtomicU64::new(0);
        if let Some(dir) = path.parent() {
            private_dir(dir)?;
        }
        let mut partial = path.as_os_str().to_owned();
        partial.push(format!(
            ".{}-{}.partial",
            std::process::id(),
            SAVES.fetch_add(1, Ordering::Relaxed)
        ));
        let partial = PathBuf::from(partial);
        let written = self.write_png(&partial).and_then(|()| {
            std::fs::rename(&partial, path)
                .with_context(|| format!("renaming {} to {}", partial.display(), path.display()))
        });
        if written.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        written
    }

    fn write_png(&self, path: &Path) -> anyhow::Result<()> {
        // Screen contents: readable by the user only, and a new file (no
        // symlink followed), whatever the umask.
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("creating {}", path.display()))?;
        let mut encoder = png::Encoder::new(BufWriter::new(file), self.width, self.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_source_srgb(png::SrgbRenderingIntent::Perceptual);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(&self.pixels)?;
        writer.finish()?;
        Ok(())
    }

    pub fn load_png(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut decoder = png::Decoder::new(std::io::BufReader::new(file));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info()?;
        let mut buf = vec![0; reader.output_buffer_size().context("image too large")?];
        let info = reader.next_frame(&mut buf)?;
        buf.truncate(info.buffer_size());
        let pixels = match info.color_type {
            png::ColorType::Rgba => buf,
            png::ColorType::Rgb => buf
                .as_chunks::<3>()
                .0
                .iter()
                .flat_map(|p| [p[0], p[1], p[2], 255])
                .collect(),
            other => anyhow::bail!("{}: unsupported PNG colour type {other:?}", path.display()),
        };
        Ok(Self {
            width: info.width,
            height: info.height,
            pixels,
        })
    }
}

/// Copies an `Rgba8Unorm` or `Rgba8UnormSrgb` texture into memory. Blocks
/// until the GPU is done, at most [`GPU_WAIT`]; fails after that.
pub fn read_rgba_texture(gpu: &GpuDevice, texture: &wgpu::Texture) -> anyhow::Result<RgbaImage> {
    anyhow::ensure!(
        matches!(
            texture.format(),
            wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Rgba8UnormSrgb
        ),
        "cannot read back a {:?} texture",
        texture.format()
    );
    let (width, height) = (texture.width(), texture.height());
    let row_bytes = (width * 4) as usize;
    let rows = read_texture_rows(gpu, texture)?;
    let mut pixels = Vec::with_capacity(row_bytes * height as usize);
    for row in rows.data.chunks_exact(rows.stride) {
        pixels.extend_from_slice(&row[..row_bytes]);
    }
    Ok(RgbaImage {
        width,
        height,
        pixels,
    })
}

/// The rows of a texture with 4- or 8-byte texels, as copied out of the
/// GPU.
#[derive(Debug, Clone)]
pub struct TextureRows {
    pub data: Vec<u8>,
    /// Bytes from one row to the next (padded to wgpu's copy alignment).
    pub stride: usize,
}

/// Copies a texture with 4- or 8-byte texels (`COPY_SRC` usage) into
/// memory. Blocks until the GPU is done, at most [`GPU_WAIT`]; fails after
/// that.
pub fn read_texture_rows(gpu: &GpuDevice, texture: &wgpu::Texture) -> anyhow::Result<TextureRows> {
    let texel = texture.format().block_copy_size(None);
    anyhow::ensure!(
        matches!(texel, Some(4 | 8)),
        "cannot read back a {:?} texture",
        texture.format()
    );
    let (width, height) = (texture.width(), texture.height());
    let row_bytes = width * texel.unwrap();
    let padded_row =
        row_bytes.div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT) * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;

    let buffer = crate::render::accounting::buffer(
        &gpu.device,
        crate::render::accounting::Kind::Debug,
        "screenshot",
        "frame readback",
        &wgpu::BufferDescriptor {
            label: None,
            size: u64::from(padded_row) * u64::from(height),
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        },
    );
    let mut encoder = gpu
        .device
        .create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame readback"),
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
                bytes_per_row: Some(padded_row),
                rows_per_image: Some(height),
            },
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let copy = gpu.submit([encoder.finish()]);

    let (sender, receiver) = std::sync::mpsc::channel();
    // `map_async` submits only to flush pending writes to this buffer
    // (`Queue::write_buffer`), which a readback buffer never has, so it
    // needs no submission lock.
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        let _ = sender.send(result);
    });
    let started = std::time::Instant::now();
    gpu.wait_for(Some(copy), GPU_WAIT)
        .context("reading a frame back")?;
    // The wait usually runs the map callback itself, but on a device that
    // other threads poll too (tests share one), one of them may have taken
    // the callback and not called it yet.
    receiver
        .recv_timeout(GPU_WAIT.saturating_sub(started.elapsed()))
        .context("the readback callback did not run")?
        .context("mapping the readback buffer")?;

    let data = buffer
        .get_mapped_range(..)
        .map_err(|e| anyhow::anyhow!("reading the mapped buffer: {e}"))?
        .to_vec();
    buffer.unmap();
    Ok(TextureRows {
        data,
        stride: padded_row as usize,
    })
}

/// Makes `dir` (and its parents) where it is missing, mode 0700 for those
/// made here.
pub fn private_dir(dir: &Path) -> anyhow::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
        .with_context(|| format!("creating {}", dir.display()))
}

/// Writes `contents` to a new file `path`, mode 0600.
pub fn write_private(path: &Path, contents: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    let _ = std::fs::remove_file(path);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(contents)?;
    Ok(())
}
