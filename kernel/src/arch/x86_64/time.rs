//! The monotonic clock: the CPU's timestamp counter.
//!
//! Reading the counter does not leave the guest. Its frequency is not
//! something the CPU reports reliably. Under KVM the host says what it is
//! (`pvclock`). Elsewhere it is measured once at boot against the PIT, the
//! one timer every VMM this kernel targets provides, which costs 10 ms.

use super::port::{inb, outb};
use core::arch::x86_64::_rdtsc;
use core::sync::atomic::{AtomicU64, Ordering};

static FREQUENCY: AtomicU64 = AtomicU64::new(0);

const PIT_HZ: u64 = 1_193_182;
const PIT_CHANNEL_0: u16 = 0x40;
const PIT_COMMAND: u16 = 0x43;

/// How long to measure for, in PIT ticks: 10 ms.
const MEASURE_TICKS: u64 = PIT_HZ / 100;

fn ticks() -> u64 {
    // SAFETY: reading the timestamp counter has no side effects.
    unsafe { _rdtsc() }
}

/// Reads channel 0's 16-bit down-counter.
fn pit_count() -> u16 {
    // SAFETY: these are the PIT's ports; latching and reading the count does
    // not disturb the counter.
    unsafe {
        outb(PIT_COMMAND, 0x00);
        let low = inb(PIT_CHANNEL_0);
        let high = inb(PIT_CHANNEL_0);
        u16::from_le_bytes([low, high])
    }
}

/// Learns the timestamp counter's frequency. Returns false if nothing says
/// what it is and the PIT does not count.
pub fn init() -> bool {
    if let Some(frequency) = super::pvclock::counter_frequency() {
        FREQUENCY.store(frequency, Ordering::Relaxed);
        return true;
    }

    // Channel 0, one-shot mode, counting down from the maximum. Nothing
    // listens for its interrupt; only the counter is read.
    // SAFETY: these are the PIT's ports.
    unsafe {
        outb(PIT_COMMAND, 0x30);
        outb(PIT_CHANNEL_0, 0xff);
        outb(PIT_CHANNEL_0, 0xff);
    }

    // The count loads on the next PIT clock edge; wait for it to move.
    let mut spins = 0;
    let first = loop {
        let count = pit_count();
        if count != 0 && count < 0xff00 {
            break count;
        }
        spins += 1;
        if spins > 10_000_000 {
            return false;
        }
    };
    let started = ticks();
    let mut elapsed;
    loop {
        elapsed = first.wrapping_sub(pit_count()) as u64;
        if elapsed >= MEASURE_TICKS {
            break;
        }
    }
    let measured = ticks() - started;

    FREQUENCY.store(
        (measured as u128 * PIT_HZ as u128 / elapsed as u128) as u64,
        Ordering::Relaxed,
    );
    true
}

/// Nanoseconds on a clock that only moves forward, read without leaving the
/// guest.
pub fn monotonic_nanos() -> u64 {
    let frequency = FREQUENCY.load(Ordering::Relaxed);
    if frequency == 0 {
        return 0;
    }
    (ticks() as u128 * 1_000_000_000 / frequency as u128) as u64
}
