//! The two VMMs, and what each is told so that the kernel finds the devices
//! where it expects them.
//!
//! The kernel tells devices of one type apart by where they sit: by
//! ascending address, or place on the PCI bus. The first disk is the
//! program and the second its files; where the streams are virtio consoles
//! (QEMU), console N is stream N.

use crate::options::{Network, Options};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    Qemu,
    Firecracker,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Architecture {
    Aarch64,
    X86_64,
}

impl Architecture {
    fn name(self) -> &'static str {
        match self {
            Architecture::Aarch64 => "aarch64",
            Architecture::X86_64 => "x86_64",
        }
    }
}

/// What a VM is made of, ready for a VMM to be pointed at.
pub struct Prepared {
    pub kernel: PathBuf,
    pub architecture: Architecture,
    pub program: PathBuf,
    pub files: Option<PathBuf>,
    pub command_line: String,
    /// Stream N arrives at this path with `_N` appended.
    pub sockets: PathBuf,
}

/// Which architecture a kernel image is for, by the form it has: for
/// aarch64 a flat arm64 Linux `Image`, for x86-64 an ELF file.
pub fn architecture_of(kernel: &Path) -> Result<Architecture, String> {
    use std::io::Read;
    let mut head = [0u8; 64];
    fs::File::open(kernel)
        .and_then(|mut file| file.read_exact(&mut head))
        .map_err(|error| format!("cannot read the kernel image {}: {error}", kernel.display()))?;
    const ELF_X86_64: u16 = 62;
    const ELF_AARCH64: u16 = 183;
    if head.starts_with(b"\x7fELF") {
        return match u16::from_le_bytes([head[18], head[19]]) {
            ELF_X86_64 => Ok(Architecture::X86_64),
            ELF_AARCH64 => Err(format!(
                "{} is an ELF file, and aarch64 boots a flat image: \
                 make one with `llvm-objcopy -O binary`",
                kernel.display()
            )),
            _ => Err(format!("{} is for another machine", kernel.display())),
        };
    }
    if &head[56..60] == b"ARM\x64" {
        return Ok(Architecture::Aarch64);
    }
    Err(format!("{} is not a kernel image", kernel.display()))
}

/// A path as part of a QEMU option, where a comma would end it.
fn in_option(path: &Path) -> String {
    path.to_string_lossy().replace(',', ",,")
}

pub fn qemu(options: &Options, vm: &Prepared) -> Result<Command, String> {
    let architecture = vm.architecture;
    if matches!(options.network, Some(Network::Tap { .. })) {
        return Err("--net tap:... is for Firecracker; QEMU has --net user".into());
    }
    if options.pci && architecture != Architecture::X86_64 {
        return Err("--pci is for x86-64 only".into());
    }
    let program = match &options.vmm_path {
        Some(path) => path.clone(),
        None => format!("qemu-system-{}", architecture.name()).into(),
    };

    // Hardware virtualization where this machine can run the architecture
    // itself; emulation otherwise.
    let accelerator = options.accelerator.clone().unwrap_or_else(|| {
        if std::env::consts::ARCH != architecture.name() {
            "tcg"
        } else if cfg!(target_os = "macos") {
            "hvf"
        } else if Path::new("/dev/kvm").exists() {
            "kvm"
        } else {
            "tcg"
        }
        .into()
    });
    let cpu = if accelerator.starts_with("tcg") {
        "max"
    } else {
        "host"
    };
    let machine = match architecture {
        // The interrupt controller the kernel knows is version 3.
        Architecture::Aarch64 => "virt,gic-version=3",
        // An ordinary PC.
        Architecture::X86_64 if options.pci => "q35",
        // With ACPI on, QEMU describes virtio-mmio devices only in ACPI
        // tables. With it off, it puts them on the kernel command line,
        // which is what the kernel reads.
        Architecture::X86_64 => "microvm,acpi=off",
    };

    let mut command = Command::new(program);
    command
        .args(["-M", machine, "-accel", &accelerator, "-cpu", cpu])
        .args(["-m", &options.memory.to_string()])
        // None of the devices QEMU would add unasked.
        .args(["-display", "none", "-monitor", "none", "-nodefaults"])
        // The VM is over when the kernel says so, which on x86-64 is a reset.
        .arg("-no-reboot")
        .args(["-chardev", "stdio,id=serial,signal=off"])
        .args(["-serial", "chardev:serial"]);

    // A device at a memory address of its own gets the next address down,
    // so those are listed last first. On a PCI bus each is told its place.
    let bus = if options.pci { "pci" } else { "device" };
    let mut place = 0x10;
    let mut device = |command: &mut Command, kind: &str, more: &str| {
        place -= 1;
        let at = if options.pci {
            format!(",addr={place:#x}")
        } else {
            String::new()
        };
        command.args(["-device", &format!("virtio-{kind}-{bus}{more}{at}")]);
    };
    if !options.pci {
        command.args(["-global", "virtio-mmio.force-legacy=false"]);
    }

    device(&mut command, "rng", "");
    if matches!(options.network, Some(Network::User)) {
        let mut netdev = String::from("user,id=net");
        for port in &options.publish {
            netdev += &format!(",hostfwd=tcp:127.0.0.1:{port}-10.0.2.15:{port}");
        }
        command.args(["-netdev", &netdev]);
        // No boot ROM: nothing boots from the network here.
        let more = if options.pci {
            ",netdev=net,romfile="
        } else {
            ",netdev=net"
        };
        device(&mut command, "net", more);
    }
    let mut disk = |command: &mut Command, name: &str, path: &Path| {
        let drive = format!(
            "file={},format=raw,if=none,id={name},readonly=on",
            in_option(path)
        );
        command.args(["-drive", &drive]);
        device(command, "blk", &format!(",drive={name}"));
    };
    if let Some(files) = &vm.files {
        disk(&mut command, "files", files);
    }
    disk(&mut command, "program", &vm.program);
    for stream in (0..4).rev() {
        let socket = format!(
            "socket,id=stream{stream},path={}_{stream}",
            in_option(&vm.sockets)
        );
        command.args(["-chardev", &socket]);
        device(&mut command, "serial", &format!(",id=bus{stream}"));
        // A plain port, not a terminal: of those QEMU tells the kernel when
        // the input ends, and has the kernel wait when the output is not
        // taken, where a terminal's would be thrown away.
        let port = "virtserialport";
        command.args([
            "-device",
            &format!("{port},bus=bus{stream}.0,chardev=stream{stream}"),
        ]);
    }

    command.arg("-kernel").arg(&vm.kernel);
    command.args(["-append", &vm.command_line]);
    command.args(&options.vmm_arguments);
    Ok(command)
}

