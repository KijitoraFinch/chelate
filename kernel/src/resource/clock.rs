//! Clocks.
//!
//! Both are kept by a CPU counter, so reading one does not leave the VM. The
//! exception is the first time anything wants to know what time it is in the
//! world: that asks the machine's wall clock, once, how far ahead of the
//! counter the world is.

use crate::arch;
use spin::Mutex;

/// How far the wall clock is ahead of the monotonic one, in nanoseconds,
/// once known.
///
/// A VM that is stopped and resumed later would have to forget this and ask
/// again; nothing does that yet.
static AHEAD: Mutex<Option<u64>> = Mutex::new(None);

fn ahead() -> u64 {
    *AHEAD
        .lock()
        .get_or_insert_with(|| match arch::wall_clock() {
            Some(now) => now.saturating_sub(arch::monotonic_nanos()),
            None => {
                println!("the machine has no wall clock: time is counted from boot");
                0
            }
        })
}

/// Nanoseconds on a clock that only moves forward.
pub fn monotonic() -> u64 {
    arch::monotonic_nanos()
}

/// Nanoseconds since the Unix epoch.
///
/// As good as what the machine's wall clock said when it was asked, which
/// was in whole seconds: this runs up to a second behind the host.
pub fn realtime() -> u64 {
    monotonic().saturating_add(ahead())
}

/// When the monotonic clock will show what the wall clock shows at
/// `realtime`.
pub fn monotonic_at(realtime: u64) -> u64 {
    realtime.saturating_sub(ahead())
}

/// The smallest step either clock makes, in nanoseconds.
pub fn resolution() -> u64 {
    1
}
