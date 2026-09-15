# 日本語・ローマ字・英数字混在検索の改善実行計画

更新日: 2026-09-15

## 利用者価値と観測方法

カレントディレクトリ配下を探索中でも、利用者が入力した表記、読み、IME の打鍵列から目的のファイルへ早く到達できるようにする。今回の受入れ例は次の二つとする。

- `/Users/ama` で `tamitti` を入力すると、探索完了を待たずに `Downloads/たみっち.jpg` が登録され、長いパス中の偶然の部分列一致より上に出る。
- `/Users/ama/Documents` で `syokakinaika` を入力すると、辞書に複合語全体がなくても、`しょうかき -> 消化器` と `ないか -> 内科` の順序付き合成によって「消化器内科」を含むファイルへ到達する。入力途中の末尾は辞書の前方一致を使う。

検索失敗は、発見、登録、表現付与、候補生成、照合、順位・Top-K、表示のどこで起きたかを分けて扱う。`Coverage::Complete` は現在の Store スナップショットの候補走査完了だけを表し、ファイル探索完了や将来の読み付与完了とは混同しない。モデル内の完全な最終 Top-K として扱うには、さらに `Snapshot::limitations()` が空でなければならない。

## 変更しない検索契約

- 原入力の literal 経路を必ず残す。ローマ字、かな、英語を一つの文字列へ破壊的に正規化しない。
- 空白は既存どおり AND 語の区切りとする。空白なし複合語の分割は一つの語の内部で順序を保つ。
- 同一候補へ複数の解釈が到達しても、候補単位で最良経路だけを順位に使う。
- 候補生成や展開の上限へ達した場合は完全検索として扱わない。既存の QueryLimits と Snapshot limitations を観測可能にする。
- 表示する相対パスと、検索用の stem、file name、path を別フィールドにする。Item ID は OS ネイティブな相対パスのまま保持する。

## A・B・C の比較境界

| 構成 | この計画での役割 | 現時点の扱い |
|---|---|---|
| A: 入力側の辞書・クエリグラフ | 既存 RustMigemo を使い、長音候補と順序付き辞書分割をクエリ解釈として追加する | 二語分割を実装済み |
| B: 候補側の読み・別名 | 候補へ信頼できるかな・ローマ字読みを付け、literal クエリと照合する | provider interface、別キュー、複数読み、手で保証した fixture を実装。自動読み付与は provider の採否実験まで CLI へ入れない |
| C: ハイブリッド | A と B の候補 ID を共通スコアで評価する | fixture で和集合・補正の相互作用を確認済み。増分 Recall と誤一致、登録費用を測ってから本番採否を決める |

A の最初の辞書分割は、左右とも二文字以上の「ちょうど二語」に限定する。実 compact 辞書で `しょうかきないか` を全分割すると、二分割は9完成形だが、三分割は36,303、四分割は38,820,897完成形になり、長音候補と組み合わせた一般的な全分割は既存の4,096経路上限を大幅に越えることを確認したためである。さらに短入力では二分割だけでも候補が広がるため、既定では変換後の読みが Unicode scalar 七文字以上の場合だけ試し、閾値は設定可能にする。左右の辞書値は独立した上限内で取得し、直積は遅延して既存 callback へ渡す。callback が `false` を返したら直ちに停止し、内部上限へ達した場合は ExpansionError として明示する。入力途中では、RomajiTable が補完した読みに同じ二語分割を適用し、既存の前方一致コストを課す。

## 実行するマイルストーン

### M0: 失敗段階の確定 — discovered

- `tamitti -> たみっち.jpg` は実辞書上の解釈と固定 Store 上の順位には到達する。`/Users/ama` の深さ優先探索が大きな先頭ディレクトリへ潜り、`Downloads` の登録を飢餓させていた。
- `syokakinaika -> 消化器内科` は、`syokaki` と `naika` を空白で分ければ到達するが、現行 expander は語全体に対する辞書検索しか行わない。
- `shkakinaika` は一般的な入力訂正ではなく、候補側ローマ字読みの部分列経路または重み付きの脱字モデルが必要である。誤一致の基準なしに母音を一律追加・削除しない。

