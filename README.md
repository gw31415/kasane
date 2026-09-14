# kasane

`kasane` は、Migemo の複数解釈と順序保存 fuzzy match を同じ重み付き
アラインメントで評価する Rust 検索エンジンです。動的な追加・更新・削除、
Source 単位の Live/Atomic 置換、キャンセル可能な段階検索、不変 Snapshot、
元 UTF-8 文字列へのハイライトを提供します。

## ビルドと確認

```sh
mise exec -- cargo test --workspace --all-features
mise exec -- cargo clippy --workspace --all-targets --all-features -- -D warnings
```

MSRV は Rust 1.85 です。`rustmigemo` は upstream の特定 revision に固定され、
既定 feature `migemo` で有効です。辞書自体は同梱しません。標準ローマ字表の
ライセンス表示は [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) にあります。

## CLI

辞書を使わないことは明示します。

```sh
printf '%s\n' alpha beta alp | cargo run -p kasane-cli -- --literal-only
printf '%s\n' alpha beta | cargo run -p kasane-cli -- --literal-only --query alp
```

Migemo を有効にする場合は compact 辞書を指定します。

```sh
cargo run -p kasane-cli -- \
  --dictionary /path/to/migemo-compact-dict \
  --query kensaku
```

`--ndjson` は protocol `version: 1` の `create_source`, `upsert`, `remove`,
`batch`, `query`, `source_state`, `begin_replace`, `replace_upsert`,
`replace_remove`, `commit_replace`, `abort_replace`, `snapshot`, `shutdown` を
受け付けます。正常な置換と失敗時の旧一覧維持は
[fixtures/updates/atomic-replace.ndjson](fixtures/updates/atomic-replace.ndjson) と
[fixtures/updates/atomic-replace-failure.ndjson](fixtures/updates/atomic-replace-failure.ndjson)
で検証しています。
`query` の応答は検索開始直後の Snapshot で、`coverage` が `partial` の場合があります。
以後の段階的 Snapshot は `request_id: null` で届くため、入力を止めずに次の query を
送って旧検索をキャンセルできます。

## ライブラリ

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

### 非同期に到着する入力

`Source` と、その時点の `ProducerEpoch` を固定した `Producer` は `Send + Sync` で、
ファイル監視・外部プロセス・ネットワーク取得など複数の生成元から clone して更新を
送れます。再列挙時は `Source::advance_epoch` または `begin_replace` で世代を進めると、
遅れて届いた旧 `Producer` の更新は `StoreError::StaleEpoch` として拒否されます。

更新メソッドは Tokio 等へ依存しない同期 API で、返却時点では single-writer の
Coordinator への適用が完了しています。async runtime から使う場合は blocking task
または専用入力スレッドに置き、Snapshot は `Subscription` の通知を受けて取得します。
CLI の `--ndjson` も、長時間動く子プロセスへ更新を逐次送る同じモデルです。

queryは `Engine::submit_query` で入力順に採番・enqueueし、返された`PendingQuery`を別の
blocking taskで待てます。後続queryのsubmit時点で古いコンパイルと検索はpreemptされます。
`Engine::set_query` は同じ経路で完了まで待つ同期用の薄いラッパーです。

辞書やローマ字設定を更新する場合は、新しい expander を構築して
`Engine::replace_japanese_expander` へ渡します。現在のクエリを新しい世代で再コンパイル
できた場合だけ差し替えを確定し、進行中の検索とキャッシュを更新します。

### 日本語入力のカスタマイズ

ローマ字表は設定ファイル形式を要求せず、ホストがインメモリで構築して渡します。

```rust
use kasane_engine::{ReadingVariants, RomajiTableBuilder, RustMigemo};

let table = RomajiTableBuilder::standard()
    .replace("si", ["すぃ", "し"])
    .add("qz", ["かすたむ"])
    .remove("z/")
    .build()?;

let migemo = RustMigemo::load_with_romaji_table("/path/to/dict", table)?
    .with_reading_variants(ReadingVariants::COMMON);
# Ok::<(), Box<dyn std::error::Error>>(())
```

`add` は同じキーの読み候補を追加し、`replace` は全候補を置換し、`remove` は
キーを削除します。実行時は最長キーだけを採用し、そのキーに複数の読みがあれば
候補を遅延列挙します。標準表にある促音の子音carryは `replace` 後も維持されます。
キーは小文字・NFC、読みはNFCへ構築時に正規化されます。

標準表はヘボン式・訓令式系の代表的な綴り、`n` / `nn` / `n'`、促音、小書き
かな、入力途中の予測を含みます。ひらがな・カタカナ・漢字とローマ字の混在入力は
未変換部分を保ったまま処理します。半角カナ等の幅同一視は
`EngineConfig::normalization.width_equivalent` で独立に選べます。

`ReadingVariants::COMMON` は `a/i/u/e/o` の長音綴りとマクロン・サーカムフレックスを
ローマ字変換前に候補化します。完全一致の綴りだけに限定する場合は
`ReadingVariants::NONE` を指定します。この規則はローマ字表とは別レイヤーなので、
ユーザー表にも同じように適用されます。候補の組合せ爆発は既定256件の専用上限で抑え、
`max_generated_spellings` で調整できます。元の綴りはこの件数に含みません。候補が上限を
超える場合は黙って欠落させず、queryのコンパイルエラーとして通知します。
永続化やJSON/TOMLへの変換はホスト側の責務です。

`Engine`, `Source`, `Snapshot`, `QueryProgram`, Item 本体は内部共有に `Arc` を使います。
Coordinator が Store の唯一の writer で、worker には不変 Item を共有します。
全 Item のキャッシュは `Score` だけを保持し、フィールド選択とトレースは Top-K
確定後に限って再計算します。DP 行バッファは worker ごとに再利用され、公開済み
Snapshot と Item revision は後続更新で変更されません。Compiler は展開文字列の一覧を
保持せず callback から prefix arena へ直接挿入し、Aligner は到達中の状態だけを処理します。
NDJSON 境界も入力値の所有権を Item へ移し、Snapshot は借用シリアライザから writer へ
直接流すため、ネストしたフィールド値の複製や出力用の中間 `Value`／`Vec` を作りません。

上限は `EngineConfig::{query_limits,store_limits}` で設定できます。入力は検索用
前処理より先に検証され、DP 上限などに達した Item は Snapshot の `limitations`
に理由を残します。`Coverage` と Source の `Loading`/`Ready`/`Failed` は独立です。

## Vim / Neovim

[autoload/kasane.vim](autoload/kasane.vim) は CLI を子プロセスとして扱う薄い
アダプタです。runtimepath にこの repository を加えた後、Snapshot を受け取る
callback を渡します。

```vim
call kasane#start({message -> execute('echo ' . string(message))})
call kasane#send({'version': 1, 'type': 'create_source', 'source': 'buffers'})
call kasane#query('readme')
```

描画、選択項目の実行、buffer 一覧の列挙はホスト側の責務です。

## 構成

- `crates/engine`: 正規化、Compiler、DAG、Aligner、Store、Runtime
- `crates/engine-cli`: 行入力と versioned NDJSON の検証用フロントエンド
- `fixtures`: 順位と更新列の固定例
- `autoload`: Vim/Neovim 向けの最小 child-process adapter

実測条件と再実行方法は [BENCHMARKS.md](BENCHMARKS.md) に記録しています。
設計上の契約と段階的な完了条件は [plan.md](plan.md) にあります。
