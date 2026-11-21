//! Byte streams.

use super::Error;
use crate::host::{Sink, Source};
use alloc::boxed::Box;
use alloc::vec::Vec;

pub trait OutputStream: Send {
    /// Takes bytes from the front of `bytes`, returning how many, or
    /// `Error::WouldBlock` if it can take none yet.
    fn write(&mut self, bytes: &[u8]) -> Result<usize, Error>;

    /// How many bytes `write` would take right now.
    fn room(&self) -> Result<usize, Error>;

    /// Pushes everything written so far out of the VM.
    fn flush(&mut self) -> Result<(), Error>;

    /// Writes all of `bytes`, however many times that takes. For streams
    /// that wait rather than say "not now".
    fn write_all(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        while !bytes.is_empty() {
            let taken = self.write(bytes)?;
            bytes = &bytes[taken..];
        }
        Ok(())
    }
}

pub trait InputStream: Send {
    /// Reads into the front of `buffer`, returning how many bytes. Zero means
    /// the stream has ended, and `Error::WouldBlock` that nothing is there
    /// yet.
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Error>;

    /// Whether `read` would do something other than say "not now".
    fn readable(&self) -> bool;
}

/// Output to a host sink, collected and sent a line at a time, so a line
/// costs one VM exit however many writes produced it.
pub struct LineBuffered {
    sink: Box<dyn Sink>,
    pending: Vec<u8>,
}

impl LineBuffered {
    /// Send regardless of line breaks beyond this.
    const LIMIT: usize = 4096;
    /// The most one `write` takes. The bytes are copied on their way out, so
    /// a guest that writes all it has at once must not have it all taken at
    /// once.
    const MOST: usize = 64 * 1024;

    pub fn new(sink: Box<dyn Sink>) -> Self {
        Self {
            sink,
            pending: Vec::new(),
        }
    }
}

impl OutputStream for LineBuffered {
    fn write(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        let bytes = &bytes[..bytes.len().min(Self::MOST)];
        self.pending.extend_from_slice(bytes);
        if bytes.contains(&b'\n') || self.pending.len() >= Self::LIMIT {
            self.flush()?;
        }
        Ok(bytes.len())
    }

    fn room(&self) -> Result<usize, Error> {
        // The host's part of the way is where a slow reader is waited for.
        Ok(Self::LIMIT)
    }

    fn flush(&mut self) -> Result<(), Error> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let result = self.sink.send(&self.pending);
        self.pending.clear();
        result.map_err(|_| Error::Io)
    }
}

/// Input from a host source, as it arrives.
pub struct FromHost(pub Box<dyn Source>);

impl InputStream for FromHost {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Error> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.0.receive(buffer).ok_or(Error::WouldBlock)
    }

    fn readable(&self) -> bool {
        self.0.ready()
    }
}
