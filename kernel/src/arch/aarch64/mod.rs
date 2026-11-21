mod exception;
mod fdt;
pub mod interrupts;
mod mmu;
pub mod paging;
mod psci;
mod rtc;

use core::arch::global_asm;

pub use exception::{TrapHandler, selftest, set_trap_handler};
pub use psci::power_off;
pub use rtc::wall_clock;

global_asm!(include_str!("boot.s"), entry = sym rust_entry);

/// Nanoseconds on a clock that only moves forward, read without leaving the
/// guest.
pub fn monotonic_nanos() -> u64 {
    let (ticks, frequency): (u64, u64);
    // SAFETY: reading the virtual counter has no side effects.
    unsafe {
        core::arch::asm!("mrs {}, cntvct_el0", out(reg) ticks, options(nomem, nostack));
        core::arch::asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack));
    }
    (ticks as u128 * 1_000_000_000 / frequency as u128) as u64
}

/// Whether the CPU has a feature, by the name Rust's standard library uses
/// for it. `None` means this kernel does not know the feature.
///
/// Nothing is probed yet: compiled code uses only what every aarch64 CPU has.
pub fn host_feature(_name: &str) -> Option<bool> {
    None
}

/// First Rust code to run. `dtb` is the devicetree the loader passed.
extern "C" fn rust_entry(dtb: *const u8) -> ! {
    // Until the MMU is on, nothing here may take a lock or use any other
    // atomic read-modify-write operation: see `mmu`.
    exception::init();
    // SAFETY: the boot protocol guarantees `dtb` points at a devicetree.
    let platform = unsafe { fdt::discover(dtb) };
    mmu::init(&platform);
    interrupts::init(platform.interrupt_controller);
    rtc::init(platform.wall_clock);
    crate::kernel_main(&platform)
}
