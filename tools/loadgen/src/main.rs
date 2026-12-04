//! loadgen <address>:<port> [--nats] [--connections N] [--requests M] [--pause MS] [--quit]
//!
//! Waits for the server to answer, then sends M requests over N connections
//! kept open, each connection on its own thread sending one request at a
//! time. With `--pause` it first leaves the server alone for that many
//! milliseconds. With `--quit` it ends by asking the server to exit.
//!
//! The server speaks HTTP, a request is `GET /`, and `/quit` is how it is
//! asked to exit; or, with `--nats`, it is a NATS server, a request is a
//! message published to a subject the same connection subscribes to and its
//! answer is the message coming back, and a message on `chelate.quit` is how
//! it is asked to exit.
//!
//! Exits with 0 if every request was answered.
//!
//! loadgen --echo <address>:<port>
//!
//! Instead of all that: sends back whatever arrives at the address, over
//! TCP connections and as UDP datagrams, until killed. This is what guests
//! that reach out are tested against. It prints a line once it listens.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::process::exit;
use std::thread;
use std::time::{Duration, Instant};

/// How long the server may take to come up: the VM has to boot and compile
/// the program first.
const STARTUP: Duration = Duration::from_secs(120);

fn main() {
    let mut arguments = std::env::args().skip(1);
    let Some(address) = arguments.next() else {
        eprintln!(
            "usage: loadgen <address>:<port> [--nats] [--connections N] [--requests M] [--pause MS] [--quit]"
        );
        exit(2);
    };
    if address == "--echo" {
        match arguments.next() {
            Some(address) => echo(&address),
            None => {
                eprintln!("usage: loadgen --echo <address>:<port>");
                exit(2);
            }
        }
    }
    let (mut connections, mut requests, mut pause, mut quit) = (1usize, 1usize, 0u64, false);
    let mut protocol = Protocol::Http;
    while let Some(argument) = arguments.next() {
        let mut number = || arguments.next().and_then(|value| value.parse().ok());
        match argument.as_str() {
            "--connections" => connections = number().unwrap_or(1).max(1),
            "--requests" => requests = number().unwrap_or(1),
            "--pause" => pause = number().unwrap_or(0) as u64,
            "--quit" => quit = true,
            "--nats" => protocol = Protocol::Nats,
            other => {
                eprintln!("loadgen: unknown argument {other}");
                exit(2);
            }
        }
    }

    // The first answer is waited for as long as the server may take to
    // start. A server that is busy starting (compiling, say) can have the
    // request waiting at its door: giving up on that one and asking again
    // would have it answer both once it is up.
    let started = Instant::now();
    while let Err(error) = {
        let mut stream = connect(&address, protocol, 0);
        if let Some(stream) = &stream.get_ref().0 {
            let _ = stream.set_read_timeout(STARTUP.checked_sub(started.elapsed()));
        }
        request(&mut stream, protocol, 0, false)
    } {
        if started.elapsed() > STARTUP {
            eprintln!("loadgen: the server at {address} never answered: {error}");
            exit(1);
        }
        thread::sleep(Duration::from_millis(100));
    }
    eprintln!(
        "loadgen: the server answered after {} ms",
        started.elapsed().as_millis()
    );

    thread::sleep(Duration::from_millis(pause));

    let started = Instant::now();
    let workers: Vec<_> = (0..connections)
        .map(|worker| {
            let address = address.clone();
            // The requests that do not divide evenly go to the first workers.
            let share = requests / connections + usize::from(worker < requests % connections);
            thread::spawn(move || {
                let mut times = Vec::with_capacity(share);
                let mut failures = 0;
                let mut stream = connect(&address, protocol, worker);
                for _ in 0..share {
                    let sent = Instant::now();
                    match request(&mut stream, protocol, worker, false) {
                        Ok(()) => times.push(sent.elapsed()),
                        Err(_) => {
                            failures += 1;
                            stream = connect(&address, protocol, worker);
                        }
                    }
                }
                (times, failures)
            })
        })
        .collect();
    let mut times = Vec::new();
    let mut failures = 0;
    for worker in workers {
        let (worker_times, worker_failures) = worker.join().unwrap();
        times.extend(worker_times);
        failures += worker_failures;
    }
    let elapsed = started.elapsed();

    times.sort();
    let at = |fraction: f64| {
        times
            .get(((times.len() as f64 * fraction) as usize).min(times.len().saturating_sub(1)))
            .map_or(0, |time| time.as_micros())
    };
    println!(
        "loadgen: {} answered and {} failed in {} ms over {} connections: {:.0} requests/s, \
         median {} us, 99th percentile {} us",
        times.len(),
        failures,
        elapsed.as_millis(),
        connections,
        times.len() as f64 / elapsed.as_secs_f64(),
        at(0.5),
        at(0.99),
    );

    if quit {
        // The server may be gone before it has answered this one.
        let _ = request(&mut connect(&address, protocol, 0), protocol, 0, true);
    }
    exit(if failures == 0 { 0 } else { 1 });
}

/// What the server speaks.
#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    Http,
    Nats,
}

/// The payload of the messages sent to a NATS server.
const MESSAGE: &str = "hello from loadgen";

