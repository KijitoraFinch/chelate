//! Interrupts, used only to sleep.
//!
//! The CPU never takes an interrupt: they stay masked for the life of the
//! kernel, so no code is ever interrupted and there are no interrupt
//! handlers. An interrupt does one thing, which is end a `wait`: `wfi`
//! returns when one is pending whether or not the CPU would take it, and
//! `wait` then takes it off the interrupt controller by hand.
//!
//! The controller is a GICv3, and the deadline is the virtual timer. Neither
//! is touched until something first has to sleep, because setting them up
//! costs VM exits.

use crate::arch::{Fired, mmio};
use crate::platform::{Interrupt, InterruptController};
use core::arch::asm;
use spin::Mutex;

/// The virtual timer's interrupt. Every VMM this kernel runs on wires it
/// here, as the architecture recommends.
const TIMER: u32 = 27;
/// Interrupt numbers from here up are answers that mean "none".
const SPECIAL: u32 = 1020;
/// Priority for everything. Lower than the mask below, so nothing is held
/// back.
const PRIORITY: u32 = 0xa0a0_a0a0;

// The distributor's registers: one set for the interrupts shared between
// CPUs, which are the devices'.
const DISTRIBUTOR_CONTROL: usize = 0x0000;
const GROUP: usize = 0x0080;
const SET_ENABLE: usize = 0x0100;
const PRIORITIES: usize = 0x0400;
const CONFIGURATION: usize = 0x0c00;
const ROUTE: usize = 0x6000;
// The redistributor's: the same for the interrupts private to this CPU,
// which are the timer's, in its second page.
const WAKE: usize = 0x0014;
const PRIVATE: usize = 0x1_0000;

struct Controller {
    distributor: usize,
    redistributor: usize,
    /// Whether the controller has been set up.
    up: bool,
    /// What the distributor's registers were last given, for the registers
    /// that hold several lines each: this side writes them whole.
    groups: [u32; 32],
    configurations: [u32; 64],
}

static CONTROLLER: Mutex<Option<Controller>> = Mutex::new(None);

/// Remembers where the controller is. Touches nothing.
pub fn init(controller: InterruptController) {
    if let InterruptController::GicV3 {
        distributor,
        redistributor,
    } = controller
    {
        *CONTROLLER.lock() = Some(Controller {
            distributor,
            redistributor,
            up: false,
            groups: [0; 32],
            configurations: [0; 64],
        });
    }
}

/// Makes `wait` end when `line` is raised. Returns false if that cannot be
/// arranged, in which case whoever would have slept has to keep looking.
pub fn enable(line: Interrupt) -> bool {
    let mut controller = CONTROLLER.lock();
    let Some(controller) = controller.as_mut() else {
        return false;
    };
    let number = line.number as usize;
    if !(32..1020).contains(&number) {
        return false;
    }
    controller.bring_up();

    let bit = 1 << (number % 32);
    controller.groups[number / 32] |= bit;
    if line.edge {
        controller.configurations[number / 16] |= 2 << (number % 16 * 2);
    }
    let distributor = controller.distributor;
    // SAFETY: the platform described a GICv3 distributor here.
    unsafe {
        mmio::write32(
            distributor + GROUP + number / 32 * 4,
            controller.groups[number / 32],
        );
        mmio::write32(distributor + PRIORITIES + number / 4 * 4, PRIORITY);
        mmio::write32(
            distributor + CONFIGURATION + number / 16 * 4,
            controller.configurations[number / 16],
        );
        // To this CPU, which is the only one: its address is all zeroes.
        mmio::write64(distributor + ROUTE + number * 8, 0);
        mmio::write32(distributor + SET_ENABLE + number / 32 * 4, bit);
    }
    true
}

impl Controller {
    fn bring_up(&mut self) {
        if self.up {
            return;
        }
        self.up = true;
        let private = self.redistributor + PRIVATE;
        // SAFETY: the platform described a GICv3 here. The system registers
        // are the CPU's side of it.
        unsafe {
            // Talk to the CPU's side through system registers.
            asm!(
                "mrs {tmp}, S3_0_C12_C12_5", // ICC_SRE_EL1
                "orr {tmp}, {tmp}, #1",
                "msr S3_0_C12_C12_5, {tmp}",
                "isb",
                tmp = out(reg) _,
                options(nomem, nostack),
            );
            // Route by CPU address, and pass on the one group in use.
            mmio::write32(self.distributor + DISTRIBUTOR_CONTROL, 1 << 4 | 1 << 1);
            // Tell the redistributor this CPU is awake, and wait for it to
            // agree.
            mmio::write32(self.redistributor + WAKE, 0);
            while mmio::read32(self.redistributor + WAKE) & 1 << 2 != 0 {}
            // The timer's interrupt.
            mmio::write32(private + GROUP, u32::MAX);
            mmio::write32(private + PRIORITIES + TIMER as usize / 4 * 4, PRIORITY);
            mmio::write32(private + SET_ENABLE, 1 << TIMER);
            asm!(
                "msr S3_0_C4_C6_0, {mask}",    // ICC_PMR_EL1: hold nothing back
                "msr S3_0_C12_C12_3, xzr",     // ICC_BPR1_EL1
                "msr S3_0_C12_C12_4, xzr",     // ICC_CTLR_EL1
                "msr S3_0_C12_C12_7, {one}",   // ICC_IGRPEN1_EL1: deliver
                "isb",
                mask = in(reg) 0xffu64,
                one = in(reg) 1u64,
                options(nomem, nostack),
            );
        }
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
    match CONTROLLER.lock().as_mut() {
        // The timer needs the controller too.
        Some(controller) => controller.bring_up(),
        None => {
            core::hint::spin_loop();
            return fired;
        }
    }
    // SAFETY: the timer and the CPU's side of the controller are this
    // module's alone.
    unsafe {
        if let Some(deadline) = deadline {
            let frequency: u64;
            asm!("mrs {}, cntfrq_el0", out(reg) frequency, options(nomem, nostack));
            let ticks = (deadline as u128 * frequency as u128).div_ceil(1_000_000_000) as u64;
            asm!(
                "msr cntv_cval_el0, {ticks}",
                "msr cntv_ctl_el0, {on}",
                ticks = in(reg) ticks,
                on = in(reg) 1u64,
                options(nomem, nostack),
            );
        }
        // Returns as soon as an interrupt is pending, which may be already.
        asm!("wfi", options(nomem, nostack));
        // The timer keeps its line raised until it is turned off.
        asm!("msr cntv_ctl_el0, xzr", options(nomem, nostack));

        loop {
            let taken: u64;
            asm!("mrs {}, S3_0_C12_C12_0", out(reg) taken, options(nomem, nostack)); // ICC_IAR1_EL1
            let number = taken as u32 & 0xff_ffff;
            if number >= SPECIAL {
                break;
            }
            if number != TIMER {
                let _ = fired.try_push(number);
            }
            asm!("msr S3_0_C12_C12_1, {}", in(reg) taken, options(nomem, nostack)); // ICC_EOIR1_EL1
        }
    }
    fired
}
