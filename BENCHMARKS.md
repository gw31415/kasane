# Search benchmark

`crates/engine/benches/runtime.rs` compares the unindexed full scan with the
optional mutable priority index. Both modes use the same literal query, corpus,
Top-K, search/cancellation/256-item update sequence, and final `(ItemId, Score)`
validation. The index only changes evaluation order: its first-stage misses
still enter the full scan. Current NDJSON records use schema
`kasane.runtime-benchmark.v3` and a `mode` (`full_scan` or `indexed`).
The historical measurements below were recorded with v2.

Run the 10,000- and 100,000-item workloads, each with three samples:

```sh
mise exec -- cargo bench -p kasane-engine --bench runtime
```

Set `KASANE_BENCH_SIZES`, `KASANE_BENCH_SAMPLES`, `KASANE_BENCH_TOP_K`,
`KASANE_BENCH_MODES`, and `KASANE_BENCH_SCENARIOS` for smaller or targeted
runs. `KASANE_BENCH_INCLUDE_1M=1` adds a million-item run explicitly. The
reported p50/p95/p99 are summaries of the configured samples, not a claim
about unseen workloads. `process_rss_kib` is the whole process at a sample
point and may be unavailable on another platform; it does not isolate index
memory or record the reconstruction peak.

Search samples now include `item_snapshot_us`, `priority_selection_us` and
`priority_items`, `worker_score_sum_us`, the most recent publication's
`cache_scan_last_us`, `top_k_selection_last_us`, `top_k_trace_last_us`, and
`publish_build_last_us`, plus publication and cache counts. Worker score time
is summed across concurrent workers, so it can exceed wall-clock search time.
Publication values describe only the final snapshot, while the publication
build timing ends before allocating and swapping the Snapshot. The publication
count spans the query generation. A 1,000-item, one-sample release smoke run
on 2026-09-15 emitted these fields and validated equal final Top-K in both
modes; it is not a performance baseline or percentile estimate.

For on-demand memory accounting, set `KASANE_BENCH_MEMORY=1`. This emits
`type=memory` rows after ingest, after search, and at each event-replay
checkpoint. The normal timing run leaves the setting off, since walking every
candidate and index posting would perturb later measurements. The public
`Engine::memory_diagnostics()` API counts known retained payload: candidate
keys, original and derived `String` capacities, normalized `PreparedChar`
capacities (including source ranges), origin spans, corpus headers, index
tracking/key/posting payload, cache entry payload, queued-job headers, the
latest Snapshot payload, and dictionary payload when the expander can report
it. The count does not duplicate candidates held by `Arc` in the cache or
Snapshot. It is a **lower bound**, not an allocated-heap or RSS measurement:
BTree node overhead, allocator metadata/rounding, old Snapshots held by
clients, in-flight worker scratch and channels, and RustMigemo's private
dictionary structures are not counted. A `null` dictionary value means
unknown; literal-only reports zero.

In separate one-sample Apple M3/macOS release processes at 100,000 base
items, the post-ingest counted payload was 174.41 MB for full scan and
215.81 MB for indexed. Indexed tracking, posting IDs, and key capacities
accounted for 33.80 MB, 6.80 MB, and 0.80 MB respectively. The corresponding
whole-process RSS observations were 204,640 KiB and 333,824 KiB; their
difference cannot be assigned entirely to the index. After an Atomic
replacement left one candidate, indexed tracking still counted 4.72 MB,
while RSS stayed high. These are single observations, not cold/warm or peak
percentiles. Reproduce them independently with `KASANE_BENCH_SIZES=100000`,
`KASANE_BENCH_SAMPLES=1`, `KASANE_BENCH_SCENARIOS=search,replay`, and
`KASANE_BENCH_MODES=full` or `indexed` in separate processes.

The CLI also has an external PTY replay harness. It creates only temporary
fixture files, launches the unchanged interactive CLI with a controlling
terminal, and times the first PTY output containing the full prompt and target
after the last typed character or bracketed-paste event:

```sh
cargo build --release -p kasane-cli
python3 scripts/bench_cli_pty.py --samples 5 --noise-files 1000
python3 scripts/bench_cli_pty.py --samples 5 --noise-files 1000 \
  --input-mode paste --query konkai --target 今回.txt \
  --dictionary /path/to/migemo-compact-dict
```

`--start-mode immediate` sends input as soon as the prompt appears, while the
default `ready` waits for source discovery to finish. The harness forces
`TERM=xterm-256color` for the PTY child, since `rustyline` rejects `TERM=dumb`
even when the file descriptors are valid terminals. It records binary and
dictionary SHA-256 values, OS, CPU, sample count, input mode, and fixture size.
The measurement ends when bytes arrive at the PTY master; it cannot observe
the terminal emulator or display hardware completing a frame. A raw burst of
unwrapped bytes is a separate input mode from bracketed paste; in a local
dictionary-mode trial it did not yield the complete query, whereas real
bracketed paste did.

On the local Apple M3/macOS release binary, a 1,000-noise-file, five-sample
literal typed run observed a last-key-to-target median of 11.256 ms. A
five-sample dictionary-mode bracketed-paste run for `konkai` -> `今回.txt`
observed 10.431 ms. These small, warm-filesystem fixtures do not isolate
discovery, parser accuracy, or reading queue cost, and five samples do not
establish product p95/p99. The benchmark is suitable for comparing a later
CLI change under the same binary, dictionary, filesystem, and input mode.

