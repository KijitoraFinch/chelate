#!/bin/sh
# Builds the guest into target/python.wasm: CPython, as the maintainer of its
# WASI port publishes it built (github.com/brettcannon/cpython-wasi-build),
# unchanged. Its standard library lands in target/root, for the guest to be
# given as its files:
#
#   FILES=guest/python/target/root MEMORY=1024 \
#       CMDLINE='chelate.arg=-c chelate.arg="print(2 ** 100)"' just run python
#
# scripts/tour.py is what `just test` runs. scripts/gaps.py tries one thing
# after another and says how each went: its output here and under wasmtime as
# a native process, side by side, shows what this kernel lacks.
#
# CPython is built for WASI preview 1 only. With WASI=p2 the same module is
# wrapped into a component, together with the adapter wasmtime publishes
# that makes preview 1's functions out of preview 2's.
set -eu
cd "$(dirname "$0")"

python=3.15.2
sdk=33
wasmtime=50.0.1

# fetch <url> <sha256> <file>: downloads once, and only what was expected.
fetch() {
    [ -f "$3" ] && return
    curl -sSfL -o "$3.part" "$1"
    if [ "$(shasum -a 256 < "$3.part" | cut -d ' ' -f 1)" != "$2" ]; then
        echo "guest/python: $1 is not the file it was" >&2
        exit 1
    fi
    mv "$3.part" "$3"
}

mkdir -p target
fetch "https://github.com/brettcannon/cpython-wasi-build/releases/download/v$python/python-$python-wasi_sdk-$sdk.zip" \
    b8a63559c56760bbdc310dedb74fd69d10bcbafae26b705bea0ad353ad256888 \
    "target/python-$python.zip"
if [ ! -d "target/python-$python" ]; then
    rm -rf target/unpacking
    unzip -q "target/python-$python.zip" -d target/unpacking
    mv target/unpacking "target/python-$python"
fi

# The files the guest gets: the standard library, and the scripts kept here.
rm -rf target/root
mkdir target/root
cp -R "target/python-$python/lib" scripts target/root/

case "${WASI:-p1}" in
    p1)
        cp "target/python-$python/python.wasm" target/python.wasm
        ;;
    p2)
        fetch "https://github.com/bytecodealliance/wasmtime/releases/download/v$wasmtime/wasi_snapshot_preview1.command.wasm" \
            0b4fe490390ecc9c2222f969f65b179e658a3327e005efd4ddc959766132a3c4 \
            "target/adapter-$wasmtime.wasm"
        (cd ../../tools/componentize && cargo build -q --release)
        ../../tools/componentize/target/release/componentize \
            "target/python-$python/python.wasm" "target/adapter-$wasmtime.wasm" target/python.wasm
        ;;
esac
