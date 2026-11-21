//! `wasi:sockets`: TCP, UDP, and finding the addresses of names. IPv4 only.

use super::Call;
use super::io::{Failure, Input, Output, Pollable};
use super::wasi::sockets::network::{
    ErrorCode, IpAddress, IpAddressFamily, IpSocketAddress, Ipv4SocketAddress,
};
use super::wasi::sockets::udp::{IncomingDatagram, OutgoingDatagram};
use super::wasi::sockets::{
    instance_network, ip_name_lookup, network, tcp, tcp_create_socket, udp, udp_create_socket,
};
use crate::net;
use crate::resource::names::Lookup;
use crate::resource::stream::{InputStream, OutputStream};
use crate::resource::tcp::{Address, Listener, Progress, Stream};
use crate::resource::{self, Error};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;
use wasmtime::Result;
use wasmtime::component::Resource;

type Outcome<T> = Result<core::result::Result<T, ErrorCode>>;

impl From<Error> for ErrorCode {
    fn from(error: Error) -> Self {
        match error {
            Error::WouldBlock => ErrorCode::WouldBlock,
            Error::Invalid => ErrorCode::InvalidArgument,
            Error::NoSpace => ErrorCode::OutOfMemory,
            Error::Closed => ErrorCode::ConnectionReset,
            Error::TooLarge => ErrorCode::DatagramTooLarge,
            Error::NotFound => ErrorCode::NameUnresolvable,
            Error::NoNetwork => ErrorCode::NotSupported,
            _ => ErrorCode::Unknown,
        }
    }
}

/// A `network`. There is one, and holding it permits nothing that lacking
/// it would forbid: what a guest can reach is decided by what the VM is
/// attached to.
pub struct Network;

/// An address as the guest gives it, if it is one this kernel can use.
fn address(given: IpSocketAddress) -> core::result::Result<Address, ErrorCode> {
    match given {
        IpSocketAddress::Ipv4(Ipv4SocketAddress {
            port,
            address: (a, b, c, d),
        }) => Ok(Address {
            ip: [a, b, c, d],
            port,
        }),
        IpSocketAddress::Ipv6(_) => Err(ErrorCode::InvalidArgument),
    }
}

fn given(address: Address) -> IpSocketAddress {
    let [a, b, c, d] = address.ip;
    IpSocketAddress::Ipv4(Ipv4SocketAddress {
        port: address.port,
        address: (a, b, c, d),
    })
}

const ANY: [u8; 4] = [0; 4];

/// Checks an address a socket is to be bound to: any address, or this
/// machine's.
fn bindable(address: Address) -> core::result::Result<(), ErrorCode> {
    let own = net::peek(|stack| stack.address).ok_or(ErrorCode::NotSupported)?;
    if address.ip == ANY || address.ip == own {
        Ok(())
    } else {
        Err(ErrorCode::AddressNotBindable)
    }
}

/// A port nobody uses, for a socket bound to "any port".
fn settle(address: Address) -> core::result::Result<Address, ErrorCode> {
    let port = match address.port {
        0 => net::quietly(|stack| stack.free_port()).ok_or(ErrorCode::NotSupported)?,
        port => port,
    };
    Ok(Address { port, ..address })
}

/// A `tcp-socket`.
pub struct TcpSocket {
    state: Tcp,
    options: Options,
}

/// Where a TCP socket is in its life. Binding, listening and connecting are
/// each started by one call and finished by another; here the work is in the
/// first, and the second finds out how it went.
enum Tcp {
    Fresh,
    BindStarted(Address),
    Bound(Address),
    ListenStarted(Address, Arc<Mutex<Listener>>),
    Listening(Address, Arc<Mutex<Listener>>),
    Connecting(Arc<Mutex<Stream>>),
    Connected(Arc<Mutex<Stream>>),
    /// An attempt to connect failed. Nothing more can be done with it.
    Closed,
}

/// What a guest can set on a socket. The values are kept so that they read
/// back; those the stack has a use for reach it when there is a connection.
#[derive(Clone, Copy)]
struct Options {
    keep_alive: bool,
    keep_alive_idle: u64,
    keep_alive_interval: u64,
    keep_alive_count: u32,
    hop_limit: u8,
}

