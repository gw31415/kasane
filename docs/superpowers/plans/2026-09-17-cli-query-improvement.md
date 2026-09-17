# 入力意図に沿った日本語展開制御 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 普通のローマ字表記ゆれを長い入力でも検索でき、実在する読みを手掛かりに不要な探索を減らす。通常利用での展開上限・fallback依存を解消する。

**Architecture:** ローマ字表記規則を共有状態として表し、項目の読みまたは辞書trieと同時に照合する。表記差と一般的な誤入力を分離する。入力から全補正文字列を生成して辞書に渡す処理を主経路から外し、同じ状態の再訪を統合する。

**Tech Stack:** Rust、既存RomajiTable/RustMigemo/Lindera/IPADIC、既存の共有QueryGraph・Snapshot、Python標準ライブラリのPTY。新規のFST依存や永続索引はこの計画に含めない。

**Spec:** [実CLI観測・改訂設計](2026-09-17-cli-query-observation.md)。特に「5. 展開量の数え方」と「改訂した検索方針」を読む。

## 2026-09-17 実装状況

速度を優先した最小スライスとして、Task 2とTask 3の失敗経路を先に修正した。

- 長音省略の組合せが完成文字列上限を超える場合、全候補を列挙せず共有DAGとしてQueryGraphへ渡す。
- 同じ綴り方で複数の長音を省いた入力は、項目の`ReadingRomaji`に対する共有状態の照合で処理し、表記差の費用は一度だけ課す。
- `CliExpander`から既存の共有展開APIを転送し、CLIでも共有経路を使う。
- 互換用の明示的な`expand()`には従来の完成文字列上限を残す。通常のquery compileは上限超過で検索全体を失敗させない。
- `kensakushisutemu`は修正前の256候補エラーから、修正後は目的の2件を維持して約2.8msになった。長い実CLI課題も約4〜7msで目的項目へ到達した。

辞書trieとの完全な同時探索、入力継続時の状態再利用、30回以上の大規模測定は未実装であり、下記の後続Taskとして残る。

## 改訂の理由

初版のfallback先行案を置き換える。ユーザーの要求は「上限時にも通常検索だけ使える」ことではなく、「必要な表記ゆれは検索でき、入力意図に沿って展開量を制御する」こと。初版の`submit_query_interactive`追加、通常検索への自動切替、二段階コンパイルは前提にしない。

現行規則では`kensakushisutem`の追加文字列143通りが末尾`u`で287通りになり、上限256を超える。全文では20,735通りになる。実在語かどうかを後で確認する生成順序を変えることが本体である。

## Global Constraints

- 実装済みの最小スライスと、未実装の後続作業を区別して更新する。
- ユーザー用のモード・表記ゆれ上限設定を追加しない。
- 表記差の適格性を、他候補で完全一致があったかや残り表示枠で切り替えない。
- 長音省略は一般typoと別。複数箇所に同じ表記慣習が現れても、一律2箇所で打ち切らない。
- 意味として許す変換と、資源上限・仕事割当を分離する。
- literal、AND、引用、数字・記号保護、候補側skip、原文ハイライト、項目ID・世代検証を維持する。
- 不完全な優先索引や前回上位結果を最終除外に使わない。
- 新規の辞書分割数増加・曖昧nの強制解釈・任意の意味類義語展開は含めない。
- 表記経路を共有しても、異なる将来の到達可能性やEvidenceを失う不正な状態統合をしない。
- Taskごとに対応する正例・負例・性能を検証する。commit/pushは本計画の対象外。

---

## Task 1: 入力意図の契約と比較用oracleを固定

**Files:**
- Create: `fixtures/query/intent-aware-japanese.json`
- Create: `crates/engine/tests/intent_aware_japanese.rs`
- Create: `scripts/replay_cli_queries.py`
- Reference: `scripts/bench_cli_pty.py`と本計画の証拠フォルダ

