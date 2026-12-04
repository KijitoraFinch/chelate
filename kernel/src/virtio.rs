//! virtio devices: the kernel's only way to reach the outside world.
//!
//! What costs here is the VM exits. Three rules keep them down:
//!
//! - A device is set up when it is first used, not when it is found. Setup
//!   is a few dozen register accesses, each one an exit, and a guest that
//!   never asks for random numbers should not pay for the entropy device.
//! - Queueing work for a device and notifying the device of it are separate.
//!   The notification, which is the exit, is put off until something is
//!   about to wait for the device (`wait`) or the guest program is about to
//!   run again (`flush`), so that everything queued up to then shares one.
//! - A device interrupts only while something sleeps on it. Whoever waits
//!   looks at the queues for a moment first, and most answers come within
//!   that; only then is the device asked to interrupt, and the CPU stopped
//!   until it does (`wait` for one device, `sleep` for all of them).

mod blk;
mod console;
pub mod net;
mod queue;
mod rng;
mod transport;
mod vsock;

use crate::platform::Platform;
use alloc::boxed::Box;
use alloc::vec::Vec;
use arrayvec::ArrayVec;
use blk::Blk;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use net::Net;
use queue::Queue;
use rng::Rng;
use spin::Mutex;
use transport::Transport;
use vsock::Vsock;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Error {
    /// The VM has no such device.
    NoDevice,
    /// The device could not be set up, or stopped answering earlier.
    Broken,
    /// The device and this driver have no common ground.
    Unsupported(&'static str),
    NoMemory,
    /// The device did not answer in time. It has been reset.
    TimedOut,
    /// The device reported a failure.
    Io,
    /// The stream is not open.
    Closed,
}

/// What every device driver here has.
trait Driver: Sized {
    const NAME: &'static str;

    /// Sets up the device behind `transport`.
    fn start(transport: Transport) -> Result<Self, Error>;

    /// The device's registers, and the queues work is put on or comes back
    /// on.
    fn parts(&mut self) -> (&mut Transport, Queues<'_>);

    /// Deals with whatever the device sent that nobody asked for. Called
    /// before sleeping: what is left lying in a queue keeps everything
    /// awake.
    fn attend(&mut self) {}

    /// Whether the host has taken everything that was sent to it.
    fn settled(&mut self) -> bool {
        true
    }
}

type Queues<'a> = ArrayVec<&'a mut Queue, 3>;

/// Notifies the device of whatever was queued for it since the last time.
fn announce(driver: &mut impl Driver) {
    let (transport, queues) = driver.parts();
    for queue in queues {
        if queue.wants_notification() {
            transport.notify(queue.index());
        }
    }
}

/// Gets ready to sleep until the device has news: asks it to interrupt when
/// something comes back on a queue that has something out. Returns false if
/// there is no sleeping, because news is there already or because the
/// device's interrupt cannot be used.
fn arm(driver: &mut impl Driver) -> bool {
    let (transport, queues) = driver.parts();
    let mut quiet = true;
    for queue in queues {
        if !queue.is_idle() {
            quiet &= transport.listen() && queue.arm();
        }
    }
    quiet
}

fn disarm(driver: &mut impl Driver) {
    let (_, queues) = driver.parts();
    for queue in queues {
        queue.disarm();
    }
}

/// How long to keep looking for an answer before going to sleep. Looking
/// costs nothing but the time, and a device that answers within it is never
/// asked to interrupt. Sleeping costs VM exits: one to stop, more to get the
/// interrupt going again afterwards.
pub const LOOK_BEFORE_SLEEP: u64 = 50_000;

/// Waits until `done` says so, for at most `patience` nanoseconds if given.
/// The device first learns of whatever is queued for it, and again whenever
/// `done` queues more.
///
/// If time runs out the device is reset, so that it lets go of the buffers
/// it was given, and the driver is of no more use.
fn wait<D: Driver>(
    driver: &mut D,
    patience: Option<u64>,
    mut done: impl FnMut(&mut D) -> bool,
) -> Result<(), Error> {
    let started = crate::arch::monotonic_nanos();
    let deadline = patience.map(|patience| started + patience);
    loop {
        announce(driver);
        if done(driver) {
            return Ok(());
        }
        let now = crate::arch::monotonic_nanos();
        if deadline.is_some_and(|deadline| now > deadline) {
            driver.parts().0.reset();
            return Err(Error::TimedOut);
        }
        if now - started < LOOK_BEFORE_SLEEP {
            core::hint::spin_loop();
            continue;
        }
        if arm(driver) {
            halt(deadline);
        }
        disarm(driver);
    }
}

/// Stops the CPU until a device that was asked to interrupts or the clock
/// passes `deadline`. This is a VM exit, and counted.
fn halt(deadline: Option<u64>) {
    SLEEPS.fetch_add(1, Ordering::Relaxed);
    transport::note_raised(&crate::arch::interrupts::wait(deadline));
}

/// A device that is set up when first asked for.
enum Lazy<D> {
    Found(Transport),
    Running(D),
    Broken,
}

impl<D: Driver> Lazy<D> {
    fn get(&mut self) -> Result<&mut D, Error> {
        if let Lazy::Found(_) = self {
            let Lazy::Found(transport) = core::mem::replace(self, Lazy::Broken) else {
                unreachable!()
            };
            let location = transport.location();
            match D::start(transport) {
                Ok(driver) => *self = Lazy::Running(driver),
                Err(error) => println!("{} at {location} cannot be used: {error:?}", D::NAME),
            }
        }
        match self {
            Lazy::Running(driver) => Ok(driver),
            _ => Err(Error::Broken),
        }
    }

    /// Runs `body` with the device, and gives the device up if it stopped
    /// answering.
    fn with<R>(&mut self, body: impl FnOnce(&mut D) -> Result<R, Error>) -> Result<R, Error> {
        let result = body(self.get()?);
        if let Err(Error::TimedOut) = result {
            println!("{} stopped answering", D::NAME);
            *self = Lazy::Broken;
        }
        result
    }
}

/// What can be done to a device without knowing its type.
trait Slot: Send {
    fn announce(&mut self);
    fn arm(&mut self) -> bool;
    fn disarm(&mut self);
    fn settled(&mut self) -> bool;
}

impl<D: Driver + Send> Slot for Lazy<D> {
    fn announce(&mut self) {
        if let Lazy::Running(driver) = self {
            announce(driver);
        }
    }

    fn arm(&mut self) -> bool {
        match self {
            Lazy::Running(driver) => {
                driver.attend();
                announce(driver);
                arm(driver)
            }
            _ => true,
        }
    }

    fn disarm(&mut self) {
        if let Lazy::Running(driver) = self {
            disarm(driver);
        }
    }

    fn settled(&mut self) -> bool {
        match self {
            Lazy::Running(driver) => driver.settled(),
            _ => true,
        }
    }
}

struct Devices {
    blks: Vec<Lazy<Blk>>,
    /// The first console, which is read from.
    console_in: Option<Lazy<console::Input>>,
    /// The consoles after it, which are written to.
    consoles_out: Vec<Lazy<console::Output>>,
    vsock: Option<Lazy<Vsock>>,
    rng: Option<Lazy<Rng>>,
    net: Option<Lazy<Net>>,
}

impl Devices {
    fn slots(&mut self) -> impl Iterator<Item = &mut dyn Slot> {
        let blks = self.blks.iter_mut().map(|slot| slot as &mut dyn Slot);
        let console_in = self.console_in.iter_mut().map(|slot| slot as &mut dyn Slot);
        let consoles = self
            .consoles_out
            .iter_mut()
            .map(|slot| slot as &mut dyn Slot);
        let vsock = self.vsock.iter_mut().map(|slot| slot as &mut dyn Slot);
        let rng = self.rng.iter_mut().map(|slot| slot as &mut dyn Slot);
        let net = self.net.iter_mut().map(|slot| slot as &mut dyn Slot);
        blks.chain(console_in)
            .chain(consoles)
            .chain(vsock)
            .chain(rng)
            .chain(net)
    }
}

static DEVICES: Mutex<Devices> = Mutex::new(Devices {
    blks: Vec::new(),
    console_in: None,
    consoles_out: Vec::new(),
    vsock: None,
    rng: None,
    net: None,
});

/// Whether something may have been queued that its device has not been told
/// about.
static PENDING: AtomicBool = AtomicBool::new(false);

fn mark_pending() {
    PENDING.store(true, Ordering::Relaxed);
}

/// Notifications sent so far, by type of device. Each one was a VM exit.
#[derive(Clone, Copy)]
pub struct Stats {
    pub block: u64,
    pub console: u64,
    pub vsock: u64,
    pub entropy: u64,
    pub network: u64,
    /// How many times the CPU was stopped to wait. Each was a VM exit too.
    pub sleeps: u64,
}

static BLOCK: AtomicU64 = AtomicU64::new(0);
static CONSOLE: AtomicU64 = AtomicU64::new(0);
static VSOCK: AtomicU64 = AtomicU64::new(0);
static ENTROPY: AtomicU64 = AtomicU64::new(0);
static NETWORK: AtomicU64 = AtomicU64::new(0);
static SLEEPS: AtomicU64 = AtomicU64::new(0);

pub fn stats() -> Stats {
    Stats {
        block: BLOCK.load(Ordering::Relaxed),
        console: CONSOLE.load(Ordering::Relaxed),
        vsock: VSOCK.load(Ordering::Relaxed),
        entropy: ENTROPY.load(Ordering::Relaxed),
        network: NETWORK.load(Ordering::Relaxed),
        sleeps: SLEEPS.load(Ordering::Relaxed),
    }
}

// The numbers virtio gives to types of device.
const NETWORK_DEVICE: u32 = 1;
const BLOCK_DEVICE: u32 = 2;
const CONSOLE_DEVICE: u32 = 3;
const ENTROPY_DEVICE: u32 = 4;
const SOCKET_DEVICE: u32 = 19;

/// Finds the virtio devices the platform has. None of them is set up yet.
///
/// A device has no name, so what tells two of a kind apart is where they sit:
/// devices of one type are numbered by ascending transport address (or place
/// on the PCI bus), whatever order the platform description listed them in.
/// Whoever launches the VM arranges the devices to match (see
/// `tools/run-qemu.sh`).
///
/// A number also says what a device is for. Among the consoles the first is
/// read from and the others are written to (see `host` for what travels on
/// each).
pub fn init(platform: &Platform) {
    let mut slots: ArrayVec<_, 64> = platform.virtio_mmio.iter().copied().collect();
    slots.sort_unstable_by_key(|slot| slot.base);

    let mut found = Vec::new();
    for slot in &slots {
        if slot.size < transport::REGISTERS {
            continue;
        }
        // SAFETY: the platform description says a virtio-mmio transport
        // lives here, and nothing else uses it.
        found.extend(unsafe { Transport::probe(slot.base, slot.interrupt) });
    }
    #[cfg(target_arch = "x86_64")]
    if platform.pci {
        log!("  PCI bus, configured {}", crate::arch::pci::way());
        found.extend(Transport::on_pci());
    }

    let mut devices = DEVICES.lock();
    for (mut transport, device) in found {
        let location = transport.location();
        match device {
            BLOCK_DEVICE => {
                log!("  virtio-blk {} at {location}", devices.blks.len());
                transport.count_notifications_in(&BLOCK);
                devices.blks.push(Lazy::Found(transport));
            }
            CONSOLE_DEVICE => {
                transport.count_notifications_in(&CONSOLE);
                if devices.console_in.is_none() {
                    log!("  virtio-console 0 at {location}");
                    devices.console_in = Some(Lazy::Found(transport));
                } else {
                    let number = 1 + devices.consoles_out.len();
                    log!("  virtio-console {number} at {location}");
                    devices.consoles_out.push(Lazy::Found(transport));
                }
            }
            ENTROPY_DEVICE if devices.rng.is_none() => {
                log!("  virtio-rng at {location}");
                transport.count_notifications_in(&ENTROPY);
                devices.rng = Some(Lazy::Found(transport));
            }
            NETWORK_DEVICE if devices.net.is_none() => {
                log!("  virtio-net at {location}");
                transport.count_notifications_in(&NETWORK);
                devices.net = Some(Lazy::Found(transport));
            }
            SOCKET_DEVICE if devices.vsock.is_none() => {
                log!("  virtio-vsock at {location}");
                transport.count_notifications_in(&VSOCK);
                devices.vsock = Some(Lazy::Found(transport));
            }
            _ => {}
        }
    }
}

/// Notifies the devices of everything queued for them. Called before the
/// guest program runs again, so that what it asked for is on its way by the
/// time it continues.
pub fn flush() {
    if PENDING.swap(false, Ordering::Relaxed) {
        for slot in DEVICES.lock().slots() {
            slot.announce();
        }
    }
}

/// Sleeps until some device has news or the clock passes `deadline`.
/// Returns at once if news is already there, and may return early without
/// any: callers look again and come back.
pub fn sleep(deadline: Option<u64>) {
    let mut devices = DEVICES.lock();
    let mut quiet = true;
    for slot in devices.slots() {
        quiet &= slot.arm();
    }
    if quiet {
        halt(deadline);
    }
    for slot in devices.slots() {
        slot.disarm();
    }
}

/// Whether something is in the middle of using the devices. There is one
/// thread of execution, so this is only ever true for code that interrupted
/// that something for good: a panic or a fault inside a driver.
pub fn busy() -> bool {
    DEVICES.is_locked()
}

/// Whether the host has taken everything that was sent to it.
pub fn settled() -> bool {
    let mut devices = DEVICES.lock();
    let mut settled = true;
    for slot in devices.slots() {
        slot.announce();
        settled &= slot.settled();
    }
    settled
}

/// Reads the whole of block device number `index`.
pub fn read_disk(index: usize) -> Result<Vec<u8>, Error> {
    let mut devices = DEVICES.lock();
    let blk = devices.blks.get_mut(index).ok_or(Error::NoDevice)?;
    blk.with(|blk| blk.read_all())
}

/// How many virtio consoles there are.
pub fn console_count() -> usize {
    let devices = DEVICES.lock();
    devices.console_in.iter().len() + devices.consoles_out.len()
}

/// Queues `bytes` for virtio console `number`, which is not the first.
pub fn console_write(number: usize, bytes: &[u8]) -> Result<(), Error> {
    let mut devices = DEVICES.lock();
    let console = number
        .checked_sub(1)
        .and_then(|index| devices.consoles_out.get_mut(index))
        .ok_or(Error::NoDevice)?;
    console.with(|console| console.write(bytes))
}

/// Moves what the host sent to the first virtio console into the front of
/// `buffer`, and returns how many bytes. Zero means there will be no more.
/// `None` means nothing has arrived yet.
pub fn console_read(buffer: &mut [u8]) -> Option<usize> {
    let mut devices = DEVICES.lock();
    let Some(console) = devices.console_in.as_mut() else {
        return Some(0);
    };
    console
        .with(|console| Ok(console.read(buffer)))
        .unwrap_or(Some(0))
}

/// Whether `console_read` would give something other than `None`.
pub fn console_has_received() -> bool {
    let mut devices = DEVICES.lock();
    let Some(console) = devices.console_in.as_mut() else {
        return true;
    };
    console
        .with(|console| Ok(console.has_received()))
        .unwrap_or(true)
}

/// Fills `buffer` with entropy from the host.
pub fn entropy(buffer: &mut [u8]) -> Result<(), Error> {
    let mut devices = DEVICES.lock();
    let rng = devices.rng.as_mut().ok_or(Error::NoDevice)?;
    rng.with(|rng| rng.fill(buffer))
}

/// Opens a stream to whoever listens on each of `ports` on the host, and
/// says for each whether somebody did. The local port has the same number.
pub fn vsock_connect(ports: &[u32]) -> Result<Vec<bool>, Error> {
    let mut devices = DEVICES.lock();
    let vsock = devices.vsock.as_mut().ok_or(Error::NoDevice)?;
    vsock.with(|vsock| vsock.connect(ports))
}

/// Queues `bytes` on the stream opened with `vsock_connect`.
pub fn vsock_send(port: u32, bytes: &[u8]) -> Result<(), Error> {
    let mut devices = DEVICES.lock();
    let vsock = devices.vsock.as_mut().ok_or(Error::NoDevice)?;
    vsock.with(|vsock| vsock.send(port, bytes))
}

/// Moves what the host sent on the stream on `port` into the front of
/// `buffer`, and returns how many bytes. Zero means there will be no more.
/// `None` means nothing has arrived yet.
pub fn vsock_receive(port: u32, buffer: &mut [u8]) -> Option<usize> {
    match &mut DEVICES.lock().vsock {
        Some(Lazy::Running(vsock)) => vsock.receive(port, buffer),
        _ => Some(0),
    }
}

/// Whether `vsock_receive` would give something other than `None`.
pub fn vsock_has_received(port: u32) -> bool {
    match &mut DEVICES.lock().vsock {
        Some(Lazy::Running(vsock)) => vsock.has_received(port),
        _ => true,
    }
}

/// Starts closing the stream on `port`. `settle` waits for the host to
/// confirm, by which time everything sent on the stream has reached it.
pub fn vsock_close(port: u32) {
    let mut devices = DEVICES.lock();
    if let Some(Lazy::Running(vsock)) = &mut devices.vsock {
        vsock.close(port);
    }
}

/// The network device's hardware address. Asking sets the device up.
pub fn net_address() -> Result<[u8; 6], Error> {
    let mut devices = DEVICES.lock();
    let net = devices.net.as_mut().ok_or(Error::NoDevice)?;
    net.with(|net| Ok(net.address()))
}

/// The next frame the network device has received: the buffer it is in, and
/// how much of the buffer it takes, `net::HEADER` included. Give the buffer
/// to `net_recycle` afterwards.
pub fn net_receive() -> Option<(Box<[u8]>, usize)> {
    match &mut DEVICES.lock().net {
        Some(Lazy::Running(net)) => net.receive(),
        _ => None,
    }
}

/// Whether `net_receive` would give a frame.
pub fn net_has_received() -> bool {
    match &mut DEVICES.lock().net {
        Some(Lazy::Running(net)) => net.has_received(),
        _ => false,
    }
}

pub fn net_recycle(buffer: Box<[u8]>) {
    if let Some(Lazy::Running(net)) = &mut DEVICES.lock().net {
        net.recycle(buffer);
    }
}

/// Whether `net_transmit` would take a frame.
pub fn net_can_transmit() -> bool {
    match &mut DEVICES.lock().net {
        Some(Lazy::Running(net)) => net.can_transmit(),
        _ => false,
    }
}

/// Queues a frame for the network, which starts with `net::HEADER` bytes of
/// zeroes.
pub fn net_transmit(frame: Vec<u8>) {
    if let Some(Lazy::Running(net)) = &mut DEVICES.lock().net {
        net.transmit(frame);
    }
}