impl Options {
    const DEFAULT: Self = Self {
        keep_alive: false,
        keep_alive_idle: 7200 * 1_000_000_000,
        keep_alive_interval: 75 * 1_000_000_000,
        keep_alive_count: 9,
        hop_limit: 64,
    };

    fn apply(&self, stream: &Mutex<Stream>) {
        let mut stream = stream.lock();
        stream.set_keep_alive(self.keep_alive.then_some(self.keep_alive_idle));
        stream.set_hop_limit(self.hop_limit);
    }
}

/// How much a socket holds each way, as told to a guest that asks. It is
/// not for the guest to change.
const BUFFER: u64 = 64 * 1024;

/// The reading half of a connection, as a stream.
struct Reading(Arc<Mutex<Stream>>);

impl InputStream for Reading {
    fn read(&mut self, buffer: &mut [u8]) -> core::result::Result<usize, Error> {
        self.0.lock().read(buffer)
    }

    fn readable(&self) -> bool {
        self.0.lock().readable()
    }
}

/// The writing half.
struct Writing(Arc<Mutex<Stream>>);

impl OutputStream for Writing {
    fn write(&mut self, bytes: &[u8]) -> core::result::Result<usize, Error> {
        self.0.lock().write(bytes)
    }

    fn room(&self) -> core::result::Result<usize, Error> {
        self.0.lock().room()
    }

    /// What was written is the stack's to send from then on: there is
    /// nothing in between to flush.
    fn flush(&mut self) -> core::result::Result<(), Error> {
        Ok(())
    }
}

impl Call<'_> {
    /// The two streams of a connection.
    fn streams(
        &mut self,
        stream: &Arc<Mutex<Stream>>,
    ) -> Result<(Resource<Input>, Resource<Output>)> {
        let input = Input(Arc::new(Mutex::new(Reading(stream.clone()))));
        let output = Output(Arc::new(Mutex::new(Writing(stream.clone()))));
        Ok((self.table.push(input)?, self.table.push(output)?))
    }

    fn tcp(&mut self, socket: &Resource<TcpSocket>) -> Result<&mut TcpSocket> {
        Ok(self.table.get_mut(socket)?)
    }

    /// Changes one of a TCP socket's options.
    fn set(
        &mut self,
        socket: Resource<TcpSocket>,
        change: impl FnOnce(&mut Options),
    ) -> Outcome<()> {
        let socket = self.tcp(&socket)?;
        change(&mut socket.options);
        if let Tcp::Connected(stream) = &socket.state {
            socket.options.apply(stream);
        }
        Ok(Ok(()))
    }
}

impl network::Host for Call<'_> {
    fn network_error_code(&mut self, _: Resource<Failure>) -> Result<Option<ErrorCode>> {
        // Stream errors carry nothing a socket error code would add.
        Ok(None)
    }
}

impl network::HostNetwork for Call<'_> {
    fn drop(&mut self, network: Resource<Network>) -> Result<()> {
        self.table.delete(network)?;
        Ok(())
    }
}

impl instance_network::Host for Call<'_> {
    fn instance_network(&mut self) -> Result<Resource<Network>> {
        Ok(self.table.push(Network)?)
    }
}

impl tcp_create_socket::Host for Call<'_> {
    fn create_tcp_socket(&mut self, family: IpAddressFamily) -> Outcome<Resource<TcpSocket>> {
        if family != IpAddressFamily::Ipv4 {
            return Ok(Err(ErrorCode::NotSupported));
        }
        let socket = TcpSocket {
            state: Tcp::Fresh,
            options: Options::DEFAULT,
        };
        Ok(Ok(self.table.push(socket)?))
    }
}

impl tcp::Host for Call<'_> {}

