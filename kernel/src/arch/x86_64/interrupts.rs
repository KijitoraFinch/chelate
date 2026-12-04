//! Interrupts, used only to sleep.
//!
//! Interrupts are off for the life of the kernel except in one place: `wait`
//! turns them on for exactly as long as the CPU is halted. So an interrupt
//! never interrupts anything; all its handler does is note which one it was
//! and let `wait` carry on.
//!
//! Device lines arrive through the I/O APIC, devices that signal with
//! messages (PCI's MSI-X) write to the local APIC themselves, and the deadline
//! is the local APIC's timer. None of it is touched until something first
//! needs it, because setting it up costs VM exits and time.

use super::port::outb;
use crate::arch::{Fired, mmio, monotonic_nanos};
use crate::platform::{Interrupt, InterruptController};
use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use spin::Mutex;

/// The first vector that is an interrupt rather than a CPU exception.
pub const FIRST_VECTOR: u64 = 32;
const TIMER_VECTOR: u32 = 32;
/// Device line n arrives as vector `DEVICE_VECTOR + n`.
const DEVICE_VECTOR: u32 = 48;
/// What the local APIC delivers when it has second thoughts. The last
/// vector there is a handler for.
const SPURIOUS_VECTOR: u32 = 95;
const DEVICE_LINES: u32 = SPURIOUS_VECTOR - DEVICE_VECTOR;

const LOCAL_APIC: usize = 0xfee0_0000;
const LOCAL_ID: usize = 0x020;
const TASK_PRIORITY: usize = 0x080;
const END_OF_INTERRUPT: usize = 0x0b0;
const SPURIOUS: usize = 0x0f0;
const TIMER: usize = 0x320;
const LINT0: usize = 0x350;
const TIMER_COUNT: usize = 0x380;
const TIMER_REMAINING: usize = 0x390;
const TIMER_DIVIDE: usize = 0x3e0;
const MASKED: u32 = 1 << 16;

/// The I/O APICs: each takes 24 lines. A second one is QEMU's addition.
const IO_APICS: [usize; 2] = [0xfec0_0000, 0xfec1_0000];
const IO_APIC_LINES: u32 = 24;
const IO_SELECT: usize = 0x00;
const IO_DATA: usize = 0x10;
const IO_REDIRECTION: u32 = 0x10;
const LEVEL: u32 = 1 << 15;

struct Controller {
    up: bool,
    /// How many times a second the timer counts. Zero until measured.
    timer_hz: u64,
}

/// Where a device that signals with messages is to send them, and what to
/// send.
pub struct Message {
    /// What `wait` reports the message as.
    pub line: u32,
    pub address: u64,
    pub data: u32,
}

/// Lines for messages are handed out from the top down: the lines that are
/// wires count from the bottom up, and a VM has devices of one kind or the
/// other.
static NEXT_MESSAGE_LINE: AtomicU32 = AtomicU32::new(DEVICE_LINES);

static PRESENT: AtomicBool = AtomicBool::new(false);
static CONTROLLER: Mutex<Controller> = Mutex::new(Controller {
    up: false,
    timer_hz: 0,
});

/// The vectors taken since `wait` last looked, as bits counted from
/// `FIRST_VECTOR`.
static TAKEN: AtomicU64 = AtomicU64::new(0);

fn local(register: usize) -> u32 {
    // SAFETY: the local APIC's registers are at this address on every CPU
    // that has one, which `PRESENT` says this one does.
    unsafe { mmio::read32(LOCAL_APIC + register) }
}

fn set_local(register: usize, value: u32) {
    // SAFETY: as in `local`.
    unsafe { mmio::write32(LOCAL_APIC + register, value) }
}

/// Remembers whether there is a controller. Touches nothing.
pub fn init(controller: InterruptController) {
    PRESENT.store(
        matches!(controller, InterruptController::Apic),
        Ordering::Relaxed,
    );
}

/// Makes `wait` end when `line` is raised. Returns false if that cannot be
/// arranged, in which case whoever would have slept has to keep looking.
pub fn enable(line: Interrupt) -> bool {
    if !PRESENT.load(Ordering::Relaxed) || line.number >= DEVICE_LINES {
        return false;
    }
    CONTROLLER.lock().bring_up();
    let io_apic = IO_APICS[(line.number / IO_APIC_LINES) as usize];
    let pin = line.number % IO_APIC_LINES;
    let trigger = if line.edge { 0 } else { LEVEL };
    // Deliver to this CPU, as the vector for the line.
    let this_cpu = local(LOCAL_ID) & 0xff00_0000;
    // SAFETY: the I/O APIC's two registers. One selects, the other is what
    // was selected.
    unsafe {
        mmio::write32(io_apic + IO_SELECT, IO_REDIRECTION + 2 * pin + 1);
        mmio::write32(io_apic + IO_DATA, this_cpu);
        mmio::write32(io_apic + IO_SELECT, IO_REDIRECTION + 2 * pin);
        mmio::write32(io_apic + IO_DATA, (DEVICE_VECTOR + line.number) | trigger);
    }
    true
}

