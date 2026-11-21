//! The one place the kernel waits for the outside world.
//!
//! Everything else either finishes without waiting or says what it is
//! waiting for and comes here. Between looks, this is where the work that
//! belongs to nobody in particular gets done (`service`), and where the CPU
//! stops when there is none.
//!
//! Device drivers wait for their own device's answers themselves
//! (`virtio::wait`), in the same manner: look for a moment, then sleep.

use crate::arch::monotonic_nanos;
use crate::virtio;

/// Waits until `ready` says so, or until the clock passes `deadline` (as
/// `monotonic_nanos` counts). Returns whether it was `ready` that ended the
/// wait.
///
/// `ready` must not wait itself, and is called with no locks held.
pub fn wait(deadline: Option<u64>, mut ready: impl FnMut() -> bool) -> bool {
    let started = monotonic_nanos();
    loop {
        let wake = service();
        if ready() {
            return true;
        }
        let now = monotonic_nanos();
        if deadline.is_some_and(|deadline| now >= deadline) {
            return false;
        }
        if now - started < virtio::LOOK_BEFORE_SLEEP {
            core::hint::spin_loop();
            continue;
        }
        virtio::sleep(earliest(deadline, wake));
    }
}

/// Does everything that is due and can be done without waiting, and sends
/// its results on their way. Returns when it next wants to run, if it knows.
///
/// Called before the guest program runs again, so that what it asked for is
/// under way by the time it continues, and on every round of `wait`.
pub fn service() -> Option<u64> {
    let wake = crate::net::poll();
    virtio::flush();
    wake
}

fn earliest(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}
