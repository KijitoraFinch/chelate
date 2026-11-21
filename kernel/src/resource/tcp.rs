//! TCP sockets: ports that take connections, and connections, taken or
//! made.

use super::Error;
use crate::net::{self, Stack};
use alloc::vec::Vec;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::tcp::{self, State};
use smoltcp::time::Duration;
use smoltcp::wire::{IpAddress, IpEndpoint};
use spin::Mutex;

/// Where a socket is on the network: an IPv4 address and a port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Address {
    pub ip: [u8; 4],
    pub port: u16,
}

impl Address {
    pub(super) fn endpoint(self) -> IpEndpoint {
        let [a, b, c, d] = self.ip;
        IpEndpoint::new(IpAddress::v4(a, b, c, d), self.port)
    }

    pub(super) fn of(endpoint: IpEndpoint) -> Self {
        let IpAddress::Ipv4(ip) = endpoint.addr;
        Self {
            ip: ip.octets(),
            port: endpoint.port,
        }
    }
}

/// How long the other side may take to answer a connection attempt.
const CONNECT_PATIENCE: Duration = Duration::from_secs(30);

/// How many connections can be made and not yet accepted.
const BACKLOG: usize = 64;
/// How much a connection holds each way.
const BUFFER: usize = 64 * 1024;

/// A port that takes connections.
pub struct Listener {
    port: u16,
    /// Sockets waiting for someone to connect, or connected and waiting to
    /// be accepted. The stack has no listening socket apart from the
    /// connection it turns into, so this is a supply of them: `BACKLOG` of
    /// them, or as many as there is memory for.
    waiting: Mutex<Vec<SocketHandle>>,
}

/// One connection.
pub struct Stream {
    handle: SocketHandle,
}

/// A socket with nothing in its buffers, if memory can be spared for them.
fn socket() -> Result<tcp::Socket<'static>, Error> {
    let buffer = || {
        crate::heap::buffer(BUFFER)
            .map(tcp::SocketBuffer::new)
            .ok_or(Error::NoSpace)
    };
    Ok(tcp::Socket::new(buffer()?, buffer()?))
}

fn listening_socket(port: u16) -> Result<tcp::Socket<'static>, Error> {
    let mut socket = socket()?;
    socket.listen(port).map_err(|_| Error::Invalid)?;
    Ok(socket)
}

/// Whether a socket from a listener's supply has become a connection.
fn connected(state: State) -> bool {
    !matches!(state, State::Listen | State::SynReceived | State::Closed)
}

