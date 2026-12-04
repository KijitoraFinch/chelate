//! PCI configuration space, the two ways a PC reaches it.
//!
//! - In memory, where the firmware's tables say it is (`init`): every
//!   function's configuration at an address of its own. An access is one VM
//!   exit.
//! - Through two I/O ports, where no table says: an address written to one
//!   port selects four bytes of one function's configuration, which are then
//!   behind the other. An access is two VM exits.
//!
//! Either way the exits reach the VMM's process, so whoever reads
//! configuration space reads as little of it as will do.

use super::port::{inl, outl, outw};
use crate::arch::mmio;
use core::fmt;
use core::sync::atomic::{AtomicUsize, Ordering};

const ADDRESS: u16 = 0xcf8;
const DATA: u16 = 0xcfc;
const ENABLE: u32 = 1 << 31;

/// How many devices a bus has room for.
pub const DEVICES: u8 = 32;

/// Where the configuration of the first bus is in memory, or zero where
/// only the ports lead to it.
static IN_MEMORY: AtomicUsize = AtomicUsize::new(0);

/// One function of one device on a bus: what configuration space is divided
/// into.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Function {
    pub bus: u8,
    pub device: u8,
    pub function: u8,
}

impl fmt::Display for Function {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "PCI {:02x}:{:02x}.{}",
            self.bus, self.device, self.function
        )
    }
}

/// Notes where the firmware says configuration space is in memory: `base` is
/// where bus `first_bus` starts, each bus taking a megabyte.
///
/// # Safety
///
/// That must be so.
pub unsafe fn init(base: u64, first_bus: u8) {
    const BUS: u64 = 1 << 20;
    /// What the boot code's identity map covers. This runs before anything
    /// further up can be mapped, and firmware puts configuration space below.
    const MAPPED: u64 = 1 << 32;
    if first_bus == 0 && base != 0 && base + BUS <= MAPPED {
        IN_MEMORY.store(base as usize, Ordering::Relaxed);
    }
}

/// Whether there is a way to configuration space. For the ports this asks:
/// the address port gives back what was written to it, and a port nothing
/// listens on does not.
pub fn present() -> bool {
    if IN_MEMORY.load(Ordering::Relaxed) != 0 {
        return true;
    }
    // SAFETY: selecting configuration space changes nothing, and nothing else
    // uses these ports where they are not this.
    unsafe {
        outl(ADDRESS, ENABLE);
        inl(ADDRESS) == ENABLE
    }
}

/// How configuration space is reached, for telling people.
pub fn way() -> &'static str {
    match IN_MEMORY.load(Ordering::Relaxed) {
        0 => "through I/O ports",
        _ => "in memory",
    }
}

impl Function {
    /// Where `offset` of this function's configuration is in memory, if it
    /// is there. Only the first bus is.
    fn in_memory(self, offset: u8) -> Option<usize> {
        let base = IN_MEMORY.load(Ordering::Relaxed);
        (base != 0 && self.bus == 0).then(|| {
            base + (usize::from(self.device) << 15 | usize::from(self.function) << 12)
                + usize::from(offset)
        })
    }

    fn select(self, offset: u8) {
        let address = ENABLE
            | u32::from(self.bus) << 16
            | u32::from(self.device) << 11
            | u32::from(self.function) << 8
            | u32::from(offset & 0xfc);
        // SAFETY: as in `present`.
        unsafe { outl(ADDRESS, address) }
    }

    /// Reads the four bytes at `offset`, which is a multiple of four.
    pub fn read32(self, offset: u8) -> u32 {
        // SAFETY: reading configuration space has no side effects.
        unsafe {
            match self.in_memory(offset) {
                Some(address) => mmio::read32(address),
                None => {
                    self.select(offset);
                    inl(DATA)
                }
            }
        }
    }

    /// Writes the two bytes at `offset`, which is even.
    ///
    /// # Safety
    ///
    /// The write must not have effects the caller does not intend.
    pub unsafe fn write16(self, offset: u8, value: u16) {
        unsafe {
            match self.in_memory(offset) {
                Some(address) => mmio::write16(address, value),
                None => {
                    self.select(offset);
                    outw(DATA + u16::from(offset & 2), value)
                }
            }
        }
    }
}
