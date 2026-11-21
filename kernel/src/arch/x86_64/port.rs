//! I/O ports. Every access is a trap to the VMM.

use core::arch::asm;

/// # Safety
///
/// Reading `port` must not have effects the caller does not intend.
pub unsafe fn inb(port: u16) -> u8 {
    let value: u8;
    unsafe { asm!("in al, dx", in("dx") port, out("al") value, options(nomem, nostack)) };
    value
}

/// # Safety
///
/// Writing `value` to `port` must not have effects the caller does not intend.
pub unsafe fn outb(port: u16, value: u8) {
    unsafe { asm!("out dx, al", in("dx") port, in("al") value, options(nomem, nostack)) };
}
