//! What the machine looks like, independent of how that was discovered.
//!
//! Each architecture fills this in from whatever its boot protocol provides
//! (a devicetree on aarch64, PVH start info on x86-64). Nothing outside `arch` should care which.

use arrayvec::ArrayVec;

/// A range of physical memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Region {
    pub start: usize,
    pub size: usize,
}

impl Region {
    pub fn end(&self) -> usize {
        self.start + self.size
    }
}

impl core::fmt::Display for Region {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{:#x}..{:#x}", self.start, self.end())
    }
}

/// The serial device used for diagnostics.
#[derive(Clone, Copy, Debug)]
pub enum Console {
    None,
    /// A PL011 at a memory address.
    #[cfg(target_arch = "aarch64")]
    Pl011 {
        base: usize,
    },
    /// A 16550 at a memory address, with registers one byte apart.
    #[cfg(target_arch = "aarch64")]
    Ns16550Mmio {
        base: usize,
    },
    /// A 16550 on I/O ports, as on a PC.
    #[cfg(target_arch = "x86_64")]
    Ns16550 {
        port: u16,
    },
}

/// An interrupt line, by the number the interrupt controller knows it by.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interrupt {
    pub number: u32,
    /// Whether the line signals by going up (and may come down by itself)
    /// rather than by staying up until whoever raised it is answered.
    pub edge: bool,
}

/// What interrupts arrive through.
#[derive(Clone, Copy, Debug)]
pub enum InterruptController {
    /// None that this kernel can drive. Nothing can sleep; waiting is
    /// looking again and again.
    None,
    #[cfg(target_arch = "aarch64")]
    GicV3 {
        distributor: usize,
        redistributor: usize,
    },
    /// A local APIC and an I/O APIC, at their fixed addresses.
    #[cfg(target_arch = "x86_64")]
    Apic,
}

/// The clock that knows what time it is in the world.
#[derive(Clone, Copy, Debug)]
pub enum WallClock {
    /// A PL031 at a memory address.
    #[cfg(target_arch = "aarch64")]
    Pl031 { base: usize },
    /// A PC's clock chip, on its I/O ports. Nothing says whether a VM has
    /// one: asking it shows.
    #[cfg(target_arch = "x86_64")]
    Cmos,
}

/// One virtio-mmio transport. It may or may not have a device behind it.
#[derive(Clone, Copy, Debug)]
pub struct VirtioMmio {
    pub base: usize,
    pub size: usize,
    pub interrupt: Option<Interrupt>,
}

pub struct Platform {
    /// Usable RAM.
    pub ram: ArrayVec<Region, 8>,
    /// Parts of RAM that are already in use: the kernel image and boot data.
    pub reserved: ArrayVec<Region, 8>,
    /// The kernel image itself, including its BSS and stack.
    pub image: Region,
    pub console: Console,
    pub interrupt_controller: InterruptController,
    /// If the machine has one that this kernel can read.
    pub wall_clock: Option<WallClock>,
    /// The kernel command line; empty if there was none.
    pub command_line: &'static str,
    pub virtio_mmio: ArrayVec<VirtioMmio, 64>,
    /// Whether there is a PCI bus to look for virtio devices on.
    #[cfg(target_arch = "x86_64")]
    pub pci: bool,
    /// How much RAM the machine has that this kernel cannot use, in bytes.
    pub unusable_ram: usize,
}

impl Platform {
    /// The stretches of RAM that nothing reserved overlaps, largest first.
    /// Slivers are left out: each stretch costs the heap some bookkeeping.
    pub fn free_regions(&self) -> ArrayVec<Region, 16> {
        const SLIVER: usize = 1 << 20;

        let mut free = ArrayVec::<Region, 16>::new();
        for ram in &self.ram {
            // Walk the gaps between reserved regions, lowest address first.
            let mut cursor = ram.start;
            while cursor < ram.end() {
                let next = self
                    .reserved
                    .iter()
                    .filter(|r| r.end() > cursor && r.start < ram.end())
                    .min_by_key(|r| r.start);
                let gap_end = next.map_or(ram.end(), |r| r.start.max(cursor));
                if gap_end - cursor >= SLIVER {
                    let _ = free.try_push(Region {
                        start: cursor,
                        size: gap_end - cursor,
                    });
                }
                match next {
                    Some(r) => cursor = r.end().min(ram.end()),
                    None => break,
                }
            }
        }
        free.sort_unstable_by_key(|region| core::cmp::Reverse(region.size));
        free
    }
}
