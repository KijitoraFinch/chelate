//! A small HTTP server, one connection at a time.
//!
//! Under WASI preview 1 a program cannot make a socket, so it serves on the
//! listening socket the kernel opened as descriptor 4
//! (`chelate.listen=<port>`). Under preview 2 it listens by itself, on the
//! port in the environment variable LISTEN.
//!
//! `GET /quit` makes it exit; anything else gets a greeting.

use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};

#[cfg(not(target_env = "p2"))]
fn listen() -> TcpListener {
    use std::os::fd::FromRawFd;
    // SAFETY: the kernel opened this descriptor for the program, and
    // nothing else here uses it.
    let listener = unsafe { TcpListener::from_raw_fd(4) };
    // Listeners are handed over in the mode that never waits.
    listener.set_nonblocking(false).expect("set_nonblocking");
    listener
}

#[cfg(target_env = "p2")]
fn listen() -> TcpListener {
    let port: u16 = std::env::var("LISTEN")
        .ok()
        .and_then(|port| port.parse().ok())
        .expect("LISTEN is not a port number");
    TcpListener::bind(("0.0.0.0", port)).expect("bind")
}

fn main() {
    let listener = listen();
    println!("serving");
    let mut served = 0;
    loop {
        let (stream, _) = listener.accept().expect("accept");
        if serve(stream, &mut served) {
            break;
        }
    }
    println!("served {served} requests");
}

/// Answers the requests on one connection until the other side closes it.
/// Returns whether one of them asked the server to quit.
fn serve(stream: TcpStream, served: &mut u32) -> bool {
    let mut reader = BufReader::new(stream);
    loop {
        let mut request = String::new();
        if reader.read_line(&mut request).unwrap_or(0) == 0 {
            return false;
        }
        // The headers end at an empty line. Nothing in them matters here.
        loop {
            let mut header = String::new();
            if reader.read_line(&mut header).unwrap_or(0) == 0 {
                return false;
            }
            if header.trim_end().is_empty() {
                break;
            }
        }
        let quit = request.starts_with("GET /quit ");
        let body = if quit {
            "bye\n"
        } else {
            "hello from the guest\n"
        };
        let answer = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: text/plain\r\n\r\n{body}",
            body.len()
        );
        if reader.get_mut().write_all(answer.as_bytes()).is_err() {
            return false;
        }
        *served += 1;
        if quit {
            return true;
        }
    }
}