impl tcp::HostTcpSocket for Call<'_> {
    fn start_bind(
        &mut self,
        socket: Resource<TcpSocket>,
        _: Resource<Network>,
        local: IpSocketAddress,
    ) -> Outcome<()> {
        let socket = self.tcp(&socket)?;
        if !matches!(socket.state, Tcp::Fresh) {
            return Ok(Err(ErrorCode::InvalidState));
        }
        Ok(address(local).and_then(|local| {
            bindable(local)?;
            socket.state = Tcp::BindStarted(settle(local)?);
            Ok(())
        }))
    }

    fn finish_bind(&mut self, socket: Resource<TcpSocket>) -> Outcome<()> {
        let socket = self.tcp(&socket)?;
        let Tcp::BindStarted(local) = socket.state else {
            return Ok(Err(ErrorCode::NotInProgress));
        };
        socket.state = Tcp::Bound(local);
        Ok(Ok(()))
    }

    fn start_connect(
        &mut self,
        socket: Resource<TcpSocket>,
        _: Resource<Network>,
        remote: IpSocketAddress,
    ) -> Outcome<()> {
        let socket = self.tcp(&socket)?;
        let port = match socket.state {
            Tcp::Fresh => 0,
            Tcp::Bound(local) => local.port,
            _ => return Ok(Err(ErrorCode::InvalidState)),
        };
        Ok(address(remote).and_then(|remote| {
            if remote.ip == ANY || remote.port == 0 {
                return Err(ErrorCode::InvalidArgument);
            }
            let stream = Stream::connect(remote, port)?;
            socket.state = Tcp::Connecting(Arc::new(Mutex::new(stream)));
            Ok(())
        }))
    }

    fn finish_connect(
        &mut self,
        socket: Resource<TcpSocket>,
    ) -> Outcome<(Resource<Input>, Resource<Output>)> {
        let Tcp::Connecting(stream) = &self.tcp(&socket)?.state else {
            return Ok(Err(ErrorCode::NotInProgress));
        };
        let stream = stream.clone();
        let progress = stream.lock().progress();
        Ok(match progress {
            Progress::Connecting => Err(ErrorCode::WouldBlock),
            Progress::Failed => {
                self.tcp(&socket)?.state = Tcp::Closed;
                Err(ErrorCode::ConnectionRefused)
            }
            Progress::Connected => {
                let socket = self.tcp(&socket)?;
                socket.options.apply(&stream);
                socket.state = Tcp::Connected(stream.clone());
                Ok(self.streams(&stream)?)
            }
        })
    }

    fn start_listen(&mut self, socket: Resource<TcpSocket>) -> Outcome<()> {
        let socket = self.tcp(&socket)?;
        let Tcp::Bound(local) = socket.state else {
            return Ok(Err(ErrorCode::InvalidState));
        };
        Ok(match Listener::bind(local.port) {
            Ok(listener) => {
                socket.state = Tcp::ListenStarted(local, Arc::new(Mutex::new(listener)));
                Ok(())
            }
            Err(error) => Err(error.into()),
        })
    }

    fn finish_listen(&mut self, socket: Resource<TcpSocket>) -> Outcome<()> {
        let socket = self.tcp(&socket)?;
        let Tcp::ListenStarted(local, listener) = &socket.state else {
            return Ok(Err(ErrorCode::NotInProgress));
        };
        socket.state = Tcp::Listening(*local, listener.clone());
        Ok(Ok(()))
    }

    fn accept(
        &mut self,
        socket: Resource<TcpSocket>,
    ) -> Outcome<(Resource<TcpSocket>, Resource<Input>, Resource<Output>)> {
        let socket = self.tcp(&socket)?;
        let Tcp::Listening(_, listener) = &socket.state else {
            return Ok(Err(ErrorCode::InvalidState));
        };
        let stream = match listener.lock().accept() {
            Ok(stream) => Arc::new(Mutex::new(stream)),
            Err(error) => return Ok(Err(error.into())),
        };
        // A connection starts out with the options of the socket it came in
        // on.
        let options = socket.options;
        options.apply(&stream);
        let (input, output) = self.streams(&stream)?;
        let accepted = TcpSocket {
            state: Tcp::Connected(stream),
            options,
        };
        Ok(Ok((self.table.push(accepted)?, input, output)))
    }

    fn local_address(&mut self, socket: Resource<TcpSocket>) -> Outcome<IpSocketAddress> {
        Ok(match &self.tcp(&socket)?.state {
            Tcp::Bound(local) | Tcp::ListenStarted(local, _) | Tcp::Listening(local, _) => {
                Ok(given(*local))
            }
            Tcp::Connected(stream) => match stream.lock().addresses() {
                Some((local, _)) => Ok(given(local)),
                None => Err(ErrorCode::InvalidState),
            },
            _ => Err(ErrorCode::InvalidState),
        })
    }

    fn remote_address(&mut self, socket: Resource<TcpSocket>) -> Outcome<IpSocketAddress> {
        let Tcp::Connected(stream) = &self.tcp(&socket)?.state else {
            return Ok(Err(ErrorCode::InvalidState));
        };
        Ok(match stream.lock().addresses() {
            Some((_, remote)) => Ok(given(remote)),
            None => Err(ErrorCode::InvalidState),
        })
    }

    fn is_listening(&mut self, socket: Resource<TcpSocket>) -> Result<bool> {
        Ok(matches!(self.tcp(&socket)?.state, Tcp::Listening(..)))
    }

    fn address_family(&mut self, socket: Resource<TcpSocket>) -> Result<IpAddressFamily> {
        self.tcp(&socket)?;
        Ok(IpAddressFamily::Ipv4)
    }

    /// How many connections may wait to be accepted is fixed (see
    /// `resource::tcp`); a guest's wish is a hint, and it is not taken.
    fn set_listen_backlog_size(&mut self, socket: Resource<TcpSocket>, size: u64) -> Outcome<()> {
        self.tcp(&socket)?;
        Ok(if size == 0 {
            Err(ErrorCode::InvalidArgument)
        } else {
            Ok(())
        })
    }

    fn keep_alive_enabled(&mut self, socket: Resource<TcpSocket>) -> Outcome<bool> {
        Ok(Ok(self.tcp(&socket)?.options.keep_alive))
    }

    fn set_keep_alive_enabled(
        &mut self,
        socket: Resource<TcpSocket>,
        enabled: bool,
    ) -> Outcome<()> {
        self.set(socket, |options| options.keep_alive = enabled)
    }

    fn keep_alive_idle_time(&mut self, socket: Resource<TcpSocket>) -> Outcome<u64> {
        Ok(Ok(self.tcp(&socket)?.options.keep_alive_idle))
    }

    fn set_keep_alive_idle_time(&mut self, socket: Resource<TcpSocket>, time: u64) -> Outcome<()> {
        if time == 0 {
            return Ok(Err(ErrorCode::InvalidArgument));
        }
        self.set(socket, |options| options.keep_alive_idle = time)
    }

    fn keep_alive_interval(&mut self, socket: Resource<TcpSocket>) -> Outcome<u64> {
        Ok(Ok(self.tcp(&socket)?.options.keep_alive_interval))
    }

    fn set_keep_alive_interval(&mut self, socket: Resource<TcpSocket>, time: u64) -> Outcome<()> {
        if time == 0 {
            return Ok(Err(ErrorCode::InvalidArgument));
        }
        self.set(socket, |options| options.keep_alive_interval = time)
    }

    fn keep_alive_count(&mut self, socket: Resource<TcpSocket>) -> Outcome<u32> {
        Ok(Ok(self.tcp(&socket)?.options.keep_alive_count))
    }

    fn set_keep_alive_count(&mut self, socket: Resource<TcpSocket>, count: u32) -> Outcome<()> {
        if count == 0 {
            return Ok(Err(ErrorCode::InvalidArgument));
        }
        self.set(socket, |options| options.keep_alive_count = count)
    }

    fn hop_limit(&mut self, socket: Resource<TcpSocket>) -> Outcome<u8> {
        Ok(Ok(self.tcp(&socket)?.options.hop_limit))
    }

    fn set_hop_limit(&mut self, socket: Resource<TcpSocket>, limit: u8) -> Outcome<()> {
        if limit == 0 {
            return Ok(Err(ErrorCode::InvalidArgument));
        }
        self.set(socket, |options| options.hop_limit = limit)
    }

    fn receive_buffer_size(&mut self, socket: Resource<TcpSocket>) -> Outcome<u64> {
        self.tcp(&socket)?;
        Ok(Ok(BUFFER))
    }

    fn set_receive_buffer_size(&mut self, socket: Resource<TcpSocket>, size: u64) -> Outcome<()> {
        self.set_send_buffer_size(socket, size)
    }

    fn send_buffer_size(&mut self, socket: Resource<TcpSocket>) -> Outcome<u64> {
        self.tcp(&socket)?;
        Ok(Ok(BUFFER))
    }

    fn set_send_buffer_size(&mut self, socket: Resource<TcpSocket>, size: u64) -> Outcome<()> {
        self.tcp(&socket)?;
        Ok(if size == 0 {
            Err(ErrorCode::InvalidArgument)
        } else {
            Ok(())
        })
    }

    fn subscribe(&mut self, socket: Resource<TcpSocket>) -> Result<Resource<Pollable>> {
        let pollable = match &self.tcp(&socket)?.state {
            Tcp::ListenStarted(_, listener) | Tcp::Listening(_, listener) => {
                let listener = listener.clone();
                Pollable::when(move || listener.lock().ready())
            }
            Tcp::Connecting(stream) => {
                let stream = stream.clone();
                Pollable::when(move || stream.lock().settled())
            }
            // Nothing is under way that could finish.
            _ => Pollable::when(|| true),
        };
        Ok(self.table.push(pollable)?)
    }

    fn shutdown(&mut self, socket: Resource<TcpSocket>, how: tcp::ShutdownType) -> Outcome<()> {
        let Tcp::Connected(stream) = &self.tcp(&socket)?.state else {
            return Ok(Err(ErrorCode::InvalidState));
        };
        // Giving up reading needs nothing said to the other side.
        if how != tcp::ShutdownType::Receive {
            stream.lock().finish();
        }
        Ok(Ok(()))
    }

    fn drop(&mut self, socket: Resource<TcpSocket>) -> Result<()> {
        self.table.delete(socket)?;
        Ok(())
    }
}

