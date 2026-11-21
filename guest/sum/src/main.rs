//! Adds up the numbers on standard input, one to a line.

use std::io::BufRead;

#[cfg(not(target_env = "p2"))]
#[link(wasm_import_module = "wasi_snapshot_preview1")]
unsafe extern "C" {
    fn poll_oneoff(
        subscriptions: *const u8,
        events: *mut u8,
        count: u32,
        happened: *mut u32,
    ) -> u16;
}

/// Waits until standard input can be read, the way a program that watches
/// several things at once would. Returns whether that is what it was told.
///
/// Written against preview 1 itself. Under preview 2 the standard library
/// already waits this way whenever it reads.
#[cfg(not(target_env = "p2"))]
fn wait_for_input() -> bool {
    const READ: u8 = 1;
    let mark = 7u64.to_le_bytes();
    // A subscription: a mark to recognize the event by, the kind of event,
    // and at byte 16 the file descriptor, which is 0.
    let mut subscription = [0u8; 48];
    subscription[..8].copy_from_slice(&mark);
    subscription[8] = READ;
    // An event: the mark, an error number, and the kind.
    let mut event = [0u8; 32];
    let mut happened = 0u32;
    // SAFETY: the buffers are as large as one subscription and one event.
    let error = unsafe { poll_oneoff(subscription.as_ptr(), event.as_mut_ptr(), 1, &mut happened) };
    error == 0 && happened == 1 && event[..8] == mark && event[8..10] == [0, 0] && event[10] == READ
}

fn main() {
    #[cfg(not(target_env = "p2"))]
    println!("standard input became readable: {}", wait_for_input());

    let mut lines = 0u64;
    let mut sum = 0u64;
    for line in std::io::stdin().lock().lines() {
        sum += line.unwrap().trim().parse::<u64>().unwrap();
        lines += 1;
    }
    println!("summed {lines} lines of standard input: {sum}");
}
