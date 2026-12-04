//! Mappings for address ranges outside the identity map, a page or a block
//! of pages at a time.
//!
//! This is the architecture's half of `crate::vm`: it reads and writes
//! entries of the live page tables and knows nothing about policy.
//!
//! A block is what one entry of the table above the last maps. It holds
//! either a table of pages or, when every page in it is mapped alike to one
//! stretch of memory, that stretch directly (a "large page"), which costs the
//! CPU one entry in its cache of translations where the pages cost 512.

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use core::arch::asm;
use core::sync::atomic::{AtomicUsize, Ordering};

pub const PAGE_SIZE: usize = 4096;
const ENTRIES: usize = 512;
pub const BLOCK_SIZE: usize = ENTRIES * PAGE_SIZE;

/// What a mapped page may be used for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// Not accessible, but the page keeps its frame and contents.
    None,
    Read,
    ReadWrite,
    ReadExecute,
}

const PRESENT: u64 = 1 << 0;
const WRITABLE: u64 = 1 << 1;
/// Above the last level: the entry maps memory itself, not a table.
const LARGE: u64 = 1 << 7;
const NO_EXECUTE: u64 = 1 << 63;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

const TABLE_LAYOUT: Layout = match Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
    Ok(layout) => layout,
    Err(_) => panic!(),
};

/// The bits of an entry that grant `access` to a page. A block's entry has
/// LARGE as well.
fn attributes(access: Access) -> u64 {
    match access {
        // Not present, so the remaining bits are free to remember the frame.
        Access::None => 0,
        Access::Read => PRESENT | NO_EXECUTE,
        Access::ReadWrite => PRESENT | WRITABLE | NO_EXECUTE,
        Access::ReadExecute => PRESENT,
    }
}

/// Device registers that lie beyond the identity map are given addresses
/// from here on: above where the identity map can reach, below what `vm`
/// hands out.
const DEVICE_WINDOW: usize = 0x00c0_0000_0000;
/// The boot code's identity map covers everything below this, RAM or not.
const IDENTITY_FOR_DEVICES: usize = 1 << 32;

static NEXT_DEVICE_ADDRESS: AtomicUsize = AtomicUsize::new(DEVICE_WINDOW);

/// Gives an address at which the `len` bytes of device registers at the
/// physical address `start` can be reached.
///
/// # Safety
///
/// The range must be device registers, and nothing else.
pub unsafe fn map_device(start: usize, len: usize) -> usize {
    if start + len <= IDENTITY_FOR_DEVICES {
        return start;
    }
    let first = start & !(PAGE_SIZE - 1);
    let pages = (start + len - first).div_ceil(PAGE_SIZE);
    let va = NEXT_DEVICE_ADDRESS.fetch_add(pages * PAGE_SIZE, Ordering::Relaxed);
    for page in 0..pages {
        // SAFETY: the window is this function's, and no block in it is ever
        // mapped as one. Nothing was mapped here before, so the CPU has no
        // translation to forget.
        unsafe {
            set(
                va + page * PAGE_SIZE,
                first + page * PAGE_SIZE,
                Access::ReadWrite,
            )
        };
    }
    va + (start - first)
}

fn root() -> *mut u64 {
    let cr3: u64;
    // SAFETY: reading the page table base has no side effects.
    unsafe { asm!("mov {}, cr3", out(reg) cr3, options(nomem, nostack)) };
    (cr3 & ADDRESS) as *mut u64
}

fn new_table() -> *mut u64 {
    // SAFETY: the layout has a non-zero size.
    let table = unsafe { alloc_zeroed(TABLE_LAYOUT) };
    assert!(!table.is_null(), "out of memory for page tables");
    table.cast()
}

/// Returns the entry for the block around `va`, creating the tables above it
/// if `create` is set.
unsafe fn block_entry(va: usize, create: bool) -> Option<*mut u64> {
    let mut table = root();
    for level in 0..2 {
        let index = (va >> (39 - 9 * level)) & 0x1ff;
        let entry = unsafe { table.add(index) };
        let value = unsafe { entry.read() };
        table = if value & PRESENT == 0 {
            if !create {
                return None;
            }
            let next = new_table();
            // Permissions are decided where memory is mapped, so the levels
            // above allow everything.
            unsafe { entry.write(next as u64 | PRESENT | WRITABLE) };
            next
        } else {
            assert!(value & LARGE == 0, "{va:#x} is inside the identity map");
            (value & ADDRESS) as *mut u64
        };
    }
    Some(unsafe { table.add((va >> 21) & 0x1ff) })
}

/// The table of pages a block's entry points to, if it does.
fn pages_of(block: u64) -> Option<*mut u64> {
    (block & (PRESENT | LARGE) == PRESENT).then_some((block & ADDRESS) as *mut u64)
}

