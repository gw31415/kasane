# C ABI (`kasane-ffi`)

`crates/ffi` は検索エンジンを C ABI の静的ライブラリ `libkasane_ffi.a` として
公開します。関数と所有権の決まりは
[crates/ffi/include/kasane.h](../crates/ffi/include/kasane.h) にあります。
Go からは [goda-kasane](https://github.com/gw31415/goda-kasane) 経由で使えます。

```sh
mise exec -- cargo rustc -p kasane-ffi --release --crate-type staticlib -- --print native-static-libs
```

## 本文の読み (`reading` feature、既定で有効)

`kasane_options_use_readings()` に Lindera の IPADIC 辞書のディレクトリ
([lindera の Release](https://github.com/lindera/lindera/releases) の
`lindera-ipadic-*.zip` を展開したもの)を渡すと、登録した項目の漢字に
形態素解析で読みを付けます(`crates/reading`)。クエリ側の展開と違い本文に
ある語だけを読むので、`ke`・`kens`・`kensa` のどの途中までの入力でも
「検索」に届き、`atukai` は送り仮名を含む「扱い」全体をハイライトします。
辞書はライブラリに含めません。`embed-ipadic` feature で組み込むと
`embedded://ipadic` で使えますが、ライブラリが約 47MB 大きくなります。

## ローマ字表

`kasane_options_romaji_rule()` は、ローマ字をかなとして読む表(RomanKana と
Migemo で使う)を標準の表から編集します。`RomajiTableBuilder` の `add`(0)・
`replace`(1)・`remove`(2)に当たり、呼んだ順に適用します。skkeleton などの
入力メソッドの表は、規則ごとに `replace` で渡すとその表どおりに読みます。
不正な規則はその呼び出しで失敗します。

## ヘッダの生成

`kasane.h` は `crates/ffi/src/lib.rs` から cbindgen で生成します(設定は
`crates/ffi/cbindgen.toml`)。関数や構造体の説明は Rust 側の doc コメントに書きます。
`cargo test -p kasane-ffi --test header` はコミット済みのヘッダが古いと失敗するので、
ABI を変えたら次のコマンドで書き直し、`KASANE_ABI_VERSION` を上げてください。

```sh
KASANE_BLESS_HEADER=1 mise exec -- cargo test -p kasane-ffi --test header
```
