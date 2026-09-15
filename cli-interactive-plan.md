# rustyline を使う対話型ファイル検索サンプルの計画

作成日: 2026-09-15。状態: 実装済み。

## 目的と範囲

引数なし、または辞書パスを指定して起動し、文字を入力するたびにカレントディレクトリ配下のファイルを絞り込めるサンプルを作る。fzf のように候補を移動し、Enter で一件を選択できる。入力編集には rustyline、照合と順位付けには kasane-engine を使う。

起動時の引数は任意の `--dictionary PATH` のみとする。未指定なら `LiteralOnly` による辞書なしの fuzzy 検索で起動する。指定時は compact 辞書を `RustMigemo::load` で読み込み、Migemo 展開と fuzzy 照合を利用する。短入力の辞書展開爆発を避けるため、二文字以下は literal 経路だけを使い、三文字目から Migemo を使う。`--dictionary` の値の欠落・指定した辞書の読み込み失敗は短い診断を出して終了し、辞書なし検索へ自動で切り替えない。その他の検索オプション、設定ファイル、環境変数による設定は設けない。

```sh
mise exec -- cargo run -q -p kasane-cli
mise exec -- cargo run -q -p kasane-cli -- --dictionary /path/to/migemo-compact-dict
```

既存の `crates/engine-cli/src/main.rs` を対話型ファイル検索サンプルへ置き換え、`kasane` バイナリとして提供する。旧来の行入力モード、NDJSON プロトコルと専用テスト、`autoload/kasane.vim`、NDJSON 専用 fixture を削除する。README と `plan.md` の NDJSON・Vim 連携の記述も削除し、CLI の説明を対話サンプルへ更新する。NDJSON 専用だった依存も利用箇所を確認して取り除く。

fzf の完全互換、複数選択、プレビュー、ファイルを開く処理、監視による再列挙、履歴保存、独自の検索構文は対象外。辞書によるローマ字からかな・漢字への Migemo 展開、日本語の直接入力、fuzzy 照合を初版から含める。

## 現状と設計上の根拠

- `crates/engine-cli/src/main.rs`: 行入力、引数解析、NDJSON 処理とそのテストが同居している。対話サンプルへ置き換え、旧モードと専用テストを削除する。検索エンジン自体のテストは維持する。
- `crates/engine/src/runtime.rs`: `Engine::submit_query`、`PendingQuery::try_recv`、`Subscription::recv_timeout` がある。入力スレッドでコンパイル完了を待たずに新しい query を送れる。
- `crates/engine/src/model.rs`: `EngineConfig::result_limit` は既定 50 件。検索結果は Top-K であり、表示件数を総一致件数として扱わない。
- `Cargo.toml`: workspace の MSRV は Rust 1.85。rustyline と推移依存を含めて互換性を確認する必要がある。
- `plan.md` §12.2: 既存 CLI は検証用フロントエンドという位置付け。本書ではその方針を対話サンプルへ変更し、実装時に同節と関連する構成・完了条件を整合させる。エンジンの検索契約は変更しない。

## 操作と画面

入力編集は rustyline の Emacs モードを明示して使う。Ctrl-A/E、Ctrl-B/F、Alt-B/F、Ctrl-U/K/W、Alt-D、Ctrl-Y、Ctrl-_ などの Emacs 風編集を使えるようにする。Ctrl-P/N は候補移動に割り当てる。単独 Esc の終了処理は Alt キーや Esc 前置の Meta 操作と衝突させない。

画面は候補一覧、状態表示、`> ` の入力欄で構成する。最大 10 行の候補を同じ領域に再描画し、入力のたびにログが積み上がらないようにする。長い行や端末幅の変更に伴う折り返しは rustyline の描画へ委ねる。

