#!/bin/sh
# Builds the kernel and a guest program, and boots them in QEMU.
#
#   [ARCH=aarch64|x86_64] tools/run-qemu.sh [guest] [qemu arguments...]
#
# `guest` names a directory under guest/ and defaults to `hello`, or is a
# .wasm file built elsewhere. ARCH defaults to aarch64. Normally run as `just run`; `just setup` installs what
# this needs.
#
# The guest's stdout and stderr both appear on this terminal, along with the
# kernel's account of what it is doing. QUIET=1 has the kernel keep that to
# itself, as it does unless asked, and speak up only when something is wrong.
# GUEST_STDERR=<file> sends the guest's stderr to a file instead.
#
# Output in bulk is only safe in a file: where the reader of this script's
# output is slower than the guest (a pipe to a pager, say), QEMU's consoles
# discard what they cannot pass on at once. STDIN=<file> is what the guest reads as its stdin, which is
# empty otherwise (a named pipe works too, for input that takes its time).
# FILES=<directory> gives the guest that directory's contents
# as its files (a copy: nothing the guest does reaches the directory).
# CMDLINE is the kernel command line, which carries the guest's
# arguments and environment (see kernel/src/config.rs):
#
#   CMDLINE='chelate.arg=one chelate.env.NAME=value' tools/run-qemu.sh probe
#
# WASI=p2 builds the guest as a component for WASI preview 2 (p1 otherwise).
#
# LISTEN=<port> gives the VM a network device and a TCP port for the guest to
# serve on, reachable at 127.0.0.1:<port> on this machine. A preview 1 guest
# finds the listening socket open; a preview 2 guest finds the port number in
# the environment variable LISTEN and listens itself. LOAD='<arguments>' also
# runs tools/loadgen against the port with those arguments.
#
# PEER=<port> gives the VM a network device too, and something to reach out
# to: tools/loadgen echoing at that port of this machine, whose address as
# the guest sees it is in the guest's environment variable PEER.
#
# MEMORY is how much RAM the VM gets, in MiB (256).
#
# Exits with the guest program's exit status, or 125 if the kernel did not
# report one, or 1 if the guest was fine but loadgen was not.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
arch=${ARCH:-aarch64}

guest=hello
if [ $# -gt 0 ]; then
    guest=$1
    shift
fi

wasm=$("$root/tools/build-guest.sh" "$guest")
(cd "$root/kernel" && cargo build -q --release --target "$arch-unknown-none")

out=$root/kernel/target
elf=$out/$arch-unknown-none/release/chelate-kernel

# The guest's disk is the .wasm file itself, zero-padded to whole sectors.
disk=$out/guest.img
cp "$wasm" "$disk"
size=$(wc -c < "$disk")
truncate -s $(( (size + 511) / 512 * 512 )) "$disk"

# Hardware virtualization where this machine can run the architecture
# natively; emulation otherwise, or with QEMU_ACCEL=tcg.
case "$(uname -m)" in
    arm64) native=aarch64 ;;
    *) native=$(uname -m) ;;
esac
accel=tcg
if [ "$arch" = "$native" ]; then
    case "$(uname -s)" in
        Darwin) accel=hvf ;;
        *) accel=kvm ;;
    esac
fi
accel=${QEMU_ACCEL:-$accel}
cpu=host
[ "$accel" = tcg ] && cpu=max

case "$arch" in
    aarch64)
        # The interrupt controller the kernel knows is version 3.
        machine=virt,gic-version=3
        # The boot contract is a flat Linux arm64 Image, not an ELF file.
        host=$(rustc -vV | sed -n 's/^host: //p')
        "$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy" -O binary "$elf" "$elf.bin"
        kernel=$elf.bin
        ;;
    x86_64)
        # With ACPI on, QEMU describes virtio-mmio devices only in ACPI
        # tables. With it off, it puts them on the kernel command line, which
        # is what the kernel reads.
        machine=microvm,acpi=off
        # The boot contract is PVH: the ELF file as it is.
        kernel=$elf
        ;;
    *)
        echo "unsupported ARCH: $arch" >&2
        exit 1
        ;;
esac

# The guest's files travel as a tar archive on a second disk.
files=$out/files.tar
if [ -n "${FILES:-}" ]; then
    COPYFILE_DISABLE=1 tar --format=ustar -cf "$files" -C "$FILES" .
fi

stderr=term
if [ -n "${GUEST_STDERR:-}" ]; then
    stderr=stderr
    set -- -chardev "file,id=stderr,path=$GUEST_STDERR" "$@"
