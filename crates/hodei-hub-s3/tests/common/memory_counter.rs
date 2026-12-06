//! The counting allocator shared by this suite's binaries: the
//! deterministic memory witness of HSP-406.
//!
//! The product carries no allocator hooks; the TEST binary installs this
//! `#[global_allocator]` and measures the peak extra memory the process
//! holds inside a marked window (`begin` .. `the_peak_extra`). A
//! verification that collects the staged object whole shows up as a peak
//! as big as the object; one that streams it in bounded chunks stays
//! under the bound. Only binaries that declare this module are affected.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);
static BASELINE: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        unsafe {
            let pointer = System.alloc(layout);
            if !pointer.is_null() {
                let current = CURRENT.fetch_add(layout.size(), Ordering::Relaxed) + layout.size();
                PEAK.fetch_max(current, Ordering::Relaxed);
            }
            pointer
        }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        unsafe {
            CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
            System.dealloc(pointer, layout)
        }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        unsafe {
            let moved = System.realloc(pointer, layout, new_size);
            if !moved.is_null() {
                if new_size >= layout.size() {
                    let grown = new_size - layout.size();
                    let current = CURRENT.fetch_add(grown, Ordering::Relaxed) + grown;
                    PEAK.fetch_max(current, Ordering::Relaxed);
                } else {
                    CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
                }
            }
            moved
        }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

/// Starts a window: the peak is rebased on what the process holds right
/// now.
pub fn begin() {
    let current = CURRENT.load(Ordering::Relaxed);
    PEAK.store(current, Ordering::Relaxed);
    BASELINE.store(current, Ordering::Relaxed);
}

/// Ends the window: the highest extra memory the process held at any
/// instant since `begin`, in bytes.
pub fn the_peak_extra() -> usize {
    PEAK.load(Ordering::Relaxed) - BASELINE.load(Ordering::Relaxed)
}

/// The whole-process witness is ONE counter: two tests allocating while
/// another one's window is open would pollute its peak. Every test of a
/// binary that carries this module holds this guard for its whole body,
/// so the windows never overlap, whatever the runner's thread count.
/// A tokio mutex because the holder awaits: a std guard across an await
/// is exactly the interleaving this guard exists to forbid.
pub static SEQUENTIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
