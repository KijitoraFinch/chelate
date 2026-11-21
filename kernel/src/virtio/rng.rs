//! The entropy device.

use super::queue::{Buffer, Queue};
use super::transport::Transport;
use super::{Driver, Error, Queues, wait};

/// How long the device may take to come up with entropy.
const PATIENCE: u64 = 10_000_000_000;

pub struct Rng {
    // First, so that it is dropped first (see `Transport`'s `drop`).
    transport: Transport,
    queue: Queue,
}

impl Driver for Rng {
    const NAME: &'static str = "virtio-rng";

    fn start(mut transport: Transport) -> Result<Self, Error> {
        let features = transport.negotiate(0)?;
        let queue = Queue::new(&mut transport, features, 0, 4)?;
        transport.start();
        Ok(Self { transport, queue })
    }

    fn parts(&mut self) -> (&mut Transport, Queues<'_>) {
        let queues = [&mut self.queue];
        (&mut self.transport, queues.into_iter().collect())
    }
}

impl Rng {
    /// Fills `buffer` with entropy from the host.
    pub fn fill(&mut self, buffer: &mut [u8]) -> Result<(), Error> {
        let mut filled = 0;
        while filled < buffer.len() {
            let rest = &mut buffer[filled..];
            let room = rest.len();
            // SAFETY: `buffer` outlives the wait below, which ends with the
            // chain handed back or the device reset.
            unsafe { self.queue.offer(&[Buffer::writable(rest)]) }.ok_or(Error::Io)?;
            let mut written = 0;
            wait(self, Some(PATIENCE), |rng| match rng.queue.take() {
                Some((_, length)) => {
                    written = length.min(room);
                    true
                }
                None => false,
            })?;
            if written == 0 {
                return Err(Error::Io);
            }
            filled += written;
        }
        Ok(())
    }
}
