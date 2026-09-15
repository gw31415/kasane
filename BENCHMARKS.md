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
