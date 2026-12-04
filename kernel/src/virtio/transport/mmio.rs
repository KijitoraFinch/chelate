//! virtio-mmio: the registers are at a memory address the platform names,
//! and the device interrupts on a line it names too.

use super::{Location, Registers, was_raised};
use crate::arch::{interrupts, mmio};
use crate::platform::Interrupt;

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

/// How much address space the registers take, up to where the device's own
/// configuration starts.
pub const REGISTERS: usize = register::CONFIG;

/// "virt", little-endian.
const MAGIC: u32 = 0x7472_6976;

pub struct Mmio {
    base: usize,
    /// The line the device interrupts on, and whether the interrupt
    /// controller has been told to pass it on.
    interrupt: Option<Interrupt>,
    listening: bool,
}

impl Mmio {
    /// See [`super::Transport::probe`].
    pub unsafe fn probe(base: usize, interrupt: Option<Interrupt>) -> Option<(Self, u32)> {
        let mmio = Self {
            base,
            interrupt,
            listening: false,
        };
        // Zero is what a transport with nothing plugged in says, and most are
        // like that, so this is the first question.
        let device = mmio.read(register::DEVICE_ID);
        if device == 0 || mmio.read(register::MAGIC) != MAGIC {
            return None;
        }
        if mmio.read(register::VERSION) != 2 {
            println!("device {device} at {base:#x} speaks virtio before 1.0: ignored");
            return None;
        }
        Some((mmio, device))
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

impl Registers for Mmio {
    fn status(&mut self) -> u32 {
        self.read(register::STATUS)
    }

    fn set_status(&mut self, status: u32) {
        self.write(register::STATUS, status);
    }

    fn features(&mut self) -> u64 {
        self.write(register::DEVICE_FEATURES_SELECT, 0);
        let low = self.read(register::DEVICE_FEATURES);
        self.write(register::DEVICE_FEATURES_SELECT, 1);
        let high = self.read(register::DEVICE_FEATURES);
        u64::from(high) << 32 | u64::from(low)
    }

    fn accept(&mut self, features: u64) {
        self.write(register::DRIVER_FEATURES_SELECT, 0);
        self.write(register::DRIVER_FEATURES, features as u32);
        self.write(register::DRIVER_FEATURES_SELECT, 1);
        self.write(register::DRIVER_FEATURES, (features >> 32) as u32);
    }

    fn select_queue(&mut self, index: u16) -> u16 {
        self.write(register::QUEUE_SELECT, u32::from(index));
        self.read(register::QUEUE_SIZE_MAX).min(1 << 15) as u16
    }

    fn enable_queue(&mut self, size: u16, descriptors: usize, driver: usize, device: usize) {
        self.write(register::QUEUE_SIZE, u32::from(size));
        self.write_address(register::QUEUE_DESCRIPTORS, descriptors);
        self.write_address(register::QUEUE_DRIVER, driver);
        self.write_address(register::QUEUE_DEVICE, device);
        self.write(register::QUEUE_READY, 1);
    }

    fn notify(&mut self, queue: u16) {
        self.write(register::QUEUE_NOTIFY, u32::from(queue));
    }

    /// The first call is what sets up the line, at the cost of a few VM
    /// exits. A device nobody sleeps on never pays them.
    fn listen(&mut self) -> bool {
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
        if was_raised(line.number) {
            self.write(register::INTERRUPT_ACKNOWLEDGE, 0b11);
        }
        true
    }

    fn config(&mut self, offset: usize) -> u32 {
        self.read(register::CONFIG + offset)
    }

    fn location(&self) -> Location {
        Location::Address(self.base)
    }
}
