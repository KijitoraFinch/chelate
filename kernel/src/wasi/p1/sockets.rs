//! Reading and writing that may have to wait, the socket calls, waiting for
//! several things at once, and the calls preview 1 defines that nothing here
//! can honor.

use super::{Caller, Ctx, Descriptor, Descriptors, Errno, Linker, MODULE, Memory, Result, call};
use crate::resource::stream::InputStream;
use crate::resource::tcp::Stream;
use crate::resource::{self, clock};
use alloc::vec::Vec;

const FDFLAGS_NONBLOCK: i32 = 1 << 2;

const SHUTDOWN_WRITE: i32 = 1 << 1;

const EVENT_CLOCK: u8 = 0;
const EVENT_READ: u8 = 1;
const EVENT_WRITE: u8 = 2;
/// With a clock: the time is a point on the clock, not a span from now.
const CLOCK_ABSOLUTE: u16 = 1;
/// With a read or write event: the other side has finished sending.
const EVENT_HANGUP: u16 = 1;

const SUBSCRIPTION: u32 = 48;
const EVENT: u32 = 32;

pub(super) fn nonblocking(flags: i32) -> bool {
    flags & FDFLAGS_NONBLOCK != 0
}

/// Reads from a stream into the guest's I/O vector, returning how many
/// bytes. If the stream has nothing yet, this waits for it, unless the guest
/// asked never to be kept waiting.
pub(super) fn read(
    memory: &mut Memory<'_>,
    stream: &mut dyn InputStream,
    nonblocking: bool,
    iovs: u32,
    iovs_len: u32,
) -> Result<u32> {
    let mut total = 0;
    for index in 0..iovs_len {
        let (addr, len) = memory.iovec(iovs, index)?;
        let buffer = memory.bytes_mut(addr, len)?;
        if buffer.is_empty() {
            continue;
        }
        let given = loop {
            match stream.read(buffer) {
                // Whatever has been read already is worth returning with.
                Err(resource::Error::WouldBlock) if total > 0 => return Ok(total),
                Err(resource::Error::WouldBlock) if !nonblocking => {
                    crate::event::wait(None, || stream.readable());
                }
                other => break other? as u32,
            }
        };
        total += given;
        if given < len {
            break;
        }
    }
    Ok(total)
}

/// Writes the guest's I/O vector to a connection, returning how many bytes
/// it took. If the connection has no room, this waits for some, unless the
/// guest asked never to be kept waiting.
pub(super) fn write(
    memory: &Memory<'_>,
    stream: &mut Stream,
    nonblocking: bool,
    iovs: u32,
    iovs_len: u32,
) -> Result<u32> {
    let mut total = 0;
    for index in 0..iovs_len {
        let (addr, len) = memory.iovec(iovs, index)?;
        let bytes = memory.bytes(addr, len)?;
        if bytes.is_empty() {
            continue;
        }
        let taken = loop {
            match stream.write(bytes) {
                Err(resource::Error::WouldBlock) if total > 0 => return Ok(total),
                Err(resource::Error::WouldBlock) if !nonblocking => {
                    crate::event::wait(None, || stream.writable());
                }
                other => break other? as u32,
            }
        };
        total += taken;
        if taken < len {
            break;
        }
    }
    Ok(total)
}

/// One thing a guest waits for with `poll_oneoff`.
struct Subscription {
    userdata: [u8; 8],
    kind: u8,
    /// For a clock, when it goes off, as the monotonic clock counts.
    deadline: u64,
    /// For a read or a write, on what.
    fd: i32,
}

