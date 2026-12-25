# Search benchmark

`crates/engine/benches/runtime.rs` compares the unindexed full scan with the
optional mutable priority index. Both modes use the same literal query, corpus,
Top-K, search/cancellation/256-item update sequence, and final `(ItemId, Score)`
validation. The index only changes evaluation order: its first-stage misses
still enter the full scan. Current NDJSON records use schema
`kasane.runtime-benchmark.v3` and a `mode` (`full_scan` or `indexed`).
The historical measurements below were recorded with v2.

For quick comparisons while editing, use the `fast` profile, which rebuilds
sooner than the release profile:

```sh
cargo bench -p kasane-engine --bench runtime --profile fast
```

Numbers to record must use the normal profile.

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
Since P13, `item_snapshot_us` times sharing the current immutable candidate
chunks at query start, rather than constructing one pointer array per query.
Values below one microsecond are printed as zero; zero does not mean that the
operation took no time. Search jobs traverse chunk groups, while priority and
live-update jobs still use small flat groups. Compare `ingest_us` and whole
search time alongside the snapshot time because maintaining chunks has an
update cost.
Since P10, `cache_scan_last_us` measures collection of cached limitations;
evaluation and match counts are maintained incrementally. It no longer
represents a scan of every evaluated candidate. Top-K selection reads a bounded
ordered set of the best matches; when deletions leave it too short,
`top_k_selection_last_us` includes rebuilding it from the evaluated candidates.
The evaluation table and that set are included in the reported cache memory
lower bound. Workers time scoring per result batch, not per candidate.
Since P11, search samples also report `trace_cache_hits_last` and
`trace_cache_misses_last`. `top_k_trace_last_us` includes both reuse checks and
new trace work. The trace cache retains only displayed candidates and shares
their evidence and highlight arrays with the latest Snapshot.
Publication values describe only the final snapshot, while the publication
build timing ends before allocating and swapping the Snapshot. The publication
count spans the query generation. A 1,000-item, one-sample release smoke run
on 2026-09-15 emitted these fields and validated equal final Top-K in both
modes; it is not a performance baseline or percentile estimate.

For on-demand memory accounting, set `KASANE_BENCH_MEMORY=1`. This emits
`type=memory` rows after ingest, after search, and at each event-replay or
opt-in Atomic-rebuild checkpoint. The normal timing run leaves the setting
off, since walking every candidate and index posting would perturb later
measurements. The public `Engine::memory_diagnostics()` API counts known
retained payload: candidate keys, distinct original and derived text-storage
capacities, normalized `PreparedChar` capacities (including source ranges),
the total number of text views and distinct backing storages, origin spans,
corpus headers, candidate order chunks, index tracking/key/posting payload,
cache entry payload, queued-job headers, the
latest Snapshot payload, and dictionary payload when the expander can report
it. The count does not duplicate candidates held by `Arc` in the cache or
Snapshot. It is a **partial payload subtotal**, not a mathematical lower
bound on allocated heap or an RSS measurement:
`candidate_order_payload_bytes` counts the current outer chunk list and its
candidate pointer arrays. `candidate_order_last_update_pair_payload_bytes`
counts distinct pointer-array payload across the previous and current versions
at the last visible item update. That pair is a copy-pressure estimate and is
not added to the current subtotal: temporary update vectors, old item bodies,
allocator metadata, and process-wide peak RSS are outside it.
BTree node overhead, allocator metadata/rounding, old Snapshots held by
clients, in-flight worker scratch and channels, and RustMigemo's private
dictionary structures are not counted. A `null` dictionary value means
unknown; literal-only reports zero.

For the P13 query-start comparison, run the same command at commit `8b524d3`
and at the candidate-chunk implementation, keeping the host and release build
settings fixed:

```sh
KASANE_BENCH_SIZES=10000,100000 KASANE_BENCH_SAMPLES=3 \
  KASANE_BENCH_SCENARIOS=search KASANE_BENCH_MODES=full,indexed \
  cargo bench -p kasane-engine --bench runtime
KASANE_BENCH_SIZES=100000 KASANE_BENCH_SAMPLES=1 \
  KASANE_BENCH_SCENARIOS=batch,rebuild,replay \
  KASANE_BENCH_MODES=full,indexed KASANE_BENCH_MEMORY=1 \
  cargo bench -p kasane-engine --bench runtime
```

