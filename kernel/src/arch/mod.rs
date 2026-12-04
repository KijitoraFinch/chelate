//! Architecture-specific code.
//!
//! Each architecture provides the same small surface: it owns the boot entry
//! point (which ends by calling `crate::kernel_main` with a `Platform`), the
//! exception vectors, and the handful of functions re-exported here.

pub mod mmio;

#[cfg(target_arch = "aarch64")]
mod aarch64;
#[cfg(target_arch = "aarch64")]
use aarch64 as this;

#[cfg(target_arch = "x86_64")]
mod x86_64;
#[cfg(target_arch = "x86_64")]
use x86_64 as this;

pub use this::{
    TrapHandler, host_feature, interrupts, monotonic_nanos, paging, power_off, selftest,
    set_trap_handler, wall_clock,
};

/// The interrupt lines that were raised while `interrupts::wait` slept.
pub type Fired = arrayvec::ArrayVec<u32, 8>;

/// I/O ports exist only on x86, and so far PCI is only looked for there.
#[cfg(target_arch = "x86_64")]
pub use this::{pci, port};
