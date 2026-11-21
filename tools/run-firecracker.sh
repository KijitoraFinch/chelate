#!/bin/sh
# Builds the kernel and a guest program, and boots them in Firecracker.
#
#   [ARCH=aarch64|x86_64] tools/run-firecracker.sh [guest] [qemu arguments...]
#
# Normally run as `just vmm=firecracker run`. `guest` is as for
# tools/run-qemu.sh.
#
# Firecracker needs Linux with KVM. This machine may not be that (macOS), so
# the script boots a small Linux VM in QEMU, with virtualization exposed to
# it, and runs Firecracker inside. That Linux is a kernel and an initramfs,
# nothing persistent: it starts Firecracker, prints what comes out, and powers
# off.
#
# Where QEMU cannot run ARCH on this machine's own CPU it emulates one, the
# virtualization included (for x86-64, AMD's), which is some fifty times
# slower: enough for the small guests, and for nothing that takes long to
# compile. It is also not quite right: about one boot in twenty ends with
# Firecracker reporting KVM_EXIT_INTERNAL_ERROR. The emulated CPU says an
# interrupt was still being delivered when the guest's handler for it is
# already running, and KVM gives up on the handler's first access to a
# device. Run it again.
#
# The guest's stdout and stderr travel over vsock to tools/stdio-relay, which
# runs next to Firecracker. Both appear on this terminal, along with the
# kernel's account of what it is doing (QUIET=1 has the kernel keep that to
# itself). GUEST_STDERR=<file> sends the guest's stderr to a file instead;
# with STDERR_BYTES=1 the file gets only how many bytes that was, because
# megabytes take minutes on their way out of the Linux that hosts
# Firecracker. STDIN=<file> is what the guest reads as its stdin, which is
# empty otherwise. FILES=<directory> gives the guest that directory's contents
# as its files. CMDLINE is added to the kernel command line, which carries
# the guest's arguments and environment (see kernel/src/config.rs).
#
# WASI=p2 builds the guest as a component for WASI preview 2 (p1 otherwise).
#
# LISTEN=<port> gives the VM a network device and a TCP port for the guest to
# serve on (see tools/run-qemu.sh for how the guest learns of it). The
# network exists only inside the Linux that hosts Firecracker, so the guest
# is reachable only from there: LOAD='<arguments>' runs tools/loadgen there
# against it with those arguments. PEER=<port> gives the VM a network device
# too, and has tools/loadgen echo at that port there; the guest finds the
# address in its environment variable PEER. Nobody there answers questions
# about names. MEMORY is how much RAM the VM gets, in MiB (256).
#
# Exits with the guest program's exit status, or 125 if the kernel did not
# report one.
#
# MEASURE=1 counts the VM exits the guest makes: the Linux kernel traces
# them, and a summary is printed at the end (see tools/kvm-exits.awk).
#
# The first run downloads a Linux kernel, a minimal userland (both Alpine's)
# and Firecracker into .cache/fc-<arch>, and checks each against the checksum
# recorded here. None of them runs on this machine itself, only inside the
# QEMU VM.
#
# Needs: rustup target add <arch>-unknown-linux-musl (`just setup`).
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
arch=${ARCH:-aarch64}
cache=$root/.cache/fc-$arch