### M1: 発見順の公平化 — implemented

`crates/engine-cli/src/main.rs` のディレクトリ待ち行列を FIFO にし、同じ深さの兄弟ディレクトリを深い子孫より先に読む。除外ディレクトリ、symlink 非追跡、キャンセル、256 件単位の登録は維持する。兄弟階層の近いファイルが深いファイルより先に visit されるテストで証明する。

### M2: ファイル名フィールドの分離 — implemented

CLI の各候補を `stem`、`name`、`path` に分けた。CLI 用 SearchProfile は `stem < name < path` の field cost とし、短いファイル名上の密な一致を親ディレクトリ中の偶然一致より優先する。結果表示は常に `path` を使う。同じ照合文字列を三フィールドへ個別に置いた fixture で、コストが 0、2、8 の順になることも固定した。完全一致の順位区分はこの field 分離とは切り離し、複数語の意味を決めた後の別マイルストーンとする。

### M3: 順序付き辞書分割 — implemented

`crates/engine/src/japanese.rs` に、完全な読みをちょうど二つの辞書キーへ分割して候補表記を順序どおり連結する探索を追加した。`DictionarySegmentation::NONE` と `TWO_PART` を設け、汎用エンジンの既定値は `NONE`、対話 CLI の辞書モードだけ `TWO_PART` を明示的に使う。これにより入力側 A の有無を同じ QueryCompiler で比較できる。

今回の公開 API 追加を小さく保つため、完成入力は既存の `DictionaryExact`、入力途中は既存の `DictionaryPrefix` として登録し、分割境界コストを `Expansion::additional_cost` に加えた。経路由来を SearchResult まで保持する変更は後続の MatchEvidence で行う。

小辞書 fixture には `しょうかき -> 消化器` と `ないか -> 内科` だけを追加し、「消化器内科」全体の項目は追加しない。次をテストする。

- `syokakinaika` から `消化器内科` へ分割境界コスト付きの `DictionaryExact` で到達する。
- 入力途中から同じ候補へ分割境界コスト付きの `DictionaryPrefix` で到達する。
- 分割を無効化した基準構成では到達せず、語順を逆転した候補へは到達しない。
- callback 停止と既存 QueryLimits を迂回しない。

### M4: 同一評価器による A・B・C fixture — implemented for a small labelled corpus

同じ候補 ID、SearchProfile、Top-K 評価器を使い、14候補、主要4クエリ、正例7ラベルを固定した。小辞書には「消化器内科」全体の語を入れず、A は辞書・入力側補正、B は手で保証した候補側読み、C はその両方を使う。英字 stem 完全一致、長い偶然部分列、同音語、逆順、辞書外固有名詞、区切り付き複合語も候補へ入れた。`2mg`、`v1.2`、`C++` の保護条件は別の3クエリで試した。

全件結果上限16、表示 Top-K=3 とした固定 Store の実測は次のとおり。評価器は走査完了と制限事項なしを確認する。到達は表示上限16に正例が含まれる件数、Recall@3 は各クエリの正例割合の平均、MRR@3 は最初の正例の順位の逆数をクエリで平均した値である。公開 Snapshot API だけでは内部第一段の Candidate Recall@M をこの評価器で測れない。

| 構成 | 到達 / 7 | 平均 Recall@3 | MRR@3 | この fixture で落ちた正例 |
|---|---:|---:|---:|---|
| A | 6/7 | 0.750 | 0.750 | 辞書外の「桜町」 |
| B | 5/7 | 0.750 | 1.000 | 区切り付き「消化器・内科」を2クエリで取りこぼす |
| C | 7/7 | 1.000 | 1.000 | なし |

三構成とも `tamitti` で密な「たみっち」を長い偶然 path より上に置き、同音候補を排除せず、数字・符号の異なる候補を一致させなかった。初期 fixture の「A は `shkakinaika` に到達しない」という観測は M8 の入力側補正後には成立せず、A は分割された複合語にも到達する。イベント再生では、表記登録後・読み待ち時の検索完了は未一致、同じ query generation で読み到着後に一致し、削除済み候補への遅い読み更新は拒否された。これらは手保証読みと小辞書の比較結果であり、実解析器の精度、一般の増分 Recall、登録 p95 を保証しない。

