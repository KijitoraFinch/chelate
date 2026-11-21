//! The chelate guest kernel.
//!
//! Runs directly on a MicroVM in a single address space at the highest
//! privilege level. Everything architecture-specific lives under `arch`;
//! everything else is written against `platform::Platform`, which describes
//! the machine without saying how it was discovered.

#![no_std]
#![no_main]

extern crate alloc;

// Declared first: the modules below use its `println!`.
#[macro_use]
mod console;

mod arch;
mod config;
mod event;
mod heap;
mod host;
mod loader;
mod net;
mod platform;
mod resource;
mod runtime;
mod virtio;
mod vm;
mod wasi;
mod wasmtime_platform;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use platform::Platform;

/// Architecture-independent entry point, called once the boot code has a
/// stack, working exception vectors, and a description of the machine.
fn kernel_main(platform: &Platform) -> ! {
    console::init(platform.console, config::verbose(platform.command_line));
    let ram: usize = platform.ram.iter().map(|region| region.size).sum();
    RAM_MIB.store(ram >> 20, Ordering::Relaxed);
    log!("chelate kernel {}", env!("CARGO_PKG_VERSION"));
    log!("  image   {}", platform.image);
    for ram in &platform.ram {
        log!("  ram     {ram}");
    }
    if platform.unusable_ram > 0 {
        println!(
            "chelate: {} MiB of the VM's RAM cannot be reached and go unused",
            platform.unusable_ram >> 20
        );
    }

    let free = platform.free_regions();
    if free.is_empty() {
        panic!("the machine has no free memory");
    }
    for region in &free {
        log!("  heap    {region}");
    }
    // SAFETY: the regions are RAM that neither the image nor any boot data
    // occupies, and nothing else has been handed them.
    unsafe { heap::init(free) };

    // Take a trap and come back: without that, a guest program's first
    // mistake would be the kernel's end.
    arch::selftest();
    log!("  exception vectors work");

    virtio::init(platform);

    let host::Streams { stdio, status } = host::open();

    log!("running guest");
    let config = config::parse(platform.command_line);
    if let Some(network) = &config.network {
        net::init(network);
    }
    let code = runtime::run(stdio, config);
    log!("guest exited with code {code}");
    status.report(code);
    host::settle();

    let stats = virtio::stats();
    log!(
        "virtio notifications: {} block, {} console, {} vsock, {} entropy, {} network; slept {} times",
        stats.block,
        stats.console,
        stats.vsock,
        stats.entropy,
        stats.network,
        stats.sleeps
    );

    log!("bye");
    arch::power_off()
}

/// The exit status of a run that the kernel could not see through. It is
/// also what a launcher makes of a VM that reported no status at all.
const STATUS_KERNEL_FAILED: &str = "125\n";

/// Ends everything because the kernel itself cannot go on: says why, on the
/// diagnostic serial port and to whoever ran the guest program, and powers
/// the machine off.
pub fn die(reason: core::fmt::Arguments<'_>) -> ! {
    use core::fmt::Write;

    // Dying can itself go wrong. The second time, nothing more is tried.
    static DYING: AtomicBool = AtomicBool::new(false);
    if DYING.swap(true, Ordering::Relaxed) {
        arch::power_off()
    }

    // No heap: running out of it is a likely reason to be here. A reason
    // too long for the buffer is cut short.
    let mut message = arrayvec::ArrayString::<1024>::new();
    let _ = write!(message, "chelate: {reason}");
    let _ = message.try_push('\n');

    console::print_regardless(format_args!("{message}"));
    host::last_words(&message, STATUS_KERNEL_FAILED);
    arch::power_off()
}

/// How much RAM the VM has, for telling whoever chose that number when it
/// turns out too small.
static RAM_MIB: AtomicUsize = AtomicUsize::new(0);

/// What to say about memory having run out.
pub struct OutOfMemory;

impl core::fmt::Display for OutOfMemory {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "out of memory: the VM's RAM ({} MiB that the kernel can use) is not enough for this guest program",
            RAM_MIB.load(Ordering::Relaxed)
        )
    }
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    use core::fmt::Write;

    // One panic says nothing against the kernel: the one Rust raises for a
    // request the heap refused, when whoever asked had no plan for that.
    // Compiling the guest program is full of those.
    if let Some(size) = heap::refused() {
        let mut said = arrayvec::ArrayString::<96>::new();
        let mut raised = arrayvec::ArrayString::<96>::new();
        let _ = write!(said, "{}", info.message());
        let _ = write!(raised, "memory allocation of {size} bytes failed");
        if said == raised {
            die(format_args!("{OutOfMemory}"))
        }
    }
    die(format_args!("kernel panic: {info}"))
}