To profile actual requests to Rust's global allocator, build the bench with
the optional `bench-heap-profile` feature. It uses
[`dhat`'s heap profiler](https://docs.rs/dhat/0.3.3/dhat/), and each memory
row then adds live requested bytes, the process-wide requested-byte peak since
profiling began, cumulative requested bytes, and allocation count. Separate
`type=heap` rows bracket ingest and shutdown. The call-site profile defaults
to the workspace's ignored `target/bench-heap-<PID>.json`; set
`KASANE_BENCH_HEAP_PROFILE_PATH` to choose another path. For source lines,
set `CARGO_PROFILE_BENCH_DEBUG=1`:

```sh
CARGO_PROFILE_BENCH_DEBUG=1 KASANE_BENCH_MEMORY=1 \
  KASANE_BENCH_SIZES=1000 KASANE_BENCH_SAMPLES=1 \
  KASANE_BENCH_MODES=indexed KASANE_BENCH_SCENARIOS=search,replay \
  cargo bench -p kasane-engine --bench runtime --features bench-heap-profile
```

Run full scan and indexed in separate processes for allocator attribution.
The profiler changes allocation and timing costs, so its `*_us` samples are
not speed baselines. Its byte counts measure requests to the Rust global
allocator, not allocator metadata, process RSS, foreign-library allocations,
or a named engine category. The peak is global to the profiler lifetime,
not an independent peak for each checkpoint. Heap fields are `null` and no
profile file is made in an ordinary benchmark build. In a 100-item release
smoke, the profile included `PreparedChar`, worker evaluation-buffer, and
index BTree-node allocation sites. This demonstrates call-site attribution,
not an estimate at practical corpus scale. `dhat` is explicitly marked
experimental in its own documentation, so keep it opt-in and verify the
resulting profile rather than treating it as a memory oracle.

In separate one-sample, 10,000-item profiled release processes on the local
Apple M3/macOS machine, the following values were observed after ingest:

| Mode | Counted payload subtotal | Live requested bytes | Global requested-byte peak by end of search | Whole-process RSS |
|---|---:|---:|---:|---:|
| Full scan | 17.45 MB | 18.59 MB | 20.32 MB | 41,216 KiB |
| Indexed | 21.70 MB | 30.20 MB | 31.88 MB | 70,544 KiB |

The indexed call-site profile had 3.07 MB live at the global peak in BTree
leaf nodes holding `IndexedEntry`, plus visible allocation sites in
`CandidateIndex::insert` and character-posting construction. Both profiles
also had 11.04 MB at that peak in `PreparedChar` vector allocations. These
are call-site observations from the instrumented binary, not a claim that
the entire requested-byte or RSS difference belongs to the index. The peak
did not increase during the small Atomic replacement in this replay, so it
does not measure a large rebuild's coexistence peak.
An additional 10,000-item profiled run containing both modes passed all
twelve final Top-K comparisons, including the eleven replay checkpoints;
its heap totals are process-wide and are excluded from the mode table.

For a large Atomic replacement, add the opt-in `rebuild` scenario. It stages
the same number of new candidates under the same IDs, with changed titles,
while the old corpus remains searchable. It checks the old query before and
during staging, its disappearance after commit, and a one-item new-query
result. `KASANE_BENCH_MEMORY=1` is required. Run the two modes separately for
heap measurements:

```sh
CARGO_PROFILE_BENCH_DEBUG=1 KASANE_BENCH_MEMORY=1 \
  KASANE_BENCH_SIZES=10000 KASANE_BENCH_SAMPLES=1 \
  KASANE_BENCH_MODES=full KASANE_BENCH_SCENARIOS=search,rebuild \
  cargo bench -p kasane-engine --bench runtime --features bench-heap-profile
```

Repeat with `KASANE_BENCH_MODES=indexed`. In one-sample, separate-process
Apple M3/macOS runs, the following requested-byte values were observed:

| Mode | Checkpoint | Visible / staged items | Live requested bytes | Global requested-byte peak |
|---|---|---:|---:|---:|
| Full scan | Before replacement | 10,000 / 0 | 20,038,530 | 20,337,934 |
| Full scan | All items staged | 10,000 / 10,000 | 38,507,018 | 38,660,090 |
| Full scan | After commit | 10,000 / 0 | 20,253,848 | 38,899,474 |
| Indexed | Before replacement | 10,000 / 0 | 31,598,697 | 31,890,610 |
| Indexed | All items staged | 10,000 / 10,000 | 50,067,185 | 50,220,257 |
| Indexed | After commit | 10,000 / 0 | 31,842,526 | 50,459,833 |

The stage increases live requested bytes by about 18.47 MB in either mode.
Its prepared candidates coexist with the old searchable corpus; they are not
inserted into the visible candidate index until commit. The global peak rises
slightly further during commit. Whole-process RSS at the before/staged points
was 65,792/65,808 KiB for full scan and 78,608/78,608 KiB for indexed; these
single snapshots do not measure freed allocator pages or separate the
rebuild's index allocations. A 10,000-item ordinary release run with both modes
passed five Score-inclusive Top-K comparisons: baseline search, old results
before/during stage, zero old-query results after commit, and one new-query
result. The selected mode's memory rows report the old corpus and the stage
count at each checkpoint.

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
python3 scripts/bench_cli_pty.py --noise-files 60 --query project \
  --target needlemark.txt --expect-absent --navigation-steps 55 --cli-trace
```

For P19, add `--start-mode immediate --input-mode paste --cli-trace
--target-trace --samples 40` to the Japanese target replay. The reference
P13 build at commit `3950f01` used two 20-sample groups, while the 2 ms
coalescing build (SHA-256 `0d07e75ec2b361c83901d4d0f96dd3f43c6fbd5bd3419dd13bad6bb5d31f9a29`)
used one 40-sample group. Compare with the same dictionary,
host, and release settings. On the local Apple M3/macOS fixture, both found
the target in 40/40 samples. The baseline and P19 target-byte p95
values were 23.494 and 25.545 ms; the input-to-first-repaint-API medians were
1.943 and 0.111 ms. Median repaint calls per query fell from 128 to 10. P19
uses an Engine Subscription to wake the search task after query compilation,
then coalesces prints within 2 ms for the same input generation. A new generation
skips the interval when dequeued; if it arrives during an older generation's
sleep, it can wait the remaining interval. The quiet-active-search ignored
test can compare legacy polling with `KASANE_CLI_BENCH_LEGACY_POLL=1`
against notification waiting;
this switch exists only in tests. It reported 520 versus 7 search-loop
iterations during a five-second idle interval. Whole-test child CPU time also
includes setup and teardown. These short PTY samples measure bytes and the
printer API, not completed terminal frames or interval-only idle CPU.
Raw, unbracketed byte bursts timed out with only the first character in the
prompt on both builds; typed and bracketed-paste replays are the supported
comparison conditions here.

The first notification implementation waited up to 32 ms for the notifier
thread to check shutdown. The ignored
`cargo test -p kasane-cli notifier_stop_latency_fixture -- --ignored --nocapture`
fixture holds an active search quiet and times only search-thread join. In
32 local samples, its median/p95 went from 26.952/32.882 ms with the timeout
to 0.086/0.180 ms after `Subscription::recv_or_cancel` woke the notifier.
The cancellable-wait release build (SHA-256
`f413c478312ad41ea2b3d8b1349bf326123610db0e74c98e698b0ec08c8a0359`)
also found the Japanese target 10/10 and reached position 56 via 55 Down
keys in 3/3 PTY samples, with no phase-trace drops. These join measurements
exclude discovery, reading, and terminal teardown.

The PTY harness now also records `cancel_to_exit_observed_us`, from sending
Ctrl-C until `wait4` confirms child exit. Its read/wait loop has timing
granularity and the value is not the time of the actual process-exit syscall.
With 1,000 Han-noise files, the Migemo dictionary, and immediate paste
`konkai` → `今回.txt`, the P13 reference had 40/40 target displays and
cancel-to-exit p50/p95/p99 of 8.670/16.786/18.227 ms. The P19 cancellable
notifier build above had 40/40, 8.185/9.647/145.473 ms: one sample kept
draining all reading jobs after Ctrl-C. The queue owner now retains an
`EnrichmentCancellation` handle, so `Shared::stop()` can skip unstarted jobs
even after normal `shutdown_report()` begins joining the worker. The fixed
release build (SHA-256
`47b70bb913cb1efd355859583a3bc84aa86414b6824345b8562f079c4cd7db5b`)
had 80/80 target displays, zero trace drops, zero unresolved/invalid reading
outcomes, and cancel-to-exit p50/p95/p99 of 4.954/5.579/5.902 ms; maximum
was 5.902 ms. The target-byte p95 was 24.290 ms, versus 23.969 ms for P13;
one fixed-build sample took 46.159 ms, so this does not establish a target
display tail improvement. An active provider call still has to return before
shutdown can join it. The gated queue test covers cancellation during join.

The navigation fixture sends Down one key at a time after search and reading
convergence, and waits for each selected project file in the actual PTY output.
`navigation_pty_us` spans those keys; `last_down_to_selected_pty_us` measures
the final key. `result_limit_grow` trace events identify additional Engine
result publications. Use `KASANE_BENCH_TOP_K=10`, `20`, or `50` in independent
Engine benchmark processes to compare trace and retained Snapshot costs.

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

Q04 adds two mixed-reading workloads to the CLI provider cache probe:
`cargo bench -p kasane-cli --bench provider_cache -- on mixed-repeat` reuses
100 stems for nine warm passes, while `on mixed-unique` parses 900 distinct
stems once. Each stem contains known words around an unknown Han character.
The JSON line reports how many ordered mixed paths survived, representation
text bytes, origin spans, per-call cold/warm p95, the cache payload lower
bound, and sampled process RSS. Build baseline and candidate into separate
`CARGO_TARGET_DIR`s and alternate process order; a shared target can silently
reuse a stale benchmark executable across worktrees.

The fixed-corpus `provider_quality` probe uses
`KASANE_BENCH_DICTIONARY_PATH` and emits provider, task, and route summaries.
For Q04 it includes `konkai𪚥naika` with a different-unknown-Han decoy. The
same 16 candidates and 13 tasks were used before and after: only the new
mixed-reading target changed reachability (B/C/D from unreachable to rank 0).
This fixture does not estimate population Recall or false-positive rates.

For terminal arrival, `scripts/bench_cli_pty.py` with `--start-mode immediate`,
`--input-mode paste`, `--target-trace`, and `--require-overlap` can place a target such
as `late/今回𪚥内科.txt` behind root-level noise. Its overlap check requires
target discovery, registration, queueing, and reading after final input,
then a visible target plus zero pending and unresolved tickets at the final
snapshot. The target's first visible diagnostic may say `building` while
other tickets are still running; that earlier diagnostic is not a final
readiness observation. PTY output timestamps measure visible bytes, not a
completed terminal frame.

For Q05, `provider_cache on parent-repeat` compares 900 candidate values
sharing the same immediate-parent name; `off parent-repeat` disables both the
stem and parent parse caches. The on run records one miss and 899 hits. The
per-candidate representation construction and source-range rebinding remain
in both modes, so this probe isolates only part of the registration cost.

`cargo bench -p kasane-cli --bench parent_corpus -- original 10000` and
`-- parent-reading 10000` run in separate processes with identical original
stem/name/path/parent values. The second mode directly attaches the CLI's
parent representations before indexed registration. It avoids Migemo and
reports derived text, origin spans, postings, counted Engine payload, and a
sampled RSS checkpoint. Alternate process order. The Q05 three-representation
choice kept the parent query reachable for all 10,000 synthetic files, but
added 21,280,409 counted bytes over originals alone and sampled RSS rose from
57,760–57,840 to 89,520–91,232 KiB. Direct attachment measures parsing plus
registration; the normal CLI uses an asynchronous enrichment queue. The
separate PTY probe measures that arrival path. Neither test measures update
peak or population search quality; P20 compares exact sharing of repeated
prepared parent representations.

For P20, keep the Q05 three-parent-representation executable and compare it
with the interning executable in separate release processes. Run
`parent_corpus -- parent-reading 10000` five times per executable in alternating
order. Both prepare 30,000 parent representations and reach 10,000/10,000
matching candidates. The shared run reports 30,000 representation references,
three distinct prepared payloads, 29,997 intern hits, three misses, and zero
evictions. Counted Engine payload is 51,194,436 B before sharing and
35,896,533 B after; registration checkpoint RSS spans 89,472–89,712 KiB before
and 76,384–76,592 KiB after. Registration spans 114.008–117.018 ms before
and 97.935–100.148 ms after. Completed query time spans 9.248–10.967 ms
before and 9.240–10.769 ms after, so this sample does not demonstrate a
query-time improvement. The cache skips parent source names above 512 bytes
and bounds retained source strings to 2 MiB. This probe uses one repeated
parent on a synthetic corpus; it does not measure unique stem/name overhead,
update peak RSS, or 100,000/1,000,000-candidate behavior.

For Q06, `provider_cache on long-tail` and `off long-tail` analyze 100 distinct
stems above 512 bytes, then replay each nine times. The workload exercises
grapheme-aligned windows, suffix-token windows, the eight-stem-representation
slot limit, and the 64-origin cap on full long-name paths. Five alternating
release-process samples give cold-call p95 110.542–118.459 μs and warm-call
p95 106.416–111.208 μs with cache on; with cache off they are
251.875–297.042 μs and 254.917–262.875 μs. Both modes produce the same
checksum, 800 selected representations, 1,500 origin spans, and 12,900
derived-text bytes over 100 cold candidates. The on mode retains 102 parse
entries with 79,251 B counted lower-bound payload; the off mode retains none.
These are provider-call times, not input-to-display latency.

The initial Q06 long-tail probe selected the same number of representations
but held 97,900 origin spans and 114,100 derived-text bytes; skipping full
paths above 64 origins reduced the final selected footprint. That pilot and
the final probe use separate builds, and the final build also adds suffix-token
windows, so do not compare their response times as a controlled speedup.
The final fixed `provider_quality` 16-candidate, 13-task, four-route probe
records no reachability, rank, Recall@20, or provider-representation change
against Q05 for its 52 task rows. A real macOS filename above 512 bytes with
170 Kanji characters followed by `消化器内科.txt` was visible in 3/3 dictionary-free
PTY samples for `shoukakinaika.txt`, with 100 noise files and an immediate
paste. Input-to-target bytes span 11.275–25.594 ms; the PTY stops on first
visibility and does not certify that all reading tickets reached a terminal
state or that the terminal finished a frame.

Q07 first tests mixed literal/IME input such as `konkai𪚥shiti` against
`今回𪚥しち.txt`. The candidate provider keeps the unknown Han literally.
`RomajiTable::exact_kana_segments` returns borrowed rule alternatives;
`QueryCompiler` attaches them to one DAG with shared local prefixes and
segment boundaries. `TypoExpanding` and the CLI expander both forward this
shared-path contract. Complete-string expansion remains available to direct
`JapaneseExpander::expand` callers with explicit 256-alternative-per-segment
and 4,096-complete-path budgets. These budgets are not silent omissions.

Run `cargo test -p kasane-engine --release shared_mixed_rule_graph_release_probe
-- --ignored --nocapture` for the synthetic one-best/128-best/shared comparison.
Its custom `x -> あ/い` rule has 14 choice positions around a literal Han.
The all-`い` target is absent from the first two modes but reachable with the
shared DAG. Across five serial runs of the same optimized test executable,
one-best has 31 states/30 edges, 128-best has 1,294/1,293, and shared has
31/44. Per-run p95 build-call times span 3.167–3.417 μs, 152.541–173.500 μs,
and 4.208–5.333 μs respectively. For the head candidate reached by all
three modes, p95 alignment-call times span 1.334–1.375 μs, 1.459–1.541 μs,
and 1.500–1.542 μs. Tail alignment misses in one-best and N-best are not
comparable with the successful shared tail alignment. The fixed mode order,
hand-made rule, warm allocations, and small candidate exclude production
query-to-display speed or population Recall claims.

The final release CLI PTY probe used 100 noise files, immediate paste, and
three samples each with no dictionary and with the real compact dictionary.
The target appeared at rank 0 in 3/3 samples in each mode, with zero dropped
trace events. Input-to-target PTY bytes span 5.557–6.669 ms without a
dictionary and 5.587–5.838 ms with it. These are warm repeated observations,
not a controlled before/after speedup. Against the Q06 fixed 52-task provider
quality probe, reachability, rank, Recall@20, and all 32 route summaries stay
unchanged. One mixed task changes its best explanation from literal mixed-key
cost 343 to mixed-kana cost 322, and its priority candidate count rises 4→5.

Q07's second candidate-side step derives ordered original/kana choices from
contiguous, non-overlapping `OriginSpan` word ranges in one field value. A
query DAG and those candidate choices are scored together, merging DP states
at each word boundary rather than registering every completed candidate
spelling. The route requires a matched original character and a matched
reading character; the evidence is `MixedReading` with source grapheme
ranges. The actual IPADIC-provider regression reaches `消化器内科` for both
`消化器naika` and `しょうかき内科`, rejects reversed and different words,
and removes the old result after updating its original value.

The fixed `provider_quality` evaluator now has 16 candidates and 15 tasks,
including these two mixed queries. The same benchmark source was run against
pre-change commit `3f92be4` in a detached worktree with an isolated release
target, and against the current implementation. Its original 52 task rows
and 32 summaries retain reachability, rank, and Recall@20. Input-side route
A misses both new tasks in both builds. Candidate-reading routes B, C, and D
each change both tasks from unmatched to rank 0 and Recall@20, six task rows
in total. This fixed fixture shows no added benefit from C over B for these
two tasks and cannot estimate population Recall or false-positive rates.

The release CLI PTY replay used 100 noise files and an immediate paste of
`消化器naika` for `消化器内科.txt`. Without a dictionary and with the local
compact dictionary, the target appeared at rank 0 in 3/3 samples each,
with zero dropped trace events. In the final optimized CLI binary,
input-to-target bytes span 3.314–10.098 ms without a dictionary and
2.483–8.370 ms with it. The script stops at first visibility; 37–85 other
reading tickets were still pending, and these values
are neither final-query nor terminal-frame completion times.

Run `cargo test -p kasane-engine --release joint_release_scorer_probe -- --ignored --nocapture` for a fixed, synthetic no-match scorer probe.
It has 15 query states, five original characters, seven reading characters,
two word segments, and 12 option characters. Each mode runs 32 batches of
128 calls with alternating order. Across five serial invocations of the
same optimized test executable, the two existing single-string surface
matches have p95 201–247 ns per call pair and the added joint match has p95
244–299 ns per call; the joint scratch retains 4,096 bytes. This is a warm,
tiny core measurement. It does not give a 10,000-candidate p95, indexing
cost, or query-to-display latency.

Run `cargo bench -p kasane-cli --bench mixed_corpus -- 10000` for a separate
10,000-candidate stress fixture. It registers 9,999 `消化器外科` stems and one
`消化器内科` stem with distinct paths, 60,000 derived representations from the
real embedded IPADIC provider, and four workers. The exact bench source and
manifest were copied to the detached `3f92be4` worktree and each engine
was built into its own release target. In five alternating process pairs,
the target is unreachable before the joint route and rank 0 afterward.
Final packed word offsets and a boxed segment array raise counted Engine
payload from 56,981,054 to 58,781,054 bytes, an extra 180 bytes per item;
the initial uncompressed joint prototype added 360 bytes per item. Sampled
registration RSS ranges move from 94,896–95,104 to 97,664–97,840 KiB.
Registration time ranges are 103.939–106.014 ms before and
106.134–107.912 ms after. Complete-query wall time ranges are
6.414–6.536 ms before and 6.529–7.782 ms after, while summed four-worker
scoring time ranges are 8.273–11.176 and 12.548–15.859 ms. These five
samples cannot separate the new scorer work from the target's Top-K trace
and publication cost. Repeating one medical stem is a stress case rather
than a representative file-name distribution, and RSS is a checkpoint
rather than an update peak.

Q07's third step connects the same ordered original word ranges to the
provider's `ReadingRomaji` and `ReadingMixedRomaji` key paths. A real IPADIC
regression now reaches `消化器内科` with `消化器nka`: the original `消化器`
and a bounded vowel-omission path through `naika` are matched within one
stem. The evidence identifies `ReadingRomaji` and highlights the original
stem. The reversed `内科消化器` and different `消化器外科` candidates remain
unmatched, and changing the target value removes its old match. A key branch
accepts at most two omitted vowels before query acceptance, and requires an
observed ASCII run of at least three letters. A necessary ASCII-subsequence
filter is used only when the original value is entirely Han, the registered
key is entirely ASCII letters, and input-side expansions introduce no ASCII
alternatives. An input-side ASCII alias regression proves that other query
graphs keep the full matcher.

The fixed `provider_quality` evaluator now has 16 candidates and 16 tasks.
The exact same evaluator source was built at `c837a92` and in this version.
Of 64 task rows, only the new `消化器nka` row changes: B, C, and D move
from unmatched to rank 0/Recall@20, while input-only A still misses. The
original 60 rows retain reachability, rank, and Recall@20. Of 40 route/group
summaries, only the three new key-group summaries change. This fixture does
not estimate realistic typo Recall or false-positive rates.

The final release CLI binary (SHA-256 `15d8a697921e573854c7e76b4ee0a762faf6b798358293b83d13ffe5626ea08e`)
was replayed through a real PTY with 100 noise files, immediate bracketed
paste of `消化器nka`, and `消化器内科.txt` as the tracked target. Both no-dictionary
and local compact-dictionary modes display the target at rank 0 in 3/3
samples, with `matched_reading_romaji` diagnostics and zero dropped trace
events. Input-to-target PTY byte ranges are 4.313–7.227 ms without a
dictionary and 3.539–3.840 ms with it. At first visibility, the latest
snapshot still has 32–69 and 37 reading tickets pending respectively; these
times do not represent final search or terminal-frame completion.

The same `mixed_corpus` source accepts either `消化器naika` (default) or
`消化器nka` as its second argument. Run
`cargo bench -p kasane-cli --bench mixed_corpus -- 10000 消化器nka` for the
new key-path stress case. The identical benchmark source was built in a
detached `c837a92` worktree and the current checkout with separate release
targets. Five alternating process pairs contain 9,999 `消化器外科` names and
one `消化器内科` target, six provider representations per item, and four
search workers. The key query is unmatched before and rank 0 afterward.
Counted Engine payload rises 58,781,054→60,461,054 B (+168 B/item).
Sampled registration RSS ranges are 97,600–97,888→99,664–99,744 KiB,
and registration times 106.191–113.135→108.738–111.108 ms. Complete-query
wall time ranges are 7.681–9.427→8.164–8.900 ms; summed worker scoring
time ranges are 14.069–16.865→16.610–17.690 ms. The older `消化器naika`
query still reaches rank 0 in both builds; wall ranges are
7.841–8.519→7.285–8.401 ms and worker scoring ranges
14.322–16.523→15.675–16.414 ms.

An intermediate unfiltered key-path binary and the final filtered/bounded
binary were also run in five alternating process pairs with the same bench
source and `消化器nka`. Both reach rank 0; summed worker scoring ranges
21.465–27.811→16.315–17.636 ms and wall ranges
8.035–11.634→7.912–9.621 ms. The comparison combines query-run admission,
the safe pure-key filter, and the vowel-omission bound, so it does not
attribute the change to any one condition. The near-identical pure-Han
medical noise names favor that filter. Five warm synthetic samples are
insufficient for general search p95/p99, first visible result, update-peak
memory, or population ranking claims.

Q08's first measured slice lets an in-term IME `n'` pass the CLI query parser
and the dictionary-free and mixed romaji converters. `kan'i` resolves to
`かんい`, whereas `kani` resolves to `かに`; a two-candidate engine fixture
shows distinct search results. Explicit quoted terms keep their contiguous
literal meaning. Mozc's carried `tch` rule also gives `tamitchi` the exact
`たみっち` path, alongside the existing `tamitti` and small-kana rules.

In compact-dictionary mode, each inserted long-vowel letter now costs 5
and carries `LongVowel` provenance; written IME spellings cost 0. A tiny
controlled dictionary maps `syokaki` and `syoukaki` to `消化器` at costs 5
and 0 respectively. A separate `びる`/`びーる` fixture confirms that `biru`
does not receive `ビール` as a dictionary-exact expansion. This preserves
distinct exact readings but does not forbid a lower-scored fuzzy match.

The same `provider_quality` source and local compact dictionary were run
before this slice (`/tmp/kasane-q07-keys-provider-quality-final.jsonl`) and
after the shared standalone route (`/tmp/kasane-q08-commit-quality.jsonl`). Both have 16 candidates,
16 tasks, four routes, 64 task rows, and 40 group summaries. All task
reachability, rank, and Recall@20 values, and all summary quality totals,
are identical. Seven task rows change only their reported match cost; the
standalone `syokakinaika` cost falls from 189 to 186, while its target rank
stays unchanged. A controlled engine fixture shows a dense `syokaki` reading
promoted from General to ReadingExact by the cost-5 route. The dictionary-free
converter accepts `tokyo` and `tōkyō` as paths to `とうきょう` at costs 10 and 0.
Optional spelling generation is preflight bounded for this route; the original
IME path remains available. This synthetic fixture does not measure realistic
short-input false positives, pending-`n` latency, ranking calibration, or
search p95/p99.

The first-slice release CLI binary, before the shared standalone route (SHA-256
`b50127449537b7880fbf36ff76a99cae8ef26ccd027277057f1baf1051ad85d7`)
was also replayed through a real PTY with 100 noise files and immediate
bracketed paste. `kan'i` displays `かんい.txt` at rank 0 in 3/3 samples,
with first target PTY bytes 0.858–3.697 ms after input. `kani` leaves
that target absent after final convergence in 3/3 samples. Each run reports
zero dropped trace events. The positive samples stop at first visibility,
so their times do not represent final search or terminal-frame completion.

Q08's pending-key slice connects the standard table's predictive traversal to
the dictionary-free route. A lone `n` and incomplete two-letter IME keys such
as `sh` emit at most 32 completed readings. `nn` and `n'` remain exact moraic-n
spellings, while an ordinary complete two-letter word such as `go` keeps only
its literal path. Predictions use the existing prefix cost of 12 and carry a
separate `Prediction` reason; even an exact candidate-reading alignment remains
in the General tier with Prefix quality.

An engine fixture searches `kan` over `かん` and `かに`: the exact `かん` reading
ranks first and `かに` remains a predicted result. Replacing the query with
`kani` advances the query revision, leaves only `かに`, promotes it to
ReadingExact, and removes the `Prediction` reason. A CLI search-loop event
replay checks the same `kan` to `kani` transition and rejects the old displayed
candidate. The fixed 16-candidate, 16-task, four-route provider probe
(`/tmp/kasane-q08-pending-provider-quality.jsonl`) has the same 64 task
outcomes and 40 summaries as the preceding Q08 baseline. These fixtures do not
measure broad one- and two-letter false-positive rates or real input latency.

The current release CLI binary (SHA-256
`621b3a4e6d850e2a278d0ef6cf924913c9a9c55ed97797eaa3936598d6eafbbe`)
was replayed through a real PTY with 100 noise files and immediate paste.
`kan` displayed `かに.txt` through `dictionary_prefix` in 3/3 samples; the
last input byte to target byte range was 1.061–5.323 ms. A separate resolved
`kani` run kept `かん.txt` absent after complete convergence in 3/3 samples,
with input-to-complete ranges of 7.029–13.686 ms. Normal and target trace drops
were zero in all six runs. These are three-sample PTY-byte observations from
separate processes, not terminal-frame latency percentiles or a live two-query
transition measurement.

The same Q08 slice adds a bounded kana-side long-mark route after exact romaji
conversion. Each route changes one or two consecutive long-vowel kana into
`ー`, emits at most 32 variants, and adds cost 2 per changed position. In the
engine contract, `biiru` ranks `ビール` as ReadingExact with a LongVowel
reason, while `biru` keeps `ビル` first and does not make `ビール` an
equivalent long-vowel path. `koohii` and `kouhii` both reach `こーひー` at
cost 4. Disabling `ReadingVariants` removes the route. These fixed fixtures
establish the intended ordering and bound; the cost and false-positive rate
have not yet been calibrated against a representative search corpus.

Q08's next mora slice uses the same kana-side budget for two explicit error
paths. It inserts an omitted `っ` before common k/s/t/p-row onsets, or contracts
an i-row kana followed by `や/ゆ/よ` to the corresponding small kana. Each
change costs 4, at most two changes of one kind are composed, and all kana-side
variants together consume at most 32 of the capacity left after spelling paths.
Mixed Han/kana strings are excluded from this post-conversion route. The exact
`gakkou`, `tamitti`, and `kya` IME paths remain unchanged.

The `provider_quality` corpus now contains 22 candidates and 22 tasks. Six new
tasks pair `gakou` with literal `gakou`, exact `がこう`, and corrected `学校`,
and pair `shiyou` with literal `shiyou`, exact `しよう`, and corrected `賞`.
The current build and commit `2009056` were run with this same evaluator and
compact dictionary. Across the original 64 route/task rows, status, matcher
reachability, rank, Recall@20, query interpretations, and term outcomes are
unchanged. All four routes order each triple as literal rank 0, exact kana rank
1, and corrected reading rank 2. `賞` moves from unmatched to matched for all
routes. `学校` moves from unmatched to rank 2 for the input-side route; the
candidate-reading routes already reached it by a wider subsequence and reduce
that term cost from 189 to 185. The comparison
artifacts are `/tmp/kasane-q08-mora-baseline-quality.jsonl` and
`/tmp/kasane-q08-mora-provider-quality.jsonl`. These controlled triples prove
exact English preservation only for two strings and do not estimate false
positives for ordinary names or the broader English-identifier population.

## Dictionary segmentation lattice

`crates/engine/benches/dictionary_segmentation.rs` compares disabled input-side
segmentation, the CLI's existing two-part mode, and the opt-in shared lattice.
The fixture deliberately omits whole-compound entries, includes a three-part
reading with a one-character middle key, a reversed-order negative, and a
short input guarded by the default seven-character threshold. It also reports
the compiled query graph for a dense dictionary whose completed split products
would number 133,184.

```sh
KASANE_SEGMENTATION_SAMPLES=100 \
  cargo bench -p kasane-engine --bench dictionary_segmentation
```

On the local release run of 2026-09-16, two-part segmentation reached one of
two positive tasks and the default lattice reached both. Neither matched the
reversed target, and neither expanded the short guarded input. The two-part
positive tasks compiled at p50 6.958 and 6.291 us; the lattice compiled at
9.209 and 9.834 us. The dense case retained 34 states and 344 edges rather
than materializing 133,184 products; the compatibility API stopped explicitly
at its 1,024-output bound. This is a tiny controlled dictionary. The CLI keeps
two-part mode until a real compact dictionary and broader false-positive corpus
justify changing the default.

## Incremental romaji prefix experiment

`crates/engine/benches/incremental_query.rs` replays `sh→shi`, `kan→kani`, an
unfinished dictionary word, a carried-sokuon spelling, and every prefix of a
long compound. Every row records synchronous submission, first target
visibility, and complete-Snapshot time. The final `kani` Snapshot must not
contain the candidate reached by the pending `kan` interpretation.

Run disabled and opt-in reuse in separate warmed processes so build time and
the other mode's cache do not enter a sample:

```sh
KASANE_INCREMENTAL_SAMPLES=200 KASANE_INCREMENTAL_MODES=disabled \
  cargo bench -p kasane-engine --bench incremental_query
KASANE_INCREMENTAL_SAMPLES=200 KASANE_INCREMENTAL_MODES=reuse \
  cargo bench -p kasane-engine --bench incremental_query
```

The opt-in cache stores at most eight confirmed prefixes, 64 output paths per
prefix, and 64 KiB of output text. Pending `n`, `sh`, and carried consonants are
recomputed. In the 2026-09-16 local release comparison, all targets remained
visible and every final forbidden-candidate check was false. Across 200 long
compound sequences the cache reported 156,400 reused bytes, 73,600 newly
confirmed bytes, 4,000 unstable bytes, no overflow, and at most 1,304 bytes of
retained payload. Timing did not improve consistently: warmed p50 submission
for final `kensaku`, `tamitti`, and `shoukakinaika` was 16.500/13.542/38.125 us
with reuse disabled and 18.792/14.750/43.042 us with reuse enabled. Some
intermediate prefixes improved, so the small synthetic result does not prove a
general slowdown, but it does not justify product activation. `RomajiTable`
therefore leaves this cache disabled by default. The benchmark does not measure
real compact-dictionary traversal, large-corpus candidate scoring, terminal
frame completion, or population false-positive rates.

## Short reading-prefix priority

`crates/engine-cli/benches/reading_priority.rs` compares the full-scan engine
with the indexed engine on short literal, kana, romaji-reading, homophone,
one-character, no-answer, mixed-script, consonant-abbreviation, and long
English hard-negative tasks. It uses the CLI's real
Lindera/IPADIC provider and asserts that every complete result list is identical
across samples and modes. Run each mode in a separate process:

```sh
KASANE_READING_PRIORITY_SAMPLES=100 \
KASANE_READING_PRIORITY_NOISE_PER_PREFIX=1200 \
KASANE_READING_PRIORITY_MODES=full \
  cargo bench -p kasane-cli --bench reading_priority
KASANE_READING_PRIORITY_SAMPLES=100 \
KASANE_READING_PRIORITY_NOISE_PER_PREFIX=1200 \
KASANE_READING_PRIORITY_MODES=indexed \
  cargo bench -p kasane-cli --bench reading_priority
```

The 2026-09-16 local release run used 2,410 candidates and provider
`lindera-6.0.0-ipadic-6.0.0-kana-romaji-fields-v7`. Times below are p50/p95
microseconds from query submission to the coordinator-recorded first Snapshot
containing the labelled target, followed by the complete Snapshot:

| task | full first | indexed first | full complete | indexed complete |
| --- | ---: | ---: | ---: | ---: |
| `ko` reading prefix | 854/872 | 126/246 | 881/891 | 1,053/1,291 |
| `こん` reading prefix | 878/915 | 27/39 | 955/964 | 948/1,056 |
| `kouen` homophones | 1,007/1,034 | 120/250 | 1,079/1,102 | 1,174/1,388 |
| exact English `go` | 878/896 | 28/49 | 955/964 | 950/1,054 |
| mixed `toukyouCT` | 1,044/1,070 | 128/267 | 1,099/1,165 | 1,257/1,495 |

Every required target retained Recall@10 of 1.0, and exact literal `go` stayed
at rank zero in every sample. `qx` remained empty. A one-letter `k` deliberately
does not promote reading prefixes; its target did not enter the final top 50 in
either mode. The `go` task labels only the exact English item as relevant, so
three Japanese reading results below it produce a 75% task-specific false-result
rate in both modes. This is an ambiguity measurement for that strict intent,
not a population false-positive estimate. The indexed path improves first-target
latency by publishing its selective priority group as soon as that group
finishes. It can increase complete time because the early Snapshot and index
work are additional; broad character and n-gram hints remain ahead of the full
scan but do not hold this publication barrier. The benchmark excludes terminal
rendering, filesystem discovery, and representation-enrichment delay.

### Consonant-abbreviation boundary (v3)

Version 3 adds real-provider `消化器内科 / shoukakinaika`, exact English
`pushbike`, and a hand-guaranteed ReadingRomaji hard negative `pushobike`.
The benchmark asserts that `shkakinaika` reaches the medical target with
`ConsonantAbbreviation` evidence. If the hard negative is returned for
`pushbike`, it must carry ordinary `Typo` evidence, while the exact English
stem remains rank zero. The hand-guaranteed reading is used because the actual
provider deliberately produces no reading for the invented kana name.

The 2026-09-17 release run used 2,413 candidates, 20 samples per process, and
three full/indexed pairs with reversed order. Ranges below span the three
processes and show p50 / p95 microseconds:

| task and measurement | full scan | indexed |
| --- | ---: | ---: |
| `shkakinaika`, first target | 1,519–1,534 / 1,539–1,571 | 317–337 / 614–966 |
| `shkakinaika`, complete | 1,578–1,583 / 1,587–1,662 | 1,798–1,868 / 1,928–1,962 |
| exact `pushbike`, first target | 1,518–1,535 / 1,545–1,564 | 97–110 / 117–136 |
| exact `pushbike`, complete | 1,570–1,574 / 1,614–1,648 | 1,647–1,658 / 1,666–1,677 |

All 60 abbreviation samples kept the target at rank zero with Recall@10 1.0
and no labelled false result. The consonant index placed that target in the
priority batch in all indexed samples. The exact English target also stayed at
rank zero in all 60 samples. Its one-vowel ReadingRomaji hard negative remained
the second result under both modes, so the task-specific false-result rate was
50%; changing the index did not change the complete result set. A unit contract
also verifies that this plain English query cannot put the hard negative in the
selective publication group through the consonant-signature route.

The indexed route trades later completion for earlier target publication in
this fixture. The data does not show a population false-positive rate and does
not include discovery, reading attachment, terminal rendering, or large-corpus
p99. The ordinary typo hard negative remains a ranking/relevance question
rather than evidence for widening consonant abbreviation.

## Curated alias priority and provenance

`crates/engine/benches/curated_alias.rs` compares full scan and indexed search
over explicit, item-scoped `Alias` representations. The fixed corpus covers an
old character form, a compatibility variant, okurigana variation, a medical
abbreviation, and an explicit synonym. It also contains same-name item,
positive/negative polarity, numeric, confidence-order, and no-answer guards.
No variant or synonym is generated automatically.

Run each mode in separate release processes and reverse their order between
pairs:

```sh
KASANE_CURATED_ALIAS_SAMPLES=20 \
KASANE_CURATED_ALIAS_NOISE=2000 \
KASANE_CURATED_ALIAS_MODES=full \
  cargo bench -p kasane-engine --bench curated_alias
KASANE_CURATED_ALIAS_SAMPLES=20 \
KASANE_CURATED_ALIAS_NOISE=2000 \
KASANE_CURATED_ALIAS_MODES=indexed \
  cargo bench -p kasane-engine --bench curated_alias
```

The 2026-09-17 comparison used 2,013 candidates, 20 samples per process, and
three full/indexed pairs with reversed order. Complete Top-10 result lists were
identical across all six processes for all 11 tasks. Every positive target was
rank zero, every indexed positive alias entered the priority batch, all item,
polarity, and numeric guards held, the higher-confidence duplicate alias ranked
first, and the no-answer query stayed empty.

Ranges below span the three processes and show p50 / p95 microseconds:

| task and measurement | full scan | indexed |
| --- | ---: | ---: |
| old form, first target | 936–969 / 986–1,259 | 26–31 / 33–48 |
| variant form, first target | 931–985 / 977–1,210 | 29–30 / 35–58 |
| okurigana, first target | 942–973 / 989–1,170 | 31–33 / 36–60 |
| specialist abbreviation, first target | 936–981 / 992–1,164 | 29–30 / 35–38 |
| explicit synonym, first target | 934–978 / 984–1,124 | 32–35 / 37–68 |
| numeric literal, first target | 48–49 / 51–91 | 153–160 / 176–187 |
| confidence order, first target | 50–51 / 53–56 | 149–152 / 153–175 |
| no answer, completion | 929–995 / 995–1,066 | 1,107–1,140 / 1,158–1,180 |

The alias index improves early publication for selective alias queries in this
fixture; it is not a universal latency improvement. Exact original/numeric work
can pay index overhead, and no-answer completion is slower because the complete
scan still runs. The benchmark starts after every original and alias is
registered and excludes alias acquisition, filesystem discovery, terminal
rendering, large-corpus memory, and population false-positive rates.

## Generated-reading reach and false-result control

`crates/engine/benches/generated_reading.rs` compares a baseline corpus with
the same corpus carrying fixed, model-labelled `GeneratedReadingRomaji`
representations. It does not run or time a pronunciation model. The tasks
measure one otherwise unreachable unknown name, a verified-reading guard, an
exact-original guard, and a deliberately wrong generated reading for a labelled
no-answer query.

Run each mode in separate release processes and reverse their order between
pairs:

```sh
KASANE_GENERATED_READING_SAMPLES=20 \
KASANE_GENERATED_READING_NOISE=2000 \
KASANE_GENERATED_READING_MODES=baseline \
  cargo bench -p kasane-engine --bench generated_reading --no-default-features
KASANE_GENERATED_READING_SAMPLES=20 \
KASANE_GENERATED_READING_NOISE=2000 \
KASANE_GENERATED_READING_MODES=generated \
  cargo bench -p kasane-engine --bench generated_reading --no-default-features
```

The 2026-09-17 run used 2,007 candidates, 20 samples per process, and three
baseline/generated pairs with reversed order. Outcomes were stable across all
three processes. Baseline never reached the unknown-name target; generated
mode placed it at rank zero in every sample, after the complete scan and never
through the priority batch. The verified reading and exact original remained
rank zero in both modes. Generated mode also returned one lower generated
decoy for each guard and returned the deliberately wrong generated candidate
for every labelled no-answer sample. Baseline kept that no-answer query empty.

Ranges below span the three processes and show p50 / p95 microseconds:

| task and measurement | baseline | generated |
| --- | ---: | ---: |
| unknown name, first target | absent | 766–847 / 811–1,181 |
| unknown name, completion | 771–786 / 798–901 | 965–1,055 / 1,026–1,528 |
| verified reading, first target | 132–136 / 161–197 | 142–151 / 154–464 |
| verified reading, completion | 1,128–1,140 / 1,162–1,314 | 1,128–1,205 / 1,191–1,950 |
| exact original, first target | 29–31 / 35–66 | 30–33 / 38–82 |
| exact original, completion | 1,007–1,028 / 1,027–1,183 | 1,006–1,066 / 1,036–1,959 |
| labelled no answer, completion | 789–798 / 815–939 | 786–856 / 823–1,518 |

This fixture demonstrates the tradeoff rather than supporting automatic
generation: one synthetic recall failure is rescued, while one synthetic
no-answer contract is broken. Registration rejects generated confidence above
50% and requires a monotonic provenance path, but neither check proves that the
pronunciation is correct. Model inference, model assets and licensing,
generation latency, real unknown-name judgements, and population error rates
remain outside this benchmark.

## Bounded ASCII identifier typos

`crates/engine/benches/identifier_typo.rs` compares disabled matching, the
CLI's conservative one-edit configuration, and the existing two-edit romaji
configuration when applied to an original ASCII identifier field. The fixture
contains exact spellings, all five supported ordinary edit types, short names,
numeric and symbolic protected terms, two-edit no-answer queries, and unrelated
ASCII noise.

Run modes in separate processes; alternate their order when collecting timing
ranges:

```sh
KASANE_IDENTIFIER_TYPO_SAMPLES=50 \
KASANE_IDENTIFIER_TYPO_NOISE=2000 \
KASANE_IDENTIFIER_TYPO_MODES=disabled \
  cargo bench -p kasane-engine --bench identifier_typo
KASANE_IDENTIFIER_TYPO_SAMPLES=50 \
KASANE_IDENTIFIER_TYPO_NOISE=2000 \
KASANE_IDENTIFIER_TYPO_MODES=conservative \
  cargo bench -p kasane-engine --bench identifier_typo
KASANE_IDENTIFIER_TYPO_SAMPLES=50 \
KASANE_IDENTIFIER_TYPO_NOISE=2000 \
KASANE_IDENTIFIER_TYPO_MODES=permissive \
  cargo bench -p kasane-engine --bench identifier_typo
```

The 2026-09-17 local release comparison used 2,029 candidates and five
separate runs per mode, reversing mode order on alternating runs. Every run had
the same quality outcome:

| mode | exact rank 0 | one-edit target visible | short/protected violations | no-answer queries with results |
| --- | ---: | ---: | ---: | ---: |
| disabled | 3/3 | 1/5 | 0/5 | 0/3 |
| conservative | 3/3 | 5/5 | 0/5 | 0/3 |
| permissive | 3/3 | 5/5 | 0/5 | 2/3 |

The disabled matcher already reaches a missing-input-character case through
its candidate-side subsequence alignment. Conservative matching additionally
recovers extra input, substitution, adjacent transposition, and duplicate
input. It requires the query and whole candidate value to contain only ASCII
letters, requires both to be at least seven letters, permits one edit with cost
at most five, and disables the romaji vowel-run operation. The CLI opts only
the `stem` field into this configuration. Its exact, short, numeric, and symbol
contracts are regression tested together with original highlighting and typo
steps.

Across the five runs, complete-Snapshot p50/p95 ranges in microseconds were:

| task | disabled | conservative | permissive |
| --- | ---: | ---: | ---: |
| exact `document` | 1,971–1,984 / 2,013–2,053 | 1,959–1,983 / 1,982–2,043 | 1,965–1,984 / 1,994–2,064 |
| substitution | 1,900–1,922 / 1,971–1,991 | 1,944–1,974 / 1,974–2,050 | 1,952–1,965 / 1,987–2,002 |
| two-edit no answer | 1,929–1,943 / 1,965–2,013 | 1,912–1,939 / 1,949–2,039 | 1,987–2,006 / 2,012–2,043 |

Exact and no-answer ranges overlap across modes; the corrected substitution
adds a small amount of work in this fixture. Before OSA allocation, length and
ASCII-letter-histogram lower bounds reject impossible pairs. An exhaustive
small-alphabet test checks that these bounds do not reject any alignment the
configured matcher accepts. These measurements cover a synthetic warm corpus,
one worker, and coordinator completion. They do not estimate population typo
intent, filesystem discovery, terminal rendering, or million-candidate p99.

## Multi-term AND aggregation

`crates/engine/benches/and_ranking.rs` compares the former sum-of-term-costs
rule with the default worst-term-tier rule and a fixed cost of 12 for each
additional field value used by an AND query. The fixed corpus covers a dense
same-value match, exact terms split across values, a cross-field-only match, a
quoted phrase, a duplicate term, and a labelled no-answer query.

```sh
KASANE_AND_RANKING_SAMPLES=20 \
KASANE_AND_RANKING_NOISE=2000 \
  cargo bench -p kasane-engine --bench and_ranking --no-default-features
```

The 2026-09-17 local run used 2,010 candidates and 20 samples per mode. Every
complete Top-10 list was stable within its mode. The dense `alpha beta`
candidate moved from rank 1 under the legacy rule to rank 0 under the new rule.
Exact `gamma` and `delta` stored in separate field values remained rank 0 and
changed from `GENERAL` cost 0 to `NORMALIZED_EXACT` cost 12. The cross-field-only
target remained visible at rank 0. The split quoted phrase stayed absent, the
duplicate-term target stayed rank 0, and the no-answer query stayed empty.

| task | legacy p50 / p95 us | worst-tier p50 / p95 us |
| --- | ---: | ---: |
| same-value density | 1,041 / 1,090 | 1,033 / 1,074 |
| cross-value exact | 1,097 / 1,191 | 1,091 / 1,132 |
| cross-field only | 1,145 / 1,199 | 1,139 / 1,178 |
| quoted phrase | 1,249 / 1,295 | 1,229 / 1,258 |
| duplicate term | 1,010 / 1,072 | 1,010 / 1,062 |
| no answer | 1,141 / 1,180 | 1,132 / 1,197 |

The latency ranges overlap on this single warm synthetic run, so they support
only that the added aggregation bookkeeping did not create a visible regression
in this fixture. The fixed switch cost is an explicit product rule rather than
an empirically optimal value. Real multi-term judgements, other field layouts,
filesystem discovery, rendering, and large-corpus p99 remain outside the run.

## Ranking ladder and duplicate paths

`crates/engine/benches/ranking_ladder.rs` fixes the single-term ranking contract
for `tamitti`. Its labelled candidates cover byte-exact and normalized English
stems, a dense Japanese IME match, verified candidate readings, a curated alias,
a word-boundary match, a prefix, a one-edit reading correction, and an accidental
long path subsequence. One candidate carries the same reading through two
providers to detect accidental path-count bonuses.

```sh
KASANE_RANKING_LADDER_SAMPLES=20 \
KASANE_RANKING_LADDER_NOISE=2000 \
  cargo bench -p kasane-engine --bench ranking_ladder --no-default-features
```

The 2026-09-17 local run used 2,010 candidates and 20 samples in each full and
indexed mode. Both modes produced the same stable Top-10 and score sequence:

| rank | candidate class | tier | cost |
| ---: | --- | ---: | ---: |
| 0 | original English stem | 0 | 0 |
| 1 | normalized English stem | 1 | 0 |
| 2 | dense Japanese IME reading | 2 | 0 |
| 3–4 | duplicate / single verified reading | 2 | 10 / 10 |
| 5 | curated alias | 3 | 0 |
| 6 | word-boundary match | 4 | 2 |
| 7 | prefix | 5 | 0 |
| 8 | one-edit correction | 6 | 5 |
| 9 | long path subsequence | 7 | 36 |

The duplicate and single verified-reading candidates had equal scores in every
sample, so adding an equivalent path did not boost the candidate. Full-scan
completion was p50/p95 1,905/2,491 us and indexed completion 1,274/1,387 us.
First observation of the exact English target was 137/354 us and 58/70 us,
respectively. These times are one warm synthetic process and do not establish
general latency. The important result is the fixed ordering and identical
complete result list; broader relevance judgements and field-specific costs
still require real search tasks.

## Reading-provider score sensitivity

`crates/engine-cli/benches/reading_score_sensitivity.rs` keeps Lindera/IPADIC,
the corpus, query, and ranking code fixed while changing only the candidate-side
reading confidence and origin costs. It compares the current uncalibrated
profile with a flat 100%-confidence/cost-zero control.

```sh
KASANE_READING_SCORE_SAMPLES=20 \
KASANE_READING_SCORE_NOISE=2000 \
  cargo bench -p kasane-cli --bench reading_score_sensitivity
```

The 2026-09-17 local run used 2,004 candidates and 20 samples per profile for
`naika`. The synthetic judgement labels the short whole-value candidate `内科`
as the target; `消化器内科`, `循環器内科`, and `呼吸器内科` exercise token-level
readings.

| profile | top-four costs | target rank | rank-zero rate | completion p50 / p95 us |
| --- | --- | ---: | ---: | ---: |
| current uncalibrated | 181, 232, 232, 232 | 0 | 10,000 bp | 1,180 / 1,222 |
| flat control | 0, 0, 0, 0 | 3 | 0 bp | 1,186 / 1,358 |

Flattening the scores changes the labelled target from first to fourth, so the
provider constants materially affect ranking. The overlapping timings do not
show a meaningful speed difference. This one constructed judgement cannot show
that the current 90/88% confidence or 180/230 origin costs are optimal or even
probabilistically calibrated. Production keeps them for compatibility and to
retain the existing whole-value preference. A real calibration requires linked
query, intended candidate, provider provenance, input method, and no-answer
judgements. Every score is now part of `ReadingScoreProfile` and the provider
version, preventing caches from silently mixing profiles.

## Virtual file fields and source boundaries

`crates/engine/benches/file_fields.rs` fixes the ranking contract for the CLI's
stem, basename (`name`), extension, parent, and path fields. It covers a stem
exact match, a recognized `tar.gz` compound extension, `HTTPServer` and
`http_config` source boundaries, and an intentional `src/module/report.txt`
path abbreviation.

```sh
KASANE_FILE_FIELDS_SAMPLES=20 \
KASANE_FILE_FIELDS_NOISE=2000 \
  cargo bench -p kasane-engine --bench file_fields --no-default-features
```

The 2026-09-17 local run used 2,005 candidates and 20 repetitions of all five
tasks in each mode. Full and indexed search returned identical tier, cost,
field, and quality observations:

| task | field | tier | cost | quality |
| --- | --- | ---: | ---: | --- |
| stem exact | stem | 0 | 0 | OriginalExact |
| compound extension | extension | 1 | 4 | NormalizedExact |
| acronym boundary | stem | 4 | 0 | Word |
| snake boundary | stem | 4 | 1 | Word |
| path abbreviation | path | 7 | 44 | Subsequence |

Across the 100 task executions per mode, completion p50/p95 was 1,088/1,206 us
for full scan and 1,068/1,231 us for indexed search. These overlapping numbers
are a correctness baseline, not evidence of a speed improvement. The CLI tests
also verify that both `gz` and the second `tar.gz` extension value project back
to the displayed path, while `.gitignore`, `report.`, and the empty component in
`odd..gz` do not become compound extensions. The fixed archive suffix list is
a product rule; it does not infer arbitrary dotted names or MIME types.

## Mixed alphanumeric protection boundary

`crates/engine/benches/mixed_protected.rs` compares the current single
contiguous mixed term with a deliberately naive whitespace/AND split. The
fixture asks whether `rpt2026` can reach `report2026`, then records the false
routes introduced by rewriting it as `rpt 2026`.

```sh
KASANE_MIXED_PROTECTED_SAMPLES=20 \
KASANE_MIXED_PROTECTED_NOISE=2000 \
  cargo bench -p kasane-engine --bench mixed_protected --no-default-features
```

The 2026-09-17 local run used 2,010 candidates and 20 samples per mode. The
strict mixed term returned no target. The naive split returned the intended
`report2026`, but also `2026report`, a candidate with `rpt` and `2026` in
different fields, and `report20260`. Full and indexed result lists agreed.
The existing `2mg/20mg`, `v1.2/v1.3`, and `C++/C` guards had zero violations.

| mode | strict completion p50 / p95 us | split completion p50 / p95 us |
| --- | ---: | ---: |
| full | 1,083 / 1,118 | 1,120 / 1,144 |
| indexed | 1,026 / 1,085 | 1,132 / 1,156 |

The timings are secondary to the semantic counterexamples and do not establish
a performance difference. Production therefore keeps a mixed digit/symbol term
contiguous. Supporting abbreviations such as `rpt2026` requires a dedicated
same-value ordered matcher that protects complete numeric and symbol spans; the
existing AND aggregation is not that matcher.

## Optional match-evidence rendering

The CLI can render existing `MatchEvidence` with
`KASANE_CLI_MATCH_DETAILS=1`. Unit fixtures cover candidate reading/Kana,
dictionary-exact expansion, consonant abbreviation, ordinary typo correction,
curated alias provider/confidence, and parent-field literal matching. The
default path does not format these details; alias and generated-reading
disclosures remain mandatory in both modes. This work changes presentation of
already-scored results and does not add a search benchmark or claim a latency
improvement.

## Bounded contextual ranking

`crates/engine/benches/context_ranking.rs` verifies the structural boundary of
the caller-provided `Item::rank_hint`. Candidate order is `Score`, descending
rank hint, then stable `ItemId`; therefore even `i64::MAX` cannot move a prefix
ahead of an exact match, and a hint cannot make a protected numeric mismatch
eligible. A zero hint preserves the existing score-and-ID baseline.

```sh
KASANE_CONTEXT_RANKING_SAMPLES=20 \
KASANE_CONTEXT_RANKING_NOISE=2000 \
  cargo bench -p kasane-engine --bench context_ranking --no-default-features
```

The 2026-09-17 local run used 2,007 candidates and 20 samples per task and
mode. The synthetic no-signal target remained at rank 2,000. Targets carrying
synthetic usage and directory-context hints ranked first only among otherwise
equal matches. An exact candidate with `i64::MIN` still preceded a prefix with
`i64::MAX`, and `20mg` remained unmatched for `2mg` despite the maximum hint.

| task | full p50 / p95 us | indexed p50 / p95 us | target rank |
| --- | ---: | ---: | ---: |
| no signal | 2,400 / 3,528 | 2,049 / 2,158 | 2,000 |
| synthetic usage | 1,866 / 1,983 | 1,963 / 2,106 | 0 |
| synthetic directory | 1,826 / 1,898 | 2,032 / 2,080 | 0 |
| exact-tier guard | 1,126 / 1,151 | 1,221 / 1,254 | 0 |
| numeric guard | 1,099 / 1,132 | 1,126 / 1,144 | 0 |

The tasks have different match counts, so the timings are reproducibility data,
not a performance comparison between context sources. The sample CLI supplies
no hints and does not collect or persist usage history. No learned reranker is
evaluated because the repository has no consented query-to-candidate relevance
judgements or user/session-safe train/evaluation split.

## Append-only query candidate priority

`crates/engine/benches/query_extension_priority.rs` compares a cold complete
scan with bounded reuse of candidate IDs that matched the immediately preceding
query. Reused candidates are rescored under the new query and only scheduled
early; the immutable corpus chunks are still scanned in full, with reused IDs
skipped on their second encounter. Backspace, replacement, changed match mode,
and changed dictionary generation do not reuse the prior set.

```sh
KASANE_QUERY_REUSE_SAMPLES=20 \
KASANE_QUERY_REUSE_NOISE=10000 \
  cargo bench -p kasane-engine --bench query_extension_priority \
  --no-default-features
```

The 2026-09-17 release run used 10,001 candidates, one worker, and the literal
sequence `needle` to `needlemark`. Every completed result was the same singleton
target. The enabled mode scheduled one previous match against a limit of 64.

| mode | reuse | first target p50 / p95 us | complete p50 / p95 us |
| --- | --- | ---: | ---: |
| full | off | 4,730 / 6,192 | 4,730 / 6,192 |
| full | on | 74 / 87 | 4,811 / 5,033 |
| indexed | off | 202 / 237 | 5,032 / 5,181 |
| indexed | on | 202 / 226 | 5,072 / 5,152 |

The full-scan first-target latency improved sharply in this deliberately
last-ID fixture while completion stayed in the same range. The existing index
already found the target early, so reuse added no visible benefit there. This
is a scheduling optimization, not a cached-score or candidate-exclusion rule;
pending IME and dictionary paths are recomputed for every query generation.

## Exact single-path alignment fast path

The fuzzy aligner now returns a whole-value exact result directly when the
compiled query graph has one path and every normalized candidate character is
identical. It checks the same DP-cell limit, cancellation token, interpretation
cost, reason, and kind before returning. Protected contiguous terms continue to
use the pre-existing contiguous scanner; multi-path, prefix, boundary,
subsequence, reading, typo, and joint routes continue through their existing
matchers.

An exhaustive unit fixture compares the fast matcher with the general dynamic
program for every `a`/`b` query and candidate through length four, plus Unicode
case and kana folding and the resource-limit result. The release-only probe can
be rerun with:

```sh
KASANE_EXACT_FAST_PATH_ITERATIONS=1000000 \
  cargo test -p kasane-engine --release --no-default-features \
  align::tests::exact_single_path_release_probe -- --ignored --exact --nocapture
```

The 2026-09-17 local run measured 1,000,000 exact `needlemark` alignments at
42 ns/call through the fast path and 339 ns/call through the retained general
DP reference, about 8.1 times apart in this microprobe. This excludes candidate
iteration, field selection, ranking, trace construction, publication, and UI,
so it is not an end-to-end speedup claim.

## AND-term scoring order

`QueryProgram` retains input-order terms for evidence and adds a bounded index
vector for scoring. Strict contiguous terms run first, then single-path terms,
then multi-path graphs; longer terms precede shorter terms within each class.
The scorer stops on the first definite mismatch. A non-cancellation resource
error is deferred until the other terms have ruled out a definite mismatch, so
reordering cannot turn a known non-match into a limitation.

The unit fixture compares reordered and input-order Score values for same-value,
split-field, partial, and absent AND matches, then verifies that evidence ranges
remain in the original query order. The release-only probe is:

```sh
KASANE_AND_ORDER_ITERATIONS=250000 \
  cargo test -p kasane-engine --release --no-default-features \
  rank::tests::and_scoring_order_release_probe -- --ignored --exact --nocapture
```

The 2026-09-17 probe used `common needlemark` against a candidate containing
only the common term. Reordered scoring took 17 ns/call and input-order scoring
1,420 ns/call across 250,000 iterations. The 83-times gap is an intentionally
easy rejection microcase and excludes candidate iteration, successful AND
matches, trace construction, publication, and UI. It demonstrates the avoided
work without predicting corpus-level latency.

## Overlapping field text views

`crates/engine/benches/field_views.rs` builds file-shaped candidates whose
stem, name, parent, simple/compound extensions, and path overlap. Before P17,
each value retained its own original `String` and normalized `PreparedChar`
array. The shared implementation prepares the values independently, then uses
an offset view only when characters, boundaries, and local source ranges equal
the independent result. View discovery is bounded to 1 MiB of searched backing
text and 16 occurrences per value; exhausting that optional optimization keeps
an independent value and cannot remove a match.

```sh
KASANE_FIELD_VIEW_SIZES=10000 KASANE_FIELD_VIEW_SAMPLES=5 \
KASANE_FIELD_VIEW_MODE=full \
  cargo bench -p kasane-engine --bench field_views
# Repeat with KASANE_FIELD_VIEW_MODE=indexed.
```

The 2026-09-17 Apple M3/macOS release comparison used commit `6a9d1ee` as the
detached-storage baseline and the P17 worktree as the shared-storage build.
For 10,000 candidates, all 60,000 values were backed by 10,000 distinct
storages and the exact last-ID stem remained first in every sample.

| Mode | Metric | Detached median | Shared median | Change |
| --- | --- | ---: | ---: | ---: |
| full | counted payload | 37,794,795 B | 19,354,795 B | -48.8% |
| full | process RSS checkpoint | 52,416 KiB | 34,576 KiB | -34.0% |
| full | ingest | 75,490 us | 84,811 us | +12.3% |
| full | exact search | 4,811 us | 5,111 us | +6.2% |
| indexed | counted payload | 49,000,997 B | 30,560,997 B | -37.6% |
| indexed | process RSS checkpoint | 83,968 KiB | 65,792 KiB | -21.6% |
| indexed | ingest | 106,437 us | 114,703 us | +7.8% |
| indexed | exact search | 5,317 us | 5,587 us | +5.1% |

At 100,000 candidates, one separate-process sample reduced counted payload
from 377,367,323 to 192,967,323 B in full mode and from 488,363,901 to
303,963,901 B in indexed mode. RSS checkpoints fell from 450,304 to 258,608
KiB and from 772,080 to 577,712 KiB. Full/indexed ingest changed from
782,605/1,135,182 us to 897,385/1,215,672 us. Exact search was
65,700/64,659 us before and 63,383/65,482 us after; a single sample does not
establish a search-speed change. Index keys/postings still copy their own
payload and remain part of I04/I05 rather than this field-view optimization.

## Search workers under concurrent reading updates

`scripts/bench_worker_contention.py` runs the real Lindera/IPADIC reading
provider while repeatedly completing `konkai` searches. Each search-worker
count runs in a separate process; mode order rotates and reverses between
samples. The underlying `reading_pool` benchmark accepts a fourth positional
search-worker count and reports it in every JSON sample.

```sh
cargo bench -p kasane-cli --bench reading_pool --no-run
python3 scripts/bench_worker_contention.py \
  --samples 3 --noise-files 9000 --search-workers 2,4,6,8
python3 scripts/bench_worker_contention.py \
  --samples 3 --noise-files 9000 --search-workers 2,4,6,8 --cancel
```

The 2026-09-17 Apple M3/macOS run had eight logical and eight physical CPUs,
one reading worker, 9,001 registered files, and 90 completed query observations
per search-worker count. Two search workers had the lowest complete-query tail,
the earliest reading-completion range, and the smallest counted engine payload.

| Search workers | Query p50 / p95 / p99 us | First correct range us | Reading p95 range us | RSS range KiB |
| ---: | ---: | ---: | ---: | ---: |
| 2 | 10,037 / 10,705 / 11,095 | 646,733–665,372 | 80,635–81,143 | 197,120–197,584 |
| 4 | 9,980 / 11,050 / 11,593 | 673,775–684,004 | 86,414–86,928 | 196,800–197,792 |
| 6 | 10,139 / 11,259 / 11,820 | 671,656–683,079 | 85,060–86,611 | 196,752–197,792 |
| 8 | 10,099 / 11,355 / 11,727 | 675,411–688,237 | 85,297–91,881 | 198,064–198,160 |

Cancellation stopped 1,033 unstarted reading jobs in every sample. Two search
workers again had the lowest p95/p99 query latency, while queue drain stayed
below 1.2 ms for every mode.

| Search workers | Cancel query p50 / p95 / p99 us | Drain range us | Counted payload B |
| ---: | ---: | ---: | ---: |
| 2 | 10,013 / 10,652 / 10,993 | 985–1,011 | 122,160,888 |
| 4 | 10,139 / 11,177 / 11,411 | 936–1,042 | 122,166,296 |
| 6 | 10,006 / 11,416 / 12,268 | 969–1,160 | 122,171,704 |
| 8 | 10,122 / 11,150 / 12,284 | 973–1,056 | 122,177,112 |

A smaller 901-file comparison with five samples showed all two-through-eight
worker modes close: eight workers had the lowest p95 (1,791 us), two workers
had the lowest p99 (1,924 us), and four workers had the lowest median
(1,255 us). One worker was slower at 1,563/2,037/2,451 us. This prevents the
large-corpus result from being read as a universal engine optimum. The sample
CLI caps only its search pool at two so discovery, one reading worker, and UI
work retain CPU time. `EngineConfig::default()` continues to use available
parallelism for library callers, who can set `worker_count` explicitly.

## Mutable posting layout comparison

I04 compared the current `BTreeSet<u32>` posting with two drop-in layouts on
the same 100,000-candidate indexed runtime workload. The direct layout kept
every posting as one sorted `Vec<u32>`. The hybrid layout kept up to 32 slots
in a sorted vector and promoted larger postings to a `BTreeSet`. All modes
used the same 32-bit candidate slots and produced the same complete results.

| Layout | Ingest p50 / p95 us | Update 256 p50 / p95 us | Atomic replace p50 / p95 us | Complete search p50 / p95 us |
| --- | ---: | ---: | ---: | ---: |
| BTreeSet | 563,577 / 587,630 | 2,668 / 2,724 | 125,999 / 127,181 | 105,162 / 109,453 |
| sorted Vec | 495,681 / 521,347 | 49,953 / 51,435 | 4,858,817 / 4,919,532 | 106,649 / 116,968 |
| 32-slot hybrid | 554,760 / 584,099 | 2,710 / 2,781 | 122,104 / 124,526 | 107,514 / 109,666 |

The direct vector reduced the first after-ingest RSS checkpoint from 381,456
to 369,120 KiB, but shifting common-character postings made ordinary updates
about 19 times slower and full replacement about 39 times slower. The hybrid
kept update time near the baseline but its first RSS checkpoint was 381,792
KiB and it did not reduce the engine's counted payload. Neither layout was
adopted. A compressed immutable base needs a separate mutable delta and rebuild
policy; it is not a drop-in replacement for the live posting container.

I05 also compared retaining a candidate slot and diffing every old/new posting
set against the existing remove-and-insert update. It left memory unchanged.
Atomic replacement improved from 125,999 to 120,846 us at the median, while a
provider switch regressed from 656 to 772 us and reading deletion from 55 to
69 us. Search and ingest did not improve. Rebuilding all key sets merely to
discover that original fields were unchanged loses the intended benefit, so
this version was not adopted. A future split must carry an explicit
original-versus-derived mutation kind from Store rather than infer it inside
the index.

## Scoring core and coordinator (2026-12-25)

Profiling the full scan showed two costs of similar size: the fuzzy DP visited
every active cell for every candidate character, and the single coordinator
thread did several `BTreeMap` operations keyed by `ItemId` for each evaluated
item, so four workers were scoring only about 64% of the time. The DP now skips
characters that are on no query edge and keeps gap costs without the
per-character extension; a character mask rejects texts that hold no complete
query path; field values that cannot beat the current best are not aligned.
Results are recorded by item revision in a hash table with a bounded ordered
set of the best matches, and workers claim chunks from a shared cursor.

`runtime`, `f7e1d6d` against this change, five samples, median, x86-64 Linux
container with 4 cores:

| Items | Mode | Complete before / after us | Replaced query before / after us |
| ---: | --- | ---: | ---: |
| 10,000 | full scan | 22,070 / 3,884 | 8,210 / 2,355 |
| 10,000 | indexed | 26,385 / 5,674 | 9,241 / 2,571 |
| 100,000 | full scan | 183,392 / 26,531 | 90,683 / 15,998 |
| 100,000 | indexed | 217,711 / 33,531 | 90,560 / 16,442 |

100,000 real file paths (name, stem and path fields, `RomanKanaExpander`,
Top-200), nine queries, median of the summed completion times of five rounds on
an Apple M3:

| Workers | Before ms | After ms |
| ---: | ---: | ---: |
| 1 | 2,148 | 369 |
| 8 | 1,119–1,132 | 96–100 |

Both builds returned the same results there. Separately, complete rankings with
scores, evidence, highlights and limitations were compared for 157 queries over
generated Japanese and ASCII items under five profiles (typo correction, `Sum`
aggregation with other alignment costs, a small DP limit, updates and deletions
during a search) and five seeds, without a difference.

One-line change to `align.rs`, rebuild of this benchmark on the same container:
41.8 s with the release profile, 0.9 s with `fast`.