/// A `udp-socket`.
pub struct UdpSocket {
    state: Udp,
    /// Whom the socket's streams talk to, if they were asked for with
    /// somebody in particular.
    remote: Option<Address>,
    hop_limit: u8,
}

enum Udp {
    Fresh,
    BindStarted(Address),
    Bound(Address, Arc<Mutex<resource::udp::Socket>>),
}

/// An `incoming-datagram-stream`: what a UDP socket receives, from one
/// sender only if one was named.
pub struct Incoming {
    socket: Arc<Mutex<resource::udp::Socket>>,
    remote: Option<Address>,
}

/// An `outgoing-datagram-stream`.
pub struct Outgoing {
    socket: Arc<Mutex<resource::udp::Socket>>,
    remote: Option<Address>,
}

impl udp_create_socket::Host for Call<'_> {
    fn create_udp_socket(&mut self, family: IpAddressFamily) -> Outcome<Resource<UdpSocket>> {
        if family != IpAddressFamily::Ipv4 {
            return Ok(Err(ErrorCode::NotSupported));
        }
        let socket = UdpSocket {
            state: Udp::Fresh,
            remote: None,
            hop_limit: Options::DEFAULT.hop_limit,
        };
        Ok(Ok(self.table.push(socket)?))
    }
}

impl udp::Host for Call<'_> {}