impl Subscription {
    fn parse(memory: &Memory<'_>, at: u32) -> Result<Self> {
        let raw = memory.bytes(at, SUBSCRIPTION)?;
        let u64_at = |at: usize| u64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
        let kind = raw[8];
        let mut subscription = Subscription {
            userdata: raw[..8].try_into().unwrap(),
            kind,
            deadline: 0,
            fd: i32::from_le_bytes(raw[16..20].try_into().unwrap()),
        };
        match kind {
            EVENT_CLOCK => {
                let clock = i32::from_le_bytes(raw[16..20].try_into().unwrap());
                let time = u64_at(24);
                let flags = u16::from_le_bytes(raw[40..42].try_into().unwrap());
                // Both clocks tick alike, so a span on either is a span on
                // the monotonic one. A point is not.
                subscription.deadline = match (clock, flags & CLOCK_ABSOLUTE != 0) {
                    (super::CLOCK_REALTIME | super::CLOCK_MONOTONIC, false) => {
                        clock::monotonic().saturating_add(time)
                    }
                    (super::CLOCK_MONOTONIC, true) => time,
                    (super::CLOCK_REALTIME, true) => clock::monotonic_at(time),
                    _ => return Err(Errno::Notsup),
                };
            }
            EVENT_READ | EVENT_WRITE => {}
            _ => return Err(Errno::Inval),
        }
        Ok(subscription)
    }

    /// What to tell the guest if this has happened: an error number, how
    /// many bytes are there, and flags.
    fn happened(&self, descriptors: &Descriptors) -> Option<(Errno, u64, u16)> {
        if self.kind == EVENT_CLOCK {
            return (clock::monotonic() >= self.deadline).then_some((Errno::Success, 0, 0));
        }
        let reading = self.kind == EVENT_READ;
        let Ok(descriptor) = descriptors.peek(self.fd) else {
            return Some((Errno::Badf, 0, 0));
        };
        let ready = match descriptor {
            Descriptor::Listener { listener, .. } => reading && listener.ready(),
            Descriptor::Input { stream, .. } if reading => stream.readable(),
            Descriptor::Stream { stream, .. } if reading => stream.readable(),
            Descriptor::Stream { stream, .. } => stream.writable(),
            // Everything else answers at once, whatever is asked.
            _ => true,
        };
        if !ready {
            return None;
        }
        Some(match descriptor {
            Descriptor::Stream { stream, .. } if reading => {
                let flags = if stream.ended() { EVENT_HANGUP } else { 0 };
                (Errno::Success, stream.available() as u64, flags)
            }
            _ => (Errno::Success, 0, 0),
        })
    }
}

