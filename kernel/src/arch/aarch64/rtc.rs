//! The wall clock: a PL031, which counts the seconds since the Unix epoch.
//!
//! Reading it is a VM exit, and it knows whole seconds only, so it is good
//! for learning what time it is once and no more (see `resource::clock`).

use crate::arch::mmio;
use crate::platform::WallClock;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Where the PL031 is, or zero if the machine has none.
static BASE: AtomicUsize = AtomicUsize::new(0);

/// The register that holds the count.
const DATA: usize = 0x000;

pub fn init(clock: Option<WallClock>) {
    if let Some(WallClock::Pl031 { base }) = clock {
        BASE.store(base, Ordering::Relaxed);
    }
}

/// What time the host says it is, in nanoseconds since the Unix epoch, or
/// `None` if the machine has no clock to ask. This leaves the VM.
///
/// The answer is cut down to the second: the real time is up to a second
/// later.
pub fn wall_clock() -> Option<u64> {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    // SAFETY: the devicetree says a PL031 is here, and reading its count
    // changes nothing.
    let seconds = unsafe { mmio::read32(base + DATA) };
    Some(u64::from(seconds) * 1_000_000_000)
}
