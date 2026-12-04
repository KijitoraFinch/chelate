//! What the command line asks for, and what that makes the kernel's command
//! line (see `kernel/src/config.rs` for the latter's words).

use crate::vmm::Kind;
use std::path::{Path, PathBuf};

const HELP: &str = "\
Runs one WebAssembly program in a VM of its own, on the chelate kernel.

  chelate run [options] <program.wasm> [arguments...]

The program is a WASI preview 1 module or a preview 2 command component. Its
stdin, stdout, stderr and exit status are this command's.

What the program is given:
  --env <NAME>=<value>     an environment variable; repeat for more
  --files <directory>      its files: what it sees as /. A copy: nothing it
                           writes reaches the directory. A ustar archive
                           works in place of a directory
  --memory <MiB>           the VM's RAM (256). Compiling the program inside
                           the VM takes most of what a large one needs
  --listen <port>          a listening TCP socket, for a preview 1 program,
                           which cannot make one: descriptor 4; repeat for
                           5, 6, ...

The network (there is none unless asked for):
  --net user               QEMU's own: the program reaches out through this
                           machine, and names are looked up for it
  --publish <port>         with `--net user`: connections to this port of
                           this machine reach the same port of the VM;
                           repeat for more
  --net tap:<device>,<address>/<bits>[,<gateway>]
                           Firecracker: the VM is at <address> on an existing
                           tap device. There is no DHCP
  --dns <address>          a name server; repeat for more

The VM:
  --kernel <file>          the kernel image (else $CHELATE_KERNEL, else
                           chelate-kernel-<arch>.bin or .elf next to this
                           program)
  --vmm qemu|firecracker   Firecracker where it and KVM are found, else QEMU
  --vmm-path <file>        the VMM's program, if not the one on PATH
  --vmm-arg <argument>     one more argument for the VMM; repeat for more
  --accel <name>           QEMU's accelerator (hvf, kvm or tcg, by what this
                           machine can do)
  --pci                    x86-64: devices on a PCI bus, not at addresses of
                           their own

Diagnostics:
  --verbose                the kernel says what it finds and does, and what
                           the run cost
  --serial stderr|stdout|<file>
                           where what the kernel says goes (stderr). Without
                           --verbose it says nothing unless in trouble
  --cmdline <words>        more words for the kernel command line, as given

Exits with the program's exit status, or:
  134  the program trapped
  126  the program could not be started (see its stderr)
  125  the kernel, the VMM or this command could not go on";

#[derive(Clone)]
pub enum Serial {
    Stderr,
    Stdout,
    File(PathBuf),
}

pub enum Network {
    /// QEMU's user-mode network.
    User,
    Tap {
        device: String,
        /// `<address>/<bits>[,<gateway>]`, as the kernel takes it.
        place: String,
    },
}

pub struct Options {
    pub program: PathBuf,
    pub arguments: Vec<String>,
    pub environment: Vec<String>,
    pub files: Option<PathBuf>,
    pub memory: u32,
    pub listen: Vec<u16>,
    pub network: Option<Network>,
    pub publish: Vec<u16>,
    pub dns: Vec<String>,
    pub kernel: Option<PathBuf>,
    pub vmm: Option<Kind>,
    pub vmm_path: Option<PathBuf>,
    pub vmm_arguments: Vec<String>,
    pub accelerator: Option<String>,
    pub pci: bool,
    pub verbose: bool,
    pub serial: Serial,
    pub command_line: Vec<String>,
}

/// `Ok(None)` when all that was asked for has been printed.
pub fn parse(mut arguments: impl Iterator<Item = String>) -> Result<Option<Options>, String> {
    match arguments.next().as_deref() {
        Some("run") => {}
        Some("--help" | "-h" | "help") => {
            println!("{HELP}");
            return Ok(None);
        }
        Some("--version" | "-V") => {
            println!("chelate {}", env!("CARGO_PKG_VERSION"));
            return Ok(None);
        }
        Some(other) => return Err(format!("unknown command: {other}")),
        None => return Err("nothing to do".into()),
    }

    let mut options = Options {
        program: PathBuf::new(),
        arguments: Vec::new(),
        environment: Vec::new(),
        files: None,
        memory: 256,
        listen: Vec::new(),
        network: None,
        publish: Vec::new(),
        dns: Vec::new(),
        kernel: None,
        vmm: None,
        vmm_path: None,
        vmm_arguments: Vec::new(),
        accelerator: None,
        pci: false,
        verbose: false,
        serial: Serial::Stderr,
        command_line: Vec::new(),
    };
    let mut program = None;
    while let Some(argument) = arguments.next() {
        if !argument.starts_with("--") {
            program = Some(argument);
            break;
        }
        // `--name=value` and `--name value` are the same.
        let (name, mut inline) = match argument.split_once('=') {
            Some((name, value)) => (name.to_string(), Some(value.to_string())),
            None => (argument.clone(), None),
        };
        let mut value = || {
            inline
                .take()
                .or_else(|| arguments.next())
                .ok_or_else(|| format!("{name} needs a value"))
        };
        match name.as_str() {
            "--help" => {
                println!("{HELP}");
                return Ok(None);
            }
            "--" => {
                program = arguments.next();
                break;
            }
            "--env" => {
                let variable = value()?;
                if !variable.contains('=') {
                    return Err(format!("--env {variable}: not <NAME>=<value>"));
                }
                options.environment.push(variable);
            }
            "--files" => options.files = Some(value()?.into()),
            "--memory" => options.memory = number(&name, &value()?)?,
            "--listen" => options.listen.push(number(&name, &value()?)?),
            "--publish" => options.publish.push(number(&name, &value()?)?),
            "--dns" => options.dns.push(value()?),
            "--net" => options.network = Some(network(&value()?)?),
            "--kernel" => options.kernel = Some(value()?.into()),
            "--vmm" => {
                options.vmm = Some(match value()?.as_str() {
                    "qemu" => Kind::Qemu,
                    "firecracker" => Kind::Firecracker,
                    other => return Err(format!("--vmm {other}: not qemu or firecracker")),
                })
            }
            "--vmm-path" => options.vmm_path = Some(value()?.into()),
            "--vmm-arg" => options.vmm_arguments.push(value()?),
            "--accel" => options.accelerator = Some(value()?),
            "--pci" => options.pci = true,
            "--verbose" => options.verbose = true,
            "--serial" => {
                options.serial = match value()?.as_str() {
                    "stderr" => Serial::Stderr,
                    "stdout" => Serial::Stdout,
                    file => Serial::File(file.into()),
                }
            }
            "--cmdline" => options.command_line.push(value()?),
            _ => return Err(format!("unknown option: {name}")),
        }
    }
    options.program = program.ok_or("no program to run")?.into();
    options.arguments = arguments.collect();
    if !options.publish.is_empty() && !matches!(options.network, Some(Network::User)) {
        return Err("--publish needs --net user".into());
    }
    Ok(Some(options))
}