### M5: 実例と回帰検証 — implemented

実 compact 辞書 `/Users/ama/Downloads/migemo-compact-dict` と対象ファイルの存在を確認してから、CLI の PTY で二つの受入れ例を確認した。

- `/Users/ama` の `tamitti` は、最終コードの探索中に観測した `2,328 matches · 42,624/43,008 checked · 384 remaining` の時点で `Downloads/たみっち.jpg` が1位、`.mov` が2位、長い英字 path の偶然一致が3位になった。その後も順位を維持した。
- `/Users/ama/Documents` の `syokakinaika` は探索完了後 `9 matches · 7,348 files` となり、「消化器内科」を含む七ファイルが先頭七件に並んだ。入力途中の `syokakinaik` でも同じ対象へ `DictionaryPrefix` 経路で到達することを fixture と実端末の両方で確認した。
- 実辞書で判明した短入力の爆発に対し、CLI は二文字以下を literal のみにし、三文字目から Migemo を開始する。二語分割は変換後の読み七文字以上から開始する。これにより `sy` の全体展開上限と `syokak` の二語分割上限を入力途中で踏まない。

## 続く改善スライス

以下は比較可能な小スライスとして実装した。外部解析器、圧縮索引、学習型補正の採用は、同じ正解付き corpus に対する品質差と費用を測って判断する。

### M6: P0 の検索契約と原文保持 — implemented for the current file search

- query を AND 節、literal 区間、保護する数字・記号、入力途中状態へ分ける `QueryPlan` を導入する。空白、引用、貼り付けた改行・不可視文字、重複語の意味を fixture で固定する。
- `2mg` と `20mg`、`v1.2` と `v1.3`、`C` と `C++` を無条件な fuzzy 同値にしない。数字・符号を含む span は既定で厳密に照合し、緩和する場合は別の解釈経路とコストを持たせる。
- OS 上の名前と候補 ID は `OsStr` / `OsString` 相当の損失しない表現で保持し、UTF-8 の検索表現と表示文字列を分離する。表示名で重複排除しない。
- NFC/NFD、全半角、互換文字の検索表現を原文と別に持ち、原文 byte range と書記素境界への由来を失わない。正規化一致を原文完全一致と同じ順位区分には入れない。

完了条件は、数字・符号・Unicode・不可視文字・非 UTF-8 名の仕様 fixture が通り、入力不正、候補未発見、表示不能を別の診断として観測できることである。

実装では `QueryPlan` が AND、引用した連続 literal、escape、未完入力、保護する数字・ASCII 記号を解析する。候補 ID は `OsString` に変更し、CLI は損失を伴う path 表現を検索専用にして、選択した元の OS パスを出力する。NFC/NFD と選択可能な互換正規化は原文に戻せる書記素範囲を保ち、原文 byte 完全一致を別順位区分にした。不可視文字は `CompileError`、不正な候補の由来範囲は `StoreError` として分ける。相互に異なる `2mg` / `20mg`、`v1.2` / `v1.3`、`C` / `C++` の回帰 fixture と非 UTF-8 ID fixture が通る。

### M7: B の候補側読み・別名パイプライン — interface and lifecycle implemented

- 候補表記を即時登録し、読み付与は別キューで行う。各派生表現に候補 ID / version、field / value、原文範囲、辞書・解析器の版、出典、信頼度を持たせる。
- 形態素解析器は一つの最良読みだけを保存せず、信頼できる複数読み、明示別名、ユーザー辞書、未知語 fallback を同じ interface で比較する。Lindera / Sudachi 系を採るかは、辞書の利用条件、登録遅延、未知の固有名詞・医学語の精度を実測して決める。
- 表記登録済み、読み付与待ち、読み付与済みを Source の探索状態とは別に通知する。辞書・規則の変更時は影響候補だけを再登録し、異なる版の表現を一つの snapshot で混用しない。

