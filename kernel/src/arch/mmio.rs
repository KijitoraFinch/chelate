//! Device registers in memory.
//!
//! Each access traps to the VMM, which carries it out on the device's behalf.
//! On aarch64 the VMM learns what the access was from the syndrome the CPU
//! reports, and the CPU fills that in only for the plain forms of load and
//! store. The compiler is free to pick other forms for a volatile access, so
//! there the instruction is spelled out.

/// # Safety
///
/// `address` must be a 32-bit device register that is safe to read.
#[inline]
pub unsafe fn read32(address: usize) -> u32 {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        let value: u32;
        core::arch::asm!(
            "ldr {value:w}, [{address}]",
            address = in(reg) address,
            value = out(reg) value,
            options(nostack, readonly, preserves_flags),
        );
        value
    }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe {
        (address as *const u32).read_volatile()
    }
}

/// # Safety
///
/// `address` must be a 32-bit device register, and writing `value` to it must
/// not have effects the caller does not intend.
#[inline]
pub unsafe fn write32(address: usize, value: u32) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!(
            "str {value:w}, [{address}]",
            address = in(reg) address,
            value = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe {
        (address as *mut u32).write_volatile(value)
    }
}

/// # Safety
///
/// `address` must be a 64-bit device register, and writing `value` to it must
/// not have effects the caller does not intend.
#[inline]
#[cfg_attr(not(target_arch = "aarch64"), allow(dead_code))]
pub unsafe fn write64(address: usize, value: u64) {
    #[cfg(target_arch = "aarch64")]
    unsafe {
        core::arch::asm!(
            "str {value}, [{address}]",
            address = in(reg) address,
            value = in(reg) value,
            options(nostack, preserves_flags),
        );
    }
    #[cfg(not(target_arch = "aarch64"))]
    unsafe {
        (address as *mut u64).write_volatile(value)
    }
}