impl udp::HostUdpSocket for Call<'_> {
    fn start_bind(
        &mut self,
        socket: Resource<UdpSocket>,
        _: Resource<Network>,
        local: IpSocketAddress,
    ) -> Outcome<()> {
        let socket = self.table.get_mut(&socket)?;
        if !matches!(socket.state, Udp::Fresh) {
            return Ok(Err(ErrorCode::InvalidState));
        }
        Ok(address(local).and_then(|local| {
            bindable(local)?;
            socket.state = Udp::BindStarted(settle(local)?);
            Ok(())
        }))
    }

    fn finish_bind(&mut self, socket: Resource<UdpSocket>) -> Outcome<()> {
        let socket = self.table.get_mut(&socket)?;
        let Udp::BindStarted(local) = socket.state else {
            return Ok(Err(ErrorCode::NotInProgress));
        };
        Ok(match resource::udp::Socket::bind(local.port) {
            Ok(bound) => {
                socket.state = Udp::Bound(local, Arc::new(Mutex::new(bound)));
                Ok(())
            }
            Err(error) => Err(error.into()),
        })
    }

    fn stream(
        &mut self,
        socket: Resource<UdpSocket>,
        remote: Option<IpSocketAddress>,
    ) -> Outcome<(Resource<Incoming>, Resource<Outgoing>)> {
        let socket = self.table.get_mut(&socket)?;
        let Udp::Bound(_, bound) = &socket.state else {
            return Ok(Err(ErrorCode::InvalidState));
        };
        let remote = match remote.map(address).transpose() {
            Ok(remote) => remote,
            Err(error) => return Ok(Err(error)),
        };
        if remote.is_some_and(|remote| remote.ip == ANY || remote.port == 0) {
            return Ok(Err(ErrorCode::InvalidArgument));
        }
        socket.remote = remote;
        let incoming = Incoming {
            socket: bound.clone(),
            remote,
        };
        let outgoing = Outgoing {
            socket: bound.clone(),
            remote,
        };
        Ok(Ok((self.table.push(incoming)?, self.table.push(outgoing)?)))
    }

    fn local_address(&mut self, socket: Resource<UdpSocket>) -> Outcome<IpSocketAddress> {
        Ok(match &self.table.get(&socket)?.state {
            Udp::Bound(local, _) => Ok(given(*local)),
            _ => Err(ErrorCode::InvalidState),
        })
    }

    fn remote_address(&mut self, socket: Resource<UdpSocket>) -> Outcome<IpSocketAddress> {
        Ok(self
            .table
            .get(&socket)?
            .remote
            .map(given)
            .ok_or(ErrorCode::InvalidState))
    }

    fn address_family(&mut self, socket: Resource<UdpSocket>) -> Result<IpAddressFamily> {
        self.table.get(&socket)?;
        Ok(IpAddressFamily::Ipv4)
    }

    fn unicast_hop_limit(&mut self, socket: Resource<UdpSocket>) -> Outcome<u8> {
        Ok(Ok(self.table.get(&socket)?.hop_limit))
    }

    fn set_unicast_hop_limit(&mut self, socket: Resource<UdpSocket>, limit: u8) -> Outcome<()> {
        if limit == 0 {
            return Ok(Err(ErrorCode::InvalidArgument));
        }
        self.table.get_mut(&socket)?.hop_limit = limit;
        Ok(Ok(()))
    }

    fn receive_buffer_size(&mut self, socket: Resource<UdpSocket>) -> Outcome<u64> {
        self.table.get(&socket)?;
        Ok(Ok(BUFFER))
    }

    fn set_receive_buffer_size(&mut self, socket: Resource<UdpSocket>, size: u64) -> Outcome<()> {
        self.set_send_buffer_size(socket, size)
    }

    fn send_buffer_size(&mut self, socket: Resource<UdpSocket>) -> Outcome<u64> {
        self.table.get(&socket)?;
        Ok(Ok(BUFFER))
    }

    fn set_send_buffer_size(&mut self, socket: Resource<UdpSocket>, size: u64) -> Outcome<()> {
        self.table.get(&socket)?;
        Ok(if size == 0 {
            Err(ErrorCode::InvalidArgument)
        } else {
            Ok(())
        })
    }

    fn subscribe(&mut self, socket: Resource<UdpSocket>) -> Result<Resource<Pollable>> {
        self.table.get(&socket)?;
        // Binding is over as soon as it is asked for.
        Ok(self.table.push(Pollable::when(|| true))?)
    }

    fn drop(&mut self, socket: Resource<UdpSocket>) -> Result<()> {
        self.table.delete(socket)?;
        Ok(())
    }
}

