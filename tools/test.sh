#!/bin/sh
# Boots the kernel with each test guest and checks what comes out.
#
#   [VMM=qemu|firecracker] [ARCH=aarch64|x86_64] [WASI=p1|p2] tools/test.sh
#
# VMM picks tools/run-qemu.sh (the default) or tools/run-firecracker.sh; ARCH
# and QEMU_ACCEL are passed through to it. WASI picks what the guests are
# built for: preview 1 (the default), or as components for preview 2. The
# guests are the same programs either way, but for the few that need what
# only one of the two has. Normally run as `just test`.
#
# The guests that use the network are reached at port 18080 of this machine,
# and reach out to the port after it; PORT=<number> moves both.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
vmm=${VMM:-qemu}
wasi=${WASI:-p1}
export WASI="$wasi"
port=${PORT:-18080}

# How the guest's output leaves the VM differs by VMM, and so does how many
# notifications the kernel reports. On virtio consoles: one for each of the
# guest's three writes and one for the exit status. On vsock: two to open the
# four streams, one for each write, and one for the exit status and closing
# the streams together. Either way a write costs nothing if the device is
# still busy with the one before, so the counts can come out lower.
#
# A device's first request can go without a notification where QEMU has the
# device on a PCI bus: QEMU then looks at each queue once by itself as the
# device comes up, and when that look comes late it finds the request there.
# How late it comes depends on the machine, and three of the four console
# writes are a device's first, so there any number of them may go without.
once=1
consoles="[34]"
if [ "$vmm:${TRANSPORT:-mmio}" = qemu:pci ]; then
    once="[01]"
    consoles="[0-4]"
fi
case "$vmm" in
    qemu) hello_notifications="$once block, $consoles console, 0 vsock, 0 entropy" ;;
    firecracker) hello_notifications="1 block, 0 console, [456] vsock, 0 entropy" ;;
esac

# Building is not what a run is given its minute for, and from nothing the
# kernel takes longer than that: it is built here, and each guest before its
# run.
(cd "$root/kernel" && cargo build -q --release --target "${ARCH:-aarch64}-unknown-none")

# run <guest>: boots the guest, leaving the boot log in $log and the exit
# status in $status. Gives up after a minute, or after $PATIENCE seconds.
run() {
    status=0
    "$root/tools/build-guest.sh" "$1" > /dev/null
    log=$("$root/tools/timeout.pl" "${PATIENCE:-60}" "$root/tools/run-$vmm.sh" "$1" 2>&1) || status=$?
}

# expect <log> <text>...: every text must appear in the log.
expect() {
    # Not named `log`: sh has no local variables, and callers use that name.
    expect_in=$1
    shift
    for text in "$@"; do
        if ! printf '%s\n' "$expect_in" | grep -qF -- "$text"; then
            printf '%s\n' "$expect_in"
            echo "FAIL: expected to see: $text"
            exit 1
        fi
    done
}

# expect_pattern <log> <pattern>: a line of the log must match the extended
# regular expression.
expect_pattern() {
    if ! printf '%s\n' "$1" | grep -qE -- "$2"; then
        printf '%s\n' "$1"
        echo "FAIL: expected to see a match for: $2"
        exit 1
    fi
}

# refuse <log> <text>: the text must not appear in the log.
refuse() {
    if printf '%s\n' "$1" | grep -qF -- "$2"; then
        printf '%s\n' "$1"
        echo "FAIL: did not expect to see: $2"
        exit 1
    fi
}

# expect_status <number>: the last run must have exited with this status.
expect_status() {
    if [ "$status" != "$1" ]; then
        printf '%s\n' "$log"
        echo "FAIL: expected exit status $1, got $status"
        exit 1
    fi
}

# Where the files the tests make for themselves go.
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT

echo "== hello: a guest runs to completion"
run hello
expect "$log" \
    "exception vectors work" \
    "hello from wasm" \
    "25 primes below 100, the largest is 97" \
    "this line went to stderr" \
    "guest exited with code 0" \
    "bye"
expect_pattern "$log" "virtio notifications: $hello_notifications"
expect_status 0

echo "== hello: stdout and stderr leave the VM separately"
stderr=$scratch/stderr
export GUEST_STDERR="$stderr"
run hello
unset GUEST_STDERR
expect "$log" "hello from wasm"
expect "$(cat "$stderr")" "this line went to stderr"
refuse "$log" "this line went to stderr"
refuse "$(cat "$stderr")" "hello from wasm"

echo "== probe: the guest can ask about its surroundings"
run probe
expect "$log" \
    'arguments: ["guest"]' \
    "environment: []" \
    "standard input ended after 0 bytes" \
    "the monotonic clock moved forward: true" \
    "the wall clock is past 2026: true" \
    "random numbers are available: true"
