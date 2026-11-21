//! The kernel heap.
//!
//! One pool of memory serves everything: ordinary allocations, page tables,
//! and the page frames behind `vm` mappings.
//!
//! Most of what asks for memory has no plan for being refused, and running
//! out is the kernel's end. What the guest program sizes does have a plan,
//! which is to refuse the guest, and asks `spare` first so that this happens
//! before the kernel itself is cornered.

use crate::platform::Region;
use alloc::alloc::{GlobalAlloc, Layout};
use alloc::vec::Vec;
use arrayvec::ArrayVec;
use core::sync::atomic::{AtomicUsize, Ordering};
use dlmalloc::Dlmalloc;
use spin::Mutex;

/// dlmalloc's source of memory: the free regions the kernel was given at
/// boot. Each is handed over whole, the largest that has not been yet, when
/// the allocator has run out of what it has.
struct Arena;

static ARENA: Mutex<ArrayVec<Region, 16>> = Mutex::new(ArrayVec::new_const());

unsafe impl dlmalloc::Allocator for Arena {
    fn alloc(&self, size: usize) -> (*mut u8, usize, u32) {
        let mut regions = ARENA.lock();
        // Largest first, so the first is the one to give if any will do. One
        // too small for what is wanted now waits for a smaller request.
        match regions.iter().position(|region| region.size >= size) {
            Some(index) => {
                let region = regions.remove(index);
                (region.start as *mut u8, region.size, 0)
            }
            None => (core::ptr::null_mut(), 0, 0),
        }
    }

    fn remap(&self, _ptr: *mut u8, _old: usize, _new: usize, _can_move: bool) -> *mut u8 {
        core::ptr::null_mut()
    }

    fn free_part(&self, _ptr: *mut u8, _old: usize, _new: usize) -> bool {
        false
    }

    fn free(&self, _ptr: *mut u8, _size: usize) -> bool {
        false
    }

    fn can_release_part(&self, _flags: u32) -> bool {
        false
    }

    fn allocates_zeros(&self) -> bool {
        false
    }

    fn page_size(&self) -> usize {
        4096
    }
}

struct Heap(Mutex<Dlmalloc<Arena>>);

#[global_allocator]
static HEAP: Heap = Heap(Mutex::new(Dlmalloc::new_with_allocator(Arena)));

/// How large the heap is, and how much of it is handed out, in bytes.
static SIZE: AtomicUsize = AtomicUsize::new(0);
static USED: AtomicUsize = AtomicUsize::new(0);

/// How much of the heap is kept from what the guest program sizes: its
/// memory, its files, its sockets' buffers. A guest that takes all it can
/// get is told no while the kernel still has this much to work with.
const RESERVE: usize = 4 << 20;

/// Whether `size` bytes can go to something the guest program decides the
/// size of. Whoever asks goes on to allocate, and may still be refused: the
/// heap can have the room without having it in one piece.
pub fn spare(size: usize) -> bool {
    let free = SIZE
        .load(Ordering::Relaxed)
        .saturating_sub(USED.load(Ordering::Relaxed));
    free.saturating_sub(RESERVE) >= size
}

/// `size` zeroed bytes for something the guest program decides the size of,
/// if they can be spared.
pub fn buffer(size: usize) -> Option<Vec<u8>> {
    if !spare(size) {
        return None;
    }
    let mut buffer = Vec::new();
    buffer.try_reserve_exact(size).ok()?;
    buffer.resize(size, 0);
    Some(buffer)
}

/// The size of the last request that was refused, or zero.
static REFUSED: AtomicUsize = AtomicUsize::new(0);

/// Notes a request of `size` bytes that got `memory`.
fn noting(size: usize, memory: *mut u8) -> *mut u8 {
    if memory.is_null() {
        REFUSED.store(size, Ordering::Relaxed);
    }
    memory
}

/// The size of the last request the heap refused, if it has refused any.
/// Whoever asked may have had a plan for that, or may be about to panic.
pub fn refused() -> Option<usize> {
    Some(REFUSED.load(Ordering::Relaxed)).filter(|size| *size != 0)
}

unsafe impl GlobalAlloc for Heap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let memory = noting(layout.size(), unsafe {
            self.0.lock().malloc(layout.size(), layout.align())
        });
        if !memory.is_null() {
            USED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        memory
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let memory = noting(layout.size(), unsafe {
            self.0.lock().calloc(layout.size(), layout.align())
        });
        if !memory.is_null() {
            USED.fetch_add(layout.size(), Ordering::Relaxed);
        }
        memory
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let memory = noting(new_size, unsafe {
            self.0
                .lock()
                .realloc(ptr, layout.size(), layout.align(), new_size)
        });
        if !memory.is_null() {
            USED.fetch_add(new_size, Ordering::Relaxed);
            USED.fetch_sub(layout.size(), Ordering::Relaxed);
        }
        memory
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { self.0.lock().free(ptr, layout.size(), layout.align()) }
        USED.fetch_sub(layout.size(), Ordering::Relaxed);
    }
}

/// Gives `regions` to the allocator, largest first.
///
/// # Safety
///
/// The regions must be unused RAM, apart from each other, and must not be
/// used for anything else afterwards. May only be called once.
pub unsafe fn init(regions: ArrayVec<Region, 16>) {
    SIZE.store(
        regions.iter().map(|region| region.size).sum(),
        Ordering::Relaxed,
    );
    *ARENA.lock() = regions;
}
