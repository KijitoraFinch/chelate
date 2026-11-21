//! The virtio-mmio transport: a device's registers.
//!
//! Only virtio 1.x. Every register access is a VM exit, so nothing here reads
//! a register it can do without.

use super::Error;
use crate::arch::{Fired, interrupts, mmio};
use crate::platform::Interrupt;
use arrayvec::ArrayVec;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

mod register {
    pub const MAGIC: usize = 0x000;
    pub const VERSION: usize = 0x004;
    pub const DEVICE_ID: usize = 0x008;
    pub const DEVICE_FEATURES: usize = 0x010;
    pub const DEVICE_FEATURES_SELECT: usize = 0x014;
    pub const DRIVER_FEATURES: usize = 0x020;
    pub const DRIVER_FEATURES_SELECT: usize = 0x024;
    pub const QUEUE_SELECT: usize = 0x030;
    pub const QUEUE_SIZE_MAX: usize = 0x034;
    pub const QUEUE_SIZE: usize = 0x038;
    pub const QUEUE_READY: usize = 0x044;
    pub const QUEUE_NOTIFY: usize = 0x050;
    pub const INTERRUPT_ACKNOWLEDGE: usize = 0x064;
    pub const STATUS: usize = 0x070;
    pub const QUEUE_DESCRIPTORS: usize = 0x080;
    pub const QUEUE_DRIVER: usize = 0x090;
    pub const QUEUE_DEVICE: usize = 0x0a0;
    pub const CONFIG: usize = 0x100;
}

mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
}

/// How much address space the registers take, up to where the device's own
/// configuration starts.
pub const REGISTERS: usize = register::CONFIG;

/// "virt", little-endian.
const MAGIC: u32 = 0x7472_6976;

/// The device speaks virtio 1.x.
const FEATURE_VERSION_1: u64 = 1 << 32;
/// Each side tells the other when it next wants to be notified, instead of
/// being notified every time.
pub const FEATURE_EVENT_INDEX: u64 = 1 << 29;

pub struct Transport {
    base: usize,
    /// What the status register holds.
    status: u32,
    /// Counts the notifications sent through this transport.
    notifications: &'static AtomicU64,
    /// The line the device interrupts on, and whether the interrupt
    /// controller has been told to pass it on.
    interrupt: Option<Interrupt>,
    listening: bool,
}

/// The lines that have been raised and whose devices have not been answered.
/// A device that is not answered may not raise its line again.
static RAISED: Mutex<ArrayVec<u32, 16>> = Mutex::new(ArrayVec::new_const());

/// Records which lines ended a sleep.
pub fn note_raised(fired: &Fired) {
    let mut raised = RAISED.lock();
    for &line in fired {
        if !raised.contains(&line) {
            let _ = raised.try_push(line);
        }
    }
}

impl Transport {
    /// Looks for a device behind the transport at `base`, giving its type's
    /// number along with the transport. Leaves the device untouched.
    ///
    /// # Safety
    ///
    /// The platform must have described a virtio-mmio transport at `base`,
    /// and nothing else may use it.
    pub unsafe fn probe(base: usize, interrupt: Option<Interrupt>) -> Option<(Self, u32)> {
        let transport = Self {
            base,
            status: 0,
            notifications: &UNCOUNTED,
            interrupt,
            listening: false,
        };
        // Zero is what a transport with nothing plugged in says, and most are
        // like that, so this is the first question.
        let device = transport.read(register::DEVICE_ID);
        if device == 0 || transport.read(register::MAGIC) != MAGIC {
            return None;
        }
        if transport.read(register::VERSION) != 2 {
            println!("device {device} at {base:#x} speaks virtio before 1.0: ignored");
            return None;
        }
        Some((transport, device))
    }

    pub fn base(&self) -> usize {
        self.base
    }

    /// Notifications sent from here on are added to `counter`.
    pub fn count_notifications_in(&mut self, counter: &'static AtomicU64) {
        self.notifications = counter;
    }

