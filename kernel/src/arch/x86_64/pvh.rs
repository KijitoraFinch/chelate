//! Machine discovery from what a PVH loader passes.
//!
//! The start info structure gives the memory map and the command line. There
//! is no devicetree on x86: virtio-mmio transports are announced on the
//! command line in the form Linux defines,
//! `virtio_mmio.device=<size>@<base>:<irq>`, which QEMU's `microvm` machine
//! and Firecracker both produce. A VM that announces none may have its
//! devices on a PCI bus instead, which is looked for then. The serial port is
//! at its fixed PC address.

use crate::platform::{
    Console, Interrupt, InterruptController, Platform, Region, VirtioMmio, WallClock,
};
use arrayvec::ArrayVec;

const MAGIC: u32 = 0x336e_c578;
const MEMORY_RAM: u32 = 1;
const COM1: u16 = 0x3f8;

/// Where the boot code's identity map ends. `map_high_memory` takes it
/// further when there is RAM beyond.
const BOOT_MAP_END: u64 = 1 << 32;
const GIB: u64 = 1 << 30;
/// How far one top-level page table entry reaches, which is as far as the
/// identity map goes. `vm` hands out addresses far above.
const IDENTITY_MAP_LIMIT: u64 = 512 * GIB;
/// Memory below this is left alone: firmware tables and boot data live there.
const LOW_MEMORY_END: u64 = 1 << 20;

/// `struct hvm_start_info`.
#[repr(C)]
struct StartInfo {
    magic: u32,
    version: u32,
    flags: u32,
    module_count: u32,
    modules: u64,
    command_line: u64,
    rsdp: u64,
    // Present from version 1.
    memory_map: u64,
    memory_map_entries: u32,
    reserved: u32,
}

/// `struct hvm_memmap_table_entry`.
#[repr(C)]
struct MemoryMapEntry {
    start: u64,
    size: u64,
    kind: u32,
    reserved: u32,
}

/// Builds the platform description from the start info at `start_info`.
///
/// # Safety
///
/// `start_info` must be what the PVH loader passed in `%ebx`.
pub unsafe fn discover(start_info: *const u8) -> Platform {
    unsafe extern "C" {
        static _head: u8;
        static _end: u8;
    }
    let image = Region {
        start: &raw const _head as usize,
        size: &raw const _end as usize - &raw const _head as usize,
    };
    let mut platform = Platform {
        ram: ArrayVec::new(),
        reserved: ArrayVec::new(),
        image,
        console: Console::Ns16550 { port: COM1 },
        interrupt_controller: if has_apic() {
            InterruptController::Apic
        } else {
            InterruptController::None
        },
        wall_clock: Some(WallClock::Cmos),
        command_line: "",
        virtio_mmio: ArrayVec::new(),
        pci: false,
        unusable_ram: 0,
    };
    platform.reserved.push(image);

    let info = unsafe { &*start_info.cast::<StartInfo>() };
    if info.magic != MAGIC || info.version < 1 {
        // `kernel_main` reports the missing RAM on the console.
        return platform;
    }

    let entries = unsafe {
        core::slice::from_raw_parts(
            info.memory_map as *const MemoryMapEntry,
            info.memory_map_entries as usize,
        )
    };
    let ram = || entries.iter().filter(|entry| entry.kind == MEMORY_RAM);
    let top = ram()
        .map(|entry| entry.start + entry.size)
        .max()
        .unwrap_or(0);
    // SAFETY: called once, here.
    let mapped = unsafe { map_high_memory(top) };
    for entry in ram() {
        let start = entry.start.max(LOW_MEMORY_END);
        let end = entry.start + entry.size;
        platform.unusable_ram += end.saturating_sub(start.max(mapped)) as usize;
        let end = end.min(mapped);
        if start < end {
            let _ = platform.ram.try_push(Region {
                start: start as usize,
                size: (end - start) as usize,
            });
        }
    }

    if info.command_line != 0 {
        // The loader put the command line in low memory, which the kernel
        // never hands out, so it can be borrowed for good.
        let line = unsafe { c_string(info.command_line as *const u8) };
        platform.command_line = core::str::from_utf8(line).unwrap_or("");
        for word in line.split(|&byte| byte == b' ') {
            if let Some(device) = word
                .strip_prefix(b"virtio_mmio.device=")
                .and_then(virtio_mmio_device)
            {
                let _ = platform.virtio_mmio.try_push(device);
            }
        }
    }
    // Only a VM whose devices are not already accounted for is asked about
    // a PCI bus: asking can cost VM exits, and looking along the bus does.
    if platform.virtio_mmio.is_empty() {
        // The firmware's tables are in memory the map calls something other
        // than RAM, so nothing has been written over them.
        // SAFETY: the pointer is the boot loader's, and what the tables say
        // is taken on trust, as the rest of what it passes is.
        unsafe {
            if let Some(found) = super::acpi::pci_in_memory(info.rsdp) {
                super::pci::init(found.base, found.first_bus);
            }
        }
        platform.pci = super::pci::present();
    }

    platform
}

