//! Carries a guest's standard streams and exit status to and from
//! Firecracker.
//!
//!   stdio-relay <uds-path> -- <command> [arguments...]
//!
//! `<uds-path>` is the `uds_path` of the VM's vsock device. When the guest
//! opens a vsock connection to the host on port N, Firecracker connects to
//! the Unix socket `<uds-path>_N`. The chelate kernel opens port 0 for the
//! guest program's stdin, port 1 for its stdout, port 2 for its stderr, and
//! port 3 to report its exit status as a decimal number.
//!
//! This program listens on those sockets, runs the command (the VMM), and
//! copies its own stdin to the first and what arrives on the next two to its
//! own stdout and stderr. The command itself gets no stdin, and its stdout
//! (for Firecracker, the VM's serial port: the kernel's own messages) comes
//! through this program too. Once the command has exited and the output
//! streams have ended, this exits with the guest's exit status, or with 125
//! if the guest never reported one.

use std::io::{self, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(path), Some(separator), Some(program)) = (args.next(), args.next(), args.next())
    else {
        eprintln!("usage: stdio-relay <uds-path> -- <command> [arguments...]");
        return ExitCode::from(2);
    };
    if separator != "--" {
        eprintln!("usage: stdio-relay <uds-path> -- <command> [arguments...]");
        return ExitCode::from(2);
    }

    // The sockets must exist before the guest connects, so listen first.
    let vmm_exited = Arc::new(AtomicBool::new(false));
    let mut relays = Vec::new();
    let status = Arc::new(Mutex::new(Vec::new()));
    for (port, output) in [
        (1, Box::new(io::stdout()) as Box<dyn Write + Send>),
        (2, Box::new(io::stderr())),
        (3, Box::new(Collect(status.clone()))),
    ] {
        let Some((listener, socket)) = listen(&path, port) else {
            return ExitCode::FAILURE;
        };
        let vmm_exited = vmm_exited.clone();
        let mut output = output;
        relays.push(thread::spawn(move || {
            if let Some(mut stream) = accept(listener, &vmm_exited) {
                let _ = copy(&mut stream, &mut output);
            }
            let _ = std::fs::remove_file(&socket);
        }));
    }
    // The other way, for stdin. Nobody waits for this thread: it may sit in
    // a read of a terminal for good.
    {
        let Some((listener, socket)) = listen(&path, 0) else {
            return ExitCode::FAILURE;
        };
        let vmm_exited = vmm_exited.clone();
        thread::spawn(move || {
            if let Some(mut stream) = accept(listener, &vmm_exited) {
                // Dropping the stream at the end of the input is what tells
                // the guest that it has ended.
                let _ = copy(&mut io::stdin().lock(), &mut stream);
            }
            let _ = std::fs::remove_file(&socket);
        });
    }

    // The VMM would read stdin too, for its serial port. And it does not get
    // this program's stdout to write to, but a pipe that is copied there:
    // Firecracker puts its stdout in non-blocking mode and drops what the
    // terminal does not take at once, which is whatever it writes while
    // this program is writing.
    let vmm = Command::new(&program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut vmm| {
            let said = vmm.stdout.take().map(|mut said| {
                thread::spawn(move || {
                    let _ = copy(&mut said, &mut io::stdout());
                })
            });
            let status = vmm.wait();
            if let Some(said) = said {
                let _ = said.join();
            }
            status
        });
    vmm_exited.store(true, Ordering::Relaxed);
    for relay in relays {
        let _ = relay.join();
    }
    if let Err(error) = &vmm {
        eprintln!("stdio-relay: cannot run {program}: {error}");
        return ExitCode::FAILURE;
    }

    let status = status.lock().unwrap();
    match std::str::from_utf8(&status)
        .ok()
        .and_then(|text| text.trim().parse::<u8>().ok())
    {
        Some(code) => ExitCode::from(code),
        None => {
            eprintln!("stdio-relay: the guest did not report an exit status");
            ExitCode::from(125)
        }
    }
}

/// Keeps what is written to it.
struct Collect(Arc<Mutex<Vec<u8>>>);

impl Write for Collect {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Listens where Firecracker connects when the guest opens `port`. Returns
/// the listener and the socket's path.
fn listen(path: &str, port: u32) -> Option<(UnixListener, String)> {
    let socket = format!("{path}_{port}");
    let _ = std::fs::remove_file(&socket);
    match UnixListener::bind(&socket) {
        Ok(listener) => Some((listener, socket)),
        Err(error) => {
            eprintln!("stdio-relay: cannot listen on {socket}: {error}");
            None
        }
    }
}

/// Accepts one connection. Gives up waiting for it once the VMM has exited:
/// the guest never opened the stream.
fn accept(listener: UnixListener, vmm_exited: &AtomicBool) -> Option<UnixStream> {
    listener.set_nonblocking(true).unwrap();
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if vmm_exited.load(Ordering::Relaxed) {
                    return None;
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return None,
        }
    };
    stream.set_nonblocking(false).unwrap();
    Some(stream)
}

/// Copies `input` to `output` until the input ends or either fails.
fn copy(input: &mut dyn Read, output: &mut dyn Write) -> io::Result<()> {
    let mut buffer = [0u8; 64 * 1024];
    loop {
        match input.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(len) => write_all(output, &buffer[..len])?,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// Writes all of `bytes`, waiting out an output that says "not now".
///
/// The outputs are inherited, and whoever else has them may have put them
/// in non-blocking mode (the VMM still shares stderr, for one). A terminal
/// that is behind then refuses writes instead of making the writer wait.
fn write_all(output: &mut dyn Write, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        match output.write(bytes) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => bytes = &bytes[written..],
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    loop {
        match output.flush() {
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(1));
            }
            other => return other,
        }
    }
}
