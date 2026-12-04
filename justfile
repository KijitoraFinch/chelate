# Common tasks. `just` alone lists them.
#
# The architecture is a variable, so it goes before the recipe:
#
#   just run                      boot guest/hello on aarch64 in QEMU
#   just arch=x86_64 run trap     boot guest/trap on x86-64
#   just vmm=firecracker run      boot guest/hello in Firecracker
#   just wasi=p2 run              boot guest/hello built as a component
#   just arch=x86_64 transport=pci run
#                                 boot it with its devices on a PCI bus
#   just test-all                 every combination that works

# aarch64 or x86_64.
arch := env("ARCH", "aarch64")

# qemu or firecracker. Firecracker runs inside a Linux VM in QEMU, so it works
# on machines without KVM.
vmm := env("VMM", "qemu")

# p1 or p2: which WASI version the guests are built for. p2 guests are
# components.
wasi := env("WASI", "p1")

# mmio or pci: how the VM's virtio devices are reached. pci is for x86-64.
transport := env("TRANSPORT", "mmio")

# QEMU accelerator (hvf, kvm, tcg). Empty picks hardware virtualization when
# this machine can run `arch` natively, and emulation otherwise.
accel := env("QEMU_ACCEL", "")

export ARCH := arch
export QEMU_ACCEL := accel
export TRANSPORT := transport
export VMM := vmm
export WASI := wasi

[private]
default:
    @{{ just_executable() }} --list --unsorted

# Install the Rust targets and tools the build needs (QEMU is separate).
setup:
    rustup target add aarch64-unknown-none x86_64-unknown-none wasm32-wasip1 wasm32-wasip2 \
        aarch64-unknown-linux-musl x86_64-unknown-linux-musl
    rustup component add llvm-tools

# Build the kernel.
build:
    cd kernel && cargo build --release --target {{ arch }}-unknown-none

# Boot a guest: a directory under guest/, or any .wasm file (a WASI preview 1
# module or a preview 2 command component). Exits with the guest's status.
# STDIN=<file> is what the guest reads as its stdin.
# For a guest that serves TCP: LISTEN=<port>, and LOAD='<loadgen arguments>'
# to send it requests; for one that reaches out: PEER=<port>, e.g.
#   LISTEN=8080 LOAD='--connections 8 --requests 1000 --quit' MEMORY=1024 just run gohttp
#   LISTEN=4222 LOAD='--nats --connections 8 --requests 20000 --quit' MEMORY=1024 just run nats
# (gohttp and nats need Go installed; nats fetches NATS server's source.)
# CPython comes built, with its library as the guest's files:
#   FILES=guest/python/target/root MEMORY=1024 CMDLINE='chelate.arg=/scripts/tour.py' just run python
[no-exit-message]
run guest="hello" *qemu_args:
    tools/run-{{ vmm }}.sh {{ guest }} {{ qemu_args }}

# Boot each test guest and check what comes out.
test:
    tools/test.sh

# Boot a guest in Firecracker and count the VM exits it makes.
# LISTEN, LOAD and MEMORY work as with `run`.
measure guest="hello":
    MEASURE=1 tools/run-firecracker.sh {{ guest }}

# Firecracker on x86-64 works too (`just vmm=firecracker arch=x86_64 test`),
# but where its CPU is emulated one boot in twenty fails for reasons that are
# the emulation's (see tools/run-firecracker.sh), which is too many for a
# suite of thirty. So it is not among these.

# Run `test` on every VMM, architecture and WASI version that works.
test-all:
    {{ just_executable() }} vmm=qemu arch=aarch64 wasi=p1 test
    {{ just_executable() }} vmm=qemu arch=aarch64 wasi=p2 test
    {{ just_executable() }} vmm=qemu arch=x86_64 wasi=p1 test
    {{ just_executable() }} vmm=qemu arch=x86_64 wasi=p2 test
    {{ just_executable() }} vmm=qemu arch=x86_64 transport=pci wasi=p1 test
    {{ just_executable() }} vmm=qemu arch=x86_64 transport=pci wasi=p2 test
    {{ just_executable() }} vmm=firecracker arch=aarch64 wasi=p1 test
    {{ just_executable() }} vmm=firecracker arch=aarch64 wasi=p2 test

# Check formatting and lints of everything that is ours.
lint:
    tools/lint.sh

# Build the kernel and the launcher for both architectures into dist/.
dist:
    tools/dist.sh

# Verify the wasmtime fork: no_std type-checks, std type-check, hosted smoke test.
check-fork:
    tools/check-fork.sh
