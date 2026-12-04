//! A virtio device's registers, and the two ways there are to reach them:
//! at a memory address of their own (virtio-mmio), or behind a PCI device
//! (virtio-pci). What a driver does with them is the same either way.
//!
//! Only virtio 1.x. Every register access is a VM exit, so nothing here reads
//! a register it can do without.

mod mmio;
#[cfg(target_arch = "x86_64")]
pub mod pci;

use super::Error;
use crate::arch::Fired;
use crate::platform::Interrupt;
use arrayvec::ArrayVec;
use core::fmt;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

pub use mmio::REGISTERS;

mod status {
    pub const ACKNOWLEDGE: u32 = 1;
    pub const DRIVER: u32 = 2;
    pub const DRIVER_OK: u32 = 4;
    pub const FEATURES_OK: u32 = 8;
}

/// The device speaks virtio 1.x.
const FEATURE_VERSION_1: u64 = 1 << 32;
/// Each side tells the other when it next wants to be notified, instead of
/// being notified every time.
pub const FEATURE_EVENT_INDEX: u64 = 1 << 29;

/// What reaching a device's registers takes, whichever way it is done.
trait Registers: Send {
    /// Finds out where everything is. Called before anything else, and more
    /// than once.
    fn open(&mut self) -> Result<(), Error> {
        Ok(())
    }
    fn status(&mut self) -> u32;
    fn set_status(&mut self, status: u32);
    /// The features the device offers.
    fn features(&mut self) -> u64;
    /// Tells the device which of them will be used.
    fn accept(&mut self, features: u64);
    /// Selects a queue for `enable_queue`, and gives the most entries the
    /// device lets it have.
    fn select_queue(&mut self, index: u16) -> u16;
    fn enable_queue(&mut self, size: u16, descriptors: usize, driver: usize, device: usize);
    fn notify(&mut self, queue: u16);
    /// See [`Transport::listen`].
    fn listen(&mut self) -> bool;
    /// Reads 32 bits of the device's own configuration.
    fn config(&mut self, offset: usize) -> u32;
    fn location(&self) -> Location;
}

/// Where a device is, for telling people.
#[derive(Clone, Copy)]
pub enum Location {
    Address(usize),
    #[cfg(target_arch = "x86_64")]
    Pci(crate::arch::pci::Function),
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::Address(address) => write!(f, "{address:#x}"),
            #[cfg(target_arch = "x86_64")]
            Location::Pci(function) => function.fmt(f),
        }
    }
}

enum Kind {
    Mmio(mmio::Mmio),
    /// Boxed: it has much more to remember than the other.
    #[cfg(target_arch = "x86_64")]
    Pci(alloc::boxed::Box<pci::Pci>),
}

pub struct Transport {
    kind: Kind,
    /// What the status register holds.
    status: u32,
    /// Counts the notifications sent through this transport.
    notifications: &'static AtomicU64,
}

/// The lines that have been raised since whoever listens on them last looked.
/// For a device whose line is a wire that matters: until it is answered, it
/// may not raise the line again.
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

/// Whether `line` was raised since this was last asked.
fn was_raised(line: u32) -> bool {
    let mut raised = RAISED.lock();
    match raised.iter().position(|&raised| raised == line) {
        Some(at) => {
            raised.swap_remove(at);
            true
        }
        None => false,
    }
}

impl Transport {
    /// Looks for a device behind the virtio-mmio transport at `base`, giving
    /// its type's number along with the transport. Leaves the device
    /// untouched.
    ///
    /// # Safety
    ///
    /// The platform must have described a virtio-mmio transport at `base`,
    /// and nothing else may use it.
    pub unsafe fn probe(base: usize, interrupt: Option<Interrupt>) -> Option<(Self, u32)> {
        // SAFETY: the caller's.
        let (mmio, device) = unsafe { mmio::Mmio::probe(base, interrupt) }?;
        Some((Self::new(Kind::Mmio(mmio)), device))
    }

