//! `wl_shm` buffers for the host: the frames of the shm presentation path
//! and the cursor image.

use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use anyhow::Context;
use wayland_client::{
    Dispatch, QueueHandle,
    protocol::{wl_buffer::WlBuffer, wl_shm, wl_shm::WlShm, wl_shm_pool::WlShmPool},
};

/// One `wl_buffer` in its own memfd, mapped.
#[derive(Debug)]
pub struct ShmBuffer {
    pub buffer: WlBuffer,
    pub size: (u32, u32),
    pub stride: u32,
    map: *mut u8,
    len: usize,
    _fd: OwnedFd,
}

impl ShmBuffer {
    /// A buffer of `size` in `format` (4 bytes per pixel); `data` is the
    /// buffer's user data.
    pub fn new<D, U>(
        shm: &WlShm,
        qh: &QueueHandle<D>,
        size: (u32, u32),
        format: wl_shm::Format,
        data: U,
    ) -> anyhow::Result<Self>
    where
        D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, U> + 'static,
        U: Send + Sync + 'static,
    {
        let stride = size.0 * 4;
        let len = stride as usize * size.1 as usize;
        anyhow::ensure!(
            len > 0 && len <= i32::MAX as usize,
            "bad shm buffer size {size:?}"
        );
        // SAFETY: a plain syscall; the name is a NUL-terminated literal.
        let raw = unsafe { libc::memfd_create(c"limen-nested".as_ptr(), libc::MFD_CLOEXEC) };
        anyhow::ensure!(
            raw >= 0,
            "memfd_create: {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `raw` is a new fd that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        // SAFETY: plain syscalls on the fd just made.
        unsafe {
            use std::os::fd::AsRawFd;
            anyhow::ensure!(
                libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) == 0,
                "ftruncate: {}",
                std::io::Error::last_os_error()
            );
        }
        // SAFETY: mapping the whole new file shared, read-write.
        let map = unsafe {
            use std::os::fd::AsRawFd;
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_raw_fd(),
                0,
            )
        };
        anyhow::ensure!(
            map != libc::MAP_FAILED,
            "mmap: {}",
            std::io::Error::last_os_error()
        );
        let pool = shm.create_pool(fd.as_fd(), len as i32, qh, ());
        let buffer = pool.create_buffer(
            0,
            size.0 as i32,
            size.1 as i32,
            stride as i32,
            format,
            qh,
            data,
        );
        // The buffer keeps the memory; the pool is not needed any more.
        pool.destroy();
        Ok(Self {
            buffer,
            size,
            stride,
            map: map.cast(),
            len,
            _fd: fd,
        })
    }

    /// The mapped pixels.
    pub fn data(&mut self) -> &mut [u8] {
        // SAFETY: the mapping is `len` bytes, lives as long as `self`, and
        // `&mut self` keeps it exclusive on this side (the host only reads
        // it, and only while it holds the buffer).
        unsafe { std::slice::from_raw_parts_mut(self.map, self.len) }
    }

    /// Writes rows of `row_bytes` taken `src_stride` apart.
    pub fn write_rows(&mut self, src: &[u8], src_stride: usize) -> anyhow::Result<()> {
        let (stride, height) = (self.stride as usize, self.size.1 as usize);
        let row = (self.size.0 * 4) as usize;
        anyhow::ensure!(
            src.len() >= src_stride * height.saturating_sub(1) + row,
            "the frame is smaller than the buffer"
        );
        let data = self.data();
        for y in 0..height {
            data[y * stride..y * stride + row]
                .copy_from_slice(&src[y * src_stride..y * src_stride + row]);
        }
        Ok(())
    }
}

impl Drop for ShmBuffer {
    fn drop(&mut self) {
        self.buffer.destroy();
        // SAFETY: the mapping was made in `new` with this length.
        unsafe {
            libc::munmap(self.map.cast(), self.len);
        }
    }
}

/// Makes a buffer from straight pixels (`Argb8888` bytes).
pub fn buffer_with<D, U>(
    shm: &WlShm,
    qh: &QueueHandle<D>,
    size: (u32, u32),
    pixels: &[u8],
    data: U,
) -> anyhow::Result<ShmBuffer>
where
    D: Dispatch<WlShmPool, ()> + Dispatch<WlBuffer, U> + 'static,
    U: Send + Sync + 'static,
{
    let mut buffer = ShmBuffer::new(shm, qh, size, wl_shm::Format::Argb8888, data)?;
    buffer
        .write_rows(pixels, (size.0 * 4) as usize)
        .context("writing the buffer")?;
    Ok(buffer)
}
