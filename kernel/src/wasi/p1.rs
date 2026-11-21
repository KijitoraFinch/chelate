//! WASI preview 1: `wasi_snapshot_preview1`.
//!
//! This file is calling convention only: file descriptor numbers, reading
//! arguments out of and writing results into the guest's memory, and error
//! numbers. What the calls do lives in `crate::resource`.

mod sockets;

use super::Ctx;
use crate::host::Stdio;
use crate::resource::fs::{self, Filesystem, Kind, Open, Stat};
use crate::resource::stream::{FromHost, InputStream, LineBuffered, OutputStream};
use crate::resource::tcp::{Listener, Stream};
use crate::resource::{self, clock};
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use wasmtime::{Caller, Linker, format_err};

const MODULE: &str = "wasi_snapshot_preview1";

/// Preview 1 error numbers, those in use.
#[derive(Clone, Copy, Debug)]
#[repr(i32)]
enum Errno {
    Success = 0,
    Again = 6,
    Badf = 8,
    Exist = 20,
    Fault = 21,
    Inval = 28,
    Io = 29,
    Isdir = 31,
    Mfile = 33,
    Msgsize = 50,
    Noent = 44,
    Nospc = 51,
    Notdir = 54,
    Notempty = 55,
    Notsock = 57,
    Notsup = 58,
    Pipe = 64,
    Spipe = 70,
}

impl From<resource::Error> for Errno {
    fn from(error: resource::Error) -> Self {
        use resource::Error;
        match error {
            Error::Io | Error::NoEntropy => Errno::Io,
            Error::NotFound => Errno::Noent,
            Error::Exists => Errno::Exist,
            Error::NotDirectory => Errno::Notdir,
            Error::IsDirectory => Errno::Isdir,
            Error::NotEmpty => Errno::Notempty,
            Error::Invalid => Errno::Inval,
            Error::NoSpace => Errno::Nospc,
            Error::WouldBlock => Errno::Again,
            Error::Closed => Errno::Pipe,
            Error::NoNetwork => Errno::Notsup,
            Error::TooLarge => Errno::Msgsize,
        }
    }
}

type Result<T = ()> = core::result::Result<T, Errno>;

/// What a file descriptor number refers to. Preview 1 has one number space
/// for every kind of resource.
enum Descriptor {
    /// `nonblocking` is whether the guest asked never to be kept waiting on
    /// it, here and below.
    Input {
        stream: Box<dyn InputStream>,
        nonblocking: bool,
    },
    Output(Box<dyn OutputStream>),
    /// Preview 1 keeps a position for each open file; the file itself has
    /// none.
    File {
        file: fs::Descriptor,
        position: u64,
        append: bool,
    },
    Directory {
        directory: fs::Descriptor,
        /// The path this directory was opened under before the program
        /// started, if it was.
        preopened: Option<&'static str>,
    },
    /// A socket that takes connections.
    Listener {
        listener: Listener,
        nonblocking: bool,
    },
    /// A connection.
    Stream {
        stream: Stream,
        nonblocking: bool,
    },
}

/// The most descriptors a guest may hold open.
const DESCRIPTOR_LIMIT: usize = 4096;

/// The file descriptor table.
pub(super) struct Descriptors(Vec<Option<Descriptor>>);

impl Descriptors {
    /// A table holding the three standard streams, as descriptor 3 the root
    /// directory of `files`, and after it `listeners` in order.
    pub(super) fn new(stdio: Stdio, files: &Filesystem, listeners: Vec<Listener>) -> Self {
        let mut descriptors = alloc::vec![
            Some(Descriptor::Input {
                stream: Box::new(FromHost(stdio.stdin)),
                nonblocking: false,
            }),
            Some(Descriptor::Output(Box::new(LineBuffered::new(
                stdio.stdout
            )))),
            Some(Descriptor::Output(Box::new(LineBuffered::new(
                stdio.stderr
            )))),
            Some(Descriptor::Directory {
                directory: files.root(),
                preopened: Some("/"),
            }),
        ];
        // A listener starts out never keeping the guest waiting. Preview 1
        // does not say, but that is how wasmtime hands them over, and
        // programs written for it count on it: Go's runtime, for one, never
        // gets to run anything else if `sock_accept` waits.
        descriptors.extend(listeners.into_iter().map(|listener| {
            Some(Descriptor::Listener {
                listener,
                nonblocking: true,
            })
        }));
        Self(descriptors)
    }