fn number<T: std::str::FromStr>(name: &str, text: &str) -> Result<T, String> {
    text.parse()
        .map_err(|_| format!("{name} {text}: not a number it can be"))
}

fn network(text: &str) -> Result<Network, String> {
    if text == "user" {
        return Ok(Network::User);
    }
    text.strip_prefix("tap:")
        .and_then(|rest| rest.split_once(','))
        .filter(|(device, place)| !device.is_empty() && place.contains('/'))
        .map(|(device, place)| Network::Tap {
            device: device.into(),
            place: place.into(),
        })
        .ok_or_else(|| {
            format!("--net {text}: not `user` or tap:<device>,<address>/<bits>[,<gateway>]")
        })
}

/// The kernel image: what was named, or the one that lies next to this
/// program for the architecture of this machine.
pub fn kernel(options: &Options) -> Result<PathBuf, String> {
    if let Some(kernel) = &options.kernel {
        return Ok(kernel.clone());
    }
    if let Some(kernel) = std::env::var_os("CHELATE_KERNEL") {
        return Ok(kernel.into());
    }
    let beside = std::env::current_exe()
        .ok()
        .and_then(|program| Some(program.parent()?.to_path_buf()));
    let names = [
        format!("chelate-kernel-{}.bin", std::env::consts::ARCH),
        format!("chelate-kernel-{}.elf", std::env::consts::ARCH),
    ];
    beside
        .iter()
        .flat_map(|directory| names.iter().map(|name| directory.join(name)))
        .find(|kernel| kernel.exists())
        .ok_or_else(|| "no kernel image: name one with --kernel or $CHELATE_KERNEL".into())
}

/// The VMM: what was named, or Firecracker where it can run, or QEMU.
pub fn vmm(options: &Options) -> Kind {
    options.vmm.unwrap_or_else(|| {
        let firecracker = Path::new("/dev/kvm").exists()
            && std::env::var_os("PATH").is_some_and(|path| {
                std::env::split_paths(&path).any(|directory| directory.join("firecracker").exists())
            });
        if firecracker {
            Kind::Firecracker
        } else {
            Kind::Qemu
        }
    })
}

/// QEMU's user-mode network, as the VM sees it: its own address, the way
/// out (which is also this machine), and who answers questions about names.
pub const USER_NETWORK: &str = "10.0.2.15/24,10.0.2.2";
const USER_NAME_SERVER: &str = "10.0.2.3";

/// The words for the kernel that carry what the program is given.
pub fn command_line(options: &Options) -> Result<String, String> {
    let mut words = Vec::new();
    if options.verbose {
        words.push("chelate.verbose".to_string());
    }
    for argument in &options.arguments {
        words.push(word("chelate.arg=", argument)?);
    }
    for variable in &options.environment {
        words.push(word("chelate.env.", variable)?);
    }
    match &options.network {
        Some(Network::User) => {
            words.push(format!("chelate.net={USER_NETWORK}"));
            words.push(format!("chelate.dns={USER_NAME_SERVER}"));
        }
        Some(Network::Tap { place, .. }) => words.push(word("chelate.net=", place)?),
        None => {}
    }
    for server in &options.dns {
        words.push(word("chelate.dns=", server)?);
    }
    for port in &options.listen {
        words.push(format!("chelate.listen={port}"));
    }
    words.extend(options.command_line.iter().cloned());
    Ok(words.join(" "))
}

/// One word of the kernel command line. The kernel splits the line at
/// spaces except inside double quotes, and has no way to write a double
/// quote itself.
fn word(key: &str, value: &str) -> Result<String, String> {
    if value.contains('"') || value.chars().any(char::is_control) {
        return Err(format!(
            "{value:?} cannot be passed to the program: \
             a double quote or a control character does not survive the kernel command line"
        ));
    }
    Ok(if value.is_empty() || value.contains(' ') {
        // The key may hold the start of the value (an environment variable's
        // name), so the quotes go around all of it.
        format!("\"{key}{value}\"")
    } else {
        format!("{key}{value}")
    })
}
