//! Consoles: a byte stream each way.
//!
//! A console is used one way only here, and its number says which (see
//! `super::init`). So there is a driver for each way, and each sets up only
//! the queues its way needs.

use super::queue::{Inbox, Outbox, Queue};
use super::transport::Transport;
use super::{Driver, Error, Queues, wait};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// A console that is written to.
pub struct Output {
    // First, so that it is dropped first (see `Transport`'s `drop`).
    transport: Transport,
    /// Where the device has only the one port, it insists on the queue of
    /// the other direction being there.
    _receive: Option<Queue>,
    transmit: Outbox,
}

impl Driver for Output {
    const NAME: &'static str = "virtio-console";

    fn start(mut transport: Transport) -> Result<Self, Error> {
        let features = transport.negotiate(FEATURE_PORTS)?;
        // The queues come in pairs, for receiving and for sending: the first
        // port's, the control pair, then the other ports'.
        let (receive, transmit) = if features & FEATURE_PORTS != 0 {
            // Nothing is said on the control queues, and nothing listened
            // for: a device takes what is sent on a port without (QEMU's
            // does), and each thing said would be a VM exit.
            let transmit = Queue::new(&mut transport, features, 2 * (PORT as u16 + 1) + 1, 16)?;
            (None, transmit)
        } else {
            let receive = Queue::new(&mut transport, features, 0, 4)?;
            (Some(receive), Queue::new(&mut transport, features, 1, 16)?)
        };
        transport.start();
        Ok(Self {
            transport,
            _receive: receive,
            transmit: Outbox::new(transmit),
        })
    }

    fn parts(&mut self) -> (&mut Transport, Queues<'_>) {
        let queues = [self.transmit.queue()];
        (&mut self.transport, queues.into_iter().collect())
    }

    fn attend(&mut self) {
        self.transmit.reclaim();
    }

    fn settled(&mut self) -> bool {
        self.transmit.is_idle()
    }
}

impl Output {
    /// Queues `bytes` for the host.
    pub fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if bytes.is_empty() {
            return Ok(());
        }
        let mut message = bytes.to_vec();
        loop {
            match self.transmit.push(message) {
                Ok(()) => return Ok(()),
                Err(back) => message = back,
            }
            // Whoever reads the stream on the host is behind. That may last.
            wait(self, None, |console| console.transmit.has_room())?;
        }
    }
}

/// The device has more ports than the one every console has, and a pair of
/// queues on which each side tells the other about them: among other things,
/// whether anyone has the far end open.
const FEATURE_PORTS: u64 = 1 << 1;

/// What is said on the control queues: eight bytes, for the port's number,
/// one of these, and a value.
mod control {
    /// From the driver: it is there, with value 1.
    pub const DRIVER_READY: u16 = 0;
    /// From the device: it has this port.
    pub const PORT_ADD: u16 = 1;
    /// From the driver: it has taken note of the port, with value 1.
    pub const PORT_READY: u16 = 3;
    /// From either side: its end of the port is open (value 1) or closed (0).
    pub const PORT_OPEN: u16 = 6;
}

/// The port that is used where there are several: the second.
///
/// The first is the one a terminal would be on, and a device treats that one
/// as a terminal's (QEMU does, at least, and puts nothing but terminals
/// there): it does not say when the host closes it, so that input read from
/// it never ends, and it throws away output that the host is not quick
/// enough to take, where on any other port it has the writer wait.
const PORT: u32 = 1;

const RECEIVE_BUFFERS: usize = 16;
const RECEIVE_BUFFER: usize = 4096;
const CONTROL_BUFFERS: usize = 8;
const CONTROL_BUFFER: usize = 64;

/// A console that is read from.
pub struct Input {
    // First, so that it is dropped first (see `Transport`'s `drop`).
    transport: Transport,
    receive: Inbox,
    control: Option<Control>,
    /// What has arrived that nobody has read, oldest first.
    ///
    /// The bytes stay in the buffers the device put them in, and a buffer
    /// goes back to the device once it has been read. A reader that falls
    /// behind thus leaves the device without buffers, which is what makes
    /// the host wait.
    arrived: VecDeque<Arrived>,
    /// The host closed its end. What arrived before that can still be read.
    ended: bool,
}

/// The queues on which the two sides talk about the ports.
struct Control {
    receive: Inbox,
    transmit: Outbox,
}

struct Arrived {
    buffer: Box<[u8]>,
    /// How much of the buffer the device filled, and how much of that has
    /// been read.
    length: usize,
    read: usize,
}

impl Driver for Input {
    const NAME: &'static str = "virtio-console";

