//! Mappings for address ranges outside the identity map, a page or a block
//! of pages at a time.
//!
//! This is the architecture's half of `crate::vm`: it reads and writes
//! entries of the live page tables and knows nothing about policy.
//!
//! A block is what one entry of the table above the last maps. It holds
//! either a table of pages or, when every page in it is mapped alike to one
//! stretch of memory, that stretch directly, which costs the CPU one entry in
//! its cache of translations where the pages cost 512.

use alloc::alloc::{Layout, alloc_zeroed, dealloc};
use core::arch::asm;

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

const VALID: u64 = 1 << 0;
/// With VALID: a table at the levels above the last, where its absence marks
/// a block; a page at the last.
const TABLE: u64 = 1 << 1;
const READ_ONLY: u64 = 1 << 7;
const SH_INNER: u64 = 3 << 8;
const AF: u64 = 1 << 10;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;
const ADDRESS: u64 = 0x0000_ffff_ffff_f000;

const TABLE_LAYOUT: Layout = match Layout::from_size_align(PAGE_SIZE, PAGE_SIZE) {
    Ok(layout) => layout,
    Err(_) => panic!(),
};

/// The bits of an entry that grant `access` through a block. A page's entry
/// has TABLE as well.
fn attributes(access: Access) -> u64 {
    const MAPPED: u64 = VALID | SH_INNER | AF | UXN;
    match access {
        // Not valid, so the remaining bits are free to remember the frame.
        Access::None => 0,
        Access::Read => MAPPED | READ_ONLY | PXN,
        Access::ReadWrite => MAPPED | PXN,
        Access::ReadExecute => MAPPED | READ_ONLY,
    }
}

fn root() -> *mut u64 {
    let ttbr: u64;
    // SAFETY: reading the translation table base has no side effects.
    unsafe { asm!("mrs {}, ttbr0_el1", out(reg) ttbr, options(nomem, nostack)) };
    (ttbr & ADDRESS) as *mut u64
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
        table = if value & VALID == 0 {
            if !create {
                return None;
            }
            let next = new_table();
            unsafe { entry.write(next as u64 | VALID | TABLE) };
            next
        } else {
            assert!(value & TABLE != 0, "{va:#x} is inside the identity map");
            (value & ADDRESS) as *mut u64
        };
    }
    Some(unsafe { table.add((va >> 21) & 0x1ff) })
}

/// The table of pages a block's entry points to, if it does.
fn pages_of(block: u64) -> Option<*mut u64> {
    (block & (VALID | TABLE) == VALID | TABLE).then_some((block & ADDRESS) as *mut u64)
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
            unsafe { entry.write(table as u64 | VALID | TABLE) };
            table
        }
        None => return None,
    };
    Some(unsafe { table.add((va >> 12) & 0x1ff) })
}

/// Puts `value` in an entry of the live tables.
///
/// What was mapped through a valid entry has to be gone from the CPU's cache
/// of translations before the entry may say something of a different size.
unsafe fn replace(entry: *mut u64, value: u64) {
    unsafe {
        if entry.read() & VALID != 0 {
            entry.write(0);
            flush_tlb();
        }
        entry.write(value);
    }
}

/// The frame the page at `va` has, accessible or not.
pub fn frame(va: usize) -> Option<usize> {
    // SAFETY: only reads the live tables.
    unsafe {
        let block = block_entry(va, false)?.read();
        let frame = match pages_of(block) {
            Some(table) => table.add((va >> 12) & 0x1ff).read() & ADDRESS,
            None if block & VALID != 0 => {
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
    let page = match attributes(access) {
        0 => 0,
        attributes => attributes | TABLE,
    };
    let entry = unsafe { page_entry(va, true) }.expect("the page is inside a block");
    unsafe { entry.write(frame as u64 | page) };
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
        replace(entry, frame as u64 | attributes(access));
        if let Some(table) = pages {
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
            // The table is memory again, so no translation may go through
            // it any more.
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
/// `va` must be the start of a block outside the identity map.
pub unsafe fn split(va: usize) {
    unsafe {
        let Some(entry) = block_entry(va, false) else {
            return;
        };
        let block = entry.read();
        if block & (VALID | TABLE) != VALID {
            return;
        }
        let table = new_table();
        for index in 0..ENTRIES {
            table
                .add(index)
                .write((block | TABLE) + (index * PAGE_SIZE) as u64);
        }
        replace(entry, table as u64 | VALID | TABLE);
    }
}

/// Maps the block at `va` as one if its pages allow: every one accessible in
/// the same way, and their frames one block of memory in order.
///
/// # Safety
///
/// As for [`split`]. The caller flushes the TLB afterwards.
pub unsafe fn merge(va: usize) {
    unsafe {
        let Some(entry) = block_entry(va, false) else {
            return;
        };
        let Some(table) = pages_of(entry.read()) else {
            return;
        };
        let first = table.read();
        let alike = first & VALID != 0
            && first & ADDRESS & (BLOCK_SIZE as u64 - 1) == 0
            && (1..ENTRIES)
                .all(|index| table.add(index).read() == first + (index * PAGE_SIZE) as u64);
        if alike {
            replace(entry, first & !TABLE);
            dealloc(table.cast(), TABLE_LAYOUT);
        }
    }
}

/// Discards all cached translations.
pub fn flush_tlb() {
    // SAFETY: invalidating the TLB only costs performance.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1",
            "dsb ish",
            "isb",
            options(nostack)
        );
    }
}

/// Makes freshly written code visible to instruction fetch.
pub fn sync_icache(start: usize, len: usize) {
    let ctr: u64;
    // SAFETY: cache maintenance on a mapped range has no other effect.
    unsafe {
        asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
        let dline = 4usize << ((ctr >> 16) & 0xf);
        let iline = 4usize << (ctr & 0xf);
        let end = start + len;
        let mut addr = start & !(dline - 1);
        while addr < end {
            asm!("dc cvau, {}", in(reg) addr, options(nostack));
            addr += dline;
        }
        asm!("dsb ish", options(nostack));
        let mut addr = start & !(iline - 1);
        while addr < end {
            asm!("ic ivau, {}", in(reg) addr, options(nostack));
            addr += iline;
        }
        asm!("dsb ish", "isb", options(nostack));
    }
}
