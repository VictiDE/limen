//! The process's own heap: glibc malloc's counts, for the debug state and
//! the memory tests (`docs/memory.md`).
//!
//! On another libc every function here does nothing and the counts are
//! `None`.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering},
};

use serde_json::{Value, json};

/// The system allocator, counting the bytes Rust holds: what limen's own
/// code (and the Rust crates it uses: smithay, wgpu) has allocated and not
/// freed, apart from what the C libraries in the process hold (the Vulkan
/// driver, libwayland, Mesa's shader compiler), which malloc's counts
/// include. The binary installs it (`main.rs`); so do the memory tests.
/// One relaxed atomic addition per allocation and per free.
pub struct CountingAlloc;

static RUST_LIVE: AtomicUsize = AtomicUsize::new(0);
static COUNTING: AtomicBool = AtomicBool::new(false);

// SAFETY: every call is passed on to the system allocator unchanged; only
// the count is kept beside it.
unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc(layout) };
        if !p.is_null() {
            RUST_LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.alloc_zeroed(layout) };
        if !p.is_null() {
            RUST_LIVE.fetch_add(layout.size(), Ordering::Relaxed);
        }
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the caller's contract, passed on.
        unsafe { System.dealloc(ptr, layout) };
        RUST_LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { System.realloc(ptr, layout, new_size) };
        if !p.is_null() {
            RUST_LIVE.fetch_add(new_size, Ordering::Relaxed);
            RUST_LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        p
    }
}

impl CountingAlloc {
    /// Says that this allocator is the process's (counted from its first
    /// allocation on); call first thing in `main`.
    pub fn installed() {
        COUNTING.store(true, Ordering::Relaxed);
    }
}

/// The bytes Rust holds now ([`CountingAlloc`]); `None` when the process
/// does not count.
pub fn rust_live() -> Option<usize> {
    COUNTING
        .load(Ordering::Relaxed)
        .then(|| RUST_LIVE.load(Ordering::Relaxed))
}

/// What malloc holds now: in use, free but kept, mapped on its own, the
/// arenas' total from the system, and how many arenas there are (glibc's
/// `mallinfo2` and `malloc_info`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MallocCounts {
    /// Bytes in blocks handed out and not yet freed (`uordblks`), not
    /// counting blocks mapped on their own.
    pub in_use: usize,
    /// Bytes free inside the arenas (`fordblks`): kept for later use.
    pub free: usize,
    /// Bytes in blocks mapped on their own (`hblkhd`), all in use.
    pub mapped: usize,
    /// Bytes the arenas took from the system (`arena`).
    pub arenas_bytes: usize,
    /// How many arenas malloc has.
    pub arenas: usize,
}

impl MallocCounts {
    /// Everything handed out: in arenas and mapped on its own.
    pub fn live(&self) -> usize {
        self.in_use + self.mapped
    }

    pub fn json(&self) -> Value {
        json!({
            "in_use": self.in_use,
            "free": self.free,
            "mapped": self.mapped,
            "arenas_bytes": self.arenas_bytes,
            "arenas": self.arenas,
        })
    }
}

/// malloc's counts now, `None` with another libc.
pub fn malloc_counts() -> Option<MallocCounts> {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: mallinfo2 only reads malloc's own counters.
        let m = unsafe { libc::mallinfo2() };
        let mut buf: *mut libc::c_char = std::ptr::null_mut();
        let mut len: libc::size_t = 0;
        // SAFETY: open_memstream allocates the buffer it writes to and hands
        // it over (freed below); malloc_info only writes to the stream.
        let arenas = unsafe {
            let f = libc::open_memstream(&mut buf, &mut len);
            if f.is_null() {
                0
            } else {
                libc::malloc_info(0, f);
                libc::fclose(f);
                let text = std::slice::from_raw_parts(buf as *const u8, len);
                let n = String::from_utf8_lossy(text).matches("<heap nr=").count();
                libc::free(buf.cast());
                n
            }
        };
        Some(MallocCounts {
            in_use: m.uordblks,
            free: m.fordblks,
            mapped: m.hblkhd,
            arenas_bytes: m.arena,
            arenas,
        })
    }
    #[cfg(not(all(target_os = "linux", target_env = "gnu")))]
    None
}

/// Gives malloc's free pages back to the system (`malloc_trim`).
pub fn trim() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    // SAFETY: it only gives back free pages; glibc's malloc is safe from any
    // thread.
    unsafe {
        libc::malloc_trim(0);
    }
}

/// The debug state's `memory`: malloc's counts (null with another libc)
/// and the bytes Rust holds (`rust_live`, null when not counted).
pub fn debug_json() -> Value {
    let mut value = malloc_counts().map_or_else(|| json!({}), |c| c.json());
    value["rust_live"] = json!(rust_live());
    value
}

#[cfg(test)]
mod tests {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    #[test]
    fn the_counts_see_a_block_in_use_and_trim_keeps_it() {
        // Other tests allocate on other threads meanwhile: only what holds
        // whatever they do.
        let block = vec![7u8; 64 << 10];
        let counts = super::malloc_counts().unwrap();
        assert!(counts.arenas >= 1);
        assert!(counts.live() >= 64 << 10);
        assert!(counts.arenas_bytes >= counts.in_use);
        super::trim();
        assert_eq!(
            block.iter().map(|&b| b as usize).sum::<usize>(),
            7 * (64 << 10)
        );
    }
}
