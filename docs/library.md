# ライブラリとして使う (`kasane-engine`)

## ビルドと確認

```sh
mise exec -- cargo test --workspace --all-features
mise exec -- cargo clippy --workspace --all-targets --all-features -- -D warnings
```

`rustmigemo` は upstream の特定 revision に固定され、
feature `migemo` で有効になります (既定では無効)。漢字には本文の読み
(`crates/reading`、Lindera IPADIC) を使う方針で、Migemo は外していく予定です。
CLI は Migemo 辞書のオプションのために `migemo` を有効にしています。
Migemo の compact 辞書は同梱しません。
標準ローマ字表と CLI に組み込む IPADIC のライセンス表示は
[THIRD_PARTY_LICENSES.md](../THIRD_PARTY_LICENSES.md) にあります。

## 基本の使い方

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

## 非同期に到着する入力

`Source` と、その時点の `ProducerEpoch` を固定した `Producer` は `Send + Sync` で、
ファイル監視・外部プロセス・ネットワーク取得など複数の生成元から clone して更新を
送れます。再列挙時は `Source::advance_epoch` または `begin_replace` で世代を進めると、
遅れて届いた旧 `Producer` の更新は `StoreError::StaleEpoch` として拒否されます。

更新メソッドは Tokio 等へ依存しない同期 API で、返却時点では single-writer の
Coordinator への適用が完了しています。async runtime から使う場合は blocking task
または専用入力スレッドに置き、Snapshot は `Subscription` の通知を受けて取得します。
queryは `Engine::submit_query` で入力順に採番・enqueueし、返された`PendingQuery`を別の
blocking taskで待てます。後続queryのsubmit時点で古いコンパイルと検索はpreemptされます。
`Engine::set_query` は同じ経路で完了まで待つ同期用の薄いラッパーです。

辞書やローマ字設定を更新する場合は、新しい expander を構築して
`Engine::replace_japanese_expander` へ渡します。現在のクエリを新しい世代で再コンパイル
できた場合だけ差し替えを確定し、進行中の検索とキャッシュを更新します。

## 日本語入力のカスタマイズ

ローマ字表は設定ファイル形式を要求せず、ホストがインメモリで構築して渡します。

```rust
use kasane_engine::{
    DictionarySegmentation, ReadingVariants, RomajiTableBuilder, RustMigemo,
};

let table = RomajiTableBuilder::standard()
    .replace("si", ["すぃ", "し"])
    .add("qz", ["かすたむ"])
    .remove("z/")
    .build()?;

let migemo = RustMigemo::load_with_romaji_table("/path/to/dict", table)?
    .with_reading_variants(ReadingVariants::COMMON)
    .with_dictionary_segmentation(DictionarySegmentation::TWO_PART);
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
通常のCLI入力でも `kan'i` は引用符ではなく `かんい` への打鍵列として扱い、
`kani` の `かに` と区別します。語の先頭から始める引用符は従来どおり連続literalです。
標準変換にはMozcの `tch` による促音carryも追加し、`tamitchi` と `tamitti` の
両方から「たみっち」へ到達します。
未完成の `n` や `sh` は通常のかな完全一致や誤字補正と区別し、既定コスト12の
前方予測として記録します。`nn` と `n'` は明示した「ん」の確定入力です。

## 長音と綴りの変種

`ReadingVariants::COMMON` は `a/i/u/e/o` の長音綴りとマクロン・サーカムフレックスを
ローマ字変換前に候補化します。完全一致の綴りだけに限定する場合は
`ReadingVariants::NONE` を指定します。辞書なしのかな検索と Migemo は同じ綴り生成器を使い、
ユーザー定義ローマ字表にも適用できます。辞書なし検索では省略を一語あたり最大2文字、
通常7文字以上の入力に限り、`tokyo` のような拗音を含む5文字以上の入力も対象にします。
生成数が既定256件を超えそうなときは省略の上限を事前に下げ、元の綴りを残します。
Migemo でも、検索用のクエリをコンパイルするときは省略した長音の組み合わせが
`max_generated_spellings` を超えそうなら共有DAGとして表し、エラーにしません。
`JapaneseExpander::expand()` を直接呼んだ場合だけ、超過を `ExpansionError` で通知します。
元の綴りはこの件数に含みません。省略した長音を一つ補うたびにコスト5を加え、
元の綴りと同じ順位根拠にはしません。
明示的なマクロン・サーカムフレックスの長音綴りは追加コスト0です。
かなへ変換した後の連続母音を `ー` へ置き換える限定経路も持ちます。
たとえば `biiru` は「ビール」へ到達しますが、`biru` は「ビル」を優先します。
促音を一打ち落とした `gakou` は「がっこう」、拗音を大書きした `shiyou` は
「しょう」へコスト4で到達します。正確な「がこう」「しよう」はコスト0のまま先に並びます。
かな側の変種は一語につき同種の変更を最大2か所、全種類合計32経路まで生成します。
長音記号への置換には一か所ごとにコスト2を加えます。
永続化やJSON/TOMLへの変換はホスト側の責務です。