guest=hello
if [ $# -gt 0 ]; then
    guest=$1
    shift
fi

# Alpine keeps only the latest build of a package: when the kernel's is gone
# (the download fails), look up its successor in the directory it was in and
# record that one's version and checksums here.
alpine=https://dl-cdn.alpinelinux.org/alpine/v3.24
userland=alpine-minirootfs-3.24.4-$arch.tar.gz
linux=linux-virt-6.18.64-r0.apk
firecracker=firecracker-v1.18.0-$arch
case "$arch" in
    aarch64)
        userland_sum=4b14c18f7e90a063b61462ea1462a5732c154bf6adad594974fe6487cd98a8de
        linux_sum=cf171f51ab44d637a7758dd5a2f6a4ecd7ddbea18d61b9e37a6d39357d2fb1d5
        firecracker_sum=2a6130ff0338901ff9d7fbd73ce046c6b1c6123889dc84a34d678aa53bd0c0c2
        # What Firecracker needs that the kernel does not have built in:
        # nothing. (The guest's vsock is Firecracker's own work, done with
        # Unix sockets; the kernel's is not involved.)
        modules=""
        ;;
    x86_64)
        userland_sum=cdaa38cb8de3537967ee5b6c9b6cd00cc962da2b018e6eea48696bb274923012
        linux_sum=cdcff66a46c4c512accff5c569efa2ae44e6006d97286c0dd44775ea1d54901b
        firecracker_sum=1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd
        modules="virt/lib/irqbypass arch/x86/kvm/kvm arch/x86/kvm/kvm-amd arch/x86/kvm/kvm-intel"
        ;;
    *)
        echo "unsupported ARCH: $arch" >&2
        exit 1
        ;;
esac
# fetch <file> <url> <sha256>
fetch() {
    [ -f "$cache/$1" ] || curl -fsSL -o "$cache/$1" "$2"
    echo "$3  $cache/$1" | shasum -a 256 -c - > /dev/null
}

mkdir -p "$cache"
fetch "$userland" "$alpine/releases/$arch/$userland" "$userland_sum"
fetch "$linux" "$alpine/main/$arch/$linux" "$linux_sum"
fetch "$firecracker.tgz" \
    "https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/$firecracker.tgz" \
    "$firecracker_sum"

# The part of the initramfs that does not change between runs: the userland,
# Firecracker, and the kernel modules. It is made again when what it is made
# of changes.
made_of=$(echo $userland $linux $firecracker $modules)
if [ "$(cat "$cache/base.made-of" 2> /dev/null)" != "$made_of" ]; then
    rm -rf "$cache/base" "$cache/linux" "$cache/release"
    mkdir -p "$cache/base/modules" "$cache/linux" "$cache/release"
    tar -xzf "$cache/$userland" -C "$cache/base"
    tar -xzf "$cache/$firecracker.tgz" -C "$cache/release" --strip-components 1
    cp "$cache/release/$firecracker" "$cache/base/bin/firecracker"
    tar -xzf "$cache/$linux" -C "$cache/linux" 2> /dev/null
    # Named so that they sort in the order they are to be loaded.
    order=10
    for module in $modules; do
        order=$((order + 1))
        gunzip -c "$cache"/linux/lib/modules/*/kernel/$module.ko.gz \
            > "$cache/base/modules/$order-$(basename $module).ko"
    done
    cp "$cache/linux/boot/vmlinuz-virt" "$cache/vmlinuz"
    (cd "$cache/base" && find . | cpio -o -H newc --quiet | gzip) > "$cache/base.cpio.gz"
    echo "$made_of" > "$cache/base.made-of"
fi

wasm=$("$root/tools/build-guest.sh" "$guest")
(cd "$root/kernel" && cargo build -q --release --target "$arch-unknown-none")
(cd "$root/tools/stdio-relay" && cargo build -q --release --target "$arch-unknown-linux-musl")
(cd "$root/tools/loadgen" && cargo build -q --release --target "$arch-unknown-linux-musl")

# What changes between runs: the kernel, the guest's disk, and how to start.
out=$root/kernel/target/firecracker
rm -rf "$out"
mkdir -p "$out/payload/chelate"
elf=$root/kernel/target/$arch-unknown-none/release/chelate-kernel
case "$arch" in
    aarch64)
        # The boot contract is a flat Linux arm64 Image, not an ELF file.
        host=$(rustc -vV | sed -n 's/^host: //p')
        "$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy" -O binary \
            "$elf" "$out/payload/chelate/kernel"
        ;;
    x86_64)
        # The boot contract is PVH: the ELF file as it is.
        cp "$elf" "$out/payload/chelate/kernel"
        ;;
esac

cp "$root/tools/stdio-relay/target/$arch-unknown-linux-musl/release/stdio-relay" \
    "$out/payload/chelate/stdio-relay"

cp "$root/tools/loadgen/target/$arch-unknown-linux-musl/release/loadgen" \
    "$out/payload/chelate/loadgen"
cp "$root/tools/kvm-exits.awk" "$out/payload/chelate/"

disk=$out/payload/chelate/guest.img
cp "$wasm" "$disk"
size=$(wc -c < "$disk")
truncate -s $(( (size + 511) / 512 * 512 )) "$disk"

# The guest's stdin is read in full before the VM starts: nothing typed here
# reaches the Linux that hosts Firecracker in one piece.
[ -z "${STDIN:-}" ] || cat "$STDIN" > "$out/payload/chelate/stdin"

# The guest's files travel as a tar archive on a second disk.
files_drive=""
if [ -n "${FILES:-}" ]; then
    COPYFILE_DISABLE=1 tar --format=ustar -cf "$out/payload/chelate/files.tar" -C "$FILES" .
    files_drive=',
    {
      "drive_id": "files",
      "path_on_host": "/chelate/files.tar",
      "is_root_device": false,
      "is_read_only": true
    }'
fi

# The network is a link between the Linux that hosts Firecracker (172.16.0.1)
# and the VM (172.16.0.2).
cmdline=${CMDLINE:-}
[ -n "${QUIET:-}" ] || cmdline="chelate.verbose $cmdline"
network=""
if [ -n "${LISTEN:-}${PEER:-}" ]; then
    cmdline="$cmdline chelate.net=172.16.0.2/24,172.16.0.1"
    if [ -n "${LISTEN:-}" ]; then
        cmdline="$cmdline chelate.listen=$LISTEN chelate.env.LISTEN=$LISTEN"
        [ -z "${LOAD:-}" ] || echo "172.16.0.2:$LISTEN $LOAD" > "$out/payload/chelate/load"
    fi
    if [ -n "${PEER:-}" ]; then
        cmdline="$cmdline chelate.env.PEER=172.16.0.1:$PEER"
        echo "$PEER" > "$out/payload/chelate/peer"
    fi
    network=',
  "network-interfaces": [
    { "iface_id": "net", "host_dev_name": "tap0", "guest_mac": "06:00:ac:10:00:02" }
  ]'
    gunzip -c "$cache"/linux/lib/modules/*/kernel/drivers/net/tun.ko.gz \
        > "$out/payload/chelate/tun.ko"