pub(super) fn add_to_linker(linker: &mut Linker<Ctx>) -> wasmtime::Result<()> {
    linker.func_wrap(
        MODULE,
        "sock_accept",
        |mut caller: Caller<'_, Ctx>, fd: i32, flags: i32, result: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::Listener {
                    listener,
                    nonblocking: impatient,
                } = ctx.descriptors.get(fd)?
                else {
                    return Err(Errno::Notsock);
                };
                let stream = loop {
                    match listener.accept() {
                        Err(resource::Error::WouldBlock) if !*impatient => {
                            crate::event::wait(None, || listener.ready());
                        }
                        other => break other?,
                    }
                };
                let accepted = ctx.descriptors.insert(Descriptor::Stream {
                    stream,
                    nonblocking: nonblocking(flags),
                })?;
                memory.put(result, &accepted.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "sock_recv",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         iovs: u32,
         iovs_len: u32,
         _flags: i32,
         read_out: u32,
         flags_out: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::Stream {
                    stream,
                    nonblocking,
                } = ctx.descriptors.get(fd)?
                else {
                    return Err(Errno::Notsock);
                };
                let total = read(memory, stream, *nonblocking, iovs, iovs_len)?;
                memory.put(read_out, &total.to_le_bytes())?;
                memory.put(flags_out, &0u16.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "sock_send",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         iovs: u32,
         iovs_len: u32,
         _flags: i32,
         written: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::Stream {
                    stream,
                    nonblocking,
                } = ctx.descriptors.get(fd)?
                else {
                    return Err(Errno::Notsock);
                };
                let total = write(memory, stream, *nonblocking, iovs, iovs_len)?;
                memory.put(written, &total.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "sock_shutdown",
        |mut caller: Caller<'_, Ctx>, fd: i32, how: i32| {
            call(&mut caller, |_, ctx| {
                let Descriptor::Stream { stream, .. } = ctx.descriptors.get(fd)? else {
                    return Err(Errno::Notsock);
                };
                // Giving up reading needs nothing said to the other side.
                if how & SHUTDOWN_WRITE != 0 {
                    stream.finish();
                }
                Ok(())
            })
        },
    )?;

    linker.func_wrap(
        MODULE,
        "poll_oneoff",
        |mut caller: Caller<'_, Ctx>, subscriptions: u32, events: u32, count: u32, result: u32| {
            call(&mut caller, |memory, ctx| {
                if count == 0 {
                    return Err(Errno::Inval);
                }
                let mut wanted = Vec::new();
                for index in 0..count {
                    let at = index
                        .checked_mul(SUBSCRIPTION)
                        .and_then(|offset| subscriptions.checked_add(offset))
                        .ok_or(Errno::Fault)?;
                    wanted.push(Subscription::parse(memory, at)?);
                }
                // The guest's own output goes first: it may be waiting for
                // the answer to it.
                ctx.descriptors.flush();

                let deadline = wanted
                    .iter()
                    .filter(|subscription| subscription.kind == EVENT_CLOCK)
                    .map(|subscription| subscription.deadline)
                    .min();
                let descriptors = &ctx.descriptors;
                crate::event::wait(deadline, || {
                    wanted
                        .iter()
                        .any(|subscription| subscription.happened(descriptors).is_some())
                });

                let mut happened = 0u32;
                for subscription in &wanted {
                    let Some((error, bytes, flags)) = subscription.happened(descriptors) else {
                        continue;
                    };
                    let mut event = [0u8; EVENT as usize];
                    event[..8].copy_from_slice(&subscription.userdata);
                    event[8..10].copy_from_slice(&(error as u16).to_le_bytes());
                    event[10] = subscription.kind;
                    event[16..24].copy_from_slice(&bytes.to_le_bytes());
                    event[24..26].copy_from_slice(&flags.to_le_bytes());
                    memory.put(events + happened * EVENT, &event)?;
                    happened += 1;
                }
                memory.put(result, &happened.to_le_bytes())
            })
        },
    )?;

    // The rest of preview 1, so that a program that imports these can start.
    // Rights are not what confines a guest here, so dropping some changes
    // nothing.
    linker.func_wrap(
        MODULE,
        "fd_fdstat_set_rights",
        |mut caller: Caller<'_, Ctx>, fd: i32, _base: i64, _inheriting: i64| {
            call(&mut caller, |_, ctx| ctx.descriptors.get(fd).map(|_| ()))
        },
    )?;
    // Files have no links and no reserved space; signals
    // and renumbering have no use yet.
    linker.func_wrap(
        MODULE,
        "fd_allocate",
        |mut caller: Caller<'_, Ctx>, _fd: i32, _offset: i64, _len: i64| unsupported(&mut caller),
    )?;
    linker.func_wrap(
        MODULE,
        "fd_renumber",
        |mut caller: Caller<'_, Ctx>, _fd: i32, _to: i32| unsupported(&mut caller),
    )?;
    linker.func_wrap(
        MODULE,
        "path_link",
        |mut caller: Caller<'_, Ctx>,
         _old_fd: i32,
         _lookup: i32,
         _old_path: u32,
         _old_len: u32,
         _new_fd: i32,
         _new_path: u32,
         _new_len: u32| unsupported(&mut caller),
    )?;
    linker.func_wrap(
        MODULE,
        "path_readlink",
        |mut caller: Caller<'_, Ctx>,
         _fd: i32,
         _path: u32,
         _path_len: u32,
         _buffer: u32,
         _buffer_len: u32,
         _result: u32| unsupported(&mut caller),
    )?;
    linker.func_wrap(
        MODULE,
        "path_symlink",
        |mut caller: Caller<'_, Ctx>,
         _target: u32,
         _target_len: u32,
         _fd: i32,
         _path: u32,
         _path_len: u32| unsupported(&mut caller),
    )?;
    linker.func_wrap(
        MODULE,
        "proc_raise",
        |mut caller: Caller<'_, Ctx>, _signal: i32| unsupported(&mut caller),
    )?;
    Ok(())
}

fn unsupported(caller: &mut Caller<'_, Ctx>) -> wasmtime::Result<i32> {
    call(caller, |_, _| Err(Errno::Notsup))
}
