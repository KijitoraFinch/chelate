//! UDP sockets.

use super::Error;
use super::tcp::Address;
use crate::net;
use alloc::vec::Vec;
use smoltcp::iface::SocketHandle;
use smoltcp::socket::udp::{self, PacketBuffer, PacketMetadata, SendError};

/// How many datagrams a socket holds each way, and how many bytes of them.
const DATAGRAMS: usize = 32;
const BUFFER: usize = 64 * 1024;

/// The largest datagram that goes in one piece: what fits an IPv4 packet.
pub const LARGEST: usize = 65507;

/// A socket bound to a port.
pub struct Socket {
    handle: SocketHandle,
}

impl Socket {
    /// A socket on `port`.
    pub fn bind(port: u16) -> Result<Self, Error> {
        net::with(|stack| {
            let buffer = || {
                let bytes = crate::heap::buffer(BUFFER).ok_or(Error::NoSpace)?;
                Ok(PacketBuffer::new(
                    alloc::vec![PacketMetadata::EMPTY; DATAGRAMS],
                    bytes,
                ))
            };
            let mut socket = udp::Socket::new(buffer()?, buffer()?);
            socket.bind(port).map_err(|_| Error::Invalid)?;
            Ok(Self {
                handle: stack.sockets.add(socket),
            })
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// Queues a datagram for `to`.
    pub fn send(&mut self, data: &[u8], to: Address) -> Result<(), Error> {
        if data.len() > LARGEST {
            return Err(Error::TooLarge);
        }
        net::with(|stack| {
            let socket = stack.sockets.get_mut::<udp::Socket>(self.handle);
            match socket.send_slice(data, to.endpoint()) {
                Ok(()) => Ok(()),
                Err(SendError::BufferFull) => Err(Error::WouldBlock),
                Err(SendError::Unaddressable) => Err(Error::Invalid),
            }
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// Takes the next datagram that has arrived, and where it came from.
    pub fn receive(&mut self) -> Result<(Vec<u8>, Address), Error> {
        net::with(|stack| {
            let socket = stack.sockets.get_mut::<udp::Socket>(self.handle);
            match socket.recv() {
                Ok((data, from)) => Ok((data.to_vec(), Address::of(from.endpoint))),
                Err(_) => Err(Error::WouldBlock),
            }
        })
        .unwrap_or(Err(Error::NoNetwork))
    }

    /// Whether `receive` would give a datagram.
    pub fn readable(&self) -> bool {
        net::peek(|stack| stack.sockets.get::<udp::Socket>(self.handle).can_recv()).unwrap_or(true)
    }

    /// How many more datagrams `send` would take right now.
    pub fn room(&self) -> usize {
        net::peek(|stack| {
            let socket = stack.sockets.get::<udp::Socket>(self.handle);
            if socket.can_send() {
                // At least one. How many more depends on their sizes.
                1
            } else {
                0
            }
        })
        .unwrap_or(0)
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        net::with(|stack| stack.release_datagrams(self.handle));
    }
}
