//! Where the guest's bytes enter and leave the VM.
//!
//! The guest's standard input starts at a `Source`; its standard output and
//! error, and its exit status, end at a `Sink` each. The streams are
//! numbered as file descriptors are, the exit status coming fourth. Which
//! device stands behind one depends on what the VMM attached, and nothing
//! above this module knows. In order of preference, stream `n` is:
//!
//! - a vsock connection to port `n` on the host (Firecracker, which has no
//!   virtio console),
//! - virtio console `n` (QEMU),
//! - for output the diagnostic serial port, and for input nothing at all,
//!   when there is nothing better.
//!
//! Also coming in: the guest program and the image of its files from block
//! devices, and entropy from a virtio entropy device.
//!
//! The streams are plain bytes. Nothing here frames messages or expects an
//! answer from the host.
//!
//! Sending is in three steps, because each trip out of the VM costs: `send`
//! queues, `event::service` makes one trip for everything queued, and
//! `settle` waits for the host to have it all.

use crate::{console, virtio};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, Ordering};

/// A stream of bytes to the host.
pub trait Sink: Send {
    /// Queues all of `bytes` for the host. They are on their way once
    /// `event::service` has run, and have arrived once `settle` has
    /// returned.
    fn send(&mut self, bytes: &[u8]) -> Result<(), SendError>;
}

/// The host side is gone or the device failed.
#[derive(Debug)]
pub struct SendError;

/// A stream of bytes from the host.
pub trait Source: Send {
    /// Moves bytes that have arrived into the front of `buffer`, and returns
    /// how many. Zero means the host has ended the stream. `None` means
    /// nothing has arrived yet: this does not wait for it.
    fn receive(&mut self, buffer: &mut [u8]) -> Option<usize>;

    /// Whether `receive` would give something other than `None`.
    fn ready(&self) -> bool;
}

/// Where the guest's input comes from and its output goes.
pub struct Streams {
    pub stdio: Stdio,
    pub status: Status,
}

/// The source and the sinks for the guest's standard streams.
pub struct Stdio {
    pub stdin: Box<dyn Source>,
    pub stdout: Box<dyn Sink>,
    pub stderr: Box<dyn Sink>,
}

/// The sink for the guest's exit status, if the host has one.
pub struct Status(Option<Box<dyn Sink>>);

impl Status {
    /// Tells the host how the guest program ended, as a decimal number and a
    /// newline, the way a process's exit status would.
    pub fn report(mut self, status: u32) {
        if let Some(sink) = &mut self.0 {
            let _ = sink.send(alloc::format!("{status}\n").as_bytes());
        }
    }
}

// The streams' numbers: the standard streams' file descriptor numbers, and
// the next one after them.
const STDIN: u32 = 0;
const STDOUT: u32 = 1;
const STDERR: u32 = 2;
const STATUS: u32 = 3;

/// What carries each of the streams, for `last_words`, which cannot ask the
/// sinks: whoever owns them may be what failed.
static CARRIERS: [AtomicU8; 4] = [const { AtomicU8::new(SERIAL) }; 4];
const SERIAL: u8 = 0;
const VSOCK: u8 = 1;
const CONSOLE: u8 = 2;

/// Tells the host that the kernel cannot go on, when it can still be told:
/// `message` on the guest's standard error, where whoever ran the program
/// will look, and `status` as the exit status. Whatever the guest wrote and
/// the kernel still held is lost.
///
/// For the kernel's dying moments only. It waits for nothing but the host,
/// and not for long, and does nothing at all if it was a device driver that
/// was interrupted.
pub fn last_words(message: &str, status: &str) {
    /// How long the host may take.
    const PATIENCE: u64 = 1_000_000_000;

    if virtio::busy() {
        return;
    }
    for (stream, bytes) in [(STDERR, message), (STATUS, status)] {
        let _ = match CARRIERS[stream as usize].load(Ordering::Relaxed) {
            VSOCK => virtio::vsock_send(stream, bytes.as_bytes()),
            CONSOLE => virtio::console_write(stream as usize, bytes.as_bytes()),
            // The message is on the serial port already, and a status has
            // nowhere to go.
            _ => Ok(()),
        };
    }
    virtio::flush();
    let deadline = crate::arch::monotonic_nanos() + PATIENCE;
    while !virtio::settled() && crate::arch::monotonic_nanos() < deadline {
        core::hint::spin_loop();
    }
}

/// Chooses the source and the sinks from the attached devices.
pub fn open() -> Streams {
    // All the vsock connections are asked for at once: one VM exit rather
    // than one each.
    let ports = [STDIN, STDOUT, STDERR, STATUS];
    let listening = match virtio::vsock_connect(&ports) {
        Ok(listening) => listening,
        Err(virtio::Error::NoDevice) => alloc::vec![false; ports.len()],
        Err(error) => {
            println!("virtio-vsock cannot be used: {error:?}");
            alloc::vec![false; ports.len()]
        }
    };
    Streams {
        stdio: Stdio {
            stdin: input(listening[0]),
            stdout: output("stdout", STDOUT, listening[1]),
            stderr: output("stderr", STDERR, listening[2]),
        },
        status: Status(dedicated("exit status", STATUS, listening[3])),
    }
}