完了条件は、A と同じ候補・評価器で B の Candidate Recall@M、Recall@K、登録 p95、候補当たりメモリを測り、`syokakinaika`、複数読み、人名・地名・医学語、読み未知語の群別結果を出せることである。

`RepresentationProvider` と手入力の provider、語の原文範囲付き派生表現、8表現/候補の登録上限、独立した1024件キューを実装した。原文を先に登録し、遅れた仕事は候補 revision・source epoch・provider identity の条件付き更新で拒否する。探索状態と読み付与状態を snapshot で別に確認できる。管理中の provider を変更・無効化したときは、表示中と Atomic 置換の待機領域の旧読みを外し、commit 時にも現在の identity を確認する。通常の登録にも同じ identity 制約を適用する。provider 未登録の手保証読みは epoch 更新や Atomic 置換開始で維持し、旧候補を commit まで検索できる。キュー投入後は worker に渡す前から `Building`、投入失敗後は `Failed` と表示する。失敗した全 ticket の回復を追跡する台帳がないため、再投入後も `Failed` は保守的に残り得る。手保証読みの A/B/C fixture は M4 の同一評価器で比較した。Lindera/Sudachi の自動読み精度、登録 p95、群別 Recall、候補当たりメモリと B の内部 Candidate Recall@M は未測定であるため、CLI の自動読み付与は未採用。

