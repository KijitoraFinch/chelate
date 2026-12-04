//! Runs one WebAssembly program in a VM of its own, on the chelate kernel.
//!
//!   chelate run [options] <program.wasm> [arguments...]
//!
//! To whoever starts it, this process is the program: the program's stdin,
//! stdout and stderr are this process's, and so is its exit status. What the
//! kernel itself has to say goes to stderr too (see `--serial`).
//!
//! Underneath, it prepares what the VM is given (the program as a disk, its
//! files as another, the kernel command line), starts the VMM, and carries
//! the four streams between the VMM and its own.
//!
//! Exits with the program's exit status. Of the kernel's own (see
//! `kernel/src/runtime.rs`), 125 is also what this exits with when it could
//! not get as far as a kernel that reports one.

mod options;
mod streams;
mod vmm;

use options::{Options, Serial};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;

/// What this exits with when there is no status from the program or the
/// kernel to exit with.
const FAILED: u8 = 125;

fn main() -> ExitCode {
    let options = match options::parse(std::env::args().skip(1)) {
        Ok(Some(options)) => options,
        Ok(None) => return ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("chelate: {error}");
            eprintln!("Try `chelate --help`.");
            return ExitCode::from(FAILED);
        }
    };
    let directory = match scratch_directory() {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("chelate: cannot make a directory to work in: {error}");
            return ExitCode::from(FAILED);
        }
    };
    let code = match run(&options, &directory) {
        Ok(code) => code,
        Err(error) => {
            eprintln!("chelate: {error}");
            FAILED
        }
    };
    let _ = fs::remove_dir_all(&directory);
    // Stopped from outside: say so the way a shell expects.
    match SIGNALLED.load(Ordering::Relaxed) {
        0 => ExitCode::from(code),
        signal => ExitCode::from(128u8.wrapping_add(signal as u8)),
    }
}

/// A directory of this run's own, for the disks, the VMM's configuration and
/// the sockets the streams travel through.
///
/// A socket's path has to fit in about a hundred bytes, which the place for
/// temporary files on some systems leaves little of.
fn scratch_directory() -> io::Result<PathBuf> {
    let name = format!("chelate-{}", std::process::id());
    let mut directory = std::env::temp_dir().join(&name);
    if directory.as_os_str().len() > 60 {
        directory = Path::new("/tmp").join(&name);
    }
    let _ = fs::remove_dir_all(&directory);
    fs::create_dir_all(&directory)?;
    Ok(directory)
}

fn run(options: &Options, directory: &Path) -> Result<u8, String> {
    let kernel = options::kernel(options)?;
    let architecture = vmm::architecture_of(&kernel)?;
    let kind = options::vmm(options);

    let prepared = vmm::Prepared {
        kernel,
        architecture,
        program: program_disk(&options.program, directory)?,
        files: match &options.files {
            Some(files) => Some(files_disk(files, directory)?),
            None => None,
        },
        command_line: options::command_line(options)?,
        sockets: directory.join("v"),
    };

    // The sockets must be there before the VMM looks for them.
    let streams = streams::Streams::listen(&prepared.sockets, kind)?;
    let mut command = match kind {
        vmm::Kind::Qemu => vmm::qemu(options, &prepared)?,
        vmm::Kind::Firecracker => vmm::firecracker(options, &prepared, directory)?,
    };
    // The VMM's stdout is the VM's serial port: the kernel's own messages.
    // It gets no stdin: the program's travels by a stream of its own.
    command.stdin(Stdio::null()).stdout(Stdio::piped());
    forward_signals();
    let mut child = command.spawn().map_err(|error| {
        format!(
            "cannot run {}: {error}",
            command.get_program().to_string_lossy()
        )
    })?;
    VMM.store(child.id() as i32, Ordering::Relaxed);

    let serial = child.stdout.take().map(|mut said| {
        let serial = options.serial.clone();
        thread::spawn(move || {
            let mut output: Box<dyn Write + Send> = match serial {
                Serial::Stderr => Box::new(io::stderr()),
                Serial::Stdout => Box::new(io::stdout()),
                Serial::File(path) => match fs::File::create(&path) {
                    Ok(file) => Box::new(file),
                    Err(error) => {
                        eprintln!("chelate: cannot write to {}: {error}", path.display());
                        Box::new(io::sink())
                    }
                },
            };
            let _ = streams::copy(&mut said, &mut output);
        })
    });
    let ended = child.wait();
    VMM.store(0, Ordering::Relaxed);
    if let Some(serial) = serial {
        let _ = serial.join();
    }
    let status = streams.finish();
    ended.map_err(|error| format!("lost track of the VMM: {error}"))?;

    match status {
        Some(code) => Ok(code),
        None => {
            if SIGNALLED.load(Ordering::Relaxed) == 0 {
                eprintln!("chelate: the VM ended without reporting an exit status");
            }
            Ok(FAILED)
        }
    }
}

