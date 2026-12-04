# Chelate

MicroVM の上で、OS なしで直に動く WebAssembly ランタイムです。カーネル、wasmtime、WASI の実装が 1 つのイメージに入っていて、VM のゲストはそれだけです。

## Features

- Firecracker と QEMU で動く(aarch64 / x86-64)。ゲストに Linux は要らない
- 普通の `.wasm` をそのまま渡せる。WASI preview 1 のモジュールも preview 2 のコンポーネントも、VM の中で JIT する
- WASI の実装が VM の中にあるので、WASI 呼び出しは VM 境界を越えない。VM exit が出るのは実際に I/O が要るときだけで、Go の net/http サーバに 8 接続で負荷をかけると、1 リクエストあたり WASI 呼び出し 13 回に対して VM exit は 1 回
- ホストとの接点は virtio デバイスだけ。プログラムに何を許すかは、VM に何を挿すかで決まる
- Go の net/http、CPython 3.15、NATS server が動く(NATS だけ 1 行のパッチが要る)

## Usage

```sh
chelate run program.wasm [引数...]
```

VM を立ててプログラムを 1 つ走らせます。stdin、stdout、stderr、終了コードは、そのままプログラムのものになります。

```sh
# ファイルと環境変数を渡す
chelate run --files ./root --env NAME=value app.wasm

# ネットワークにつなぎ、8080 番で待ち受ける(QEMU)
chelate run --net user --publish 8080 --listen 8080 server.wasm
```

QEMU か、Firecracker と KVM が要ります。カーネルイメージは `chelate` と同じディレクトリに置くか、`--kernel` で渡します。ほかのオプションは `chelate --help` にあります。

## Build

Rust(rustup)、[just](https://github.com/casey/just)、QEMU が要ります。wasmtime のフォークがサブモジュールなので、clone のあとに取ってきます。

```sh
git submodule update --init
just setup    # Rust のツールチェーンとターゲットを入れる
just run      # guest/hello を QEMU で起動する
just test
just dist     # カーネルとランチャーを dist/ に作る
```

## TODO

- [ ] 複数の vCPU、1 つの VM に複数のプログラム(今はどちらも 1 つ)
- [ ] JIT 結果の持ち越し(今は起動のたびに JIT するので、大きなプログラムは起動に数秒から 20 秒かかる)
- [ ] ホストに残る書き込み(今はファイルへの書き込みが VM のメモリに留まる)
- [ ] IPv6(今は IPv4 のみ)

何をどう決めたか、計測の結果、残っている課題は [PLAN.md](PLAN.md) にあります。

## License

MIT と Apache-2.0 のデュアルライセンスです([LICENSE-MIT](LICENSE-MIT)、[LICENSE-APACHE](LICENSE-APACHE))。`wasmtime/` は wasmtime のフォークで、ライセンスは上流のまま(Apache-2.0 WITH LLVM-exception)です。
