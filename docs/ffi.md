# C ABI (`kasane-ffi`)

`crates/ffi` は検索エンジンを C ABI の静的ライブラリ `libkasane_ffi.a` として
公開します。関数と所有権の決まりは
[crates/ffi/include/kasane.h](../crates/ffi/include/kasane.h) にあります。
Go からは [goda-kasane](https://github.com/gw31415/goda-kasane) 経由で使えます。

```sh
mise exec -- cargo rustc -p kasane-ffi --release --crate-type staticlib -- --print native-static-libs
```
