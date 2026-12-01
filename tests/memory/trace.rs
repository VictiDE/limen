//! The test's allocator: [`limen::heap::CountingAlloc`], and with
//! `LIMEN_MEMORY_TRACE=1` every Rust allocation made after [`arm`]
//! remembered with its backtrace until it is freed, so that what is still
//! live at the end is said grouped by where it was made ([`report`]).
//! Slow (a backtrace per allocation); for finding what a failing run
//! keeps.

use std::{
    alloc::{GlobalAlloc, Layout},
    backtrace::Backtrace,
    cell::Cell,
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
};

use limen::heap::CountingAlloc;

pub struct Traced;

static ARMED: AtomicBool = AtomicBool::new(false);
static EVER: AtomicBool = AtomicBool::new(false);
type Live = HashMap<usize, (usize, Backtrace)>;
static LIVE: Mutex<Option<Live>> = Mutex::new(None);

thread_local! {
    static INSIDE: Cell<bool> = const { Cell::new(false) };
}

/// Whether this run traces (`LIMEN_MEMORY_TRACE=1`).
pub fn wanted() -> bool {
    std::env::var("LIMEN_MEMORY_TRACE").as_deref() == Ok("1")
}

fn noted(ptr: *mut u8, size: usize) {
    if ptr.is_null() || !ARMED.load(Relaxed) {
        return;
    }
    let _ = INSIDE.try_with(|inside| {
        if inside.get() {
            return;
        }
        inside.set(true);
        let bt = Backtrace::force_capture();
        if let Ok(mut live) = LIVE.lock() {
            live.get_or_insert_with(HashMap::new)
                .insert(ptr as usize, (size, bt));
        }
        inside.set(false);
    });
}

fn gone(ptr: *mut u8) {
    if !EVER.load(Relaxed) {
        return;
    }
    let _ = INSIDE.try_with(|inside| {
        if inside.get() {
            return;
        }
        inside.set(true);
        if let Ok(mut live) = LIVE.lock()
            && let Some(map) = live.as_mut()
        {
            map.remove(&(ptr as usize));
        }
        inside.set(false);
    });
}

// SAFETY: every call goes to the counting allocator unchanged.
unsafe impl GlobalAlloc for Traced {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { CountingAlloc.alloc(layout) };
        noted(p, layout.size());
        p
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { CountingAlloc.alloc_zeroed(layout) };
        noted(p, layout.size());
        p
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        gone(ptr);
        // SAFETY: the caller's contract, passed on.
        unsafe { CountingAlloc.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller's contract, passed on.
        let p = unsafe { CountingAlloc.realloc(ptr, layout, size) };
        if !p.is_null() {
            gone(ptr);
            noted(p, size);
        }
        p
    }
}

/// From now on, allocations are remembered (when [`wanted`]).
pub fn arm() {
    if !wanted() {
        return;
    }
    *LIVE.lock().unwrap() = Some(HashMap::new());
    EVER.store(true, Relaxed);
    ARMED.store(true, Relaxed);
}

/// The frames that say where: the allocator's own and std's left out.
fn place(bt: &Backtrace) -> String {
    let text = bt.to_string();
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((_, name)) = line.trim().split_once(": ") else {
            continue;
        };
        if name.starts_with("std::")
            || name.contains("trace::")
            || name.starts_with("__rust")
            || name.starts_with("alloc::")
            || name.starts_with("<alloc::")
            || name.starts_with("core::")
            || name.starts_with("<core::")
            || name.contains("CountingAlloc")
        {
            continue;
        }
        out.push(name.to_owned());
        if out.len() == 16 {
            break;
        }
    }
    out.join("\n    ")
}

/// Says on stderr what is still live since [`arm`], grouped by where it was
/// made, the largest first.
pub fn report() {
    if !wanted() {
        return;
    }
    ARMED.store(false, Relaxed);
    INSIDE.with(|i| i.set(true));
    let taken = LIVE.lock().unwrap().take().unwrap_or_default();
    let mut by: HashMap<String, (usize, usize)> = HashMap::new();
    for (size, bt) in taken.values() {
        let e = by.entry(place(bt)).or_default();
        e.0 += size;
        e.1 += 1;
    }
    let mut all: Vec<_> = by.into_iter().collect();
    all.sort_by_key(|a| std::cmp::Reverse(a.1.0));
    let total: usize = all.iter().map(|a| a.1.0).sum();
    eprintln!(
        "memory trace · live since armed: {total} bytes in {} blocks, {} places",
        taken.len(),
        all.len()
    );
    for (place, (bytes, n)) in all.iter().take(30) {
        eprintln!("memory trace · {bytes} bytes in {n} blocks\n    {place}");
    }
    INSIDE.with(|i| i.set(false));
}
