#!/bin/sh
# Builds the guest into target/nats.wasm: upstream's server, at the version
# go.mod names, with one line added.
set -eu
cd "$(dirname "$0")"
export GOOS=wasip1 GOARCH=wasm
upstream=$(go list -m -f '{{.Dir}}' github.com/nats-io/nats-server/v2)
mkdir -p target

# The change is made to a copy of upstream's source, which the build is
# pointed at: take a listening socket the program was started with
# (patch/inherited_wasip1.go) at the top of the function that makes one.
rm -rf target/upstream
cp -R "$upstream" target/upstream
chmod -R u+w target/upstream
cp patch/inherited_wasip1.go target/upstream/server/
awk '
    { print }
    /^func natsListen\(/ {
        print "\tif l, err := inheritedListener(network, address); l != nil || err != nil {"
        print "\t\treturn l, err"
        print "\t}"
        added = 1
    }
    END { exit !added }
' "$upstream/server/util.go" > target/upstream/server/util.go || {
    echo "guest/nats: upstream no longer has the function this changes" >&2
    exit 1
}
cp go.sum target/go.sum
{
    cat go.mod
    echo "replace github.com/nats-io/nats-server/v2 => $PWD/target/upstream"
} > target/go.mod
go build -modfile=target/go.mod -ldflags="-s -w" -o target/nats.wasm .
