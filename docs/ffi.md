# C ABI (`kasane-ffi`)

`crates/ffi` は検索エンジンを C ABI の静的ライブラリ `libkasane_ffi.a` として
公開します。関数と所有権の決まりは
[crates/ffi/include/kasane.h](../crates/ffi/include/kasane.h) にあります。
Go からは [goda-kasane](https://github.com/gw31415/goda-kasane) 経由で使えます。

```sh
mise exec -- cargo rustc -p kasane-ffi --release --crate-type staticlib -- --print native-static-libs
```

## ヘッダの生成

`kasane.h` は `crates/ffi/src/lib.rs` から cbindgen で生成します(設定は
`crates/ffi/cbindgen.toml`)。関数や構造体の説明は Rust 側の doc コメントに書きます。
`cargo test -p kasane-ffi --test header` はコミット済みのヘッダが古いと失敗するので、
ABI を変えたら次のコマンドで書き直し、`KASANE_ABI_VERSION` を上げてください。

```sh
KASANE_BLESS_HEADER=1 mise exec -- cargo test -p kasane-ffi --test header
```
