//! WASI, implemented inside the guest.
//!
//! Every function a guest program imports from here is an ordinary function
//! call from compiled WebAssembly: none of them leaves the VM by itself. The
//! work is done by `crate::resource`; each WASI version is a skin over it.

pub mod p1;
pub mod p2;

use crate::config::Config;
use crate::host::Stdio;
use crate::resource::fs::Filesystem;
use crate::resource::random::Random;
use crate::resource::tcp::Listener;
use alloc::string::String;
use alloc::vec::Vec;

/// What running a guest needs of its state, whichever WASI version the
/// guest speaks.
pub trait Guest {
    /// What the guest asked to exit with, once it has.
    fn exit_code(&self) -> Option<u32>;

    /// How many WASI functions the guest has called.
    fn calls(&self) -> u64;

    /// Writes a message from the kernel on the guest's standard error, where
    /// whoever ran the program will look. Returns false if that cannot be
    /// written to.
    fn report(&mut self, message: &str) -> bool;

    /// Pushes out everything the guest has written. Call when it is done.
    fn flush(&mut self);
}

/// Per-instance state for a preview 1 guest, owned by the `Store`.
pub struct Ctx {
    /// Command-line arguments, the program's name first.
    pub args: Vec<String>,
    /// Environment variables, each as `NAME=value`.
    pub env: Vec<String>,
    /// Set once the guest asks to exit.
    pub exit_code: Option<u32>,
    /// How many WASI functions the guest has called.
    pub calls: u64,
    random: Random,
    descriptors: p1::Descriptors,
}

impl Ctx {
    /// `files` is the tree the guest sees as its root directory.
    pub fn new(stdio: Stdio, files: &Filesystem, config: Config) -> Self {
        let listeners = listeners(&config.listen);
        Self {
            args: config.args,
            env: config.env,
            exit_code: None,
            calls: 0,
            random: Random::new(),
            descriptors: p1::Descriptors::new(stdio, files, listeners),
        }
    }
}

impl Guest for Ctx {
    fn exit_code(&self) -> Option<u32> {
        self.exit_code
    }

    fn calls(&self) -> u64 {
        self.calls
    }

    fn report(&mut self, message: &str) -> bool {
        self.descriptors.report(message)
    }

    fn flush(&mut self) {
        self.descriptors.flush();
    }
}

/// Starts listening on each of `ports`. One that cannot be listened on is
/// reported and left out, which moves the ones after it down a descriptor.
fn listeners(ports: &[u16]) -> Vec<Listener> {
    let mut listeners = Vec::new();
    for &port in ports {
        match Listener::bind(port) {
            Ok(listener) => listeners.push(listener),
            Err(error) => println!("cannot listen on port {port}: {error:?}"),
        }
    }
    listeners
}