/// The program as the VM's first disk: the file as it is, padded with zeros
/// to whole sectors. A file that needs no padding is used where it lies.
fn program_disk(program: &Path, directory: &Path) -> Result<PathBuf, String> {
    const SECTOR: u64 = 512;
    let describe = |error| format!("cannot read {}: {error}", program.display());
    // An empty file goes to the kernel like any other that is no program:
    // it is the kernel that says what is wrong with one.
    let size = fs::metadata(program).map_err(describe)?.len();
    if size.is_multiple_of(SECTOR) {
        return fs::canonicalize(program).map_err(describe);
    }
    let disk = directory.join("program.img");
    fs::copy(program, &disk).map_err(describe)?;
    fs::OpenOptions::new()
        .write(true)
        .open(&disk)
        .and_then(|file| file.set_len(size.next_multiple_of(SECTOR)))
        .map_err(|error| format!("cannot write {}: {error}", disk.display()))?;
    Ok(disk)
}

/// The program's files as the VM's second disk: a `ustar` archive of what it
/// sees as `/`. A directory is archived; a file is taken to be the archive.
fn files_disk(files: &Path, directory: &Path) -> Result<PathBuf, String> {
    let describe = |error| format!("cannot read {}: {error}", files.display());
    if !fs::metadata(files).map_err(describe)?.is_dir() {
        return fs::canonicalize(files).map_err(describe);
    }
    let archive = directory.join("files.tar");
    let made = Command::new("tar")
        // Keeps macOS's tar from adding files of its own for metadata.
        .env("COPYFILE_DISABLE", "1")
        .arg("--format=ustar")
        .arg("-cf")
        .arg(&archive)
        .arg("-C")
        .arg(files)
        .arg(".")
        .stdin(Stdio::null())
        .status()
        .map_err(|error| format!("cannot run tar: {error}"))?;
    if !made.success() {
        return Err(format!("tar could not archive {}", files.display()));
    }
    Ok(archive)
}

/// The VMM's process, while there is one.
static VMM: AtomicI32 = AtomicI32::new(0);
/// The signal that asked this process to stop, if one did.
static SIGNALLED: AtomicI32 = AtomicI32::new(0);

/// Has the signals that ask this process to stop end the VMM instead, after
/// which this process ends the way it does whenever the VMM is gone, tidying
/// up included. The kernel has no way to be asked to stop, and a VM holds
/// nothing that outlives it, so the VMM is simply told to go.
fn forward_signals() {
    extern "C" fn pass_on(signal: libc::c_int) {
        SIGNALLED.store(signal, Ordering::Relaxed);
        let vmm = VMM.load(Ordering::Relaxed);
        if vmm > 0 {
            // SAFETY: `kill` may be called from a signal handler.
            unsafe { libc::kill(vmm, libc::SIGKILL) };
        }
    }
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // SAFETY: the handler only touches atomics and calls `kill`.
        unsafe { libc::signal(signal, pass_on as extern "C" fn(libc::c_int) as usize) };
    }
}
