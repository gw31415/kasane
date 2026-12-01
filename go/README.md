# kasane for Go

[kasane](https://github.com/gw31415/kasane)(Migemo とローマ字読みに対応した
Rust の日本語 fuzzy 検索エンジン)を Go から呼ぶためのパッケージです。
Go でビルドする 1 つのバイナリに検索エンジンを組み込みます
([goda.vim](https://github.com/Shougo/goda.vim) のプラグインなど)。

サーバーや stdio 経由の別プロセスは使いません。kasane の C ABI
(`crates/ffi` の `kasane-ffi`)を各プラットフォーム向けの静的ライブラリにして
このモジュールに同梱しており、cgo でそのままリンクします。Rust の
ツールチェーンは不要です。

以前は [gw31415/goda-kasane](https://github.com/gw31415/goda-kasane) にあった
もので、API は同じです。import パスだけが変わりました。

## 必要なもの

- Go 1.24 以降
- cgo が使える C コンパイラ(Linux は gcc か clang、macOS は Xcode Command
  Line Tools)。`CGO_ENABLED=0` ではビルドできません。

対応プラットフォーム:

| GOOS/GOARCH  | ライブラリ                          |
| ------------ | ----------------------------------- |
| linux/amd64  | `lib/linux_amd64/libkasane_ffi.a`   |
| linux/arm64  | `lib/linux_arm64/libkasane_ffi.a`   |
| darwin/arm64 | `lib/darwin_arm64/libkasane_ffi.a`  |

## 使い方

```sh
go get github.com/gw31415/kasane/go
```

```go
import kasane "github.com/gw31415/kasane/go"

engine, err := kasane.New(kasane.Options{
	Expander: kasane.RomanKana, // ローマ字入力をかなとして照合(既定)
})
if err != nil {
	return err
}
defer engine.Close()

src, err := engine.Source("buffer")
if err != nil {
	return err
}
defer src.Close()

_, err = src.Upsert(
	kasane.Item{Key: "1", Fields: []kasane.Field{kasane.Text("line", "今日は簡単な検索")}},
	kasane.Item{Key: "2", Fields: []kasane.Field{kasane.Text("line", "かんたんに探す")}},
)
if err != nil {
	return err
}
if err := src.SetState(kasane.SourceReady, ""); err != nil {
	return err
}

snap, err := engine.Search(ctx, "kantan")
if errors.Is(err, kasane.ErrSuperseded) {
	return nil // もっと新しいクエリが投げられた
}
if err != nil {
	return err
}
for _, r := range snap.Results {
	for _, h := range r.Highlights {
		// h.Field の h.ValueIndex 番目の値の [h.Start, h.End) バイトが一致箇所
	}
}
```

- `Search` はクエリを設定し、そのクエリの結果が確定したスナップショットを
  待って返します。入力のたびに呼ぶ使い方では、後から来たクエリに置き換えられた
  古い呼び出しが `ErrSuperseded` を返します。
- 途中経過も表示したいときは `Subscribe` と `SetQuery` を使い、
  `Subscription.Next` で届くスナップショットを順に描画します
  (`Snapshot.Complete` が立つまで部分的な結果が届きます)。
- 項目の追加・更新・削除は `Source.Upsert` / `Remove` / `Apply`、一括の
  入れ替えは `Source.Replace`(`ReplaceLive` か `ReplaceAtomic`)です。
- クエリは空白で区切った語の AND です。空白も含めて1語として探すときは
  `SetSingleTerm`、または `SearchWith(ctx, q, kasane.SingleTerm)` を使います。

`Engine`・`Source`・`Subscription` は複数の goroutine から使えます。

## 日本語の読み

ローマ字やかなのクエリを日本語の本文に当てる方法は、次の3つを組み合わせます。
辞書はどれも同梱していないので、使う側で用意してパスを渡します。

### ローマ字 → かな(`Expander`)

| `Expander` | クエリの読み方 | 辞書 |
| --- | --- | --- |
| `RomanKana`(既定) | ローマ字をかなとしても読む(`kantan` → かんたん) | 不要 |
| `Literal` | 書いたとおりの文字だけ | 不要 |
| `Migemo` | ローマ字・かなを Migemo 辞書の語に広げる(`kantan` → 簡単) | `Dictionary` |

`Migemo` の辞書は [rustmigemo](https://github.com/oguna/rustmigemo) 形式の
compact 辞書(`migemo-compact-dict`)で、どれを使うかは利用者に任せます。
`MinMigemoTermChars`(既定 3)より短い語は辞書を引きません。短いローマ字の
前方一致など、1語が 4096 通りを超えて広がるクエリはエラーになります。

### 本文の読み(`ReadingDictionary`)

Lindera の IPADIC 辞書のディレクトリを渡すと、登録した項目の漢字に形態素解析で
読みを付けます。クエリを広げるのではなく本文にある語だけを読むので、`ke`・
`kens`・`kensa` のどの途中までの入力でも「検索」に届き、`atukai` は送り仮名を
含む「扱い」全体を、`gnukeisiki` は「GNU形式」全体をハイライトします。
Migemo 辞書なしでも漢字にマッチし、`Migemo` と併用もできます。

辞書は [lindera の Release](https://github.com/lindera/lindera/releases) の
`lindera-ipadic-<版>.zip`(約 10MB、展開後 約 47MB)を展開して使います:

```sh
curl -LO https://github.com/lindera/lindera/releases/download/v7.2.0/lindera-ipadic-7.2.0.zip
unzip lindera-ipadic-7.2.0.zip   # ./lindera-ipadic/ ができる
```

```go
kasane.Options{ReadingDictionary: "/path/to/lindera-ipadic"}
```

### ローマ字表(`RomajiRules`)

ローマ字をかなとして読む表(`RomanKana` と `Migemo` が使う)は標準の表から
始まり、`RomajiRules` で順に編集できます。`RomajiAdd` は読みを足し、
`RomajiReplace` は置き換え、`RomajiRemove` はキーを消します。skkeleton などの
入力メソッドの表は、規則ごとに `RomajiReplace` で渡すとその表どおりに読みます:

```go
kasane.Options{RomajiRules: []kasane.RomajiRule{
	{Op: kasane.RomajiReplace, Key: "ca", Kana: []string{"か"}},
	{Op: kasane.RomajiReplace, Key: "cna", Kana: []string{"きゃ"}},
}}
```

不正な規則は `New` がエラーにします。

## すべての出現(`AllOccurrences`)

既定では、結果の項目ごとに語の一番よい一致だけがハイライトされます。
`SearchWith(ctx, q, kasane.AllOccurrences)`(`SetQueryWith` も同じ)では、
正規表現の g フラグのように、その値の中の重ならないすべての出現を
ハイライトします(「検索と検索」に `kensa` で2か所)。結果と順位は変わらず、
ハイライトの計算だけが増えます。候補の一覧を絞り込む用途では不要で、
画面上の位置へジャンプする用途([goda-anymotion.vim](https://github.com/gw31415/goda-anymotion.vim)
など)のように、出現ごとに何かをするときに使います。

## Options

| フィールド | 既定 | 説明 |
| --- | --- | --- |
| `Expander` | `RomanKana` | クエリの読み方(上記) |
| `Dictionary` | | Migemo の compact 辞書のパス(`Migemo`) |
| `MinMigemoTermChars` | 3 | これより短い語は Migemo 辞書を引かない |
| `ReadingDictionary` | | 本文の読みに使う Lindera IPADIC のディレクトリ |
| `RomajiRules` | | 標準のローマ字表への編集(上記) |
| `WorkerCount` | CPU 数 | 検索スレッドの数 |
| `ResultLimit` | 50 | スナップショットが持つ結果の数(`SetResultLimit` で後から変更) |
| `NotIndexed` | false | 有望な候補から先に評価する索引を使わない |
| `FieldCosts` / `DefaultFieldCost` | | フィールドごとの順位のコスト(小さいほど上) |
| `ProtectOriginalExact` | | これらのフィールドで1語がバイト単位で完全一致したら最上位にする |
| `RomajiTypo` | false | ローマ字読みの小さな打ち間違いを補正する |
| `IdentifierTypoFields` | | これらのフィールドの長い英字の語で1文字の打ち間違いを補正する |

## ライブラリの更新

`lib/REVISION` に、同梱しているライブラリのビルド元になった kasane の
コミットが書かれています。

main に push すると、Actions の **Go bindings** が 3 プラットフォームの
`libkasane_ffi.a` をビルドしてこのパッケージをテストします。エンジン側
(`crates/engine`・`crates/ffi`・`crates/reading`・`Cargo.toml`・`Cargo.lock`)が
`lib/REVISION` から変わっていれば、`lib/`・`include/kasane.h`・
`THIRD_PARTY_LICENSES.md`・`lib/REVISION` を更新するコミットを main に積みます。
手で作り直すときは「Run workflow」を使います。

ライブラリは 1 つあたり数 MB なので、更新を重ねるとリポジトリの履歴は
その分だけ大きくなります。

## ライセンス

MIT。同梱の静的ライブラリに含まれる kasane と、その依存のライセンス表示は
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) にあります。