**Interfaces:** fixtureは`query / surface / reading / expected_reason / forbidden`を保持する。項目読みのテストは手保証読みを使い、実Linderaでのend-to-end試験と分離する。短い読みを対象に、明記した局所変換規則の全列挙oracleをテスト内だけに持つ。

- [ ] 次の課題を保存する。日本語ファイルの名前・読みはfixtureとして手保証し、学習・利用ログ由来にしない。

```json
[
  {"query":"toukyou","surface":"東京","reading":"とうきょう","expected_reason":"exact_reading","forbidden":["京都"]},
  {"query":"tokyo","surface":"東京","reading":"とうきょう","expected_reason":"long_vowel_style","forbidden":["京都"]},
  {"query":"shokakinaika","surface":"消化器内科","reading":"しょうかきないか","expected_reason":"long_vowel_style","forbidden":["消化器外科"]},
  {"query":"tokyokotogakko","surface":"東京高等学校","reading":"とうきょうこうとうがっこう","expected_reason":"long_vowel_style","forbidden":["京都高等学校"]},
  {"query":"kensakushisutemusekkeishokaiteiban","surface":"検索システム設計書改訂版","reading":"けんさくしすてむせっけいしょかいていばん","expected_reason":"exact_reading","forbidden":["検索システム設計書"]}
]
```

- [ ] 完全一致の英字`tokyo`と「東京」が共存するfixtureを追加する。英字完全一致を優先しつつ日本語候補も一致集合に残す。
- [ ] 一部だけ長音を省く綴り、`shi/si`、`senmon'i/senmonni`、未完成`sh/n`、保護された`v1.2/v1.3`、引用、混在表記を追加する。既存でサポートする促音・拗音・長音記号も対象にする。
- [ ] 表記差oracleは短い入力だけで全経路を列挙し、到達読みと最小費用・根拠を返す。一般typoは別oracleとし、表記差経路をtypoの編集数に数えない。
- [ ] 現行実装での失敗を記録する。既存の26ファイルは候補画面の基準として維持し、新しい省略例を追加したcorpusとは測定件数を分ける。

**Deliverable:** 何を残し、何を展開しないかを判定できる正例・負例・根拠の契約。

## Task 2: 項目の読みに対する表記差照合を共有状態で実装

**Files:**
- Create: `crates/engine/src/reading_match.rs`
- Modify: `crates/engine/src/romaji.rs`
- Modify: `crates/engine/src/rank.rs`
- Modify: `crates/engine/src/representation.rs`
- Modify: `crates/engine/src/model.rs`
- Modify: `crates/engine/src/lib.rs`
- Test: `crates/engine/tests/intent_aware_japanese.rs`

**Interfaces:** 新しいmatcherは入力のローマ字規則状態、候補の読み位置、既存gap状態、表記差状態、一般typo編集数を扱う。以下を内部状態の設計基準とし、既存型のID・位置単位へ合わせて実装する。

```rust
struct ReadingStateKey {
    query_offset: usize,
    rule_state: usize,
    reading_offset: usize,
    gap_state: u8,
    spelling_state: u8,
    typo_edits: u8,
}
```

`spelling_state`は長音省略などの規則状態であり、ユーザーが選ぶモードではない。複数の表記を一つに決め打ちせず、必要な枝を共有する。最小費用の前駆情報は表示対象のtraceに利用する。元表記との対応は既存OriginSpanで維持する。

- [ ] 標準IME変換の遷移を完成文字列にせず消費できる内部APIをRomajiTableへ設ける。既存の確定接頭辞と未確定末尾の規則を再利用する。
- [ ] 読み上の長音に対して、入力に明示されていれば通常遷移、省略されていれば表記差遷移を許す。存在しない長音を任意の母音位置へ挿入した完成入力を作らない。
- [ ] 長音省略の適用回数はtypo上限で切らない。既存の`LongVowel`根拠と正確な読みより弱い費用を使い、費用の増加自体を一律の一致拒否条件にしない。無関係な文字差を長音規則で吸収しない。
- [ ] 同一keyに達する経路を統合する。将来の挙動が同じ場合だけ最小費用を残し、根拠の種類・順位が異なる経路は必要な非劣解を保持する。query/readingのどちらも進まない循環を禁止する。
- [ ] 読みのない原文や別名の既存照合は維持し、読み照合の失敗で他経路を除外しない。漢字混在のjoint経路と同じ規則・根拠を使う箇所を明示する。
- [ ] Task 1のoracleと一致集合・最小費用・原文ハイライトを比較する。5箇所の省略が資源制限やtypoに落ちず一致することを検証する。

