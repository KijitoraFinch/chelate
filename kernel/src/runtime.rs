//! Running a guest program.

use crate::host;
use crate::resource::fs::Filesystem;
use crate::wasi::{self, Ctx, Guest, p2};
use wasmtime::component::Component;
use wasmtime::{Config, Engine, Linker, Module, Result, Store};

fn config() -> Config {
    let mut config = Config::new();
    // SAFETY: `host_feature` reports what the CPU really has.
    unsafe { config.detect_host_feature(crate::arch::host_feature) };

    // wasmtime is built without `std`, so it does not probe the CPU itself
    // and compiles for the oldest x86-64. Enable what this CPU has.
    #[cfg(target_arch = "x86_64")]
    {
        const REQUIRED: [(&str, &str); 4] = [
            ("has_sse3", "sse3"),
            ("has_ssse3", "ssse3"),
            ("has_sse41", "sse4.1"),
            ("has_sse42", "sse4.2"),
        ];
        const OPTIONAL: [(&str, &str); 4] = [
            ("has_popcnt", "popcnt"),
            ("has_bmi1", "bmi1"),
            ("has_bmi2", "bmi2"),
            ("has_lzcnt", "lzcnt"),
        ];
        // SAFETY: optional flags are enabled only when the CPU has the
        // feature. Required ones are enabled regardless, and `Engine::new`
        // fails if the CPU lacks one.
        unsafe {
            for (flag, _) in REQUIRED {
                config.cranelift_flag_enable(flag);
            }
            for (flag, feature) in OPTIONAL {
                if crate::arch::host_feature(feature) == Some(true) {
                    config.cranelift_flag_enable(flag);
                }
            }
        }
        // The kernel is built without SSE, so its functions take floats in
        // integer registers while compiled code passes them in SSE registers.
        // The two only exchange floats in calls to wasmtime's helpers for
        // operations the CPU lacks, and with SSE4.1 required there are none.
        // SAFETY: as above.
        unsafe { config.x86_float_abi_ok(true) };
    }

    config
}

/// Exit status for a guest program that trapped, as a shell reports a
/// process killed by SIGABRT.
const STATUS_TRAPPED: u32 = 134;
/// Exit status when there was no program that could be started: nothing on
/// the disk that is one, or one that asks for what this kernel or this VM
/// does not have. As a shell reports a file it cannot execute.
const STATUS_CANNOT_RUN: u32 = 126;

/// A guest program, compiled.
enum Program {
    /// A core module, which speaks WASI preview 1.
    Module(Module),
    /// A component, which speaks preview 2.
    Component(Component),
}

/// Loads the guest program from the block device and runs it as a WASI
/// command. Returns its exit status.
///
/// Whatever goes wrong is reported on the guest's standard error, which is
/// where whoever launched the VM will look.
pub fn run(mut stdio: host::Stdio, config: crate::config::Config) -> u32 {
    let (engine, program) = match load() {
        Ok(loaded) => loaded,
        Err(error) => {
            let message = alloc::format!("chelate: cannot load the guest program: {error:?}\n");
            log!("{}", message.trim_end());
            if stdio.stderr.send(message.as_bytes()).is_err() {
                print!("{message}");
            }
            return STATUS_CANNOT_RUN;
        }
    };

    let files = Filesystem::lazy(host::files);
    match program {
        Program::Module(module) => {
            let mut store = Store::new(&engine, Ctx::new(stdio, &files, config));
            let result = start(&engine, &module, &mut store);
            finish(result, store.data_mut())
        }
        Program::Component(component) => {
            let mut store = Store::new(&engine, p2::Ctx::new(stdio, &files, config));
            let result = p2::run(&engine, &component, &mut store);
            finish(result, store.data_mut())
        }
    }
}

/// How a guest program's run ended, other than well.
pub enum Failure {
    /// It never ran: it could not be put together from what it asks for.
    CannotStart(wasmtime::Error),
    /// It ran, and stopped: by asking to exit, or by a trap.
    Stopped(wasmtime::Error),
}

/// Turns how the guest ended into its exit status, and sees its last output
/// off.
fn finish(result: Result<(), Failure>, guest: &mut impl Guest) -> u32 {
    let (status, message) = match (result, guest.exit_code()) {
        (Ok(()), _) => (0, None),
        (Err(_), Some(code)) => (code, None),
        (Err(Failure::Stopped(error)), None) => {
            (STATUS_TRAPPED, Some(alloc::format!("Error: {error:?}\n")))
        }
        (Err(Failure::CannotStart(error)), None) => {
            let mut message =
                alloc::format!("chelate: cannot start the guest program: {error:?}\n");
            // The runtime only knows that it was refused something.
            if crate::vm::exhausted() {
                message += &alloc::format!("chelate: {}\n", crate::OutOfMemory);
            }
            (STATUS_CANNOT_RUN, Some(message))
        }
    };
    if let Some(message) = message {
        log!("{}", message.trim_end());
        if !guest.report(&message) {
            print!("{message}");
        }
    }
    guest.flush();
    log!("guest made {} WASI calls", guest.calls());
    status
}

/// A component's binary says so where a module's has its version number.
const COMPONENT_MARK: [u8; 4] = [0x0d, 0x00, 0x01, 0x00];

/// Reads the guest program from the block device and compiles it.
fn load() -> Result<(Engine, Program)> {
    let disk = host::program()
        .map_err(|error| wasmtime::format_err!("cannot read the block device: {error:?}"))?;
    let wasm = crate::loader::module(&disk).ok_or_else(|| {
        wasmtime::format_err!("the block device does not hold a WebAssembly binary")
    })?;

    let engine = Engine::new(&config())?;
    let started = crate::arch::monotonic_nanos();
    let program = if wasm.get(4..8) == Some(&COMPONENT_MARK) {
        Program::Component(Component::new(&engine, wasm)?)
    } else {
        Program::Module(Module::new(&engine, wasm)?)
    };
    let compiled = crate::arch::monotonic_nanos();
    log!(
        "  compiled {} bytes of wasm in {} ms",
        wasm.len(),
        (compiled - started) / 1_000_000
    );
    Ok((engine, program))
}

/// Whether the error is the guest program stopping itself or being stopped,
/// rather than the runtime refusing something.
fn stopped(error: &wasmtime::Error, guest: &impl Guest) -> bool {
    guest.exit_code().is_some() || error.is::<wasmtime::Trap>()
}

fn start(engine: &Engine, module: &Module, store: &mut Store<Ctx>) -> Result<(), Failure> {
    let mut linker = Linker::new(engine);
    wasi::p1::add_to_linker(&mut linker).map_err(Failure::CannotStart)?;
    // Instantiating runs the module's start function, if it has one.
    let instance = linker.instantiate(&mut *store, module).map_err(|error| {
        if stopped(&error, store.data()) {
            Failure::Stopped(error)
        } else {
            Failure::CannotStart(error)
        }
    })?;
    let start = instance
        .get_typed_func::<(), ()>(&mut *store, "_start")
        .map_err(Failure::CannotStart)?;
    start.call(&mut *store, ()).map_err(Failure::Stopped)
}
