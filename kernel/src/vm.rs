//! Virtual memory beyond the identity map.
//!
//! This provides what `mmap`, `mprotect` and `munmap` provide on a hosted
//! OS: address ranges that can be reserved without being backed, then given
//! memory and permissions page by page. The runtime uses it for linear
//! memories (a large reservation of which only a prefix is accessible, the
//! rest being the guard region whose faults become wasm traps) and for
//! compiled code.
//!
//! Pages get memory as soon as they become accessible, not on first touch.
//!
//! Memory is handed out a block (2 MiB) at a time: the first page to become
//! accessible in a block of addresses claims a block of memory for all of
//! them. Once every page of the block is accessible in the same way, the
//! block is mapped as one, which is what makes a large linear memory cheap
//! for the CPU to find its way around. The price is that a mapping holds up
//! to a block more than it uses.

use crate::arch::paging::{self, Access, BLOCK_SIZE, PAGE_SIZE};
use alloc::alloc::{Layout, alloc};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

/// Reservations are carved out of this range, far above any RAM.
pub const BASE: usize = 0x0100_0000_0000;
const LIMIT: usize = 0x8000_0000_0000;

/// How many blocks of memory to ask the heap for at once.
///
/// The heap keeps its notes between allocations, so it cannot put two blocks
/// back to back: asked for one at a time, it would leave a gap the size of a
/// block after each. Asked for a run, it leaves one gap per run.
const RUN: usize = 8;

struct State {
    /// Next unreserved address. Reservations are never reused: the range
    /// holds thousands of maximum-size linear memories.
    next: usize,
    /// The block of memory behind each block of addresses that has one.
    backing: BTreeMap<usize, usize>,
    /// Blocks of memory that back nothing at the moment. They do not go back
    /// to the heap, which could only take a run back whole.
    spare: Vec<usize>,
}

static STATE: Mutex<State> = Mutex::new(State {
    next: BASE,
    backing: BTreeMap::new(),
    spare: Vec::new(),
});

#[derive(Debug)]
pub struct OutOfMemory;

impl State {
    fn take_block(&mut self) -> Result<usize, OutOfMemory> {
        if self.spare.is_empty() {
            // A heap too crowded for a run may still have room for one.
            for count in [RUN, 1] {
                if !crate::heap::spare(count * BLOCK_SIZE) {
                    continue;
                }
                let layout = Layout::from_size_align(count * BLOCK_SIZE, BLOCK_SIZE).unwrap();
                // SAFETY: the layout has a non-zero size.
                let run = unsafe { alloc(layout) } as usize;
                if run != 0 {
                    // Lowest last, so that it is the first to be taken.
                    self.spare
                        .extend((0..count).rev().map(|index| run + index * BLOCK_SIZE));
                    break;
                }
            }
        }
        let block = self.spare.pop();
        if block.is_none() {
            EXHAUSTED.store(true, Ordering::Relaxed);
        }
        block.ok_or(OutOfMemory)
    }
}

static EXHAUSTED: AtomicBool = AtomicBool::new(false);

/// Whether the runtime has ever been refused memory.
pub fn exhausted() -> bool {
    EXHAUSTED.load(Ordering::Relaxed)
}

/// Reserves `size` bytes of address space, with nothing accessible.
pub fn reserve(size: usize) -> Result<usize, OutOfMemory> {
    // Whole blocks, so that no two reservations share one.
    let size = size
        .checked_next_multiple_of(BLOCK_SIZE)
        .ok_or(OutOfMemory)?;
    let mut state = STATE.lock();
    let start = state.next;
    let end = start.checked_add(size).filter(|end| *end <= LIMIT);
    state.next = end.ok_or(OutOfMemory)?;
    Ok(start)
}

/// Sets the access of every page in the range, backing pages that become
/// accessible for the first time with zeroed memory. Contents are kept.
pub fn protect(start: usize, size: usize, access: Access) -> Result<(), OutOfMemory> {
    let end = start + size;
    let mut state = STATE.lock();
    let mut result = Ok(());
    let mut va = start;
    while va < end {
        let block = va & !(BLOCK_SIZE - 1);
        let until = end.min(block + BLOCK_SIZE);
        let memory = match state.backing.get(&block) {
            Some(memory) => *memory,
            // Nothing to take away from where nothing was ever given.
            None if access == Access::None => {
                let backed = state.backing.range(block..end).next();
                va = backed.map_or(end, |(next, _)| *next);
                continue;
            }
            None => match state.take_block() {
                Ok(memory) => {
                    state.backing.insert(block, memory);
                    memory
                }
                Err(error) => {
                    result = Err(error);
                    break;
                }
            },
        };
        // SAFETY: the pages are in a reservation, in the block that `memory`
        // was claimed for.
        unsafe { cover(block, memory, va..until, access) };
        va = until;
    }
    paging::flush_tlb();
    if access == Access::ReadExecute {
        paging::sync_icache(start, size);
    }
    result
}

/// Sets the access of `pages`, which all lie in the block of addresses at
/// `block`, backed by the block of memory at `memory`.
unsafe fn cover(block: usize, memory: usize, pages: Range<usize>, access: Access) {
    let whole = pages.len() == BLOCK_SIZE;
    if access == Access::None {
        // SAFETY: as the caller promises. Pages that never had memory stay
        // without, so that they still start out as zeros.
        unsafe {
            paging::split(block);
            for page in pages.step_by(PAGE_SIZE) {
                if let Some(frame) = paging::frame(page) {
                    paging::set(page, frame, access);
                }
            }
        }
        return;
    }

    for page in pages.clone().step_by(PAGE_SIZE) {
        if paging::frame(page).is_none() {
            // SAFETY: this part of the block of memory belongs to this page,
            // which nothing can reach yet.
            unsafe { ((memory + (page - block)) as *mut u8).write_bytes(0, PAGE_SIZE) };
        }
    }
    // SAFETY: as the caller promises.
    unsafe {
        if whole {
            paging::set_block(block, memory, access);
        } else {
            paging::split(block);
            for page in pages.step_by(PAGE_SIZE) {
                paging::set(page, memory + (page - block), access);
            }
            paging::merge(block);
        }
    }
}

/// Returns the range to its reserved, unbacked state.
pub fn release(start: usize, size: usize) {
    let end = start + size;
    let mut state = STATE.lock();
    let mut from = start & !(BLOCK_SIZE - 1);
    while from < end {
        let Some((&block, &memory)) = state.backing.range(from..end).next() else {
            break;
        };
        from = block + BLOCK_SIZE;
        let pages = start.max(block)..end.min(block + BLOCK_SIZE);
        // SAFETY: the block of memory was claimed for this block of
        // addresses, and nothing can reach a page once its entry is gone.
        unsafe {
            if pages.len() < BLOCK_SIZE {
                paging::split(block);
                for page in pages.step_by(PAGE_SIZE) {
                    paging::clear(page);
                }
                // The memory is spare only when no page is left that has
                // some of it.
                if (block..block + BLOCK_SIZE)
                    .step_by(PAGE_SIZE)
                    .any(|page| paging::frame(page).is_some())
                {
                    continue;
                }
            }
            paging::clear_block(block);
        }
        state.backing.remove(&block);
        state.spare.push(memory);
    }
    paging::flush_tlb();
}
