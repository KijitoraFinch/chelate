#!/bin/sh
# Builds the kernel, a guest program and the launcher, and has the launcher
# boot them in QEMU.
#
#   [ARCH=aarch64|x86_64] tools/run-qemu.sh [guest] [qemu arguments...]
#
# `guest` names a directory under guest/ and defaults to `hello`, or is a
# .wasm file built elsewhere. ARCH defaults to aarch64. Normally run as
# `just run`; `just setup` installs what this needs.
#
# This is the launcher (launcher/, `chelate run`) with what a developer
# wants on top: everything is built first, the kernel says what it is doing,
# and there is something to talk to over the network.
#
# The guest's stdout and stderr both appear on this terminal, along with the
# kernel's account of what it is doing. QUIET=1 has the kernel keep that to
# itself, as it does unless asked, and speak up only when something is wrong.
# GUEST_STDERR=<file> sends the guest's stderr to a file instead.
#
# STDIN=<file> is what the guest reads as its stdin, which is empty otherwise
# (a named pipe works too, for input that takes its time). FILES=<directory>
# gives the guest that directory's contents as its files (a copy: nothing the
# guest does reaches the directory). CMDLINE is added to the kernel command
# line, which carries the guest's arguments and environment (see
# kernel/src/config.rs):
#
#   CMDLINE='chelate.arg=one chelate.env.NAME=value' tools/run-qemu.sh probe
#
# WASI=p2 builds the guest as a component for WASI preview 2 (p1 otherwise).
#
# TRANSPORT=pci puts the VM's devices on a PCI bus instead of at memory
# addresses of their own (x86-64 only: a `q35` machine in place of `microvm`).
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
(cd "$root/launcher" && cargo build -q --release)

kernel=$root/kernel/target/$arch-unknown-none/release/chelate-kernel
case "$arch" in
    aarch64)
        # The boot contract is a flat Linux arm64 Image, not an ELF file.
        host=$(rustc -vV | sed -n 's/^host: //p')
        "$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy" -O binary "$kernel" "$kernel.bin"
        kernel=$kernel.bin
        ;;
    x86_64)
        # The boot contract is PVH: the ELF file as it is.
        ;;
    *)
        echo "unsupported ARCH: $arch" >&2
        exit 1
        ;;
esac

# What is left of this script's arguments is for QEMU. From here on they are
# the launcher's.
count=$#
while [ "$count" -gt 0 ]; do
    set -- "$@" --vmm-arg "$1"
    shift
    count=$((count - 1))
done
set -- "$@" --vmm qemu --kernel "$kernel" --memory "${MEMORY:-256}" --serial stdout
[ -n "${QUIET:-}" ] || set -- "$@" --verbose
[ -z "${QEMU_ACCEL:-}" ] || set -- "$@" --accel "$QEMU_ACCEL"
[ "${TRANSPORT:-mmio}" != pci ] || set -- "$@" --pci
[ -z "${FILES:-}" ] || set -- "$@" --files "$FILES"
[ -z "${CMDLINE:-}" ] || set -- "$@" --cmdline "$CMDLINE"

trap 'true' EXIT
load=
peer=
if [ -n "${LISTEN:-}${PEER:-}" ]; then
    (cd "$root/tools/loadgen" && cargo build -q --release)
    loadgen=$root/tools/loadgen/target/release/loadgen
    set -- "$@" --net user
    if [ -n "${LISTEN:-}" ]; then
        set -- "$@" --publish "$LISTEN" --listen "$LISTEN" --env "LISTEN=$LISTEN"
    fi
    if [ -n "${PEER:-}" ]; then
        # This machine, as the VM sees it.
        set -- "$@" --env "PEER=10.0.2.2:$PEER"
        # The peer says when it listens: the guest may be quicker to boot
        # than that.
        listening=$(mktemp)
        "$loadgen" --echo "127.0.0.1:$PEER" > "$listening" &
        peer=$!
        # Waiting for the peer to be gone frees its port for the next run.
        trap 'rm -f "$listening"; kill "$peer" 2> /dev/null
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

code=0
if [ -n "${GUEST_STDERR:-}" ]; then
    "$root/launcher/target/release/chelate" run "$@" "$wasm" \
        < "${STDIN:-/dev/null}" 2> "$GUEST_STDERR" || code=$?
else
    "$root/launcher/target/release/chelate" run "$@" "$wasm" \
        < "${STDIN:-/dev/null}" || code=$?
fi
if [ -n "$load" ]; then
    if [ "$code" != 0 ]; then
        kill "$load" 2> /dev/null || true
    elif ! wait "$load"; then
        code=1
    fi
fi
exit "$code"