impl Listener {
    /// Starts taking connections on `port`.
    pub fn bind(port: u16) -> Result<Self, Error> {
        net::with(|stack| {
            // One at least, or nobody is listening.
            let first = stack.sockets.add(listening_socket(port)?);
            let listener = Self {
                port,
                waiting: Mutex::new(alloc::vec![first]),
            };
            listener.supply(stack);
            Ok(listener)
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// Brings the supply of waiting sockets up to `BACKLOG`, as far as there
    /// is memory for them.
    fn supply(&self, stack: &mut Stack) {
        let mut waiting = self.waiting.lock();
        while waiting.len() < BACKLOG {
            let Ok(socket) = listening_socket(self.port) else {
                break;
            };
            waiting.push(stack.sockets.add(socket));
        }
    }

    /// Whether `accept` would give a connection.
    pub fn ready(&self) -> bool {
        // A supply that memory ran short for is made up for here, where
        // whoever waits for connections looks: with none left, there would
        // never be a connection to notice it at.
        if self.waiting.lock().len() < BACKLOG {
            net::quietly(|stack| self.supply(stack));
        }
        net::peek(|stack| {
            self.waiting
                .lock()
                .iter()
                .any(|&handle| connected(stack.sockets.get::<tcp::Socket>(handle).state()))
        })
        .unwrap_or(false)
    }

    /// Takes a connection someone has made.
    pub fn accept(&mut self) -> Result<Stream, Error> {
        if !self.ready() {
            return Err(Error::WouldBlock);
        }
        net::with(|stack| {
            let mut accepted = None;
            let mut waiting = self.waiting.lock();
            for (index, &handle) in waiting.iter().enumerate() {
                let socket = stack.sockets.get_mut::<tcp::Socket>(handle);
                match socket.state() {
                    // One that was connected to and then cut off before
                    // anyone accepted it goes back to waiting.
                    State::Closed => socket.listen(self.port).map_err(|_| Error::Invalid)?,
                    state if connected(state) && accepted.is_none() => accepted = Some(index),
                    _ => {}
                }
            }
            let handle = waiting.swap_remove(accepted.ok_or(Error::WouldBlock)?);
            drop(waiting);
            self.supply(stack);
            Ok(Stream { handle })
        })
        .unwrap_or(Err(Error::NoNetwork))
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        net::with(|stack| {
            for &handle in self.waiting.get_mut().iter() {
                stack.sockets.remove(handle);
            }
        });
    }
}

/// How an attempt to connect stands.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Progress {
    /// The other side has not answered yet.
    Connecting,
    Connected,
    /// The other side refused, or never answered.
    Failed,
}

impl Stream {
    /// Starts connecting to `remote`, from `port` or from a port of the
    /// stack's choosing if that is zero. Does not wait for the other side:
    /// `progress` says how it went.
    pub fn connect(remote: Address, port: u16) -> Result<Self, Error> {
        net::with(|stack| {
            let mut socket = socket()?;
            let port = match port {
                0 => stack.free_port(),
                port => port,
            };
            socket.set_timeout(Some(CONNECT_PATIENCE));
            socket
                .connect(stack.interface.context(), remote.endpoint(), port)
                .map_err(|_| Error::Invalid)?;
            Ok(Self {
                handle: stack.sockets.add(socket),
            })
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// How the attempt `connect` started stands.
    pub fn progress(&mut self) -> Progress {
        self.with(|socket| {
            Ok(match socket.state() {
                State::SynSent => Progress::Connecting,
                State::Closed => Progress::Failed,
                _ => {
                    // The patience was for the answer. From here on the
                    // other side may be as slow as it likes.
                    socket.set_timeout(None);
                    Progress::Connected
                }
            })
        })
        .unwrap_or(Progress::Failed)
    }

    /// Whether `progress` would say something other than "connecting".
    pub fn settled(&self) -> bool {
        self.look(|socket| socket.state() != State::SynSent)
    }

    /// This end's address, and the other end's.
    pub fn addresses(&self) -> Option<(Address, Address)> {
        net::peek(|stack| {
            let socket = stack.sockets.get::<tcp::Socket>(self.handle);
            let local = socket.local_endpoint()?;
            let remote = socket.remote_endpoint()?;
            Some((Address::of(local), Address::of(remote)))
        })
        .flatten()
    }

    /// How many bytes `write` would take right now.
    pub fn room(&self) -> Result<usize, Error> {
        net::peek(|stack| {
            let socket = stack.sockets.get::<tcp::Socket>(self.handle);
            if socket.may_send() {
                Ok(socket.send_capacity() - socket.send_queue())
            } else {
                Err(Error::Closed)
            }
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// Has the connection probe the other side after `idle` nanoseconds of
    /// silence, or never with `None`.
    pub fn set_keep_alive(&mut self, idle: Option<u64>) {
        let _ = self.with(|socket| {
            socket.set_keep_alive(idle.map(|idle| Duration::from_micros(idle / 1000)));
            Ok(())
        });
    }

    /// Sets how many hops this side's packets may take.
    pub fn set_hop_limit(&mut self, limit: u8) {
        let _ = self.with(|socket| {
            socket.set_hop_limit(Some(limit));
            Ok(())
        });
    }

    /// Reads into the front of `buffer`, returning how many bytes. Zero
    /// means the other side has finished sending.
    pub fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Error> {
        if buffer.is_empty() {
            return Ok(0);
        }
        self.with(|socket| {
            if socket.can_recv() {
                socket.recv_slice(buffer).map_err(|_| Error::Io)
            } else if socket.may_recv() {
                Err(Error::WouldBlock)
            } else {
                Ok(0)
            }
        })
    }

    /// Takes bytes from the front of `bytes`, returning how many.
    pub fn write(&mut self, bytes: &[u8]) -> Result<usize, Error> {
        if bytes.is_empty() {
            return Ok(0);
        }
        self.with(|socket| {
            if !socket.may_send() {
                return Err(Error::Closed);
            }
            match socket.send_slice(bytes) {
                Ok(0) => Err(Error::WouldBlock),
                Ok(taken) => Ok(taken),
                Err(_) => Err(Error::Closed),
            }
        })
    }

    /// Says that this side has finished sending. The other side can still
    /// be read from.
    pub fn finish(&mut self) {
        let _ = self.with(|socket| {
            socket.close();
            Ok(())
        });
    }

    /// Whether `read` would do something other than say "not now".
    pub fn readable(&self) -> bool {
        self.look(|socket| socket.can_recv() || !socket.may_recv())
    }

    /// Whether `write` would do something other than say "not now".
    pub fn writable(&self) -> bool {
        self.look(|socket| socket.can_send() || !socket.may_send())
    }

    /// Whether the other side has finished sending.
    pub fn ended(&self) -> bool {
        self.look(|socket| !socket.may_recv())
    }

    /// How many bytes `read` could give right now.
    pub fn available(&self) -> usize {
        net::peek(|stack| stack.sockets.get::<tcp::Socket>(self.handle).recv_queue()).unwrap_or(0)
    }

    fn with<R>(
        &mut self,
        body: impl FnOnce(&mut tcp::Socket) -> Result<R, Error>,
    ) -> Result<R, Error> {
        net::with(|stack| body(stack.sockets.get_mut::<tcp::Socket>(self.handle)))
            .unwrap_or(Err(Error::NoNetwork))
    }

    fn look(&self, body: impl FnOnce(&tcp::Socket) -> bool) -> bool {
        net::peek(|stack| body(stack.sockets.get::<tcp::Socket>(self.handle))).unwrap_or(true)
    }
}

impl super::stream::InputStream for Stream {
    fn read(&mut self, buffer: &mut [u8]) -> Result<usize, Error> {
        Stream::read(self, buffer)
    }

    fn readable(&self) -> bool {
        Stream::readable(self)
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        net::with(|stack| stack.release(self.handle));
    }
}
