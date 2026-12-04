#!/bin/sh
# Checks everything written here (not the wasmtime fork) for formatting, and
# the kernel (on both architectures) and the launcher for what clippy has to
# say. Warnings fail. Normally run as `just lint`.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)

for crate in "$root"/kernel "$root"/launcher "$root"/smoke "$root"/tools/*/ "$root"/guest/*/; do
    [ -f "$crate/Cargo.toml" ] || continue
    (cd "$crate" && cargo fmt --check) || {
        echo "not formatted: $crate (run \`cargo fmt\` there)" >&2
        exit 1
    }
done

for arch in aarch64 x86_64; do
    (cd "$root/kernel" && cargo clippy -q --release --target "$arch-unknown-none" -- -D warnings)
done
(cd "$root/launcher" && cargo clippy -q --release -- -D warnings)
echo "lint: clean"
