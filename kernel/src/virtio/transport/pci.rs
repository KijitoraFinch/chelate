//! virtio-pci: the device is a PCI device, whose configuration space says
//! where in the device's memory each group of registers is, and the device
//! interrupts by sending a message (MSI-X) rather than by raising a line.
//!
//! Only the layout virtio 1.x defines ("modern"), and only with MSI-X: which
//! line a PCI device's wire arrives on is in tables that take an interpreter
//! to read, and there is none here.
//!
//! Finding the devices reads one word of configuration space per place on
//! the bus. Everything else waits until a device is first used.

use super::{Location, Registers, was_raised};
use crate::arch::pci::{DEVICES, Function};
use crate::arch::{interrupts, mmio, paging};
use crate::virtio::Error;
use arrayvec::ArrayVec;

/// Who makes virtio devices, as PCI knows them.
const VENDOR: u16 = 0x1af4;
/// A device of virtio type n has this plus n as its device number...
const MODERN: u16 = 0x1040;
/// ...unless it is one that an older driver could use as well, which has one
/// of the numbers from here to `MODERN` and its type as its subsystem.
const TRANSITIONAL: u16 = 0x1000;

/// Configuration space, as every PCI device has it.
mod configuration {
    pub const ID: u8 = 0x00;
    pub const COMMAND: u8 = 0x04;
    pub const BARS: u8 = 0x10;
    pub const SUBSYSTEM: u8 = 0x2c;
    pub const CAPABILITIES: u8 = 0x34;

    /// In the command: the device answers at its memory addresses, and may
    /// touch memory itself, which is how it reads its queues and sends its
    /// messages.
    pub const MEMORY: u16 = 1 << 1;
    pub const MASTER: u16 = 1 << 2;
}

/// The kinds of capability that matter.
const VENDOR_SPECIFIC: u8 = 0x09;
const MSIX: u8 = 0x11;
/// In MSI-X's control word: messages are sent at all. The one other bit
/// that can be written holds every message back, and is left clear.
const MSIX_ENABLE: u16 = 1 << 15;

/// What virtio's capabilities point at.
const COMMON: u8 = 1;
const NOTIFY: u8 = 2;
const DEVICE: u8 = 4;

/// The registers every virtio device has (`struct virtio_pci_common_cfg`).
mod common {
    pub const DEVICE_FEATURES_SELECT: usize = 0x00;
    pub const DEVICE_FEATURES: usize = 0x04;
    pub const DRIVER_FEATURES_SELECT: usize = 0x08;
    pub const DRIVER_FEATURES: usize = 0x0c;
    pub const STATUS: usize = 0x14;
    pub const QUEUE_SELECT: usize = 0x16;
    pub const QUEUE_SIZE: usize = 0x18;
    pub const QUEUE_VECTOR: usize = 0x1a;
    pub const QUEUE_ENABLE: usize = 0x1c;
    pub const QUEUE_NOTIFY_OFFSET: usize = 0x1e;
    pub const QUEUE_DESCRIPTORS: usize = 0x20;
    pub const QUEUE_DRIVER: usize = 0x28;
    pub const QUEUE_DEVICE: usize = 0x30;
    pub const SIZE: usize = 0x38;
}

/// How much of a device's own configuration is made reachable.
const DEVICE_CONFIGURATION: usize = 64;

/// The one message this driver has a device send, for all of its queues.
const VECTOR: u16 = 0;
/// What the device says a queue's message is when it could not arrange one.
const NO_VECTOR: u16 = 0xffff;

pub struct Pci {
    function: Function,
    /// Where things are, once `open` has found out.
    layout: Option<Layout>,
    /// The queue `select_queue` last selected.
    selected: u16,
    /// Each enabled queue, with where in the notification area it is.
    queues: ArrayVec<(u16, usize), 8>,
}

struct Layout {
    /// Addresses of the three groups of registers. A device without
    /// configuration of its own has none for the third.
    common: usize,
    notify: usize,
    device: Option<usize>,
    /// How far apart queues are in the notification area.
    notify_spacing: usize,
    /// What the device's message arrives as, if it can send one.
    line: Option<u32>,
}

impl Pci {
    /// See [`super::Transport::on_pci`]. Only the first bus is looked at, and
    /// only the first function of each device: no VMM this kernel knows
    /// puts virtio devices anywhere else.
    pub fn scan() -> impl Iterator<Item = (Self, u32)> {
        (0..DEVICES).filter_map(|device| {
            let function = Function {
                bus: 0,
                device,
                function: 0,
            };
            let id = function.read32(configuration::ID);
            if id as u16 != VENDOR {
                return None;
            }
            let kind = match (id >> 16) as u16 {
                number @ MODERN.. => u32::from(number - MODERN),
                TRANSITIONAL.. => function.read32(configuration::SUBSYSTEM) >> 16,
                _ => return None,
            };
            let pci = Self {
                function,
                layout: None,
                selected: 0,
                queues: ArrayVec::new(),
            };
            Some((pci, kind))
        })
    }

