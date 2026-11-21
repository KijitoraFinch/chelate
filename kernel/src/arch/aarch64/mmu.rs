//! Turns on the MMU with an identity mapping.
//!
//! The kernel is loaded with the MMU off. In that state all memory behaves as
//! device memory: caches are off, and atomic read-modify-write instructions
//! are not usable at all. So this has to run before anything takes a lock.
//!
//! The mapping is identity (virtual address == physical address): RAM is
//! mapped as normal memory, and everything else below the top of RAM as
//! device memory, which covers the MMIO regions of the VMMs we target.
//!
//! All of RAM is mapped writable and executable. Nothing inside the VM is
//! protected from anything else inside it: the VM is the boundary.

use crate::platform::{Platform, Region};
use core::arch::asm;

const GIB: usize = 1 << 30;
const BLOCK_2M: usize = 1 << 21;
const ENTRIES: usize = 512;

/// Descriptor bits (4K granule, stage 1).
const VALID: u64 = 1 << 0;
const TABLE: u64 = 1 << 1; // with VALID at levels 0-2: next-level table
const ATTR_NORMAL: u64 = 0 << 2; // MAIR index 0
const ATTR_DEVICE: u64 = 1 << 2; // MAIR index 1
const SH_INNER: u64 = 3 << 8;
const AF: u64 = 1 << 10;
const PXN: u64 = 1 << 53;
const UXN: u64 = 1 << 54;

const NORMAL: u64 = VALID | ATTR_NORMAL | SH_INNER | AF | UXN;
const DEVICE: u64 = VALID | ATTR_DEVICE | AF | PXN | UXN;

/// Index 0: normal memory, write-back cacheable. Index 1: device, nGnRE.
const MAIR: u64 = 0xff | (0x04 << 8);

#[repr(C, align(4096))]
struct Table([u64; ENTRIES]);

/// Level 0, level 1, and a level 2 table for each GiB that mixes RAM and
/// devices. VMMs put RAM in one or two contiguous ranges, so few are needed.
const POOL_SIZE: usize = 2 + 6;
static mut POOL: [Table; POOL_SIZE] = [const { Table([0; ENTRIES]) }; POOL_SIZE];

fn covers(ram: &[Region], start: usize, size: usize) -> bool {
    ram.iter()
        .any(|r| r.start <= start && start + size <= r.end())
}

fn overlaps(ram: &[Region], start: usize, size: usize) -> bool {
    ram.iter()
        .any(|r| r.start < start + size && start < r.end())
}

/// Builds the identity mapping and enables the MMU and caches.
///
/// Must run before any atomic read-modify-write operation, and only once.
pub fn init(platform: &Platform) {
    let ram = platform.ram.as_slice();
    let top = ram.iter().map(Region::end).max().unwrap_or(0);
    let gibs = top.div_ceil(GIB);
    // One level 1 table reaches 512 GiB, far above any guest we run.
    assert!(gibs <= ENTRIES);

    // SAFETY: runs once, single-threaded, before anything else uses the pool.
    #[allow(
        clippy::deref_addrof,
        reason = "the way to a reference to a `static mut`"
    )]
    let pool = unsafe { &mut *(&raw mut POOL) };
    let (l0, rest) = pool.split_first_mut().unwrap();
    let (l1, l2s) = rest.split_first_mut().unwrap();
    let mut l2s = l2s.iter_mut();

    l0.0[0] = l1 as *const Table as u64 | VALID | TABLE;
    for (gib, entry) in l1.0.iter_mut().enumerate().take(gibs) {
        let base = gib * GIB;
        *entry = if covers(ram, base, GIB) {
            base as u64 | NORMAL
        } else if !overlaps(ram, base, GIB) {
            base as u64 | DEVICE
        } else {
            let l2 = l2s.next().expect("page table pool exhausted");
            for (i, entry) in l2.0.iter_mut().enumerate() {
                let block = base + i * BLOCK_2M;
                // A block that is only partly RAM is mapped as RAM.
                let attrs = if overlaps(ram, block, BLOCK_2M) {
                    NORMAL
                } else {
                    DEVICE
                };
                *entry = block as u64 | attrs;
            }
            l2 as *const Table as u64 | VALID | TABLE
        };
    }

    // SAFETY: the tables above map every address the kernel uses to itself,
    // so execution continues unaffected once translation is on.
    unsafe {
        let mmfr0: u64;
        asm!("mrs {}, id_aa64mmfr0_el1", out(reg) mmfr0, options(nomem, nostack));
        // Physical address size, capped at the 48 bits these tables cover.
        let ips = (mmfr0 & 0xf).min(5);

        #[allow(
            clippy::identity_op,
            reason = "every field is named, the zero ones too"
        )]
        let tcr: u64 = 16            // T0SZ: 48-bit virtual addresses
            | (1 << 8)               // IRGN0: write-back cacheable walks
            | (1 << 10)              // ORGN0: likewise
            | (3 << 12)              // SH0: inner shareable
            | (0 << 14)              // TG0: 4K granule
            | (1 << 23)              // EPD1: no upper-half translation
            | (ips << 32);

        asm!(
            "msr mair_el1, {mair}",
            "msr tcr_el1, {tcr}",
            "msr ttbr0_el1, {ttbr}",
            "isb",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            "mrs {tmp}, sctlr_el1",
            "orr {tmp}, {tmp}, {enable}",
            "msr sctlr_el1, {tmp}",
            "isb",
            mair = in(reg) MAIR,
            tcr = in(reg) tcr,
            ttbr = in(reg) l0 as *const Table as u64,
            // M: MMU, C: data cache, I: instruction cache.
            enable = in(reg) (1u64 << 0) | (1 << 2) | (1 << 12),
            tmp = out(reg) _,
            options(nostack),
        );
    }
}
