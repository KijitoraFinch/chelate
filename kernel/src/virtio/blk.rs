//! Block devices.

use super::queue::{Buffer, Queue};
use super::transport::Transport;
use super::{Driver, Error, Queues, wait};
use alloc::vec::Vec;

const SECTOR: usize = 512;
/// The most to ask for in one request.
const REQUEST: usize = 1 << 20;
/// How long a device may take over a request.
const PATIENCE: u64 = 10_000_000_000;

const READ: u32 = 0;
const DONE: u8 = 0;

pub struct Blk {
    // First, so that it is dropped first (see `Transport`'s `drop`).
    transport: Transport,
    queue: Queue,
    sectors: u64,
}

/// What surrounds the data of one request.
struct Request {
    /// The operation, a reserved word, and the first sector.
    header: [u8; 16],
    /// Written by the device.
    status: u8,
}

impl Driver for Blk {
    const NAME: &'static str = "virtio-blk";

    fn start(mut transport: Transport) -> Result<Self, Error> {
        let features = transport.negotiate(0)?;
        let queue = Queue::new(&mut transport, features, 0, 16)?;
        transport.start();
        let sectors = u64::from(transport.config(0)) | u64::from(transport.config(4)) << 32;
        Ok(Self {
            transport,
            queue,
            sectors,
        })
    }

    fn parts(&mut self) -> (&mut Transport, Queues<'_>) {
        let queues = [&mut self.queue];
        (&mut self.transport, queues.into_iter().collect())
    }
}

impl Blk {
    /// Reads the whole device. The requests it takes go out together, so
    /// a device of any size costs about one notification.
    pub fn read_all(&mut self) -> Result<Vec<u8>, Error> {
        let mut data = alloc::vec![0; self.sectors as usize * SECTOR];
        let mut requests: Vec<Request> = (0..data.len().div_ceil(REQUEST))
            .map(|i| {
                let mut header = [0; 16];
                header[..4].copy_from_slice(&READ.to_le_bytes());
                header[8..].copy_from_slice(&((i * REQUEST / SECTOR) as u64).to_le_bytes());
                Request {
                    header,
                    status: !DONE,
                }
            })
            .collect();

        for (request, chunk) in requests.iter_mut().zip(data.chunks_mut(REQUEST)) {
            let chain = [
                Buffer::readable(&request.header),
                Buffer::writable(chunk),
                Buffer::writable(core::slice::from_mut(&mut request.status)),
            ];
            // SAFETY: `requests` and `data` live until the device has handed
            // every chain back, which the waits below see to. A wait that
            // gives up resets the device.
            while unsafe { self.queue.offer(&chain) }.is_none() {
                wait(self, Some(PATIENCE), |blk| blk.queue.take().is_some())?;
            }
        }
        wait(self, Some(PATIENCE), |blk| {
            while blk.queue.take().is_some() {}
            blk.queue.is_idle()
        })?;

        // SAFETY: plain reads; volatile because the device wrote the bytes
        // behind the compiler's back.
        if requests
            .iter()
            .any(|request| unsafe { (&raw const request.status).read_volatile() } != DONE)
        {
            return Err(Error::Io);
        }
        Ok(data)
    }
}
