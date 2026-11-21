//! Sockets to the host: stream connections over virtio-vsock.
//!
//! Only what the kernel needs so far: connections it opens to the host, with
//! the same port number on both ends. Each carries bytes both ways.

use super::queue::{Inbox, Outbox, Queue};
use super::transport::Transport;
use super::{Driver, Error, Queues, wait};
use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// The host's address.
const HOST: u64 = 2;
/// Every packet starts with this many bytes of header.
const HEADER: usize = 44;
const STREAM: u16 = 1;

mod operation {
    pub const REQUEST: u16 = 1;
    pub const RESPONSE: u16 = 2;
    pub const RESET: u16 = 3;
    pub const SHUTDOWN: u16 = 4;
    pub const DATA: u16 = 5;
    pub const CREDIT_UPDATE: u16 = 6;
    pub const CREDIT_REQUEST: u16 = 7;
}

/// With `SHUTDOWN`: nothing more will be received, or sent.
const NO_MORE_RECEIVE_OR_SEND: u32 = 3;

/// The most data to put in one packet.
const PACKET: usize = 16 * 1024;
const RECEIVE_BUFFERS: usize = 16;
const RECEIVE_BUFFER: usize = 4096;
/// How much the host may send on a connection ahead of what has been read
/// from it. Told to the host in every packet.
const WINDOW: u32 = (RECEIVE_BUFFERS * RECEIVE_BUFFER) as u32;

/// How long the host may take to accept or refuse a connection.
const PATIENCE: u64 = 5_000_000_000;

pub struct Vsock {
    // First, so that it is dropped first (see `Transport`'s `drop`).
    transport: Transport,
    receive: Inbox,
    transmit: Outbox,
    /// For the device to announce that the VM moved to another host. The
    /// device insists on the queue being there; it is never given a buffer.
    _events: Queue,
    address: u64,
    connections: Vec<Connection>,
}

struct Connection {
    /// The port number, on both ends.
    port: u32,
    state: State,
    /// How many bytes the host can hold for this connection, and how many it
    /// has taken out of there so far, as it last said.
    peer_window: u32,
    peer_consumed: u32,
    /// Whether the host ever accepted the connection. It may have closed it
    /// since, with what it sent before that still waiting to be read.
    accepted: bool,
    /// How many bytes were sent to the host.
    sent: u32,
    /// What the host sent that nobody has read yet.
    inbound: VecDeque<u8>,
    /// How many bytes from the host have been read, and that number as the
    /// host was last told.
    read: u32,
    acknowledged: u32,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    /// Asked for; the host has not answered.
    Connecting,
    Open,
    /// This side said it is done; the host has not confirmed.
    Closing,
    Closed,
}

impl Connection {
    /// How many more bytes the host has room for.
    fn credit(&self) -> usize {
        let in_flight = self.sent.wrapping_sub(self.peer_consumed);
        self.peer_window.saturating_sub(in_flight) as usize
    }
}

impl Driver for Vsock {
    const NAME: &'static str = "virtio-vsock";

    fn start(mut transport: Transport) -> Result<Self, Error> {
        let features = transport.negotiate(0)?;
        let receive = Queue::new(&mut transport, features, 0, 16)?;
        let transmit = Queue::new(&mut transport, features, 1, 32)?;
        let events = Queue::new(&mut transport, features, 2, 2)?;
        transport.start();
        // The upper half of the address is always zero.
        let address = u64::from(transport.config(0));
        Ok(Self {
            transport,
            receive: Inbox::new(receive, RECEIVE_BUFFERS, RECEIVE_BUFFER),
            transmit: Outbox::new(transmit),
            _events: events,
            address,
            connections: Vec::new(),
        })
    }

    fn parts(&mut self) -> (&mut Transport, Queues<'_>) {
        let queues = [self.receive.queue(), self.transmit.queue()];
        (&mut self.transport, queues.into_iter().collect())
    }

    fn attend(&mut self) {
        self.take_in();
        self.transmit.reclaim();
    }

    /// Settled once the host has confirmed every connection closed: only then
    /// has what was sent on them reached whoever reads them.
    fn settled(&mut self) -> bool {
        self.take_in();
        self.transmit.is_idle()
            && self
                .connections
                .iter()
                .all(|connection| connection.state == State::Closed)
    }
}