impl udp::HostIncomingDatagramStream for Call<'_> {
    fn receive(&mut self, stream: Resource<Incoming>, most: u64) -> Outcome<Vec<IncomingDatagram>> {
        let stream = self.table.get(&stream)?;
        let mut socket = stream.socket.lock();
        let mut datagrams = Vec::new();
        while (datagrams.len() as u64) < most {
            match socket.receive() {
                // From somebody other than the one this stream is for.
                Ok((_, from)) if stream.remote.is_some_and(|remote| remote != from) => {}
                Ok((data, from)) => datagrams.push(IncomingDatagram {
                    data,
                    remote_address: given(from),
                }),
                Err(Error::WouldBlock) => break,
                Err(error) => return Ok(Err(error.into())),
            }
        }
        Ok(Ok(datagrams))
    }

    fn subscribe(&mut self, stream: Resource<Incoming>) -> Result<Resource<Pollable>> {
        let socket = self.table.get(&stream)?.socket.clone();
        Ok(self
            .table
            .push(Pollable::when(move || socket.lock().readable()))?)
    }

    fn drop(&mut self, stream: Resource<Incoming>) -> Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}

impl udp::HostOutgoingDatagramStream for Call<'_> {
    fn check_send(&mut self, stream: Resource<Outgoing>) -> Outcome<u64> {
        Ok(Ok(self.table.get(&stream)?.socket.lock().room() as u64))
    }

    fn send(
        &mut self,
        stream: Resource<Outgoing>,
        datagrams: Vec<OutgoingDatagram>,
    ) -> Outcome<u64> {
        let stream = self.table.get(&stream)?;
        let mut socket = stream.socket.lock();
        let mut sent = 0;
        for datagram in datagrams {
            let to = match (
                datagram.remote_address.map(address).transpose(),
                stream.remote,
            ) {
                (Err(error), _) => Err(error),
                (Ok(Some(to)), Some(remote)) if to != remote => Err(ErrorCode::InvalidArgument),
                (Ok(Some(to)), _) | (Ok(None), Some(to)) => Ok(to),
                (Ok(None), None) => Err(ErrorCode::InvalidArgument),
            };
            let outcome = to.and_then(|to| Ok(socket.send(&datagram.data, to)?));
            match outcome {
                Ok(()) => sent += 1,
                // Those that went, went. The guest hears of the failure
                // when it tries the rest.
                Err(_) if sent > 0 => break,
                Err(error) => return Ok(Err(error)),
            }
        }
        Ok(Ok(sent))
    }

    fn subscribe(&mut self, stream: Resource<Outgoing>) -> Result<Resource<Pollable>> {
        let socket = self.table.get(&stream)?.socket.clone();
        Ok(self
            .table
            .push(Pollable::when(move || socket.lock().room() > 0))?)
    }

    fn drop(&mut self, stream: Resource<Outgoing>) -> Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}