| 操作・状態 | 挙動 |
| --- | --- |
| 起動 | 辞書指定時は辞書を読み込み、入力画面を先に表示して、空クエリの候補を探索中から追加する |
| 入力・削除・貼り付け | Enter を待たず、編集後の入力全体で検索し直す |
| Ctrl-A/E・Home/End | 行頭・行末へ移動する |
| Ctrl-B/F・左右、Alt-B/F | 文字・単語単位で移動する |
| Ctrl-U/K/W・Alt-D | 行頭まで・行末まで・前の単語・次の単語を削除する |
| Ctrl-Y・Ctrl-_ | yank・Undo を行い、変更後の入力で再検索する |
| 上下・Ctrl-P/Ctrl-N | 候補選択を一件移動。履歴移動には割り当てない |
| クエリ変更 | 旧候補の確定を無効化し、新しい候補では先頭を選択する |
| 同一クエリの段階更新 | 選択中の Item ID が残れば維持し、消えた場合は先頭を選ぶ |
| Enter | 現在表示中かつ現在のクエリに属する候補を確定する |
| 候補なし・新クエリの結果待ち | 状態を表示し、Enter で古い候補や入力文字列を出力しない |
| 単独 Esc・Ctrl-C | 選択せず終了する |
| Ctrl-D | 空入力なら選択せず終了し、入力があればカーソル位置の文字を削除する |

確定時は端末を復元して、選択した相対パスを stdout に一行だけ出力する。rustyline は入力と描画に標準入出力を使うため、stdin と stdout の両方を TTY 必須とする。診断は stderr に出す。終了コードは選択成功 0、キャンセル 1、実行エラー 2 とする。行入力モードへの切り替えや stdout のリダイレクトには対応しない。

## ファイル一覧の方針

起動時のカレントディレクトリをルートに一度だけ再帰探索し、通常ファイルの相対パスを検索する。入力画面と空クエリを先に開始し、探索は専用スレッドで行う。見つかったファイルは小さな batch ごとに `Source` へ追加し、現在のクエリへ逐次反映する。探索中は `SourceState::Loading`、完了時は `Ready`、致命的な失敗時は `Failed` とする。標準ライブラリの `read_dir` を使い、`.git`、`target`、`node_modules` ディレクトリを固定除外する。その他の隠しファイルは含め、gitignore 解釈は実装しない。シンボリックリンクは追跡せず、候補にも含めない。

相対パス自体を Source 内の安定した一意なキーに使い、検索用には `stem`、`name`、`path` を別フィールドとして登録する。短い名前上の密な一致を親ディレクトリ中の偶然一致より優先し、結果表示と選択には元の `path` を使う。空白を含むパスは通常どおり扱う。初版では UTF-8 でないパスと制御文字を含むパスを除外し、除外件数を状態に表示する。表示用に省略したパスを選択結果として使わない。

探索順は幅優先とし、同じ深さの兄弟ディレクトリにあるファイルを深い子孫より先に登録する。ルートの読み取り失敗は探索エラー、配下の読み取り失敗は件数を通知して読み取れた候補を利用する。探索中はその旨と登録済み件数を表示する。入力の確定やキャンセル時は探索を停止して join し、Engine を shutdown する。初回探索完了後のファイル作成・削除・名前変更を検知する常時監視は対象外とする。Store 上限などの登録エラーは成功扱いにしない。

## rustyline 統合の検証を最初に行う

rustyline は行編集ライブラリなので、`readline()` の戻り値を検索するだけでは今回の要件を満たさない。候補欄の再描画と非同期結果の反映は、実装可能性を先に確かめる。

