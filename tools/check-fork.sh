#!/bin/sh
# Verifies the wasmtime fork (wasmtime/, branch chelate/no-std-compile):
#
#   1. wasmtime with Cranelift type-checks for both bare-metal targets without
#      its `std` feature,
#   2. the ordinary `std` build still type-checks,
#   3. the smoke test passes: wasmtime without `std` JIT-compiles and runs
#      WebAssembly on this machine, with smoke/ standing in for the kernel.
#
# Run this after touching the fork or moving it to a new upstream version.
set -eu
cd "$(dirname "$0")/.."

# Needs the bare-metal targets (`just setup`).
FEATURES=runtime,cranelift,component-model,async,gc,gc-drc,gc-null,custom-virtual-memory,custom-native-signals

for target in aarch64-unknown-none x86_64-unknown-none; do
    echo "== no_std check: $target"
    (cd wasmtime && cargo check -q --target "$target" -p wasmtime \
        --no-default-features --features "$FEATURES")
done

echo "== std check: host"
(cd wasmtime && cargo check -q -p wasmtime)

echo "== smoke test: host"
(cd smoke && cargo run -q --release)