fi
status=$(mktemp)
trap 'rm -f "$status"' EXIT

# The network is QEMU's own: it gives the VM this address, answers at the
# gateway's (which is also how the VM reaches this machine), answers
# questions about names at the address after that, and passes connections to
# the port on this machine through.
cmdline=${CMDLINE:-}
[ -n "${QUIET:-}" ] || cmdline="chelate.verbose $cmdline"
load=
peer=
if [ -n "${LISTEN:-}${PEER:-}" ]; then
    (cd "$root/tools/loadgen" && cargo build -q --release)
    loadgen=$root/tools/loadgen/target/release/loadgen
    cmdline="$cmdline chelate.net=10.0.2.15/24,10.0.2.2 chelate.dns=10.0.2.3"
    forward=
    if [ -n "${LISTEN:-}" ]; then
        cmdline="$cmdline chelate.listen=$LISTEN chelate.env.LISTEN=$LISTEN"
        forward=",hostfwd=tcp:127.0.0.1:$LISTEN-10.0.2.15:$LISTEN"
    fi
    set -- -netdev "user,id=net$forward" -device virtio-net-device,netdev=net "$@"
    if [ -n "${PEER:-}" ]; then
        cmdline="$cmdline chelate.env.PEER=10.0.2.2:$PEER"
        # The peer says when it listens: the guest may be quicker to boot
        # than that.
        listening=$(mktemp)
        "$loadgen" --echo "127.0.0.1:$PEER" > "$listening" &
        peer=$!
        # Waiting for the peer to be gone frees its port for the next run.
        trap 'rm -f "$status" "$listening"; kill "$peer" 2> /dev/null
            wait "$peer" 2> /dev/null || true' EXIT
        until [ -s "$listening" ]; do
            kill -0 "$peer" 2> /dev/null || exit 1
            sleep 0.05
        done
    fi
    if [ -n "${LISTEN:-}" ] && [ -n "${LOAD:-}" ]; then
        # shellcheck disable=SC2086 # LOAD is a list of arguments.
        "$loadgen" "127.0.0.1:$LISTEN" $LOAD &
        load=$!
    fi
fi

# Kernel diagnostics arrive on the serial port. The guest's stdin, its stdout,
# its stderr, and its exit status each get a virtio console. The one for stdin
# has a plain port in place of a terminal: of those QEMU tells the guest when
# the input ends.
#
# The kernel numbers devices of one type by ascending address, and QEMU hands
# out addresses from the top down, so the consoles are listed here in reverse:
# exit status (console 3), stderr (console 2), stdout (console 1), stdin
# (console 0); and the files disk (disk 1) before the program's (disk 0).
"qemu-system-$arch" \
    -M "$machine" -accel "$accel" -cpu "$cpu" -m "${MEMORY:-256}" \
    -display none -monitor none -no-reboot \
    -chardev stdio,id=term,mux=on,signal=off \
    -chardev "file,id=status,path=$status" \
    -chardev "file,id=stdin,path=/dev/null,input-path=${STDIN:-/dev/null}" \
    -serial chardev:term \
    -global virtio-mmio.force-legacy=false \
    -device virtio-serial-device,id=status-bus \
    -device virtconsole,bus=status-bus.0,chardev=status \
    -device virtio-serial-device,id=stderr-bus \
    -device "virtconsole,bus=stderr-bus.0,chardev=$stderr" \
    -device virtio-serial-device,id=stdout-bus \
    -device virtconsole,bus=stdout-bus.0,chardev=term \
    -device virtio-serial-device,id=stdin-bus \
    -device virtserialport,bus=stdin-bus.0,chardev=stdin \
    ${FILES:+-drive} ${FILES:+"file=$files,format=raw,if=none,id=files,readonly=on"} \
    ${FILES:+-device} ${FILES:+virtio-blk-device,drive=files} \
    -drive "file=$disk,format=raw,if=none,id=guest,readonly=on" \
    -device virtio-blk-device,drive=guest \
    -device virtio-rng-device \
    -kernel "$kernel" -append "$cmdline" "$@"

code=$(tr -d '\r\n' < "$status")
case "$code" in
    '' | *[!0-9]*) code=125 ;;
esac
if [ -n "$load" ]; then
    if [ "$code" != 0 ]; then
        kill "$load" 2> /dev/null || true
    elif ! wait "$load"; then
        code=1
    fi
fi
exit "$code"