pub fn firecracker(options: &Options, vm: &Prepared, directory: &Path) -> Result<Command, String> {
    if matches!(options.network, Some(Network::User)) {
        return Err(
            "--net user is QEMU's; Firecracker has --net tap:<device>,<address>/<bits>".into(),
        );
    }
    let json = |text: &str| {
        let mut quoted = String::from('"');
        for character in text.chars() {
            match character {
                '"' | '\\' => {
                    quoted.push('\\');
                    quoted.push(character);
                }
                control if control.is_control() => quoted += &format!("\\u{:04x}", control as u32),
                other => quoted.push(other),
            }
        }
        quoted.push('"');
        quoted
    };
    let path = |path: &Path| json(&path.to_string_lossy());
    let drive = |name: &str, file: &Path| {
        format!(
            r#"{{ "drive_id": {}, "path_on_host": {}, "is_root_device": false, "is_read_only": true }}"#,
            json(name),
            path(file)
        )
    };

    // The disks in the order given are at ascending addresses.
    let mut drives = vec![drive("program", &vm.program)];
    if let Some(files) = &vm.files {
        drives.push(drive("files", files));
    }
    let network = match &options.network {
        Some(Network::Tap { device, place }) => {
            // A hardware address made of the VM's network address, which
            // is as unique as that is.
            let address: Vec<u8> = place
                .split(['/', ','])
                .next()
                .unwrap_or("")
                .split('.')
                .filter_map(|byte| byte.parse().ok())
                .collect();
            let [a, b, c, d] = address[..] else {
                return Err(format!("--net: {place} does not start with an address"));
            };
            format!(
                r#",
  "network-interfaces": [
    {{ "iface_id": "net", "host_dev_name": {}, "guest_mac": "06:00:{a:02x}:{b:02x}:{c:02x}:{d:02x}" }}
  ]"#,
                json(device)
            )
        }
        _ => String::new(),
    };
    // Firecracker attaches its serial port only if the command line names
    // one, and the kernel must have somewhere to say what went wrong.
    let boot_arguments = format!("console=ttyS0 {}", vm.command_line);
    let configuration = format!(
        r#"{{
  "boot-source": {{ "kernel_image_path": {kernel}, "boot_args": {boot_arguments} }},
  "drives": [
    {drives}
  ],
  "vsock": {{ "guest_cid": 3, "uds_path": {sockets} }},
  "entropy": {{}},
  "machine-config": {{ "vcpu_count": 1, "mem_size_mib": {memory} }}{network}
}}
"#,
        kernel = path(&vm.kernel),
        boot_arguments = json(&boot_arguments),
        drives = drives.join(",\n    "),
        sockets = path(&vm.sockets),
        memory = options.memory,
    );
    let file = directory.join("vm.json");
    fs::write(&file, configuration)
        .map_err(|error| format!("cannot write {}: {error}", file.display()))?;

    let program = options
        .vmm_path
        .clone()
        .unwrap_or_else(|| "firecracker".into());
    let mut command = Command::new(program);
    command
        .arg("--no-api")
        .arg("--config-file")
        .arg(&file)
        .args(["--level", "Warning"]);
    if options.pci {
        command.arg("--enable-pci");
    }
    command.args(&options.vmm_arguments);
    Ok(command)
}