公式資料では [Hinter](https://docs.rs/rustyline/latest/rustyline/hint/trait.Hinter.html) に編集行とカーソル位置が渡る。一方、これだけで全編集操作の変更通知が保証されるとは扱わない。[EventHandler](https://docs.rs/rustyline/latest/rustyline/enum.EventHandler.html) のカスタムバインドも候補移動の接続先として調べる。

[Highlighter](https://docs.rs/rustyline/latest/rustyline/highlight/trait.Highlighter.html) は入力と同じ表示幅を要求するため、そこへ候補行を単純に追加する設計にはしない。[ExternalPrinter](https://docs.rs/rustyline/latest/rustyline/trait.ExternalPrinter.html) は stdout への出力 API として記載されており、固定領域の再描画や stderr への UI 出力を保証するものとは仮定しない。

最初の小さな試作で、次を実端末・PTY 上で検証してから描画方法を確定する。

1. 挿入、Backspace/Delete、行途中の編集、貼り付け、行削除、Undo 後の入力全体を取得できる。入力が変化しないカーソル移動では検索を重複送信しない。
2. rustyline に入力・raw mode を任せたまま、候補移動と同じ領域への再描画ができる。端末出力の責任を一か所に集める。
3. 入力が止まった状態でも検索完了を描画に反映できる。余分な一文字を入力しないと更新される、という実装にしない。
4. stdin または stdout が TTY でなければ、raw mode に入らず短い診断で終了する。
5. 長い入力、日本語、端末サイズ変更、キャンセル時にカーソルや端末設定が壊れない。
6. Emacs 風の移動・削除・yank・Undo と候補移動が共存し、Alt キーおよび Esc 前置の Meta 操作がキャンセル扱いにならない。

採用する rustyline の版と feature はこの段階で確定し、Rust 1.85 でビルドする。上流は [README](https://github.com/kkawakam/rustyline#minimum-supported-rust-version-msrv) でリリース時の最新 stable を MSRV 方針としているため、最新版の採用を前提にしない。

公開 API だけで要件を満たせない場合は、成立しない点と必要な最小の追加対応を本書に記録する。rustyline の fork、別の入力ライブラリへの置換、Enter ごとの検索への縮小を黙って実施しない。この実現性確認を、本体実装へ進む前の判定条件とする。

## 検索と画面状態

サンプル内の状態は、現在の入力、入力世代、最新の PendingQuery、確定済み QueryRevision、表示 Snapshot、選択 Item ID に絞る。

入力変更時に世代を進め、`submit_query` を送る。入力コールバックでは検索完了待ちやファイル I/O をしない。コンパイル結果と Snapshot の取得は専用処理に分け、待ちには timeout を付けて終了を確認できるようにする。入力ごとにスレッドを増やさず、通知は最新状態へ集約する。

PendingQuery の返答前は新クエリの結果待ちとし、返された QueryRevision と入力世代の両方が最新の場合だけ Snapshot を採用する。旧クエリの成功・失敗・完了通知は表示を上書きしない。初期 Snapshot の通知を取り逃がした場合にも `latest_snapshot` で拾えるようにする。探索中は現在の検索が一度 `Coverage::Complete` になっても QueryRevision の監視を続け、探索 batch によって増えた Snapshot を同じ入力へ反映する。探索が `Ready` になり、その時点の検索も `Complete` になったら監視を休止し、次の入力を待つ。

検索中と検索完了は Coverage で区別する。表示する件数は「表示候補数 / 登録ファイル数」として扱い、総一致件数は示さない。検索エラーは入力近くに短く表示し、編集を続けられるようにする。終了時は通知処理を止めて join し、Engine を shutdown して、端末の復元後に結果を出す。

## 実装結果

- **M1 / implemented:** rustyline 17.0.2 の複数行 Hint、custom bindings、ExternalPrinter を使い、入力中の検索、候補移動、検索完了時の再描画を実装した。Rust 1.85.1 で `cargo check --locked` に合格した。
- **M2 / implemented:** `crates/engine-cli/src/main.rs` を対話サンプルへ置き換えた。引数なしの fuzzy 検索と任意の `--dictionary PATH` による Migemo 検索、バックグラウンド探索と逐次 batch 登録を実装した。旧行入力、NDJSON、Vim アダプタ、更新 fixture、serde 依存を削除した。
- **M3 / implemented:** Emacs モード、上下キーと Ctrl-P/N の候補移動、Enter の確定、Esc・Ctrl-C・Ctrl-D の終了、旧 Snapshot の拒否、段階更新中の選択維持を実装した。
- **M4 / implemented:** README と `plan.md` を対話 CLI に合わせ、単体テスト、workspace test、Clippy、実端末での fuzzy/Migemo 検索と探索中の候補追加を確認した。

## 検証手順と完了条件

作業ディレクトリは `/Users/ama/kasane`。次のコマンドは 2026-09-15 に合格した。

```sh
mise exec -- cargo fmt --all -- --check
mise exec -- cargo test --workspace --all-features --all-targets
mise exec -- cargo clippy --workspace --all-targets --all-features -- -D warnings
mise exec -- cargo run -q -p kasane-cli
mise exec -- cargo run -q -p kasane-cli -- --dictionary /path/to/migemo-compact-dict
mise exec rust@1.85.1 -- cargo check -p kasane-cli --locked
```

実端末では `rmd` で README 等へ絞り込み、Ctrl-N 後の Enter で `BENCHMARKS.md` を選択した。`Ctrl-A`、`Alt-F`、`Ctrl-K`、`Ctrl-Y`、`Ctrl-_` による移動、kill、yank、Undo と再検索も確認した。`/Users/ama/Downloads/migemo-compact-dict` と一時ファイル「東京都庁」「東京駅」を使い、`toukyou` で2件へ絞り込み、Ctrl-N 後の Enter で「東京駅」を選択した。受入れ用の一時ファイルは削除済み。

非同期探索は `/Users/ama` をルートにした PTY 実行で確認した。入力画面が `0 files · scanning…` で先に表示され、入力中の同じ検索に対して `256 files`、`13,568 files` と登録数および候補が増えた。探索完了前の Ctrl-C で端末を復元して終了できた。

自動テストは辞書未指定時の正常起動、辞書引数の値欠落・不正指定、辞書ロード失敗、ファイル探索の除外・停止、旧 Snapshot の拒否、`Complete` 後のファイル追加、段階更新時の選択維持、ゼロ件での確定抑止に絞る。rustyline 自体の行編集を再実装したテストは作らない。端末動作は PTY または実端末で次を確認する。

- 引数なしで正常起動し、`rmd` などの部分列入力でファイルが絞られ、全削除で候補が戻る。
- 実際の compact 辞書が展開する語と対応する日本語ファイル名を用意し、ローマ字入力から候補に到達できることを確認する。辞書パスと使用した語・候補を記録し、辞書内容にない展開を期待しない。
- 日本語、貼り付け、行途中の修正後も現在の入力で更新される。
- Ctrl-A/E、Ctrl-B/F、Alt-B/F、Ctrl-U/K/W、Alt-D、Ctrl-Y、Ctrl-_ が機能し、変更を伴う操作では候補が更新される。Ctrl-D は入力中の削除・空入力での終了となり、Meta 操作が単独 Esc のキャンセルと混同されない。
- `--dictionary` の値欠落、存在しない辞書、読み込めない辞書で診断と終了コード 2 を返し、辞書なし検索へ切り替わらない。
- 連続入力で古い結果が再表示されず、入力を止めると最後の検索が完了表示になる。
- ファイル数の多いディレクトリで入力画面が探索完了前に表示され、`scanning…` 中に登録件数と候補が増える。
- 候補移動後の Enter で選択パス一行だけを出す。ゼロ件や新クエリ待ちで誤確定しない。
- 長いパス、狭い端末、リサイズで入力欄と候補欄が壊れない。
- キャンセル、通常終了、エラーの後にシェルの入力・echo・カーソルが正常である。
- 一時ディレクトリの 10,000 ファイル程度で、連続入力中に編集が止まらず、入力停止後に最終結果へ到達する。端末・ビルド条件と入力から描画までの観測値を記録し、未測定の速度保証はしない。

## 再開・取り消し

実装開始時に作業ツリーを確認し、ユーザーの変更を保持する。試作や受入れ用データは一時ディレクトリに置く。取り消しが必要になった場合は、今回の CLI 置き換え、削除ファイル、依存・README・`plan.md` の変更分だけを実装開始時の状態へ戻し、ユーザーの別の変更は保持する。エンジン本体の変更は今回の実装範囲に含めない。コミットは本計画の実行範囲に含めない。
