#!/bin/sh
# Builds what it takes to run chelate somewhere else, into dist/:
#
#   chelate-kernel-aarch64.bin    the kernel as an arm64 Linux `Image`
#   chelate-kernel-x86_64.elf     the kernel as an ELF file with a PVH note
#   stdio-relay-<arch>-linux      the host's side of the guest's streams
#                                 where they travel over vsock (Firecracker),
#                                 statically linked
#   SHA256SUMS
#
# Normally run as `just dist`; `just setup` installs what this needs.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
dist=$root/dist
host=$(rustc -vV | sed -n 's/^host: //p')
objcopy=$(rustc --print sysroot)/lib/rustlib/$host/bin/llvm-objcopy

rm -rf "$dist"
mkdir -p "$dist"

for arch in aarch64 x86_64; do
    (cd "$root/kernel" && cargo build -q --release --target "$arch-unknown-none")
    elf=$root/kernel/target/$arch-unknown-none/release/chelate-kernel
    case "$arch" in
        aarch64) "$objcopy" -O binary "$elf" "$dist/chelate-kernel-aarch64.bin" ;;
        # Without what only a debugger reads, which is most of the file.
        x86_64) "$objcopy" --strip-debug "$elf" "$dist/chelate-kernel-x86_64.elf" ;;
    esac

    (cd "$root/tools/stdio-relay" && cargo build -q --release --target "$arch-unknown-linux-musl")
    cp "$root/tools/stdio-relay/target/$arch-unknown-linux-musl/release/stdio-relay" \
        "$dist/stdio-relay-$arch-linux"
done

(cd "$dist" && shasum -a 256 chelate-kernel-* stdio-relay-* > SHA256SUMS)
ls -l "$dist"
