//! Power control through PSCI, the firmware interface VMMs implement.

use core::arch::asm;
use core::sync::atomic::{AtomicU8, Ordering};

const SYSTEM_OFF: u64 = 0x8400_0008;

/// How PSCI is called. The devicetree says which; VMMs differ.
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum Conduit {
    Hvc = 0,
    Smc = 1,
}

static CONDUIT: AtomicU8 = AtomicU8::new(Conduit::Hvc as u8);

pub fn set_conduit(conduit: Conduit) {
    CONDUIT.store(conduit as u8, Ordering::Relaxed);
}

pub fn power_off() -> ! {
    // SAFETY: SYSTEM_OFF takes no arguments and does not return.
    unsafe {
        if CONDUIT.load(Ordering::Relaxed) == Conduit::Smc as u8 {
            asm!("smc #0", in("x0") SYSTEM_OFF, options(nomem, nostack));
        } else {
            asm!("hvc #0", in("x0") SYSTEM_OFF, options(nomem, nostack));
        }
    }
    loop {
        // SAFETY: waiting for an interrupt has no preconditions.
        unsafe { asm!("wfi", options(nomem, nostack)) };
    }
}