**Deliverable:** 項目の読みに対する普通の表記ゆれが、候補文字列の全組合せなしで検索できる。

## Task 3: 辞書trieと入力規則を同時に探索

**Files:**
- Modify: `crates/engine/src/japanese.rs`
- Modify: `crates/engine/src/query.rs`
- Modify: `crates/engine/src/input_typo.rs`
- Modify: `crates/engine/src/lib.rs`
- Modify: `crates/engine-cli/src/main.rs`
- Test: `crates/engine/tests/intent_aware_japanese.rs`
- Reference: `crates/engine/benches/dictionary_segmentation.rs`

**Interfaces:** 辞書adapterは`SafeKeyTrie`のnode、子遷移、単語終端、辞書値参照を安全に扱う。`contains`はprefix存在であり、単語終端の代用にはしない。入力規則はTask 2と共用する。出力は既存の`SharedExpansion`とその解釈費用・根拠。

```rust
struct DictionaryStateKey {
    query_offset: usize,
    rule_state: usize,
    trie_node: usize,
    segment_count: usize,
    spelling_state: u8,
    typo_edits: u8,
}
```

- [ ] 小辞書で末尾node、非終端prefix、不正な子参照、同音の複数辞書値を検証する。
- [ ] 入力規則と辞書の子を一緒に進め、続きのない辞書枝をその場で止める。長音省略数に比例して入力文字列をcloneしない。
- [ ] 終端語から次の辞書語へ進む分割は現在の`DictionarySegmentation`の条件・費用を維持する。境界の複数案を保持し、最長一致を正解として固定しない。
- [ ] 予測は入力末尾でのみ開始する。未完成モーラと末尾語の前方一致を保持するが、途中の既入力部分を予測で置換しない。現在の候補側skipとは別の処理として扱う。
- [ ] 一般typoは既存の入力長・数字記号保護・編集数の契約を出発点とし、実在する辞書枝に対してだけ開く。typoの許容範囲拡張は今回の表記差改善に混ぜない。
- [ ] crate rootで`SharedExpansion`を名前解決可能にし、CliExpanderの`expand_for_query`と`shared_expansions_for_query`を転送する。通常の`expand`へ戻って直積を作らない。
- [ ] strictな完成文字列列挙APIを残す場合は互換用と明記し、CLIがそれを通らないテストを追加する。新経路で失敗したら旧列挙へ自動で戻す実装はしない。
- [ ] 項目読みなし・辞書のみで到達するfixtureを確認する。Task 2が成功することを理由に辞書処理を丸ごと省かない。

**Deliverable:** Migemoでも表記差を保持したまま、辞書に存在しない全組合せの生成を避ける。

## Task 4: 入力の継続で状態を再利用し、近い解釈を先に処理

**Files:**
- Modify: `crates/engine/src/romaji.rs`
- Modify: `crates/engine/src/query.rs`
- Modify: `crates/engine/src/runtime.rs`
- Modify: `crates/engine/src/model.rs`
- Modify: `crates/engine-cli/src/diagnostics.rs`
- Test: `crates/engine/benches/incremental_query.rs`
- Test: `crates/engine/tests/search_contract.rs`

**Interfaces:** キャッシュはquery prefixだけでなく、規則版・辞書世代・項目読み版・照合ポリシーを識別する。辞書状態と候補読み状態は再利用可能な範囲が違うため、同じキーへ混在させない。訪問状態数、共有で統合した数、辞書遷移数、typo遷移数、制限発生を診断として返す。