expect_pattern "$log" "vsock, $once entropy"
expect_status 0
# Standard output is no terminal, whichever way the guest asks: preview 1
# has it look at what kind of file it is, preview 2 asks outright.
expect "$log" "standard output is a character device: false"
[ "$wasi" != p2 ] || expect "$log" "random numbers fit for secrets are available: true"

echo "== probe: arguments, environment and exit status pass through"
export CMDLINE='chelate.arg=one chelate.arg="two words" chelate.env.GREETING=hi chelate.env.EXIT=7'
run probe
unset CMDLINE
expect "$log" \
    'arguments: ["guest", "one", "two words"]' \
    'environment: ["GREETING=hi", "EXIT=7"]' \
    "guest exited with code 7"
expect_status 7

echo "== sum: the guest reads its standard input to the end"
numbers=$scratch/numbers
seq 1 30000 > "$numbers"
export STDIN="$numbers"
run sum
unset STDIN
expect "$log" "summed 30000 lines of standard input: 450015000"
expect_status 0
# The guest waits for its input through preview 1's own call only there.
[ "$wasi" != p1 ] || expect "$log" "standard input became readable: true"

echo "== files: the guest reads the files it was given and makes its own"
export FILES="$root/guest/files/root"
run files
unset FILES
expect "$log" \
    "greeting.txt says: hello from the image" \
    'the root holds: ["greeting.txt", "notes/"]' \
    "notes/list.txt is 13 bytes" \
    "a missing file is not found: true" \
    "written, patched and read back: 012abc6789" \
    "appended and moved: 012abc6789!" \
    "greeting.txt now says: rewritten by the guest" \
    "removed again: true"
expect_status 0
expect "$(cat "$root/guest/files/root/greeting.txt")" "hello from the image"

echo "== chatty: many small writes arrive whole and in order"
run chatty
expect "$log" \
    "96 97 98 (line 0)" \
    "96 97 98 (line 9)" \
    "read the clock 10000 times"
expect_status 0

echo "== serve: the guest answers TCP connections"
export LISTEN="$port" LOAD='--connections 2 --requests 50 --quit'
run serve
unset LISTEN LOAD
expect "$log" \
    "serving" \
    "loadgen: 50 answered and 0 failed" \
    "guest exited with code 0"
expect_status 0

if [ "$wasi" = p2 ]; then
    echo "== connect: the guest reaches out over TCP and UDP"
    export PEER=$((port + 1))
    run connect
    unset PEER
    expect "$log" \
        "the peer echoed: hello over tcp" \
        "the connection knows both its ends: true" \
        "the peer echoed 262144 bytes more, intact: true" \
        "a port nobody listens on refuses: true" \
        "the peer echoed a datagram: hello over udp (from the peer: true)"
    expect_status 0
fi

# Go compiles to preview 1 only, and compiling its runtime takes minutes
# where the CPU is emulated.
if [ "$wasi" = p1 ] && [ "${ARCH:-aarch64}" = aarch64 ]; then
    echo "== gohttp: Go's net/http serves several connections at once"
    export LISTEN="$port" LOAD='--connections 8 --requests 400 --quit' MEMORY=1024
    run gohttp
    unset LISTEN LOAD MEMORY
    expect "$log" \
        "serving" \
        "loadgen: 400 answered and 0 failed" \
        "served 401 requests" \
        "guest exited with code 0"
    expect_status 0
fi

# The same goes for NATS server, which is four times the size.
if [ "$wasi" = p1 ] && [ "${ARCH:-aarch64}" = aarch64 ]; then
    echo "== nats: NATS server passes messages between its clients"
    export LISTEN=4222 LOAD='--nats --connections 8 --requests 2000 --quit' MEMORY=1024 PATIENCE=180
    run nats
    unset LISTEN LOAD MEMORY PATIENCE
    expect "$log" \
        "Server is ready" \
        "loadgen: 2000 answered and 0 failed" \
        "asked to quit" \
        "guest exited with code 0"
    expect_status 0
fi

# CPython comes built, from the network, and is as large as NATS server. As
# a preview 2 guest it is the same module in a wrapper that turns the old
# calls into the new.
if [ "${ARCH:-aarch64}" = aarch64 ]; then
    echo "== python: CPython runs a script from the files it was given"
    line=$scratch/line
    echo "a line for python" > "$line"
    export FILES="$root/guest/python/target/root" STDIN="$line" MEMORY=1024 PATIENCE=180
    export CMDLINE='chelate.arg=/scripts/tour.py'
    run python
    unset FILES STDIN MEMORY PATIENCE CMDLINE
    expect "$log" \
        "python 3.15.2 on wasi" \
        "2 ** 100 = 1267650600228229401496703205376" \
        "has more than 100 modules: True" \
        "9592 primes below 100000" \
        "a file written and read back: {'largest': 99991, 'count': 9592}" \
        "a copy keeps its date: True" \
        "the year is past 2025: True" \
        "the system's random numbers differ: True" \
        "from stdin: a line for python" \
        "guest exited with code 0"
    expect_status 0