/// Waits until the host has everything the sinks were given. Call before
/// powering off: what is still queued then is lost.
pub fn settle() {
    /// How long the host may take.
    const PATIENCE: u64 = 5_000_000_000;

    let deadline = crate::arch::monotonic_nanos() + PATIENCE;
    if !crate::event::wait(Some(deadline), virtio::settled) {
        println!("the host did not take all of the guest's output in time");
    }
}

/// The source for standard input: a vsock connection if the host is
/// `listening` on its port, else the first virtio console.
fn input(listening: bool) -> Box<dyn Source> {
    if listening {
        log!("  stdin <- vsock port {STDIN}");
        Box::new(VsockStream { port: STDIN })
    } else if virtio::console_count() > 0 {
        log!("  stdin <- virtio-console {STDIN}");
        Box::new(ConsoleInput)
    } else {
        log!("  stdin <- nothing");
        Box::new(Nothing)
    }
}

/// The sink for the standard stream numbered `number`: its own if there is
/// one, else the diagnostic serial port.
fn output(name: &str, number: u32, listening: bool) -> Box<dyn Sink> {
    dedicated(name, number, listening).unwrap_or_else(|| {
        log!("  {name} -> diagnostic serial port");
        Box::new(Diagnostic)
    })
}

/// A sink that carries stream `number` and nothing else: a vsock connection
/// if the host is `listening` on that port, else the virtio console of that
/// number.
fn dedicated(name: &str, number: u32, listening: bool) -> Option<Box<dyn Sink>> {
    if listening {
        log!("  {name} -> vsock port {number}");
        CARRIERS[number as usize].store(VSOCK, Ordering::Relaxed);
        return Some(Box::new(VsockStream { port: number }));
    }
    let console = number as usize;
    if console < virtio::console_count() {
        log!("  {name} -> virtio-console {console}");
        CARRIERS[number as usize].store(CONSOLE, Ordering::Relaxed);
        return Some(Box::new(ConsoleOutput(console)));
    }
    None
}

/// The guest program: the whole of the first block device.
pub fn program() -> Result<Vec<u8>, virtio::Error> {
    virtio::read_disk(0)
}

/// The image of the guest's files, if the VM has one: the whole of the second
/// block device.
pub fn files() -> Option<Vec<u8>> {
    match virtio::read_disk(1) {
        Ok(image) => Some(image),
        Err(virtio::Error::NoDevice) => None,
        Err(error) => {
            println!("cannot read the files image: {error:?}");
            None
        }
    }
}

/// Entropy from the host, for seeding. Fails if the VM has no entropy device.
pub fn entropy(buffer: &mut [u8]) -> Result<(), NoEntropy> {
    virtio::entropy(buffer).map_err(|_| {
        println!("the guest needs random numbers, but the VM has no entropy device");
        NoEntropy
    })
}

#[derive(Debug)]
pub struct NoEntropy;

/// A vsock connection to the host.
struct VsockStream {
    port: u32,
}

impl Sink for VsockStream {
    fn send(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        virtio::vsock_send(self.port, bytes).map_err(|_| SendError)
    }
}

impl Source for VsockStream {
    fn receive(&mut self, buffer: &mut [u8]) -> Option<usize> {
        virtio::vsock_receive(self.port, buffer)
    }

    fn ready(&self) -> bool {
        virtio::vsock_has_received(self.port)
    }
}

impl Drop for VsockStream {
    fn drop(&mut self) {
        virtio::vsock_close(self.port);
    }
}

/// The virtio console that is read from: the first.
struct ConsoleInput;

impl Source for ConsoleInput {
    fn receive(&mut self, buffer: &mut [u8]) -> Option<usize> {
        virtio::console_read(buffer)
    }

    fn ready(&self) -> bool {
        virtio::console_has_received()
    }
}

/// A source that has already ended.
struct Nothing;

impl Source for Nothing {
    fn receive(&mut self, _buffer: &mut [u8]) -> Option<usize> {
        Some(0)
    }

    fn ready(&self) -> bool {
        true
    }
}

/// A virtio console that is written to, by its number.
struct ConsoleOutput(usize);

impl Sink for ConsoleOutput {
    fn send(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        virtio::console_write(self.0, bytes).map_err(|_| SendError)
    }
}

/// The serial port the kernel's own messages go to. Every byte is a VM exit.
struct Diagnostic;

impl Sink for Diagnostic {
    fn send(&mut self, bytes: &[u8]) -> Result<(), SendError> {
        console::write_raw(bytes);
        Ok(())
    }
}
