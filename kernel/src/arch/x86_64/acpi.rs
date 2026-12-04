//! The one thing this kernel reads from the firmware's tables (ACPI): where
//! PCI configuration space is in memory.
//!
//! That is in a table of plain numbers. What takes an interpreter to read
//! (which devices there are, which interrupt line each has) is not read at
//! all: see `virtio::transport::pci` for how it is done without.

/// Where the configuration of a group of PCI buses is in memory.
pub struct PciInMemory {
    pub base: u64,
    pub first_bus: u8,
}

/// What every table starts with: a name, and how long the table is.
const HEADER: usize = 36;

/// Reads a little-endian number out of firmware memory, which keeps to no
/// alignment.
///
/// # Safety
///
/// The bytes must be readable.
unsafe fn read<T: Copy>(address: u64) -> T {
    unsafe { (address as *const T).read_unaligned() }
}

/// Whether the pointer to the tables is at `address`: it starts with a name,
/// and its first twenty bytes add up to zero.
///
/// # Safety
///
/// Twenty bytes at `address` must be readable.
unsafe fn is_root(address: u64) -> bool {
    unsafe {
        read::<[u8; 8]>(address) == *b"RSD PTR "
            && read::<[u8; 20]>(address)
                .iter()
                .fold(0u8, |sum, byte| sum.wrapping_add(*byte))
                == 0
    }
}

/// Finds the pointer to the tables: where the boot loader says, or, since
/// the boot loaders this kernel has met say nothing, where a PC's firmware
/// has always put it, which is somewhere in the last 128 KiB of the first
/// megabyte, at a multiple of 16.
///
/// # Safety
///
/// `passed` must be what the boot loader passed, and the first megabyte
/// readable.
unsafe fn root(passed: u64) -> Option<u64> {
    unsafe {
        if passed != 0 {
            return is_root(passed).then_some(passed);
        }
        (0xe_0000..0x10_0000u64)
            .step_by(16)
            .find(|&address| is_root(address))
    }
}

/// Finds the table named `name` among those the root lists, and returns
/// where it is and how long.
///
/// # Safety
///
/// As for [`root`].
unsafe fn table(passed: u64, name: &[u8; 4]) -> Option<(u64, usize)> {
    unsafe {
        let root = root(passed)?;
        // From its second revision the root points at a list of 64-bit
        // addresses; before, at one of 32-bit addresses.
        let revision: u8 = read(root + 15);
        let wide: u64 = if revision >= 2 { read(root + 24) } else { 0 };
        let (list, entry) = match wide {
            0 => (u64::from(read::<u32>(root + 16)), 4),
            wide => (wide, 8),
        };
        if list == 0 {
            return None;
        }
        let length = read::<u32>(list + 4) as usize;
        // A list that long is no list.
        let count = (length.saturating_sub(HEADER) / entry).min(256);
        for index in 0..count {
            let at = list + (HEADER + index * entry) as u64;
            let address = match entry {
                4 => u64::from(read::<u32>(at)),
                _ => read::<u64>(at),
            };
            if address != 0 && read::<[u8; 4]>(address) == *name {
                return Some((address, read::<u32>(address + 4) as usize));
            }
        }
        None
    }
}

/// Where PCI configuration space is in memory, for the buses a PC starts
/// with (the first "segment").
///
/// # Safety
///
/// As for [`table`].
pub unsafe fn pci_in_memory(passed: u64) -> Option<PciInMemory> {
    /// After the header and eight unused bytes: one of these per group of
    /// buses, each 16 bytes.
    const ENTRIES: usize = HEADER + 8;
    const ENTRY: usize = 16;
    unsafe {
        let (mcfg, length) = table(passed, b"MCFG")?;
        let count = length.saturating_sub(ENTRIES) / ENTRY;
        (0..count)
            .map(|index| mcfg + (ENTRIES + index * ENTRY) as u64)
            .find(|&entry| read::<u16>(entry + 8) == 0)
            .map(|entry| PciInMemory {
                base: read(entry),
                first_bus: read(entry + 10),
            })
    }
}
