//! The network: TCP/IP inside the guest, over the network device.
//!
//! The stack is smoltcp. It does nothing by itself: `poll` is what moves
//! frames between it and the device and runs its timers, and `event::service`
//! calls that whenever the kernel has a moment. So a guest program that
//! computes for a long time without calling the kernel leaves its
//! connections unattended meanwhile, the way a busy single-threaded process
//! would with a network stack of its own.
//!
//! The address is fixed at boot (`config::Network`): nothing is asked of the
//! network to find it out.

use crate::arch::monotonic_nanos;
use crate::config;
use crate::virtio;
use crate::virtio::net::{FRAME, HEADER};
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use smoltcp::iface::{Config, Interface, SocketHandle, SocketSet};
use smoltcp::phy::{Device, DeviceCapabilities, Medium, RxToken, TxToken};
use smoltcp::socket::{dns, tcp, udp};
use smoltcp::time::Instant;
use smoltcp::wire::{EthernetAddress, HardwareAddress, IpAddress, IpCidr, Ipv4Address};
use spin::Mutex;

pub struct Stack {
    pub interface: Interface,
    pub sockets: SocketSet<'static>,
    /// This machine's address.
    pub address: [u8; 4],
    /// The socket that asks the name servers, if any were given.
    pub resolver: Option<SocketHandle>,
    /// Sockets the guest let go of, which stay until they have finished
    /// what they were doing or until the time given, whichever is first.
    closing: Vec<(Leaving, u64)>,
    /// The port the next socket that does not care gets.
    next_port: u16,
    /// When the stack next has something to do by itself, if ever.
    wake: Option<u64>,
}

/// A socket the guest let go of.
enum Leaving {
    /// A connection, which has yet to close in good order.
    Connection(SocketHandle),
    /// A datagram socket, which may have datagrams yet to send.
    Datagrams(SocketHandle),
}

/// The ports handed to sockets that do not care which they get.
const FREE_PORTS: core::ops::RangeInclusive<u16> = 49152..=65535;

static STACK: Mutex<Option<Stack>> = Mutex::new(None);

/// Whether a socket was used since the stack last ran: it may have
/// something to send.
static TOUCHED: AtomicBool = AtomicBool::new(false);

/// How long a socket the guest let go of may take to finish before it is
/// cut off.
const LINGER: u64 = 10_000_000_000;

fn now() -> Instant {
    Instant::from_micros((monotonic_nanos() / 1000) as i64)
}

/// Brings the network up with the address `network` gives. Says so on the
/// console if it cannot.
pub fn init(network: &config::Network) {
    let address = match virtio::net_address() {
        Ok(address) => address,
        Err(error) => {
            println!("no network: the network device: {error:?}");
            return;
        }
    };
    // Connections start at sequence numbers nobody outside should be able
    // to guess.
    let mut seed = [0; 8];
    if crate::host::entropy(&mut seed).is_err() {
        println!("no network: it needs random numbers to start from");
        return;
    }

    let mut config = Config::new(HardwareAddress::Ethernet(EthernetAddress(address)));
    config.random_seed = u64::from_le_bytes(seed);
    let mut interface = Interface::new(config, &mut Nic, now());
    let [a, b, c, d] = network.address;
    interface.update_ip_addrs(|addresses| {
        let address = IpAddress::Ipv4(Ipv4Address::new(a, b, c, d));
        let _ = addresses.push(IpCidr::new(address, network.prefix));
    });
    if let Some([a, b, c, d]) = network.gateway {
        let _ = interface
            .routes_mut()
            .add_default_ipv4_route(Ipv4Address::new(a, b, c, d));
    }
    log!(
        "  network {a}.{b}.{c}.{d}/{} on {:02x?}",
        network.prefix,
        address
    );
    let mut sockets = SocketSet::new(Vec::new());
    let servers: Vec<IpAddress> = network
        .name_servers
        .iter()
        .map(|&[a, b, c, d]| IpAddress::Ipv4(Ipv4Address::new(a, b, c, d)))
        .collect();
    let resolver =
        (!servers.is_empty()).then(|| sockets.add(dns::Socket::new(&servers, Vec::new())));
    let span = u64::from(FREE_PORTS.end() - FREE_PORTS.start()) + 1;
    *STACK.lock() = Some(Stack {
        interface,
        sockets,
        address: network.address,
        resolver,
        closing: Vec::new(),
        // Not the same ports after every boot: something out there may
        // still remember a connection from the last one.
        next_port: FREE_PORTS.start() + (u64::from_le_bytes(seed) % span) as u16,
        wake: None,
    });
}

