//! `wasi:io`: streams, and waiting for them and for everything else.

use super::Call;
use super::wasi::io::streams::StreamError;
use super::wasi::io::{error, poll, streams};
use crate::resource::stream::{InputStream, OutputStream};
use crate::resource::{self, clock};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;
use wasmtime::component::Resource;
use wasmtime::{Result, bail};

/// Something a guest can wait for: a point in time, a condition, or
/// whichever comes first.
pub struct Pollable {
    /// When, as the monotonic clock counts.
    deadline: Option<u64>,
    condition: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl Pollable {
    /// Ready once the monotonic clock shows `deadline`.
    pub fn at(deadline: u64) -> Self {
        Self {
            deadline: Some(deadline),
            condition: None,
        }
    }

    /// Ready whenever `condition` holds, which must not wait to find out.
    pub fn when(condition: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self {
            deadline: None,
            condition: Some(Box::new(condition)),
        }
    }

    fn ready(&self) -> bool {
        self.deadline
            .is_some_and(|deadline| clock::monotonic() >= deadline)
            || self.condition.as_ref().is_some_and(|condition| condition())
    }
}

/// An `input-stream`. Several handles may read the same stream.
pub struct Input(pub Arc<Mutex<dyn InputStream>>);

/// An `output-stream`.
pub struct Output(pub Arc<Mutex<dyn OutputStream>>);

/// An `error`: why a stream operation failed.
pub struct Failure(pub resource::Error);

/// The most a single call reads or writes, whatever the guest asks for. What
/// it asks for is a size out of its own memory, not out of the kernel's.
const CHUNK: usize = 64 * 1024;

impl Call<'_> {
    fn failed(&mut self, error: resource::Error) -> Result<StreamError> {
        Ok(match error {
            resource::Error::Closed => StreamError::Closed,
            error => StreamError::LastOperationFailed(self.table.push(Failure(error))?),
        })
    }

    /// Waits until `ready` says so, with the guest's output out of the way
    /// first.
    pub(super) fn wait(&mut self, deadline: Option<u64>, ready: impl FnMut() -> bool) {
        self.release_output();
        crate::event::wait(deadline, ready);
    }

    fn read(
        &mut self,
        stream: Resource<Input>,
        length: u64,
        patient: bool,
    ) -> Result<Result<Vec<u8>, StreamError>> {
        let stream = self.table.get(&stream)?.0.clone();
        let mut buffer = alloc::vec![0; length.min(CHUNK as u64) as usize];
        if buffer.is_empty() {
            return Ok(Ok(buffer));
        }
        if patient && !stream.lock().readable() {
            self.wait(None, || stream.lock().readable());
        }
        let read = stream.lock().read(&mut buffer);
        Ok(match read {
            Ok(0) => Err(StreamError::Closed),
            Ok(count) => {
                buffer.truncate(count);
                Ok(buffer)
            }
            Err(resource::Error::WouldBlock) => Ok(Vec::new()),
            Err(error) => Err(self.failed(error)?),
        })
    }

    /// Writes all of `bytes`, waiting for room as often as it takes.
    fn write_all(
        &mut self,
        stream: &Arc<Mutex<dyn OutputStream>>,
        mut bytes: &[u8],
    ) -> Result<Result<(), StreamError>> {
        while !bytes.is_empty() {
            let written = stream.lock().write(bytes);
            match written {
                Ok(count) => bytes = &bytes[count..],
                Err(resource::Error::WouldBlock) => {
                    self.wait(None, || stream.lock().room() != Ok(0));
                }
                Err(error) => return Ok(Err(self.failed(error)?)),
            }
        }
        Ok(Ok(()))
    }

    fn flush(&mut self, stream: Resource<Output>) -> Result<Result<(), StreamError>> {
        let stream = self.table.get(&stream)?.0.clone();
        let flushed = stream.lock().flush();
        Ok(match flushed {
            Ok(()) => Ok(()),
            Err(error) => Err(self.failed(error)?),
        })
    }

    /// Moves up to `length` bytes from one stream to the other: as many as
    /// the one has and the other has room for.
    fn splice(
        &mut self,
        to: Resource<Output>,
        from: Resource<Input>,
        length: u64,
        patient: bool,
    ) -> Result<Result<u64, StreamError>> {
        let output = self.table.get(&to)?.0.clone();
        if patient && output.lock().room() == Ok(0) {
            self.wait(None, || output.lock().room() != Ok(0));
        }
        let room = match output.lock().room() {
            Ok(room) => room as u64,
            Err(error) => return Ok(Err(self.failed(error)?)),
        };
        let bytes = match self.read(from, length.min(room), patient)? {
            Ok(bytes) => bytes,
            Err(error) => return Ok(Err(error)),
        };
        Ok(self
            .write_all(&output, &bytes)?
            .map(|()| bytes.len() as u64))
    }
}

impl error::Host for Call<'_> {}

impl error::HostError for Call<'_> {
    fn to_debug_string(&mut self, error: Resource<Failure>) -> Result<String> {
        Ok(alloc::format!("{:?}", self.table.get(&error)?.0))
    }

    fn drop(&mut self, error: Resource<Failure>) -> Result<()> {
        self.table.delete(error)?;
        Ok(())
    }
}

impl poll::Host for Call<'_> {
    fn poll(&mut self, pollables: Vec<Resource<Pollable>>) -> Result<Vec<u32>> {
        if pollables.is_empty() {
            bail!("the guest waits for nothing at all");
        }
        let mut waited = Vec::new();
        for pollable in &pollables {
            waited.push(self.table.get(pollable)?);
        }
        let ready = |waited: &[&Pollable]| -> Vec<u32> {
            (0u32..)
                .zip(waited)
                .filter(|(_, pollable)| pollable.ready())
                .map(|(index, _)| index)
                .collect()
        };
        // What is ready is looked at once more after the wait, rather than
        // remembered from inside it: the wait may look any number of times.
        let deadline = waited.iter().filter_map(|pollable| pollable.deadline).min();
        let _ = self.stdout.lock().flush();
        let _ = self.stderr.lock().flush();
        crate::event::wait(deadline, || waited.iter().any(|pollable| pollable.ready()));
        Ok(ready(&waited))
    }
}