    fn start(mut transport: Transport) -> Result<Self, Error> {
        let features = transport.negotiate(FEATURE_PORTS)?;
        // The queues come in pairs, for receiving and for sending: the first
        // port's, the control pair, then the other ports'.
        let (receive, control) = if features & FEATURE_PORTS != 0 {
            let receive = Queue::new(&mut transport, features, 2 * (PORT as u16 + 1), 16)?;
            let control = (
                Queue::new(&mut transport, features, 2, 8)?,
                Queue::new(&mut transport, features, 3, 8)?,
            );
            (receive, Some(control))
        } else {
            (Queue::new(&mut transport, features, 0, 16)?, None)
        };
        transport.start();
        let mut input = Self {
            transport,
            receive: Inbox::new(receive, RECEIVE_BUFFERS, RECEIVE_BUFFER),
            control: control.map(|(receive, transmit)| Control {
                receive: Inbox::new(receive, CONTROL_BUFFERS, CONTROL_BUFFER),
                transmit: Outbox::new(transmit),
            }),
            arrived: VecDeque::new(),
            ended: false,
        };
        // The device is set up because somebody wants to read. The device
        // answers by listing its ports, and `take_in` goes on from there.
        input.say(control::DRIVER_READY);
        Ok(input)
    }

    fn parts(&mut self) -> (&mut Transport, Queues<'_>) {
        let mut queues = Queues::new();
        queues.push(self.receive.queue());
        if let Some(control) = &mut self.control {
            queues.push(control.receive.queue());
            queues.push(control.transmit.queue());
        }
        (&mut self.transport, queues)
    }

    fn attend(&mut self) {
        self.take_in();
        if let Some(control) = &mut self.control {
            control.transmit.reclaim();
        }
    }
}

impl Input {
    /// Moves what the host sent into the front of `buffer`, and returns how
    /// many bytes. Zero means the host will send no more. `None` means
    /// nothing has arrived yet.
    pub fn read(&mut self, buffer: &mut [u8]) -> Option<usize> {
        self.take_in();
        let mut count = 0;
        while count < buffer.len() {
            let Some(front) = self.arrived.front_mut() else {
                break;
            };
            let step = (buffer.len() - count).min(front.length - front.read);
            buffer[count..count + step]
                .copy_from_slice(&front.buffer[front.read..front.read + step]);
            front.read += step;
            count += step;
            if front.read == front.length
                && let Some(done) = self.arrived.pop_front()
            {
                self.receive.recycle(done.buffer);
            }
        }
        match count {
            0 if !self.ended => None,
            count => Some(count),
        }
    }

    /// Whether `read` would give something other than `None`.
    pub fn has_received(&mut self) -> bool {
        self.take_in();
        !self.arrived.is_empty() || self.ended
    }

    /// Takes in what the device has sent.
    fn take_in(&mut self) {
        // What the device says about the port comes first. It says that the
        // host closed its end only after handing over the last bytes, so
        // taking the bytes afterwards is sure to find them all.
        let mut said = Vec::new();
        if let Some(control) = &mut self.control {
            while let Some((buffer, length)) = control.receive.take() {
                if length >= 8 {
                    let port = u32::from_le_bytes(buffer[0..4].try_into().unwrap());
                    let event = u16::from_le_bytes(buffer[4..6].try_into().unwrap());
                    let value = u16::from_le_bytes(buffer[6..8].try_into().unwrap());
                    if port == PORT {
                        said.push((event, value));
                    }
                }
                control.receive.recycle(buffer);
            }
        }
        for (event, value) in said {
            match event {
                // The device sends nothing until it hears that the port is
                // open at this end.
                control::PORT_ADD => {
                    self.say(control::PORT_READY);
                    self.say(control::PORT_OPEN);
                }
                control::PORT_OPEN if value == 0 => self.ended = true,
                _ => {}
            }
        }

        while let Some((buffer, length)) = self.receive.take() {
            if length == 0 {
                self.receive.recycle(buffer);
            } else {
                self.arrived.push_back(Arrived {
                    buffer,
                    length,
                    read: 0,
                });
            }
        }
    }

    /// Queues a control message about the port, with value 1.
    fn say(&mut self, event: u16) {
        if let Some(control) = &mut self.control {
            let mut message = Vec::with_capacity(8);
            message.extend_from_slice(&PORT.to_le_bytes());
            message.extend_from_slice(&event.to_le_bytes());
            message.extend_from_slice(&1u16.to_le_bytes());
            // The queue has room for all that is ever said.
            let _ = control.transmit.push(message);
        }
    }
}
