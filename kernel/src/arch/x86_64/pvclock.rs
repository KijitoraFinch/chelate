//! KVM's paravirtual clock.
//!
//! Under KVM the host tells the guest two things through memory the guest
//! points it at: how the CPU's timestamp counter relates to the time since
//! the VM started, and what time it was in the world when the VM started.
//! The first saves measuring the counter's frequency against a timer; the
//! second is the only wall clock some VMs have (Firecracker's have no clock
//! chip).
//!
//! Naming the memory is two VM exits, once; reading it afterwards is none.

use core::arch::asm;
use core::arch::x86_64::{__cpuid, _rdtsc};
use core::ptr::{addr_of, addr_of_mut, read_volatile};
use core::sync::atomic::{AtomicBool, Ordering};

/// Where a hypervisor says who it is, and what it offers.
const SIGNATURE: u32 = 0x4000_0000;
const FEATURES: u32 = 0x4000_0001;
/// In the features: the clock, under the register numbers below.
const FEATURE_CLOCK: u32 = 1 << 3;

/// Written with an address: the host puts a `WallClock` there, now.
const MSR_WALL_CLOCK: u32 = 0x4b56_4d00;
/// Written with an address and `ENABLE`: the host keeps a `TimeInfo` there.
const MSR_SYSTEM_TIME: u32 = 0x4b56_4d01;
const ENABLE: u64 = 1;

/// `struct pvclock_wall_clock`: the time in the world when the VM's own
/// time, as `TimeInfo` counts it, was zero.
#[repr(C)]
struct WallClock {
    /// Odd while the host is writing.
    version: u32,
    seconds: u32,
    nanoseconds: u32,
}

/// `struct pvclock_vcpu_time_info`: what the VM's time was at one reading
/// of the timestamp counter, and how fast the counter runs.
#[repr(C)]
struct TimeInfo {
    /// Odd while the host is writing.
    version: u32,
    _pad0: u32,
    tsc_timestamp: u64,
    /// Nanoseconds.
    system_time: u64,
    /// Counter ticks, shifted by `tsc_shift`, times this, divided by 2^32,
    /// are nanoseconds.
    tsc_to_system_mul: u32,
    tsc_shift: i8,
    flags: u8,
    _pad1: [u8; 2],
}

/// The host writes to these, at times of its choosing, for as long as the
/// VM runs.
#[repr(C, align(64))]
struct Shared<T>(T);

static mut WALL_CLOCK: Shared<WallClock> = Shared(WallClock {
    version: 0,
    seconds: 0,
    nanoseconds: 0,
});
static mut TIME_INFO: Shared<TimeInfo> = Shared(TimeInfo {
    version: 0,
    _pad0: 0,
    tsc_timestamp: 0,
    system_time: 0,
    tsc_to_system_mul: 0,
    tsc_shift: 0,
    flags: 0,
    _pad1: [0; 2],
});

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Whether the host is KVM and offers the clock.
pub fn offered() -> bool {
    #[allow(unused_unsafe, reason = "`__cpuid` is safe from Rust 1.94")]
    let (hypervisor, signature, features) =
        unsafe { (__cpuid(1), __cpuid(SIGNATURE), __cpuid(FEATURES)) };
    // Outside a VM the leaves above answer with whatever the CPU's last
    // ordinary leaf says, so ask first whether this is one.
    hypervisor.ecx >> 31 & 1 != 0
        && signature.ebx == u32::from_le_bytes(*b"KVMK")
        && signature.ecx == u32::from_le_bytes(*b"VMKV")
        && signature.edx == u32::from_le_bytes(*b"M\0\0\0")
        && features.eax & FEATURE_CLOCK != 0
}

/// # Safety
///
/// The register must exist and accept the value.
unsafe fn write_msr(register: u32, value: u64) {
    unsafe {
        asm!(
            "wrmsr",
            in("ecx") register,
            in("eax") value as u32,
            in("edx") (value >> 32) as u32,
            options(nomem, nostack, preserves_flags),
        );
    }
}

/// Has the host keep `TIME_INFO`. Returns false if it does not offer to.
fn enable() -> bool {
    if ENABLED.load(Ordering::Relaxed) {
        return true;
    }
    if !offered() {
        return false;
    }
    // SAFETY: the host offers the register, and the address is of memory
    // that is this module's for good. The kernel is mapped where it lies,
    // so the address is the physical one the host wants.
    unsafe { write_msr(MSR_SYSTEM_TIME, addr_of_mut!(TIME_INFO) as u64 | ENABLE) };
    ENABLED.store(true, Ordering::Relaxed);
    true
}

/// A reading of `TIME_INFO` that the host was not in the middle of changing.
fn time_info() -> TimeInfo {
    loop {
        // SAFETY: the memory is this module's; the host may write to it at
        // any time, which is what the version is for.
        let (before, info, after) = unsafe {
            let version = addr_of!(TIME_INFO.0.version);
            (
                read_volatile(version),
                read_volatile(addr_of!(TIME_INFO.0)),
                read_volatile(version),
            )
        };
        if before == after && before & 1 == 0 {
            return info;
        }
        core::hint::spin_loop();
    }
}

impl TimeInfo {
    /// Nanoseconds that `ticks` of the counter take.
    fn nanos(&self, ticks: u64) -> u64 {
        let shifted = if self.tsc_shift >= 0 {
            ticks << self.tsc_shift
        } else {
            ticks >> -self.tsc_shift
        };
        ((shifted as u128 * self.tsc_to_system_mul as u128) >> 32) as u64
    }

    /// The VM's time now, in nanoseconds.
    fn now(&self) -> u64 {
        // SAFETY: reading the timestamp counter has no side effects.
        let ticks = unsafe { _rdtsc() };
        self.system_time + self.nanos(ticks.saturating_sub(self.tsc_timestamp))
    }
}

/// How many times a second the timestamp counter ticks, if the host says.
pub fn counter_frequency() -> Option<u64> {
    if !enable() {
        return None;
    }
    let info = time_info();
    if info.tsc_to_system_mul == 0 {
        return None;
    }
    // The inverse of `nanos`, for a second's worth of nanoseconds.
    let unshifted = (1_000_000_000u128 << 32) / info.tsc_to_system_mul as u128;
    let frequency = if info.tsc_shift >= 0 {
        unshifted >> info.tsc_shift
    } else {
        unshifted << -info.tsc_shift
    };
    u64::try_from(frequency)
        .ok()
        .filter(|frequency| *frequency != 0)
}

/// What time the host says it is, in nanoseconds since the Unix epoch, if
/// it says. This leaves the VM, once.
pub fn wall_clock() -> Option<u64> {
    if !enable() {
        return None;
    }
    // SAFETY: as in `enable`. The host fills the memory in before the write
    // to the register returns.
    let started = unsafe {
        write_msr(MSR_WALL_CLOCK, addr_of_mut!(WALL_CLOCK) as u64);
        loop {
            let version = addr_of!(WALL_CLOCK.0.version);
            let (before, clock, after) = (
                read_volatile(version),
                read_volatile(addr_of!(WALL_CLOCK.0)),
                read_volatile(version),
            );
            if before == after && before & 1 == 0 {
                break clock;
            }
            core::hint::spin_loop();
        }
    };
    let started = u64::from(started.seconds) * 1_000_000_000 + u64::from(started.nanoseconds);
    // No date at all means the host did not fill it in.
    (started != 0).then(|| started + time_info().now())
}
