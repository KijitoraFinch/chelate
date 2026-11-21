//! Diagnostic output.
//!
//! This is for the kernel's own messages. It is slow by nature (on most
//! serial devices every byte is a trap to the VMM), so guest output must not
//! go through here, and the kernel itself says nothing unless something is
//! wrong: `println!` is for that. What it has to say about a run that goes
//! well is `log!`, which is only printed when the VM was started with
//! `chelate.verbose`.

use crate::platform::Console;
use core::fmt;
use core::sync::atomic::{AtomicBool, Ordering};
use spin::Mutex;

static CONSOLE: Mutex<Console> = Mutex::new(Console::None);
static VERBOSE: AtomicBool = AtomicBool::new(false);

pub fn init(console: Console, verbose: bool) {
    *CONSOLE.lock() = console;
    VERBOSE.store(verbose, Ordering::Relaxed);
}

/// Whether `log!` prints.
pub fn verbose() -> bool {
    VERBOSE.load(Ordering::Relaxed)
}

struct Writer(Console);

impl fmt::Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write(self.0, s.as_bytes());
        Ok(())
    }
}

fn write(console: Console, bytes: &[u8]) {
    let put: &dyn Fn(u8) = match console {
        Console::None => return,
        #[cfg(target_arch = "aarch64")]
        Console::Pl011 { base } => &move |byte| pl011_put(base, byte),
        #[cfg(target_arch = "aarch64")]
        Console::Ns16550Mmio { base } => &move |byte| {
            // SAFETY: `base` is the UART the platform description named.
            ns16550_put(
                |register| unsafe { ((base + register) as *const u8).read_volatile() },
                |register, value| unsafe { ((base + register) as *mut u8).write_volatile(value) },
                byte,
            )
        },
        #[cfg(target_arch = "x86_64")]
        Console::Ns16550 { port } => &move |byte| {
            use crate::arch::port::{inb, outb};
            // SAFETY: `port` is the UART the platform description named.
            ns16550_put(
                |register| unsafe { inb(port + register as u16) },
                |register, value| unsafe { outb(port + register as u16, value) },
                byte,
            )
        },
    };
    for &byte in bytes {
        if byte == b'\n' {
            put(b'\r');
        }
        put(byte);
    }
}

#[cfg(target_arch = "aarch64")]
fn pl011_put(base: usize, byte: u8) {
    const DR: usize = 0x00;
    const FR: usize = 0x18;
    const FR_TXFF: u32 = 1 << 5;
    // SAFETY: `base` is the PL011 the platform description named.
    unsafe {
        while ((base + FR) as *const u32).read_volatile() & FR_TXFF != 0 {
            core::hint::spin_loop();
        }
        ((base + DR) as *mut u32).write_volatile(byte as u32);
    }
}

/// Sends a byte on a 16550, given how to reach its registers.
fn ns16550_put(read: impl Fn(usize) -> u8, write: impl Fn(usize, u8), byte: u8) {
    const THR: usize = 0;
    const LSR: usize = 5;
    const LSR_THRE: u8 = 1 << 5;
    while read(LSR) & LSR_THRE == 0 {
        core::hint::spin_loop();
    }
    write(THR, byte);
}

/// Writes bytes as they are. For guest output when there is no better place
/// for it; see `output`.
pub fn write_raw(bytes: &[u8]) {
    let console = CONSOLE.lock();
    write(*console, bytes);
}

pub fn print(args: fmt::Arguments<'_>) {
    use fmt::Write;
    let console = CONSOLE.lock();
    let _ = Writer(*console).write_fmt(args);
}

/// Prints without waiting for whoever is printing to finish. For when the
/// kernel is going down, possibly from the middle of printing.
pub fn print_regardless(args: fmt::Arguments<'_>) {
    if CONSOLE.is_locked() {
        // SAFETY: there is one thread of execution, and whatever holds the
        // lock will not run again.
        unsafe { CONSOLE.force_unlock() };
    }
    print(args);
}

macro_rules! print {
    ($($arg:tt)*) => { $crate::console::print(format_args!($($arg)*)) };
}

macro_rules! println {
    () => { print!("\n") };
    ($($arg:tt)*) => {{
        $crate::console::print(format_args!($($arg)*));
        print!("\n");
    }};
}

/// `println!` for a VM started with `chelate.verbose`; nothing otherwise.
macro_rules! log {
    ($($arg:tt)*) => {
        if $crate::console::verbose() {
            println!($($arg)*);
        }
    };
}
