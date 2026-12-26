//! Process-wide counters for dedicated allocation passes in diagnostic binaries.
//! Requested bytes include reallocation requests and do not represent peak RSS.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

static COUNT_ALLOCATIONS: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicU64 = AtomicU64::new(0);
static ALLOCATED_BYTES: AtomicU64 = AtomicU64::new(0);
static DEALLOCATIONS: AtomicU64 = AtomicU64::new(0);

struct CountingAllocator;

fn record_allocation(pointer: *mut u8, bytes: usize) {
    if !pointer.is_null() && COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
        ALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        ALLOCATED_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

// SAFETY: every operation delegates to System with exactly the caller's pointer,
// layout and size. Counters perform no allocation and do not alter the result.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller provides a valid allocation layout.
        let pointer = unsafe { System.alloc(layout) };
        record_allocation(pointer, layout.size());
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller provides a valid allocation layout.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        record_allocation(pointer, layout.size());
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        if COUNT_ALLOCATIONS.load(Ordering::Relaxed) {
            DEALLOCATIONS.fetch_add(1, Ordering::Relaxed);
        }
        // SAFETY: allocations are delegated to System, preserving its contract.
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // SAFETY: the caller supplies the original layout and valid new size.
        let result = unsafe { System.realloc(pointer, layout, size) };
        record_allocation(result, size);
        result
    }
}

#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;

pub fn begin() {
    for counter in [&ALLOCATIONS, &ALLOCATED_BYTES, &DEALLOCATIONS] {
        counter.store(0, Ordering::Relaxed);
    }
    COUNT_ALLOCATIONS.store(true, Ordering::Relaxed);
}

/// Allocation + reallocation calls, requested bytes and deallocation calls.
pub fn finish() -> [u64; 3] {
    COUNT_ALLOCATIONS.store(false, Ordering::Relaxed);
    [&ALLOCATIONS, &ALLOCATED_BYTES, &DEALLOCATIONS].map(|counter| counter.load(Ordering::Relaxed))
}
