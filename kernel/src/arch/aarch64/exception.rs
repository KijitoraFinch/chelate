//! Exception handling.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

global_asm!(include_str!("vectors.s"), handler = sym handle_exception);

/// Register state saved by the vectors. The layout is fixed by `vectors.s`.
#[repr(C)]
pub struct TrapFrame {
    pub x: [u64; 31],
    pub elr: u64,
    pub spsr: u64,
    _pad: u64,
    pub q: [u128; 32],
    pub fpsr: u64,
    pub fpcr: u64,
}

const _: () = assert!(core::mem::size_of::<TrapFrame>() == 800);

/// Exception class for a `brk` instruction.
const EC_BRK: u64 = 0x3c;
/// The `brk` immediate `selftest` uses.
const SELFTEST_BRK: u64 = 0x7e57;

static SELFTEST_HIT: AtomicBool = AtomicBool::new(false);

/// Vector index of a synchronous exception taken from the kernel itself.
const SYNC_FROM_KERNEL: u64 = 4;

/// Called for faults in kernel-level code, which includes compiled
/// WebAssembly. Arguments are the faulting instruction, the frame pointer,
/// and the address that was accessed if the fault was a memory access.
///
/// The handler returns only if the fault is not one it recognizes. When it
/// does recognize it, it abandons the interrupted code and resumes elsewhere.
pub type TrapHandler =
    extern "C" fn(pc: usize, fp: usize, has_faulting_addr: bool, faulting_addr: usize);

static TRAP_HANDLER: AtomicUsize = AtomicUsize::new(0);

pub fn set_trap_handler(handler: TrapHandler) {
    TRAP_HANDLER.store(handler as usize, Ordering::Relaxed);
}

pub fn init() {
    unsafe extern "C" {
        static __exception_vectors: u8;
    }
    // SAFETY: the vector table is valid for the lifetime of the kernel.
    unsafe {
        asm!(
            "msr vbar_el1, {vectors}",
            "isb",
            vectors = in(reg) &raw const __exception_vectors as usize,
            options(nomem, nostack),
        );
    }
}

/// Takes a trap on purpose and checks that execution resumes after it.
pub fn selftest() {
    // SAFETY: the handler recognizes this breakpoint and steps over it.
    unsafe { asm!("brk #0x7e57", options(nomem, nostack)) };
    assert!(
        SELFTEST_HIT.swap(false, Ordering::Relaxed),
        "the exception handler did not run"
    );
}

extern "C" fn handle_exception(kind: u64, frame: &mut TrapFrame) {
    let (esr, far): (u64, u64);
    // SAFETY: reading the syndrome registers has no side effects.
    unsafe {
        asm!("mrs {}, esr_el1", out(reg) esr, options(nomem, nostack));
        asm!("mrs {}, far_el1", out(reg) far, options(nomem, nostack));
    }
    let class = (esr >> 26) & 0x3f;

    if class == EC_BRK && esr & 0xffff == SELFTEST_BRK {
        SELFTEST_HIT.store(true, Ordering::Relaxed);
        frame.elr += 4;
        return;
    }

    if kind == SYNC_FROM_KERNEL {
        let handler = TRAP_HANDLER.load(Ordering::Relaxed);
        if handler != 0 {
            // SAFETY: only `set_trap_handler` stores here, and it stores a
            // `TrapHandler`.
            let handler: TrapHandler = unsafe { core::mem::transmute(handler) };
            // Instruction and data aborts carry the address that was accessed.
            let is_abort = matches!(class, 0x20 | 0x21 | 0x24 | 0x25);
            handler(
                frame.elr as usize,
                frame.x[29] as usize,
                is_abort,
                far as usize,
            );
        }
    }

    crate::die(format_args!(
        "kernel fault: vector {kind}, esr {esr:#x} (class {class:#x}), elr {:#x}, far {far:#x}",
        frame.elr
    ))
}
