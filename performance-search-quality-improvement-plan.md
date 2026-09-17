# kasane の性能・検索品質改善計画

調査日: 2026-09-15。対象: 現在の main とサンプル対話 CLI、および kasane-engine。これは実装の採否を決めるための調査・実行計画であり、新方式の性能や一般的な検索品質を実証した報告ではない。前回列挙した改善点を、検索経路、発見・登録、実行時処理、索引・メモリ、評価・運用まで含める。

## 1. 現状と問題の境界

検索失敗を、(1) ファイル発見、(2) 原表記の登録、(3) 読み・別名の付与、(4) 第一段の候補優先評価、(5) 変換・照合、(6) 順位と結果上限、(7) 画面更新に分ける。第一段で早く評価されなかった候補は、現在は後続の全走査に入るため、最終結果からは除外されない。一方、読みがない候補や変換経路がない候補は、順位の調整では救えない。

コードで確認した状態:

| 領域 | 現行の事実 | 根拠 |
|---|---|---|
| CLI の検索起動 | 常に Engine::new_indexed。辞書なしは標準ローマ字→かな変換、辞書ありは RustMigemo と入力側 TypoExpanding。候補読みはどちらでも非同期登録する | [main.rs](crates/engine-cli/src/main.rs) の run、load_expander、discover_files |
| CLI の読み | Lindera/IPADIC は漢字を含むstem/name/直近parentを対象にし、512 byte超の値は書記素境界で最大32の区間窓へ分ける。stem最大8件、name/parent各最大3件、Item全体最大16件。ReadingKana/ReadingRomaji/未知漢字保持の混在経路を作り、未知の正読は推測しない。省いた区間や経路は画面で報告する | [reading.rs](crates/engine-cli/src/reading.rs)、[store.rs](crates/engine/src/store.rs) |
| 入力側誤りと候補側誤り | 辞書モードの TypoExpanding と、候補側ReadingRomaji専用の有界OSAが動く。CLI profileにも romaji_typo を設定し、短い入力と数字・記号を保護する | [input_typo.rs](crates/engine/src/input_typo.rs)、[rank.rs](crates/engine/src/rank.rs)、[main.rs](crates/engine-cli/src/main.rs) |
| 発見・読み付与 | ファイルは幅優先で列挙し、256件ずつ原表記を登録。読みticketは独立送出taskから容量1024のqueueへ渡す。満杯でも原表記探索を止めず、結果は短いbatchで公開する | [main.rs](crates/engine-cli/src/main.rs)、[enrich.rs](crates/engine/src/enrich.rs) |
| 検索中の更新 | 同じ query generation の Snapshot に原表記と遅れて到着した読みを反映。Coverage と SourceState と RepresentationState は別の状態 | [runtime.rs](crates/engine/src/runtime.rs)、[search-quality-plan.md](search-quality-plan.md) |
| 優先索引 | 原文・正規化 stem、接頭辞、境界略称、読みローマ字子音、文字、2/3-gramを使い、上位最大512件程度を先行評価。漏れは全走査で補う。可変 BTreeMap/BTreeSet posting であり、圧縮基底ではない | [index.rs](crates/engine/src/index.rs) |
| 結果公開 | 各 query の評価キャッシュを消去し、Store の候補 Arc 配列を再作成。公開ごとに評価済みキャッシュを走査し、結果上限50件の Top-K を選び、表示対象を再照合して根拠とハイライトを作る。CLI 表示は10件、検索ループは活動中8 ms間隔で起床 | [store.rs](crates/engine/src/store.rs)、[runtime.rs](crates/engine/src/runtime.rs)、[main.rs](crates/engine-cli/src/main.rs) |
| 検索契約 | literal 経路、AND、引用、数字・記号の保護、原 OS 名の ID、原文ハイライト、同点 ID 順、キャンセルと世代管理をすでに持つ | [README.md](README.md)、[plan.md](plan.md) |

既存の [BENCHMARKS.md](BENCHMARKS.md) は、Apple M3/macOS の release profile で、主に英字 literal の全一致候補群を測った。10万件・3標本の中央値は full scan が登録351.5 ms、初回結果11.7 ms、完了88.9 ms、indexed が登録520.7 ms、初回結果11.2 ms、完了86.0 msだった。別プロセスの100万件一標本では indexed の初回結果・完了が遅かった。これらは初回正解・端末描画・読み付与・冷起動・混在 corpus の数値ではない。少数標本の p95/p99 や、RSS 差を索引だけの費用と解釈しない。

既存の受入れ観測として、実辞書付きの tamitti → たみっち.jpg、syokakinaika / shkakinaika → 消化器内科、IPADIC の候補読みを使う konkai → 今回.txt は成功している。これは対象例の成功であり、未知名・医療語・正解なし入力の一般的品質を保証しない。A/B/C の手保証読み corpus は14候補、正例7件と小さい。[search-quality-plan.md](search-quality-plan.md)

## 2. 外部調査から使える根拠と適用範囲