解析器の比較候補は、現行 MSRV 1.85.1 と辞書配布条件を先に確認する。[Lindera の現行 manifest](https://github.com/lindera/lindera/blob/main/Cargo.toml) は 6.x 系を Rust 1.88 としており、その版は今の workspace へ入れない。[Sudachi.rs v0.6.11 manifest](https://github.com/WorksApplications/sudachi.rs/blob/v0.6.11/Cargo.toml) は Rust 1.74.1 で、[Morpheme API](https://github.com/WorksApplications/sudachi.rs/blob/v0.6.11/sudachi/src/analysis/morpheme.rs) は byte 範囲、読み、辞書外状態を返すため、限定的な比較候補にはなる。ただし依存解決後の locked MSRV build、実際の辞書 asset の [LEGAL](https://github.com/WorksApplications/SudachiDict/blob/develop/LEGAL)、未知の固有名詞・医学語の実測は未確認。正式採用や CLI の自動解析をこの情報だけで決めない。

### M8: 打鍵・ローマ字・読みの重み付き誤りモデル — bounded OSA and input fallback implemented

- 観測打鍵、意図したローマ字、かな読み、辞書読み、元表記を型の異なる層として保持する。原入力の literal 経路と、IME の正規規則を誤字補正より優先する。
- 挿入、削除、置換、隣接転置、重複、長音・促音・撥音、母音省略を、方向と入力方式を持つ重み付き操作として追加する。複数ローマ字経路を残したまま候補と共同評価し、各段階の 1-best で経路を捨てない。
- `shkakinaika` は候補側読み上の省略経路で救い、短い英字列全般から母音を破壊的に除かない。正しい入力の改悪率、正解なしクエリの誤提示率、同音語・英単語・短入力の難しい負例を採否条件にする。
- OSA、非制限 Damerau–Levenshtein、可変長誤りは定義適合テストで区別する。複数読みの最小値や方向付き総合コストを BK-tree の距離としては使わない。

完了条件は、`shkakinaika` を含む誤り種別ごとの Recall 改善が負例の悪化と応答予算に見合い、どの変換で一致したかを説明できることである。

候補側の `ReadingRomaji` に対し、入力方向の重み付き挿入・削除・置換・隣接転置・重複を予算付き OSA として共同評価する。入力側 A には正規 IME 経路を先に試す `TypoExpanding` を加え、長いローマ字入力の明確な母音抜けなどだけを有界に補う。`shkakinaika` は、候補に読みがない小辞書でも合成語へ到達し、実 compact 辞書付き CLI でも探索中に「消化器内科」を先頭に表示した。候補側の編集操作と双方の変換理由は `MatchEvidence` で追える。非制限 DL、任意の可変長誤り、形態素解析ラティス、全入力方式の混同行列は採用していない。少数 fixture の結果を一般の改悪率や Recall の保証とは扱わない。

### M9: 順位区分と一致根拠 — implemented

- `Score` を順位区分と区分内コストの辞書式比較へ変更し、最初は単一語の stem 原文完全一致を最上位として保護する。正規化完全一致、読み完全一致、prefix、補正、広い部分列を別の区分または明示コストに置く。
- 区分内は typing、roman、reading、lexical、gap、field、prediction の有界な特徴で評価する。同一候補へ複数経路が着いても最良経路だけを採り、境界加点や別名数を重複加点しない。
- `MatchEvidence` に query term、field / value、`InterpretationKind`、変換理由、辞書出典、原文範囲を残す。Top-K だけを同じ snapshot で再計算して範囲を復元できるようにする。
- 同点は候補 ID で決定的にし、入力伸長時は選択 ID を維持する。新しい情報による正当な順位変更と、固定データ上のちらつきを別に測る。

`Score` の原文 stem 完全一致、正規化完全一致、読み完全一致、一般一致を辞書式に比較し、区分内の field・gap・予測・入力補正・由来コストを最良経路で集約する。Top-K のみを同じ候補版で再照合し、元の語・書記素範囲と provider/変換理由を `MatchEvidence` に残す。同点は ID で固定し、CLI はクエリ伸長後も残る選択 ID を維持する。新しいクエリ送信中は古い世代の再照合を協調キャンセルし、送信番号の無効化と最後の Snapshot 書き込みを同じロックで直列化して古い snapshot の遅い公開を防ぐ。

### M10: 候補生成、動的更新、規模試験 — priority index and comparative benchmark implemented

- まず全走査を品質 oracle とし、n-gram、境界 signature、子音列、辞書 trie / FST の各索引を第一段候補生成として比較する。第一段の Recall@M が最終品質の上限になるため、下界を証明できない上限・ビーム・時間切れは近似として記録する。
- 静的な圧縮基底、可変な追加・更新層、tombstone を一つの corpus epoch として検索する。query generation、candidate version、辞書・規則・normalizer・ranking の版を snapshot に含める。
- 探索、読み付与、照合を別キューと予算にし、状態展開または候補 batch 境界で協調キャンセルする。前回 Top-K だけを次の候補集合には使わない。
- 1万件では無枝刈りに近い品質比較、10万件では全走査対二段階、100万件では索引更新・冷起動・再構築中ピークを測る。

optional `Engine::new_indexed` は原文・正規化 stem、接頭辞、境界略称、2/3-gram、候補の読み専用子音列と Migemo の稀な先頭文字を先行評価する。欠落候補も全件後続へ送るので、第一段で落ちた長い gap や未知読みを最終 Top-K から除外しない。索引は Store の確定変更だけに追随し、削除・更新・原子的置換の stale posting をテストした。小 corpus の Candidate Recall@M は索引ごとに測り、長い gap の first-stage miss を明示した。

NDJSON v2 ベンチは同一 corpus・Top-K で full scan / indexed の最終結果を1万/10万件の18件すべて同値と確認し、エンジン時刻とプロセス RSS を出した。100万件は一標本の規模 smoke で search・cancel・256件更新の同値を確認した。修正後の全一致 corpus では索引の登録は重く、10万件の初回結果・完了は全走査より僅かに早かった。100万件の一標本では初回結果が僅かに遅く、完了時間はほぼ同じだった。モードを別プロセスで測り直した一標本では full scan が1,936–2,120 MiB、indexed が2,153–2,183 MiB のプロセス RSS で、indexed の初回結果・完了は遅かった。実行間の時刻の揺れも大きく、プロセス RSS はモード別の追加メモリを直接表さないため、圧縮 FST 基底はこの段階で採用判断をしない。100万件の冷起動・再構築ピーク、実ファイルへの初回正解時刻、入力から描画までの p95 は未測定。現在の索引は可変 posting であり、圧縮基底を実装済みと扱わない。

### 評価と採否の共通条件

| 観測値 | 目的 |
|---|---|
| 表現到達率 | 正解へ至る読み・別名・変換経路が存在するか |
| Candidate Recall@M | 第一段候補生成で落としていないか |
| Recall@K / MRR / nDCG@K | 表示集合と順位の品質 |
| 正解なし誤提示率 / 正入力改悪率 | 補正による副作用 |
| 保護条件違反率 | 数字・符号・field 束縛を壊していないか |
| 初回結果 / 初回正解 / 最終結果の p50,p95,p99 | 入力から表示までの応答 |
| キャンセル応答、登録遅延、RSS と再構築ピーク | 動的運用の費用 |

暫定採否目標は、P0 fixture の違反 0、既知読み群の Candidate Recall@200 99%以上、Recall@20 98%以上、10万件で初回表示 p95 50 ms・最終表示 p95 150 ms・キャンセル応答 p95 10 ms とする。これは文献値ではなく比較試作の要求値であり、ハードウェア、辞書版、候補分布、warm / cold を固定して測る。固定 snapshot の品質試験と、発見・登録・読み付与を時刻付きで再生する試験を分ける。

初期の主経路として、全読み完成文字列の列挙、無制限な補正・分割、任意総合スコアでの BK-tree、埋め込みだけの検索、生成モデルによる毎キー入力の一意書き換え、前回 Top-K だけの再検索は採用しない。

## 検証コマンド

作業ディレクトリは `/Users/ama/kasane` とする。

```sh
mise exec -- cargo fmt --all -- --check
mise exec -- cargo test --workspace --all-features
mise exec -- cargo test -p kasane-engine --no-default-features
mise exec -- cargo clippy --workspace --all-targets --all-features -- -D warnings
mise exec rust@1.85.1 -- cargo check --workspace --all-features --locked
mise exec -- cargo bench -p kasane-engine --bench runtime
KASANE_BENCH_SIZES=1000000 KASANE_BENCH_SAMPLES=1 mise exec -- cargo bench -p kasane-engine --bench runtime
```

この差分では workspace all-features の CLI 16件、engine unit 118件、契約統合2件、品質統合4件、A/B/C 評価統合2件が成功した。engine no-default-features は unit 91件と契約統合2件が成功した。workspace 全 target の Clippy `-D warnings`、Rust 1.85.1 の locked check、fmt check、`git diff --check` も成功した。実辞書付き CLI では `/Users/ama/Documents` から `shkakinaika` を入力し、探索中の `9 matches · 512/7352 checked` 時点で「消化器内科」を含むファイルを先頭に観測し、探索完了後も先頭に残った。最終ビルドの `/Users/ama` から `tamitti` を入力すると、探索中の `66 matches · 8261/12032 checked` 時点で `Downloads/たみっち.jpg` が1位だった。最終ビルドの `/Users/ama/Documents` から `syokakinaika` を入力すると、探索中の `9 matches · 1024/7352 checked` 時点で「消化器内科」を含む候補が先頭に現れ、`9 matches · 7352 files` の探索完了後も並びを維持した。M5 の過去の観測と、今回の実端末・品質 fixture はそれぞれ別の証拠として記録する。benchmark v2 の1万/10万件は同値検証18件成功、100万件の一標本は3件成功した。ベンチの結果は [BENCHMARKS.md](BENCHMARKS.md) に記録した。

実辞書の検証では、辞書内容と RustMigemo の展開を確認せずにローマ字入力の成功を仮定しない。失敗時は、発見、登録、表現付与、候補生成、照合、順位・Top-K、表示の順に切り分ける。

## 再試行・取り消し

ファイル登録は元の OS 相対パスを安定キーにした upsert なので、再探索で重複 ID を作らない。読み付与の再試行は原文登録の revision・source epoch・provider identity を条件にする。provider 変更では古い派生表現を外し、索引は確定した Store 変更から再生成できる。この実装を取り消す場合は直前の `41cc97a` に戻せる。比較索引や外部 provider の採否はこの計画書の測定条件で決める。
