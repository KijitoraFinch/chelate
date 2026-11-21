//! Reaches out over the network, to whoever echoes at the address in the
//! environment variable PEER (`tools/loadgen --echo`). Preview 2 only:
//! preview 1 has no way to make a socket.
//!
//! With LOOKUP set to a name, it also asks for the name's addresses.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs, UdpSocket};

fn main() {
    let peer = std::env::var("PEER").expect("PEER is not set");
    let peer = peer.to_socket_addrs().expect("PEER").next().expect("PEER");

    let mut stream = TcpStream::connect(peer).expect("connect");
    stream.write_all(b"hello over tcp").unwrap();
    let mut answer = [0; 14];
    stream.read_exact(&mut answer).unwrap();
    println!("the peer echoed: {}", String::from_utf8_lossy(&answer));
    println!(
        "the connection knows both its ends: {}",
        stream.peer_addr().unwrap() == peer && stream.local_addr().unwrap().port() != 0
    );

    // More than the stack holds at once, a piece at a time: the peer sends
    // back only what it has read.
    let piece: Vec<u8> = (0..16_384u32).map(|index| (index % 251) as u8).collect();
    let mut intact = true;
    let mut back = vec![0; piece.len()];
    for _ in 0..16 {
        stream.write_all(&piece).unwrap();
        stream.read_exact(&mut back).unwrap();
        intact &= back == piece;
    }
    println!(
        "the peer echoed {} bytes more, intact: {intact}",
        16 * piece.len()
    );
    drop(stream);

    let nobody = std::net::SocketAddr::new(peer.ip(), 1);
    println!(
        "a port nobody listens on refuses: {}",
        TcpStream::connect(nobody).is_err()
    );

    let socket = UdpSocket::bind("0.0.0.0:0").expect("bind");
    socket.send_to(b"hello over udp", peer).unwrap();
    let mut datagram = [0; 64];
    let (length, from) = socket.recv_from(&mut datagram).unwrap();
    println!(
        "the peer echoed a datagram: {} (from the peer: {})",
        String::from_utf8_lossy(&datagram[..length]),
        from == peer
    );

    if let Ok(name) = std::env::var("LOOKUP") {
        match (name.as_str(), 80).to_socket_addrs() {
            Ok(addresses) => println!(
                "{name} is at {:?}",
                addresses.map(|address| address.ip()).collect::<Vec<_>>()
            ),
            Err(error) => println!("{name} has no address: {error}"),
        }
    }
}