## 辞書分割

`DictionarySegmentation::TWO_PART` は、ローマ字変換後の読みを、左右とも二文字以上の
ちょうど二語へ分割します。短い入力で候補が爆発しないよう、既定では読みが七文字以上に
なってから分割し、この閾値は `min_reading_chars` で変更できます。完成入力は辞書完全一致、
未完のローマ字入力は既存の辞書前方一致として評価し、分割境界には追加コストを付けます。
既定は `NONE` で、CLI の Migemo モードは `TWO_PART` を明示的に有効化します。各片の辞書値数と
一つの読みに対する結合結果数には独立した上限があり、超えた場合は `ExpansionError` になります。
`DictionarySegmentation::LATTICE` は比較用の opt-in 方式です。辞書trieを読み順に辿り、
既定では二語から四語までと一文字の構成語を許し、完成文字列の直積を作らず共有DAGとして
QueryCompilerへ渡します。状態数・辺数・各片の辞書値数を独立に制限します。七文字の
短入力ガードは同じで、`min_reading_chars` を明示しない限り短い複合語へ広げません。
CLI の既定は実corpusでの誤提示比較が終わるまで `TWO_PART` のままです。

## 確定ローマ字区間の cache

入力が伸びる間に確定したローマ字区間だけを再利用する bounded cache も比較できますが、
`RomajiTable` の既定では無効です。短い入力ではlockとprefix複製の費用が上回ったため、
現在はベンチ用の `with_incremental_cache(true)` でのみ有効化します。未確定の `n`、`sh`、
促音carryはcache対象にせず、追加入力ごとに再解釈します。

## 内部の共有と上限

`Engine`, `Source`, `Snapshot`, `QueryProgram`, Item 本体は内部共有に `Arc` を使います。
Coordinator が Store の唯一の writer で、worker には不変 Item を共有します。
Storeは候補ID順の不変chunk列も保持し、検索開始時にはその列を `Arc` で共有します。
通常の追加・更新・削除では変更が入ったchunkだけを作り直し、大量のAtomic置換では
一度だけ全列を作り直します。実行中workerは旧列を使い、結果受信時には現行Item版を
確認します。
一つのItem内でstem・name・path・parent・extensionが同じ原文の部分範囲であり、
単独正規化と文字・語境界・原文rangeが完全に一致する場合は、原文とPreparedCharの
不変storageを共有し、各fieldにはoffset viewだけを保持します。field ID、value index、
field cost、ローカルbyte rangeは独立したままです。表示用文字列はItem IDではなく、
非UTF-8のOS名は従来どおり `OsString` の候補IDで区別します。
全 Item の評価キャッシュは `Score` と制限情報を保持し、表示対象のMatchEvidenceと
Highlightは候補版・クエリ版ごとに共有して進捗公開で再利用します。`Engine::set_result_limit`
は評価済み候補を再検索せずに表示上限を変え、追加された候補だけをトレースします。
DP 行バッファは worker ごとに再利用され、公開済み
Snapshot と Item revision は後続更新で変更されません。Compiler は展開文字列の一覧を
保持せず callback から prefix arena へ直接挿入し、Aligner は到達中の状態だけを処理します。
上限は `EngineConfig::{query_limits,store_limits}` で設定できます。入力は検索用
前処理より先に検証され、DP 上限などに達した Item は Snapshot の `limitations`
に理由を残します。`Coverage` と Source の `Loading`/`Ready`/`Failed` は独立です。

## rank_hint

`Item::rank_hint` は、検索の `Score` が完全に同じ候補だけを並べ替える任意の事前値です。
大きな値でも完全一致・接頭辞・補正などの順位区分やcostを越えず、最後は `ItemId` 順で
決定します。利用履歴やディレクトリ文脈を使うホストは値の上限・版・保存方針を管理して
ください。サンプルCLIは利用履歴を収集・保存せず、全候補の既定値0を使います。

## 入力を伸ばしたときの再評価

入力末尾を伸ばした次のqueryでは、直前に一致した候補を最大
`EngineConfig::query_extension_priority_limit`件だけ先に再評価します。Scoreや一致根拠は
再利用せず、新しいqueryで再計算し、残りの候補も必ず全件評価します。既定は64件、0で
無効化できます。削除・置換・backspace・match mode変更・辞書世代変更では再利用しません。