/// Runs the stack if there is anything for it to do: frames that arrived,
/// sockets that were used, or a timer of its own that is due. Returns when
/// it next wants to run regardless, as `monotonic_nanos` counts.
pub fn poll() -> Option<u64> {
    let mut stack = STACK.lock();
    let stack = stack.as_mut()?;
    let touched = TOUCHED.swap(false, Ordering::Relaxed);
    let due = stack.wake.is_some_and(|wake| monotonic_nanos() >= wake);
    if !(touched || due || virtio::net_has_received()) {
        return stack.wake;
    }

    let now = now();
    stack.interface.poll(now, &mut Nic, &mut stack.sockets);

    let nanos = monotonic_nanos();
    let Stack {
        sockets, closing, ..
    } = stack;
    closing.retain(|(leaving, until)| match *leaving {
        Leaving::Connection(handle) => {
            let socket = sockets.get_mut::<tcp::Socket>(handle);
            if nanos > *until {
                socket.abort();
                TOUCHED.store(true, Ordering::Relaxed);
            }
            if socket.state() == tcp::State::Closed {
                sockets.remove(handle);
                false
            } else {
                true
            }
        }
        Leaving::Datagrams(handle) => {
            if sockets.get::<udp::Socket>(handle).send_queue() == 0 || nanos > *until {
                sockets.remove(handle);
                false
            } else {
                true
            }
        }
    });

    stack.wake = stack
        .interface
        .poll_delay(now, &stack.sockets)
        .map(|delay| nanos + delay.total_micros() * 1000);
    stack.wake
}

/// Runs `body` with the stack, if the network is up. The stack gets to run
/// afterwards, on the assumption that `body` used a socket.
pub fn with<R>(body: impl FnOnce(&mut Stack) -> R) -> Option<R> {
    let mut stack = STACK.lock();
    let result = body(stack.as_mut()?);
    TOUCHED.store(true, Ordering::Relaxed);
    Some(result)
}

/// As `with`, for what changes nothing the stack would have to act on: the
/// stack is not made to run.
pub fn quietly<R>(body: impl FnOnce(&mut Stack) -> R) -> Option<R> {
    STACK.lock().as_mut().map(body)
}

/// As `with`, for looking only: the stack is not made to run.
pub fn peek<R>(body: impl FnOnce(&Stack) -> R) -> Option<R> {
    STACK.lock().as_ref().map(body)
}

impl Stack {
    /// Lets go of a connection: it closes in its own time, without the
    /// guest.
    pub fn release(&mut self, handle: SocketHandle) {
        self.sockets.get_mut::<tcp::Socket>(handle).close();
        let until = monotonic_nanos() + LINGER;
        self.closing.push((Leaving::Connection(handle), until));
    }

    /// Lets go of a datagram socket: what it was given to send still goes.
    pub fn release_datagrams(&mut self, handle: SocketHandle) {
        let until = monotonic_nanos() + LINGER;
        self.closing.push((Leaving::Datagrams(handle), until));
    }

    /// A port for a socket that does not care which it gets.
    pub fn free_port(&mut self) -> u16 {
        let port = self.next_port;
        self.next_port = match port {
            port if port == *FREE_PORTS.end() => *FREE_PORTS.start(),
            port => port + 1,
        };
        port
    }
}

/// The network device, as smoltcp wants to see it.
struct Nic;

/// A frame that has arrived.
struct Received {
    buffer: Option<Box<[u8]>>,
    length: usize,
}

/// Room for a frame to send.
struct Sender;

impl Device for Nic {
    type RxToken<'a> = Received;
    type TxToken<'a> = Sender;

    fn receive(&mut self, _: Instant) -> Option<(Received, Sender)> {
        // A frame may be answered on the spot, so one is taken only if the
        // answer could leave.
        if !virtio::net_can_transmit() {
            return None;
        }
        let (buffer, length) = virtio::net_receive()?;
        let received = Received {
            buffer: Some(buffer),
            length,
        };
        Some((received, Sender))
    }

    fn transmit(&mut self, _: Instant) -> Option<Sender> {
        virtio::net_can_transmit().then_some(Sender)
    }

    fn capabilities(&self) -> DeviceCapabilities {
        let mut capabilities = DeviceCapabilities::default();
        capabilities.medium = Medium::Ethernet;
        capabilities.max_transmission_unit = FRAME;
        capabilities
    }
}

impl RxToken for Received {
    fn consume<R, F: FnOnce(&[u8]) -> R>(mut self, body: F) -> R {
        let buffer = self.buffer.take().unwrap();
        let result = body(buffer.get(HEADER..self.length).unwrap_or(&[]));
        virtio::net_recycle(buffer);
        result
    }
}

impl Drop for Received {
    fn drop(&mut self) {
        if let Some(buffer) = self.buffer.take() {
            virtio::net_recycle(buffer);
        }
    }
}

impl TxToken for Sender {
    fn consume<R, F: FnOnce(&mut [u8]) -> R>(self, length: usize, body: F) -> R {
        let mut frame = alloc::vec![0; HEADER + length];
        let result = body(&mut frame[HEADER..]);
        virtio::net_transmit(frame);
        result
    }
}
