# 対話型 CLI (`kasane`)

`kasane` CLI は、カレントディレクトリ配下のファイルを入力中に絞り込む
対話型のサンプルです。引数なしでは辞書を使わない fuzzy 検索になります。

```sh
mise exec -- cargo run -p kasane-cli
```

## ローマ字と読みで探す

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

## 明示別名

ライブラリから字体差、送り仮名、専門略語、同義語などの明示別名を登録する場合は、
`ManualRepresentationProvider::insert_full_mapping_for_item` で対象Itemを指定できます。
別名は自動生成せず、同じ原表記を持つ別Item、数字、否定を含む別の意味へ波及しません。
別名完全一致は読み完全一致より下、一般部分一致より上の独立した
`RankTier::ALIAS_EXACT`で、同じ別名はprovider信頼度と登録コストで順序付けます。
Alias根拠を持つ結果をCLIへ渡すと `[alias: provider confidence]` を付け、原文の
文字一致と区別します。このサンプルCLI自身は別名辞書を同梱・自動登録しません。

## 順位区分

単一語の順位区分は、stemの原文完全一致、正規化完全一致、検証済み読み完全一致、
明示別名完全一致、語境界での連続一致、接頭辞、一文字補正、一般部分列の順です。
このため`tamitti`では英字stem完全一致を先頭に保ち、その次に「たみっち」の密な
IME読みを置き、長いpath内の離れた偶然一致を下げます。これらは公開`RankTier`の
順序なので、tierの数値を永続化している利用者は版更新時に再生成してください。

## 生成読み

未知語の生成読みを試すライブラリ利用者は、検証済み読みとは別の
`GeneratedReadingKana` / `GeneratedReadingRomaji` として登録できます。生成読みは
信頼度50%以下、出力全体を覆う逆行しない原文対応を必須とし、完全一致でも
`READING_EXACT`へ上げず、第一段索引にも登録しません。CLIへその結果を渡すと
`[generated reading: provider confidence]`と表示します。対応検査は読みの正しさを
保証しません。このサンプルCLIは読み生成モデルを実行しません。

## 索引付き Engine の評価順

索引付きEngineでは、原表記の完全一致、読みの完全一致と二文字以上の読み接頭辞、
語境界・先頭型が明確な子音略記を第一段として先に評価します。一文字入力は原表記・読みの完全一致だけを
この段階へ入れ、広い接頭辞候補を大量に先行させません。第一段のうち選択性の高い候補を
評価し終えると、通常の進捗間隔を待たずに部分Snapshotを公開します。文字・n-gram由来の
広い候補と残りの全候補もその後に評価するため、最終順位を判断するときは同じquery revisionの
`Coverage::Complete`を待ってください。

## 英字のタイプミス補正

拡張子を除いたstemがASCII英字だけで、入力と候補がともに7文字以上の場合は、
余分な一文字、欠けた一文字、置換、隣接転置、重複入力のうち一操作だけを補正します。
補正はstem全体に対して行い、原文完全一致は常に上位の順位区分へ残します。6文字以下、
二操作以上、数字・記号を含む名前、引用した連続literal、name・parent・pathには適用しません。
たとえば `docuemnt` から `document` は探せますが、`v1.3` を `v1.2` と同一視しません。
ライブラリ利用時は `SearchProfile::identifier_typo_field` で対象フィールドを明示します。

## Migemo 辞書を使う

かなから漢字への Migemo 辞書展開も使う場合は compact 辞書を指定します。

```sh
mise exec -- cargo run -p kasane-cli -- \
  --dictionary /path/to/migemo-compact-dict
```

## ファイル名の読み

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

## 操作

入力編集には rustyline の Emacs モードを使います。上下キーまたは `Ctrl-P` / `Ctrl-N`
で候補を移動し、Enter で選択した相対パスを出力します。候補の一致位置は表示する
相対パス上で強調します。最初は上位20件を取得して10件を表示し、下へ進むと次の候補を
自動で取得します。11位以降でも、選択中のファイルが新しい候補に残る間は選択を維持します。Esc、`Ctrl-C`、空入力での
`Ctrl-D` は選択せず終了します。`Ctrl-A` / `Ctrl-E`、`Alt-B` / `Alt-F`、kill、yank、
undo など、その他の Emacs 風編集も利用できます。

## ファイルの探索

起動直後に入力画面を表示し、別スレッドで `.git`、`target`、`node_modules` を除外して
ファイルを幅優先で再帰探索します。同じ深さのディレクトリを先に巡るため、大きな一つの
ディレクトリへ潜って兄弟ディレクトリの登録が長時間遅れることを防ぎます。見つかった
ファイルは探索完了を待たずに小さな batch で現在の検索へ追加され、探索中は `scanning…`
と表示されます。シンボリックリンクは追跡しません。
初回探索の完了後に作成・削除・名前変更されたファイルの監視は行いません。stdin と stdout
の両方に端末が必要です。

## 診断用のトレース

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

## 一致理由の表示

一致理由を候補末尾で確認する場合は、詳細表示を有効にします。

```sh
KASANE_CLI_MATCH_DETAILS=1 kasane --dictionary /path/to/migemo-compact-dict
```

詳細は各AND語について `field=quality/reason` を示し、候補読み・別名・生成読みでは
provider名とconfidenceも付けます。例えば辞書展開は`dictionary exact`、候補読みは
`reading`、母音略記は`consonant abbreviation`、一般の編集は`typo`として区別されます。
parent/path一致も実際のfield名を表示します。表示は既存Evidenceだけから作り、別名の文字列を
原文に存在する一致として描画しません。環境変数がない通常表示ではこの詳細文字列を組み立てません。

## 検索フィールドと AND

各ファイルは stem、basename（`name`）、extension、直近の親ディレクトリ名、相対パスを
別の検索フィールドとして登録します。短いstem上の密な一致を優先し、extension、親、pathの順に
追加コストを付けます。extensionは末尾の一要素を登録し、`tar.gz`、`tar.bz2`、`tar.xz`等の
アーカイブ複合拡張子だけは複合形も登録します。先頭ドットだけの隠し名、末尾ドット、空の拡張子要素は
extensionにしません。snake_case、通常のcamelCase、`HTTPServer`のような頭字語から通常語へ
移る位置は、正規化後に推測せず元表記の語境界として評価します。意図的なpath略記は一般部分列として残し、
stemやextensionの密な一致より低い順位区分に置きます。

## 辞書分割と AND の集約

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