fi

echo "== trap: a hardware fault in the guest becomes a wasm trap"
run trap
expect "$log" \
    "about to read far outside linear memory" \
    "memory fault at wasm address 0xfff00000" \
    "wasm trap: out of bounds memory access" \
    "bye"
expect_status 134

echo "== divide: a division by zero in the guest becomes a wasm trap"
run divide
expect "$log" \
    "about to divide by zero" \
    "wasm trap: integer divide by zero" \
    "bye"
expect_status 134

echo "== abort: wasm's unreachable instruction becomes a wasm trap"
run abort
expect "$log" \
    "about to abort" \
    "wasm trap: wasm \`unreachable\` instruction executed" \
    "bye"
expect_status 134

# The guest takes what it can get until it is told no, one way at a time.
# The kernel has to be the one to say no, and to be there afterwards.
echo "== stress: a guest that asks for too much is refused, not obeyed"
stress() {
    export CMDLINE="chelate.arg=$1"
    run stress
    unset CMDLINE
}
# Rust keeps part of its stack in linear memory, and that part ends first.
stress recurse
expect "$log" "wasm trap: out of bounds memory access" "bye"
expect_status 134
stress memory
expect "$log" \
    "was refused more memory after" \
    "all of it holds what was written: true" \
    "guest exited with code 0"
expect_status 0
stress abort
expect "$log" "memory allocation of 16777216 bytes failed" "bye"
expect_status 134
stress file
expect "$log" \
    "the file stopped growing after" \
    "files work afterwards: true" \
    "guest exited with code 0"
expect_status 0
stress descriptors
expect "$log" "was refused another open file after" "guest exited with code 0"
expect_status 0
stress path
expect "$log" "a megabyte of path is refused: true" "guest exited with code 0"
expect_status 0

# All of it in one write: the kernel copies what it sends, and must not try
# to copy this much at once in a VM this size.
echo "== stress: output larger than the kernel could hold arrives whole"
export MEMORY=128 GUEST_STDERR="$stderr"
# From Firecracker only the count comes out: see tools/run-firecracker.sh.
[ "$vmm" != firecracker ] || export STDERR_BYTES=1
stress output
unset MEMORY GUEST_STDERR STDERR_BYTES
expect "$log" "wrote 32 MiB to standard error: true" "guest exited with code 0"
expect_status 0
case "$vmm" in
    firecracker) bytes=$(cat "$stderr") ;;
    *) bytes=$(tr -cd . < "$stderr" | wc -c) ;;
esac
if [ "$((bytes))" -ne 33554432 ]; then
    echo "FAIL: expected 32 MiB of output, got $bytes bytes"
    exit 1
fi

# Programs that are no programs. They are given as files: the kernel tells a
# module from a component, and from neither, by what is on the disk.
echo "== a disk without a program is reported, with its own exit status"
broken=$scratch
echo "not a program" > "$broken/text.wasm"
run "$broken/text.wasm"
expect "$log" "chelate: cannot load the guest program: the block device does not hold a WebAssembly binary"
expect_status 126
: > "$broken/empty.wasm"
run "$broken/empty.wasm"
expect "$log" "chelate: cannot load the guest program"
expect_status 126
wasm=$("$root/tools/build-guest.sh" hello)
head -c 30000 "$wasm" > "$broken/cut.wasm"
run "$broken/cut.wasm"
expect "$log" "chelate: cannot load the guest program"
expect_status 126

# The stack that is not in linear memory is the kernel's own, and the runtime
# stops the program before it has used it all.
# (module (memory (export "memory") 1) (func (export "_start") (call 0)))
echo "== a program that calls itself without end is stopped"
printf '\000\141\163\155\001\000\000\000\001\004\001\140\000\000\003\002\001\000\005\003\001\000\001\007\023\002\006\155\145\155\157\162\171\002\000\006\137\163\164\141\162\164\000\000\012\006\001\004\000\020\000\013' \
    > "$broken/recursion.wasm"
run "$broken/recursion.wasm"
expect "$log" "wasm trap: call stack exhausted" "bye"
expect_status 134

