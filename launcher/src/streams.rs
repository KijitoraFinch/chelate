//! The program's four streams, between the VMM and this process.
//!
//! The kernel has four numbered streams with the host: 0 is the program's
//! stdin, 1 its stdout, 2 its stderr, and on 3 the kernel writes the exit
//! status as a decimal number. Either VMM brings stream N here as a
//! connection to the Unix socket `<path>_N`:
//!
//! - Firecracker connects when the kernel opens port N of the VM's vsock
//!   device, whose `uds_path` is `<path>`.
//! - QEMU connects when it starts, for a virtio console that the kernel
//!   knows as number N.

use crate::vmm::Kind;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub struct Streams {
    vmm_exited: Arc<AtomicBool>,
    outputs: Vec<JoinHandle<()>>,
    status: Arc<Mutex<Vec<u8>>>,
}

impl Streams {
    /// Starts listening for the four streams at `<path>_0` to `<path>_3`.
    pub fn listen(path: &Path, vmm: Kind) -> Result<Self, String> {
        let vmm_exited = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(Vec::new()));

        let mut outputs = Vec::new();
        for (port, mut output) in [
            (1, Box::new(io::stdout()) as Box<dyn Write + Send>),
            (2, Box::new(io::stderr())),
            (3, Box::new(Collect(status.clone()))),
        ] {
            let (listener, socket) = listen(path, port)?;
            let vmm_exited = vmm_exited.clone();
            outputs.push(thread::spawn(move || {
                // An output that is not being read holds this up, and with
                // it the VMM, the kernel and in the end the program: nothing
                // the program writes is dropped on the way.
                if let Some(mut stream) = accept(listener, &vmm_exited) {
                    let _ = copy(&mut stream, &mut output);
                }
                let _ = std::fs::remove_file(&socket);
            }));
        }

        // The other way, for stdin. Nobody waits for this thread: it may sit
        // in a read of a terminal for good.
        let (listener, socket) = listen(path, 0)?;
        let exited = vmm_exited.clone();
        thread::spawn(move || {
            if let Some(mut stream) = accept(listener, &exited) {
                let _ = copy(&mut io::stdin().lock(), &mut stream);
                match vmm {
                    // Dropping the stream at the end of the input is what
                    // tells the program that it has ended.
                    Kind::Firecracker => drop(stream),
                    // QEMU would take the connection going away as leave to
                    // drop what the program has not read yet. Told only
                    // that no more is coming, it passes on what there is
                    // first.
                    Kind::Qemu => {
                        let _ = stream.shutdown(Shutdown::Write);
                        while !exited.load(Ordering::Relaxed) {
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            }
            let _ = std::fs::remove_file(&socket);
        });

        Ok(Self {
            vmm_exited,
            outputs,
            status,
        })
    }

    /// Called once the VMM has exited: waits for what the program wrote to
    /// have been passed on, and gives the exit status the kernel reported,
    /// if it did.
    pub fn finish(self) -> Option<u8> {
        self.vmm_exited.store(true, Ordering::Relaxed);
        for output in self.outputs {
            let _ = output.join();
        }
        let status = self.status.lock().unwrap();
        std::str::from_utf8(&status).ok()?.trim().parse().ok()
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

fn listen(path: &Path, port: u32) -> Result<(UnixListener, PathBuf), String> {
    let mut socket = path.as_os_str().to_owned();
    socket.push(format!("_{port}"));
    let socket = PathBuf::from(socket);
    let _ = std::fs::remove_file(&socket);
    UnixListener::bind(&socket)
        .map(|listener| (listener, socket.clone()))
        .map_err(|error| format!("cannot listen on {}: {error}", socket.display()))
}

/// Accepts one connection. Gives up waiting for it once the VMM has exited:
/// the stream was never opened.
fn accept(listener: UnixListener, vmm_exited: &AtomicBool) -> Option<UnixStream> {
    listener.set_nonblocking(true).ok()?;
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
    stream.set_nonblocking(false).ok()?;
    Some(stream)
}

const PIECE: usize = 64 * 1024;

/// Copies `input` to `output` until the input ends or either fails.
pub fn copy(input: &mut dyn Read, output: &mut dyn Write) -> io::Result<()> {
    let mut buffer = vec![0u8; PIECE];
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