- [ ] 無変更・通常の表記差・末尾予測・一般typoの費用を仕事の優先順へ反映する。元入力後の挿入枝を深さ優先で256件訪問する順序を廃止する。
- [ ] 同じquery/辞書で冷たい探索と増分探索が同じ結果になるテストを追加する。`kan → kani`、`tamitt → tamitti`、設計書の`...m → ...mu → Backspace`を含める。
- [ ] 未確定の末尾、持越し促音、複数辞書境界を再計算できる状態で保持する。Backspaceと途中編集で最後の確定状態へ戻す。
- [ ] 現行scoreの順位区分・bonusを含め、安全な終了下界を証明できない限り、優先queueの順序だけで未探索候補を切り捨てない。
- [ ] 途中結果を公開するときは同じ入力世代を明示し、古いqueryの候補は残さない。重い補助探索を続けつつ新入力はキャンセルを優先して受け付ける。
- [ ] 完全一致のdecoyや無関係な辞書語を追加しても、既存の表記差正例が探索枠から追い出されないことを確認する。

**Deliverable:** 入力を長くする度に全仮説を最初から作り直さず、費用の低い正解から結果へ到達する。

## Task 5: 上限を異常系へ限定し、CLI受入れを行う

**Files:**
- Modify: `crates/engine/src/japanese.rs`
- Modify: `crates/engine/src/query.rs`
- Modify: `crates/engine/src/model.rs`
- Modify: `crates/engine-cli/src/main.rs`
- Modify: `scripts/replay_cli_queries.py`
- Modify: `BENCHMARKS.md`、`README.md`

**Interfaces:** 意味として許す変換規則とは別に、共有状態数・メモリ・計算量の上限を持つ。制限理由は型付きで扱い、メッセージ文字列によるfallback判定をしない。キャンセルと予算不足と不一致を区別する。

- [ ] 生成した完成文字列256件を、通常経路の成功・失敗基準から外す。残す互換APIの上限は用途を明記する。
- [ ] 敵対的な高分岐fixtureでは停止・制限表示・同一入力の有効な部分結果を検証する。実際に制限した場合、検索が完全だったとは表示しない。
- [ ] 通常課題については上限0件、fallback依存0件を必須にする。正解が出ても原文一致・typo救済だけなら、期待した表記差経路の成功として数えない。
- [ ] 既存26件、新しい表記差corpus、1,001件の順で各30回以上再生し、入力/削除/貼付け/途中編集を測る。辞書あり・なしの順序を交代し、正例・負例・根拠を同時に確認する。
- [ ] 初回正解50ms以内を暫定目標に、全処理時間、共有状態数、辞書遷移数、最大メモリ、キャンセル応答を記録する。単語末尾だけでなく`...t`、`...m`の未完成キーを含める。
- [ ] 次のチェックを実行する。

```sh
mise exec -- cargo fmt --all --check
mise exec -- cargo test --workspace --all-features
mise exec -- cargo test -p kasane-engine --no-default-features
mise exec -- cargo clippy --workspace --all-targets --all-features -- -D warnings
mise exec -- cargo build --release -p kasane-cli
git diff --check
```

- [ ] READMEには許容する表記例と一致理由を説明する。内部の資源上限調整を通常のユーザー操作にしない。

**Deliverable:** 普通の表記ゆれが最後まで使え、長い入力が架空の展開数だけで失敗しないことを同じCLI操作で示す。

## 採否と未検証の範囲

Task 1 → 2 → 3 → 4 → 5の順。Task 2の成功だけで辞書検索を完成扱いにせず、Task 3の辞書のみの正例も必須とする。性能値・最適な状態上限・大規模実フォルダでの挙動はまだ測定していない。全候補が減るほど必ず高速になるという保証もしない。

候補読み・辞書の双方に正しい読みがない場合、今回の方式だけでは正読を作れない。その限界と、表記差の生成過多を混同しない。未知名の読み改善は別課題として残す。
