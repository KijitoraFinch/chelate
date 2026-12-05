# Chelate

A bare-metal WebAssembly runtime & WASI kernel that runs on a microVM

## Features
- Runs bare-metal on Firecracker and others
- Can load `.wasm` dynamically, without AOT
- The kernel handles WASI calls inside the VM, reducing VM Exits

## Usage

```sh
chelate run program.wasm [args...]
```


```sh
# Bring files and environment variables into the execution environment
chelate run --files ./root --env NAME=value app.wasm

chelate run --net user --publish 8080 --listen 8080 server.wasm
```

## Build

Requires Rust (rustup), [just](https://github.com/casey/just), and QEMU

```sh
git submodule update --init
just setup    # install the Rust toolchain and targets
just run      # boot guest/hello in QEMU
just test
just dist     # build the kernel and the launcher into dist/
```

## TODO

- [ ] Multiple vCPUs
- [ ] Running multiple instances within a single runtime
- [ ] JIT cache
- [ ] FS integration with the host
- [ ] IPv6


## License
MIT or Apache-2.0