    fn peek(&self, fd: i32) -> Result<&Descriptor> {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| self.0.get(fd)?.as_ref())
            .ok_or(Errno::Badf)
    }

    /// The directory open as `fd`.
    fn directory(&self, fd: i32) -> Result<&fs::Descriptor> {
        match self.peek(fd)? {
            Descriptor::Directory { directory, .. } => Ok(directory),
            _ => Err(Errno::Notdir),
        }
    }

    /// Gives `descriptor` the lowest free number.
    fn insert(&mut self, descriptor: Descriptor) -> Result<i32> {
        let fd = match self.0.iter().position(Option::is_none) {
            Some(free) => free,
            None if self.0.len() < DESCRIPTOR_LIMIT => {
                self.0.push(None);
                self.0.len() - 1
            }
            None => return Err(Errno::Mfile),
        };
        self.0[fd] = Some(descriptor);
        Ok(fd as i32)
    }

    fn get(&mut self, fd: i32) -> Result<&mut Descriptor> {
        usize::try_from(fd)
            .ok()
            .and_then(|fd| self.0.get_mut(fd)?.as_mut())
            .ok_or(Errno::Badf)
    }

    fn close(&mut self, fd: i32) -> Result {
        let mut descriptor = usize::try_from(fd)
            .ok()
            .and_then(|fd| self.0.get_mut(fd)?.take())
            .ok_or(Errno::Badf)?;
        if let Descriptor::Output(stream) = &mut descriptor {
            stream.flush()?;
        }
        Ok(())
    }

    pub(super) fn report(&mut self, message: &str) -> bool {
        let Ok(Descriptor::Output(stream)) = self.get(2) else {
            return false;
        };
        stream.write_all(message.as_bytes()).is_ok() && stream.flush().is_ok()
    }

    pub(super) fn flush(&mut self) {
        for descriptor in self.0.iter_mut().flatten() {
            if let Descriptor::Output(stream) = descriptor {
                // Nowhere to report a failure to: the guest is gone.
                let _ = stream.flush();
            }
        }
    }
}

/// The guest's linear memory. Every address the guest passes is checked here.
struct Memory<'a>(&'a mut [u8]);

impl Memory<'_> {
    fn bytes(&self, addr: u32, len: u32) -> Result<&[u8]> {
        self.0
            .get(addr as usize..)
            .and_then(|rest| rest.get(..len as usize))
            .ok_or(Errno::Fault)
    }

    fn bytes_mut(&mut self, addr: u32, len: u32) -> Result<&mut [u8]> {
        self.0
            .get_mut(addr as usize..)
            .and_then(|rest| rest.get_mut(..len as usize))
            .ok_or(Errno::Fault)
    }

    fn put(&mut self, addr: u32, bytes: &[u8]) -> Result {
        self.bytes_mut(addr, bytes.len() as u32)?
            .copy_from_slice(bytes);
        Ok(())
    }

    fn text(&self, addr: u32, len: u32) -> Result<&str> {
        core::str::from_utf8(self.bytes(addr, len)?).map_err(|_| Errno::Inval)
    }

    fn u32(&self, addr: u32) -> Result<u32> {
        let bytes = self.bytes(addr, 4)?;
        Ok(u32::from_le_bytes(bytes.try_into().unwrap()))
    }

    /// The address and length in entry `index` of the I/O vector at `iovs`.
    fn iovec(&self, iovs: u32, index: u32) -> Result<(u32, u32)> {
        let entry = index
            .checked_mul(8)
            .and_then(|offset| iovs.checked_add(offset))
            .ok_or(Errno::Fault)?;
        Ok((self.u32(entry)?, self.u32(offset(entry, 4)?)?))
    }
}