    /// Where the device's memory region `index` is, if it is memory and has
    /// been given a place.
    fn region(&self, index: u8) -> Option<usize> {
        if index > 5 {
            return None;
        }
        let register = configuration::BARS + 4 * index;
        let low = self.function.read32(register);
        const IO: u32 = 1;
        const WIDE: u32 = 0b100;
        if low & IO != 0 {
            return None;
        }
        let mut address = u64::from(low & !0xf);
        if low & WIDE != 0 {
            address |= u64::from(self.function.read32(register + 4)) << 32;
        }
        // Nothing here gives regions their places: firmware has, or the VMM.
        (address != 0).then_some(address as usize)
    }

    fn layout(&self) -> &Layout {
        self.layout.as_ref().expect("the device was opened")
    }

    // The registers are of several widths, and each is read and written as
    // what it is.
    //
    // SAFETY, for all of these: the addresses come from the device's own
    // description of itself, and are mapped (see `open`).

    fn read16(&self, register: usize) -> u16 {
        unsafe { mmio::read16(self.layout().common + register) }
    }

    fn read32(&self, register: usize) -> u32 {
        unsafe { mmio::read32(self.layout().common + register) }
    }

    fn write16(&mut self, register: usize, value: u16) {
        unsafe { mmio::write16(self.layout().common + register, value) }
    }

    fn write32(&mut self, register: usize, value: u32) {
        unsafe { mmio::write32(self.layout().common + register, value) }
    }

    fn write_address(&mut self, register: usize, address: usize) {
        self.write32(register, address as u32);
        self.write32(register + 4, (address as u64 >> 32) as u32);
    }
}

impl Registers for Pci {
    fn open(&mut self) -> Result<(), Error> {
        if self.layout.is_some() {
            return Ok(());
        }
        let function = self.function;

        // Several capabilities point into one region, and each look at where
        // a region is costs exits.
        let mut regions: [Option<Option<usize>>; 6] = [None; 6];
        let mut region = |index: u8| {
            *regions
                .get_mut(usize::from(index))?
                .get_or_insert_with(|| self.region(index))
        };

        let (mut common, mut notify, mut device, mut msix) = (None, None, None, None);
        let (mut notify_len, mut notify_spacing) = (0, 0);
        let mut at = function.read32(configuration::CAPABILITIES) as u8 & 0xfc;
        // The list ends with a zero. The count is for a device whose list
        // does not.
        for _ in 0..48 {
            if at == 0 {
                break;
            }
            let head = function.read32(at);
            match head as u8 {
                VENDOR_SPECIFIC => {
                    // A device may describe one group more than once, in
                    // order of preference: the first that can be used is it.
                    let slot = match (head >> 24) as u8 {
                        COMMON => Some(&mut common),
                        NOTIFY => Some(&mut notify),
                        DEVICE => Some(&mut device),
                        _ => None,
                    };
                    if let Some(slot) = slot.filter(|slot| slot.is_none()) {
                        let index = function.read32(at + 4) as u8;
                        if let Some(base) = region(index) {
                            *slot = Some(base + function.read32(at + 8) as usize);
                            // How long a group is goes unread where the
                            // registers in it are known.
                            if (head >> 24) as u8 == NOTIFY {
                                notify_len = function.read32(at + 12) as usize;
                                notify_spacing = function.read32(at + 16) as usize;
                            }
                        }
                    }
                }
                MSIX => {
                    let table = function.read32(at + 4);
                    if let Some(base) = region(table as u8 & 0b111) {
                        msix = Some((at, base + (table & !0b111) as usize));
                    }
                }
                _ => {}
            }
            at = (head >> 8) as u8 & 0xfc;
        }
        let (Some(common), Some(notify)) = (common, notify) else {
            return Err(Error::Unsupported(
                "the PCI device lacks virtio 1.x registers in memory",
            ));
        };

        // Written without a look at what is there: the rest of the command
        // is for ways of using the device that are not used here.
        // SAFETY: turns on what the device needs to be used at all.
        unsafe {
            function.write16(
                configuration::COMMAND,
                configuration::MEMORY | configuration::MASTER,
            )
        };

        // SAFETY: the device says its registers are there. Of its own
        // configuration, no driver here reads past the first few bytes.
        let (common, notify, device) = unsafe {
            (
                paging::map_device(common, common::SIZE),
                paging::map_device(notify, notify_len),
                device.map(|device| paging::map_device(device, DEVICE_CONFIGURATION)),
            )
        };

        let line = msix.and_then(|(capability, table)| {
            let message = interrupts::message()?;
            // SAFETY: the table is the device's, and its first entry (16
            // bytes: where to write, what to write, and whether not to) is
            // this driver's to fill in. Messages start flowing only when a
            // queue is told to use the entry, and only while it is armed.
            unsafe {
                let entry = paging::map_device(table, 16);
                mmio::write32(entry, message.address as u32);
                mmio::write32(entry + 4, (message.address >> 32) as u32);
                mmio::write32(entry + 8, message.data);
                mmio::write32(entry + 12, 0);
                function.write16(capability + 2, MSIX_ENABLE);
            }
            Some(message.line)
        });
        if line.is_none() {
            println!(
                "virtio device at {function} has no way to interrupt that this kernel can use: \
                 waiting for it keeps the CPU busy"
            );
        }

        self.layout = Some(Layout {
            common,
            notify,
            device,
            notify_spacing,
            line,
        });
        Ok(())
    }