| ID | 一次資料・公式資料 | 本計画に使う知見 | kasane で未確認の部分 |
|---|---|---|---|
| R1 | [Kaji, LPED, EMNLP 2023](https://aclanthology.org/2023.emnlp-industry.24/) | 日本語のローマ字化を一意に決めず、複数経路のラティスで誤入力の距離を扱う | 実証は検索ログの訂正ペア抽出。動的 Top-K、CLI の速度と Recall を保証しない |
| R2 | [Brill–Moore, ACL 2000](https://aclanthology.org/P00-1037/) | 誤入力モデルを文字列片の対応まで拡張できる | 日本語・IME・パス検索での重みは移植できない |
| R3 | [Takaoka ほか, Sudachi, LREC 2018](https://aclanthology.org/L18-1355/) | 日本語複合語の分割粒度と正規化を比較対象にできる | 最良の形態素解析が最良の検索表現とは限らない |
| R4 | [Lindera 公式ドキュメント](https://lindera.github.io/lindera/) と [ユーザー辞書・N-best のCLI説明](https://lindera.github.io/lindera/lindera-cli/commands.html) | ユーザー辞書、解析モード、複数解析を候補読みの比較方式にできる | 固定している Lindera 6、辞書 asset、固有名詞の精度、登録遅延は実測・ライセンス確認が必要 |
| R5 | [Unicode UAX #15](https://www.unicode.org/reports/tr15/) と [UAX #29](https://www.unicode.org/reports/tr29/) | 正規化と表示書記素境界を別契約として扱う | 読み・漢字の原文対応は Unicode 規則だけでは得られない |
| R6 | [Mohri–Pereira–Riley, WFST 2002](https://research.google/pubs/weighted-finite-state-transducers-in-speech-recognition-3/) | 型を分けた変換の合成・共有グラフ・遅延探索の設計基礎 | 汎用 WFST への移行がこのコードで高速になる根拠ではない |
| R7 | [Broder ほか, 二段階検索/WAND, CIKM 2003](https://research.ibm.com/publications/efficient-query-evaluation-using-a-two-level-retrieval-process) | 安い候補生成と正確な再評価、スコア上界による枝刈りの比較対象 | 任意のDAG照合スコアや読み・補正に、そのまま WAND の上界を使えない |
| R8 | [Rust fst Map API](https://docs.rs/fst/latest/fst/map/struct.Map.html) | 静的語彙を圧縮・mmapして検索できる。不変で更新層が別途必要 | 読みラティスの汎用重み付き変換器ではなく、posting 構造も別途必要 |
| R9 | [Rust std::fs::read_dir](https://doc.rust-lang.org/std/fs/fn.read_dir.html) | ディレクトリ内の返却順は保証されない | 幅優先でも巨大な一ディレクトリが兄弟の到着を遅らせる程度は実測が必要 |
| R10 | [notify 公式 API](https://docs.rs/notify/latest/notify/) | 初回探索後の変更通知を取り込む候補 | バックエンドごとの差と取りこぼしを再走査で補う設計が必要 |
| R11 | [Criterion.rs 公式 API](https://docs.rs/criterion/latest/criterion/) | 小さな照合器・索引・正規化を反復測定する選択肢 | end-to-end 端末遅延や動的イベント再生を Criterion だけでは測れない |
| R12 | [Microsoft Research, LambdaMART 概説](https://www.microsoft.com/en-us/research/publication/from-ranknet-to-lambdarank-to-lambdamart-an-overview/) | 関連度付き課題と特徴が十分集まった後の学習順位の候補 | 現在の小 corpus から学習順位の一般化はできない |
| R13 | [Nakano–Kaji, 読み推定の対応検査, EMNLP 2025](https://aclanthology.org/2025.emnlp-industry.40/) | 将来、未知語の生成読みを提案する際に原文対応・脱落を検査する根拠 | 対応が存在しても正しい読みの保証ではない |
| R14 | [nucleo-matcher の照合 API](https://docs.rs/nucleo-matcher/latest/nucleo_matcher/struct.Matcher.html) と [nucleo Snapshot API](https://docs.rs/nucleo/latest/nucleo/struct.Snapshot.html) | 一般 fuzzy finder の照合費用、結果位置、段階的 Snapshot の比較器 | Migemo、読み出典、OS ID、動的削除まで満たす証拠にはならない |
| R15 | [fst の Levenshtein automaton](https://docs.rs/fst/latest/fst/automaton/struct.Levenshtein.html) と [levenshtein_automata API](https://docs.rs/levenshtein-automata/) | 少数の単位編集で静的語彙を絞る比較方式 | 長いパス部分列、読み変換、任意の方向付き重みを自動で扱えない |
| R16 | [SymSpell 参照実装](https://github.com/wolfgarbe/symspell) | 辞書語の少数編集候補を削除キーから作る比較方式 | 宣伝上の速度値を本システムの性能根拠にせず、長いパス全体の代替にしない |
| R17 | [RapidFuzz の Damerau–Levenshtein/OSA 説明](https://docs.rs/rapidfuzz/latest/rapidfuzz/distance/damerau_levenshtein/index.html) | 転置を含む距離の定義と適合テストを分ける | 任意の検索Scoreや複数読み最小値の距離性は別問題 |
| R18 | [rustfst Lazy Compose API](https://docs.rs/rustfst/latest/rustfst/algorithms/compose/struct.ComposeFst.html) | 複数変換を遅延合成する試作の候補 | 状態爆発、由来範囲、協調キャンセル、更新構造の適合は未確認 |

学術・ライブラリの性能値は、この製品の採否目標へ直接転記しない。採用判断は同一候補・同一検索契約・同一評価器を使った差分で行う。

技術の置き場所も先に限定する。LPED風の経路比較と重み付き変換は、打鍵/かな/読みの変換経路を保持するための候補である。Levenshtein automatonやSymSpellは、短い辞書語の補正候補を作る比較器になる。一般的なファイル名・パスの部分列照合と原文ハイライトは別の検証が必要である。n-gram、境界署名、子音列は第一段の優先順位には使えるが、現在の長いgapや補正経路を安全に除外する条件ではない。BK-treeは距離の公理が確認できた粗い索引に限定する。例えば読み集合A={a}, B={a,b}, C={b}の要素間最小距離はA-B=0、B-C=0、A-C=1となり、三角不等式を満たさない。現行の方向付き誤り費用・フィールド加点を含む総合Scoreもそのまま距離とは扱わない。

## 3. 比較に共通の評価基盤

最初の実装スライスは計測である。固定スナップショット試験で照合器の品質と費用を測り、イベント再生試験で発見・原表記登録・読み到着・更新・削除・キャンセルの時間差を測る。基準器は小 corpus では上限に触れない全走査とし、候補生成だけ、順位だけ、読み provider だけを切り替えられるようにする。元の Item ID、候補版、query generation、Source epoch、辞書・解析・規則・normalizer・順位版を結果と診断に残す。

評価課題は手保証の仕様 fixture、実名に近い正解付き課題、入力方式を明記した合成誤入力、動的イベント再生の四層に分ける。同じファイルの別名、接頭辞、誤字派生を train/test の両側へ漏らさない。必須の正例は tamitti、syokakinaika、shkakinaika、konkai、通常の英字略記、IME別綴り、未完入力、未知漢字を挟む混在名。難しい負例は長い英字パスの偶然一致、同音語、逆順語、短い英単語、読み誤登録、正解なし、2mg/20mg、v1.2/v1.3、C/C++、NFC/NFD、全半角、非UTF-8名、複数AND語が別フィールド値へ分かれる例とする。人名・地名・医学語・未知表記・未知読み・複合語未知を別群で集計する。

記録する値は表現到達率、第一段 Candidate Recall@M、最終 Recall@K/MRR/nDCG@K、正解なし誤提示率、正入力改悪率、数字・記号の保護違反、ハイライト原文範囲の正確さ、初回結果/初回正解/完了、入力から描画までの p50/p95/p99、キャンセル応答、発見遅延、読み待ち・解析時間、索引更新費用、peak RSS と内訳割当量である。候補到着による正当な順位変化と、固定集合上のちらつきは別に数える。完全性には Coverage::Complete、空の limitations、発見完了、読み付与完了をそれぞれ確認する。未来に到着する候補を含む Top-K は保証対象にしない。

既存の [runtime ベンチ](crates/engine/benches/runtime.rs) は継続するが、英字全一致だけで採用を判断しない。1万/10万/100万候補で、選択性が低い・高い課題、日英混在、長いパス、短入力、読み到着、更新、cold/warmを追加する。モードは別プロセスでも測り、モード順を入れ替え、CPU・RAM・OS・release設定・辞書版・worker数・平均/最大名前長を固定記録する。小さな関数は Criterion 等で別測定し、端末の end-to-end は PTY の入力時刻と描画完了を直接記録する。三標本の percentile を製品目標達成とは扱わない。

既存の [search-quality-plan.md](search-quality-plan.md) が示す p95 初回表示50 ms、最終表示150 ms、キャンセル10 ms は暫定試験目標であり、ユーザーが指定した性能要件ではない。実機と課題を固定してから可否を判定し、速度向上のために候補を切った場合は同時に Recall と打切り状態を報告する。

## 4. 検索経路と読みの改善

以下の Q 番号は「品質に効く可能性がある実装案」である。各案は仕様 fixture、正例・難負例、追加処理時間・表現数を同時に比較する。

| ID・優先 | 問題と実装案 | 比較・完了条件 |
|---|---|---|
| Q01 P0 | CLI provider の ReadingKana に加え、出典・原文範囲付き ReadingRomaji/打鍵列を少数作る。IME の ta+mi+tt+i、shi/si、chi/ti などを一意な標準綴りに固定せず扱う。CLI profile に有界 romaji_typo を接続する。最初は制御した少数経路、必要なら共有ラティスに進む | 手保証読みと実 provider の両方で補正種別ごとの到達を確認。通常英語の誤一致、短入力、数字・符号の改悪なし。表現8件制限が経路漏れを起こすならグラフ方式へ進む |
| Q02 P0 | Migemoの compact 辞書指定は残し、候補側IPADIC読みと入力の標準ローマ字→かな変換を独立させる。引数なしでも辞書語の漢字展開をせずに konkai→こんかい→今回へ到達できる方式を比較する。RomajiTable を migemo feature 配下から外し、辞書なしの標準変換を汎用化する | 辞書なしでも literal を残し、短い英単語を勝手にかな化しない。辞書あり/なしの起動費用・短入力の誤提示と no-default-features の契約を測る |
| Q03 P1 | Linderaの一つの解析だけに依存せず、明示別名・ユーザー辞書・複数解析を同じ RepresentationProvider で比較する。辞書固有名詞・医学語・連濁・熟字訓・複数読みは語単位で管理する | 既知読み/未知読み/辞書外群の到達率、候補当たり表現数、登録p95。辞書・assetの版とライセンスを確認 |
| Q04 P1 | 未知漢字が一語あると全文読みを作れないので、既知読み＋未知区間の原表記＋既知読みを順序付き混在表現にする。未知漢字の正読を捏造しない | 消化器X内科、固有名を挟む例、原文範囲、負例を確認。混在経路の順位は「推定読み完全一致」と表示しない |
| Q05 P1 | 読み対象をstemから必要なname、直近の親ディレクトリへ広げる。親名の解析結果を共有する。基本的なひらがな・カタカナ差は既定の検索正規化で吸収されるため、同じ内容の派生表現は重ねない | basename/stem/parent/extension別の到達率、登録時間、メモリ。検索フィールドと原文範囲を混同しない |
| Q06 P1 | 512 byte超のstem/name/parentとstem8件・追加フィールド3件・Item全体16件の表現上限による漏れを減らすため、長い名前は原文範囲付き区間に分け、表現は先着順でなく被覆率・信頼度・検索価値で選ぶ | 上限に触れた件数と、末尾側の語でのRecall。切り捨ては limitations または読み状態へ理由を残す |
| Q07 P1 | 表記・かな・打鍵列を異なる層として保持し、複数ローマ字経路の共同照合を小さく試作する。原literalとIME正規規則を残し、1-best変換で失う経路を復活させる | R1の適用仮説として1-best/N-best/共有グラフを比較。品質増分に対するクエリ構築・照合時間・状態数を測る |
| Q08 P1 | 長音省略 ou/oo/ei/ee、促音、小書きかな、撥音 n/nn/n' と未完 n を別の重み付き変換として追加・校正する | syokakiとshoukakiを救い、ビル/ビールや kani/kan'i を安易に同値化しない |
| Q09 P1 | 既存の「ちょうど二語・左右二文字以上・読み七文字以上」の入力側辞書分割を、辞書trieと分割ラティスの遅延探索と比較する。三語以上や短い構成語も必要箇所から扱う | 全完成文字列の直積列挙はしない。分割別Recallと状態数、短入力の爆発、逆順への誤一致を測る |
| Q10 P1 | sh、n、未完の辞書語の保留状態を持ち、確定区間のみ再利用する。予測接尾辞は削除誤りと別コストにする | 入力接頭辞ごとの初回正解時刻と、追加入力で解釈が変わる例の整合性 |
| Q11 P1 | 二文字以下のMigemo停止による遅れに対し、実在候補のかな/ローマ字接頭辞索引から早期提示する | 短い英字・同音語の誤提示率、初回正解時刻。原literal完全一致を守る |
| Q12 P1 | ReadingRomaji専用訂正に加え、英語識別子用の限定編集経路を比較する。文字挿入・削除・置換・転置・重複を短語・保護spanへ無制限に適用しない | 正入力改悪率、正解なし誤提示率、数字/符号保護違反を採否条件にする |
| Q13 P1 | 子音略記と偶発的な脱字を別の入力理由・コストで扱い、ReadingRomaji由来の子音索引と共同評価する | shkakinaika と長い英単語の難負例を比較。略記を英字パス全般へ適用しない |
| Q14 P2 | 旧字体・異体字・送り仮名・専門略語・明示同義別名を信頼度付き索引として試す | 別名由来を表示し、異なるファイルIDや数字・否定の意味を同一視しない |
| Q15 P2 | 入力方式が分かる評価データが揃ったら、QWERTY・かな・フリック別の混同コストと可変長の誤り片を比較する | R2をモデル候補として扱い、実ログ由来の群別Recallと誤提示で採否。入力方式不明なら一般コストを維持 |
| Q16 P2 | 未知語に生成読みを使う試作は別経路とし、原文との対応検査と明示的な低信頼度を付ける | R13の限界を守り、人名の正読を保証と表示しない。辞書・ユーザー別名で救える割合を先に測る |

Q01とQ02は接続不足の解消として先に試す。Q07・Q09の大きなグラフ変更は、制限済み経路で現実の正解がどれだけ落ちるかを確認してから進む。BK-treeに現在の複数読み最小コストや方向付き総合スコアを直接入れない。OSA、非制限Damerau–Levenshtein、可変長モデルは定義上も結果も分けて測る。

## 5. 順位・フィールド・表示の改善

| ID・優先 | 問題と案 | 比較・守る条件 |
|---|---|---|
| R01 P1 | 複数AND語では一語の完全一致順位区分が働かない。全語被覆、最悪品質、同じフィールド値への密集度、stem/name/pathのまとまりを使う集約規則を比較する | 明示ANDは複数フィールド値でもよい。引用した一語と空白なし複合語は一つの値内で順序を守る。foo fooの意味を固定 |
| R02 P1 | stem全文の原文/正規化/読み完全一致、語単位読み一致、接頭辞、補正、一般部分列を区別してコストを校正する | tamitti.jpg の原文完全一致と、たみっち.jpgの密なIME読み、偶然長いpathの順位関係を固定。辞書の経路が多い候補に重複加点しない |
| R03 P1 | 現行の読み信頼度90/88%と固定由来コスト180/230は未校正。明示別名、既知辞書読み、曖昧解析、未知区間を別特徴として実課題で調整する | provider間で同じ尺度へ校正。少数fixtureだけで最適値と主張しない |
| R04 P1 | basename、stem、extension、親ディレクトリ、パス境界を仮想フィールドとして比較する。camelCase/snake_case/頭字語境界は元表記由来とする | 意図的なパス略記を残し、長いpathの偶然一致は抑える。複合拡張子と除外規則を仕様化 |
| R05 P1 | report2026などの混在語を、必要なら保護する数値/記号区間と曖昧な文字区間に分ける | 2mg/20mg、v1.2/v1.3、C/C++を改悪しない。現行の連続厳密経路も保持 |
| R06 P1 | MatchEvidenceを任意の詳細表示に接続し、読み、辞書分割、子音略記、誤字補正、親path一致を示す | 原文の文字一致がない別名へ偽の文字ハイライトを作らず、元書記素範囲を使う |
| R07 P2 | 利用履歴・ディレクトリ文脈を有界な補助スコアとして試す | 原文完全一致、数値/記号保護、同点ID順を覆さず、履歴なしの基準を維持 |
| R08 P2 | 関連度付き実課題が十分集まれば線形/木/ペア比較の学習順位を評価する | 第一段候補集合を固定して再順位付けだけ比較。候補生成の漏れを学習器の効果に混ぜない |

原文字列、OSネイティブID、Unicode正規化由来、書記素境界は順位・表示変更でも保持する。互換正規化や同音語を原文byte完全一致の区分へ入れない。否定や医学上の極性は文字列一致と意味同一視を分ける。

## 6. 発見・登録・読み付与の性能

| ID・優先 | 現行の負担と案 | 実測・正しさの条件 |
|---|---|---|
| P01 P0 | IPADIC初期化の後に発見が始まる。原表記探索とprovider初期化を並行し、読み待ちだけ別状態にする | 起動→最初の原表記、起動→最初の正解を比較。初期化失敗でも原表記を検索可能にし、読み失敗を明示 |
| P02 P0 | 読みキュー満杯時のblocking enqueueが発見を止める。Store内に未処理のID/revision/epoch ticketを管理し、workerが引き取る方式、または独立した短いticket送出workerを比較する | jobを静かに捨てず、原表記upsertと発見を進め、終了・キャンセル・stale削除・provider変更も正しい。Itemの二重clone量を測る |
| P03 P0 | 読み結果とRepresentationStateの更新が1候補単位。候補ごとの条件付きrevisionを保ったまま、結果upsert・状態・進捗を短い時間窓または件数でbatch化する | 原文の即時登録は維持。読みの初回正解時刻、writer待ち、表示ちらつき、stale更新拒否を測る |
| P04 P1 | 読みworker 1件の解析が遅い群で待ち行列が伸びる。検索用CPUを確保した小poolとworkerごとの解析作業領域を比較する | 登録p95、検索p95、RAM、キャンセルを同時に測る。解析器の内部作業領域を無条件に共有しない |
| P05 P1 | 同じstemを別ファイルで繰り返し解析する。stem＋辞書版＋ユーザー辞書版＋読み規則版でcacheし、原文範囲は各候補へ張り替える | cold/warm、cache命中率、ピークRAM、版変更時の無効化を測る |
| P06 P1 | 幅優先でも巨大な一ディレクトリの列挙中は兄弟が待つ。ディレクトリごとの巡回処理量、または少数の並列列挙を比較する | std::fs::read_dir の順序を仮定しない。ファイルFD数、I/O費用、各深さの初回登録時刻、停止応答を測る |
| P07 P1 | blocking待機と終了時のキュー全件処理が遅くなり得る。キャンセル可能なticket待機、未開始ジョブ破棄、起動中ジョブの協調停止を導入する | 古いqueryの検索結果は公開せず、読みjobはItem/epoch条件を守る。入力を終了した時のjoin時間を測る |
| P08 P2 | 起動ごとにファイル探索と読み解析をやり直す。原OS名とファイルメタデータ、辞書/規則版に基づく永続cacheを比較する | 更新/削除/名前変更/権限変更で旧候補を出さない。cold/warmの初回正解とcache検証費用を測る |
| P09 P2 | 探索後に新しいファイルを監視しない。notifyで変更を検知し、イベント欠落時は範囲再走査で再同期する | このCLIを常時実行する用途に価値があるか先に測る。イベントだけを完全な台帳と扱わない |
| P20 P1 | Q05で親名の形態素解析は共有できたが、同じ親読みの正規化文字列・原文span・PreparedCharが各ファイルに重複する。完全に同じフィールド値・provider版・表現種別・由来・コストを有界に共有する方式を比較する | 更新・削除・辞書変更後に旧表現を再利用しない。Item IDや表示名は共有しない。payload集計は共有Arcを一度だけ数え、10万件のRSS・登録時間・照合時間を対案と比較する |

P02のticket方式では、workerが必要な原文を引き取る際にItem revisionとSource epochを再確認する。Storeの rehydrate API は元フィールドの再構成に使えるが、読み付与に必要な原文範囲・provider版の保持量も測る。[store.rs](crates/engine/src/store.rs)、[enrich.rs](crates/engine/src/enrich.rs)

## 7. 検索実行・公開・メモリ

| ID・優先 | 現行の負担と案 | 実測・不変条件 |
|---|---|---|
| P10 P0 | Snapshot公開ごとに評価済みcache全体を再走査する。候補版付きの差分で評価件数・一致件数・limitationsを更新し、Top-K用の順序構造も増分更新する | 削除時に次点を昇格し、同点ID順を保つ。毎イベントの結果を既存全再集計のoracleと同値検証 |
| P11 P0 | 公開ごとに表示Top-Kを再照合する。query generation、Item revision、profile/規則/辞書版をkeyにMatchEvidence/ハイライトを保持し、進捗だけの公開では再利用する | 原文・候補版の変更後は旧rangeを使わない。trace失敗時のlimitationも更新 |
| P12 P1 | CLI表示10件に対しEngine result_limit既定50件。表示数、選択維持、追加取得の余裕を測って上限を調整する | 11位以下にある選択中IDや更新後の繰上がりを失わない。描画/trace時間の差を測る |
| P13 P1 | queryごとにStore全候補のArc配列を作る。Store変更時に共有の候補順スナップショットを再構築する方式、または安定したchunk列を比較する | immutable SnapshotとAtomic置換の意味を守り、更新時の複製ピークを含めて測る |
| P14 P1 | 入力変更時に評価cacheを全消去する。確定したAND節の結果、辞書照会、許容的な探索フロンティアだけ再利用する | n/sh の保留で追加入力により解釈が変わる例を検証。前回Top-Kだけを次回候補へ使わない |
| P15 P1 | 完全一致・連続literal・ASCIIなど安い経路に専用fast pathを比較する。一般DAGは必要な候補へ残す | 小規模基準器とのScore/根拠の同値、非ASCII、保護span、複数ANDを検証 |
| P16 P1 | AND節を入力順に評価する。安く不一致を見つけやすい節から試す | 全節を満たす意味と、各節の最良経路/フィールド値束縛を保つ。順序で順位が変わらない |
| P17 P1 | stem/name/pathと正規化文字列の複製量を測り、共有の原文バッファとoffset付きの検索ビューへ移す方式を比較する | fieldごとのコストと原文byte rangeを保ち、非UTF-8 IDを表示文字列で同一視しない |
| P18 P1 | 利用可能CPU数を検索worker数とする既定を、読みworker・I/O・端末描画と同時に調整する | p50だけでなくp95/p99、登録、キャンセル、RAMを測り、OS別に固定値と比較 |
| P19 P1 | CLIの8 ms活動中pollをSubscription通知やcondvarで起こす方式と比較し、必要な描画だけcoalesceする | 新queryと遅い読み到着を取り逃がさない。アイドルCPU、入力→描画p95、表示ちらつきを測る |
| P20 P2 | 最終Top-Kより悪い到達コストの安全な下界が作れる状態だけ枝刈りする | 順位区分と残りの最大bonusを下界へ含め、全走査oracleと同値。安全でない近似予算はlimitationsへ記録 |

P10は全走査そのものとは別の費用である。進捗公開は一定量で間引かれているが、原表記や読みの更新でも公開される。各公開のcache走査時間とTop-K再照合時間を別に計測し、実測した支配項から着手する。[runtime.rs](crates/engine/src/runtime.rs)

## 8. 第一段索引と規模構造

| ID・優先 | 改善案 | 品質・費用の採否 |
|---|---|---|
| I01 P1 | かな読み・ローマ字読みの原文範囲付き完全一致/接頭辞索引を追加する | 辞書なし短入力と日本語混在の初回正解を測る。provider更新/削除のpostingを掃除 |
| I02 P1 | 各索引段階の固定件数とposting ID順から、希少度、名前での密度、全AND節との整合に基づく優先候補選択を比較する | Candidate Recall@M、初回正解、先行候補の照合時間を同時に測り、最終全走査Top-Kを保つ |
| I03 P1 | CLIが常にindexedを使う状態をfull scanとの自動選択へ変える候補を評価する | 1万/10万/100万、全一致/少数一致/正解なし/日本語、登録費用で選択域を決める |
| I04 P1 | BTree postingを内部整数ID・連続配列・圧縮bitmap/postingへ変える比較器を作る | 更新・削除・Atomic置換の費用、追加byte/候補、first correct、完了、再構築peakを測る |
| I05 P1 | 原表記postingと読み・別名postingを別層にし、読み到着時は派生索引だけ差分更新する | stale表示なし、Source epochとprovider generation一致、writer待ちと更新割当量の減少 |
| I06 P2 | 最終走査を安全な索引必要条件で削減できるモデルだけ比較する。部分列・長音・補正・未知読みがあるときは安易に除外しない | 全経路について必要条件または最終Scoreの上界/下界を証明。証明外の制限は近似扱い |
| I07 P2 | 安定した大規模語彙を静的FST/圧縮基底、追加更新を小可変層、削除をtombstoneで管理する | fstは不変語彙構造で汎用WFSTではない。cold start、更新、再構築中peak、100万件RSSを測る |
| I08 P2 | nucleo等を一般的な英字fuzzy照合の比較基準に使う | 原文ハイライト、数字/記号、AND、候補更新/削除、読み一致の意味を同条件で評価 |

第一段の候補数M、Kは候補ID単位で数える。異なる読み・辞書経路が同じ候補を何度出しても加点しない。学習順位や再照合で第一段の漏れを救えないので、最終除外へ切り替える前に Candidate Recall@M と近似状態の表示を固定する。

## 9. 診断・運用・品質維持

| ID・優先 | 実施内容 | 完了条件 |
|---|---|---|
| E01 P0 | 発見、原表記登録、読み付与、候補優先評価、照合、順位、描画の時刻・件数・脱落理由を別々に記録する | 目的ファイルが出ない一例を七段階のどこで失ったか説明できる |
| E02 P0 | runtimeベンチへ混在・少数一致・正解なし・短入力・長path・読み到着を追加し、固定snapshot/イベント再生を分ける | 同一結果と、A/B/C・索引有無の費用を同じ課題で比較できる |
| E03 P0 | 初回結果、初回正解、最終完了、入力から端末描画完了を分けて測る | PTYの時刻付きreplayでp50/p95/p99を出し、CPU/OS/辞書条件を記録 |
| E04 P1 | 実providerによる人名・地名・医学語・複数読み・未知表記/未知読みの群別正解付き corpus を用意する | 小fixtureの一般化をせず、辞書/解析器の変更によるReachabilityを比較 |
| E05 P1 | 正しい入力を補正で壊す率、正解なし誤提示率、数字/記号/Unicode/field束縛の違反を測る | P0仕様 fixtureは違反0。訂正採用は改善と副作用を並記 |
| E06 P1 | 辞書、原文、PreparedChar由来範囲、索引、cache、worker作業領域、Snapshotの割当量を分ける | RSSだけで索引費用を主張せず、cold/warmと再構築中peakを報告 |
| E07 P1 | 高速入力、発見、読み更新、削除、provider交換、Atomic置換、キャンセルをイベント再生する | 旧query/候補版/辞書版が再表示されず、待ちキューが最後まで収束する |
| E08 P1 | 読みticketを成功、未知読み、対象外、制限、登録拒否、provider失敗、再試行待ちで管理する | Failedの保守的な残留と、完了を誤表示する事象を分ける |
| E09 P1 | 既存 [search-quality-plan.md](search-quality-plan.md) のA/B/Cと外部解析器の記述を、実装済み/CLI接続済み/測定済みの三状態に整理する | 計画間に「CLIへ自動読みを入れない」と導入済みの矛盾を残さない |
| E10 P1 | 辞書、ルール、normalizer、順位設定の版変更ごとのcache無効化範囲を設計する | 同じSnapshotで別版表現を混用せず、不要な全再登録も避ける |
| E11 P2 | 利用者の同意がある実検索課題・選好・入力方式を集め、合成課題と分ける | プライベートなファイル名やクエリを無断で外部送信・ログ保存しない |

E09はこの計画を実装に移す際に行う。既存計画の歴史的な測定と受入れ例を消さず、現行コードの状態に合わせる。

## 10. 実行順と各段階の出口

| 段階 | 実装・比較の単位 | 次へ進む条件 |
|---|---|---|
| M0 計測 | E01–E03、E06–E07を追加。既存のfull scan、indexed、辞書あり/なし、読みあり/なしを同一課題で測る | 初回正解と描画時刻、発見と読み待ち、publish内訳、候補メモリを説明できる |
| M1 検索接続 | Q01–Q02、I01の最小形を実装。IME経路とReadingRomajiを有界に比較 | konkaiと読み由来の誤字群で到達増分を確認し、英字・短語・保護条件の副作用を測る |
| M2 到着処理 | P01–P03、P07、E08を実装し、P04–P06を比較 | 読みキューが満杯でも原表記探索が進み、ticketを失わず、読み後に同じqueryが更新される |
| M3 公開費用 | P10–P13、P19を独立に比較 | snapshotごとの再集計・再trace・O(N)配列構築の費用が測定上減り、全再集計oracleと同値 |
| M4 読み範囲 | Q03–Q06、Q16、P05、E04を比較 | 固有名詞・未知語の群別Reachabilityとメモリ/登録p95のParetoを示せる |
| M5 入力品質 | Q07–Q15、I02を小さな方式から比較 | 各誤入力群のRecall増分と正入力改悪・誤提示・展開状態数を説明できる |
| M6 順位 | R01–R06、必要ならR07–R08を固定候補集合で比較 | tamitti等の順位関係、複数AND、保護条件、ハイライトの仕様を保つ |
| M7 規模 | P14–P20、I03–I08、P08–P09を用途に応じて比較 | 10万/100万件のp95/p99、cold start、更新、peak RAM、Candidate Recallを同時に報告 |
| M8 採否整理 | E09–E11と計画書/READMEの現行状態を更新 | 採用方式と見送った方式の効果・費用・残る検索漏れが第三者に再現可能 |

各段階では一つの意味変更を一度に比較する。登録や索引を速くしても正解を第一段から落とすなら採用しない。逆に品質向上が小さく、登録待ちやRAMが大きく増える方式は限定用途へ留める。すべての正解が固定Kへ入ること、読み情報がない未知漢字名の正読、未到着候補を含む最終順位、無制限の曖昧さを固定時間で完全探索することは保証対象外とする。

## 11. 最初のレビュー可能な作業

M0ではまず [runtime.rs](crates/engine/src/runtime.rs) の query開始・Store候補配列生成・priority選択・worker評価・publish再集計・Top-K traceへ時刻と件数を入れ、[main.rs](crates/engine-cli/src/main.rs) の発見・登録・読み待ち・検索Snapshot取得・repaintに対応する時刻を付ける。[runtimeベンチ](crates/engine/benches/runtime.rs) には、少数一致の実名相当 corpus、正解付き日本語混在入力、読み到着イベントを追加する。まず既存のbaselineと同値のまま新しい観測値を出し、その結果でM1・M2・M3の順序を微調整する。新しい測定を実行するまでは、この計画の「速くなる」「Recallが上がる」は検証仮説として扱う。

## 12. 実行状況（2026-09-15）

M0のエンジン段階別計測は `db9bafc` で実装済み。Snapshotに候補配列生成、priority選択、worker照合時間の合計、最後の公開におけるcache走査・Top-K選択・trace・公開準備時間と件数を付けた。`cargo test --workspace` と no-default-features のエンジン単体テストを通し、1,000件のrelease smokeで両モードの最終Top-Kが一致した。

今回の計測スライスでは、既存の全候補一致課題を変えずに、少数一致・正解なし・短入力・手保証の日本語読みを加えた `sparse_mixed` と、未登録読みが後から到着する `reading_arrival` をruntimeベンチへ追加した。1万件・3標本の少数一致課題では18比較すべて最終Top-Kが一致し、`konkai` の初回正解観測中央値はfull scan 4.435 ms、indexed 0.199 msだった。途中Snapshotは通知の集約で観測されない場合があり、これは最初の公開時刻の保証ではない。結果は手保証読みの固定fixtureに限る。今回の1,000件・1標本のrelease smokeでも10比較の最終Top-Kが一致した。

CLIには環境変数 `KASANE_CLI_TRACE_PATH` で任意に有効化する件数・時間だけの段階トレースを追加した。発見、原表記登録、読みprovider初期化と解析、キュー投入・終了待ち、query準備、Snapshot取得・公開、repaint APIを記録する。最終query世代のSnapshotには既知・評価済み・一致・読み待ち件数を記録する。トレースはファイル名や入力内容を記録せず、件数上限と破棄件数を持つ。1,000雑音ファイル・5標本の観測中央値は英字typed 11.256 ms、実辞書の `konkai` bracketed-paste 10.431 msであり、トレースなしの小fixtureのPTY出力時刻に限る。

PTY再生スクリプトは既存CLIを引数なしで制御端末上に起動し、最後の打鍵またはbracketed-pasteから目的候補を含む出力バイトまで測る。辞書あり/なし、探索完了待ち/即時入力、入力形態を同じ一時fixtureで指定できる。`--cli-trace` 指定時は最終入力世代・全世代・発見/読みのglobal段階を分けて報告する。辞書あり/なし各1標本・100雑音ファイルのrelease smokeでは目的候補がPTYに出て、最終Snapshotの既知/評価済み101件、一致1件、読み待ち0件、trace破棄0件を記録した。これも画面装置の描画完了ではない。再生中、`readline`終了後に外部printerの受信口が残るとCtrl-C終了が待つ事象を確認し、editorをjoin前に解放した。

続いてruntimeベンチに `event_replay` を追加した。入力接頭辞の高速送信、同一query中の原表記追加、読み到着、provider交換と旧出力拒否、再読込、削除、Atomic置換のstage/commitと旧producer拒否、辞書expander交換によるquery/dictionary版更新、別queryでの旧結果除去を11時点で再生する。各時点で候補ID、Coverage::Complete、limitationsなし、版、ackと可視化までの時間を確認し、full scan/indexedのScore付きTop-Kを比較する。1万件・1標本の既存課題を含むrelease実行では21比較が一致した。これは手入力読みの逐次エンジン再生であり、実ファイル探索、並行して満杯になる読みキュー、CLI画面の再生は含まない。

M0のメモリ計測として `Engine::memory_diagnostics()` を追加した。共有Arc候補を二重に数えず、原文/派生文字列、PreparedChar、原文由来span、Store、索引tracking/key/posting、cache、待ちjob header、最新Snapshot、報告可能なexpanderの保持ペイロードをオンデマンドで集計する。runtimeベンチの `KASANE_BENCH_MEMORY=1` で登録後・検索後・各イベント時点を出し、通常の速度実行では走査を省く。10万件・別プロセス各1標本の登録後に計上したペイロードはfull scan 174.41 MB、indexed 215.81 MB、indexedの索引tracking 33.80 MB、posting 6.80 MB、key 0.80 MBだった。RSSは204,640/333,824 KiBで、差を索引だけへ帰属させられない。Atomic commit後に1件へ減ってもindexedのtrackingが4.72 MB残る。この測定当時はBTree node、allocator管理領域、古いSnapshot、実行中workerとchannel、RustMigemo内部を部分集計へ含めず、辞書容量は未報告として扱った。

割当要求の実測にはruntimeベンチの任意feature `bench-heap-profile` で `dhat` を接続した。`KASANE_BENCH_MEMORY=1` と併用すると、登録前・shutdown後と各メモリ時点で、Rust global allocatorへの要求に基づく生存byte、開始からの最大byte、累計byte、割当回数を出す。call-site付きprofileは既定で無視対象の `target/bench-heap-<PID>.json` に置き、`CARGO_PROFILE_BENCH_DEBUG=1` なら原文行が得られる。100件・1標本のrelease smokeでは、PreparedChar、検索workerの評価buffer、索引BTree nodeの割当箇所を確認した。profileは速度を変えるため通常の時間比較へ混ぜず、full scan/indexedのメモリ差は別プロセスで調べる。この小標本を10万件のpeak推定へ外挿しない。

1万件・full scan/indexed別プロセス・各1標本のprofiler実行では、登録後の生存割当要求は18.59/30.20 MB、計上済みペイロードは17.45/21.70 MB、RSSは41,216/70,544 KiBだった。検索までのglobal peakは20.32/31.88 MBで、indexedのprofileではglobal peak時の `IndexedEntry` BTree leafだけで3.07 MB、ほかに索引挿入・文字postingの割当箇所が見える。これは計測用allocatorによる1標本であり、RSS差すべての原因や通常実行の性能値にはできない。小さなAtomic stageではglobal peakが増えなかった。1万件の両モード同時profiler実行では、event replayの11時点を含む12件のScore付きTop-K比較が一致したが、割当値はprocess全体なのでモード別費用には使わない。

大量置換の共存費用を見るため、runtimeベンチに任意課題 `atomic_rebuild` を追加した。旧候補と同数の候補を同じID・異なるtitleでAtomic stageし、commit前は旧検索結果を維持、commit後は旧語0件、新語1件に切り替わることを確認する。1万件・別プロセス・各1標本のprofiler実行では、旧検索完了後から全件stage後の生存割当要求がfull scan 20.04→38.51 MB、indexed 31.60→50.07 MBとなり、commitで20.25/31.84 MBへ戻った。開始からの最大要求byteはstageで38.66/50.22 MB、commit中に38.90/50.46 MBとなった。stageしたPreparedItemは旧原表記・旧索引と共存し、可視索引への登録はcommit時に行われる。1万件の通常release両モード実行は、検索、stage前後、commit、新語検索の5つのScore付きTop-K比較が一致した。この1標本は実規模のp95やallocator以外を含むRSS peakを保証しない。

候補単位のE01診断を最小形で追加した。`Engine::diagnose_candidate(ItemId, QueryRevision)` は、現在のStoreへの登録、Item revision、sourceと読み状態、登録された派生表現の種類、各AND節の保持された入力解釈種別、現在queryの評価cacheにある不一致/一致/制限、全候補評価後の順位、最新Snapshotの表示順位・Coverage・limitationsをオンデマンドで返す。順位計算は通常のpublishと同じScore・rank hint・ID比較を使い、queryが更新された場合は旧世代の診断を拒否する。手保証A/B/C fixtureでは `sakuramachi` のAは「登録済み、入力側はliteralとかな経路を保持、辞書の桜町経路と候補読みはなく、評価済み不一致」、BはReadingRomajiを持ち順位0と区別できた。遅れて読みが到着する同じ候補は不一致から一致へ変わり、結果上限1件では一致したrank 1/2を表示外と識別した。CPU資源上限による評価エラーも不一致へ分類しない。診断は一致候補でcacheを走査するため、毎打鍵・全候補に対して呼び出すものではない。

候補診断へ全AND節のmatcher probeを追加した。通常のscoreは最初の不一致節で停止するが、診断は同じ `best_field` を各節へ再適用し、節ごとにFuzzy/Contiguous、最良の元表記・派生表現への一致、literal/かな/辞書解釈または打鍵補正、不一致、処理制限を返す。通常のcacheやworkerのItem当たり記録量は増やさない。固定fixtureで `alpha beta` に対する `alpha gamma` は第1節だけ元表記literal一致、第2節不一致、`2mg` に対する `20mg` はContiguous節不一致、Aの `sakuramachi` は節不一致、BはReadingRomajiのliteral経路で節一致と区別した。診断は保持済みグラフと候補を再照合するため、候補に必要な正しい読みが何だったか、捨てた辞書経路や個々の文字操作のどこで失われたかを自動で証明しない。

indexedのquery開始時と同じStore版が続く場合だけ、診断時に決定的な第一段索引照会を再実行し、対象IDが優先batchへ入ったか返す。Store版が変わった場合は過去の優先選択を再構成できないので「不明」とする。700件のroot文字decoy、密な `abc` 候補、長いgap候補のfixtureでは、密な候補が優先batchに入り、長いgapは入らなかったが、両方とも後続全走査で一致して表示された。優先ID集合を検索完了後まで保持しないため、通常検索に診断用の候補集合メモリを追加しない。これは固定課題の候補ID単位の観測であり、実provider群のCandidate Recall@Mや初回正解時刻ではない。

CLIのE01には、`KASANE_CLI_TRACE_TARGET_PATH` で指定した一つのroot相対OS名だけを追う任意のtarget eventを追加した。`KASANE_CLI_TRACE_PATH` のローカルNDJSONにファイル名・query本文は含めず、発見、batch登録、読み対象判定とenqueue、対象ItemIdのprovider解析、現在queryの候補評価・順位・優先batch所属、Snapshotへの掲載、rustyline hintへの包含を時刻でつなぐ。診断イベントには表示順位、読み表現のbit mask、AND節ごとの入力解釈mask、節別matcher結果、source読み状態、limitationsを入れ、検索中のStore版変更では過去の優先所属を不明にする。対象の新しいItem版が初めて掲載された時、または発見と読み待ちが収束した時だけオンデマンド診断を呼び、各batchのComplete Snapshotで重いcache走査を繰り返さない。対象別の重い診断を呼ぶ前にrepaintをキューへ送る。通常トレースと検索には候補別cache走査を追加しない。schemaは `kasane.cli-phase-trace.v2` とし、旧count eventは同じ内容で残した。

100雑音ファイル・各1標本の追加CLI/PTY課題では、`alpha beta`→`alpha gamma.txt` は `model_unmatched` と第1節matched_original/第2節unmatched、同じ入力→`alpha beta.txt` は両節matched_originalで `pty_visible`、`2mg`→`20mg.txt` はContiguous節unmatched、実辞書の `konkai`→`今回.txt` はReadingKanaへのKana解釈一致として読めた。これは節別routeのsynthetic検証であり、欠けている読みや辞書語を推定した結果ではない。

対象別診断の時間もtarget eventへ記録した。repaintを先にキューへ送った後の100雑音ファイル・各1標本では、AND一致のhintイベントが診断完了より先に到着しても、後の診断でrank 0を確認できた。1万雑音ファイル・literal対象・1標本では最終Snapshotの既知/評価済み10001件、一致1件、診断呼出し1.266 ms、hintイベントの時刻171.944 msが診断イベント173.150 msより先だった。対象別診断がこのfixtureの初回hintを待たせないことは観測できたが、この1標本から実規模のp95や全candidate診断の費用は言えない。

100雑音ファイル・各1標本の実CLI/PTY合成課題では、literalの `needlemark.txt` は発見→登録→一致rank 0→Snapshot掲載→hint包含、辞書・実Lindera/IPADICの `konkai`→`今回.txt` は発見→登録→読みenqueue/解析→ReadingKana付き一致rank 0→掲載→hint包含だった。目的ファイルを実在させた `neverhit` の否定課題では、両モードとも発見/登録済み、辞書側は読み解析・登録済みでも照合不一致、Top-Kと表示ではないと区別できた。実在する `target/needlemark.txt` の除外ディレクトリ課題では、発見イベントも登録もなく、最終診断はNotRegisteredであり、脱落段階を発見と判定した。PTY再生器には `--expect-absent` と保守的な `cli_target_terminal_stage` を加えた。typed入力の再生では、候補行の `> needlemark.txt` を `> needlemark` の入力promptと誤認し、また打鍵中にPTY出力を読まないため出力bufferを詰まらせる事象を確認した。prompt全行照合と打鍵中の出力回収に修正し、最後の入力世代11で対象が評価・掲載・hint包含されることを確認した。これらはlocal syntheticの初回PTY byte時刻であり、画面装置の描画完了や大規模p95ではない。

追跡対象を設定しない通常段階トレースで、1000雑音ファイル・各5標本のrelease実行も行った。typed literalの最終打鍵→目的候補PTY byteはp50 12.325 ms、p95/p99 12.613 ms、辞書あり `konkai` pasteはp50 12.198 ms、p95/p99 12.199 msで、10件のsampleすべて `target_tracking=false`・target event 0件だった。対象別診断のcache走査はこれらの時間に入らない。5標本のp99は最大値に等しく、画面frame提示や実ユーザー入力分布の遅延を示さない。

索引優先候補の到着時刻を対象ID単位で測るため、`Engine::watch_candidate_timing` で明示した一候補だけのCoordinator時刻を保持した。query開始から、初期の全件schedule終了、優先batch投入、同一query中の追加・更新投入、評価結果のcache到着、最初の結果Snapshot swapまでをItem版付きで `CandidateDiagnostic.timing` に返す。対象外のqueryにはItemごとの時刻記録を追加しない。700 decoy＋密な候補＋長いgapの固定fixtureでは、密な候補に優先投入時刻があり、gapにはなく、どちらも評価到着と初回Snapshot掲載を得た。query開始後に追加した候補は更新投入時刻を持ち、同じIDの版更新では古い掲載時刻を消した。100雑音ファイル・各1標本のrelease CLI/PTY合成では、literal `needlemark` は優先投入16 μs→評価受信71 μs→Snapshot掲載135 μs、辞書あり `konkai`→`今回.txt` は7→70→76 μsだった。両方ともPTY表示まで確認した。これらのμsはEngine query開始起点のCoordinator時刻であり、CLI target eventの起動起点時刻、PTY byte時刻、画面frame描画完了と同じ起点ではない。1標本の速度優位は主張しない。

節別probeがCoordinator初期化時に取り出した実際のSearchProfileではなく、移動後の既定profileを参照していた点を修正した。異なる費用の2フィールドを持つfixtureでは、通常Scoreとprobeの最良費用がともに0になった。通常のcacheと結果を変更せず、診断だけを同じ費用体系にそろえる修正である。

`Engine::diagnose_candidate_counterfactual` を追加し、評価済みの一候補へ呼び出し側が提案した読み等の派生表現と、提案した別入力を非破壊で組み合わせる2×2照合を行う。現状、候補表現だけ追加、入力だけ変更、両方変更の各セルを同じQueryCompiler・SearchProfile・score matcherで採点し、不一致・Score付き一致・資源制限を区別する。提案表現は元フィールド範囲を検証し、query・Store・Item版と辞書世代を結果に付け、古いquery版と現行Item版が未評価の状態を拒否する。fixtureの `sakuramachi`→`桜町` では、仮のReadingRomajiまたは仮の漢字入力が各々単独で到達を作り、別の仮のかな読みとかな入力では両方を合わせた場合だけ到達した。実装済みMigemo＋TypoExpandingの入力側A経路でも、正解付き小辞書に桜町を含めない状態の現状は不一致、仮のReadingRomajiだけを足すと一致し、実Storeは不一致のままだった。counterfactual後もStore・評価cache・Snapshotは変わらなかった。これは提案文字列がmatcher内で十分かを示すもので、提案読みの正しさ、実providerによる登録可否、ユーザーの本当の意図を証明しない。APIはCoordinator上で一候補を複製し、必要なら仮入力を再コンパイルするオンデマンド診断であり、毎打鍵の通常経路へ入れない。

今回の検証では `cargo test --workspace --quiet` が全suiteで失敗0、`cargo test -p kasane-engine --no-default-features --test candidate_diagnostic -- --nocapture` が6件、`cargo test -p kasane-engine --test search_evaluation -- --nocapture` が3件通過した。`cargo clippy --workspace --all-targets --all-features -- -D warnings`、`cargo fmt --all -- --check`、`git diff --check` も通過した。`cargo build --release -p kasane-cli` 後の `scripts/bench_cli_pty.py --target-trace` による100雑音ファイル・各1標本の再生では、literal `needlemark` と実辞書付き `konkai`→`今回.txt` がともに `pty_visible`、評価はmatched、対象event破棄0件だった。新しい診断API自体はCLIの毎打鍵経路から呼んでいない。

M0のworker作業領域について、各検索workerが再利用する `ScoreScratch` のVec容量をprogress batch境界で `AtomicUsize` に記録し、`Engine::memory_diagnostics()` に合算した。boundedなjob/event channelは、宣言されたslot数×各payload型のサイズを別欄へ計上する。従来の待ちjob header欄に含めていたjob channel内の「現在件数×型サイズ」はslot容量と重複するため外した。これはslot payload容量の算術値であり、channel内部のsequence/allocator metadata、進行中の評価Vec、worker thread stack、古いSnapshotは含まない。100件・full scan・1標本のrelease memory smokeでは、登録後のchannel slot payload 38,912 byte、検索後のscratch容量 10,880 byteがJSONに出た。登録後scratchは0で、検索後は非0だった。この小標本から大規模値へ外挿せず、10万件を別processで直接測った。

現在のbuildによる10万件・辞書なし・full scan/indexed別process各1標本では、登録後の計上ペイロード174,449,043/215,844,450 byte、検索後181,721,143/223,116,550 byteだった。検索後のworker scratch容量は両モード17,408 byte、channel slot payloadは両モード38,912 byte、indexed trackingは33,795,400 byte、postingは6,800,000 byteだった。同時点のprocess RSSは224,864/352,816 KiBで、計上ペイロードとRSSの差にはBTree node、allocator管理領域、thread stack、古いSnapshot等も含まれ得る。この1標本と合成英字corpusだけでは辞書あり・実providerあり・多queryのcold/warmやp95を判断できない。

RustMigemo内部のフィールドは依存ライブラリから公開されないので、Engineの `dictionary_payload_bytes` は引き続き `None` を返す。別の `dictionary_memory` ベンチで実compact辞書を一つだけ読み込み、`dhat` のRust global allocator要求量を読み込み前・保持中・drop後に測る。`KASANE_BENCH_DICTIONARY_PATH` に辞書を設定し、`cargo bench -p kasane-engine --features bench-heap-profile --bench dictionary_memory` で実行する。`KASANE_BENCH_WARM_ROMAJI_TABLE=1` はローマ字表をprofiler開始前に初期化する。プロファイルは無視対象の `target/dictionary-heap-<PID>.json` に保存し、`scripts/summarize_dhat_dictionary.py` が保持されたcall stackに基づいて当該peakの割当を分類する。

2026-09-15の手元macOS・実辞書2,106,004 byte・冷/暖各1標本では、冷起動の読み込み後要求量3,469,955 byte、dropで解放された量3,426,700 byte、残り43,255 byteだった。暖起動では読み込み後3,426,700 byte、drop後0 byteとなり、差分は同じ3,426,700 byteだった。暖起動のglobal peak 5,532,704 byteでは、入力file buffer 2,106,004 byte、依存RustMigemoの主辞書2,586,756 byte、adapterが重複保持する安全なkey trie 839,944 byteと分類された。冷起動peakは5,575,959 byteで、同じ三分類に共有ローマ字表43,255 byteが加わった。暖実行のベンチ末尾に `dhat` 自身などのunclassified要求1,088 byteがあるため、末尾heap総量を辞書リークと解釈しない。これらはallocatorへの要求byteであってRSSでも`Vec`全capacityでもなく、Macの単一辞書・単一processの結果である。安全なkey trieの重複は保持量の約24.5%で、重複排除はP系の候補改善として測定比較する価値がある。ただしupstreamの未知key末端でのpanic hook出力を止める役割を保つ必要がある。

実探索と読み付与の重なりを確かめるため、CLI/PTY再生器にpromptの初回byte、入力送信、CLI trace上の最終入力時刻、対象の発見/登録/queue/解析の入力後差分、診断履歴、reading pending最大値を追加した。従来の再生器はpromptを得た後、PTYが20 ms静かになるまで古い描画を読み捨てた。1500件の漢字雑音では探索と読みの更新出力が約1.2 s連続し、その間入力を送らず、見かけの「immediate」課題が探索完了後の検索になっていた。読み捨てを10 ms以下の既存buffer回収に直し、prompt後すぐに入力を送るようにした。

幅優先探索で対象の発見順を雑音より後へ置くため、1500件の漢字雑音をroot直下、`late/deeper/今回.txt` を深い階層に置き、実辞書・実Lindera/IPADIC・`konkai` paste・start immediate・target traceの5標本をrelease CLIで再生した。prompt検知も、候補行ではなく空の入力promptの全行一致へ修正した。`--require-overlap` は最終入力より後に対象が発見、原表記登録、読みqueue投入、解析されたことと、読み付与済みの現行候補が表示されてreading pending 0へ収束したことを各標本で検査する。最終コードの5件すべて通過し、prompt初回byteは起動から7.372–7.809 ms、入力送信はprompt直後、対象発見はCLI最終入力から230.706–237.638 ms後、読み解析は1.023–1.052 s後、reading pending最大1026件・最終0件だった。最終Snapshotは1501件をすべて評価し、目的候補はReadingKanaへのKana解釈一致、engine queue種別は初期優先ではなくupdate、表示順位0だった。最終キー送信→対象を含むPTY byteは5標本p50 1,048,953 μs、p95/p99 1,059,873 μsで、5件のp95/p99は最大値に等しい。先行する同条件の5標本では最遅1.474 sも観測しており、実行順・OS cache等を固定しない比較には使えない。画面装置のframe完了や実ユーザー課題の遅延を示さない。

bounded読み捨て後の回帰確認では、探索完了後のliteral typed `needlemark.txt` と辞書ありpaste `今回.txt` を各1標本で再生し、どちらも対象 `pty_visible`、最終known/evaluated 101件、reading pending 0だった。空prompt全行一致後にもliteral readyと上記重なり課題を通した。負の対照としてready開始で `--require-overlap` を指定すると、対象発見が入力より先だったためexit 2で拒否した。これにより再生器の条件が単なる対象表示だけを確認していないことと、prompt分離が通常課題を壊していないことは局所的に確認した。実CLIの追加・削除・provider交換・Atomic置換と高速打鍵の競合、および読みqueue満杯による原表記探索停止のp95はまだ別課題として必要である。

実providerのE04基準課題として `crates/engine-cli/benches/provider_quality.rs` に群・目的候補・手保証読みを持つ14候補、12ローマ字入力課題を追加した。実Lindera/IPADICのstem表現を登録前に収集し、AはMigemo入力側漢字展開のみ、Bは同じMigemo IME変換からKanaだけを出して候補読みを登録、Cは両方を使う。三構成ともCLIと同じSearchProfile、index優先投入と後続全走査、固定Ready snapshot、Coverage::Complete、limitationsなしを要求する。NDJSONにはproviderの全文読み、手保証読みの被覆、候補ごとの照合・順位・入力解釈・priority所属と群別到達を出す。Bは辞書表記の出力を除くが、Migemo内の辞書探索処理自体は使うので、この三構成のquery CPU費用の公平な比較にはならない。

2026-09-15の実compact辞書2,106,004 byte、SHA-256 `fa3ac240b33589222fcd40910ded2c1697374e01af14dc2bb5ddf683aa2e9a1a` を使う単一processの局所試験では、漢字を含む手保証10候補の読み11経路中、IPADICの全文読みが付いたのは9経路だった。小鳥遊の人名読み「たかなし」と、今日の別読み「こんにち」はなく、今日には「きょう」だけ付いた。ひらがなの「たみっち」はprovider対象外だが原表記を検索できる。上限修正前の目的候補到達はA/B/Cが6/9/10件、修正後は7/10/11件（各12課題）で、照合到達した目的候補はいずれもこのfixtureの表示順位0だった。Aの `konkai` は不一致だがB/Cでは候補のReadingKanaへ一致し、Bの `takanashi` は手保証読み欠落により不一致だがA/CはMigemoのDictionaryExact経路で小鳥遊に一致した。`konnichi` は三構成とも不一致である。これは入力側と候補側が異なる正例を救う小さな反例であり、一般的なRecall推定やC採用決定には使わない。

この課題を回した際に `toukyoutochou` が三構成とも「長音候補256件超」でqueryコンパイルに失敗することを発見した。既存生成器はすでに書かれた `ou/oo/ei/ee` の両側にも長音省略候補を再追加し、通常の長い地名でも組合せが膨らんだ。入力の隣接母音が標準の長音綴りを形成する位置だけ、追加候補を生成しないようにした。上限超過時に明示的なエラーを返す契約と、長音を省略した単独母音の候補生成は残した。修正後、当該queryはA/B/Cとも完全snapshotに到達して東京都庁が順位0となった。release CLIのPTY再生でも、実辞書・実provider付き `toukyoutochou`→東京都庁.txt、回帰用の `konkai`→今回.txt、`syokakinaika`→消化器内科.txt、`tamitti`→たみっち.jpgが各1標本で `pty_visible`、診断順位0、trace破棄0だった。これら4課題は候補品質を測る試験ではなく、それぞれ一つの合成ファイルの表示確認である。

M0でなお未実施なのは、個々のqueryグラフ経路と文字操作のどこで脱落したかの説明、正しい読みが未提供の場合の欠落を特定する一般的な方法、Store/索引/worker割当call-siteの実規模カテゴリ集計・検索cold/warm比較、進行中評価Vecと古いSnapshot等のpeak内訳、画面装置の描画完了計測、実provider付き群別品質のより大きな課題での検証、実探索中の削除/更新と読みqueue満杯の停止計測。indexed優先投入から初回可視化までの群別p95と、固定Mの第一段Candidate Recall@Mも未測定である。現在のindexedは優先候補の後に残り全件を評価するので、固定候補の最終除外としての第一段漏れはない。PTYでの高速な素のbyte burstが辞書モードの全入力を再現しないことも観測した。通常のbracketed-pasteでは再現せず、入力方式を区別して調査する。E04小基準を使ってM1の読み・入力経路の増分と副作用を検証する。

Q02の辞書なし接続では、標準RomajiTableを `migemo` feature境界の外へ出し、辞書語・予測候補を生成しない `RomanKanaExpander` を追加した。入力がASCII英字だけで三文字以上かつ出力が完全なかなの場合に限りKana解釈を渡し、QueryCompilerの原literal経路を残す。CLIはcompact辞書を指定したとき従来のMigemo＋TypoExpandingを使い、引数なしでは独立IMEを使う。Lindera/IPADICのstem読み付与はどちらでも起動するようにした。ユーザー向けREADME/--helpをこの挙動へ更新した。RomajiTableはflat-table payloadを報告できるが、共有Arcの管理byteとallocator丸めは含めない。no-default-featuresでも辞書なしIMEの公開APIとエンジン照合が動く。

変更前の辞書なしCLIでは、`konkai`→今回.txtが31候補をすべて評価した後も `model_unmatched`、目的候補の読み表現0件だった。変更後のrelease CLI・実provider・辞書なし・30雑音ファイル・即時pasteの5標本では、目的候補が全件ReadingKanaへのKana解釈で `pty_visible`、順位0、読み待ち最終0、trace破棄0となった。最終キー→対象PTY byteは9.938–11.054 ms、初回prompt byteは起動後3.609–4.691 msだった。同条件の辞書あり5標本も全件表示され、初回promptは7.005–7.775 ms、最終キー→対象は10.643–10.935 msだった。単独の先行試験には辞書なし初回prompt約718 msの外れ値があり、OSのcache/起動状態を制御していない五標本をcold起動の保証やp95比較に使わない。辞書なしPTYの負例 `to`→と.txt、`2mg`→20mg.txtはそれぞれ最終snapshotで不一致、読み待ち0、trace破棄0だった。辞書なしエンジン試験では`sushi`原stem完全一致が「すし」より上で、二文字`to`はかなへ変換されず、`2mg`は`20mg`を拾わなかった。

実providerの固定12課題へ独立IME＋候補読みのD構成を追加すると、目的候補到達は8/12でqueryエラー0だった。`konkai`、`toukyoutochou`はReadingKanaへ到達したが、`shkakinaika`は完全なIMEかな経路がなく、`takanashi`は正しい人名読みが候補へ付かず、`konnichi`は今日の別読みがなく、`toukyouCT`は英字略語との混在区間をまだ処理しない。A/B/Cの7/10/11件は変わらなかった。DはMigemo辞書の読み込みを要しないが、入力訂正・長音・略語混在の品質差を含むため、Bとの速度・品質の単純な一対一比較はしない。

Q02の小基準は接続成功を示したが、実ユーザー群の誤提示率、長い英語が偶然かな化する率、入力途中の短語での初回正解、起動cold/warmのp95は未測定である。読みprovider初期化が原表記のファイル発見より先に走る問題と、初期化失敗時に発見まで失敗させる現行CLI経路もP01で直す必要がある。Q07の入力内部での混在経路、Q03の複数読み/明示別名など、Dの未達課題を救う手法の採否を同じ固定課題と難負例で測る。

Q01の最初の接続として、同じ標準IME規則表からかな読みを逆向きにたどり、IME側 `si/ti/syo` と慣用側 `shi/chi/sho` の二経路だけを生成する。促音では次の子音の二重打鍵を作り、`たみっち` の手保証読みから `tamitti` と `tamicchi`、実providerの `消化器内科`→`しょうかきないか` から `syoukakinaika` と `shoukakinaika` を生成できる。`RomanizedReading` は各かな範囲と打鍵範囲の対応を持ち、CLI provider の既存OriginSpanと合成して原stem範囲・provider identity・信頼度・コスト付きのReadingRomajiへ登録する。ReadingKanaは優先して残し、最大8表現の残りを語単位Kanaに使う。未知かな、数字、記号、長音記号は元の表記・Kana経路に残して打鍵列を捏造しない。CLIのSearchProfileでReadingRomaji専用の標準TypoConfigを有効化し、7文字以上のASCII英字・最大2操作・最大コスト12・最大128文字/16,384 DP cellの範囲に限る。これは任意の英字ファイル名に同じ訂正をかけるものではない。

同じ14候補・12課題のprovider-quality v2では、A/B/Cの目的候補到達は7/10/11で変わらず、辞書なしDは8から10件へ増えた。Dの `shkakinaika`→消化器内科はReadingRomajiの内部母音2字省略を1訂正として照合し、`toukyouCT`→東京CTは元の英字略語を残したReadingRomajiのliteral完全一致だった。目的候補はいずれも表示順位0、queryエラー0である。実providerの漢字対象12候補には計43表現・表現文字列合計513 byteが付き、最大は6表現/候補だった。固定順の単一processでの解析時間は対象合計2,019 μsで、最初の漢字候補には逆引き表の遅延初期化を含む。人数・語数が少なくOS cacheも制御していないため、これは10万件の登録p95やQ01の性能改善値ではない。8枠に達する複合stemの単体試験では、全文Kanaと打鍵列は保持できた一方、語単位表現には枠制限が残るのでQ06で被覆率と末尾語を評価する。

辞書なしrelease CLIの実PTYで、30雑音ファイル・即時paste・`shkakinaika`→消化器内科.txtの2標本は両方 `pty_visible`、最終diagnosticはReadingRomajiへのtyping correction、順位0、31候補全評価、reading pending 0、trace破棄0だった。最終キー→対象PTY byteは9.417–11.586 ms。初回promptは5.290 msと725.518 msの大きな差があり、cold起動の性能はなお未証明。辞書あり同課題の2標本は元表記へのMigemo DictionaryExactで読み解析前に表示されたため、2.947–3.337 msという値を候補側打鍵訂正の速度比較に使わない。実provider付きCLI profileの回帰試験では、内部母音省略、入力側余分字、置換、隣接転置、重複入力で元漢字名へ到達し、英字stem完全一致が訂正候補より上、短入力 `shk`/`to` と数字・記号の近い候補を誤照合しないことを確認した。これは制御したfixtureの副作用確認であり、通常英語の母集団誤提示率やユーザー固有名詞の読み品質を保証しない。

Q01でまだ測るべきなのは、より多い実ユーザー課題での補正操作別Recallと正解なし誤提示、英語識別子への偶然の訂正提示、8枠で落ちる部分読み、登録p95・メモリ追加量、複数綴りの直積を二経路へ絞ったことによる到達漏れである。二経路の取りこぼしが大きければQ07の共有ラティスへ進む。`takanashi` と `konnichi` は候補の正しい読みが存在しないため、打鍵訂正を追加しても救えずQ03が必要である。

I01の最小形では、原stemとは別にReadingKana/ReadingRomajiの正規化全文を候補ID slotのpostingへ登録した。完全一致と接頭辞は原stem完全一致の後に優先投入し、最終候補は従来どおり全件を評価する。入力側のKana経路は既存QueryGraphから最大8経路・256状態訪問・64文字の範囲で取り出し、かなliteral入力も同じ索引を照会する。読み表現に結び付いた原文範囲はStore側のOriginSpanを保ち、postingは候補IDだけを持つ。StoreChangeでprovider読みが更新・削除された際には旧slotと旧読みpostingを除去し、Atomic置換の未commit項目は索引に見せない。索引tracking/key/postingの既存メモリ診断へ新しいmapのpayloadを追加した。経路列挙や優先枠が足りずにI01へ入らない正解も、最終全走査から除外しない。

実provider読みを事前登録した2,402候補（各1,200件の `k...`/`t...` 雑音＋今回・東京CT）のrelease `reading_priority` ベンチ3標本では、短い `ko`→今回の最初の正解Snapshotは索引ありが328/359/353 μs、全走査が2,189/1,167/944 μsで、索引ありは3件すべて初期優先候補だった。`toukyouCT`→東京CTでは索引ありが286/1,197/393 μs、全走査が1,866/1,181/955 μsで、1標本はほぼ同時刻だった。両方式とも全2,402候補のComplete snapshotで対象順位0、limitationなしを確認した。これは固定順・少数標本のエンジン初回Snapshot時刻で、表示frame完了・10万件p95・10万件でのメモリ採否を示さない。14候補・12課題のprovider-quality比較を索引変更後に再実行してA/B/C/Dの目的到達7/10/11/10と順位関係は変わらなかった。実CLI/PTYの30雑音・ready入力では `ko`→今回、`toukyouCT`→東京CTが各3標本すべてReadingRomajiへのliteral一致で表示され、最終キー→対象byteはそれぞれ10.151–10.600 msと10.216–10.261 msだった。PTYの入力時に読み登録が間に合っていない標本があり、診断のpriority_at_query_startがnullだったため、この端末時刻をI01による優先投入の効果と断定しない。

Q01/I01の検証中、既存の読みqueue満杯テストでは1,024件の状態公開が通常の3 s gate timeoutを超えてworkerを先に開放し、別の並列実行では同じ量のdrainが3 s flush timeoutを超えた。該当fixtureだけgateとflushの待ち上限を拡げ、満杯と原revision ticket保持の条件自体は維持した。CLIの「探索完了後も読みを待つ」テストは候補表示だけでなくreading pendingが0になったことを待つようにし、候補表示と読み状態Readyの公開順の競合を除いた。実runtimeの1件ごとのstate公開費用は残るためP03で測る。

M2のP01/P02をCLIへ接続した。発見workerはprovider初期化や読みqueueとは独立して原表記をbatch登録し、漢字を含むstemの `ItemId`・`ItemRevision`・`ProducerEpoch`・登録時StoreRevisionだけを短いticketとして別workerへ送る。読みworkerは初期化後にticket束を一度のwriter要求でrevision検証し、現行のepoch・revisionが違うものを解析前に除外する。読みがある項目はOSネイティブkeyから検索用Itemを再構成し、所有権をbounded queueへ渡す。従来のCLI経路にあった発見時の `Item::clone()` とqueue投入時の `Item::clone()` はなくなり、代わりにticket検証時の一時的なID複製とeligible itemの再構成がある。channelは小さいticket束を無制限に保持し得るため、待ち項目数に比例するRAMは残る。下流queueの容量と別にticket待ちの下限bytesをtraceへ記録したが、Vec/channel容量、SourceのItem、queueのJobを含むRSSではない。

原表記の探索がprovider初期化を待たないことは、初期化を人工的に止めたまま `今回.txt` の発見・原表記登録・source Ready・`konkai` の未一致Snapshotまで完了させ、同じQueryRevisionで読み到着後の一致を確認した試験で検証した。初期化失敗を注入した試験では発見はReadyのままで `今回` がliteral検索可能、画面にはreading errorが出る。queue shutdownは最終RepresentationStateをCLIへ返し、起動後のprovider解析失敗を注入した試験でも原表記検索とreading errorを両立する。検索loopは発見だけでなく読みworkerのReady/Failedまで入力を保ち、未投入ticketがあっても後から来た読みで同じqueryを更新する。削除された原項目のticketはproviderを一度も呼ばずに捨てる。実providerを止めた1,030ファイルの試験では、下流queueが満杯で読みworkerが待つ間に全原表記の発見が終わり、gate開放後に全1,030 jobが処理された。providerはstem/name/pathの3 fieldで各jobから呼ばれるため試験での3,090呼出しを確認した。

P07の初期経路として、下流queueの送信待ちに10 msごとの協調キャンセルを入れ、CLI終了時は未開始jobを解析せずにqueueを閉じる。200件待ちと1,030件満杯のfixtureでは、実行中の最初のprovider呼出しだけをgateから戻した後にjoinし、残りを解析しなかった。gate開放を終了から30 ms遅らせた試験のjoinは2 s以内だった。ただし開始済みの外部provider呼出しとIPADIC初期化そのものはまだ内部から止められず、その間の終了応答上界をこの試験は示さない。通常完了ならticketを捨てずにqueueをdrainし、キャンセルなら未処理jobは明示的なFailed状態になる。

release CLIの実PTY `konkai`→`今回.txt`、30雑音・即時paste・3標本では全例が表示され、最初の原表記登録は起動traceから0.459/0.462/1.050 ms、provider初期化完了は0.479/0.492/1.165 msだった。少なくともこの3標本では原登録が初期化完了を待たず、最終入力→対象PTY byteは2.218–2.961 msだった。一標本の最初のpromptは633.865 msに跳ね、cold/warm p95は未証明である。1,030雑音＋対象の3標本では、最初の原登録5.115–5.558 ms、全発見Ready19.643–21.373 ms、入力→対象PTY byte834.301–879.053 ms、ticket待ちのピーク下限88,550–88,724 B、trace破棄0だった。対象表示時点でも読みpendingは328–332件で、PTYは対象を見て終了するため全候補の読み完了を測っていない。単一標本のticketごとのwriter検証はqueue admission計約3.96 sと遅かったため、256件程度の受信束ごとの検証へ変えた。変更後3標本の検証要求合計は1.029–1.396 ms、queue admission合計は323–395 msだった。実行条件と少数標本が揃っていないため、これだけを一般的な速度倍率とは扱わない。

M2で残るのは、P04の同一sourceでの小pool採否・大規模RAM検証、P05の大規模cache RAMと将来のユーザー辞書版、P06の多様なFS/権限下での規模評価、P07のprovider内部に到達するキャンセルと終了時刻の広い分布、P02のticket channelとStore rehydrate/ledgerのRAM・writer費用比較である。P03で下流queueの1件ごとの結果・完了状態公開を束ね、E08で未完了ticketの版別ledgerと結果分類を加えたが、入力側の無制限ticket待ちの10万・100万件ピークRAMと、全読み完了までの費用はまだ測っていない。

最終状態返却とキャンセル済みjobのwriter更新省略を加えたrelease CLI（SHA-256 `0ede29d80d609167d89c9a879ec038f62c204f5b4abed14847d4500819747f41`）も同じPTY経路で確認した。30雑音の3標本は対象をすべて表示し、入力→対象byteは2.212/2.424/4.020 ms、最初の原登録は0.486/0.543/1.101 ms、trace破棄0だった。1,030雑音＋対象の1標本も対象を表示し、全発見Ready17.662 ms、入力→対象byte615.238 ms、ticketピーク下限88,550 B、対象表示時点の読みpending318件だった。少数標本と負荷の変動があるので、これをM2のp95目標達成とは扱わない。

P03では、providerが返した表現を最大16候補または最初の完了から2 msの窓で束ね、candidateごとのrevision/epoch/providerをwriter内で最終確認してから一つのStore batchへ入れる。同一IDへの重複経路は最初の有効ticketだけを採用し、削除・更新済みticketは他の有効結果を失わせない。表現とRepresentationStateを同じwriter要求で公開し、Barrier・queue終了では残るbatchをflushする。元のItemは従来どおり発見時に即時登録する。queue投入時の状態は最初の2件と16件境界でBuildingの件数を標本公開し、間の数値はSnapshot時点の近似進捗だが、未処理の間にReadyを出さない。カスタムStoreLimitsでbatch上限が16未満ならwriter内で小分けして受理条件を維持する。直接のbatch試験では削除済み1候補と現行1候補、同一現行IDの重複を同時に渡し、受理結果 `false/true/false`、削除候補の非復活、有効読みへの検索到達を確認した。batch上限1の別試験でも有効2候補がともに検索へ到達した。

同じDarwin arm64上で、P03前のcommit `f51c25e` のreleaseバイナリ（SHA-256 `0ede29d80d609167d89c9a879ec038f62c204f5b4abed14847d4500819747f41`）とP03後のreleaseバイナリ（SHA-256 `bf930ec563e39b8df12c2c673d2adb75e4c927ed87d82854ad73ad0720f3c290`）を、`scripts/bench_cli_pty.py` の即時paste・`konkai`→`今回.txt`・1,030漢字雑音で順に3標本ずつ測った。両方とも3/3表示し、入力→対象PTY byteは前413.869/438.921/419.528 ms、後32.076/32.048/31.437 msだった。queue投入の合計は前127.133/122.467/141.313 ms、後30.596/30.511/29.537 ms。最終入力世代のSnapshot公開イベントは前1,064/1,068/1,062件、後99/99/102件、端末描画イベントは前732/734/751件、後100/100/104件だった。後の表現batch writer要求は46/47/46件で、要求開始から返信までの合計は14.745/14.875/14.712 ms。前のバイナリにはこの直接計測hookがないため、writer待ちそのものの前後倍率は算出しない。表示時点の読みpendingは前332/322/324件、後96/64/112件で、早い表示を全読み完了時刻の改善と混同しない。Traceの対象イベント破棄は全標本0。30雑音の後バイナリ3標本も3/3表示、入力→対象byte0.982/0.995/1.091 msだった。これは同一機械の少数標本であり、cold start、10万件p95/p99、全ticketの終端状態、知覚上のちらつきは別の評価が必要である。

E08では、解析jobごとの `Added`、`UnknownReading`、`Stale`、`Limited`、`RegistrationRejected`、`ProviderFailed`、`Cancelled` を通知し、英字等の読み対象外を `Ineligible` として原表記登録後に数える。queue満杯による再試行待ちは10 msの送信timeoutを初めて越えた時点から解消まで別に記録する。CLIは発見時にItemRevisionをキーとする未完了ticket ledgerへ登録し、受理・再試行・終端の状態を遷移させる。Readyには発見・登録queueの収束だけでなく、ledgerが空で終端件数が登録件数と一致することを要求する。重複した終端通知や同じrevisionの二重登録はFailedと `invalid_outcome` へ落とし、単なる件数相殺で完了を誤表示しない。未知読み・対象外でも原表記は検索でき、provider初期化失敗は発見を妨げずreading errorのまま残る。既存の満杯・削除・キャンセル試験に結果分類を加え、終端重複と完了判定の直接試験も通した。

E08最終release CLI（SHA-256 `3850c2b47601e27c7a19c9a09e9b534dbb331f1e3146d62ca20aecf4e84387d0`）をDarwin arm64・即時paste・`konkai`→`今回.txt`・1,030漢字雑音で測った3標本はすべて対象を表示し、入力→対象PTY byteは30.489/31.338/31.607 ms、trace破棄とinvalid outcomeは0だった。CLIは対象表示で自動終了するため、終了時のAddedは720/720/720件、Cancelledは32/32/48件、未完了は279/279/263件と正直に残る。この値は「全読み完了」の性能値ではない。未完了ledgerの最大エントリ本体の下限は15,728 Bで、HashMapのbucket・制御byte・allocator丸めを含まない。P02とE06で大規模RSS/割当call-siteを別に評価する。

P04の採否を先に測るため、[reading_pool.rs](crates/engine-cli/benches/reading_pool.rs) と [bench_reading_pool.py](scripts/bench_reading_pool.py) を追加した。実Lindera/IPADIC providerをworkerごとに新規作成してSegmentWorkerを共有せず、900個の異なる医学系stemと目的候補 `今回` を同じindexed Engineへ原表記登録し、読みの登録と並行して30回の `konkai` 検索を完了まで測る。各workerに独立Sourceを割り当てるのは、現行EnrichmentQueueのsource別状態契約を壊さない試作上の隔離であり、CLI本体の一Sourceを複数workerで扱う実装ではない。Runnerはworker数1/2/3を別processで順序回転・逆順実行し、登録batch p95、送信p95、読み終端p95、検索完了p95/p99、初回正解Snapshot、全drain、20 msごとのRSS標本とキャンセルを出す。20 ms間の短いRAM peak、端末描画、候補数10万以上は測らない。

Darwin arm64・8 core・release benchmark SHA-256 `b8f4cc749d94273a07aa570371d22157ccc9a74a1b2bb50a0d0d8655b3c46241` の通常完了3標本/workerでは、全方式で901/901件の終端結果がAdded、目的候補は最終Snapshotへ表示された。1 workerの読み終端p95は20.363–24.755 ms、初回正解は36.796–44.788 ms、検索完了p95は1.710–2.448 ms、p99は1.942–3.172 ms、RSS標本最大は16,528–16,784 KiB。2 workerでは順に2.081–2.177 ms、29.302–30.645 ms、3.936–8.998 ms、8.374–24.412 ms、18,048–18,288 KiB。3 workerでは2.546–2.654 ms、36.276–36.691 ms、2.789–4.432 ms、3.047–4.498 ms、17,392–17,744 KiBだった。これは30検索/標本と3 process/方式の範囲であり、p95/p99の母集団推定としては弱い。検索尾部が2 workerで悪化する理由は、この比較だけではCPU競合・writer更新・Source分割のどれかに確定できない。

同じ試作で全ticketを送った直後にキャンセルした3標本/workerでは、すべて901件にAddedまたはCancelledの終端通知があり、queue joinは1 worker 0.520–2.081 ms、2 worker 0.516–0.699 ms、3 worker 0.933–1.005 msだった。Cancelled件数はそれぞれ549–613、5–197、37–48と、キャンセル到着までに解析済みの数で変わった。外部解析器呼出しを途中停止できる保証や10万件での終了p95にはならない。小poolは読み終端だけなら有望だが、検索尾部・RSS・Source状態の費用を考えると即時のCLI採用は保留する。同一Sourceの進捗と完了を一つのledgerで扱う小pool案、検索用CPUの予約、実端末での初回正解p95、短時間RAM peakを確認してから採否を決める。

P05では、CLIのLindera providerに一インスタンス内・最大4,096 stem・読み片のpayload下限4 MiBのFIFO cacheを入れた。保持するのは元stemと、Linderaの各語の元byte範囲・読み・漢字有無だけである。RepresentationInput、候補ID、field/value、OriginSpanは保持せず、命中ごとに現在の候補で再構成する。同じ `消化器内科` をvalue index 0と1へ付けた試験で両結果の表現文字列は同一、由来のvalue indexは各候補へ正しく張り替わった。1件容量のcacheでは別stem到着で古い読み片が追い出され、新しいproviderインスタンスは空cacheから始まる。現在のprovider identityは組み込みIPADIC版と読み規則版を含み、ユーザー辞書はまだない。ユーザー辞書を追加する際はその版・fingerprintもidentityへ入れ、provider交換でcacheを新規作成する必要がある。計上するpayload下限にはHashMap bucket、FIFO pointer、Arc管理byte、allocator丸めを含まない。

[provider_cache.rs](crates/engine-cli/benches/provider_cache.rs) と [bench_provider_cache.py](scripts/bench_provider_cache.py) で、実providerのcache off/onを別process・交互順序・同じstemと同じvalue index列・出力checksum同値で比較した。Darwin arm64・release binary SHA-256 `6c9fada817339980854b9b902e1c2067d0c2fc4f20f6fc97cc1d311e7f363928` の100種類×10回・5標本/方式では、命中900/再解析100、warm 900呼出し合計の中央値はoff 6.974 ms、on 5.276 msだった。warm呼出しp95の各process範囲はoff 6.500–16.334 μs、on 5.042–12.292 μsで、両方にOS負荷の外れ値がある。cold 100呼出しではcache on/offが通常0.8–1.0 ms程度だが、on単独で3.812 msの外れ値があり、cold改善を主張しない。cache payload下限は100 stemで51,600 B、終了時RSS標本はoff 3,632–3,712 KiB、on 3,696–3,760 KiBだった。900種類すべて異なる負例群でもchecksumは一致し、命中0・再解析900、cache payload下限464,400 B、終了時RSS標本はoff 3,776–3,840 KiB、on 4,528–4,592 KiBだった。cold総時間範囲はoff 6.886–15.135 ms、on 6.766–9.775 msで重なりが大きく、cache miss費用の一般的優劣は未確定である。

CLIをP05前のcommit `0d78eac` の隔離worktreeからbuildしたバイナリと現行cache付きバイナリで交互に実PTYへかけた。1,030件の異なる漢字stem・即時paste `konkai`→`今回.txt` の3標本/方式はすべて表示され、入力→対象PTY byteは前53.466/32.903/33.731 ms、後52.793/32.207/32.878 msだった。100種類の漢字stemを10ディレクトリ・1,000ファイルに繰り返し、正解なし入力 `zzznone` で全読み完了を待つ5標本/方式では、前49.599/51.464/50.580/49.718/53.123 ms、後49.330/51.988/51.044/49.313/52.283 msで、各回1,000件Added・未完了0・trace破棄0だった。同じtraceのprovider解析呼出し合計は前2.303/2.283/2.401/2.376/2.753 ms、後1.537/1.655/1.610/1.510/1.631 msと短くなったが、全読み完了は原表記登録、queue投入、writer更新が支配してほぼ変わらない。先行した単独の後バイナリには165.472 msの外れ値があり、これを省いてp95保証とはしない。デフォルトcacheは繰り返しstem群への改善があり、異なるstem群の初回正解をこの小比較では壊さなかったため有効にする。10万/100万件でのcache上限を含むRSS peak、辞書版変更時の実運用、ユーザー辞書導入後の無効化は残る。

P06では、CLIと比較benchが同じ [walk.rs](crates/engine-cli/src/walk.rs) を使うようにし、一ディレクトリの全件列挙から64 entryごとの巡回へ変更した。途中の `ReadDir` を次回へ持ち越し、同時に開くdirectory handleを最大16にする。symlinkを追わず、`.git`/`target`/`node_modules` を除外し、非UTF-8の相対OS名を保つ現行契約は維持する。どの兄弟dirをいつ発見できるかは `read_dir` が返した順序に依存するが、発見済みの兄弟dirは巨大dirの完了を待たずに巡回できる。上限16に達すれば未開封dirはhandleが閉じるまで待つ。CLI traceにはopen directory peakを加えた。

[walk_schedule.rs](crates/engine-cli/benches/walk_schedule.rs) と [bench_walk_schedule.py](scripts/bench_walk_schedule.py) は同じFSツリー・実Engineへの256件原表記batch登録・独立processでfull-directoryと巡回を交互に測る。Darwin arm64・release bench SHA-256 `d09118a56848ace38ed81d56b0ec298df99a538e6bfe6d6ac850fba9a01330fd`、rootの実測 `read_dir` 順序が `large`, `sibling-a`, `sibling-b`、large内8,000件の3標本/方式では、兄弟目的ファイルの初回登録がfull 53.073–54.201 ms、巡回0.171–0.187 msだった。深さ2の初回訪問も標本0でfull 54.236 ms、巡回0.215 msだった。一方、全列挙の訪問を除く時間はfull 5.031–5.433 ms、巡回5.007–5.081 ms、walker完了はfull 53.110–54.238 ms、巡回53.930–54.396 msで、総費用改善は主張しない。同時に開いたdirectory handleはfull 1、巡回2。20個の各70ファイルの実FS試験では巡回の訪問1,400件、読めない項目0件、handle上限16以下を確認した。100訪問後に停止する別3標本/方式では停止を指示したvisitorからreturnまでfull 1–2 μs、巡回1 μsで、開始済みのOS `read_dir` 呼出しを途中停止できる保証ではない。rootで兄弟entryを後から返すFS、FD上限に達する木、権限変動、ネットワークFSでの改善幅と費用は別に評価する。

P06後のrelease CLI（SHA-256 `e67509b3f200b5a32e3c4209dc27f148639f786b9f5a1ae7f3f3b89f6069289b`）を実PTYで確認した。1,030件の異なる漢字stem・即時paste `konkai`→`今回.txt` の3標本はすべて表示、入力→対象PTY byte52.263/31.436/31.501 ms、trace破棄とinvalid outcomeは0だった。10ディレクトリに100種のstemを繰り返した1,000ファイル・正解なし `zzznone` の全読み完了3標本は48.527/50.412/48.070 ms、各回Added1,000・未完了0・trace破棄0であり、別の1標本のopen directory peakは10だった。この回帰確認は巡回前の同一版との速度比較ではなく、目的ファイルと読みticketを失わないかの確認である。

## 13. 10万件の読み到着とP10差分公開（2026-09-16）

P02/E06の未測定だったCLI子プロセスpeak RSSを、[bench_cli_pty.py](scripts/bench_cli_pty.py) の終了回収で `os.wait4` を使って取得するようにした。[Pythonのwait4説明](https://docs.python.org/3/library/os.html#os.wait4) に従い、子単位のrusageを受け取る。現在のDarwin環境では `ru_maxrss` の生値と同一Pythonプロセスの `ps rss` を照合してbyte値であることを確認したので1,024で割り、[Linux getrusage説明](https://man7.org/linux/man-pages/man2/getrusage.2.html) のKiB値と揃えて出力する。PTYの全出力を描画ごとに再decodeしていた測定器の二次的CPU費用を除くため、判定窓を最新128 KiBに制限した。さらにread中にstatusが「files」の直後で途切れると「readings…」を受信する前に完了と誤判定していたため、改行・復帰まで届いたstatus行だけを受理する。trace付きの正解なし課題では、読みticketの未完了とinvalid outcomeが0であることも検査する。100件の実PTY smokeと1万件の全読み完了課題を通した。

変更前release CLI SHA-256 `e67509b3f200b5a32e3c4209dc27f148639f786b9f5a1ae7f3f3b89f6069289b` で、異なる漢字stemを持つ1万雑音＋英字対象1件、即時paste `zzznone`、実PTY、全読み完了、trace付き3標本を測った。全標本で10,000件Added、未完了・invalid outcome・trace破棄0だった。入力→完了statusは2.088/2.123/2.126 s、子peak RSSは89,760–90,304 KiB、読みqueue admission要求の合計は2.065–2.103 s、読みbatch writer要求の待ち合計は0.942–0.954 s、実provider解析合計は26.130–26.373 msだった。現行のunbounded短ticket channelのpeak payload下限は806,055–808,056 B、ledger entry本体下限は約150 kBで、これらとRSSの差をticket方式だけの費用へ帰属させられない。旧P10実装では最大16件ごとの読み更新と評価進捗の公開ごとに評価cache全体を再走査するため、更新数と候補数が掛け合わさる。旧CLIの10万件・traceなし2回は180 sで全読み完了せず、計測器修正前には約54,000件、修正後にも約51,000件の読みが残った。失敗試行は子の最終rusageを出していないため、これを10万件の旧peak RSSや最終時間の数値として扱わない。

P10では [runtime.rs](crates/engine/src/runtime.rs) に評価cacheと同期した順序付き一致集合・ID順のresource limitation集合を持ち、ItemRevisionで無効になる際に該当項目だけを除去する。順位keyはScore、rank hintの降順、ItemIdの順で既存の比較器と同じにした。公開時の評価件数は有効cacheの件数、一致件数は一致集合の件数とし、Top-Kだけを先頭から読む。query切替では三集合をともに消し、削除・更新・重複評価のたびに旧scoreを取り除く。追加メモリの構造体payload下限を `cache_entry_payload_bytes` に含めた。2件表示で同点の先頭を削除した際の次点昇格、rank hint更新、重複upsert、各live更新後のfull-scan oracleとの結果・件数・limitations同値を直接試験し、workspace testとClippyを通した。resource limitationの追加・削除は既存試験も通る。全評価eventを使った小グラフ完全oracle、dense matchの長時間メモリ、全OSでの効果はさらに比較する。

同じPTY測定器の完全なstatus行と終端確認で、P10後release CLI SHA-256 `eb91084c817cec9b9b6e630a6291c11bd36f596f0960cf5a2cc070334cfb97c3` の1万件・正解なし3標本は全て10,000件Added、未完了・invalid outcome・trace破棄0だった。入力→全読み完了は0.297/0.299/0.299 s、queue admission要求合計0.268–0.269 s、読みbatch writer要求合計0.158–0.173 s、子peak RSS90,576–91,488 KiBだった。別の1万件・全雑音が `project` に一致する正解なし課題、traceなし3標本では、旧2.761/3.260/2.829 s、P10後0.768/0.692/0.644 s、子peak RSSは旧85,776–86,448 KiB、後86,336–87,264 KiBであった。これらは固定合成corpus・3標本であり、p95保証や端末上の初回正解品質の一般値ではない。

P10後の10万雑音＋対象1件、同じ `zzznone`、traceなし1標本はPTY上の全読み完了statusまで3.333 s、子peak RSS782,512 KiBだった。終了outcomeが通常traceの100,000件上限で落ちる問題を避けるため、CLIは最終ticket集計とpeak ticket下限の計13 eventを上限外のterminal traceとして保存する。上限を埋めた模擬traceのserialize試験を通した。terminal trace付きrelease CLI SHA-256 `08adeaa337648774baa1561779ee5bd3d41689fbc5db087af92b9ebd9498c323` の同規模1標本では、全100,000件Added、対象外1件、未完了・invalid outcome0、入力→完了3.492 s、子peak RSS786,800 KiB、ticket payload下限8,109,792 B、ledger entry本体下限1,500,672 Bだった。通常時間eventは340,364件落ちたので、そのtraceの最終Snapshot pending=1,024は途中値であり最終状態の根拠にしない。terminal outcomeと完了したPTY statusだけをこの標本の到着完全性の根拠とする。10万件のpeak RSSは辞書・Store・PreparedChar・索引・読み表現・Snapshot・allocator等を含むprocess値で、ticket channel対Store-ledgerの増分比較は未実施である。残るP02/P07の方式比較、P10のさらなるoracleとメモリ分布、M3のP11–P13/P19、10万/100万件の十分な反復を次の作業とする。

P10最終buildをワークスペース内のMigemo辞書コピー（SHA-256 `fa3ac240b33589222fcd40910ded2c1697374e01af14dc2bb5ddf683aa2e9a1a`）で実PTY回帰した。1,030漢字雑音と `今回.txt`、即時paste `konkai`、対象trace付き3標本は3/3で対象がPTYに表示され、入力→対象は22.581/22.151/22.304 ms、通常・対象trace破棄0だった。Downloads内の辞書を指定した別試行ではCLI子プロセス開始前に計測器自身の辞書SHA計算用 `open` が1分以上停止し、実際のPython stackと中断時のtracebackでその位置を確認した。この試行は検索品質・CLI辞書読込時間の標本に含めない。現在の差分は `cargo test --workspace`、`cargo test --workspace --no-default-features`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、Python構文検査、`git diff --check` を通した。P10の追加oracleと100万件・反復測定、M3の残項目は未完了であり、この計画を完了扱いにしない。

## 14. P11表示根拠の再利用（2026-09-16）

P11では [runtime.rs](crates/engine/src/runtime.rs) の公開時再照合から、成功した表示候補だけのMatchEvidenceとHighlightを保持する。keyにはquery revision、辞書generation、Item revision、Scoreを含める。profileはCoordinator生成後に変更できず、既存の公開APIによる辞書交換はactive queryを再コンパイルして新しいquery revisionへ進むため、キャッシュの寿命にもその版の境界を置く。候補更新・削除・query切替では対応する項目を無効化し、公開後には表示Top-Kから外れた項目を除く。根拠配列は [model.rs](crates/engine/src/model.rs) の `Arc<[...]>` としてSnapshotと共有し、進捗だけの公開で要素を再コピーしない。trace失敗は保持せず、次の公開で再試行する。成功に変わればその公開からResourceLimitを除く。cacheの構造体payload下限だけを既存メモリ項目へ加え、共有配列本体は最新Snapshot側で数える。旧Snapshotを利用者が別に保持する費用はこの下限に含まれない。

実Engine試験ではsourceの進捗状態だけを更新した公開が同じHighlight/Evidence配列を共有すること、原文 `alpha`→`xxalpha` の更新後に範囲が `0..5`→`2..7` となり旧配列を使わないこと、`alpha`→`alp` のquery変更とexpander交換で根拠が再生成されることを確認した。照合Scoreを意図的に不整合にした直接Coordinator試験では、ResourceLimitとmissが出て結果は保持されず、正しいScoreへ直した公開で結果が出て制限が消え、次の公開はhitになる。実Engine試験は並列実行時に完了Snapshotの直前・直後の追加公開があり、最後のmiss件数を固定できないと分かったため、版ごとの配列共有/非共有と範囲を受入条件にし、miss→hitの件数は直接Coordinator試験で固定した。この試験は5回の単独反復、workspace test/default・no-default、Clippyを通した。

比較用P10 release CLI SHA-256 `08adeaa337648774baa1561779ee5bd3d41689fbc5db087af92b9ebd9498c323` とP11最終release CLI SHA-256 `c344c4f5442461ba27a0e3eaa3c377970fba0c85e3f5d2873355097b4b0195a9` を、同じ実PTY測定器で比べた。異なる `project-...-検索` stemの1万雑音＋英字対象1件、即時paste `project`、正解なし、全読み完了、traceなしを交互の二群各3標本で測ると、旧は入力→完了0.647–0.710 s、後は0.317–0.482 sだった。子peak RSSは旧86,256–87,296 KiB、後85,840–86,976 KiBで、短い標本間の揺れを含む。trace付き各1標本も旧0.906 s・92,736 KiB、後0.478 s・91,840 KiBで、双方とも10,000件Added・未完了/invalid outcome/trace破棄0だった。これは固定Darwin arm64・合成corpusの標本であり、p95や全入力の改善を保証しない。最初のP11実験版では表示集合の整理をTop-K各IDとの線形比較で行い、3標本の完了0.671–0.725 sと全体改善を確認できなかった。最終版では表示IDの借用集合を作り、キャッシュ整理を件数に対する二乗比較から対数比較へ直してから上記の反復を行った。

最終版のrelease Engine benchは1万件・Top-K 50・full/indexed各3標本で、両方式の最終Top-K同値を3/3で確認した。[runtime.rs bench](crates/engine/benches/runtime.rs) に最終公開のtrace cache hit/miss件数を追加した。fullの50件全hit標本は `top_k_trace_last_us=17`、50件全missの別2標本は238/268 μsだった。indexedでは順位候補が入れ替わり、0–5件hit・45–50件missで207–310 μsだった。これらは同一版内の異なる公開の内訳であり、旧Engine benchとの直接対比較ではない。CLI全体時間は探索・読み・描画も含み、再照合区間だけの値と同じ意味にはしない。

ワークスペース内の実Migemo辞書で1,030雑音＋`今回.txt`、即時paste `konkai` の早期表示を3標本確認し、全てPTYに対象が出た。入力→対象は22.473/22.346/22.505 ms、trace破棄0だった。この試験は対象の初回表示を確認する設定なので、他ファイルの読みticketがすべて終わったとは主張しない。`--require-overlap` の別試行は途中標本で最終収束条件を満たさず停止したため、P11の品質証拠には含めない。P11後もP10の追加oracle/メモリ分布、M3のP12–P13/P19、広い規模と入力群の評価を続ける。

## 15. P12表示窓と追加Top-K公開（2026-09-16）

P12着手時のP11版release Engine benchを、独立process・1万件・full/indexed各3標本・Top-K 10/20/50で測った。indexedの最終 `top_k_trace_last_us` はそれぞれ35–41/68–75/178–187 μs、最新Snapshotの計上payloadは4,690/8,908/20,794 Bだった。indexedの検索完了はK10で9.050–10.727 ms、K20で9.035–10.662 ms、K50で10.890–12.763 msで、順序とwarm/coldの揺れがある3標本から一般的な速度保証は出せない。cache entry payload下限は1,281,216/1,282,336/1,285,696 Bで、全候補分が支配し、process RSSはK間の差を特定できなかった。固定10件では初期表示の費用は低いが11位以降の選択を消し、固定20件でも21位以降を消すため、表示上限を一つの固定値へ縮める方式は採用しない。

[runtime.rs](crates/engine/src/runtime.rs) に `Engine::set_result_limit` を追加し、query revision・評価cache・順位集合を保持したまま新しい上限でSnapshotを公開する。[main.rs](crates/engine-cli/src/main.rs) の初期上限は20件、表示窓は10件のままにした。Down/Ctrl-Nで保持候補の末尾から5件以内へ近づき、評価済み一致がさらにあれば検索taskが10件ずつ追加上限を要求する。query伸長でも取得済み上限を維持し、選択IDを新しい候補リスト内で探し直す。新しい引数は加えず、上限は必要になった時だけ広げる。候補追加・削除の間に選択IDが結果から消えた場合、別候補をEnterで暗黙に確定させず、明示的に選び直すまで確定を保留する。CLI statusには全一致件数と、上限で省いた時の表示候補件数を区別して出す。

実Engine試験はK10→20→10の公開でquery revisionが変わらず、先頭10件のID・Score・根拠配列が保持され、旧Snapshotが不変のままであることを確認した。実CLI検索taskの試験では55一致から20件で開始し、11位を10件窓で表示、Downで30件へ増やして21位を選択、より高い完全一致を追加した後も選択中IDを22位で維持し、query `project`→`project-` の伸長後も同じIDを維持した。選択中候補を削除した後はEnter用のpathが得られず、次の明示的な移動で別候補を選べる。削除確認を加える前の検索task試験は単独5回反復、最終版は単独1回とworkspace全体試験で通した。新しいAPIはEngineConfig既定K50を変更せず、他のEngine利用者の既定を維持する。

[bench_cli_pty.py](scripts/bench_cli_pty.py) に実端末でDownを一回ずつ送り、各順位の選択表示を待つ `--navigation-steps` 課題を追加した。P11比較CLI SHA-256 `c344c4f5442461ba27a0e3eaa3c377970fba0c85e3f5d2873355097b4b0195a9` の60雑音・`project`・25回Down 3標本は1.736–3.822 ms、P12実験CLI SHA-256 `113905d55675e85a6091e83be28e05205fca0badaee92f763e459adf55dc25be` は1.052–2.795 msだった。P12最終release CLI SHA-256 `f13dd1135f38636c0417537f0d38b63799ce96d16cac55a58d3b501e5339df09` で55回Downして56位へ到達する別3標本は3/3成功、全操作3.514/4.357/10.921 ms、追加上限公開eventは各回4件、通常trace破棄0だった。標本が短く揺れもあるため、ナビゲーションのp95改善は主張しない。旧固定K50に同じ55回操作を要求した別試行は選択50回目で3秒timeoutとなり、PTYには50位の `project-0000049-検索.txt` が選択されたまま残った。新方式の到達範囲を確認する比較である。

1万密一致・即時paste `project`・全読み完了の通常PTY 3標本/版では、P11比較版0.326–0.333 s、P12実験版0.312–0.343 sで全体時間の一貫した差は確認できなかった。子peak RSSは旧86,560–86,928 KiB、後87,728–87,920 KiBで、Engine内の最新Snapshot計上payload減少をprocess RSS減少とは扱わない。trace付き各1標本は旧0.336 s、P12実験版0.318 sで双方10,000件Added・未完了/invalid outcome/trace破棄0だった。P12最終版のtrace付き別1標本は0.430 s、10,000件Added・未完了/trace破棄0で、traceを含む全体時間にはさらに揺れがある。最終版を実Migemo辞書の1,030雑音＋`今回.txt`、即時paste `konkai` で3標本回帰し、3/3で対象がPTYに出た。入力→対象は22.348/22.319/22.382 ms、trace破棄0だった。この試験は初回表示であり全読み完了の主張ではない。

一度に保持上限より大きく順位が下がった選択ID、照合制限で結果から欠けたID、未到着候補の最終順位までは、このP12方式だけでは保証しない。結果から外れた選択IDの誤確定は止めるが、まだ有効な選択IDが遠い順位へ移った際に自動で復元する方式は追加比較が必要である。P13の全候補配列構築、P19の通知・描画、P10の追加oracle、規模別測定を続ける。

P11/P12の現在の差分は `cargo test --workspace`、`cargo test --workspace --no-default-features`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`python3 -m py_compile scripts/bench_cli_pty.py`、`git diff --check` を通した。P12の上記限界と残る計画項目は未完了として保持する。

## 16. P13候補順Snapshotの共有とchunk更新（2026-09-16）

P13では [store.rs](crates/engine/src/store.rs) のquery開始ごとの全件 `Arc<[Arc<PreparedItem>]>` 生成を、候補ID順の不変chunk列へ置き換えた。Storeの唯一のwriterが可視の追加・更新・削除をbatch単位で反映し、変更が入ったchunkだけをコピーする。大量のAtomic commitやprovider全体無効化は全列を一度再構築する。Atomic staging中は可視列を変えない。[runtime.rs](crates/engine/src/runtime.rs) のfull scanは共有chunk列をworker数に近いjobへ分け、index優先候補と進行中の少数更新は従来の小さいflat配列を使う。worker eventは該当chunkを共有して候補ごとの `Arc` コピーを増やさず、Coordinatorは受信時にStoreの現行Item版を再確認する。旧chunk列は実行中jobが保持でき、Store変更後も不変である。

変更前の同一release Engineベンチ、1万/10万候補・full/indexed各3標本では、検索開始の全候補配列生成 `item_snapshot_us` は1万でfull 56–109/indexed 56–77 μs、10万でfull 573–915/indexed 572–604 μsだった。変更後の小chunk版では12標本すべて0 μs表示となったが、これは1 μs未満を切り捨てる計測であり実時間0の意味ではない。10万件の登録中央値は変更前full 359.627/indexed 536.547 ms、小chunk版full 370.586/indexed 536.126 ms。検索完了中央値は変更前full 126.239/indexed 124.630 ms、小chunk版full 106.361/indexed 113.198 msだった。fullの変更前に253.457 msの遅い1標本があり、方式がworkerの分割順も変えるため、この少数標本の完了時間差を候補配列の削減だけへ帰属させない。両方式の最終Top-K `(ItemId, Score)` は各規模3/3で一致した。

小さいchunkを隣接chunkへ積極的に結合する実験も同じ課題で行った。最大1,024候補まで結合する版の10万件登録中央値はfull 704.812/indexed 912.987 ms、検索完了中央値は175.880/175.211 msで、小chunk版より悪かった。この結合条件は戻した。どのchunk複製とworker分割が時間差を生んだかのcall-site計測は未実施なので、一般corpusでの最適chunkサイズとは主張しない。

`Engine::memory_diagnostics()` とmemoryベンチには、現在の候補順pointer列payloadと、直前・現在の版の間で共有chunkを一度だけ数える更新pair payloadを追加した。10万件・1標本の最終小chunk版では登録後の現在値803,056 B、最後の登録batchにおけるpair 812,304 B、散在する256候補の更新後の現在値803,040 B、pair 1,272,528 B、全候補を入れ替えるAtomic commit後の現在値804,128 B、pair 1,607,168 Bだった。これは候補pointer列だけの算術的部分集計であり、更新中の一時Vec、旧Item本体、さらに古いjob版、allocator、process RSS peakを含まない。RSS checkpointはAtomic stagingの全Item複製も含むので、このpair値を全プロセスの更新peakとは呼ばない。Storeの実試験ではID順がMap oracleと一致し、未変更chunkを共有し、原文更新後に旧版を保持し、Atomic staging/commitで可視版を一度に切り替えることを確かめた。10万件のbatch/Atomic/event replayのfull/indexed間では16 checkpointすべて最終Top-Kが一致した。

Store変更ごとに全件共有配列を作り直す対案は、探索・読みbatchが多数到着するこのCLIでは各batchにO(N)のpointer複製を移すため採用しなかった。ただしこの対案の実装・実測比較、更新中の実RSS peak、10万/100万件の十分な反復、Snapshotを長く保持する利用者のメモリ費用は残る。P13の現在の測定は固定Darwin arm64・合成英字corpusであり、日本語混在の初回正解とCLI描画p95には外挿しない。M3のP19、P10の追加oracleと残る比較へ進む。

最終release CLI SHA-256 `2c2642c4357b1c80a29907feba0abc799234c36bc578f3ff03ebe637b99f3db0` を実PTYで回帰した。ローカルMigemo辞書、1,030雑音、即時paste `konkai`→`今回.txt` は3/3で対象が表示され、入力→対象byteは41.019/23.258/23.063 ms、trace破棄0だった。60候補の `project` で55回Downする課題も3/3で56位へ到達し、全操作4.508/2.945/3.471 ms、trace破棄0だった。いずれも合成課題のPTY byteであり、画面frame完了やp95の根拠ではない。現在の差分は `cargo test --workspace`、`cargo test --workspace --no-default-features`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、Python構文検査、`git diff --check` を通した。P13の対案・peak比較と計画全体は未完了として保持する。

## 17. P19検索通知と描画coalescing（2026-09-16）

P19では [main.rs](crates/engine-cli/src/main.rs) のquery確定後8 msごとの `latest_snapshot()` 再試行を、既存の `Engine::subscribe()` の通知で起こす方式に替えた。専用notifierはcoalesced通知を待ち、Sharedのmutexを保持して起床epochを進めてcondvarを通知する。検索側は処理前のepochを記録し、待機直前にrequest・result limit・停止とepochの変化を確認する。これによりSnapshot到着や新入力が処理と待機の間に入っても起床を失わない。queryコンパイル結果はSnapshot通知だけでは失敗時を起こせないため、PendingQueryがある間だけ8 ms再試行する。subscribeまたはnotifierの障害時も同じ再試行へ戻す。初期版notifierは停止確認のため32 msのblocking timeoutを使ったが、最終版は [runtime.rs](crates/engine/src/runtime.rs) の `Subscription::recv_or_cancel` とCLIからの停止channelを使い、Snapshot待機だけを直ちに解除する。キャンセルchannelを優先し、Engine本体のqueryや候補は変更しない。

通知だけを有効にした初回5標本では、同じ1,000漢字雑音＋`今回.txt`、ローカルMigemo辞書、即時paste `konkai` のrepaintが基準の91–131回から137–149回へ増え、子CPUも増えた。そこでrepaint workerが同じ入力世代の更新を2 ms以内でまとめ、最新Shared viewを一度描画する。queueを受けた時点で新しい入力世代なら間隔待ちを適用せず、閉じる直前の最後のqueue通知も捨てない。ただし旧世代のsleep中に新入力が入った場合は残り最大2 msを待つ。容量1のqueueだけでなく、printの間隔でも連続Snapshotをまとめる。8 ms間隔は5標本で対象表示p95を悪化させ、4 ms間隔の最終build20標本も基準より対象表示p95が約3 ms長かったため、2 msを残した。

コミット `3950f01` のP13基準とP19の最終release CLI SHA-256 `0d07e75ec2b361c83901d4d0f96dd3f43c6fbd5bd3419dd13bad6bb5d31f9a29` を、同一Apple M3/macOSの実PTY・各40標本で比べた。基準は20標本ずつ二組、最終版は40標本一組で、どちらも対象表示40/40、通常trace破棄0。最後の入力byte→対象PTY byteのp95は基準23.494 ms、P19 25.545 ms、中央値22.702→24.047 msだった。入力trace→最初のrepaint APIの中央値は1.943→0.111 ms、p95は2.086→0.246 ms。1queryのrepaint回数中央値は128→10回、Snapshot取得回数中央値は127→150回。子全体のuser CPU中央値は41.337→40.050 ms、system CPU中央値は19.816→19.308 msだった。同じ意味の2 ms版の先行40標本では対象PTY byteのp95が24.493 msであり、短い標本・実行順の揺れを含む。最終版では対象PTY byteの中央値・p95が基準より約1–2 ms遅く、入力直後のrepaint API・描画回数・CPU中央値には改善が見えた。候補到着を早く処理する分Snapshot取得は増える。PTY byteもterminal frame完了ではない。分位点の小差を一般的な表示速度改善と断定しない。

静かな活動中検索の比較には、原表記1件を登録し、読み状態をBuildingに保ち、見つからない入力で検索完了Snapshotを出してから5秒間更新を止めるignoredテストfixtureを使った。同じテストバイナリのlegacy 8 ms再試行と通知待ちを切り替えた試行では、検索loop反復が520→7回、whole-child user/system CPUは10.155/15.120→10.088/6.690 msだった。別の各3標本ではwhole-child CPU合計の中央値が約19.848→18.158 ms。CPU値はsetup・teardownとOSスケジューリングも含むため、5秒の静止区間だけのCPUとは呼ばない。検索loopが静止中に再試行しなくなることは反復数で確認した。

既存の遅い読み到着、新query、発見追加、選択維持のCLIテストが通り、repaint queueを100回連続通知して最後のprintを確認するテストも加えた。2 ms最終版の60候補・55 Downの実PTY3標本は3/3で56位へ到達し、通常trace破棄0だった。raw byte burstの`konkai`はP13基準・P19の両方でPTY timeoutとなり、最後のpromptは`k`だけだった。これは今回の通知変更の回帰とは判定しないが、typed/paste以外の入力受信問題として追跡する。全体テストでは既存の非同期Engineテスト二つがSnapshot公開順で診断hit/missやsequenceだけ動いて失敗することがあり、表示数・順位・evidence共有・counterfactualの非公開結果を保ったまま公開順に依存しない期待値へ直した。P19の追加測定として、frame完了までのp95、静止区間だけのCPU、CLI全体の発見・読みworkerを含む終了時間、10万/100万候補での描画ちらつき・CPUを残す。P10・P13の未実施比較と計画全体は継続する。

32標本の静かな活動中検索で停止からsearch worker joinまで測った。32 ms timeout版は中央値26.952 ms、p95 32.882 ms、最大36.858 ms。キャンセルchannel版は中央値0.086 ms、p95 0.180 ms、最大0.221 msだった。この区間はsearch workerとnotifierのjoinだけで、CLI全体の発見・読みworker・端末終了は含まない。後者の同じテストバイナリで静止5秒のlegacy 8 ms再試行と通知待ちを各3標本実行すると、loop反復は431–453回対7回、whole-child CPU合計中央値は10.290対5.345 msだった。setup・teardownとOSの揺れを含むため静止区間だけのCPUではない。最終release CLI SHA-256 `f413c478312ad41ea2b3d8b1349bf326123610db0e74c98e698b0ec08c8a0359` の実PTYでは即時paste `konkai`→`今回.txt` 10/10、60候補・55 Down 3/3、通常trace破棄0だった。

現在のP19差分は `cargo test --workspace`、`cargo test --workspace --no-default-features`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、PTY計測器のPython構文検査、`git diff --check` を通した。P19は通知・coalescing・停止待機を実装したが、上記残課題と計画全体の完了とは扱わない。

## 18. P07通常drain中の終了キャンセル（2026-09-16）

P19の終了測定をCLI全体へ広げるため、[bench_cli_pty.py](scripts/bench_cli_pty.py) にCtrl-C送信から `wait4` による子終了確認までの観測時間を加えた。1,000漢字雑音＋`今回.txt`、実Migemo辞書、即時paste `konkai` のP13基準40標本は対象40/40、終了観測p50/p95/p99が8.670/16.786/18.227 msだった。P19のキャンセル可能なSnapshot待機版（SHA-256 `f413c478312ad41ea2b3d8b1349bf326123610db0e74c98e698b0ec08c8a0359`）40標本も対象40/40で、終了観測は8.185/9.647/145.473 ms。最後のp99は1件の外れ値で、そのtraceは `reading_drain` が約140.8 ms、終了時の1,001 ticketすべてAdded・Cancelled 0を示した。発見ticket channelが先に閉じて読みworkerが通常の `shutdown_report()` へ入ると、そのjoin中にCLI停止が届いても既存の `cancel_shutdown()` 分岐を選び直せなかった。

[enrich.rs](crates/engine/src/enrich.rs) にworkerのキャンセルflagを共有する `EnrichmentCancellation` handleを設け、queue生成時にCLIのSharedへ登録した。`Shared::stop()` は状態lockの下で停止を確定すると同時にそのhandleをcancelする。生成と停止が競合して登録が後になった場合も、その場でcancelする。これで通常drainが始まった後でも、workerが次の未開始jobへ進む前に停止を見られる。provider呼出しが進行中なら戻るまでjoinは待つ。元表記は保持し、キャンセルしたticketは明示的なCancelled outcomeとFailed読み状態になる。gate付きqueueの `shutdown_report()` 中にhandleをcancelし、後続jobが実行されず原表記検索が残るテストを加えた。

修正後release CLI SHA-256 `47b70bb913cb1efd355859583a3bc84aa86414b6824345b8562f079c4cd7db5b` を同条件で40標本ずつ二組測った。対象80/80、通常trace破棄0、未完了・invalid読みoutcome 0。終了観測p50/p95/p99は4.954/5.579/5.902 ms、最大5.902 msで、各標本のCancelledは169–297件だった。対象PTY byteのp95は基準23.969 ms、修正版24.290 ms、修正版p99は46.159 msで、初回表示tailの改善までは確認できない。観測器はPTY readと `wait4` のloopで時刻を取るので、値は実際の終了syscall時刻ではない。この80標本で145 ms級が出なかったことは無制限の終了上界の証明ではなく、provider内部の協調キャンセルや10万・100万ticket時のjoin分布、frame完了と入力受信の課題は残る。

この差分は `cargo test --workspace`、`cargo test --workspace --no-default-features`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo build --release -p kasane-cli`、`cargo fmt --all` を通し、実PTY80標本を完走した。計画全体の未実施比較は保持する。

## 19. Q04未知漢字を挟む順序付き混在読み（2026-09-16）

直前版は `今回𪚥内科` を発見・登録しても、IPADICが読める `今回` と `内科` の個別読みだけを付け、`konkai𪚥naika` という入力に対応する全文経路を持たなかった。Q04ではstem内の既知語をかな／標準打鍵列、未知漢字を元表記のまま並べた `ReadingMixed` と `ReadingMixedRomaji` を追加した。語ごとの原文範囲を保持し、全未知の名前には派生読みを付けない。混在打鍵列は値全体の一致または接頭辞だけで評価し、未知漢字を飛ばす打鍵列を「完全読み」として扱わない。混在経路のexactは一般順位区分の `MixedReading` 品質で、完全に読めた `ReadingExact` とは区別する。stemごとの混在打鍵列templateをcacheし、別候補・別value indexに使う時は原文範囲を張り直す。

同じ16候補・13課題・4構成、実IPADIC・同一Migemo辞書・同一スコア器の固定Snapshot比較では、直前版の `konkai𪚥naika` 課題はA/B/C/Dすべて到達不能だった。変更後は候補読みを使うB/Cと辞書なしDで対象が順位0、入力側辞書だけのAは引き続き到達不能だった。他の49構成×課題の到達・順位・Recall@20はこのfixtureで不変だった。対象の派生表現は2件・text合計21 B・原文span 2件から、4件・61 B・8件へ増えた。異なる未知漢字を持つdecoyと、入力側の未知漢字を変えた負例は一致しない。索引は混在打鍵列を登録し、固定候補のDではpriority-at-query-startがfalseからtrueへ変わった。この小さい合成fixtureの順位0を一般的なRecall保証とは呼ばない。

費用は直前コミットを別worktree・別Cargo targetでビルドし、同じprovider-cache課題をプロセス交互順に各4標本測った。100種類の混在stemを9回再利用する課題のwarm-call p95は直前版3.084–3.834 μs、新版6.416–6.708 μs。混在打鍵列templateをcacheする前の新版9.625–9.833 μsより下がったが、直前版より重い。900種類のcold-only課題のcold-call p95は直前版5.500–5.708 μs、新版11.708–12.500 μs。保持payloadの算術的下限は100種類で50,900→98,900 B、900種類で458,100→890,100 B。900種類の試験後process RSS checkpointは直前版4,432–4,512 KiB、新版5,024–5,088 KiBで、peak値ではない。正解への新経路に追加の解析・表現・索引費用があるため、P05/P06とQ05以降の候補配置比較でこの費用を再評価する。

release CLIの実PTYでは、100雑音＋対象、即時paste、辞書なし／実Migemo辞書あり各5標本で対象5/5ずつ表示された。入力→対象byteは辞書なし4.011–7.943 ms、辞書あり5.006–5.165 ms。直前版を別release binaryで実行した完了後の辞書なし3標本は対象0/3だった。さらに対象を下位ディレクトリに置き、1,000雑音、実辞書、即時pasteで発見・登録・ticket送信・読み追加のすべてを入力後に起こす3標本は、対象3/3表示、入力→対象byte 24.642–25.233 ms、読み未処理0・ticket未解決0・trace破棄0で収束した。これはPTY byteの観測でありframe完了ではない。初回対象診断は他候補の読みが進行中なら `building` のままでよく、[bench_cli_pty.py](scripts/bench_cli_pty.py) の収束判定を最終Snapshotのpending数とticket outcomeで検査するよう修正した。

Q04の受入fixture、workspace test、no-default-features test、Clippy、fmt、release buildを通した。未知漢字の実際の読み、混在かな経路の広い部分列一致による誤提示率、10万/100万候補の登録・cache・索引費用は未検証である。Q05のフィールド別読みと共有親ディレクトリ、Q06のstem長・表現上限へ続ける。

## 20. Q05ファイル名・直近parentの候補読み（2026-09-16）

CLIはstem・ファイル名・相対パスに加え、直近parentの表示名を独立フィールドとして登録し、漢字を含むstem/name/parentを同じIPADIC providerで解析する。拡張子付きnameの全体かな経路と、読める部分だけを打鍵列へ変換して拡張子を元表記のまま残す厳密な混在経路を付ける。parent名は専用の有界cacheで辞書解析結果を共有し、各候補に登録する時だけ原文範囲・field/valueを張り直す。name/parentの派生表現は各3件に抑え、stemの8件を先に保持する。Store・enrichment・counterfactualのItem全体上限は同じ16件へ統一した。providerのname/versionを更新し、旧辞書・読み規則版の表現と混用しない。

辞書なしの実Engine fixtureでは、`shoukakinaika`→`消化器内科/notes.txt` はparent読みで到達し、`消化器外科/notes.txt` は外れる。`naika` でも全parentかな経路から対象を拾えるため、3件制限で語単位componentを落としてもこの部分検索は保たれる。`konkai.txt`→`fixture/今回.txt` はnameの混在打鍵列で到達し、`.md` は外れる。読みの元範囲を親segmentへ投影し、表示パス上の `消化器内科` だけをハイライトする。`たみっち.jpg`→`タミッチ.jpg` は既定のかな種正規化で到達し、別拡張子の `.png` は外れるため、同じ内容の追加派生表現は作らなかった。stem8件・name3件・parent3件を持つ境界fixtureは14件を失わずReadyで公開した。

共有cacheの単体費用比較は、同じparent名を900候補へ付けるrelease providerベンチをcache on/off交互に各5標本で行った。onはmiss1/hit899・保持payload下限199 B、offはcache記録0で、出力checksumは一致した。per-call p95はon 3.334–7.041 μs、off 4.167–8.916 μsで双方に外れ値があり、短い標本から大きな速度改善を主張しない。親名の解析は共有できるが、表現の組立てと原文範囲の張り直しは候補ごとに残る。

別プロセスの [parent_corpus.rs](crates/engine-cli/benches/parent_corpus.rs) は、同じ親名を持つ10,000候補の原表記フィールドを固定し、候補側parent表現だけを有効/無効にして各3標本を交互に測った。原表記だけなら `shoukakinaika` のMatcher到達0/10,000、読みありなら10,000/10,000で、読みありの専用cacheはmiss1/hit9,999だった。parent4表現の初期案は40,000表現、Engine計上payload 54,714,496 B。3表現案は30,000表現、51,194,436 Bで3,520,060 B減り、到達と上記fixtureを保った。原表記だけの計上payloadは29,914,027 Bなので、3表現案でも追加21,280,409 Bが残る。登録後のprocess RSS checkpointは原表記57,760–57,840 KiB、3表現89,520–91,232 KiB。provider解析合計20.834–32.926 ms、Store登録71.142–73.046 msから114.135–130.464 msへ増えた。これは固定合成corpus・release・同一機上の少数標本で、process peakや実データのp95ではない。親表現の正規化文字列・PreparedChar・origin spanをファイルごとに重複保持しており、P20で構造的共有を比較する。

実release CLIのPTYは辞書なし、100雑音、即時pasteで、parent読み `shoukakinaika`→`消化器内科/notes.txt` とname読み `konkai.txt`→`今回.txt` が各5/5表示された。入力→対象byteは前者4.106–9.990 ms、後者3.741–5.920 ms。実Migemo辞書あり・1,000雑音・入力後の発見/登録/queue/読み追加を要求したparentの別3標本も3/3表示、最終pending/ticket未解決/trace破棄は各0だった。この辞書あり課題の初回表示は入力側辞書がparent漢字を直接拾えるため、読みが初回表示を生んだ根拠にはせず、辞書なしの課題でそれを確認した。PTY byteはframe完了ではない。

Q05の差分は `cargo test --workspace`、`cargo test --workspace --no-default-features`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo fmt --all -- --check`、`cargo build --release -p kasane-cli`、Python構文検査、`git diff --check` を通した。既存の16候補×13課題×4構成のprovider品質fixtureではQ04後の52課題中、到達・順位・Recall@20の変更が0件だった。Q05の機能fixtureと登録・cache費用は確認できたが、同じ親が多数のファイルに付くとRAMが増える。P20の完全同値なparent派生表現共有、10万/100万候補の更新中peak、未知名と長いフィールドのQ06を引き続き比較する。

## 21. P20直近parentのPrepared表現共有（2026-09-16）

Storeはparentフィールドの値0にのみ由来する派生表現を、元の親名・正規化設定・表現種別・派生文字列・原文span・provider identity・confidence・costが完全に等しい場合だけ共有する。hashは照会キーであり、衝突時にも全内容を比較する。Item ID、親フィールドの原文、相対パス、revision、索引postingは候補ごとに保持する。共有表現には `Arc`、Storeのinternerには `Weak` を使い、削除後の表現をcacheだけで延命しない。親名512 byte超は共有せず通常の検索表現として登録する。internerは最大4,096 hash key、key当たり4候補、保持する元親名文字列の合計2 MiBでFIFO evictionする。上限はcacheの保持量を制御するもので、現在のSnapshotや索引を含むprocess peak RAMの保証ではない。

Q05のparent3表現版を保存した実行ファイルと、共有版の [parent_corpus.rs](crates/engine-cli/benches/parent_corpus.rs) を別process・交互順に各5標本測った。いずれも同じ親名を持つ10,000候補へ30,000件の派生表現を付け、`shoukakinaika` は10,000/10,000へ到達した。共有版のPrepared表現は参照30,000件、実体3件で、intern hit29,997・miss3・eviction0だった。Engine計上payloadは51,194,436→35,896,533 B（15,297,903 B減）、登録後RSS checkpointは89,472–89,712→76,384–76,592 KiB、登録は114.008–117.018→97.935–100.148 ms。complete queryは9.248–10.967→9.240–10.769 msで、明確な検索時間改善は確認できない。これは固定合成corpusの少数標本で、process peak、一般的な名前分布、10万/100万件のp95を表さない。

同じ親を持つ2候補の更新・provider版変更・削除、hash衝突、正規化設定変更、512 byteを超える親名、cache上限のテストを追加した。Engineのmemory diagnosticsは共有 `Arc` のPrepared実体を一度だけ計上し、総参照数・異なる実体数・cache hit/miss/evictionを分ける。非parentの派生表現も `Arc` になったため、ユニークなstem/nameが多いcorpusでは追加のallocation/間接参照があり得る。次の規模比較ではその費用と、候補更新中のSnapshot共存・RSS peakを測り、Q06の長いフィールドと読み表現数の制御に進む。

## 22. Q06長い名前の区間読みと選択予算（2026-09-16）

従来のCLI providerはstem/name/parentが512 byteを超えると、そのフィールドの読み付与を丸ごと省いていた。長い値は原文を保持したまま書記素境界で最大512 byteの区間へ分ける。フィールド先頭、漢字列の始点、連続漢字列中の448 byte間隔を基礎窓とし、最後の窓でLinderaが認識した漢字語の始点から末尾への窓を最大4件加える。基礎窓最大28件、追加4件で解析窓の合計を32件に抑える。各派生表現の原文spanは元フィールドのbyte位置へ戻して再検証する。複合語の最後の数語に対する経路を少なくとも一つ選び、残りのstem8件・name/parent各3件は新たに被覆する原文範囲、ローマ字経路の検索価値、被覆長、confidence、原文位置とcostで選ぶ。表現は元フィールド値内だけで照合し、別フィールドや別候補へ跨がない。

512 byte窓内でも、長い英字列をLinderaが多数のtokenへ割ると、全文読みのorigin spanが数百個になる。長名専用経路では全文表現のspanが64件を超えた時点でその全文構築を止め、認識できた漢字tokenには短いかな・ローマ字経路を残す。切り捨ては、長いフィールド値の解析試行数、表現上限に触れた区間数、捨てた表現数、32窓予算から外れた漢字窓数、512 byte超の単一書記素数、spanが重すぎて省いた全文経路数として計上する。これらはファイルの重複排除後の件数ではなくprovider呼出し回数に基づく。読みworker終了後のCLI状態へ `readings limited` と理由別件数を表示し、元表記の検索は維持する。provider identityの読み規則版はv7へ更新した。

実providerとEngineのfixtureでは、旧512 byte境界をまたぐ「今回」、長い英字を挟んだnameとparentの末尾「消化器内科」、連続漢字170字の後の「消化器内科.txt」を到達させ、原文末尾だけをハイライトした。「消化器外科」は同じクエリで外れた。漢字窓が32件を超える試験では最後の窓を残して打切り件数を記録し、512 byte超の単一書記素は途中で切らず、後続の「今回」を拾った。実macOS上でも170字＋「消化器内科.txt」（計512 byte超）のファイルを作り、辞書なし・100雑音・即時pasteのPTYで `shoukakinaika.txt` が3/3表示された。入力から対象byteまで11.275–25.594 ms、対象の読み解析到着は入力後7.858–15.334 ms、trace破棄は0だった。PTYは最初の表示で停止するため、全読みticketの終端・frame完了・全候補の最終順位はこの数字から主張しない。別の固定16候補×13課題×4構成では、Q05時点の52 taskとの到達・順位・Recall@20・provider表現数の差が0件だった。

[provider_cache.rs](crates/engine-cli/benches/provider_cache.rs) の `long-tail` は100種類の長名stemをcold1回＋warm9回照合する。最終v7版の別process交互順5標本ではcache offのcold-call p95が251.875–297.042 μs、warm-call p95が254.917–262.875 μs、onのcold-call p95が110.542–118.459 μs、warm-call p95が106.416–111.208 μsだった。onは解析区間cache102件・保持payload下限79,251 B、offはcache0で、選択表現の内容は同じだった。100候補のcold登録で表現800件・origin span1,500件・派生文字列12,900 B。初期Q06試作では同じ合成入力から表現800件・origin span97,900件・派生文字列114,100 Bを記録しており、span64件の全文抑制で保持対象が大幅に減った。ただし試作との比較は少数の別buildで、最終版は末尾token窓も追加しているため、その前後の応答時間や実データRecallの直接比較とは扱わない。

有限のItem16件・フィールド別スロットと32窓予算では、長名中のすべての正当な読みを保持する保証はない。省いた窓、未知漢字、64 spanを超える複合経路については読み状態の件数を根拠に診断する。長い名前が多い実corpusの末尾Recallと誤一致、parent共有の512 byte閾値、登録キュー中のRAM peak、10万/100万件の登録時間は未測定であり、次のQ07以降の共通比較データへ加える。

## 23. Q07第一段：混在入力の順序付きローマ字区間（2026-09-16）

標準RomajiTableの311キーを確認すると、現行規則では各キーの読みは一つだけである。英字だけの完成入力はQueryCompilerがliteralとかなを別経路として保っており、この範囲で全ローマ字化経路の直積が増えるわけではない。今回実際に落ちた境界は、未知漢字を挟む候補 `今回𪚥しち` と、IMEとして妥当な混合綴り `konkai𪚥shiti` だった。候補providerの全体打鍵表現はIME風・慣用風の二経路に限られ、入力側の標準かな変換は英字のみの項を対象にするため、修正前の実provider＋Engineでは対象へ到達しなかった。

第一段の修正では、漢字を含む一つの入力値を英字runと漢字・かなのliteral区間に分ける。3文字以上の英字runを標準IME規則で完全にかなへ変換できた場合だけ、順序を保った混在かな経路を入力側へ追加する。未知漢字は入力と候補で同じ原文字を要求し、読みを推測しない。元のliteral経路はQueryCompilerが維持する。数字・ASCII記号を含む入力にはこの混在変換を適用しない。辞書なしのRomanKanaExpanderと、compact辞書ありのRustMigemoの両方へ同じ経路を追加した。RomajiTableは完全な変換文字列ではなく規則単位の借用選択肢を返し、QueryCompilerは同一区間の接頭辞と次区間の境界を共有する非循環グラフへ追加する。TypoExpandingとCLIのexpanderもこの契約を転送するため、この混在検索は完成文字列の直積を列挙しない。Expanderを直接呼ぶ既存APIは完成文字列を返すため、そこだけは区間当たり256候補・一項4,096完成経路を明示的なエラー上限にし、黙って省くことを避ける。

実IPADIC providerを使うfixtureでは、修正前に対象が不一致、修正後に `konkai𪚥shiti` が `今回𪚥しち` へ一致し、未知漢字が異なる `今回𪚢しち` は一致しない。結果の品質は `MixedReading` であり、未知漢字を含む原文範囲とstemのハイライトを保持した。最終共有DAG版のサンプルCLI release PTYでは、100雑音・即時paste・対象 `今回𪚥しち.txt` の3標本で、辞書なし3/3・実compact辞書あり3/3表示し、表示順位は各標本0、trace破棄0だった。入力から対象byteまで辞書なし5.557–6.669 ms、辞書あり5.587–5.838 ms。この再実行はwarmな少数標本であり旧版との速度比較ではない。PTYは初回対象表示で止まるため、端末frame完了はこの値から主張しない。

既存の16候補×13課題×4構成の固定品質probeでは、Q06時点の52 task行とのstatus・matcher到達・順位・Recall@20の差は0件、32 summary行の差も0件だった。混在入力の1 taskだけ、最良の根拠が候補側打鍵列のliteral（cost343）から混在かな（cost322）へ移り、priority候補数は4から5へ変わった。これは一つの固定データであり、一般的な誤提示率や人口集団のRecallは示さない。

合成の複数読み規則 `x → あ/い` を漢字の前後計14位置へ置いた小グラフ試験では、すべて「い」の対象は1-bestと先頭128件のN-bestから消え、共有区間グラフでは一致cost0になった。state/edgeは1-bestが31/30、N-bestが1,294/1,293、共有版が31/44。出力が接頭辞を共有する `x → し/しゃ` の試験も両経路を保った。releaseで同じtest executableを5 process直列に動かし、各processでクエリ構築500回・照合2,000回のp95を測ると、構築は1-best 3.167–3.417 μs、N-best 152.541–173.500 μs、共有版4.208–5.333 μsだった。三方式とも到達する先頭候補への照合は順に1.334–1.375 μs、1.459–1.541 μs、1.500–1.542 μs。末尾正解の不一致と一致の照合時間は比較できない。方式順を固定したwarmな小データであり、実標準規則のRecall増分、入力から画面までの速度、10万件の費用は示さない。

第一段時点では入力側の変換区間だけを共有し、候補側の原表記・読みを同じ原文位置で切り替えるグラフはなかった。このため、既知漢字を表記のまま残して後ろだけ読みで照合する `消化器naika` はまだ到達しなかった。第二段でこの候補側の問題を検証し、入力側1-best・有界N-best・共有区間グラフの実検索課題比較、候補生成漏れ、state/edge数、クエリ構築・照合時間、正入力の改悪は引き続き測る。

## 24. Q07第二段：一つの候補値内で表記と読みを共同照合（2026-09-16）

全文かな表現のOriginSpanが同じフィールド値の連続した語区間を覆う場合、その元表記とかな読みを各区間の二枝として扱う。入力側QueryGraphと候補側の順序付き区間をDPで同時に進め、区間末尾で同じ状態を併合する。全区間の完成表現を列挙・登録しない。候補側の原表記と読みから各一文字以上が実際に照合された経路だけを共同一致とし、provider出典と表現costを一回使う。元表記の完全一致区分を昇格させず、共同経路は`MixedReading`と表示する。読み一語の内部に原表記から切り替える位置を捏造しないため、単一OriginSpanや重複・逆順の由来からはグラフを作らない。元書記素の範囲を枝に保持し、Top-Kの根拠を同じDPで再計算する。

実IPADICの`消化器内科`では少なくとも二つの語OriginSpanがあり、修正前の`消化器naika`不一致から、修正後はその入力と`しょうかき内科`の両方で一つのstemへ一致した。順序を逆にした`内科消化器`、別語の`消化器外科`は不一致で、原文「消化器内科」の全範囲だけをハイライトした。対象値を`消化器外科`へ更新した後、同じクエリ世代の新Snapshotから旧候補の一致が消えることも確認した。小さな完全表現の対照では、区間内で元表記の`a`と読みの`y`を誤接続せず、密な一致とギャップ・先頭スキップのscore/traceが通常の単一文字列照合と一致した。DP予算超過とキャンセルは明示的なエラーになる。共同経路だけが予算超過した際、既にある原文・単独読みの一致は維持し、どの経路も一致しなければ資源制限として診断する。

同じ16候補・15課題・4方式の評価器を、修正前commit `3f92be4` と現版の独立したbuildで比較した。従来52 task行・32 summary行の到達、順位、Recall@20に差はない。追加した二課題`消化器naika`と`しょうかき内科`は、入力側のみAでは修正前後とも不一致、候補読みを使うB/C/Dでは計6行が不一致から順位0・Recall@20ありへ変わった。これはBに対するCの追加利益を今回の二課題では示さない。最終release CLIのPTYは100雑音・即時paste・各3標本で辞書なし/compact辞書ありとも3/3表示、各順位0、trace破棄0。入力から対象byteは辞書なし3.314–10.098 ms、辞書あり2.483–8.370 ms。初回表示で停止するため、その時点ではほかの読みticketが37–85件残り、最終検索や画面frame完了の値ではない。

release専用の合成no-match scorer probeでは、QueryGraph15 state、元表記5文字・読み7文字、二語・選択枝の合計12文字を32 batch×128回ずつ処理した。同じ最適化済みtest executableの5直列processで、従来の原文＋全文読み二表現の照合p95は201–247 ns/呼出し対、追加の共同DPは244–299 ns/呼出しだった。共同scratch保持容量は4,096 B。固定の短い不一致・warm dataを測っただけであり、候補登録費用、実パス分布、Top-Kや10万件の入力から表示までの速度には外挿しない。

別の`mixed_corpus`では、実IPADIC providerを用いて「消化器外科」9,999候補と「消化器内科」1候補を同じstem/相異なるpathで計1万件登録し、派生表現は計6万件、workerは4件に固定した。修正前commitと現版へ同一ベンチファイル・manifestをコピーし、別のrelease targetでbuildして交互順の別processを5組動かした。修正前は対象不一致、現版は1/1一致・順位0。最終版では候補グラフの配列をboxed sliceにし、default StoreLimitsの1 MiB内に収まる区間offsetをu32で保持した。Engine計上の保持payloadは56,981,054→58,781,054 B（追加1,800,000 B、180 B/候補）で、初期共同グラフ試作の追加3,600,000 Bから半減した。登録後RSS checkpointは旧94,896–95,104→現97,664–97,840 KiB、登録時間は103.939–106.014→106.134–107.912 ms。検索完了の壁時計は旧6.414–6.536→現6.529–7.782 ms、4 workerの採点時間合計は旧8.273–11.176→現12.548–15.859 msだった。現版の追加採点費用は観測されるが、対象一致に伴うTop-K費用と少数標本の揺れを分離できず、一般的な検索p95の増分はここから主張しない。同じ医学語を大量反復した合成条件であり、実ファイル名分布・登録中のRSS peak・10万件は未測定である。

Q07の次の検証には、語内切替を必要とする複合語、候補打鍵列を同じ境界へ接続する方式、OriginSpanが欠けた未知語、長いname/parent窓、数字・拡張子を含む保護入力を加える。現在の共同DPは漢字と別の文字種が混じるFuzzy語に限定し、数字・記号を含むContiguous語には適用しない。任意の共同経路が予算切れになっても別経路で一致した場合は結果を残すが、より良い共同経路があったかは報告できない。候補の全読み解析、100以上の実検索課題、1万/10万/100万件での追加登録RAM・検索p95・p99、第一段候補生成Recallはまだ未測定である。

## 25. Q07第三段：候補打鍵列の語境界を共同照合へ接続（2026-09-16）

第二段の共同グラフはReadingKana/ReadingMixedだけを対象とし、実IPADICが`消化器内科`へ`shoukakinaika`と二語の原文範囲を付けても、`消化器nka`は不一致だった。第三段では同じ非重複・連続OriginSpanの条件をReadingRomaji/ReadingMixedRomajiにも適用する。元表記の`消化器`と、候補打鍵列`naika`の`nka`を一つのstemで順序付きに照合し、表示根拠は元表記の書記素範囲へ戻す。実providerの回帰試験では、変更前に不一致、変更後に対象1位・`MixedReading`/`ReadingRomaji`の根拠となり、逆順・別語は不一致のまま、更新後の旧候補も消えた。

候補打鍵列へ一般DAGの無制限な部分列スキップを渡すと、従来のReadingRomaji専用補正予算を迂回する。この共同経路は漢字を含むFuzzy語に連続3文字以上のASCII英字runがある場合だけ使い、打鍵枝で候補文字を省く操作は、クエリ受理前のASCII母音を経路全体で最大2文字までとする。受理後の未入力接尾辞は別の予測として残す。小さな対照試験では`naika→nka`と完全`nka`を受理し、子音削除を要する`naxka→nka`と3文字以上の母音省略を要する`naaaika→nka`を拒否した。これはQ13の略記・誤入力モデル全体を完成させた意味ではなく、混在打鍵列の追加経路の明示した上限である。

原値が漢字だけで候補打鍵列がASCII英字だけのとき、入力側の別経路がASCIIを追加しなければ、観測入力のASCII英字は候補打鍵列に順序付きで存在する必要がある。この必要条件で共同DP前に候補を除く。入力側の別名・訂正経路がASCIIを含む場合は条件を使わず、`alias消化器nka→消化器nka`という明示展開の回帰試験で対象を落とさないことを確認した。グラフ構築時に安全条件を一度だけ記録し、各候補へグラフを再走査しない。MixedRomajiや漢字以外を含む元値にはこの簡易条件を流用しない。

同じ16候補・16課題・4方式のprovider品質ベンチを修正前commit`c837a92`と現版の独立release buildで比較した。64課題行のうち、追加`消化器nka`だけが候補読みB/C/Dで不一致から順位0・Recall@20ありへ変わり、入力側のみAは不一致のまま。従来60行の到達・順位・Recall@20には差がなく、40 route/group summaryの変化も新key群3行だけだった。このfixtureの小ささから一般の誤提示率や医学語以外の効果は導けない。

同一の`mixed_corpus`ベンチで実IPADICの1万候補・計6万派生表現・4 workerを登録し、旧版/現版の別release processを交互に5組実行した。`消化器nka`は旧版で対象不一致、現版で1/1一致・順位0。Engine計上保持payloadは58,781,054→60,461,054 B（追加1,680,000 B、168 B/候補）、登録後RSS checkpointは97,600–97,888→99,664–99,744 KiB、登録時間は106.191–113.135→108.738–111.108 ms。検索完了壁時計は7.681–9.427→8.164–8.900 ms、4 workerの採点時間合計は14.069–16.865→16.610–17.690 ms。既存`消化器naika`は両版とも対象順位0で、完了壁時計7.841–8.519→7.285–8.401 ms、採点合計14.322–16.523→15.675–16.414 msだった。未絞込みの第三段中間binary対最終絞込み/有界版も同じベンチを5組測り、`消化器nka`の採点合計は21.465–27.811→16.315–17.636 ms、壁時計8.035–11.634→7.912–9.621 msとなった。ただし候補条件・経路上限を同時に変えた比較で、どちらか単独の効果とは言えない。同じ医学語を大量反復した条件は簡易必要条件に有利で、実ファイル名分布、初回表示、更新中peak、10万件のp95/p99は未測定である。

最終release CLI binaryのSHA-256は`15d8a697921e573854c7e76b4ee0a762faf6b798358293b83d13ffe5626ea08e`。100雑音・即時bracketed paste・対象`消化器内科.txt`の実PTY各3標本では、辞書なし/手元のcompact辞書ありとも3/3で対象順位0、診断は`matched_reading_romaji`、通常trace破棄0だった。入力から対象byteの範囲は辞書なし4.313–7.227 ms、辞書あり3.539–3.840 ms。初回表示で停止した時点の最新Snapshotには読み待ちが32–69/37件あり、最終検索完了・端末frame完了や旧版との速度差を表さない。

残るQ07の本体は、一語内で表記/かな/打鍵を切り替える正当な経路、二つに固定した候補打鍵綴りを越える共有ローマ字化ラティス、OriginSpan不明・曖昧な固有名詞、長いname/parent窓、数字・拡張子の保護語、候補生成の初回到達率である。次はこれらの正負例と実provider群別課題を加え、必要な経路だけを接続し、品質増分・state/edge数・初回正解・RAM/登録費用を同じ条件で比較する。

## 26. Q08第一段：撥音の打鍵境界と長音省略のコスト（2026-09-16）

以下のコスト12と品質比較は第一段の観測であり、次の第二段でコストと辞書なし経路を更新した。

現行のRomajiTableには`n/nn/n'`、`tt`等の促音、小書きかなが既にあったが、通常のQueryPlanは`kan'i`のアポストロフィを引用符として扱い、記号保護はローマ字→かな展開も止めていた。入力中の`n'`をIME打鍵境界として認める条件を「直前がASCII n、直後が母音・非ASCII境界・入力末尾」に限定し、純ローマ字と漢字混在runの変換へ接続した。引用符で囲んだ語は連続literalのままにし、`kan'i→かんい`と`kani→かに`を別候補にする辞書なしEngine試験、`今回kan'i→今回かんい`の混在変換試験を追加した。Mozcの[標準入力表](https://github.com/google/mozc/blob/master/src/data/preedit/romanji-hiragana.tsv)にある`tch→っ`（`ch` carry）をrustmigemo由来の基底表への限定追加として導入し、`tamitchi/tamitti`と`xtu/ltu`の正規打鍵経路を検証した。

従来のReadingVariantsは`syokaki`へ`u`を補って辞書の`しょうかき`へ到達させるが、追加コストが0で、明示した`syoukaki`と区別できなかった。変換前の綴り候補生成で省略した長音文字ごとにコスト12を積み、辞書完全一致・前方一致・二語分割の展開へ伝播し、根拠に`LongVowel`を付けた。明示マクロン/サーカムフレックスの`ou/oo/ei/ee`別綴りは追加コスト0とする。小辞書では`syokaki→消化器`の辞書完全一致が12、`syoukaki→消化器`が0となり、二語分割の境界7を加えた`syokakinaika`の経路は19になった。別の`びる/びーる`辞書では`biru`が`ビール`へ辞書完全一致で展開しないことを確認した。これは広い部分列一致が`ビル`から`ビール`へ低順位で届く可能性まで禁止する仕様ではない。

同じcompact辞書と16候補・16課題・4方式のprovider品質ベンチをQ07最終版と変更後に実行し、64課題行の到達・順位・Recall@20および40集計行の品質合計は一致した。長音省略に依存する6課題行のみ一致コストが上がった。ここから一般の順位改善や性能p95は主張しない。残るQ08は、入力途中の単独`n`の保留・追加入力での再解釈、かな/モーラ側の長音記号や促音揺れ、文脈に応じた`ou/oo/ei/ee`校正、短語・英字語の正入力改悪と誤提示、実入力課題での採否評価である。Q10の接頭辞予測と合わせ、`kan→kani`等を到着・更新を含むイベント再生で確認する。

最後にrelease CLI binary（SHA-256 `b50127449537b7880fbf36ff76a99cae8ef26ccd027277057f1baf1051ad85d7`）を100雑音ファイル・即時bracketed pasteの実PTYで各3標本再生した。`kan'i`は`かんい.txt`を3/3で順位0に表示し、入力から対象byteは0.858–3.697 ms、`kani`は最終収束後3/3で同じ対象を表示しなかった。通常trace破棄は両群とも0。前者は初回表示で停止したため、最終探索や端末frame完了までの速度ではない。

## 27. Q08第二段：長音経路の辞書なし検索への共有と費用校正（2026-09-16）

Migemo内のReadingVariants綴り生成器を共通化し、辞書なしRomanKanaExpanderにも同じローマ字→かな経路を接続した。省略した長音文字のコストは12から5へ校正した。既定のgap開始コスト6に対して12では、密な候補読みへの一致がGeneral区分に残る試験結果だった。辞書なしの小さなEngine試験で`syokaki`による`消化器`読み一致はGeneralからReadingExactへ上がり、`syoukaki`の明示綴りはコスト0のままである。`tokyo`と`tōkyō`も`とうきょう`へ費用10/0で到達する。

辞書なし経路では省略を一語最大2文字、通常は入力7文字以上、拗音を含む場合は5文字以上に限る。64文字を超える語は正規IME経路だけを使う。事前に生成綴り数を数え、既定256件を超える場合は省略可能数を2→1→0へ縮める。元の綴りは残し、候補上限超過による検索全体の失敗を防ぐ。これは明示した探索予算による近似であり、縮めた経路の取りこぼしは残る。Migemo側の明示上限超過は従来どおりエラーとして知らせる。

同じ16候補・16課題・4方式の固定provider品質ベンチをQ07最終版と第二段（`/tmp/kasane-q08-commit-quality.jsonl`）で比較した。64課題行の到達・順位・Recall@20および40集計行の品質合計は一致し、7課題行だけ一致コストが変わった。辞書なし方式Dの`syokakinaika`は189→186、対象順位は変わらなかった。第一段の実PTY binaryは第二段より前のものであり、第二段のCLI初回表示・p95/p99は未測定である。Q08の残りは単独`n`の保留と再解釈、かな/モーラ長音、短語と英字名の誤提示率、実検索課題でのコスト校正である。

## 28. Q08第三段：未完IMEキーの予測と入力世代の置換（2026-09-16）

辞書なしRomanKanaExpanderへ、既存RomajiTableの予測走査を接続した。単独`n`と`sh`等の未完二文字キーだけを対象とし、`go`等の完成した二文字英字は従来どおりliteralだけにする。`nn`と`n'`は「ん」の確定打鍵である。予測は一語最大32件に制限し、既定のprefix費用12と`Prediction`根拠を付ける。候補文字列と完全に一致してもReadingExact区分へ上げず、General区分・Prefix品質とする。これにより予測接尾辞を通常のかな一致や入力削除誤りと区別する。

Engineの二候補試験では`kan`に対し`かん`を確定一致として先頭にし、`かに`も予測候補として保持する。続けて`kani`を送るとQueryRevisionが進み、`かに`だけがReadingExactで残り、予測根拠は消える。CLI search-loopのイベント再生でも`kan→kani`を入力し、旧`かん.txt`が表示へ戻らないことを確認した。同じ16候補・16課題・4方式の固定provider品質ベンチ（`/tmp/kasane-q08-pending-provider-quality.jsonl`）は第二段と64課題のoutcomeおよび40集計が一致した。予測上限による取りこぼし、一般的な一・二文字入力の誤提示率、入力接頭辞ごとの初回正解時間は未評価であり、Q10/Q11にも残す。Q08の残りはかな/モーラ側の長音・促音揺れと、実検索課題による長音費用・誤提示率の校正である。

現行release CLI（SHA-256 `621b3a4e6d850e2a278d0ef6cf924913c9a9c55ed97797eaa3936598d6eafbbe`）を100雑音・即時pasteの実PTYで別process各3標本実行した。`kan→かに.txt`は3/3で`dictionary_prefix`として表示され、最終入力byteから対象byteは1.061–5.323 ms。`kani→かん.txt`の不在確認は完全収束後3/3で成功し、入力から完了は7.029–13.686 ms。通常/対象trace破棄は全6標本で0だった。3標本のPTY byteでありframe完了の分位点でも、一つのprocessで`kan→kani`を連続入力した時間測定でもない。

## 29. Q08第四段：かな側の長音記号経路（2026-09-16）

正規のローマ字かな変換後に、連続母音を長音記号`ー`へ置き換える限定経路を追加した。`aa/ii/uu/ee/ei/oo/ou`を対象に、一語につき最大2か所、合計32経路まで生成し、置換ごとに費用2と`LongVowel`根拠を付ける。これにより`biiru→ビール`、`koohii/kouhii→コーヒー`へ到達する一方、`biru`から`ビール`を同値経路としては生成せず、「ビル」を先に保つ。`ReadingVariants::NONE`ではこの経路も無効になる。

この上限は組合せ爆発を避ける明示的な近似で、3か所以上の長音記号を必要とする読みは生成しない。固定契約試験で順位、根拠、無効化を確認したが、費用2と32経路の妥当性、短語の誤提示率、実データ上のRecall増分は未校正である。Q08の残りは促音等のかな/モーラ揺れと、実検索課題による長音費用・誤提示率の校正である。

## 30. Q08第五段：促音脱落と拗音大書きの限定経路（2026-09-16）

正規ローマ字変換で確定したひらがな読みに対し、二つの限定変換を追加した。`gakou→がっこう`や`tamiti→たみっち`は、母音を持つモーラの後にあるk/s/t/p行の先頭へ`っ`を補う。`shiyou→しょう`や`kiyaku→きゃく`は、い段かなに続く`や/ゆ/よ`を小書きへ置き換える。各変更は費用4で、候補側ローマ字訂正の一文字欠落・余分字費用4と揃えた。正規の`gakkou`、`tamitti`、`kya`は費用0のままである。`Sokuon`と`SmallKana`を別根拠として保持し、`ReadingVariants::NONE`で無効化できる。

かな側の長音記号・促音・拗音変種は、ローマ字綴り経路を予約した後の既存256件枠を共有し、合計32経路までとする。同種の変更だけを最大2か所まで組み合わせ、ローマ字長音補正済み経路とは促音・拗音を重ねない。漢字を含む混在文字列へ後処理を適用すると既存解釈が増えることを比較中に検出したため、全体がひらがなと長音記号だけの確定読みに限定した。辞書なしRomanKanaとcompact辞書の両経路に同じ変種を接続した。

実provider品質評価を22候補・22課題へ拡張し、`gakou`に英字完全一致`gakou`・正確なかな`がこう`・補正対象`学校`、`shiyou`に英字完全一致`shiyou`・正確なかな`しよう`・補正対象`賞`を同居させた。同じ評価器を直前commit`2009056`と現版で実行し、従来16課題×4方式の64課題行ではstatus、matcher到達、順位、Recall@20、入力解釈、term outcomeの変化は0件だった。新規課題は全方式で英字完全一致が順位0、正確なかなが順位1、補正候補が順位2である。`賞`は全方式で未到達から到達へ、`学校`は入力側Aで未到達から到達へ変わった。候補読みB/Dは`学校`へ従来も広い部分列で到達しており、term費用が189から185へ下がった。比較ファイルは`/tmp/kasane-q08-mora-baseline-quality.jsonl`と`/tmp/kasane-q08-mora-provider-quality.jsonl`である。二つの英字完全一致を守ったことは確認できたが、意味的に補正候補が不正解となる実入力群の誤提示率、一般の英字識別子への副作用、費用2/4の校正は未評価のため、Q08の採否完了条件として残す。

## 31. Q09辞書trie分割ラティス（2026-09-16）

既存の`DictionarySegmentation::TWO_PART`を残し、比較用の`LATTICE`を追加した。LATTICEはcompact辞書のkey trieを読み位置から遅延探索し、既定で二語から四語、一語一文字以上を許す。辞書値は分割状態間のlabel付き辺として保持し、QueryCompilerは完成した表記文字列の直積を作らず共有DAGを直接query graphへ接続する。読み一件当たり状態256、辺4,096、各辞書keyの値256、直接Expansion APIの完成出力1,024を個別に制限し、超過は明示エラーにする。TypoExpandingと混在IME経路も共有DAGを失わず転送する。従来TWO_PARTの左右二文字・二語という意味とCLI既定は変更していない。

小辞書の正例は`しょうかき+ないか`と`とうきょう+と+ちょう`、難負例は同じ語の逆順、短入力は`と+ちょう`である。LATTICEは正例2/2、TWO_PARTは1/2、無効時は0/2へ到達した。逆順は全方式で不一致、既定七文字guardでは短入力も不一致で、`min_reading_chars(4)`を明示した方式だけ短語へ到達した。8文字の読みの各1–4文字keyへ8表記ずつ置いた密な辞書では完成分割の理論値133,184件に対し、共有query graphは34 state・344 edgeだった。直接Expansion APIは通常経路を含む1,026件をemitした時点で上限エラーを返し、黙って切り捨てなかった。

release・100標本の制御ベンチでは、TWO_PARTの二つの正例query構築p50は6.958/6.291 μs、LATTICEは9.209/9.834 μsだった。密な共有DAGはp50 69.375 μs。この差は小さなwarm辞書のquery構築だけで、実compact辞書のfalse positive、provider読みとの重複、入力から画面まで、候補100万件の照合費用を示さない。そのため実装と比較器は保持するがCLIを直ちにLATTICEへ切り替えず、実provider corpusでの増分Recall・誤提示・状態数を次の採否条件にする。Q09の制御条件は満たしたが、製品既定の変更はdeferredである。

## 32. Q10未完入力と確定接頭辞の再利用比較（2026-09-16）

未完入力の意味契約はQ08第三段で実装済みである。単独`n`と`sh`等の未完IME keyは最大32件の`Prediction`経路とprefix費用を持ち、`nn`/`n'`は確定、通常の入力削除とは別根拠である。`kan→kani`では新しいQueryRevisionだけを公開し、`かん`由来の古い予測を復活させない。Q10ではその上に、追加入力で意味が変わらないローマ字接頭辞だけを保持する実験を追加した。

RomajiTableの試作cacheは、現在の末尾がrule trieの未完prefix、より長いkeyを持つterminal、または促音carryなら、そのrule開始位置より前だけを確定とする。次の入力が確定byte列をそのまま含む場合にだけ変換済み出力を再利用し、未確定suffixはexact/predictiveの双方で再計算する。backspace、`sh→shi`、`kan→kani→kan→kan'`、`tamitt→tamitti`をcache無効の全変換と比較し、出力集合が一致した。cacheは8 prefix、prefix当たり64出力、出力文字列64 KiBに制限し、超過時は全変換へ戻る。前回Top-K、候補評価、辞書検索結果は再利用しない。

同じ6候補を使うreleaseベンチで、`sh→shi`、`kan→kani`、`kensak→kensaku`、`tamitt→tamitti`、`sh`から`shoukakinaika`までの各prefixを測った。全prefixで対象が表示され、200標本すべての最終`kani`で旧`かん`候補は不在だった。長い系列では再利用156,400 byte、新規確定73,600 byte、未確定4,000 byte、overflow 0、保持payload最大1,304 Bを記録した。一方、warm-up後に別processで測ったp50 submitは、無効/有効の順に最終`kensaku` 16.500/18.792 μs、`tamitti` 13.542/14.750 μs、`shoukakinaika` 38.125/43.042 μsで、他の途中prefixには改善と悪化が混在した。first-correctも一貫した改善ではなかった。少数候補・同一機・短い文字列の結果で一般的な遅延悪化は断定しないが、既定有効化の根拠にはならない。

したがって確定境界・上限・比較器はopt-in試作として残し、RomajiTableの既定経路はcache用allocationとlockを持たない。Q10の予測・世代置換契約は採用し、接頭辞cacheはdeviated/rejected、実compact辞書のfrontier再利用や長い入力分布が得られるまで製品へ入れない。次はQ11として、二文字以下の実在候補読みprefix索引を用い、短入力の初回正解と誤提示を候補集合側で比較する。

## 33. Q11実在候補の短い読み接頭辞を先行公開（2026-09-16）

候補側の読み完全一致・接頭辞postingはQ06で既に導入していたため、新しい索引を重複して作らず、第一段候補の公開境界を修正した。従来は読み候補をworkerへ先に送っても、通常の16 ms進捗間隔または全検索完了までSnapshotへ現れない場合があった。最初の修正では第一段全体の完了を公開barrierにしたが、文字・n-gram由来の広い候補まで待つため短い`ko`や`こん`のp95が残った。そこで`PrioritySelection`に選択性の高い区間長を持たせ、原表記完全一致、読み完全一致・接頭辞、語境界、子音略記までをbarrier対象とした。文字・n-gram候補はその直後に評価するがbarrierを遅らせず、残りの全走査は従来どおり続ける。同じquery generation内のpriority job完了数を追跡し、選択的な組が終わった時点で進捗間隔内でも部分Snapshotを一度公開する。worker失敗時は従来どおり、資源制限を直ちにSnapshotへ載せる。

一文字入力は原表記・読みの完全一致postingだけを使い、読み接頭辞、元表記接頭辞、先頭文字、n-gramを第一段へ入れない。二文字以上から接頭辞と広いhintを有効にする。これは一文字の候補爆発を抑える仕様であり、最終全走査を省く枝刈りではない。複数語に長い語が含まれる場合は従来どおりquery全体の広いhintが動くため、「すべての語が一文字なら広い第一段を止める」という境界である。索引の更新・削除・provider差替えと最終結果は既存の完全走査対照で検証する。

実CLI providerを使う`reading_priority`をv2へ拡張し、`今回/konkai`、`昆布/kobu`、`根拠/konkyo`、`公園/講演/kouen`、`ご飯/gohan`、`午後/gogo`、`語学/gogaku`、`東京CT/toukyouCT`と英字完全一致`go`を登録した。`k`/`t`始まりの雑音を各1,200件加えた計2,410候補で、full/indexedを別process各100標本測った。providerは`lindera-6.0.0-ipadic-6.0.0-kana-romaji-fields-v7`である。完成SnapshotのTop-Kは全標本・両方式で同一で、必要な対象のRecall@10は100%、`go`完全一致は常に順位0、`qx`は常に空だった。

入力から対象を初めて含むSnapshotまでのp50/p95は、full→最終indexedの順に、`ko`が854/872→126/246 μs、`こん`が878/915→27/39 μs、`kouen`が1,007/1,034→120/250 μs、英字完全`go`が878/896→28/49 μs、`toukyouCT`が1,044/1,070→128/267 μsだった。第一段全体をbarrierにした中間版では`ko` 195/732、`こん` 32/743、`go` 36/775 μsであり、広いhintをbarrierから外したことが特にtailを縮めた。完了Snapshotはfull→indexedで`ko` 881/891→1,053/1,291 μs、`こん` 955/964→948/1,056 μs、`kouen` 1,079/1,102→1,174/1,388 μs、`go` 955/964→950/1,054 μs、混在1,099/1,165→1,257/1,495 μsとなった。早期Snapshotと索引処理は追加仕事なので、この小fixtureでも最終完了が数百μs遅くなる課題がある。

一文字`k`は読みprefixを先行させず、full/indexedとも対象は最終Top-50外だった。短い英字`go`は完全一致を先頭に保つが、その下に日本語読み候補が3件残る。英字完全一致だけを正解と定義したこの課題の誤提示率は両方式とも75%であり、索引は最終検索意味を変えず時刻だけを改善した。同音の`公園/講演`は両方を返し、追加文脈なしには意図を決めない。したがってQ11は「二文字以上の選択的な既存候補prefixを早期公開する」方式を採用し、一文字の広いpromotionは不採用とする。測定は固定合成候補・coordinator Snapshotまでで、探索・読み付与・端末描画や人口分布上の誤提示率を含まない。次のQ12では英字識別子への限定編集を比較し、完全一致保護だけで足りない`go`型の曖昧さを別に計測する。

## 34. Q12英字識別子のフィールド限定一編集（2026-09-17）

ReadingRomaji専用だった有界OSA照合を、明示した原文フィールドの全文ASCII識別子にも使えるようにした。`SearchProfile::identifier_typo_field`はフィールドごとに設定を持ち、CLIは拡張子を除いた`stem`だけを対象とする。既定の識別子設定は入力・候補ともASCII英字のみ、7–64文字、最大一操作、最大費用5、DP 4,225 cellで、ローマ字読み専用の内部母音run省略を無効にする。Fuzzyでない引用・数字・記号span、6文字以下の入力または候補、name/parent/pathは経路へ入れない。原文完全一致・正規化完全一致は従来の強い順位区分を使い、補正はGeneral区分と`Typo`根拠・操作列・原stem範囲を返す。

一般照合は候補側の文字だけを飛ばせるため、`docment→document`は変更前から到達したが、余分字`documentx`、置換`docunent`、隣接転置`docuemnt`、重複`documment`は到達しなかった。実CLI profileの回帰試験では五操作すべてで`document`へ到達し、`docuemnt`という原文完全一致候補を同居させると完全一致が補正候補より上になった。補正結果のprovider/representationは空、品質はCorrected、元stem全体をハイライトし、操作種別を証拠へ保持する。`readne/readmee`、`v1.3`、`2mg`、`C#`、二編集`documantx`は不一致のままである。

比較器は無効、上記一編集、ReadingRomaji用の最大二編集という三方式を同じ2,029候補へ適用した。正入力3件、一編集5件、短語2件、数字・記号3件、正解なし3件を各50標本、方式別processを順序反転して5組実行した。全組で無効は正入力3/3順位0・一編集1/5到達・保護違反0/5・正解なし誤提示0/3、一編集方式は3/3・5/5・0/5・0/3、二編集方式は3/3・5/5・0/5・2/3だった。この正解なしは意図を手で「対象なし」と置いた制御例であり、人口分布の誤提示率ではないが、二編集をCLIへ流用しない根拠になる。

2,029候補・1 workerの完了Snapshot時間は5組のp50/p95範囲で、正確な`document`が無効1,971–1,984/2,013–2,053 μs、一編集1,959–1,983/1,982–2,043 μs、二編集1,965–1,984/1,994–2,064 μsだった。置換課題は順に1,900–1,922/1,971–1,991、1,944–1,974/1,974–2,050、1,952–1,965/1,987–2,002 μs。正入力・正解なしの範囲は重なり、補正が成立する課題では小さな追加仕事が見える。この標本から一般的な速度改善やp99は主張しない。

DP前には長さ差と26英字ヒストグラムのL1差による必要条件を置いた。一操作が変えられる長さと文字数の上限をTypoConfigから計算するため、ReadingRomajiの母音run経路にも共有できる。`a/b/e`の長さ1–4の全組を実matcherと比較し、matcherが受理した経路を必要条件が落とさないことを確認した。Q12では一編集方式をCLIへ採用し、二編集方式の流用はrejectする。残る課題は、実ファイル名・実検索意図での正入力改悪率と正解なし誤提示率、camelCase/snake_caseを境界付きで扱うR04/R05、候補生成の初回到達時間である。次はQ13として、ReadingRomajiの子音略記を偶発的な脱字と別理由・別コストで評価する。

## 35. Q13子音略記と偶発的な脱字の分離（2026-09-17）

候補側ReadingRomajiの有界照合では、同じ子音骨格の内部母音runを一操作としていたが、一母音だけの欠落も同じ低費用・`Typo`根拠になっていた。`TypoLimits`へ略記とみなす最小連続母音数を追加し、既定を2、最大も2とした。`shkakinaika→shoukakinaika`は連続`ou`を費用3の`InternalVowelRunOmission`一操作として保持し、MatchEvidenceには新しい`ConsonantAbbreviation`を記録する。`pushbike→pushobike`の一母音欠落と、`shoukakinaik→shoukakinaika`の末尾欠落は通常の`Deletion`、費用4、`Typo`根拠になった。二種類の操作が同じ経路にある場合だけ両理由を保持する。

入力側TypoExpandingは従来、認識した`sh/ch/ts`周辺の母音補完文字列をliteralとしてもemitし、そのかな経路も転送していた。これを、語頭の`sh/ch/ts`直後が子音である長いASCII入力に限定し、補正後は辞書完全一致だけを転送するよう変更した。共有辞書DAGでもDictionaryExact以外のaccepting stateを落としてから費用18と`ConsonantAbbreviation`を付ける。これにより`shkakinaika→消化器内科`の入力側辞書経路は残る一方、辞書に`pushobike`が存在する制御例でも`pushbike`から入力側略記を生成しない。通常の反復・転置・隣接key補正は従来どおり`Typo`であり、数字・記号・短入力のguardも変えていない。

ReadingRomaji由来の子音署名postingは候補登録時のまま保持するが、選択的な早期公開グループから照会するのは同じ語頭略記形を持つqueryだけにした。原pathやstemから子音署名を作らない既存契約に加え、`pushbike`と手保証`pushobike`読みを同居させても、後者が子音署名経由の選択的公開へ入らない単体試験を追加した。広い文字・n-gram hintと最終全走査は完全性のため残る。

実Lindera/IPADIC providerを使うreading-priorityベンチをv3へ拡張し、`消化器内科/shoukakinaika`、英字完全一致`pushbike`、手保証ReadingRomaji`pushobike`を加えた。2,413候補、1 worker、各process 20標本、full/indexedを順序反転した3組では、略記対象は全60標本で順位0・Recall@10 100%・誤提示0だった。入力から対象を初めて含むSnapshotのp50/p95範囲はfull 1,519–1,534/1,539–1,571 μs、indexed 317–337/614–966 μs。完了はfull 1,578–1,583/1,587–1,662 μs、indexed 1,798–1,868/1,928–1,962 μsで、早期公開の代わりに完了は遅くなった。

長い英字難負例では完全一致`pushbike`が全60標本で順位0を保ったが、ReadingRomaji`pushobike`は通常の一文字`Typo`として2位に残り、厳密に英字だけを正解と置いた結果2件中の誤提示率はfull/indexedとも50%だった。子音略記理由・入力側展開・選択的子音索引からは除外できたためQ13の意味分離と候補生成境界は採用する。一方、実在する読みへの通常一文字訂正を英字意図のとき抑制するかは、この一つの合成語だけで決めず、Q12から残る実検索意図の正解なし群とR02の順位区分で評価する。測定はwarm固定corpusのcoordinator Snapshotで、探索・読み付与・端末描画・人口分布のp99を含まない。次はQ14として、異体字・送り仮名・専門略語・明示別名を信頼度と出典付きの既存Representation経路へ載せる比較に進む。

## 36. Q14信頼度・出典付きの明示別名索引（2026-09-17）

既存の`RepresentationKind::Alias`は最終全走査では照合できたが、順位区分は一般一致と同じで、第一段索引、信頼度による費用、CLI上の出典表示がなかった。また`ManualRepresentationProvider`へ同じ原表記だけで登録すると、同名の別Itemへ意図しない別名を付ける危険があった。そこで別名はItem IDを指定する`insert_full_mapping_for_item`で登録し、自動的な字体・語義展開は行わない契約にした。

別名完全一致へ`ALIAS_EXACT`区分を追加した。原文完全一致、正規化完全一致、読み完全一致の下、一般部分一致の上に置く。公開数値上は従来の`GENERAL=3`を4へ移したため、この変更は順位tierの数値を保存・比較している利用者には破壊的である。同じ候補へ複数の別名経路がある場合は従来どおり最良経路だけを採り、明示コストにproviderの信頼度penaltyを加える。`MatchEvidence`にはAlias種別、provider identity、confidence、元フィールド範囲を残す。CLIはAlias根拠に`[alias: provider confidence]`を付け、原文中に存在しない別名文字列を偽の文字一致として表示しない。このサンプルCLIへ別名辞書や自動生成規則は追加していない。

索引付きEngineにはAlias完全一致postingと二文字以上のAlias接頭辞postingを追加した。postingはItem slotと信頼度込み費用で順序付け、同じItemの複数経路を候補予算へ重複計上しない。登録の差し替えと削除では旧weighted postingを除き、メモリ診断にもkeyとposting payloadを含める。Alias完全一致は読み完全一致の後、Alias接頭辞は読み接頭辞の後に先行評価する。索引は初回表示を早めるhintであり、後続の全走査と`Coverage::Complete`は維持する。

固定仕様fixtureでは、`醫學資料→医学資料`、`髙橋資料→高橋資料`、`取扱い説明書→取扱説明書`、`慢性閉塞性肺疾患→COPD`、`電子計算機→コンピュータ`をすべて明示Aliasとして登録した。同じ`同名`を持つ別IDには別名が漏れず、`心不全なし/あり`は`CHF-negative/positive`を別々に登録し、`2mg/20mg`は原文literalだけで区別した。すべての別名正例は`ALIAS_EXACT`となり、providerとconfidenceを根拠から取得できる。これは旧字体や同義語を一般に推定できることを意味せず、辞書・ユーザー設定に存在する対応だけを扱う。

2,013候補、11課題、各process 20標本でfull/indexedを順序反転して三組測定した。全6 process・全課題で完成Top-10は同一だった。全正例は順位0、同名ID・極性・数字guardは違反0、confidence比較は高信頼候補が順位0で低信頼候補が順位1、正解なしは空だった。indexedの別名正例は100% priority batchへ入った。初回対象p50/p95の三process範囲は旧字体full 936–969/986–1,259 μs、indexed 26–31/33–48 μs、異体字931–985/977–1,210→29–30/35–58、送り仮名942–973/989–1,170→31–33/36–60、専門略語936–981/992–1,164→29–30/35–38、同義別名934–978/984–1,124→32–35/37–68だった。

一方、原文literalの`2mg`はfull 48–49/51–91 μsに対しindexed 153–160/176–187 μs、confidence比較は50–51/53–56に対し149–152/153–175 μs、正解なし完了は929–995/995–1,066に対し1,107–1,140/1,158–1,180 μsだった。選択的な別名の初回公開は改善したが、索引処理は追加仕事であり、普遍的な高速化ではない。測定は全Alias登録後のwarm固定corpusで、別名の取得・登録時間、ファイル探索、端末描画、大規模メモリ、人口分布上の誤提示率を含まない。

Q14は、明示したItem単位のAlias、独立順位区分、信頼度費用、出典表示、完全一致/接頭辞の先行索引を採用する。自動的な異体字・同義語生成、否定・数字の意味同一視は採用しない。今後、実ユーザー別名を扱う場合は辞書assetの版・ライセンス、登録p95、候補当たり表現数、実検索意図での正入力改悪率を別に測る。次はQ15として、入力方式が明示された評価データが得られる場合に限り、配列別混同コストと可変長の誤り片を比較する。

## 37. Q15入力方式別の混同コストは評価データ待ち（2026-09-17）

現行の候補側誤りモデルは、挿入・削除・置換・隣接転置・重複と、ReadingRomaji専用の連続母音省略を、入力方式に依存しない固定整数費用で扱う。QWERTY隣接key、かな配列、フリック方向、IME由来の可変長片には同じ費用を使っている。この方式は限定的だが、入力方式を観測していない利用者へ特定配列の事前分布を押し付けない。

リポジトリの評価資産には、観測入力、意図入力、入力方式、対象候補ID、正解なし判定を同じ課題へ結び付けた実ログがない。既存の合成誤入力とWikipedia由来誤字は、QWERTY・かな・フリックの条件付き混同確率を校正する資料にはならない。したがって配列別混同行列、Brill–Moore型の可変長片、入力方式自動推定を製品経路へ追加しない。データ取得後は利用者・セッション・同一対象の派生を同じ分割側へまとめ、入力方式別のRecall、正入力改悪、正解なし誤提示、短入力、p95/p99を現行uniform方式と比較する。

Q15は条件未達のためdeferredであり、現行の一般コストを維持する。これは実装忘れではなく、計画に記した採用条件を守る判断である。次のQ16では、未知語生成読みを既知読みから型・順位・表示上で分離した試作だけを行い、生成器自体の採用とは分ける。

## 38. Q16低信頼度の生成読みを隔離する試作（2026-09-17）

`GeneratedReadingKana`と`GeneratedReadingRomaji`を追加し、検証済みの`ReadingKana/Romaji`から分離した。生成読みは信頼度5,000 basis points、すなわち50%以下だけを受理する。通常の表現検証に加え、派生文字列の先頭から末尾までを覆い、原文範囲が逆行せず連続するorigin span列が少なくとも一つ存在することを登録時に検査する。一つの語全体を一つのspanへ対応させる場合も受理する。この検査は出力脱落や交差した対応を拒否するが、その読みが言語的に正しいことは保証しない。

生成読みの完全一致は`READING_EXACT`へ上げず`GENERAL`に残し、品質`GeneratedReading`、理由`GeneratedReading`、provider、confidence、原文範囲をEvidenceへ保持する。GeneratedReadingRomajiには通常の一文字訂正・子音略記を重ねない。候補の文字hintを含む第一段索引へも登録せず、`Coverage::Complete`へ至る全走査だけで評価する。これにより生成仮説を短時間の部分Snapshotへ先行提示しない。CLIは`[generated reading: provider confidence]`を付けるが、このサンプルCLIへ生成モデル・重み・辞書assetは組み込んでいない。

固定契約では、同じ`michigo`に対する検証済みReadingRomajiが`READING_EXACT`で先頭、40%のGeneratedReadingRomajiが`GENERAL`で下位となった。生成候補はindexed Engineでもpriority=falseで、元書記素範囲をハイライトし、生成理由と出典を取得できる。51%の生成信頼度、派生出力は全て覆うが原文順が交差する対応は登録時に拒否した。

2,007候補、4課題、各process 20標本でbaseline/generatedを順序反転して三組測定した。結果集合は各mode内で安定した。baselineで未到達だった未知名はgeneratedで全標本順位0になり、priority経路は0件だった。一方、検証済み読みと原文完全一致は両方式で順位0を維持したものの、generatedでは各課題に生成decoyが一件追加された。意図的に誤った生成読みを置いた正解なし課題はbaselineで全標本空、generatedで全標本誤候補一件となった。

未知名の完了p50/p95三process範囲はbaseline 771–786/798–901 μs、generated 965–1,055/1,026–1,528 μsで、generatedの初回対象は766–847/811–1,181 μsだった。検証済み読みの初回対象はbaseline 132–136/161–197、generated 142–151/154–464 μs、完了は1,128–1,140/1,162–1,314から1,128–1,205/1,191–1,950へ変化した。原文完全一致の初回対象は29–31/35–66から30–33/38–82 μsで順位は不変だった。正解なし完了は789–798/815–939から786–856/823–1,518 μsだった。モデル推論時間、生成登録、モデルasset・ライセンス、実未知名の正誤、人口分布の誤提示率は測っていない。

Q16では生成読みを安全側へ隔離する型・検証・順位・Evidence・表示と比較器を採用する。自動生成providerをCLI既定へ追加する案はreject/deferredとする。小さな合成fixtureだけでもRecall増分と同数の誤候補を作り、正読保証がないためである。実モデルを検討する場合は、まず辞書・ユーザー別名で救える割合を測り、未知読み群の人手正解、対応検査失敗率、モデル版・配布条件、生成p95、正解なし誤提示を同じ評価器へ入れる。

## 39. R01複数AND語の順位集約（2026-09-17）

従来は複数語の個別コストを加算した後、候補全体を常に`GENERAL`区分へ落としていた。このため、各語が別フィールド値へ完全一致する候補でも完全一致区分を失い、同じ値内の二語にやや広く一致する候補より、別々の値に前方一致する候補が上へ来る場合があった。一語検索の順位区分はこの問題を持たない。

`AndAggregation`を公開し、既定を`WorstTier { value_switch_cost: 12 }`とした。各AND語が選んだ最良照合のうち最も弱い`RankTier`を候補全体へ使い、コストは従来どおり各語分を合計したうえで、異なる`(FieldId, value_index)`を一つ追加するごとに12を加える。異なるフィールド値への一致は禁止しない。引用した句は従来どおり一語として一つの値へ連続一致し、query parserが同じ`foo foo`を一つのAND語へ重複除去する契約も維持する。一語のscoreは集約処理を通さず従来値を保つ。互換用に`AndAggregation::Sum`を残した。

固定契約では、`alpha beta`が一つのstemに密集する候補と、`alpha x`/`beta x`が別値へ分かれる候補を比較した。旧Sumは後者を先にしたが、新方式は値切替12により密集候補を先にする。`alpha`と`beta`が別値へそれぞれ完全一致する候補は、新方式で`NORMALIZED_EXACT`・cost 12となり、二つのEvidenceを保った。Engine統合試験でも順位を`split-exact, dense, split-prefix`に固定し、引用した`"alpha beta"`はdenseだけに一致することを確認した。

2,010候補、20標本/方式のrelease比較では、同一値の目的候補が旧方式の順位1から新方式の順位0へ変わった。別値完全一致、別フィールドだけで成立する一致、引用句、重複語は両方式で目的候補順位0、正解なしは両方式で空だった。同一値課題の完了p50/p95は旧1,041/1,090 μs、新1,033/1,074 μs、正解なしは1,141/1,180 μsと1,132/1,197 μsだった。一回のwarm合成測定で差は小さく、速度改善や費用12の統計的最適性は主張しない。

R01では最悪品質の区分と有界な値まとまり費用を採用する。残る課題は、実検索意図でstem/name/pathをまたぐ正当なANDの頻度、フィールド種別ごとの切替費用、三語以上、繰り返し語を別出現へ束縛する検索仕様である。次はR02として、原文・正規化・読み・別名・補正・部分列の順位区分と`tamitti`難負例を固定候補集合で比較する。

## 40. R02単一語の順位区分（2026-09-17）

R02着手時点で、stem原文完全一致、正規化完全一致、読み完全一致、別名完全一致は独立した区分を持ち、`tamitti`の英字stemと「たみっち」の密なIME読みは長いpath部分列より上だった。一方、語境界の連続一致、接頭辞、一文字補正、一般部分列は全て`GENERAL`だった。既定費用では一文字補正5が接頭辞12より小さく、補正候補が正しい接頭辞より上になる反例があった。またR01の`alpha beta`では、同じ値の二語目が語境界で連続一致しても一般部分列となり、別値に分かれた二つの接頭辞よりtierが弱く、値切替費用が働かなかった。

`AlignmentQuality::Boundary`を内部表現へ加え、開始位置が正規化語境界またはcamelCase大文字境界で、かつ連続一致する経路を一般の中間部分列から分けた。公開順位は`ORIGINAL_EXACT(0) < NORMALIZED_EXACT(1) < READING_EXACT(2) < ALIAS_EXACT(3) < WORD(4) < PREFIX(5) < CORRECTED(6) < GENERAL(7)`とする。括弧内は昇順の公開値であり、Q14時点の`GENERAL=4`から再び変わるため、数値を保存する利用者には破壊的変更である。Evidenceにも`MatchQuality::Word`を追加した。

入力側の`Typo`/`ConsonantAbbreviation`経路、候補側ReadingRomajiの編集、明示した原文フィールドの識別子編集は`CORRECTED`へ入れる。辞書前方一致、未完入力のPrediction、候補表現と原文の前方一致は`PREFIX`へ入れる。長音、促音、小書きかなの限定揺れは打鍵ミスと分けた既存理由・費用を保ち、表現全体へ正確に到達すれば`READING_EXACT`のままとする。低信頼生成読みとmixed読みは強い区分へ上げず`GENERAL`を維持する。

固定`tamitti`ベンチは2,010候補、full/indexed各20標本で、英字stem原文、英字正規化、密な日本語IME読み、検証済み候補読み二件、明示別名、語境界、接頭辞、一編集読み、長いpath部分列を順に並べた。両modeの完成Top-10、tier列`0,1,2,2,2,3,4,5,6,7`、cost列`0,0,0,10,10,0,2,0,5,36`は全標本で一致した。同じ読みを二providerから登録した候補と一経路だけの候補は同じScoreで、経路数による加点はなかった。full完了p50/p95は1,905/2,491 μs、indexedは1,274/1,387 μsだった。一つのwarm合成processなので一般的な速度差は主張しない。

R02では上記順位階段を採用する。費用値の統計的校正、意味的に正しい語境界と単なる区切り記号の差、providerが付ける全文読み180/語読み230等の費用、英字意図に対する日本語読み補正の誤提示は実検索意図データ待ちである。次はR03として、候補読みproviderのconfidenceと由来costを明示的なprofileへ集約し、順位感度と校正に必要なデータを確認する。

## 41. R03読みprovider scoreの明示化と感度（2026-09-17）

CLIのLindera/IPADIC providerは、全文かな90%・cost180、語かな88%・cost230など六種類の値を候補生成箇所へ直接埋め込んでいた。これらは実検索意図で校正した確率ではない一方、provider identityに含まれず、変更後の表現やcacheを旧値と区別できなかった。

六種類を`ReadingScoreProfile`へ集約し、全confidenceとcostをprovider versionのfingerprintへ含めた。不正な100%超のconfidenceはprovider構築時に拒否する。既定profileは互換性と従来の全文読み優先を保つため従来値のままとし、サンプルCLIには調整引数を追加しない。

実IPADIC、2,004候補、`naika`、20標本の感度ベンチでは、短い全文候補「内科」を合成上の目的候補とした。現行未校正profileの上位四件costは`181,232,232,232`で目的候補は全標本順位0、flatな100%・cost0 controlでは`0,0,0,0`となり目的候補は全標本順位3だった。完了p50/p95は1,180/1,222 μsと1,186/1,358 μsで重なった。この結果は値が順位に影響することを示すが、現行値の最適性や確率校正を示さない。

実校正には少なくとも観測query、意図した候補、入力方式、providerと表現由来、正解なし判断を結び付けた実課題が必要である。現在そのデータがないため、少数fixtureに合う新しい数値の採用は延期する。次はR04として、basename/stem/name/parent/path/extensionの仮想フィールドと複合拡張子・隠し名の順位契約を比較する。

## 42. R04仮想ファイルフィールドと原表記境界（2026-09-17）

CLIは従来からstem、拡張子込みname、直近parent、相対pathを分け、costを0/2/6/8としていた。extensionはname内の部分一致に依存し、`archive.tar.gz`の`gz`と`tar.gz`を独立した完全値として評価できなかった。snake_caseとlowerCamelCaseは区切れたが、`HTTPServer`の`Server`開始は大文字が連続するため境界にならなかった。

basenameは既存`name`フィールドとして維持し、`extension`をcost 4で追加した。末尾の単純拡張子を常に一値とし、`tar.br/bz2/gz/lz/lz4/lzma/xz/zst`だけは複合形を第二値として登録する。先頭ドットだけの隠し名、末尾ドット、空の中間要素は複合拡張子にしない。stemはOSの従来の`file_stem`を保つため、複合拡張子を理由に意味を変更しない。extensionは読みproviderや識別子誤字補正の対象にしない。

正規化器は元書記素の前後を見て、大文字列の最後の一文字に小文字が続く位置を`Uppercase`境界として記録する。これにより`HTTPServer`の`Server`は`WORD`、`http_config`の`config`も従来どおり`WORD`となる。正規化後の小文字列から境界を再推定しない。extensionの第二値を含むEvidence/Highlightはvalue indexを保持し、basename末尾の同じ原文範囲へ投影する。

2,005候補、5課題×20標本/方式の固定ベンチでは、full/indexedのtier・cost・field・qualityが全て一致した。stem完全一致はtier0/cost0、`tar.gz` extensionはtier1/cost4、頭字語/underscore境界はtier4/cost0/1、意図的path略記`smt→src/module/report.txt`はtier7/cost44だった。100課題実行の完了p50/p95はfull 1,088/1,206 μs、indexed 1,068/1,231 μsで重なり、速度改善は主張しない。既存`tamitti`難負例ではstem/読みの密な一致が長いpath一般部分列より上というR02契約も維持する。

R04は独立extension、限定した複合拡張子、原表記由来の頭字語境界、複数値ハイライトを採用する。任意のドット列やMIME推定、隠し名の先頭dotを拡張子とみなす規則は採用しない。次はR05として、英字と数字・記号が混ざる値を分解すべき範囲を、`2mg/20mg`、version、`C/C++`の保護契約と比較する。

## 43. R05英数字混在語の暗黙分割は見送り（2026-09-17）

現行QueryPlanはASCII数字または記号を含む一語を`Contiguous`とし、入力側辞書展開と誤字補正を行わない。このため`2mg/20mg`、`v1.2/v1.3`、`C++/C`を安全に区別する一方、`rpt2026`から`report2026`のような英字略記へは到達できない。

既存の空白ANDへ暗黙分割する対案を2,010候補、20標本/方式で比較した。厳密な`rpt2026`は目的候補へ未到達だった。`rpt 2026`へ分けると目的候補へ到達したが、`2026report`の逆順、stemとparentに分かれた一致、`report20260`内の数字部分一致も同時に結果へ入った。full/indexedの完成結果は一致し、既存三guardの違反は0だった。完了p50/p95は厳密一語がfull 1,083/1,118 μs・indexed 1,026/1,085 μs、分割が1,120/1,144 μs・1,132/1,156 μsだった。少数合成値なので速度差は主張しない。

R05では暗黙分割を採用せず、現行の連続厳密経路を維持する。同一フィールド値内でspan順序を守り、数字・記号span全体への余分な文字・欠落・置換を禁止しつつ、英字spanだけに限定的な略記を許す専用照合器が必要である。`2mg`の`mg`まで広くfuzzy化するか、numeric token境界をどの文字で定義するかの実意図データもないため、本計画ではdeferredとする。次はR06として、既存MatchEvidenceをCLIの任意詳細表示へ接続する。

## 44. R06 MatchEvidenceの任意詳細表示（2026-09-17）

Engineは各AND語についてquery範囲、field/value、解釈、品質、変換理由、原文範囲、費用内訳、provider、confidence、typo操作を保持していたが、CLIはAliasとGeneratedReadingの注意表示しか利用していなかった。このため、読み一致なのかpath偶然一致なのか、辞書展開か子音略記か通常typoかを対話画面から区別できなかった。

`KASANE_CLI_MATCH_DETAILS=1`を指定したときだけ、各Evidenceを`field=quality/reason`として候補末尾へ表示する。候補表現にはprovider名とconfidenceを付ける。理由はkana、prediction、long vowel、sokuon、small kana、dictionary exact/prefix、reading、generated reading、alias、typing、consonant abbreviation、typoを別名で出す。複数理由にLiteralが含まれる場合は情報量のある理由を優先して冗長表示を抑える。通常表示は詳細文字列を構築せず、Alias/GeneratedReadingの出典表示だけを従来どおり必須とする。

固定試験では、入力側Kana、DictionaryExact、候補側Reading、ConsonantAbbreviation、通常Typo、Aliasのprovider/confidence、parentのliteral一致をそれぞれ表示できることを確認した。詳細は保存済みEvidenceから作るためscoreや候補集合を変えない。Highlightは従来の元書記素範囲だけを使い、別名文字列そのものを原文へ偽投影しない。

R06は任意詳細表示を採用する。これは検索速度改善ではないため新しい時間値は主張しない。次はR07として利用履歴・ディレクトリ文脈の補助scoreを検討するが、実利用履歴と期待順位がない場合は製品経路へ推測値を追加しない。

## 45. R07利用履歴・ディレクトリ文脈の構造的な上限（2026-09-17）

現行Engineには候補ごとの`rank_hint: i64`があり、順位比較は`Score`、大きい`rank_hint`、`ItemId`の順である。したがってhintの数値範囲自体は広いが、影響範囲は同じ順位区分・同じcostの候補間に構造的に限定される。履歴が完全一致を部分一致より上げる、数字・記号の不一致を候補へ復活させる、候補生成で落ちたIDを追加するといった作用は持たない。hintが同じなら最終`ItemId`順も変わらない。この契約を公開APIの説明と固定試験へ追加した。

2,007候補、20標本/課題/方式のrelease比較では、全候補のhintが0の目的候補はID順どおりrank 2,000だった。合成した利用履歴hint=100とディレクトリ文脈hint=50の各目的候補は、同一Scoreの候補内でrank 0になった。`i64::MAX`のprefixは`i64::MIN`の原文完全一致を越えず、`20mg`へ最大hintを付けても`2mg`の候補にならなかった。full/indexedの各課題で同じ順位契約を満たした。完了p50/p95は、履歴なしfull 2,400/3,528 μs・indexed 2,049/2,158 μs、利用履歴1,866/1,983・1,963/2,106、ディレクトリ1,826/1,898・2,032/2,080だった。課題ごとに一致件数が異なるため、文脈方式間の速度比較には使わない。

実利用履歴、期待順位、保持期間、ユーザー同意がないため、CLIはhintを設定せず既定0のままとする。履歴や現在ディレクトリから推測した重みを製品へ追加せず、既存の呼び出し側priorを「同一Score内だけ」という安全な接続点として採用する。ホストが利用する場合は、入力となる履歴・文脈の版と上限をホスト側で管理し、履歴なしを必ず基準にする。これによりR07の構造上の安全性は確認できたが、検索選好の改善率は未評価である。

## 46. R08学習順位は関連度付き実課題待ち（2026-09-17）

リポジトリには、観測query、提示時の固定候補集合、選択または人手関連度、正解なし判断、入力方式、ユーザー/セッション境界を結び付けたデータがない。合成fixtureを教師と評価の両方に使うと、現在の手書き規則を再現するだけで汎化性能を測れない。候補生成も同時に変えると、再順位付けの改善と第一段Recallの変化を分離できない。

このため線形、木、pairwise、ニューラルのいずれも製品・依存・モデルassetへ追加しない。`rank_hint`は明示的な呼び出し側priorであり、学習済み順位器とは扱わない。R08はdeferredとし、導入条件を、同意済みの関連度付き実課題、同一対象の別名・派生誤入力・同一ユーザー/セッションを跨がせない分割、固定した第一段候補集合、履歴なし規則とのRecall@K/MRR/nDCG・正解なし誤提示・群別退行・推論p95/RAM比較とする。条件を満たすまではR01–R06の説明可能な順位と、R07の同一Score内priorをM6の採用範囲とする。

## 47. P14入力延長時の候補ID優先再評価（2026-09-17）

query世代が変わるとScore、Evidence、評価cacheを全て破棄する契約は維持する。`n`、`sh`、辞書prefix、長音・補正経路は追加入力で意味と最良経路が変わるため、前世代のScoreや不一致を新世代へコピーしない。一方、末尾の一語だけが延長された場合、または既存AND語を変えず新しい語を末尾へ追加した場合は、直前世代で一致した候補IDを新世代の優先評価に使える。これは候補集合の除外ではなくschedule順だけの再利用である。

`EngineConfig::query_extension_priority_limit`を追加し、既定64件、0で無効とした。辞書世代、既存termのmatch mode、既存termの正規化値が同じで、最後のtermだけが延長されるか、新しいAND termが追加された場合に限る。直前の全一致cacheを順位順に上限まで取り、新しいqueryで再照合する。indexedの選択的な既存priority barrierがあればそれを先に保ち、なければ再利用候補の先頭一件で部分Snapshotを公開する。残りの不変chunk全件を必ず評価し、再利用IDは二重評価だけを避ける。backspace、置換、match mode変更、辞書交換では再利用件数0となる。

10,001候補、一worker、20標本/方式のrelease比較では、末尾IDの`needlemark`を`needle→needlemark`で探した。完成結果は全方式・全標本で同じ一件だった。full scanの初回目的候補p50/p95は再利用なし4,730/6,192 μs、あり74/87 μs、完了は4,730/6,192と4,811/5,033 μsだった。indexedは既存索引が既に目的候補を先行させ、初回202/237と202/226 μs、完了5,032/5,181と5,072/5,152 μsで差は小さかった。合成上の末尾ID一件なので一般的な改善率は主張しないが、完成結果を変えずfull scanの初回表示を改善する安全なscheduleとして採用する。

P14で採用するのは候補IDの有界priority再評価だけである。確定AND節のScore、辞書照会結果、DP frontierの再利用は、候補版・query graph・未完入力の同値条件と保持メモリをまだ証明していないためdeferredとする。前回Top-Kを次回の全候補集合として使う案は引き続きrejectする。次はP15として、完全一致・連続literal・ASCIIの専用fast pathが一般DAGと同じScore/Evidenceを返すか比較する。

## 48. P15単一路の完全一致fast path（2026-09-17）

保護された数字・記号・引用句の`TermMatch::Contiguous`は、既に一般DAG DPではなく単一路の連続走査を使っていた。また一般Fuzzy DPにも単一路のASCII maskと部分列必要条件があった。一方、単一路のqueryと候補値が正規化後に完全一致する場合も、状態数×候補長×3 modeのscratchを初期化していた。

query graphが単一路で、path長と候補のPreparedChar数が同じで、全PreparedCharが一致する場合だけ`AlignmentQuality::Exact`を直接返す。従来と同じDP cell上限を先に計算し、上限超過を高速化で隠さない。キャンセル、単一路の採用Interpretation、cost、kind、TransformationReasonも同じ値を使う。trace時は同じ判定から0..lenの原文対応位置を作る。複数経路、prefix、語境界、部分列、候補読み、typo、joint照合は従来経路を維持する。

`a/b`の長さ0–4の全候補と長さ1–4の全query、Unicodeの`É/é`、`東京`、かな種fold、DP上限について、fast pathと一般DPの`Option<AlignmentSummary>`またはerrorを比較し全て同一だった。既存のScore/trace、数字・記号保護、複数AND、読み・誤字契約も全suiteで検証する。

release-only microprobeで`needlemark`完全一致を100万回照合した結果、fast pathは合計42,963,625 ns・42 ns/call、一般DPは339,733,584 ns・339 ns/callだった。この約8.1倍は一つの固定長alignment関数だけの値であり、候補走査、field選択、順位、trace、Snapshot、端末表示を含むend-to-end改善率ではない。P15ではこの限定fast pathを採用し、prefixやASCII一般部分列へ専用実装を広げるのは、同じ最良経路・境界bonus・Evidenceを証明するまでdeferredとする。次はP16として、AND節の評価順を変えても順位とEvidence束縛が同じか比較する。

## 49. P16 AND節の選択的なscore順（2026-09-17）

QueryProgramは入力順のterm配列を維持したまま、最大32件のindexだけを持つscore順を追加した。順序は、保護された`Contiguous`、単一路Fuzzy、複数経路graphの順とし、同じ分類では正規化文字数が長いterm、状態数が少ないterm、入力indexの順にする。候補ごとの並べ替えや統計収集は行わない。Score計算だけがこの順を使い、traceとMatchEvidenceは従来どおり入力順なのでquery rangeと表示順は変わらない。

ANDのいずれかが明確に不一致なら候補全体は不一致である。一方、先に評価したtermがDP上限等の非cancel errorになっても、別termが不一致なら候補は不一致と確定できる。このため最初の非cancel errorを一時保持し、残りに不一致がなければ最後にerrorを返す。cancelは直ちに返す。全termが一致した場合の最悪RankTier、cost合計、field/value束縛集合と切替costは可換なので従来値を保つ。入力順とscore順で、同一値一致、別field一致、一部だけ一致、完全不一致のScoreを比較し、MatchEvidenceのquery rangeが入力順の`0..6, 7..17`であることを固定した。

release-only microprobeでは`common needlemark`に対して`common`だけを含む候補を25万回評価した。選択的な順序は合計4,399,833 ns・17 ns/call、入力順は355,159,875 ns・1,420 ns/callだった。これは長い稀語の必要条件で直ちに落ちるよう作った約83倍のmicrocaseであり、全候補走査、成功するAND、trace、Snapshot、UIを含む実corpusの改善率ではない。P16は固定heuristicとして採用し、実ログ頻度や学習したselectivityで順序を変える案はR08と同じ関連度・分布データが得られるまで追加しない。次はP17として、原文と正規化文字列の重複保持を計測し、原文offset viewへ移せる範囲を比較する。

## 50. P17重なる原文・PreparedCharのoffset view（2026-09-17）

ファイル型候補ではstem、拡張子込みname、parent、単純/複合extensionがpathの部分文字列であるにもかかわらず、従来の`PreparedText`は各値ごとに原文`String`と正規化済み`PreparedChar`を保持していた。10,000候補×6値の基準では原文1,630,000 Bに対してPreparedChar 26,880,000 Bであり、原文だけの`Arc<str>`化では主な重複を解消できなかった。

`PreparedText`を不変storageの`Arc`、原文byte range、文字range、ASCII maskへ分けた。同じItemの値を長い順に準備し、ある値が別値の部分範囲であって、単独で正規化した場合と正規化文字、語/camel/path境界、ローカル原文rangeが完全に同じ場合だけstorageを共有する。field/value ID、field cost、Evidence、Highlightは各viewのローカルrangeを使う。境界意味が変わる`xfoobar`内の`foobar`は共有しない。探索はItem当たり合計1 MiB、値当たり16出現に制限し、上限時は独立storageへ戻るだけで候補や一致を省かない。候補IDは従来どおりOSの`OsString`であり、損失表示を同一性へ使わない。

専用releaseベンチは`root/000001/project-000001-検索-report.tar.gz`型の候補を作り、最後のstem完全一致を照合した。10,000件×5標本では60,000 viewが10,000 storageになった。fullの計上payload中央値は37,794,795→19,354,795 B、RSS checkpointは52,416→34,576 KiB、indexedは49,000,997→30,560,997 B、83,968→65,792 KiBだった。一方、登録中央値はfull 75,490→84,811 μs、indexed 106,437→114,703 μs、検索中央値は4,811→5,111 μs、5,317→5,587 μsだった。10万件の各1標本ではfull/indexedの計上payloadが377,367,323/488,363,901 Bから192,967,323/303,963,901 B、RSSが450,304/772,080 KiBから258,608/577,712 KiBへ減った。登録は782,605/1,135,182 μsから897,385/1,215,672 μsへ増え、検索は65,700/64,659 μsから63,383/65,482 μsで単一標本上の明確な差はない。

メモリ削減が大きく、共有可否が検索意味を変えず、上限超過も完全性を落とさないためP17を採用する。MemoryDiagnosticsはview総数と異なるstorage数を追加し、原文・PreparedChar容量をstorage単位で一度だけ数える。索引のstem key/posting、Item key、読み表現は別payloadであり、I04/I05または既存P20の候補間parent表現共有の範囲で扱う。次はP18として、検索worker既定数と読み/I/O/描画の同時実行をCPU数別に比較する。

## 51. P18サンプルCLIの検索worker上限（2026-09-17）

`EngineConfig::default()`は利用可能なCPU並列数を検索workerに使う。単独のライブラリ利用では妥当な既定値になり得る一方、サンプルCLIは検索pool以外にcoordinator、発見、実Lindera読み付与、ticket送出、入力・描画のthreadを同時に動かす。そこで`reading_pool`へ検索worker数の指定とJSON記録を加え、別processで順序を交代する`bench_worker_contention.py`を作った。実IPADIC、読みworker 1本、同じ候補・query・結果検査で検索worker 1/2/4/6/8本を比較した。

901件・各5標本では2–8本が近く、query完了p95は8本が1,791 μs、4本が1,834 μs、2本が1,861 μs、p99は2本が1,924 μsで最小だった。1本はp50/p95/p99が1,563/2,037/2,451 μsで遅かった。9,001件・各3標本・各90 query観測では、2本のp50/p95/p99が10,037/10,705/11,095 μs、4本が9,980/11,050/11,593、6本が10,139/11,259/11,820、8本が10,099/11,355/11,727だった。目的候補の初回表示は2本646.7–665.4 msに対し8本675.4–688.2 ms、読み完了p95も2本80.6–81.1 msに対し8本85.3–91.9 msだった。process RSSは各方式で重なるが、Engine計上payloadはworkerごとのchannel/scratch分だけ2本が最小だった。

9,001件を途中キャンセルした各3標本では全方式が未開始1,033 ticketを取り消し、drainは0.936–1.160 msだった。query完了p95/p99は2本10,652/10,993 μs、4本11,177/11,411、6本11,416/12,268、8本11,150/12,284で、2本が最小だった。この計測はApple M3/macOS、8論理・8物理CPUの固定課題であり、異なるCPU数や検索だけの最大throughputに対する普遍的な最適値ではない。

ライブラリの既定値を固定2本へ変更すると、検索だけを行う組み込み側の並列性まで一律に制限する。P18では`EngineConfig::default()`を維持し、発見・読み・画面更新を常に併走させるサンプルCLIの`cli_engine_config()`だけを`min(available_parallelism, 2)`とする。引数や環境変数は増やさず、1 CPUでは1本、2 CPU以上では2本という一つの規則にした。完全候補集合、score、Evidence、キャンセル契約はworker数に依存しない。次はI04/I05として、索引key/postingの圧縮基底と小さな更新層を、現在の可変BTree構造と同じCandidate Recallで比較する。

## 52. I04/I05可変postingと差分更新の比較（2026-09-17）

現行索引は候補IDを一度だけ`u32` slotへ対応付け、postingを`BTreeSet<u32>`で持つ。I04ではpostingだけを昇順`Vec<u32>`へ変える方式と、32件まではVec・超過時はBTreeSetへ昇格する方式を試作した。10万件・各3標本・同じrelease runtime課題で完成結果を一致させ、登録、検索、256件更新、Atomic全置換、MemoryDiagnosticsとRSS checkpointを比較した。

直接Vecは登録p50を563.6→495.7 ms、最初のRSS checkpointを381,456→369,120 KiBへ下げたが、256件更新を2.668→49.953 ms、10万件Atomic置換を126.0→4,858.8 msへ悪化させた。共通文字・gramの長い配列からslotを削除するたびに後続要素を移動するためである。ハイブリッドは更新2.710 ms・Atomic 122.1 msで基準に近かったが、RSSは381,792 KiB、Engine計上payloadも減らなかった。小postingごとのVecもheap allocationを持ち、enum分を加えた構造では期待した削減が得られなかった。両案とも元へ戻し、I04のlive posting置換としては不採用とした。

I05では同じslotを保ち、旧/新の全key集合の差だけpostingへ反映する方式も比較した。Atomic置換p50は126.0→120.8 msになったが、provider切替は0.656→0.772 ms、読み削除は0.055→0.069 msへ悪化し、登録・検索・メモリに改善はなかった。StoreChangeが変更理由を持たないため、読みだけの更新でも原表記stem・boundary・gramを全て再構築して差集合を取る費用が残る。この試作も元へ戻した。

ここで採用するのは方式ではなく境界である。live更新可能な一つのcontainerを単純な圧縮配列へ置換しない。原表記と派生読みを別層にするなら、Storeがoriginal/derived/bothの変更種別を明示し、索引が不変側のkey集合を作り直さないAPIを先に設ける。圧縮するなら不変基底、追加delta、slot世代付きtombstone、再構築閾値をまとめてI07として測る。現行BTree postingはその比較器ができるまで維持する。次はI06として、最終全走査を除外できる安全な必要条件が現行の全変換経路にあるかを監査する。

## 53. I02/I03優先順と索引自動選択の採否（2026-09-17）

現行I02は、stem原文/正規化完全一致、候補読み完全一致、別名、接頭辞、読み接頭辞、境界略称、候補読み由来の子音列を段階順に置く。その後、query graphの先頭文字postingとstemの2/3-gramをpostingの希少度順に使う。候補IDは全段階で重複除去し、同じ候補の別読み数を加点しない。AND節の実行順はP16で厳密span、単一路、複数経路と選択性を使うが、第一段で節postingを交差して候補を除外しない。

固定件数を統計推定やfield密度へ置換するには、実queryごとの第一段正解集合が必要である。現在ある手保証fixtureは少数で、長いgapは意図的に第一段から外れる。少数fixtureに合う新しい上限・重みは追加せず、既存の希少度順と全走査を採用範囲とする。これはI02の一般最適性を示さず、関連度付き実課題が得られた場合の比較基準である。

I03のCLI自動切替も採用しない。10万件の過去3標本ではindexedが初回結果をわずかに早めた一方で登録を増やし、100万件一標本ではindexedの初回・完了・RSSが悪化した。これに対し、短い候補読みや`konkai`のような少数一致ではindexedの初回正解が大きく早いfixtureがある。件数だけではqueryの選択性や読み到着を判断できず、fullからindexedへ途中移行すると索引再構築の停止時間と二重保持peakが生じる。サンプルCLIは常に完全走査を後段に持つindexedを継続し、ライブラリ利用者には`Engine::new`と`Engine::new_indexed`の明示選択を残す。

## 54. I06–I08最終除外・圧縮基底・外部matcherの境界（2026-09-17）

I06で現行priority索引を最終候補除外へ使う案は不採用とする。文字postingは候補当たり16件、stemのbigram/trigramは各8件、boundary/子音signatureも各4件であり、全フィールド・全表現の必要条件ではない。query側にも辞書DAG、長音・促音・拗音、予測、候補読みとのjoint照合、限定typoがある。700 decoyの固定fixtureでは`abc`に対する`axxxbxxxc`がpriority外でも最終matcherで一致・表示される。現在のScoreはfield、gap、prediction、変換costと順位区分を含み、postingだけから将来の最大bonusを含む安全な上界を作っていない。従って索引はschedule順だけに使い、Coverage::Completeまで全候補を評価する。

I07の静的FST/圧縮基底は、I04のdrop-in配列化では代替できない。導入には、不変基底を確定するepoch、読み到着を受ける別delta、slot再利用を誤らない世代付きtombstone、検索中snapshotと再構築の切替、再構築閾値とpeak RAMの契約が必要である。サンプルCLIは発見直後から検索し、その後も読みが到着するため、起動時に安定した全語彙がない。100万件の現行indexed smokeで全走査より有利という証拠もなく、I04の比較では更新可能な単一配列が大幅に退行した。依存と永続形式を追加せず、上記四つを一体で比較できる段階までdeferredとする。

I08のnucleo等も製品matcherへ追加しない。一般ASCII subsequenceの比較器としては有用だが、現行契約の辞書DAG、候補読み・別名の出典、保護された数字/記号、複数AND、field/value束縛、OS ID、原文書記素ハイライト、候補版と動的削除を単独では満たさない。ASCII完全一致はP15、AND早期不一致はP16で専用fast pathを既に持つ。実英字課題で残る照合費用が支配的と確認されるまでは、別matcherへの変換・結果位置の再投影費用を製品経路へ加えない。

## 55. P08/P09/P20と常駐運用の採否（2026-09-17）

P08の永続cacheとP09のfilesystem watcherは、このサンプルCLIには導入しない。CLIはカレントディレクトリから一件を選んで終了し、daemon・常駐index・cache保存先・保持期間・権限境界を持たない。永続cacheを正しくするには、OSネイティブ名、file identity、mtimeだけでは検出できない置換、辞書・読み規則・normalizer版、権限変更、削除・rename、非UTF-8名を再検証する必要があり、短い一回利用で検証I/Oが利益を上回る可能性がある。watcherもイベント欠落を再走査で補う台帳と、選択中IDのrename/delete規則が必要である。常駐利用の要求とsession長の観測がない状態では、stale候補を作る面積を増やさない。現在は起動ごとの公平な巡回探索、原表記の即時登録、process内provider cacheを採用範囲とする。

P20の安全な下界枝刈りも採用しない。P15の完全一致fast pathとP16のAND節順序は一候補内の仕事を安全に減らすが、別候補を最終評価から外さない。現行のbounded bonus、field切替、query graph、joint読み、typoを含む将来cost下界を状態へ持たず、既存priority索引も必要条件ではない。近似の時間・beam上限を通常の`Coverage::Complete`として返す変更は行わない。将来、厳密なcontiguous専用modeなどで必要条件を証明できる場合だけ、全走査oracleとの同値を先に固定する。

## 56. E09–E11の現行状態整理（2026-09-17）

E09として`search-quality-plan.md`のA/B/C表を現行コードへ更新した。候補側Lindera/IPADIC読みは実験待ちではなく、辞書指定の有無にかかわらずCLIで非同期登録する。辞書指定時は入力側RustMigemo＋二語分割と候補側読みを同じScoreで扱うC、辞書なしは標準ローマ字変換＋候補側読みのB/D比較に相当する。圧縮基底と学習順位は未採用と明記する。

E10の現在変更可能な版境界は、query/dictionary generation、Store/Item revision、Source epoch、provider identity/name/version/generation、candidate-index generationである。Snapshotはこれらとnormalizer/rankingの固定版を持つ。辞書交換はqueryを再コンパイルし、provider交換・無効化は旧派生表現をvisible/Atomic stagingの両方から除去し、遅い旧epoch/revision/provider結果を拒否する。normalizationとSearchProfileはEngineConfig作成後に変更するAPIがないため、現在は同一Engine内の部分無効化対象ではない。将来runtime変更APIを加えるなら、固定値`normalizer=1`/`ranking=1`のままにせずfingerprintと再準備範囲を先に定義する。

E11の実利用課題・選好学習はdeferredとする。リポジトリには同意済みのquery、入力方式、候補集合、選択/正解なし、user/session境界がない。CLI traceは件数・時刻・状態をローカルファイルへ任意出力するだけで、query本文やファイル名を通常eventへ保存・外部送信しない。合成fixtureと利用者データを混ぜず、同意と保存期間・匿名化・分割単位が決まるまで学習順位や入力方式別混同行列を作らない。

これで計画表の各案は、採用、比較後に不採用、または導入条件付きdeferredのいずれかへ分類した。P17/P18差分はall-features/no-default-featuresのtestとClippy、fmt、計測器構文、diff検査を通し、文書・計測器を含む変更集合のレビューを完了した。