    /// The virtio devices on the PCI bus, in the order of their places on
    /// it, each with its type's number. Leaves the devices untouched.
    #[cfg(target_arch = "x86_64")]
    pub fn on_pci() -> impl Iterator<Item = (Self, u32)> {
        pci::Pci::scan().map(|(pci, device)| (Self::new(Kind::Pci(pci.into())), device))
    }

    fn new(kind: Kind) -> Self {
        Self {
            kind,
            status: 0,
            notifications: &UNCOUNTED,
        }
    }

    fn registers(&mut self) -> &mut dyn Registers {
        match &mut self.kind {
            Kind::Mmio(mmio) => mmio,
            #[cfg(target_arch = "x86_64")]
            Kind::Pci(pci) => &mut **pci,
        }
    }

    pub fn location(&self) -> Location {
        match &self.kind {
            Kind::Mmio(mmio) => mmio.location(),
            #[cfg(target_arch = "x86_64")]
            Kind::Pci(pci) => pci.location(),
        }
    }

    /// Notifications sent from here on are added to `counter`.
    pub fn count_notifications_in(&mut self, counter: &'static AtomicU64) {
        self.notifications = counter;
    }

    /// Resets the device and agrees on features with it: those among `wanted`
    /// that it offers, and what the transport itself uses. Returns what was
    /// agreed.
    pub fn negotiate(&mut self, wanted: u64) -> Result<u64, Error> {
        self.registers().open()?;
        // The steps go one at a time: Firecracker refuses a status that skips
        // one.
        self.set_status(0);
        self.set_status(status::ACKNOWLEDGE);
        self.set_status(self.status | status::DRIVER);

        let offered = self.registers().features();
        if offered & FEATURE_VERSION_1 == 0 {
            return Err(Error::Unsupported("the device does not offer virtio 1.x"));
        }

        let agreed = offered & (wanted | FEATURE_VERSION_1 | FEATURE_EVENT_INDEX);
        self.registers().accept(agreed);
        self.set_status(self.status | status::FEATURES_OK);
        if self.registers().status() & status::FEATURES_OK == 0 {
            return Err(Error::Unsupported("the device refused the features"));
        }
        Ok(agreed)
    }

    /// Selects queue `index` for `enable_queue`, and gives the most entries
    /// the device lets it have. Zero means there is no such queue.
    pub fn select_queue(&mut self, index: u16) -> u16 {
        self.registers().select_queue(index).min(1 << 15)
    }

    /// Tells the device where the selected queue's three parts are, and that
    /// it is ready.
    pub fn enable_queue(&mut self, size: u16, descriptors: usize, driver: usize, device: usize) {
        self.registers()
            .enable_queue(size, descriptors, driver, device);
    }

    /// Tells the device that setup is over. It may use its queues from now.
    pub fn start(&mut self) {
        self.set_status(self.status | status::DRIVER_OK);
    }

    /// Tells the device that queue `queue` has new buffers. This is the VM
    /// exit that I/O costs.
    pub fn notify(&mut self, queue: u16) {
        self.registers().notify(queue);
        self.notifications.fetch_add(1, Ordering::Relaxed);
    }

    /// Gets ready for the device's interrupt to end a sleep. Returns false
    /// if it cannot: the device has no way to interrupt that this kernel can
    /// use, and whoever waits for it has to keep looking instead of
    /// sleeping.
    pub fn listen(&mut self) -> bool {
        self.registers().listen()
    }

    /// Stops the device, which makes it let go of the memory it was given.
    /// Only `negotiate` makes it usable again.
    pub fn reset(&mut self) {
        self.set_status(0);
    }

    /// Reads 32 bits of the device's own configuration, `offset` bytes in.
    pub fn config(&mut self, offset: usize) -> u32 {
        self.registers().config(offset)
    }

    fn set_status(&mut self, status: u32) {
        self.registers().set_status(status);
        self.status = status;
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
