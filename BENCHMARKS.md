# Performance baseline

Measured on 2026-09-14 with an 8-core Apple M3, macOS/aarch64, Rust 1.98.1,
the release profile (`lto = "thin"`, one codegen unit), and the engine's default
eight workers.

The fixture has one title and three keyword values per item. Titles resemble
`project-00001-検索-document.md`; the two-term literal query is `project md`;
Top-K is 50. Timings exclude compilation and engine construction. Ingestion
includes Item construction, normalization, revisioning, and Store publication.
The dictionary feature is linked but this run explicitly uses `LiteralOnly`.

The table reports the median of five consecutive runs after one warm-up. The
10,000-item case uses Top-50 and the 100,000-item case uses Top-100, matching
the plan's two initial targets.

| Items | Top-K | Ingestion | First result | Complete evaluation |
|---:|---:|---:|---:|---:|
| 10,000 | 50 | 33.454 ms | 2.733 ms | 7.772 ms |
| 100,000 | 100 | 329.697 ms | 16.172 ms | 92.602 ms |

Run the same workload with:

~~~sh
mise exec -- cargo bench -p kasane-engine --bench runtime
KASANE_BENCH_ITEMS=100000 mise exec -- cargo bench -p kasane-engine --bench runtime
KASANE_BENCH_ITEMS=100000 KASANE_BENCH_TOP_K=50 mise exec -- cargo bench -p kasane-engine --bench runtime
~~~

Both workloads are within the plan's initial targets. A macOS sampling profile
identified progress-event backpressure and repeated Store lookups during
Snapshot publication as the dominant costs. The measured implementation shares
one immutable item slice per event batch, uses 256-item progress batches, and
collects ranking, coverage, matches, and limitations in one cache traversal.
The Aligner also visits only reachable DP cells and reuses its row storage.

These short runs are a reproducible development baseline, not a statistically
stable benchmark suite. The five 100,000-item completion samples ranged from
90.028 ms to 96.395 ms; first-result latency ranged from 15.064 ms to 24.037 ms.
