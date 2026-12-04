//! Exception handling.

use core::arch::{asm, global_asm};
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

global_asm!(
    include_str!("vectors.s"),
    handler = sym handle_exception,
    options(att_syntax)
);

/// Register state saved by the stubs. The layout is fixed by `vectors.s` and,
/// from `rip` on, by the CPU.
#[repr(C)]
pub struct TrapFrame {
    pub r15: u64,
    pub r14: u64,
    pub r13: u64,
    pub r12: u64,
    pub r11: u64,
    pub r10: u64,
    pub r9: u64,
    pub r8: u64,
    pub rbp: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rdx: u64,
    pub rcx: u64,
    pub rbx: u64,
    pub rax: u64,
    pub vector: u64,
    pub error: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

const DIVIDE_ERROR: u64 = 0;
const BREAKPOINT: u64 = 3;
const INVALID_OPCODE: u64 = 6;
const PAGE_FAULT: u64 = 14;

/// Number of vectors with a stub: the CPU's own exceptions.
const VECTORS: usize = 96;
const STUB_SIZE: usize = 16;
const KERNEL_CODE: u16 = 0x08;

/// An interrupt gate.
#[derive(Clone, Copy)]
#[repr(C)]
struct Gate {
    offset_low: u16,
    selector: u16,
    stack: u8,
    kind: u8,
    offset_middle: u16,
    offset_high: u32,
    reserved: u32,
}

static mut IDT: [Gate; VECTORS] = [Gate {
    offset_low: 0,
    selector: 0,
    stack: 0,
    kind: 0,
    offset_middle: 0,
    offset_high: 0,
    reserved: 0,
}; VECTORS];

#[repr(C, packed)]
struct TablePointer {
    limit: u16,
    base: u64,
}

static SELFTEST_HIT: AtomicBool = AtomicBool::new(false);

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
        static __exception_stubs: u8;
    }
    let stubs = &raw const __exception_stubs as usize;
    let idt = &raw mut IDT;
    for vector in 0..VECTORS {
        let stub = stubs + vector * STUB_SIZE;
        let gate = Gate {
            offset_low: stub as u16,
            selector: KERNEL_CODE,
            // Handlers run on the interrupted stack: there is only one
            // privilege level and one stack.
            stack: 0,
            kind: 0x8e, // present, interrupt gate
            offset_middle: (stub >> 16) as u16,
            offset_high: (stub >> 32) as u32,
            reserved: 0,
        };
        // SAFETY: this runs once, before anything else can touch the table.
        unsafe { (*idt)[vector] = gate };
    }
    let pointer = TablePointer {
        limit: (size_of::<[Gate; VECTORS]>() - 1) as u16,
        base: idt as u64,
    };
    // SAFETY: the table is valid for the lifetime of the kernel.
    unsafe { asm!("lidt [{}]", in(reg) &pointer, options(readonly, nostack)) };
}

/// Takes a trap on purpose and checks that execution resumes after it.
pub fn selftest() {
    // SAFETY: the handler recognizes the breakpoint and returns past it.
    unsafe { asm!("int3", options(nomem)) };
    // One VM exit that the hypervisor deals with by itself, for the sake of
    // CPUs that are emulated down to their virtualization (QEMU's AMD): on
    // the exit that follows the breakpoint they report it as still being
    // delivered, and a hypervisor that finds that on a device access gives
    // the VM up. Seven boots in eight ended that way where the next exit
    // was the first look at a device.
    #[allow(unused_unsafe, reason = "`__cpuid` is safe from Rust 1.94")]
    let _ = unsafe { core::arch::x86_64::__cpuid(0) };
    assert!(
        SELFTEST_HIT.swap(false, Ordering::Relaxed),
        "the exception handler did not run"
    );
}

extern "C" fn handle_exception(frame: &mut TrapFrame) {
    let fault_address: usize;
    // SAFETY: reading CR2 has no side effects.
    unsafe { asm!("mov {}, cr2", out(reg) fault_address, options(nomem, nostack)) };

    if frame.vector >= super::interrupts::FIRST_VECTOR {
        super::interrupts::taken(frame.vector);
        return;
    }

    if frame.vector == BREAKPOINT {
        // A breakpoint is reported after the instruction, so returning
        // resumes past it.
        SELFTEST_HIT.store(true, Ordering::Relaxed);
        return;
    }

    // The faults compiled WebAssembly raises on purpose: division errors,
    // `ud2` for explicit traps, and accesses to guard pages.
    if matches!(frame.vector, DIVIDE_ERROR | INVALID_OPCODE | PAGE_FAULT) {
        let handler = TRAP_HANDLER.load(Ordering::Relaxed);
        if handler != 0 {
            // SAFETY: only `set_trap_handler` stores here, and it stores a
            // `TrapHandler`.
            let handler: TrapHandler = unsafe { core::mem::transmute(handler) };
            handler(
                frame.rip as usize,
                frame.rbp as usize,
                frame.vector == PAGE_FAULT,
                fault_address,
            );
        }
    }

    crate::die(format_args!(
        "kernel fault: vector {}, error {:#x}, rip {:#x}, cr2 {fault_address:#x}",
        frame.vector, frame.error, frame.rip
    ))
}