/// Sets a line aside for one device's messages, which end `wait` from now
/// on. `None` if that cannot be arranged.
pub fn message() -> Option<Message> {
    if !PRESENT.load(Ordering::Relaxed) {
        return None;
    }
    let line = NEXT_MESSAGE_LINE.load(Ordering::Relaxed).checked_sub(1)?;
    NEXT_MESSAGE_LINE.store(line, Ordering::Relaxed);
    // A local APIC that has not been brought up drops what is sent to it.
    CONTROLLER.lock().bring_up();
    let this_cpu = u64::from(local(LOCAL_ID) >> 24);
    Some(Message {
        line,
        // The address every local APIC listens at, with the CPU in it; the
        // data is the vector, delivered as an ordinary interrupt.
        address: LOCAL_APIC as u64 | this_cpu << 12,
        data: DEVICE_VECTOR + line,
    })
}

impl Controller {
    fn bring_up(&mut self) {
        if self.up {
            return;
        }
        self.up = true;
        // The older interrupt controller, where there is one, must stay
        // silent.
        // SAFETY: its two mask registers.
        unsafe {
            outb(0x21, 0xff);
            outb(0xa1, 0xff);
        }
        set_local(LINT0, MASKED);
        set_local(TASK_PRIORITY, 0);
        set_local(SPURIOUS, 1 << 8 | SPURIOUS_VECTOR);
    }

    /// How many times a second the timer counts. The first call sets the
    /// timer up, which takes a millisecond: a VM that never sleeps with a
    /// deadline never spends it.
    fn timer_hz(&mut self) -> u64 {
        if self.timer_hz != 0 {
            return self.timer_hz;
        }
        // The timer counts at a rate nothing reports. Measure it against
        // the clock for a millisecond.
        set_local(TIMER_DIVIDE, 0b1011);
        set_local(TIMER, TIMER_VECTOR | MASKED);
        set_local(TIMER_COUNT, u32::MAX);
        let started = monotonic_nanos();
        while monotonic_nanos() - started < 1_000_000 {
            core::hint::spin_loop();
        }
        let counted = u64::from(u32::MAX - local(TIMER_REMAINING));
        set_local(TIMER_COUNT, 0);
        self.timer_hz = (counted * 1000).max(1);
        set_local(TIMER, TIMER_VECTOR);
        self.timer_hz
    }
}

/// Sleeps until an enabled line is raised or the clock passes `deadline`
/// (as `monotonic_nanos` counts), and says which lines were raised. May
/// return early with nothing; callers look again and come back.
///
/// Without a controller there is nothing to sleep on, and this returns at
/// once.
pub fn wait(deadline: Option<u64>) -> Fired {
    let mut fired = Fired::new();
    if !PRESENT.load(Ordering::Relaxed) {
        core::hint::spin_loop();
        return fired;
    }
    let timer_hz = {
        let mut controller = CONTROLLER.lock();
        controller.bring_up();
        match deadline {
            Some(_) => controller.timer_hz(),
            None => 0,
        }
    };
    if let Some(deadline) = deadline {
        let Some(nanos) = deadline
            .checked_sub(monotonic_nanos())
            .filter(|&nanos| nanos > 0)
        else {
            return fired;
        };
        let count = (nanos as u128 * timer_hz as u128).div_ceil(1_000_000_000);
        set_local(TIMER_COUNT, count.clamp(1, u32::MAX as u128) as u32);
    }
    // SAFETY: interrupts are on only while the CPU is halted: `sti` takes
    // effect after the instruction that follows it, so nothing can slip in
    // between the two. The handler (`taken`) touches only `TAKEN`.
    unsafe { asm!("sti", "hlt", "cli", options(nomem, nostack)) };
    if deadline.is_some() {
        set_local(TIMER_COUNT, 0);
    }

    let taken = TAKEN.swap(0, Ordering::Relaxed);
    for line in 0..DEVICE_LINES {
        if taken & 1 << (DEVICE_VECTOR + line - FIRST_VECTOR as u32) != 0 {
            let _ = fired.try_push(line);
        }
    }
    fired
}

/// The interrupt handler, for every vector from `FIRST_VECTOR` up.
pub fn taken(vector: u64) {
    TAKEN.fetch_or(1 << (vector - FIRST_VECTOR), Ordering::Relaxed);
    if vector != u64::from(SPURIOUS_VECTOR) {
        set_local(END_OF_INTERRUPT, 0);
    }
}
