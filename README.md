# kasane

ローマ字・かな・漢字まじりの入力で、日本語の名前をあいまい検索する Rust の検索エンジンです。
入力しながら結果が育ち、元の文字列のどこが一致したかも返します。

## こんな入力で見つかります

| 入力 | 見つかるもの | 効いているしくみ |
| --- | --- | --- |
| `rmd` | `README.md` | 順序を保った fuzzy 一致 |
| `konkai` | `今回.txt` | ファイル名に付けた読み(IPADIC) |
| `tamitti` / `tamitchi` | `たみっち.jpg` | IME と同じローマ字変換 |
| `shkakinaika` | `消化器内科/…` | 母音を省いた打ち方の補正 |
| `消化器nka` | `消化器内科/…` | 漢字とローマ字の混在 |
| `syokakinaika` | `消化器内科/…` | Migemo 辞書と二語への分割(辞書指定時) |
| `docuemnt` | `document.md` | 長い英字名の一文字タイプミス補正 |
| `report 2026` | 両方を含む名前 | 空白区切りは AND |

## しくみ

```mermaid
flowchart LR
    input["入力<br/>konkai"] --> compiler["Query Compiler<br/>ローマ字・Migemo・長音の解釈"]
    compiler --> dag["重み付き DAG<br/>解釈ごとのコスト"]
    items["Item<br/>名前・読み・別名"] --> store["Store と索引"]
    dag --> aligner["Aligner<br/>DAG と候補の動的計画法"]
    store --> aligner
    aligner --> rank["順位付け<br/>Top-K"]
    rank --> snapshot["Snapshot<br/>結果とハイライト"]
```

- 解釈(かな、漢字、ローマ字)と fuzzy 一致を、同じコストの物差しで比べます。
- 項目の追加・更新・削除は検索中でも反映され、結果は不変の Snapshot として段階的に届きます。
- 新しい入力が来ると古い検索は止まります。

## 並び順

一語の検索は、次の順に上から並びます。同じ区分の中ではコストの低い順です。

1. 元の表記と完全一致
2. 正規化した表記と完全一致
3. 読みと完全一致
4. 登録した別名と完全一致
5. 語の境界からの連続一致
6. 接頭辞の一致
7. 一文字の補正で一致
8. その他の部分列一致

## 構成

| crate | 役割 |
| --- | --- |
| [`crates/engine`](crates/engine) | 検索エンジン本体(`kasane-engine`) |
| [`crates/engine-cli`](crates/engine-cli) | ファイルを絞り込む対話型 CLI(`kasane`) |
| [`crates/ffi`](crates/ffi) | C から呼べる静的ライブラリ(`kasane-ffi`) |

Go からは [`go/`](go)(`github.com/gw31415/kasane/go`)で使えます。各プラットフォームの静的ライブラリを同梱しているので、Rust のツールチェーンは要りません。

## 試す

```sh
# カレントディレクトリのファイルを対話的に絞り込む
mise exec -- cargo run -p kasane-cli

# Migemo の compact 辞書で、かなから漢字へも広げる
mise exec -- cargo run -p kasane-cli -- --dictionary /path/to/migemo-compact-dict
```

| キー | 動作 |
| --- | --- |
| `↑` `↓` / `Ctrl-P` `Ctrl-N` | 候補を移動 |
| `Enter` | 選んだ相対パスを出力 |
| `Esc` / `Ctrl-C` | 選ばずに終了 |
| その他 | Emacs 風の行編集 |

## ライブラリとして使う

```rust
use kasane_engine::{Engine, EngineConfig, Item, LiteralOnly, SourceState};

let engine = Engine::new(EngineConfig::default(), LiteralOnly)?;
let source = engine.create_source("files")?;
source.upsert(Item::new("readme").field("title", "README.md"))?;
source.set_state(SourceState::Ready)?;
let revision = engine.set_query("rmd")?;

let snapshot = engine.latest_snapshot()?;
if snapshot.query_revision() == revision {
    for result in snapshot.results() {
        println!("{} {}", result.item_id(), result.score().cost());
    }
}
engine.shutdown()?;
# Ok::<(), kasane_engine::EngineError>(())
```

## ドキュメント

| ページ | 内容 |
| --- | --- |
| [docs/cli.md](docs/cli.md) | CLI の検索の挙動、読み、操作、診断用のトレース |
| [docs/library.md](docs/library.md) | ビルドと確認、ライブラリ API、日本語入力の設定、内部構造 |
| [docs/ffi.md](docs/ffi.md) | C ABI のビルドと使い方 |
| [docs/DESIGN.md](docs/DESIGN.md) | 検索の設計上の約束 |
| [docs/BENCHMARKS.md](docs/BENCHMARKS.md) | ベンチマークの測り方と記録 |
| [docs/ROADMAP.md](docs/ROADMAP.md) | 未実装の項目と見送った案 |

## ライセンス

MIT([LICENSE](LICENSE))。同梱する標準ローマ字表と IPADIC のライセンスは
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) にあります。
