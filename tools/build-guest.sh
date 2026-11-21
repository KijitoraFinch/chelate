#!/bin/sh
# Builds a guest program and prints where its .wasm file is.
#
#   tools/build-guest.sh <guest>
#
# `guest` names a directory under guest/. One with a build.sh builds itself,
# into target/<guest>.wasm; one with a go.mod is built with Go; the others
# are Rust, and built for WASI preview 1 or, with WASI=p2, as
# components for preview 2.
#
# `guest` may also be a file: a program built elsewhere, a module or a
# component, which is used as it is.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
guest=$1
if [ -f "$guest" ]; then
    echo "$(cd "$(dirname "$guest")" && pwd)/$(basename "$guest")"
    exit
fi
if [ ! -d "$root/guest/$guest" ]; then
    echo "$guest: neither a file nor a directory under guest/" >&2
    exit 1
fi
cd "$root/guest/$guest"
if [ -x build.sh ]; then
    ./build.sh >&2
    echo "$PWD/target/$guest.wasm"
elif [ -f go.mod ]; then
    GOOS=wasip1 GOARCH=wasm go build -ldflags="-s -w" -o "target/$guest.wasm" .
    echo "$PWD/target/$guest.wasm"
else
    target=wasm32-wasi${WASI:-p1}
    cargo build -q --release --target "$target"
    echo "$PWD/target/$target/release/$guest.wasm"
fi