impl Vsock {
    /// Opens a connection to the host on each of `ports`, asking for all of
    /// them at once. Says for each whether the host accepted.
    pub fn connect(&mut self, ports: &[u32]) -> Result<Vec<bool>, Error> {
        for &port in ports {
            self.connections
                .retain(|connection| connection.port != port);
            self.connections.push(Connection {
                port,
                state: State::Connecting,
                peer_window: 0,
                peer_consumed: 0,
                accepted: false,
                sent: 0,
                inbound: VecDeque::new(),
                read: 0,
                acknowledged: 0,
            });
            self.send_packet(port, operation::REQUEST, 0, &[])?;
        }
        wait(self, Some(PATIENCE), |vsock| {
            vsock.take_in();
            vsock
                .connections
                .iter()
                .all(|connection| connection.state != State::Connecting)
        })?;
        // A host with little to say may have said it all and closed the
        // connection by now. That is still a connection, with input to read.
        let accepted = ports
            .iter()
            .map(|&port| {
                self.connection(port)
                    .is_some_and(|connection| connection.accepted)
            })
            .collect();
        self.connections.retain(|connection| connection.accepted);
        Ok(accepted)
    }

    /// Queues `bytes` on the connection on `port`.
    pub fn send(&mut self, port: u32, bytes: &[u8]) -> Result<(), Error> {
        let mut rest = bytes;
        while !rest.is_empty() {
            let Some(connection) = self.connection(port) else {
                return Err(Error::Closed);
            };
            if connection.state != State::Open {
                return Err(Error::Closed);
            }
            let room = connection.credit();
            if room == 0 {
                // Whoever reads the stream on the host is behind. Ask how
                // far, and wait for the answer. That may last.
                self.send_packet(port, operation::CREDIT_REQUEST, 0, &[])?;
                wait(self, None, |vsock| {
                    vsock.take_in();
                    vsock.connection(port).is_none_or(|connection| {
                        connection.state != State::Open || connection.credit() > 0
                    })
                })?;
                continue;
            }
            let (now, later) = rest.split_at(rest.len().min(PACKET).min(room));
            self.send_packet(port, operation::DATA, 0, now)?;
            if let Some(connection) = self.connection(port) {
                connection.sent = connection.sent.wrapping_add(now.len() as u32);
            }
            rest = later;
        }
        Ok(())
    }

    /// Moves what the host sent on the connection on `port` into the front
    /// of `buffer`, and returns how many bytes. Zero means the host will
    /// send no more. `None` means nothing has arrived yet.
    pub fn receive(&mut self, port: u32, buffer: &mut [u8]) -> Option<usize> {
        self.take_in();
        let Some(connection) = self.connection(port) else {
            return Some(0);
        };
        if connection.inbound.is_empty() {
            return (connection.state != State::Open).then_some(0);
        }
        let count = buffer.len().min(connection.inbound.len());
        for (to, from) in buffer.iter_mut().zip(connection.inbound.drain(..count)) {
            *to = from;
        }
        connection.read = connection.read.wrapping_add(count as u32);
        self.report_progress(port);
        Some(count)
    }

    /// Whether `receive` would give something other than `None`.
    pub fn has_received(&mut self, port: u32) -> bool {
        self.take_in();
        self.connection(port).is_none_or(|connection| {
            !connection.inbound.is_empty() || connection.state != State::Open
        })
    }

    /// Tells the host how much has been read on the connection on `port`, if
    /// that is far ahead of what it knows: the host stops sending once it
    /// thinks the window is full.
    fn report_progress(&mut self, port: u32) {
        let address = self.address;
        let Some(connection) = self.connection(port) else {
            return;
        };
        let unreported = connection.read.wrapping_sub(connection.acknowledged);
        if connection.state != State::Open || unreported < WINDOW / 2 {
            return;
        }
        let read = connection.read;
        let update = packet_for(address, port, port, operation::CREDIT_UPDATE, 0, read, &[]);
        // If the queue is full, the next read tries again.
        if self.transmit.push(update).is_ok()
            && let Some(connection) = self.connection(port)
        {
            connection.acknowledged = read;
        }
    }

    /// Starts closing the connection on `port`. It is closed once the host
    /// confirms, which `settled` reports.
    pub fn close(&mut self, port: u32) {
        if self.state(port) == State::Open
            && self
                .send_packet(port, operation::SHUTDOWN, NO_MORE_RECEIVE_OR_SEND, &[])
                .is_ok()
            && let Some(connection) = self.connection(port)
        {
            connection.state = State::Closing;
        }
    }

    fn connection(&mut self, port: u32) -> Option<&mut Connection> {
        self.connections
            .iter_mut()
            .find(|connection| connection.port == port)
    }