/// A `resolve-address-stream`: the addresses of a name, handed out one at a
/// time once they are known.
pub struct Resolving {
    lookup: Arc<Mutex<Lookup>>,
    /// How many addresses have been handed out.
    given: usize,
}

impl ip_name_lookup::Host for Call<'_> {
    fn resolve_addresses(
        &mut self,
        _: Resource<Network>,
        name: String,
    ) -> Outcome<Resource<Resolving>> {
        Ok(match Lookup::start(&name) {
            Ok(lookup) => Ok(self.table.push(Resolving {
                lookup: Arc::new(Mutex::new(lookup)),
                given: 0,
            })?),
            Err(error) => Err(error.into()),
        })
    }
}

impl ip_name_lookup::HostResolveAddressStream for Call<'_> {
    fn resolve_next_address(&mut self, stream: Resource<Resolving>) -> Outcome<Option<IpAddress>> {
        let stream = self.table.get_mut(&stream)?;
        let mut lookup = stream.lookup.lock();
        Ok(match lookup.answer() {
            Ok(addresses) => {
                let next = addresses
                    .get(stream.given)
                    .map(|&[a, b, c, d]| IpAddress::Ipv4((a, b, c, d)));
                stream.given += 1;
                Ok(next)
            }
            Err(error) => Err(error.into()),
        })
    }

    fn subscribe(&mut self, stream: Resource<Resolving>) -> Result<Resource<Pollable>> {
        let lookup = self.table.get(&stream)?.lookup.clone();
        Ok(self
            .table
            .push(Pollable::when(move || lookup.lock().answered()))?)
    }

    fn drop(&mut self, stream: Resource<Resolving>) -> Result<()> {
        self.table.delete(stream)?;
        Ok(())
    }
}