    /// Resets the device and agrees on features with it: those among `wanted`
    /// that it offers, and what the transport itself uses. Returns what was
    /// agreed.
    pub fn negotiate(&mut self, wanted: u64) -> Result<u64, Error> {
        // The steps go one at a time: Firecracker refuses a status that skips
        // one.
        self.set_status(0);
        self.set_status(status::ACKNOWLEDGE);
        self.set_status(self.status | status::DRIVER);

        self.write(register::DEVICE_FEATURES_SELECT, 0);
        let low = self.read(register::DEVICE_FEATURES);
        self.write(register::DEVICE_FEATURES_SELECT, 1);
        let high = self.read(register::DEVICE_FEATURES);
        let offered = u64::from(high) << 32 | u64::from(low);
        if offered & FEATURE_VERSION_1 == 0 {
            return Err(Error::Unsupported("the device does not offer virtio 1.x"));
        }

        let agreed = offered & (wanted | FEATURE_VERSION_1 | FEATURE_EVENT_INDEX);
        self.write(register::DRIVER_FEATURES_SELECT, 0);
        self.write(register::DRIVER_FEATURES, agreed as u32);
        self.write(register::DRIVER_FEATURES_SELECT, 1);
        self.write(register::DRIVER_FEATURES, (agreed >> 32) as u32);
        self.set_status(self.status | status::FEATURES_OK);
        if self.read(register::STATUS) & status::FEATURES_OK == 0 {
            return Err(Error::Unsupported("the device refused the features"));
        }
        Ok(agreed)
    }

    /// Selects queue `index` for `enable_queue`, and gives the most entries
    /// the device lets it have. Zero means there is no such queue.
    pub fn select_queue(&mut self, index: u16) -> u16 {
        self.write(register::QUEUE_SELECT, u32::from(index));
        self.read(register::QUEUE_SIZE_MAX).min(1 << 15) as u16
    }

    /// Tells the device where the selected queue's three parts are, and that
    /// it is ready.
    pub fn enable_queue(&mut self, size: u16, descriptors: usize, driver: usize, device: usize) {
        self.write(register::QUEUE_SIZE, u32::from(size));
        self.write_address(register::QUEUE_DESCRIPTORS, descriptors);
        self.write_address(register::QUEUE_DRIVER, driver);
        self.write_address(register::QUEUE_DEVICE, device);
        self.write(register::QUEUE_READY, 1);
    }

    /// Tells the device that setup is over. It may use its queues from now.
    pub fn start(&mut self) {
        self.set_status(self.status | status::DRIVER_OK);
    }

    /// Tells the device that queue `queue` has new buffers. This is the VM
    /// exit that I/O costs.
    pub fn notify(&mut self, queue: u16) {
        self.write(register::QUEUE_NOTIFY, u32::from(queue));
        self.notifications.fetch_add(1, Ordering::Relaxed);
    }

    /// Gets ready for the device's interrupt to end a sleep. Returns false
    /// if it cannot: there is no usable line, and whoever waits for the
    /// device has to keep looking instead of sleeping.
    ///
    /// The first call is what sets up the line, at the cost of a few VM
    /// exits. A device nobody sleeps on never pays them.
    pub fn listen(&mut self) -> bool {
        let Some(line) = self.interrupt else {
            return false;
        };
        if !self.listening {
            if !interrupts::enable(line) {
                self.interrupt = None;
                return false;
            }
            self.listening = true;
        }
        // If the line was raised earlier, answer the device now, so that it
        // can raise it again: both of virtio's reasons at once, unread.
        let mut raised = RAISED.lock();
        if let Some(at) = raised.iter().position(|&raised| raised == line.number) {
            raised.swap_remove(at);
            self.write(register::INTERRUPT_ACKNOWLEDGE, 0b11);
        }
        true
    }

    /// Stops the device, which makes it let go of the memory it was given.
    /// Only `negotiate` makes it usable again.
    pub fn reset(&mut self) {
        self.set_status(0);
    }

    /// Reads 32 bits of the device's own configuration, `offset` bytes in.
    pub fn config(&self, offset: usize) -> u32 {
        self.read(register::CONFIG + offset)
    }

    fn set_status(&mut self, status: u32) {
        self.write(register::STATUS, status);
        self.status = status;
    }

    fn write_address(&mut self, register: usize, address: usize) {
        self.write(register, address as u32);
        self.write(register + 4, (address as u64 >> 32) as u32);
    }

    fn read(&self, register: usize) -> u32 {
        // SAFETY: `probe`'s caller vouched for the registers.
        unsafe { mmio::read32(self.base + register) }
    }

    fn write(&mut self, register: usize, value: u32) {
        // SAFETY: as in `read`. The device only ever touches memory this
        // driver handed it.
        unsafe { mmio::write32(self.base + register, value) }
    }
}

impl Drop for Transport {
    /// Resets a device that was set up, which makes it let go of the memory
    /// it was given. A driver's transport must therefore be dropped before
    /// that memory is freed: it is the driver's first field.
    fn drop(&mut self) {
        if self.status != 0 {
            self.reset();
        }
    }
}

static UNCOUNTED: AtomicU64 = AtomicU64::new(0);