/// Returns the entry for the page at `va`, creating the tables above it if
/// `create` is set. `None` also if the page's block is mapped as one.
unsafe fn page_entry(va: usize, create: bool) -> Option<*mut u64> {
    let entry = unsafe { block_entry(va, create) }?;
    let value = unsafe { entry.read() };
    let table = match pages_of(value) {
        Some(table) => table,
        None if value == 0 && create => {
            let table = new_table();
            unsafe { entry.write(table as u64 | PRESENT | WRITABLE) };
            table
        }
        None => return None,
    };
    Some(unsafe { table.add((va >> 12) & 0x1ff) })
}

/// The frame the page at `va` has, accessible or not.
pub fn frame(va: usize) -> Option<usize> {
    // SAFETY: only reads the live tables.
    unsafe {
        let block = block_entry(va, false)?.read();
        let frame = match pages_of(block) {
            Some(table) => table.add((va >> 12) & 0x1ff).read() & ADDRESS,
            None if block & PRESENT != 0 => {
                (block & ADDRESS) + (va & (BLOCK_SIZE - 1) & !(PAGE_SIZE - 1)) as u64
            }
            None => 0,
        };
        (frame != 0).then_some(frame as usize)
    }
}

/// Maps the page at `va` to `frame`.
///
/// # Safety
///
/// `va` must lie outside the identity map, in a block that is not mapped as
/// one, and `frame` must be a page of RAM owned by this mapping. The caller
/// flushes the TLB afterwards.
pub unsafe fn set(va: usize, frame: usize, access: Access) {
    let entry = unsafe { page_entry(va, true) }.expect("the page is inside a block");
    unsafe { entry.write(frame as u64 | attributes(access)) };
}

/// Removes the page at `va`.
///
/// # Safety
///
/// As for [`set`].
pub unsafe fn clear(va: usize) {
    if let Some(entry) = unsafe { page_entry(va, false) } {
        unsafe { entry.write(0) };
    }
}

/// Maps the whole block at `va` to the block of memory at `frame`, in place
/// of whatever pages were mapped there.
///
/// # Safety
///
/// `va` must be the start of a block outside the identity map, `frame` a
/// block of RAM owned by this mapping, and `access` not `None`. The caller
/// flushes the TLB afterwards.
pub unsafe fn set_block(va: usize, frame: usize, access: Access) {
    unsafe {
        let entry = block_entry(va, true).unwrap();
        let pages = pages_of(entry.read());
        entry.write(frame as u64 | attributes(access) | LARGE);
        if let Some(table) = pages {
            // The table is memory again, so no translation may go through
            // it any more.
            flush_tlb();
            dealloc(table.cast(), TABLE_LAYOUT);
        }
    }
}

/// Removes everything mapped in the block at `va`.
///
/// # Safety
///
/// As for [`set_block`].
pub unsafe fn clear_block(va: usize) {
    unsafe {
        let Some(entry) = block_entry(va, false) else {
            return;
        };
        let pages = pages_of(entry.read());
        entry.write(0);
        if let Some(table) = pages {
            flush_tlb();
            dealloc(table.cast(), TABLE_LAYOUT);
        }
    }
}

/// Maps the block at `va` page by page if it is mapped as one, to the same
/// memory and with the same access, so that pages in it can be changed.
///
/// # Safety
///
/// `va` must be the start of a block outside the identity map. The caller
/// flushes the TLB afterwards.
pub unsafe fn split(va: usize) {
    unsafe {
        let Some(entry) = block_entry(va, false) else {
            return;
        };
        let block = entry.read();
        if block & (PRESENT | LARGE) != PRESENT | LARGE {
            return;
        }
        let table = new_table();
        for index in 0..ENTRIES {
            table
                .add(index)
                .write((block & !LARGE) + (index * PAGE_SIZE) as u64);
        }
        entry.write(table as u64 | PRESENT | WRITABLE);
    }
}

/// Maps the block at `va` as one if its pages allow: every one accessible in
/// the same way, and their frames one block of memory in order.
///
/// # Safety
///
/// As for [`split`].
pub unsafe fn merge(va: usize) {
    unsafe {
        let Some(entry) = block_entry(va, false) else {
            return;
        };
        let Some(table) = pages_of(entry.read()) else {
            return;
        };
        let first = table.read();
        let alike = first & PRESENT != 0
            && first & ADDRESS & (BLOCK_SIZE as u64 - 1) == 0
            && (1..ENTRIES)
                .all(|index| table.add(index).read() == first + (index * PAGE_SIZE) as u64);
        if alike {
            entry.write(first | LARGE);
            flush_tlb();
            dealloc(table.cast(), TABLE_LAYOUT);
        }
    }
}

/// Discards all cached translations.
pub fn flush_tlb() {
    // SAFETY: reloading the page table base only costs performance.
    unsafe {
        asm!(
            "mov {tmp}, cr3",
            "mov cr3, {tmp}",
            tmp = out(reg) _,
            options(nostack)
        );
    }
}

/// Makes freshly written code visible to instruction fetch. Nothing to do:
/// x86 keeps the instruction cache coherent with memory.
pub fn sync_icache(_start: usize, _len: usize) {}
