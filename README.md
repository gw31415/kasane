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

`rustmigemo` は upstream の特定 revision に固定され、
既定 feature `migemo` で有効です。Migemo の compact 辞書は同梱しません。
標準ローマ字表と CLI に組み込む IPADIC のライセンス表示は
[THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) にあります。

## C ABI (`kasane-ffi`)

`crates/ffi` は検索エンジンを C ABI の静的ライブラリ `libkasane_ffi.a` として
公開します。関数と所有権の決まりは
[crates/ffi/include/kasane.h](crates/ffi/include/kasane.h) にあります。
Go からは [goda-kasane](https://github.com/gw31415/goda-kasane) 経由で使えます。

```sh
mise exec -- cargo rustc -p kasane-ffi --release --crate-type staticlib -- --print native-static-libs
```

## CLI

`kasane` CLI は、カレントディレクトリ配下のファイルを入力中に絞り込む
対話型のサンプルです。引数なしでは辞書を使わない fuzzy 検索になります。

```sh
mise exec -- cargo run -p kasane-cli
```

引数なしでも、標準的なローマ字入力をかなに変換し、漢字を含むファイル名に
付けた読みと照合します。たとえば `konkai` で「今回」を探せます。元の英字
入力もそのまま検索し、`go` のような完成した二文字以下の英単語はかなに変換しません。
単独の `n` と `sh` のような未完成のIMEキーだけは、最大32件の予測経路として扱います。
たとえば `kan` では確定した「かん」を先にしつつ、「かな」「かに」等も候補にできます。
次に `i` を入力して `kani` になれば「かに」へ確定し、古い「かん」の結果は表示へ戻しません。
候補の読みからは標準IMEの打鍵列を少数作り、`shkakinaika` のような長めの
ローマ字入力の抜けや打鍵ミスも限定的に照合します。短い入力と数字・記号を含む入力には
この打鍵訂正を適用しません。`shkakinaika` のように先頭が `sh` / `ch` / `ts` と
子音で続く入力は、ReadingRomajiの連続二母音省略だけを子音略記として扱います。
一母音だけの欠落や末尾文字の欠落は通常の `Typo` であり、別の費用・根拠です。
Migemoの入力側略記は辞書完全一致だけへ接続し、補正後の英字literalや単なるかな候補を
作りません。ReadingRomaji候補に通常の一文字訂正が成立すれば英単語からも下位候補が
出る可能性はありますが、原文の英字完全一致は上位の順位区分に残ります。
読みが登録された候補は `ko` のような短いローマ字接頭辞でも提示されます。
ライブラリから字体差、送り仮名、専門略語、同義語などの明示別名を登録する場合は、
`ManualRepresentationProvider::insert_full_mapping_for_item` で対象Itemを指定できます。
別名は自動生成せず、同じ原表記を持つ別Item、数字、否定を含む別の意味へ波及しません。
別名完全一致は読み完全一致より下、一般部分一致より上の独立した
`RankTier::ALIAS_EXACT`で、同じ別名はprovider信頼度と登録コストで順序付けます。
Alias根拠を持つ結果をCLIへ渡すと `[alias: provider confidence]` を付け、原文の
文字一致と区別します。このサンプルCLI自身は別名辞書を同梱・自動登録しません。
単一語の順位区分は、stemの原文完全一致、正規化完全一致、検証済み読み完全一致、
明示別名完全一致、語境界での連続一致、接頭辞、一文字補正、一般部分列の順です。
このため`tamitti`では英字stem完全一致を先頭に保ち、その次に「たみっち」の密な
IME読みを置き、長いpath内の離れた偶然一致を下げます。これらは公開`RankTier`の
順序なので、tierの数値を永続化している利用者は版更新時に再生成してください。
未知語の生成読みを試すライブラリ利用者は、検証済み読みとは別の
`GeneratedReadingKana` / `GeneratedReadingRomaji` として登録できます。生成読みは
信頼度50%以下、出力全体を覆う逆行しない原文対応を必須とし、完全一致でも
`READING_EXACT`へ上げず、第一段索引にも登録しません。CLIへその結果を渡すと
`[generated reading: provider confidence]`と表示します。対応検査は読みの正しさを
保証しません。このサンプルCLIは読み生成モデルを実行しません。
索引付きEngineでは、原表記の完全一致、読みの完全一致と二文字以上の読み接頭辞、
語境界・先頭型が明確な子音略記を第一段として先に評価します。一文字入力は原表記・読みの完全一致だけを
この段階へ入れ、広い接頭辞候補を大量に先行させません。第一段のうち選択性の高い候補を
評価し終えると、通常の進捗間隔を待たずに部分Snapshotを公開します。文字・n-gram由来の
広い候補と残りの全候補もその後に評価するため、最終順位を判断するときは同じquery revisionの
`Coverage::Complete`を待ってください。

拡張子を除いたstemがASCII英字だけで、入力と候補がともに7文字以上の場合は、
余分な一文字、欠けた一文字、置換、隣接転置、重複入力のうち一操作だけを補正します。
補正はstem全体に対して行い、原文完全一致は常に上位の順位区分へ残します。6文字以下、
二操作以上、数字・記号を含む名前、引用した連続literal、name・parent・pathには適用しません。
たとえば `docuemnt` から `document` は探せますが、`v1.3` を `v1.2` と同一視しません。
ライブラリ利用時は `SearchProfile::identifier_typo_field` で対象フィールドを明示します。

かなから漢字への Migemo 辞書展開も使う場合は compact 辞書を指定します。

```sh
mise exec -- cargo run -p kasane-cli -- \
  --dictionary /path/to/migemo-compact-dict
```

どちらの起動方法でも、漢字を含むファイルの stem・拡張子付きファイル名・直近の親ディレクトリ名に Lindera/IPADIC で読みを付け、
別のworkerで検索へ反映します。読みproviderの準備やqueue待ちの間も元のファイル名を
探索・検索でき、読みの登録後には現在の入力の結果も更新されます。読みの初期化や解析が失敗した
場合は画面にreading errorを表示し、元のファイル名の検索は続けます。解析器が読みを取得
できない未知の名前については、その読みを推測して登録しません。たとえば引数なしでも
`shoukakinaika` で「消化器内科」フォルダ内のファイルを、`konkai.txt` で「今回.txt」を探せます。
語の読みが取得できた場合は、`消化器nka` のように漢字表記と省略したローマ字を混ぜても探せます。
拡張子はそのまま照合し、ひらがな・カタカナの基本的な差は検索用正規化で吸収します。
長い名前は区間ごとに読みを付けます。解析予算や表現上限で一部を省いた場合は、
画面に `readings limited` と省いた区間・経路の件数を表示します。
読みproviderの全文・語単位、かな・ローマ字・混在表現のconfidenceと由来costは
`ReadingScoreProfile`へ集約し、その全値をprovider versionへ含めます。現在の既定値は
既存挙動を保つための未校正値で、実利用者の検索意図から推定した確率ではありません。
サンプルCLIに調整用引数は設けず、異なるprofileはベンチマークからのみ比較します。
探索・読み解析・画面更新を同時に進めるため、サンプルCLIの検索workerは利用可能な
CPUが2本以上でも最大2本に抑えます。ライブラリの`EngineConfig::default()`は従来どおり
利用可能な並列数を使い、組み込み側は`worker_count`で用途に合わせて指定できます。

入力編集には rustyline の Emacs モードを使います。上下キーまたは `Ctrl-P` / `Ctrl-N`
で候補を移動し、Enter で選択した相対パスを出力します。候補の一致位置は表示する
相対パス上で強調します。最初は上位20件を取得して10件を表示し、下へ進むと次の候補を
自動で取得します。11位以降でも、選択中のファイルが新しい候補に残る間は選択を維持します。Esc、`Ctrl-C`、空入力での
`Ctrl-D` は選択せず終了します。`Ctrl-A` / `Ctrl-E`、`Alt-B` / `Alt-F`、kill、yank、
undo など、その他の Emacs 風編集も利用できます。

起動直後に入力画面を表示し、別スレッドで `.git`、`target`、`node_modules` を除外して
ファイルを幅優先で再帰探索します。同じ深さのディレクトリを先に巡るため、大きな一つの
ディレクトリへ潜って兄弟ディレクトリの登録が長時間遅れることを防ぎます。見つかった
ファイルは探索完了を待たずに小さな batch で現在の検索へ追加され、探索中は `scanning…`
と表示されます。シンボリックリンクは追跡しません。
初回探索の完了後に作成・削除・名前変更されたファイルの監視は行いません。stdin と stdout
の両方に端末が必要です。

個別の探索失敗をローカルで調べる場合は、任意の段階トレースと追跡対象を環境変数で指定できます。
追跡対象は起動ディレクトリからの相対パス、またはその配下の絶対パスです。

```sh
KASANE_CLI_TRACE_PATH=/tmp/kasane-phase.ndjson \
KASANE_CLI_TRACE_TARGET_PATH='sub/目的.txt' \
  kasane --dictionary /path/to/migemo-compact-dict
```

トレースは指定ファイルの発見・登録・読み解析・評価・候補表示を時刻と状態で結び付けます。
ファイル名と入力本文はトレースへ書きません。候補診断は追跡を指定した実行だけで行い、
通常の速度測定には使いません。合成ファイルを使うPTY再生は
`scripts/bench_cli_pty.py --target-trace` で肯定例、`--expect-absent` を加えて
不一致例を調べられます。PTYのsampleには `cli_target_terminal_stage` と最終入力世代の
診断を載せます。raw traceの `representation_mask` のbit 1/2/4/8/16/32は
ReadingKana/ReadingRomaji/Alias/Typing/ReadingMixed/ReadingMixedRomaji、`query_term_masks` のbit 1/2/4/8は
literal/kana/辞書完全一致/辞書前方一致です。
節ごとの再照合は raw trace の `term_modes`（0 fuzzy、1 連続）、
`term_outcomes`（0 不一致、1 元表記、2 読みかな、3 読みローマ字、4 別名、
5 打鍵列、7 制限）、`term_interpretations`（0 なし、1 literal、2 かな、
3 辞書完全、4 辞書前方）と `term_typing_corrections` に記録します。
PTYのsampleではこれらを `term_evaluations_by_term` の名前へ展開します。
追跡対象にはquery開始からの `initial_scheduled_us`、優先batchに入った場合の
`priority_scheduled_us`、検索中に追加・更新された場合の `update_scheduled_us`、
Coordinatorが評価を受け取った `evaluation_received_us`、最初に結果Snapshotへ載った
`first_snapshot_us` も記録します。各値は同じItem版についてのみ返し、PTY sampleの
`engine_queue_kind` と二つの区間時間へ展開します。CLIの `hint_rendered` は描画用文字列への
包含であり、画面装置の描画完了時刻ではありません。

一致理由を候補末尾で確認する場合は、詳細表示を有効にします。

```sh
KASANE_CLI_MATCH_DETAILS=1 kasane --dictionary /path/to/migemo-compact-dict
```

詳細は各AND語について `field=quality/reason` を示し、候補読み・別名・生成読みでは
provider名とconfidenceも付けます。例えば辞書展開は`dictionary exact`、候補読みは
`reading`、母音略記は`consonant abbreviation`、一般の編集は`typo`として区別されます。
parent/path一致も実際のfield名を表示します。表示は既存Evidenceだけから作り、別名の文字列を
原文に存在する一致として描画しません。環境変数がない通常表示ではこの詳細文字列を組み立てません。

各ファイルは stem、basename（`name`）、extension、直近の親ディレクトリ名、相対パスを
別の検索フィールドとして登録します。短いstem上の密な一致を優先し、extension、親、pathの順に
追加コストを付けます。extensionは末尾の一要素を登録し、`tar.gz`、`tar.bz2`、`tar.xz`等の
アーカイブ複合拡張子だけは複合形も登録します。先頭ドットだけの隠し名、末尾ドット、空の拡張子要素は
extensionにしません。snake_case、通常のcamelCase、`HTTPServer`のような頭字語から通常語へ
移る位置は、正規化後に推測せず元表記の語境界として評価します。意図的なpath略記は一般部分列として残し、
stemやextensionの密な一致より低い順位区分に置きます。
Migemo モードでは、辞書に複合語全体がない場合にも、左右がそれぞれ二文字以上の二語へ
順序付きで分割します。例えば辞書に `しょうかき -> 消化器` と `ないか -> 内科` があれば、
`syokakinaika` から `消化器内科` へ到達できます。入力が二文字以下の間は辞書展開の候補爆発を
避けて literal 経路だけを検索し、三文字目から Migemo 展開を開始します。
IME の正規入力を優先したうえで、長めのローマ字の明確な母音抜けなどを有界に補います。
同じ辞書では `shkakinaika` からも「消化器内科」を探せます。空白で区切った語は AND、
引用符で囲った語は一つの値に連続一致、数字や ASCII 記号を含む語も連続一致です。
`report2026`の英字部分と数字部分を暗黙のANDへ分けることはしません。既存のANDは
別フィールド値への一致と語順の逆転を許すため、数字だけを守る分割の代用にならないためです。
複数のAND語は、一番弱い語の順位区分を候補全体の区分にし、異なるフィールド値へ
分散するごとに既定で12のコストを加えます。別フィールドへの一致自体は許可したまま、
同じstemやname内に密集した一致を優先します。完全一致した語が複数値へ分かれていても、
各語の完全一致区分は失いません。従来の単純な合計規則が必要なライブラリ利用者は
`SearchProfile::and_aggregation(AndAggregation::Sum)`を指定できます。一語の検索は
この集約設定の影響を受けません。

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
queryは `Engine::submit_query` で入力順に採番・enqueueし、返された`PendingQuery`を別の
blocking taskで待てます。後続queryのsubmit時点で古いコンパイルと検索はpreemptされます。
`Engine::set_query` は同じ経路で完了まで待つ同期用の薄いラッパーです。

辞書やローマ字設定を更新する場合は、新しい expander を構築して
`Engine::replace_japanese_expander` へ渡します。現在のクエリを新しい世代で再コンパイル
できた場合だけ差し替えを確定し、進行中の検索とキャッシュを更新します。

### 日本語入力のカスタマイズ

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

`ReadingVariants::COMMON` は `a/i/u/e/o` の長音綴りとマクロン・サーカムフレックスを
ローマ字変換前に候補化します。完全一致の綴りだけに限定する場合は
`ReadingVariants::NONE` を指定します。辞書なしのかな検索と Migemo は同じ綴り生成器を使い、
ユーザー定義ローマ字表にも適用できます。辞書なし検索では省略を一語あたり最大2文字、
通常7文字以上の入力に限り、`tokyo` のような拗音を含む5文字以上の入力も対象にします。
生成数が既定256件を超えそうなときは省略の上限を事前に下げ、元の綴りを残します。
Migemo は `max_generated_spellings` を超えた場合にコンパイルエラーを通知します。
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

入力が伸びる間に確定したローマ字区間だけを再利用する bounded cache も比較できますが、
`RomajiTable` の既定では無効です。短い入力ではlockとprefix複製の費用が上回ったため、
現在はベンチ用の `with_incremental_cache(true)` でのみ有効化します。未確定の `n`、`sh`、
促音carryはcache対象にせず、追加入力ごとに再解釈します。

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

`Item::rank_hint` は、検索の `Score` が完全に同じ候補だけを並べ替える任意の事前値です。
大きな値でも完全一致・接頭辞・補正などの順位区分やcostを越えず、最後は `ItemId` 順で
決定します。利用履歴やディレクトリ文脈を使うホストは値の上限・版・保存方針を管理して
ください。サンプルCLIは利用履歴を収集・保存せず、全候補の既定値0を使います。

入力末尾を伸ばした次のqueryでは、直前に一致した候補を最大
`EngineConfig::query_extension_priority_limit`件だけ先に再評価します。Scoreや一致根拠は
再利用せず、新しいqueryで再計算し、残りの候補も必ず全件評価します。既定は64件、0で
無効化できます。削除・置換・backspace・match mode変更・辞書世代変更では再利用しません。

## 構成

- `crates/engine`: 正規化、Compiler、DAG、Aligner、Store、Runtime
- `crates/engine-cli`: rustyline を使う対話型ファイル検索サンプル
- `crates/ffi`: C ABI の staticlib(`kasane_ffi`)
- `fixtures`: 順位と辞書の固定例

実測条件と再実行方法は [BENCHMARKS.md](BENCHMARKS.md) に記録しています。
検索の設計上の約束は [docs/DESIGN.md](docs/DESIGN.md)、未実装の項目と見送った案は
[ROADMAP.md](ROADMAP.md) にあります。