Add `--cli-trace` to the PTY harness to set `KASANE_CLI_TRACE_PATH` for the
child. The CLI writes a bounded NDJSON trace after its workers join. The trace
contains only phase, query generation, elapsed time, duration, and counts; it
omits query strings and file names. The harness reports totals for all
generations, for the final input generation, and for generation zero (global
discovery and reading work). It also reports the last observed known,
evaluated, matched, and reading-pending counts for the final generation.
`query_ready` includes coordinator polling delay, `reading_drain` includes
waiting for queued work, and `repaint_print` ends at the external printer API;
none is a terminal hardware draw-completion time. Trace mode is optional, so
compare timings with the same trace setting. A one-sample, 100-noise-file
release smoke run in both literal and dictionary mode recorded the target,
101 known/evaluated items, one matched item, zero reading-pending items, and
zero dropped trace events. This validates the trace wiring, not latency
percentiles.

The `sparse_mixed` scenario runs after the original dense search, cancellation,
and batch-update scenarios. It adds six labelled file names to the unchanged
base corpus and measures an English exact stem, two Japanese candidate readings,
`konkai` -> `今回`, a no-match input, and the broad two-character input `sh`.
Positive tasks fail if their known target is absent from final Top-K. The
benchmark reports first **observed** correct Snapshot and its zero-based final
rank; the one-slot notification channel can coalesce intermediate Snapshots,
so these times are upper bounds on the first publication that contained the
target. `reading_arrival` registers a Han stem without a reading, verifies that
the active query completes without it, then registers a versioned romaji
reading and measures its acknowledgment and visibility under the same query.
Both scenarios compare final `(ItemId, Score)` across modes.

`event_replay` keeps one active literal query while it rapidly submits input
prefixes, registers an original name, adds a real `jikkou` reading for `実行`,
switches reading providers, rejects the old provider's late output, adds the
new provider's reading, deletes the item, stages and commits an Atomic source
replacement, and rejects a pre-replacement producer and deleted reading.
It then replaces the dictionary expander, checks that both the query revision
and dictionary generation advance, and submits an absent query to check that
the old result does not resurface. Each of its eleven checkpoints asserts the
exact candidate IDs, complete coverage, and empty limitations. Sample records
include acknowledgment and observed-complete visibility time, query/store/
index/dictionary versions, final result count, and process RSS. Mode
validation compares `(ItemId, Score)` at **every** checkpoint. A one-sample
release run with the other scenarios at 10,000 base items passed all 21
full-scan/indexed Top-K comparisons, including eleven replay checkpoints.
This is controlled, sequential engine replay with manually supplied reading;
it does not measure a filesystem watcher, a busy reading queue, or the CLI's
screen hardware.

For a 10,000-base-item, three-sample release run of `sparse_mixed`, all 18
per-task mode comparisons had equal final Top-K. For `konkai`, the observed
first-correct p50 was 4.435 ms in full scan and 0.199 ms in indexed mode,
while completion p50 was 4.435 ms and 4.555 ms respectively. These three
samples only show that the priority path can expose this particular known
reading early; they do not establish a product latency percentile or a general
quality improvement. The fixture uses hand-assigned readings, so it excludes
the CLI's parser accuracy and queue delay.

The 2026-09-15 release-profile run on the local Apple M3/macOS machine used
three samples, a single-term `project` query, Top-50 at 10,000 items and
Top-100 at 100,000 items. Query compilation, engine construction, and UI
rendering are measured separately or excluded; “first result” means the first
engine snapshot with a match. The validation records for all 18 search,
cancellation, and update comparisons reported identical final Top-K.

| Items | Mode | Ingest p50 | First result p50 | Complete p50 | Observed process RSS range |
|---:|---|---:|---:|---:|---:|
| 10,000 | full scan | 35.606 ms | 2.138 ms | 7.443 ms | 23–39 MiB |
| 10,000 | indexed | 52.225 ms | 2.167 ms | 7.612 ms | 39–40 MiB |
| 100,000 | full scan | 351.512 ms | 11.655 ms | 88.931 ms | 212–346 MiB |
| 100,000 | indexed | 520.652 ms | 11.152 ms | 85.980 ms | 344–346 MiB |

In this particular all-matching corpus, indexing costs more to ingest, is
slightly slower at 10,000 items, and slightly faster at 100,000 items.
An earlier local run on the same day reported 100,000-item completion medians
of 288.668 ms (full scan) and 216.141 ms (indexed); the large absolute change
shows that these small samples are sensitive to the machine's concurrent load.
Keep the index optional while testing sparser, mixed Japanese/path corpora, actual
candidate arrival times, and memory including rebuilds. Three samples cannot
establish product p95/p99 targets; the benchmark also cannot measure
input-to-display latency.

A separate 1,000,000-item run on the same day used **one** sample after the
provider and publication fixes: full-scan ingestion 3.653 s, first result
30.396 ms, completion 1.207 s, observed whole-process RSS 1.6–1.7 GiB;
indexed ingestion 5.482 s, first result 31.703 ms, completion 1.204 s,
observed whole-process RSS 2.9–3.0 GiB. Final Top-K remained equal across search,
cancellation, and 256-item update. This is a scale smoke test, with neither
cold-start nor reconstruction-peak measurement. The modes run sequentially in
the same process; allocator retention can affect the later RSS reading, so this
is not an isolated per-index memory cost.

Two further **single-sample** 1,000,000-item runs started separate processes
for each mode. Full-scan whole-process RSS was 1,936–2,120 MiB and indexed
RSS was 2,153–2,183 MiB. Ingestion was 3.627 s versus 5.484 s; first result
20.468 ms versus 39.503 ms; completion 1.114 s versus 1.234 s. These runs
avoid allocator retention between modes, but their timing and RSS still vary
with execution order and concurrent machine load. Use allocation accounting
and a fixed mixed corpus before attributing the difference to a posting layer
or deciding whether a compressed base would help.