    fn status(&mut self) -> u32 {
        // SAFETY: see `read16`.
        u32::from(unsafe { mmio::read8(self.layout().common + common::STATUS) })
    }

    fn set_status(&mut self, status: u32) {
        // SAFETY: see `read16`.
        unsafe { mmio::write8(self.layout().common + common::STATUS, status as u8) };
        if status == 0 {
            // A reset takes the queues with it.
            self.queues.clear();
        }
    }

    fn features(&mut self) -> u64 {
        self.write32(common::DEVICE_FEATURES_SELECT, 0);
        let low = self.read32(common::DEVICE_FEATURES);
        self.write32(common::DEVICE_FEATURES_SELECT, 1);
        let high = self.read32(common::DEVICE_FEATURES);
        u64::from(high) << 32 | u64::from(low)
    }

    fn accept(&mut self, features: u64) {
        self.write32(common::DRIVER_FEATURES_SELECT, 0);
        self.write32(common::DRIVER_FEATURES, features as u32);
        self.write32(common::DRIVER_FEATURES_SELECT, 1);
        self.write32(common::DRIVER_FEATURES, (features >> 32) as u32);
    }

    fn select_queue(&mut self, index: u16) -> u16 {
        self.write16(common::QUEUE_SELECT, index);
        self.selected = index;
        self.read16(common::QUEUE_SIZE)
    }

    fn enable_queue(&mut self, size: u16, descriptors: usize, driver: usize, device: usize) {
        self.write16(common::QUEUE_SIZE, size);
        if self.layout().line.is_some() {
            self.write16(common::QUEUE_VECTOR, VECTOR);
            if self.read16(common::QUEUE_VECTOR) == NO_VECTOR {
                println!(
                    "virtio device at {} could not arrange to interrupt",
                    self.function
                );
                self.layout.as_mut().expect("the device was opened").line = None;
            }
        }
        self.write_address(common::QUEUE_DESCRIPTORS, descriptors);
        self.write_address(common::QUEUE_DRIVER, driver);
        self.write_address(common::QUEUE_DEVICE, device);
        let place = usize::from(self.read16(common::QUEUE_NOTIFY_OFFSET));
        self.queues.retain(|(queue, _)| *queue != self.selected);
        // More queues than there is room for would be a driver with more
        // than any here has. Such a queue is never notified, and the driver
        // finds its device not answering.
        let _ = self
            .queues
            .try_push((self.selected, place * self.layout().notify_spacing));
        self.write16(common::QUEUE_ENABLE, 1);
    }

    fn notify(&mut self, queue: u16) {
        if let Some((_, offset)) = self.queues.iter().find(|(index, _)| *index == queue) {
            // SAFETY: see `read16`.
            unsafe { mmio::write16(self.layout().notify + offset, queue) };
        }
    }

    /// Nothing to do: the message was arranged when the device was opened,
    /// and a message asks for no answer.
    fn listen(&mut self) -> bool {
        match self.layout.as_ref().and_then(|layout| layout.line) {
            Some(line) => {
                was_raised(line);
                true
            }
            None => false,
        }
    }

    fn config(&mut self, offset: usize) -> u32 {
        match self.layout().device {
            // SAFETY: see `read16`.
            Some(device) => unsafe { mmio::read32(device + offset) },
            None => 0,
        }
    }

    fn location(&self) -> Location {
        Location::Pci(self.function)
    }
}
