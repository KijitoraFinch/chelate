mod acpi;
mod exception;
pub mod interrupts;
pub mod paging;
pub mod pci;
pub mod port;
mod pvclock;
mod pvh;
mod rtc;
mod time;

use core::arch::{asm, global_asm};

pub use exception::{TrapHandler, selftest, set_trap_handler};
pub use rtc::wall_clock;
pub use time::monotonic_nanos;

global_asm!(
    include_str!("boot.s"),
    entry = sym rust_entry,
    options(att_syntax)
);

/// First Rust code to run. `start_info` is what the PVH loader passed.
extern "C" fn rust_entry(start_info: *const u8) -> ! {
    exception::init();
    // SAFETY: the boot protocol guarantees what `start_info` points at.
    let platform = unsafe { pvh::discover(start_info) };
    interrupts::init(platform.interrupt_controller);
    rtc::init(platform.wall_clock);
    let has_clock = time::init();
    crate::console::init(
        platform.console,
        crate::config::verbose(platform.command_line),
    );
    if !has_clock {
        println!("no PIT to measure the timestamp counter against: the clock reads 0");
    }
    crate::kernel_main(&platform)
}

/// Whether the CPU has a feature, by the name Rust's standard library uses
/// for it. `None` means this kernel does not know the feature.
///
/// Features that need the kernel to manage extra register state (AVX and
/// later) are reported as absent, because it does not.
pub fn host_feature(name: &str) -> Option<bool> {
    #[allow(unused_unsafe, reason = "`__cpuid` is safe from Rust 1.94")]
    let cpuid = |leaf, subleaf| unsafe { core::arch::x86_64::__cpuid_count(leaf, subleaf) };
    let basic = cpuid(1, 0);
    let extended_features = if cpuid(0, 0).eax >= 7 {
        cpuid(7, 0).ebx
    } else {
        0
    };
    let extended = if cpuid(0x8000_0000, 0).eax >= 0x8000_0001 {
        cpuid(0x8000_0001, 0).ecx
    } else {
        0
    };
    let bit = |register: u32, bit: u32| Some(register >> bit & 1 != 0);
    match name {
        "sse3" => bit(basic.ecx, 0),
        "ssse3" => bit(basic.ecx, 9),
        "cmpxchg16b" => bit(basic.ecx, 13),
        "sse4.1" => bit(basic.ecx, 19),
        "sse4.2" => bit(basic.ecx, 20),
        "popcnt" => bit(basic.ecx, 23),
        "bmi1" => bit(extended_features, 3),
        "bmi2" => bit(extended_features, 8),
        "lzcnt" => bit(extended, 5),
        "avx" | "avx2" | "fma" | "avxvnni" | "avx512bitalg" | "avx512dq" | "avx512f"
        | "avx512vl" | "avx512vbmi" | "avx512vnni" => Some(false),
        _ => None,
    }
}

/// Stops the virtual machine.
///
/// There is no power-off request that every x86 VMM implements without ACPI,
/// so this resets instead, and the VMM is expected to treat a reset as the
/// end of the VM (Firecracker always does; QEMU does with `-no-reboot`).
pub fn power_off() -> ! {
    /// How long a VMM may take to act on the reset line. Long, because
    /// running out of it turns a run that went well into one that the VMM
    /// reports as a crash; only a VMM without the line ever waits it out.
    const PATIENCE: u64 = 1_000_000_000;

    #[repr(C, packed)]
    struct TablePointer {
        limit: u16,
        base: u64,
    }
    let empty = TablePointer { limit: 0, base: 0 };
    // SAFETY: nothing runs after this.
    unsafe {
        // Pulse the reset line through the keyboard controller.
        port::outb(0x64, 0xfe);
        // Firecracker takes note of the pulse and ends the VM a moment later,
        // from another thread. Give it that moment: what follows ends the VM
        // too, but as a crash, which it reports as one.
        let started = monotonic_nanos();
        while started != 0 && monotonic_nanos() - started < PATIENCE {
            core::hint::spin_loop();
        }
        // Where there is no keyboard controller: an exception with no handler
        // table is a triple fault, which resets the CPU.
        asm!("lidt [{}]", "int3", in(reg) &empty, options(nostack));
    }
    loop {
        // SAFETY: halting has no preconditions.
        unsafe { asm!("hlt", options(nomem, nostack)) };
    }
}