/// Extends the boot code's identity map to cover RAM up to `top`, and
/// returns where the map ends now.
///
/// The boot code maps the first 4 GiB with tables it carries. Beyond that
/// each GiB is one entry, which takes a CPU that has pages of that size:
/// without them, RAM up there stays out of reach.
///
/// # Safety
///
/// Must be called once, before anything else changes the page tables.
unsafe fn map_high_memory(top: u64) -> u64 {
    unsafe extern "C" {
        static mut boot_pdpt: [u64; 512];
    }
    const PRESENT_WRITABLE_LARGE: u64 = 0x83;
    const NO_EXECUTE: u64 = 1 << 63;

    let top = top.min(IDENTITY_MAP_LIMIT);
    if top <= BOOT_MAP_END || !has_gib_pages() {
        return BOOT_MAP_END;
    }
    let end = top.next_multiple_of(GIB);
    // SAFETY: the table is the boot code's, and these entries are unused.
    #[allow(
        clippy::deref_addrof,
        reason = "the way to a reference to a `static mut`"
    )]
    let table = unsafe { &mut *(&raw mut boot_pdpt) };
    for gib in BOOT_MAP_END / GIB..end / GIB {
        // Only data lives this high: the kernel's code is in the image.
        table[gib as usize] = (gib * GIB) | PRESENT_WRITABLE_LARGE | NO_EXECUTE;
    }
    end
}

/// Whether the CPU has 1 GiB pages.
fn has_gib_pages() -> bool {
    #[allow(unused_unsafe, reason = "`__cpuid` is safe from Rust 1.94")]
    let extended = unsafe { core::arch::x86_64::__cpuid(0x8000_0001) };
    extended.edx >> 26 & 1 != 0
}

/// Parses `<size>@<base>:<irq>[:<id>]`.
fn virtio_mmio_device(text: &[u8]) -> Option<VirtioMmio> {
    let (size, text) = number(text)?;
    let (size, text) = match text.split_first()? {
        (b'K' | b'k', rest) => (size << 10, rest),
        (b'M' | b'm', rest) => (size << 20, rest),
        _ => (size, text),
    };
    let (base, text) = number(text.strip_prefix(b"@")?)?;
    let line = text.strip_prefix(b":").and_then(number);
    Some(VirtioMmio {
        base,
        size,
        // The line says nothing of how it signals. Counting each rise works
        // whether the device holds the line up or only pulses it, as long
        // as the device is answered before it is expected to signal again,
        // which `virtio` sees to.
        interrupt: line.map(|(number, _)| Interrupt {
            number: number as u32,
            edge: true,
        }),
    })
}

/// Parses a leading decimal or `0x` hexadecimal number, returning it and the
/// rest of the text.
fn number(text: &[u8]) -> Option<(usize, &[u8])> {
    let (radix, digits) = match text.strip_prefix(b"0x") {
        Some(rest) => (16, rest),
        None => (10, text),
    };
    let len = digits
        .iter()
        .take_while(|byte| (**byte as char).is_digit(radix))
        .count();
    let text = core::str::from_utf8(&digits[..len]).ok()?;
    let value = usize::from_str_radix(text, radix).ok()?;
    Some((value, &digits[len..]))
}

/// The bytes of a NUL-terminated string, without the terminator.
unsafe fn c_string<'a>(start: *const u8) -> &'a [u8] {
    const LIMIT: usize = 4096;
    let mut len = 0;
    while len < LIMIT && unsafe { start.add(len).read() } != 0 {
        len += 1;
    }
    unsafe { core::slice::from_raw_parts(start, len) }
}

/// Whether the CPU says it has a local APIC.
fn has_apic() -> bool {
    #[allow(unused_unsafe, reason = "`__cpuid` is safe from Rust 1.94")]
    let features = unsafe { core::arch::x86_64::__cpuid(1) };
    features.edx >> 9 & 1 != 0
}