impl poll::HostPollable for Call<'_> {
    fn ready(&mut self, pollable: Resource<Pollable>) -> Result<bool> {
        Ok(self.table.get(&pollable)?.ready())
    }

    fn block(&mut self, pollable: Resource<Pollable>) -> Result<()> {
        let _ = self.stdout.lock().flush();
        let _ = self.stderr.lock().flush();
        let pollable = self.table.get(&pollable)?;
        crate::event::wait(pollable.deadline, || pollable.ready());
        Ok(())
    }

    fn drop(&mut self, pollable: Resource<Pollable>) -> Result<()> {
        self.table.delete(pollable)?;
        Ok(())
    }
}

impl streams::Host for Call<'_> {}

impl streams::HostInputStream for Call<'_> {
    fn read(
        &mut self,
        stream: Resource<Input>,
        length: u64,
    ) -> Result<Result<Vec<u8>, StreamError>> {
        Call::read(self, stream, length, false)
    }

    fn blocking_read(
        &mut self,
        stream: Resource<Input>,
        length: u64,
    ) -> Result<Result<Vec<u8>, StreamError>> {
        Call::read(self, stream, length, true)
    }

    fn skip(&mut self, stream: Resource<Input>, length: u64) -> Result<Result<u64, StreamError>> {
        Ok(Call::read(self, stream, length, false)?.map(|bytes| bytes.len() as u64))
    }

    fn blocking_skip(
        &mut self,
        stream: Resource<Input>,
        length: u64,
    ) -> Result<Result<u64, StreamError>> {
        Ok(Call::read(self, stream, length, true)?.map(|bytes| bytes.len() as u64))
    }

    fn subscribe(&mut self, stream: Resource<Input>) -> Result<Resource<Pollable>> {
        let stream = self.table.get(&stream)?.0.clone();
        Ok(self
            .table
            .push(Pollable::when(move || stream.lock().readable()))?)
    }

    fn drop(&mut self, stream: Resource<Input>) -> Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}

impl streams::HostOutputStream for Call<'_> {
    fn check_write(&mut self, stream: Resource<Output>) -> Result<Result<u64, StreamError>> {
        let room = self.table.get(&stream)?.0.lock().room();
        Ok(match room {
            Ok(room) => Ok(room.min(CHUNK) as u64),
            Err(error) => Err(self.failed(error)?),
        })
    }

    fn write(
        &mut self,
        stream: Resource<Output>,
        bytes: Vec<u8>,
    ) -> Result<Result<(), StreamError>> {
        let stream = self.table.get(&stream)?.0.clone();
        let written = stream.lock().write(&bytes);
        Ok(match written {
            Ok(count) if count == bytes.len() => Ok(()),
            Ok(_) | Err(resource::Error::WouldBlock) => {
                bail!("the guest wrote more than `check-write` allowed")
            }
            Err(error) => Err(self.failed(error)?),
        })
    }

    fn blocking_write_and_flush(
        &mut self,
        stream: Resource<Output>,
        bytes: Vec<u8>,
    ) -> Result<Result<(), StreamError>> {
        let output = self.table.get(&stream)?.0.clone();
        if let Err(error) = self.write_all(&output, &bytes)? {
            return Ok(Err(error));
        }
        Call::flush(self, stream)
    }

    fn flush(&mut self, stream: Resource<Output>) -> Result<Result<(), StreamError>> {
        Call::flush(self, stream)
    }

    fn blocking_flush(&mut self, stream: Resource<Output>) -> Result<Result<(), StreamError>> {
        Call::flush(self, stream)
    }

    fn subscribe(&mut self, stream: Resource<Output>) -> Result<Resource<Pollable>> {
        let stream = self.table.get(&stream)?.0.clone();
        Ok(self
            .table
            .push(Pollable::when(move || stream.lock().room() != Ok(0)))?)
    }

    fn write_zeroes(
        &mut self,
        stream: Resource<Output>,
        length: u64,
    ) -> Result<Result<(), StreamError>> {
        if length > CHUNK as u64 {
            bail!("the guest wrote more than `check-write` allowed");
        }
        streams::HostOutputStream::write(self, stream, alloc::vec![0; length as usize])
    }

    fn blocking_write_zeroes_and_flush(
        &mut self,
        stream: Resource<Output>,
        length: u64,
    ) -> Result<Result<(), StreamError>> {
        let output = self.table.get(&stream)?.0.clone();
        let zeroes = [0u8; 4096];
        let mut left = length;
        while left > 0 {
            let step = left.min(zeroes.len() as u64) as usize;
            if let Err(error) = self.write_all(&output, &zeroes[..step])? {
                return Ok(Err(error));
            }
            left -= step as u64;
        }
        Call::flush(self, stream)
    }

    fn splice(
        &mut self,
        to: Resource<Output>,
        from: Resource<Input>,
        length: u64,
    ) -> Result<Result<u64, StreamError>> {
        Call::splice(self, to, from, length, false)
    }

    fn blocking_splice(
        &mut self,
        to: Resource<Output>,
        from: Resource<Input>,
        length: u64,
    ) -> Result<Result<u64, StreamError>> {
        Call::splice(self, to, from, length, true)
    }

    fn drop(&mut self, stream: Resource<Output>) -> Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}