/// A connection to the server, or one that fails on first use if the server
/// cannot be reached. To a NATS server, connection number `worker` also
/// subscribes to the subject it will publish to.
fn connect(address: &str, protocol: Protocol, worker: usize) -> BufReader<MaybeStream> {
    let stream = TcpStream::connect(address).ok();
    if let Some(stream) = &stream {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    }
    let mut stream = BufReader::new(MaybeStream(stream));
    if protocol == Protocol::Nats && greet(&mut stream, worker).is_err() {
        return BufReader::new(MaybeStream(None));
    }
    stream
}

fn failure(text: &str) -> std::io::Error {
    std::io::Error::other(text.to_string())
}

/// Reads the next line a NATS server sends that is not housekeeping.
fn line(stream: &mut BufReader<MaybeStream>) -> std::io::Result<String> {
    loop {
        let mut line = String::new();
        if stream.read_line(&mut line)? == 0 {
            return Err(failure("the server closed the connection"));
        }
        if line.starts_with("PING") {
            // The server checks now and then that its clients are there.
            stream.get_mut().write_all(b"PONG\r\n")?;
        } else if line.starts_with("-ERR") {
            return Err(failure(line.trim_end()));
        } else if !line.starts_with("INFO") && !line.starts_with("+OK") {
            return Ok(line);
        }
    }
}

/// Opens the conversation with a NATS server: says who this is, subscribes
/// to this connection's subject, and waits until the server has taken that
/// in.
fn greet(stream: &mut BufReader<MaybeStream>, worker: usize) -> std::io::Result<()> {
    let greeting = format!("CONNECT {{\"verbose\":false}}\r\nSUB loadgen.{worker} 1\r\nPING\r\n");
    stream.get_mut().write_all(greeting.as_bytes())?;
    match line(stream)?.trim_end() {
        "PONG" => Ok(()),
        other => Err(failure(other)),
    }
}

/// Sends one request on the connection and reads the whole answer. With
/// `quit`, the request is for the server to exit.
fn request(
    stream: &mut BufReader<MaybeStream>,
    protocol: Protocol,
    worker: usize,
    quit: bool,
) -> std::io::Result<()> {
    match protocol {
        Protocol::Http => get(stream, if quit { "/quit" } else { "/" }),
        Protocol::Nats if quit => {
            stream
                .get_mut()
                .write_all(b"PUB chelate.quit 0\r\n\r\nPING\r\n")?;
            line(stream).map(drop)
        }
        Protocol::Nats => {
            let publish = format!("PUB loadgen.{worker} {}\r\n{MESSAGE}\r\n", MESSAGE.len());
            stream.get_mut().write_all(publish.as_bytes())?;
            let expected = format!("MSG loadgen.{worker} 1 {}", MESSAGE.len());
            if line(stream)?.trim_end() != expected {
                return Err(failure("the message did not come back"));
            }
            let mut payload = vec![0; MESSAGE.len() + 2];
            stream.read_exact(&mut payload)?;
            if &payload[..MESSAGE.len()] != MESSAGE.as_bytes() {
                return Err(failure("the message came back changed"));
            }
            Ok(())
        }
    }
}

/// Sends one HTTP request on the connection and reads the whole answer.
fn get(stream: &mut BufReader<MaybeStream>, path: &str) -> std::io::Result<()> {
    let error = failure;
    write!(
        stream.get_mut(),
        "GET {path} HTTP/1.1\r\nHost: guest\r\n\r\n"
    )?;

    let mut line = String::new();
    stream.read_line(&mut line)?;
    if !line.starts_with("HTTP/1.1 200") {
        return Err(error("the answer was not 200"));
    }
    let mut length = 0;
    loop {
        line.clear();
        if stream.read_line(&mut line)? == 0 {
            return Err(error("the answer was cut short"));
        }
        let header = line.trim_end().to_ascii_lowercase();
        if header.is_empty() {
            break;
        }
        if let Some(value) = header.strip_prefix("content-length:") {
            length = value.trim().parse().map_err(|_| error("bad length"))?;
        }
    }
    let mut body = vec![0; length];
    stream.read_exact(&mut body)
}

/// So that a connection that could not be made reads as one that fails.
struct MaybeStream(Option<TcpStream>);

impl Read for MaybeStream {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Some(stream) => stream.read(buffer),
            None => Err(std::io::Error::other("not connected")),
        }
    }
}

/// Sends back whatever arrives at `address`, for good.
fn echo(address: &str) -> ! {
    let fail = |error: std::io::Error| -> ! {
        eprintln!("loadgen: cannot echo at {address}: {error}");
        exit(1);
    };
    let listener = TcpListener::bind(address).unwrap_or_else(|error| fail(error));
    let datagrams = UdpSocket::bind(address).unwrap_or_else(|error| fail(error));
    println!("loadgen: echoing at {address}");
    thread::spawn(move || {
        let mut datagram = [0; 65536];
        while let Ok((length, from)) = datagrams.recv_from(&mut datagram) {
            let _ = datagrams.send_to(&datagram[..length], from);
        }
    });
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else { continue };
        thread::spawn(move || {
            let mut bytes = [0; 65536];
            while let Ok(length) = stream.read(&mut bytes) {
                if length == 0 || stream.write_all(&bytes[..length]).is_err() {
                    break;
                }
            }
        });
    }
    exit(1);
}

impl Write for MaybeStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match &mut self.0 {
            Some(stream) => stream.write(bytes),
            None => Err(std::io::Error::other("not connected")),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