fn offset(addr: u32, by: u32) -> Result<u32> {
    addr.checked_add(by).ok_or(Errno::Fault)
}

/// Runs the body of a call with the guest's memory and the instance state,
/// and turns its result into the error number the guest receives.
fn call(
    caller: &mut Caller<'_, Ctx>,
    body: impl FnOnce(&mut Memory<'_>, &mut Ctx) -> Result,
) -> wasmtime::Result<i32> {
    let memory = caller
        .get_export("memory")
        .and_then(|export| export.into_memory())
        .ok_or_else(|| format_err!("guest does not export its memory"))?;
    let (bytes, ctx) = memory.data_and_store_mut(caller);
    ctx.calls += 1;
    let result = body(&mut Memory(bytes), ctx);
    // What the call sent towards the host leaves now, in one trip.
    crate::event::service();
    Ok(match result {
        Ok(()) => 0,
        Err(errno) => errno as i32,
    })
}

/// Writes how many strings `list` has and how many bytes they take, each
/// with its terminator.
fn put_sizes(memory: &mut Memory<'_>, list: &[String], count: u32, size: u32) -> Result {
    let bytes: usize = list.iter().map(|item| item.len() + 1).sum();
    memory.put(count, &(list.len() as u32).to_le_bytes())?;
    memory.put(size, &(bytes as u32).to_le_bytes())
}

/// Writes `list` as NUL-terminated strings at `buffer`, and the address of
/// each into the array at `pointers`.
fn put_strings(memory: &mut Memory<'_>, list: &[String], pointers: u32, buffer: u32) -> Result {
    let mut pointer = pointers;
    let mut at = buffer;
    for item in list {
        memory.put(pointer, &at.to_le_bytes())?;
        memory.put(at, item.as_bytes())?;
        at = offset(at, item.len() as u32)?;
        memory.put(at, &[0])?;
        at = offset(at, 1)?;
        pointer = offset(pointer, 4)?;
    }
    Ok(())
}

const CLOCK_REALTIME: i32 = 0;
const CLOCK_MONOTONIC: i32 = 1;

/// What the standard streams say they are. Not a character device, which C
/// libraries take for a terminal: they would then write a line at a time
/// where they could write a buffer at a time. (Preview 2 has its own way of
/// saying the same: no stream has a terminal behind it.)
const FILETYPE_UNKNOWN: u8 = 0;
const FILETYPE_DIRECTORY: u8 = 3;
const FILETYPE_REGULAR_FILE: u8 = 4;
const FILETYPE_SOCKET_STREAM: u8 = 6;
const RIGHTS_FD_READ: u64 = 1 << 1;
const RIGHTS_FD_WRITE: u64 = 1 << 6;
/// Rights are not what confines a guest here (see PLAN.md: the attached
/// devices are), so files and directories claim all of them.
const RIGHTS_ALL: u64 = (1 << 30) - 1;

const OFLAGS_CREAT: i32 = 1 << 0;
const OFLAGS_DIRECTORY: i32 = 1 << 1;
const OFLAGS_EXCL: i32 = 1 << 2;
const OFLAGS_TRUNC: i32 = 1 << 3;
const FDFLAGS_APPEND: i32 = 1 << 0;
const FDFLAGS_NONBLOCK: i32 = 1 << 2;

const FSTFLAGS_MTIM: i32 = 1 << 2;
const FSTFLAGS_MTIM_NOW: i32 = 1 << 3;

const WHENCE_SET: i32 = 0;
const WHENCE_CUR: i32 = 1;
const WHENCE_END: i32 = 2;

fn filetype(kind: Kind) -> u8 {
    match kind {
        Kind::File => FILETYPE_REGULAR_FILE,
        Kind::Directory => FILETYPE_DIRECTORY,
    }
}

/// The modification time a call that sets a file's times asks for, if it
/// asks for one. The access time it may also give is not kept.
fn new_modified(modified: i64, flags: i32) -> Result<Option<u64>> {
    match flags & (FSTFLAGS_MTIM | FSTFLAGS_MTIM_NOW) {
        0 => Ok(None),
        FSTFLAGS_MTIM => Ok(Some(modified as u64)),
        FSTFLAGS_MTIM_NOW => Ok(Some(clock::realtime())),
        _ => Err(Errno::Inval),
    }
}

/// Writes a `filestat`: device, inode, file type, link count, size, and the
/// access, modification and status change times.
fn put_filestat(memory: &mut Memory<'_>, addr: u32, filetype: u8, stat: Option<Stat>) -> Result {
    let mut filestat = [0u8; 64];
    filestat[16] = filetype;
    filestat[24..32].copy_from_slice(&1u64.to_le_bytes());
    if let Some(stat) = stat {
        filestat[8..16].copy_from_slice(&stat.id.to_le_bytes());
        filestat[32..40].copy_from_slice(&stat.size.to_le_bytes());
        for time in [40, 48, 56] {
            filestat[time..time + 8].copy_from_slice(&stat.modified.to_le_bytes());
        }
    }
    memory.put(addr, &filestat)
}

pub fn add_to_linker(linker: &mut Linker<Ctx>) -> wasmtime::Result<()> {
    linker.func_wrap(
        MODULE,
        "args_sizes_get",
        |mut caller: Caller<'_, Ctx>, count: u32, size: u32| {
            call(&mut caller, |memory, ctx| {
                put_sizes(memory, &ctx.args, count, size)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "args_get",
        |mut caller: Caller<'_, Ctx>, pointers: u32, buffer: u32| {
            call(&mut caller, |memory, ctx| {
                put_strings(memory, &ctx.args, pointers, buffer)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "environ_sizes_get",
        |mut caller: Caller<'_, Ctx>, count: u32, size: u32| {
            call(&mut caller, |memory, ctx| {
                put_sizes(memory, &ctx.env, count, size)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "environ_get",
        |mut caller: Caller<'_, Ctx>, pointers: u32, buffer: u32| {
            call(&mut caller, |memory, ctx| {
                put_strings(memory, &ctx.env, pointers, buffer)
            })
        },
    )?;

    linker.func_wrap(
        MODULE,
        "clock_res_get",
        |mut caller: Caller<'_, Ctx>, id: i32, resolution: u32| {
            call(&mut caller, |memory, _| match id {
                CLOCK_REALTIME | CLOCK_MONOTONIC => {
                    memory.put(resolution, &clock::resolution().to_le_bytes())
                }
                _ => Err(Errno::Notsup),
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "clock_time_get",
        |mut caller: Caller<'_, Ctx>, id: i32, _precision: i64, time: u32| {
            call(&mut caller, |memory, _| {
                let now = match id {
                    CLOCK_REALTIME => clock::realtime(),
                    CLOCK_MONOTONIC => clock::monotonic(),
                    _ => return Err(Errno::Notsup),
                };
                memory.put(time, &now.to_le_bytes())
            })
        },
    )?;

    linker.func_wrap(
        MODULE,
        "fd_write",
        |mut caller: Caller<'_, Ctx>, fd: i32, iovs: u32, iovs_len: u32, written: u32| {
            call(&mut caller, |memory, ctx| {
                let descriptor = ctx.descriptors.get(fd)?;
                if let Descriptor::Stream {
                    stream,
                    nonblocking,
                } = descriptor
                {
                    let total = sockets::write(memory, stream, *nonblocking, iovs, iovs_len)?;
                    return memory.put(written, &total.to_le_bytes());
                }
                let mut total = 0u32;
                for index in 0..iovs_len {
                    let (addr, len) = memory.iovec(iovs, index)?;
                    let bytes = memory.bytes(addr, len)?;
                    let taken = match descriptor {
                        Descriptor::Output(stream) => {
                            stream.write_all(bytes)?;
                            len
                        }
                        Descriptor::File {
                            file,
                            position,
                            append,
                        } => {
                            let at = (!*append).then_some(*position);
                            *position = file.write_at(at, bytes)?;
                            len
                        }
                        Descriptor::Directory { .. } => return Err(Errno::Isdir),
                        _ => return Err(Errno::Badf),
                    };
                    total += taken;
                    if taken < len {
                        break;
                    }
                }
                memory.put(written, &total.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_read",
        |mut caller: Caller<'_, Ctx>, fd: i32, iovs: u32, iovs_len: u32, read: u32| {
            call(&mut caller, |memory, ctx| {
                // If this is going to wait for input, what the guest wrote
                // goes out first: it may be the question the input answers.
                if let Descriptor::Input { stream, .. } = ctx.descriptors.peek(fd)?
                    && !stream.readable()
                {
                    ctx.descriptors.flush();
                }
                let descriptor = ctx.descriptors.get(fd)?;
                let stream: Option<(&mut dyn InputStream, bool)> = match descriptor {
                    Descriptor::Input {
                        stream,
                        nonblocking,
                    } => Some((stream.as_mut(), *nonblocking)),
                    Descriptor::Stream {
                        stream,
                        nonblocking,
                    } => Some((stream, *nonblocking)),
                    _ => None,
                };
                if let Some((stream, nonblocking)) = stream {
                    let total = sockets::read(memory, stream, nonblocking, iovs, iovs_len)?;
                    return memory.put(read, &total.to_le_bytes());
                }
                let mut total = 0u32;
                for index in 0..iovs_len {
                    let (addr, len) = memory.iovec(iovs, index)?;
                    let buffer = memory.bytes_mut(addr, len)?;
                    let given = match descriptor {
                        Descriptor::File { file, position, .. } => {
                            let given = file.read_at(*position, buffer)?;
                            *position += given as u64;
                            given as u32
                        }
                        Descriptor::Directory { .. } => return Err(Errno::Isdir),
                        _ => return Err(Errno::Badf),
                    };
                    total += given;
                    if given < len {
                        break;
                    }
                }
                memory.put(read, &total.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_close",
        |mut caller: Caller<'_, Ctx>, fd: i32| {
            call(&mut caller, |_, ctx| ctx.descriptors.close(fd))
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_fdstat_get",
        |mut caller: Caller<'_, Ctx>, fd: i32, stat: u32| {
            call(&mut caller, |memory, ctx| {
                let (filetype, flags, rights) = match ctx.descriptors.get(fd)? {
                    Descriptor::Input { nonblocking, .. } => (
                        FILETYPE_UNKNOWN,
                        if *nonblocking { FDFLAGS_NONBLOCK } else { 0 },
                        RIGHTS_FD_READ,
                    ),
                    Descriptor::Output(_) => (FILETYPE_UNKNOWN, 0, RIGHTS_FD_WRITE),
                    Descriptor::File { append, .. } => (
                        FILETYPE_REGULAR_FILE,
                        if *append { FDFLAGS_APPEND } else { 0 },
                        RIGHTS_ALL,
                    ),
                    Descriptor::Directory { .. } => (FILETYPE_DIRECTORY, 0, RIGHTS_ALL),
                    Descriptor::Listener { nonblocking, .. }
                    | Descriptor::Stream { nonblocking, .. } => (
                        FILETYPE_SOCKET_STREAM,
                        if *nonblocking { FDFLAGS_NONBLOCK } else { 0 },
                        RIGHTS_ALL,
                    ),
                };
                // struct fdstat: file type, flags, rights, inheritable rights.
                let mut fdstat = [0u8; 24];
                fdstat[0] = filetype;
                fdstat[2..4].copy_from_slice(&(flags as u16).to_le_bytes());
                fdstat[8..16].copy_from_slice(&rights.to_le_bytes());
                fdstat[16..24].copy_from_slice(&rights.to_le_bytes());
                memory.put(stat, &fdstat)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_seek",
        |mut caller: Caller<'_, Ctx>, fd: i32, offset: i64, whence: i32, result: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::File { file, position, .. } = ctx.descriptors.get(fd)? else {
                    // Streams have no position.
                    return Err(Errno::Spipe);
                };
                let base = match whence {
                    WHENCE_SET => 0,
                    WHENCE_CUR => *position,
                    WHENCE_END => file.stat().size,
                    _ => return Err(Errno::Inval),
                };
                *position = base.checked_add_signed(offset).ok_or(Errno::Inval)?;
                memory.put(result, &position.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_tell",
        |mut caller: Caller<'_, Ctx>, fd: i32, result: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::File { position, .. } = ctx.descriptors.get(fd)? else {
                    return Err(Errno::Spipe);
                };
                memory.put(result, &position.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_pread",
        |mut caller: Caller<'_, Ctx>, fd: i32, iovs: u32, iovs_len: u32, offset: i64, read: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::File { file, .. } = ctx.descriptors.get(fd)? else {
                    return Err(Errno::Spipe);
                };
                let mut at = u64::try_from(offset).map_err(|_| Errno::Inval)?;
                let mut total = 0u32;
                for index in 0..iovs_len {
                    let (addr, len) = memory.iovec(iovs, index)?;
                    let given = file.read_at(at, memory.bytes_mut(addr, len)?)? as u32;
                    at += given as u64;
                    total += given;
                    if given < len {
                        break;
                    }
                }
                memory.put(read, &total.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_pwrite",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         iovs: u32,
         iovs_len: u32,
         offset: i64,
         written: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::File { file, .. } = ctx.descriptors.get(fd)? else {
                    return Err(Errno::Spipe);
                };
                let mut at = u64::try_from(offset).map_err(|_| Errno::Inval)?;
                let mut total = 0u32;
                for index in 0..iovs_len {
                    let (addr, len) = memory.iovec(iovs, index)?;
                    at = file.write_at(Some(at), memory.bytes(addr, len)?)?;
                    total += len;
                }
                memory.put(written, &total.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_filestat_get",
        |mut caller: Caller<'_, Ctx>, fd: i32, result: u32| {
            call(&mut caller, |memory, ctx| {
                match ctx.descriptors.get(fd)? {
                    Descriptor::Input { .. } | Descriptor::Output(_) => {
                        put_filestat(memory, result, FILETYPE_UNKNOWN, None)
                    }
                    Descriptor::File { file, .. } => {
                        put_filestat(memory, result, FILETYPE_REGULAR_FILE, Some(file.stat()))
                    }
                    Descriptor::Directory { directory, .. } => {
                        put_filestat(memory, result, FILETYPE_DIRECTORY, Some(directory.stat()))
                    }
                    Descriptor::Listener { .. } | Descriptor::Stream { .. } => {
                        put_filestat(memory, result, FILETYPE_SOCKET_STREAM, None)
                    }
                }
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_filestat_set_size",
        |mut caller: Caller<'_, Ctx>, fd: i32, size: i64| {
            call(&mut caller, |_, ctx| {
                let Descriptor::File { file, .. } = ctx.descriptors.get(fd)? else {
                    return Err(Errno::Inval);
                };
                Ok(file.set_size(u64::try_from(size).map_err(|_| Errno::Inval)?)?)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_filestat_set_times",
        |mut caller: Caller<'_, Ctx>, fd: i32, _accessed: i64, modified: i64, flags: i32| {
            call(&mut caller, |_, ctx| {
                let (Descriptor::File { file, .. }
                | Descriptor::Directory {
                    directory: file, ..
                }) = ctx.descriptors.get(fd)?
                else {
                    return Err(Errno::Inval);
                };
                if let Some(modified) = new_modified(modified, flags)? {
                    file.set_modified(modified);
                }
                Ok(())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "path_filestat_set_times",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         _lookup: i32,
         path: u32,
         path_len: u32,
         _accessed: i64,
         modified: i64,
         flags: i32| {
            call(&mut caller, |memory, ctx| {
                let directory = ctx.descriptors.directory(fd)?;
                let path = memory.text(path, path_len)?;
                match new_modified(modified, flags)? {
                    Some(modified) => Ok(directory.set_modified_at(path, modified)?),
                    // Still an error if nothing is there.
                    None => Ok(directory.stat_at(path).map(|_| ())?),
                }
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_fdstat_set_flags",
        |mut caller: Caller<'_, Ctx>, fd: i32, flags: i32| {
            call(&mut caller, |_, ctx| {
                match ctx.descriptors.get(fd)? {
                    Descriptor::File { append, .. } => *append = flags & FDFLAGS_APPEND != 0,
                    Descriptor::Input { nonblocking, .. }
                    | Descriptor::Listener { nonblocking, .. }
                    | Descriptor::Stream { nonblocking, .. } => {
                        *nonblocking = sockets::nonblocking(flags);
                    }
                    _ => {}
                }
                Ok(())
            })
        },
    )?;
    // Nothing is ever written anywhere but memory, so there is nothing to
    // sync, and no access pattern to prepare for.
    for name in ["fd_sync", "fd_datasync"] {
        linker.func_wrap(MODULE, name, |mut caller: Caller<'_, Ctx>, fd: i32| {
            call(&mut caller, |_, ctx| ctx.descriptors.get(fd).map(|_| ()))
        })?;
    }
    linker.func_wrap(
        MODULE,
        "fd_advise",
        |mut caller: Caller<'_, Ctx>, fd: i32, _offset: i64, _len: i64, _advice: i32| {
            call(&mut caller, |_, ctx| ctx.descriptors.get(fd).map(|_| ()))
        },
    )?;

    // Reads directory entries, starting with entry number `cookie`. Each is a
    // 24-byte `dirent` (number of the next entry, inode, name length, file
    // type) followed by the name. An entry that does not fit is cut short,
    // and a full buffer tells the guest to come back for more.
    linker.func_wrap(
        MODULE,
        "fd_readdir",
        |mut caller: Caller<'_, Ctx>, fd: i32, buffer: u32, len: u32, cookie: i64, used: u32| {
            call(&mut caller, |memory, ctx| {
                let entries = ctx.descriptors.directory(fd)?.entries()?;
                let out = memory.bytes_mut(buffer, len)?;
                let mut filled = 0;
                let first = usize::try_from(cookie).map_err(|_| Errno::Inval)?;
                for (index, (name, stat)) in entries.iter().enumerate().skip(first) {
                    let mut entry = Vec::with_capacity(24 + name.len());
                    entry.extend_from_slice(&(index as u64 + 1).to_le_bytes());
                    entry.extend_from_slice(&stat.id.to_le_bytes());
                    entry.extend_from_slice(&(name.len() as u32).to_le_bytes());
                    entry.extend_from_slice(&[filetype(stat.kind), 0, 0, 0]);
                    entry.extend_from_slice(name.as_bytes());
                    let fits = entry.len().min(out.len() - filled);
                    out[filled..filled + fits].copy_from_slice(&entry[..fits]);
                    filled += fits;
                    if filled == out.len() {
                        break;
                    }
                }
                memory.put(used, &(filled as u32).to_le_bytes())
            })
        },
    )?;

    linker.func_wrap(
        MODULE,
        "path_open",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         _lookup_flags: i32,
         path: u32,
         path_len: u32,
         open_flags: i32,
         _rights: i64,
         _inheriting: i64,
         fd_flags: i32,
         result: u32| {
            call(&mut caller, |memory, ctx| {
                let opened = ctx.descriptors.directory(fd)?.open_at(
                    memory.text(path, path_len)?,
                    Open {
                        create: open_flags & OFLAGS_CREAT != 0,
                        exclusive: open_flags & OFLAGS_EXCL != 0,
                        truncate: open_flags & OFLAGS_TRUNC != 0,
                        directory: open_flags & OFLAGS_DIRECTORY != 0,
                    },
                )?;
                let descriptor = match opened.stat().kind {
                    Kind::File => Descriptor::File {
                        file: opened,
                        position: 0,
                        append: fd_flags & FDFLAGS_APPEND != 0,
                    },
                    Kind::Directory => Descriptor::Directory {
                        directory: opened,
                        preopened: None,
                    },
                };
                let new = ctx.descriptors.insert(descriptor)?;
                memory.put(result, &new.to_le_bytes())
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "path_filestat_get",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         _flags: i32,
         path: u32,
         path_len: u32,
         result: u32| {
            call(&mut caller, |memory, ctx| {
                let stat = ctx
                    .descriptors
                    .directory(fd)?
                    .stat_at(memory.text(path, path_len)?)?;
                put_filestat(memory, result, filetype(stat.kind), Some(stat))
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "path_create_directory",
        |mut caller: Caller<'_, Ctx>, fd: i32, path: u32, path_len: u32| {
            call(&mut caller, |memory, ctx| {
                Ok(ctx
                    .descriptors
                    .directory(fd)?
                    .create_directory_at(memory.text(path, path_len)?)?)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "path_unlink_file",
        |mut caller: Caller<'_, Ctx>, fd: i32, path: u32, path_len: u32| {
            call(&mut caller, |memory, ctx| {
                Ok(ctx
                    .descriptors
                    .directory(fd)?
                    .remove_at(memory.text(path, path_len)?, false)?)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "path_remove_directory",
        |mut caller: Caller<'_, Ctx>, fd: i32, path: u32, path_len: u32| {
            call(&mut caller, |memory, ctx| {
                Ok(ctx
                    .descriptors
                    .directory(fd)?
                    .remove_at(memory.text(path, path_len)?, true)?)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "path_rename",
        |mut caller: Caller<'_, Ctx>,
         fd: i32,
         from: u32,
         from_len: u32,
         to_fd: i32,
         to: u32,
         to_len: u32| {
            call(&mut caller, |memory, ctx| {
                Ok(ctx.descriptors.directory(fd)?.rename_at(
                    memory.text(from, from_len)?,
                    ctx.descriptors.directory(to_fd)?,
                    memory.text(to, to_len)?,
                )?)
            })
        },
    )?;

    // Directories open before the program starts. Programs find them by
    // asking about descriptor 3, 4, ... until told one does not exist.
    linker.func_wrap(
        MODULE,
        "fd_prestat_get",
        |mut caller: Caller<'_, Ctx>, fd: i32, result: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::Directory {
                    preopened: Some(name),
                    ..
                } = ctx.descriptors.get(fd)?
                else {
                    return Err(Errno::Badf);
                };
                // struct prestat: tag (0 for a directory), name length.
                let mut prestat = [0u8; 8];
                prestat[4..8].copy_from_slice(&(name.len() as u32).to_le_bytes());
                memory.put(result, &prestat)
            })
        },
    )?;
    linker.func_wrap(
        MODULE,
        "fd_prestat_dir_name",
        |mut caller: Caller<'_, Ctx>, fd: i32, path: u32, path_len: u32| {
            call(&mut caller, |memory, ctx| {
                let Descriptor::Directory {
                    preopened: Some(name),
                    ..
                } = ctx.descriptors.get(fd)?
                else {
                    return Err(Errno::Badf);
                };
                if (path_len as usize) < name.len() {
                    return Err(Errno::Inval);
                }
                memory.put(path, name.as_bytes())
            })
        },
    )?;

    // One instance, one thread: there is nobody to yield to.
    linker.func_wrap(MODULE, "sched_yield", |mut caller: Caller<'_, Ctx>| {
        caller.data_mut().calls += 1;
        0i32
    })?;

    linker.func_wrap(
        MODULE,
        "random_get",
        |mut caller: Caller<'_, Ctx>, buffer: u32, len: u32| {
            call(&mut caller, |memory, ctx| {
                Ok(ctx.random.fill(memory.bytes_mut(buffer, len)?)?)
            })
        },
    )?;

    sockets::add_to_linker(linker)?;

    linker.func_wrap(
        MODULE,
        "proc_exit",
        |mut caller: Caller<'_, Ctx>, code: i32| -> wasmtime::Result<()> {
            caller.data_mut().calls += 1;
            caller.data_mut().exit_code = Some(code as u32);
            // Unwinds out of the guest; the caller reads the code from `Ctx`.
            Err(format_err!("guest called proc_exit"))
        },
    )?;

    Ok(())
}
