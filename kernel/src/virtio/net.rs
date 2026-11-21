//! The network device: Ethernet frames in and out.

use super::queue::{Inbox, Outbox, Queue};
use super::transport::Transport;
use super::{Driver, Error, Queues};
use alloc::boxed::Box;
use alloc::vec::Vec;

/// The device has a hardware address to give.
const FEATURE_ADDRESS: u64 = 1 << 5;

/// What precedes every frame, either way: offload requests, none of which
/// are agreed to here, so it is always zeroes.
pub const HEADER: usize = 12;
/// The longest frame without its header.
pub const FRAME: usize = 1514;

const RECEIVE_BUFFERS: usize = 128;
const RECEIVE_BUFFER: usize = 2048;

pub struct Net {
    // First, so that it is dropped first (see `Transport`'s `drop`).
    transport: Transport,
    receive: Inbox,
    transmit: Outbox,
    address: [u8; 6],
}

impl Driver for Net {
    const NAME: &'static str = "virtio-net";

    fn start(mut transport: Transport) -> Result<Self, Error> {
        let features = transport.negotiate(FEATURE_ADDRESS)?;
        let receive = Queue::new(&mut transport, features, 0, 128)?;
        let transmit = Queue::new(&mut transport, features, 1, 128)?;
        transport.start();
        let address = if features & FEATURE_ADDRESS != 0 {
            let (low, high) = (transport.config(0), transport.config(4));
            let mut address = [0; 6];
            address[..4].copy_from_slice(&low.to_le_bytes());
            address[4..].copy_from_slice(&high.to_le_bytes()[..2]);
            address
        } else {
            // Any address of the kind anyone may make up.
            [0x02, 0x63, 0x68, 0x65, 0x6c, 0x00]
        };
        Ok(Self {
            transport,
            receive: Inbox::new(receive, RECEIVE_BUFFERS, RECEIVE_BUFFER),
            transmit: Outbox::new(transmit),
            address,
        })
    }

    fn parts(&mut self) -> (&mut Transport, Queues<'_>) {
        let queues = [self.receive.queue(), self.transmit.queue()];
        (&mut self.transport, queues.into_iter().collect())
    }

    fn attend(&mut self) {
        self.transmit.reclaim();
    }

    fn settled(&mut self) -> bool {
        self.transmit.is_idle()
    }
}

impl Net {
    pub fn address(&self) -> [u8; 6] {
        self.address
    }

    /// The next frame that has arrived: the buffer it is in, and how much of
    /// the buffer it takes, header included. Give the buffer to `recycle`
    /// afterwards.
    pub fn receive(&mut self) -> Option<(Box<[u8]>, usize)> {
        self.receive.take()
    }

    /// Whether `receive` would give a frame.
    pub fn has_received(&mut self) -> bool {
        self.receive.queue().has_returns()
    }

    pub fn recycle(&mut self, buffer: Box<[u8]>) {
        self.receive.recycle(buffer);
    }

    /// Whether `transmit` would take a frame.
    pub fn can_transmit(&mut self) -> bool {
        self.transmit.has_room()
    }

    /// Queues a frame, which starts with its header. Dropped if the queue
    /// is full: on a network, whoever sent it copes.
    pub fn transmit(&mut self, frame: Vec<u8>) {
        let _ = self.transmit.push(frame);
    }
}