    fn state(&mut self, port: u32) -> State {
        self.connection(port)
            .map_or(State::Closed, |connection| connection.state)
    }

    /// Handles every packet that has arrived.
    fn take_in(&mut self) {
        while let Some((buffer, length)) = self.receive.take() {
            if length >= HEADER {
                self.handle(&buffer[..length]);
            }
            self.receive.recycle(buffer);
        }
    }

    fn handle(&mut self, packet: &[u8]) {
        let u16_at = |at: usize| u16::from_le_bytes(packet[at..at + 2].try_into().unwrap());
        let u32_at = |at: usize| u32::from_le_bytes(packet[at..at + 4].try_into().unwrap());
        let source = u64::from_le_bytes(packet[0..8].try_into().unwrap());
        let (source_port, port) = (u32_at(16), u32_at(20));
        let (kind, operation) = (u16_at(28), u16_at(30));
        if source != HOST || kind != STREAM {
            return;
        }

        let connection = self
            .connections
            .iter_mut()
            .find(|connection| connection.port == port && connection.state != State::Closed);
        let Some(connection) = connection.filter(|_| source_port == port) else {
            // Nothing here answers to that.
            if operation != operation::RESET {
                self.reply(packet_for(
                    self.address,
                    port,
                    source_port,
                    operation::RESET,
                    0,
                    0,
                    &[],
                ));
            }
            return;
        };
        connection.peer_window = u32_at(36);
        connection.peer_consumed = u32_at(40);

        let mut reply = None;
        match operation {
            operation::RESPONSE if connection.state == State::Connecting => {
                connection.state = State::Open;
                connection.accepted = true;
            }
            operation::RESET => connection.state = State::Closed,
            operation::SHUTDOWN => {
                connection.state = State::Closed;
                reply = Some(operation::RESET);
            }
            operation::DATA => {
                // A host that keeps to the window never sends more than
                // there is room for. What one that does not sends is lost.
                let room = (WINDOW as usize).saturating_sub(connection.inbound.len());
                let data = &packet[HEADER..];
                connection.inbound.extend(&data[..data.len().min(room)]);
            }
            operation::CREDIT_REQUEST => reply = Some(operation::CREDIT_UPDATE),
            _ => {}
        }
        if let Some(operation) = reply {
            connection.acknowledged = connection.read;
            let read = connection.read;
            self.reply(packet_for(
                self.address,
                port,
                port,
                operation,
                0,
                read,
                &[],
            ));
        }
    }

    /// Queues a packet on the connection on `port`, waiting for room in the
    /// queue if it is full.
    fn send_packet(
        &mut self,
        port: u32,
        operation: u16,
        flags: u32,
        data: &[u8],
    ) -> Result<(), Error> {
        let read = self.connection(port).map_or(0, |connection| {
            connection.acknowledged = connection.read;
            connection.read
        });
        let mut packet = packet_for(self.address, port, port, operation, flags, read, data);
        loop {
            match self.transmit.push(packet) {
                Ok(()) => return Ok(()),
                Err(back) => packet = back,
            }
            wait(self, None, |vsock| vsock.transmit.has_room())?;
        }
    }

    /// Queues a packet that answers one from the host. Dropped if the queue
    /// is full: waiting here could go on forever, with each side waiting for
    /// the other to read.
    fn reply(&mut self, packet: Vec<u8>) {
        let _ = self.transmit.push(packet);
    }
}

/// Builds a packet to the host.
fn packet_for(
    address: u64,
    port: u32,
    host_port: u32,
    operation: u16,
    flags: u32,
    read: u32,
    data: &[u8],
) -> Vec<u8> {
    let mut packet = Vec::with_capacity(HEADER + data.len());
    packet.extend_from_slice(&address.to_le_bytes());
    packet.extend_from_slice(&HOST.to_le_bytes());
    packet.extend_from_slice(&port.to_le_bytes());
    packet.extend_from_slice(&host_port.to_le_bytes());
    packet.extend_from_slice(&(data.len() as u32).to_le_bytes());
    packet.extend_from_slice(&STREAM.to_le_bytes());
    packet.extend_from_slice(&operation.to_le_bytes());
    packet.extend_from_slice(&flags.to_le_bytes());
    packet.extend_from_slice(&WINDOW.to_le_bytes());
    packet.extend_from_slice(&read.to_le_bytes());
    packet.extend_from_slice(data);
    packet
}