fi

# Firecracker attaches its serial port only if the command line names one.
[ -z "${MEASURE:-}" ] || touch "$out/payload/chelate/measure"
cat > "$out/payload/chelate/vm.json" <<JSON
{
  "boot-source": {
    "kernel_image_path": "/chelate/kernel",
    "boot_args": "console=ttyS0 $(printf '%s' "$cmdline" | sed 's/\\/\\\\/g; s/"/\\"/g')"
  },
  "drives": [
    {
      "drive_id": "guest",
      "path_on_host": "/chelate/guest.img",
      "is_root_device": false,
      "is_read_only": true
    }$files_drive
  ],
  "vsock": { "guest_cid": 3, "uds_path": "/tmp/chelate.vsock" },
  "entropy": {},
  "machine-config": { "vcpu_count": 1, "mem_size_mib": ${MEMORY:-256} }$network
}
JSON

cat > "$out/payload/init" <<'INIT'
#!/bin/sh
# Runs as the only process of the Linux that hosts Firecracker.
mount -t devtmpfs dev /dev
exec < /dev/console > /dev/console 2>&1
mount -t proc proc /proc
mount -t sysfs sys /sys
# Of the modules for a CPU's virtualization, only the one for this CPU's
# loads.
for module in /modules/*.ko; do
    [ ! -e "$module" ] || insmod $module 2> /dev/null || echo "not loaded: $module"
done
[ -e /dev/kvm ] || echo "this Linux has no KVM: Firecracker will not start"
mkdir -p /tmp
cd /chelate
# With `split-stderr` present, the guest's stderr is held back and printed at
# the end between markers, for the script outside to cut out.
if [ -e split-stderr ]; then
    exec 3> /tmp/guest-stderr
else
    exec 3>&2
fi
# With `measure` present, the kernel records every exit from the VM.
trace=/sys/kernel/tracing
if [ -e measure ]; then
    mount -t tracefs trace $trace
    echo 65536 > $trace/buffer_size_kb
    for event in kvm_exit kvm_userspace_exit kvm_mmio; do
        echo 1 > $trace/events/kvm/$event/enable
    done
fi
# With `tun.ko` present, the VM gets a network, with `load` something to
# answer on it, and with `peer` something to reach out to. Firecracker makes
# its end of the link when it starts; this end gets its address as soon as
# the link is there.
if [ -e tun.ko ]; then
    insmod tun.ko
    if [ -e peer ]; then
        ./loadgen --echo "0.0.0.0:$(cat peer)" > /tmp/listening &
        until [ -s /tmp/listening ]; do sleep 0.05; done
    fi
    (
        until ip link set tap0 up 2> /dev/null; do sleep 0.05; done
        ip addr add 172.16.0.1/24 dev tap0
        [ ! -e load ] || ./loadgen $(cat load)
    ) &
    network=$!
fi
[ -e stdin ] || : > stdin
./stdio-relay /tmp/chelate.vsock -- \
    firecracker --no-api --config-file vm.json --level Warning < stdin 2>&3
echo "=== exit status $? ==="
[ ! -e tun.ko ] || wait $network
if [ -e measure ]; then
    echo 0 > $trace/tracing_on
    echo "=== VM exits, as the host kernel saw them ==="
    awk -f kvm-exits.awk $trace/trace
fi
if [ -e split-stderr ]; then
    echo "=== guest stderr ==="
    if [ -e count-stderr ]; then
        wc -c < /tmp/guest-stderr
    else
        cat /tmp/guest-stderr
    fi
    echo "=== end ==="
fi
poweroff -f
INIT
[ -z "${GUEST_STDERR:-}" ] || touch "$out/payload/chelate/split-stderr"
[ -z "${STDERR_BYTES:-}" ] || touch "$out/payload/chelate/count-stderr"
chmod +x "$out/payload/init"
(cd "$out/payload" && find . | cpio -o -H newc --quiet | gzip) > "$out/payload.cpio.gz"
cat "$cache/base.cpio.gz" "$out/payload.cpio.gz" > "$out/initramfs"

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
if [ "$accel" = tcg ]; then
    cpu=max
    # One thread for all the emulated CPUs. With one each, the Linux in the
    # VM crashes now and then (in code it patches while running), and so does
    # what it runs.
    accel=tcg,thread=single
fi

case "$arch" in
    aarch64)
        machine=virt,virtualization=on,gic-version=3
        console=ttyAMA0
        ;;
    x86_64)
        machine=q35
        console=ttyS0
        ;;
esac

run_qemu() {
    "qemu-system-$arch" \
        -M "$machine" -accel "$accel" -cpu "$cpu" -smp 4 -m 2G \
        -display none -monitor none -no-reboot -serial stdio \
        -kernel "$cache/vmlinuz" -initrd "$out/initramfs" \
        -append "console=$console quiet panic=-1" "$@"
}

# What the Linux in the VM prints is filtered on its way to the terminal:
# the guest's exit status becomes this script's, and the guest's stderr goes
# to its file if one was asked for.
[ -z "${GUEST_STDERR:-}" ] || : > "$GUEST_STDERR"
run_qemu "$@" | awk -v file="${GUEST_STDERR:-}" '
    { sub(/\r$/, "") }
    /^=== exit status [0-9]+ ===$/ { status = $4; next }
    /^=== guest stderr ===$/ { held = 1; next }
    /^=== end ===$/ { held = 0; next }
    held { print > file; next }
    { print; fflush() }
    END { exit (status == "" ? 125 : status) }'
