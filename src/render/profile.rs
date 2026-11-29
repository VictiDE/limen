//! What frames cost: counters of the work recorded ([`FrameStats`]) and,
//! for benchmarks, the GPU time of each frame from timestamp queries
//! ([`GpuTimer`]).
//!
//! The counters are always on (a few additions per draw). The timer is off
//! unless a benchmark turns it on ([`super::Renderer::enable_gpu_timer`]):
//! reading it back waits for the GPU.

use std::time::Duration;

use super::GpuDevice;

/// Work recorded by the renderer, summed over every frame since it started.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FrameStats {
    /// Frames rendered (outputs and window captures alike).
    pub frames: u64,
    /// Render passes and texture copies.
    pub passes: u64,
    /// Draw calls.
    pub draws: u64,
    /// Pixels drawn: each draw's area on its target, clipped to the target
    /// and its scissor rectangle (an estimate of fragments shaded; copies
    /// count their texels).
    pub pixels: u64,
    /// Bytes of client pixels uploaded (shm buffers).
    pub upload_bytes: u64,
}

impl FrameStats {
    /// The counters from `earlier` to `self`.
    pub fn since(&self, earlier: &FrameStats) -> FrameStats {
        FrameStats {
            frames: self.frames - earlier.frames,
            passes: self.passes - earlier.passes,
            draws: self.draws - earlier.draws,
            pixels: self.pixels - earlier.pixels,
            upload_bytes: self.upload_bytes - earlier.upload_bytes,
        }
    }

    /// One pass.
    pub(crate) fn pass(&mut self) {
        self.passes += 1;
    }

    /// One draw covering `pixels` pixels.
    pub(crate) fn draw(&mut self, pixels: u64) {
        self.draws += 1;
        self.pixels += pixels;
    }
}

/// The area of `rect` (x, y, width, height) inside a target of `size`.
pub(crate) fn clipped_area(rect: [f32; 4], size: (u32, u32)) -> u64 {
    let x0 = rect[0].max(0.0);
    let y0 = rect[1].max(0.0);
    let x1 = (rect[0] + rect[2]).min(size.0 as f32);
    let y1 = (rect[1] + rect[3]).min(size.1 as f32);
    if x1 <= x0 || y1 <= y0 {
        return 0;
    }
    ((x1 - x0).ceil() as u64) * ((y1 - y0).ceil() as u64)
}

/// Slots of the timer: frames recorded before they are read.
const SLOTS: u32 = 32;

/// GPU time per frame, from a timestamp before and after each frame's
/// commands. Only where the device has `TIMESTAMP_QUERY`.
#[derive(Debug)]
pub struct GpuTimer {
    queries: wgpu::QuerySet,
    resolve: wgpu::Buffer,
    readback: wgpu::Buffer,
    /// Nanoseconds per tick.
    period: f64,
    /// Frames recorded and not read yet.
    recorded: u32,
}

impl GpuTimer {
    /// `None` if the device cannot take timestamps.
    pub fn new(gpu: &GpuDevice) -> Option<Self> {
        if !gpu
            .device
            .features()
            .contains(wgpu::Features::TIMESTAMP_QUERY)
        {
            return None;
        }
        let queries = gpu.device.create_query_set(&wgpu::QuerySetDescriptor {
            label: Some("frame timestamps"),
            ty: wgpu::QueryType::Timestamp,
            count: 2 * SLOTS,
        });
        // Resolved queries must start on a 256-byte boundary: one such
        // stride per slot.
        let size = u64::from(SLOTS) * wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT;
        let resolve = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame timestamps"),
            size,
            usage: wgpu::BufferUsages::QUERY_RESOLVE | wgpu::BufferUsages::COPY_SRC,
            mapped_at_creation: false,
        });
        let readback = gpu.device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame timestamps readback"),
            size,
            usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        Some(Self {
            queries,
            resolve,
            readback,
            period: f64::from(gpu.queue.get_timestamp_period()),
            recorded: 0,
        })
    }

    /// Records the start of a frame: an empty compute pass that writes a
    /// timestamp. `false` if every slot is taken (read the timer first).
    pub(crate) fn begin(&self, encoder: &mut wgpu::CommandEncoder) -> bool {
        if self.recorded >= SLOTS {
            return false;
        }
        let index = 2 * self.recorded;
        drop(encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("frame start"),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set: &self.queries,
                beginning_of_pass_write_index: Some(index),
                end_of_pass_write_index: None,
            }),
        }));
        true
    }

    /// Records the end of the frame begun with [`Self::begin`].
    pub(crate) fn end(&mut self, encoder: &mut wgpu::CommandEncoder) {
        let index = 2 * self.recorded + 1;
        drop(encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
            label: Some("frame end"),
            timestamp_writes: Some(wgpu::ComputePassTimestampWrites {
                query_set: &self.queries,
                beginning_of_pass_write_index: None,
                end_of_pass_write_index: Some(index),
            }),
        }));
        encoder.resolve_query_set(
            &self.queries,
            index - 1..index + 1,
            &self.resolve,
            u64::from(self.recorded) * wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT,
        );
        self.recorded += 1;
    }

    /// The GPU time of every frame recorded since the last read, in order.
    /// Waits for the GPU (at most `GPU_WAIT`).
    pub fn read(&mut self, gpu: &GpuDevice) -> anyhow::Result<Vec<Duration>> {
        if self.recorded == 0 {
            return Ok(Vec::new());
        }
        let stride = wgpu::QUERY_RESOLVE_BUFFER_ALIGNMENT;
        let bytes = u64::from(self.recorded) * stride;
        let mut encoder = gpu
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("frame timestamps"),
            });
        encoder.copy_buffer_to_buffer(&self.resolve, 0, &self.readback, 0, bytes);
        let index = gpu.submit([encoder.finish()]);
        let slice = self.readback.slice(..bytes);
        let (send, receive) = std::sync::mpsc::channel();
        slice.map_async(wgpu::MapMode::Read, move |result| {
            let _ = send.send(result);
        });
        super::device::wait_for_gpu(&gpu.device, Some(index), super::device::GPU_WAIT)?;
        receive
            .recv_timeout(super::device::GPU_WAIT)
            .map_err(|_| anyhow::anyhow!("the timestamps were not mapped"))??;
        let times: Vec<Duration> = {
            let data = self
                .readback
                .get_mapped_range(..bytes)
                .map_err(|e| anyhow::anyhow!("reading the timestamps: {e}"))?
                .to_vec();
            let ticks: &[u64] = bytemuck::cast_slice(&data);
            ticks
                .chunks(stride as usize / 8)
                .map(|t| {
                    let ns = t[1].saturating_sub(t[0]) as f64 * self.period;
                    Duration::from_nanos(ns as u64)
                })
                .collect()
        };
        self.readback.unmap();
        self.recorded = 0;
        Ok(times)
    }
}