echo "== a program that cannot be started is reported the same way"
# (module (import "env" "missing" (func)) (memory (export "memory") 1)
#   (func (export "_start")))
printf '\000\141\163\155\001\000\000\000\001\004\001\140\000\000\002\017\001\003\145\156\166\007\155\151\163\163\151\156\147\000\000\003\002\001\000\005\003\001\000\001\007\023\002\006\155\145\155\157\162\171\002\000\006\137\163\164\141\162\164\000\001\012\004\001\002\000\013' \
    > "$broken/import.wasm"
run "$broken/import.wasm"
expect "$log" 'chelate: cannot start the guest program: unknown import: `env::missing` has not been defined'
expect_status 126
# (module (memory (export "memory") 60000) (func (export "_start"))): a
# memory of 3.6 GiB to begin with.
printf '\000\141\163\155\001\000\000\000\001\004\001\140\000\000\003\002\001\000\005\005\001\000\340\324\003\007\023\002\006\155\145\155\157\162\171\002\000\006\137\163\164\141\162\164\000\000\012\004\001\002\000\013' \
    > "$broken/memory.wasm"
run "$broken/memory.wasm"
expect "$log" \
    "chelate: cannot start the guest program" \
    "chelate: out of memory: the VM's RAM (" \
    "is not enough for this guest program"
expect_status 126

# Compiling CPython takes more memory than this VM has, and the compiler has
# no plan for being refused: the kernel goes down, and says why on its way.
if [ "${ARCH:-aarch64}" = aarch64 ]; then
    echo "== a VM too small for its program says so"
    export MEMORY=96
    : > "$stderr"
    export GUEST_STDERR="$stderr"
    run python
    unset MEMORY GUEST_STDERR
    expect "$(cat "$stderr")" "chelate: out of memory: the VM's RAM (" "is not enough for this guest program"
    expect_status 125
fi

echo "== the kernel keeps to itself unless asked or in trouble"
export QUIET=1
run hello
unset QUIET
expect "$log" "hello from wasm" "this line went to stderr"
refuse "$log" "chelate"
refuse "$log" "virtio"
refuse "$log" "bye"
expect_status 0

# The launcher as whoever deploys would call it: everything above reached it
# through a script that fills in its options. Where the VMM is Firecracker
# the launcher runs inside the Linux that hosts it, out of reach from here.
if [ "$vmm" = qemu ]; then
    arch=${ARCH:-aarch64}
    kernel=$root/kernel/target/$arch-unknown-none/release/chelate-kernel
    [ "$arch" != aarch64 ] || kernel=$kernel.bin
    set -- --kernel "$kernel"
    [ -z "${QEMU_ACCEL:-}" ] || set -- "$@" --accel "$QEMU_ACCEL"
    [ "${TRANSPORT:-mmio}" != pci ] || set -- "$@" --pci
    # launch <options and program...>: as `run`, for the launcher itself.
    launch() {
        status=0
        log=$("$root/tools/timeout.pl" 60 "$root/launcher/target/release/chelate" run "$@" \
            2>&1 < /dev/null) || status=$?
    }

    echo "== launcher: arguments and environment arrive as they were given"
    probe=$("$root/tools/build-guest.sh" probe)
    launch "$@" --env "GREETING=hello world" --env EMPTY= "$probe" one "two words" ""
    expect "$log" \
        'arguments: ["guest", "one", "two words", ""]' \
        'environment: ["GREETING=hello world", "EMPTY="]'
    refuse "$log" "chelate"
    expect_status 0
    launch "$@" "$probe" 'say "hi"'
    expect "$log" "cannot be passed to the program"
    expect_status 125
    launch "$@" "$scratch/nothing.wasm"
    expect "$log" "chelate: cannot read"
    expect_status 125

    echo "== launcher: told to stop, it takes the VM with it"
    # A guest that reads input that never ends.
    mkfifo "$scratch/endless"
    sleep 600 > "$scratch/endless" &
    writer=$!
    sum=$("$root/tools/build-guest.sh" sum)
    "$root/launcher/target/release/chelate" run "$@" "$sum" < "$scratch/endless" &
    launcher=$!
    vm=
    for _ in $(seq 100); do
        vm=$(pgrep -P "$launcher" || true)
        [ -z "$vm" ] || break
        sleep 0.1
    done
    kill -TERM "$launcher"
    status=0
    wait "$launcher" || status=$?
    kill "$writer" 2> /dev/null || true
    wait "$writer" 2> /dev/null || true
    log="the VMM was process '$vm'"
    expect_status 143
    if [ -z "$vm" ] || kill -0 "$vm" 2> /dev/null; then
        echo "FAIL: the VMM ($vm) was not started, or is still running"
        exit 1
    fi
fi

echo "all checks passed"
