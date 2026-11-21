#!/bin/sh
# Checks everything written here (not the wasmtime fork) for formatting, and
# the kernel for what clippy has to say, on both architectures. Warnings
# fail. Normally run as `just lint`.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)

for crate in "$root"/kernel "$root"/smoke "$root"/tools/*/ "$root"/guest/*/; do
    [ -f "$crate/Cargo.toml" ] || continue
    (cd "$crate" && cargo fmt --check) || {
        echo "not formatted: $crate (run \`cargo fmt\` there)" >&2
        exit 1
    }
done

for arch in aarch64 x86_64; do
    (cd "$root/kernel" && cargo clippy -q --release --target "$arch-unknown-none" -- -D warnings)
done
echo "lint: clean"
