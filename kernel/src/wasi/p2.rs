//! WASI preview 2: the `wasi:cli/command` world, for guests that are
//! components.
//!
//! As with preview 1, this is calling convention only: resource handles,
//! the interfaces' types, and error codes. What the calls do lives in
//! `crate::resource`.
//!
//! Nothing here is asynchronous. A call that has to wait (`poll`, the
//! `blocking-` stream calls) says what for and goes to `crate::event::wait`,
//! as preview 1's do.

mod cli;
mod clocks;
mod filesystem;
mod io;
mod random;
mod sockets;

use crate::config::Config;
use crate::host::Stdio;
use crate::resource::fs::Filesystem;
use crate::resource::random::Random;
use crate::resource::stream::{FromHost, InputStream, LineBuffered, OutputStream};
use crate::runtime::Failure;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::{Deref, DerefMut};
use spin::Mutex;
use wasmtime::component::{Component, HasData, Linker, ResourceTable};
use wasmtime::{Engine, Result, Store, format_err};

wasmtime::component::bindgen!({
    path: "../wasmtime/crates/wasi/src/p2/wit",
    world: "wasi:cli/command",
    imports: { default: trappable },
    with: {
        "wasi:io/error.error": io::Failure,
        "wasi:io/poll.pollable": io::Pollable,
        "wasi:io/streams.input-stream": io::Input,
        "wasi:io/streams.output-stream": io::Output,
        "wasi:filesystem/types.descriptor": filesystem::Descriptor,
        "wasi:filesystem/types.directory-entry-stream": filesystem::Listing,
        "wasi:sockets/network.network": sockets::Network,
        "wasi:sockets/tcp.tcp-socket": sockets::TcpSocket,
        "wasi:sockets/udp.udp-socket": sockets::UdpSocket,
        "wasi:sockets/udp.incoming-datagram-stream": sockets::Incoming,
        "wasi:sockets/udp.outgoing-datagram-stream": sockets::Outgoing,
        "wasi:sockets/ip-name-lookup.resolve-address-stream": sockets::Resolving,
    },
});

/// Per-instance state, owned by the `Store`.
pub struct Ctx {
    /// Command-line arguments, the program's name first.
    args: Vec<String>,
    /// Environment variables, as names and values.
    env: Vec<(String, String)>,
    /// Set once the guest asks to exit.
    exit_code: Option<u32>,
    /// How many WASI functions the guest has called.
    calls: u64,
    random: Random,
    /// What the guest's resource handles refer to.
    table: ResourceTable,
    stdin: Arc<Mutex<dyn InputStream>>,
    stdout: Arc<Mutex<LineBuffered>>,
    stderr: Arc<Mutex<LineBuffered>>,
    /// The tree the guest sees as its root directory.
    files: Filesystem,
    /// How many files and directories the guest has open.
    open_files: usize,
}

impl Ctx {
    /// `files` is the tree the guest sees as its root directory.
    pub fn new(stdio: Stdio, files: &Filesystem, config: Config) -> Self {
        let env = config
            .env
            .iter()
            .map(|variable| match variable.split_once('=') {
                Some((name, value)) => (name.into(), value.into()),
                None => (variable.clone(), String::new()),
            })
            .collect();
        Self {
            args: config.args,
            env,
            exit_code: None,
            calls: 0,
            random: Random::new(),
            table: ResourceTable::new(),
            stdin: Arc::new(Mutex::new(FromHost(stdio.stdin))),
            stdout: Arc::new(Mutex::new(LineBuffered::new(stdio.stdout))),
            stderr: Arc::new(Mutex::new(LineBuffered::new(stdio.stderr))),
            files: files.clone(),
            open_files: 0,
        }
    }

    /// Sends what the guest has written to its standard streams on its way,
    /// whole lines or not. Called before anything waits: what is held back
    /// may be the question the wait is for the answer to.
    fn release_output(&mut self) {
        // Nowhere to report a failure to.
        let _ = self.stdout.lock().flush();
        let _ = self.stderr.lock().flush();
    }
}

impl super::Guest for Ctx {
    fn exit_code(&self) -> Option<u32> {
        self.exit_code
    }

    fn calls(&self) -> u64 {
        self.calls
    }

    fn report(&mut self, message: &str) -> bool {
        let mut stderr = self.stderr.lock();
        stderr.write_all(message.as_bytes()).is_ok() && stderr.flush().is_ok()
    }

    fn flush(&mut self) {
        self.release_output();
    }
}

/// The state as one call from the guest sees it. Every call gets one, and
/// what the call sent towards the host leaves, in one trip, when it is done
/// with it.
struct Call<'a>(&'a mut Ctx);

impl Deref for Call<'_> {
    type Target = Ctx;

    fn deref(&self) -> &Ctx {
        self.0
    }
}

impl DerefMut for Call<'_> {
    fn deref_mut(&mut self) -> &mut Ctx {
        self.0
    }
}

impl Drop for Call<'_> {
    fn drop(&mut self) {
        crate::event::service();
    }
}

/// Tells the generated bindings what a call is handed.
struct Calls;

impl HasData for Calls {
    type Data<'a> = Call<'a>;
}

fn call(ctx: &mut Ctx) -> Call<'_> {
    ctx.calls += 1;
    Call(ctx)
}

/// Instantiates `component` as a command and runs it to the end.
pub fn run(engine: &Engine, component: &Component, store: &mut Store<Ctx>) -> Result<(), Failure> {
    let linker = linker(engine).map_err(Failure::CannotStart)?;
    // Instantiating runs the start functions of the modules inside.
    let command = Command::instantiate(&mut *store, component, &linker).map_err(|error| {
        if store.data().exit_code.is_some() || error.is::<wasmtime::Trap>() {
            Failure::Stopped(error)
        } else {
            Failure::CannotStart(error)
        }
    })?;
    match command.wasi_cli_run().call_run(&mut *store) {
        Ok(Ok(())) => Ok(()),
        Ok(Err(())) => {
            // As a process that ends by returning failure from `main` would.
            store.data_mut().exit_code.get_or_insert(1);
            Err(Failure::Stopped(format_err!(
                "the guest's `run` reported failure"
            )))
        }
        Err(error) => Err(Failure::Stopped(error)),
    }
}

/// Everything a command may import.
fn linker(engine: &Engine) -> Result<Linker<Ctx>> {
    let mut linker = Linker::new(engine);
    wasi::cli::environment::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::exit::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::stdin::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::stdout::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::stderr::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::terminal_input::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::terminal_output::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::terminal_stdin::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::terminal_stdout::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::cli::terminal_stderr::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::io::error::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::io::poll::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::io::streams::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::clocks::monotonic_clock::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::clocks::wall_clock::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::random::random::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::random::insecure::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::random::insecure_seed::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::filesystem::types::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::filesystem::preopens::add_to_linker::<_, Calls>(&mut linker, call)?;
    // The options are for parts of the interfaces that are not settled yet;
    // none of those is offered.
    wasi::sockets::network::add_to_linker::<_, Calls>(&mut linker, &Default::default(), call)?;
    wasi::sockets::instance_network::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::sockets::tcp::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::sockets::tcp_create_socket::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::sockets::udp::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::sockets::udp_create_socket::add_to_linker::<_, Calls>(&mut linker, call)?;
    wasi::sockets::ip_name_lookup::add_to_linker::<_, Calls>(&mut linker, call)?;
    Ok(linker)
}
