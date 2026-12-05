# Chelate

microVM上で動作するベアメタルWebAssemblyランタイム&WASIカーネル

## Features
- Firecracker等でベアメタルに動作
- AOTなしで動的に`.wasm`をロード可能
- カーネルがVM内部でWASI呼び出しを処理し、VM Exitを削減

## Usage

```sh
chelate run program.wasm [args...]
```


```sh
# ファイルと環境変数を実行環境に導入
chelate run --files ./root --env NAME=value app.wasm

chelate run --net user --publish 8080 --listen 8080 server.wasm
```

## Build

Rust(rustup)、[just](https://github.com/casey/just)、QEMUが必要です

```sh
git submodule update --init
just setup    # Rust のツールチェーンとターゲットを入れる
just run      # guest/hello を QEMU で起動する
just test
just dist     # カーネルとランチャーを dist/ に作る
```

## TODO

- [ ] 複数の vCPU
- [ ] 一ランタイム内での複数インスタンスの実行
- [ ] JITキャッシュ
- [ ] ホストとのFS連携
- [ ] IPv6


## License
MIT or Apache-2.0
