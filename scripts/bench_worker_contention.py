#!/usr/bin/env python3
"""Compare search-worker counts while one real Lindera worker updates results."""

import argparse
import glob
import hashlib
import json
import os
import platform
import statistics
import subprocess
from pathlib import Path

SCHEMA = "kasane.worker-contention.v1"


def binary_path(value):
    if value:
        return Path(value).resolve()
    candidates = [
        path for path in glob.glob("target/release/deps/reading_pool-*")
        if Path(path).is_file() and os.access(path, os.X_OK)
    ]
    if not candidates:
        raise SystemExit(
            "build with cargo bench -p kasane-cli --bench reading_pool --no-run"
        )
    return Path(max(candidates, key=lambda path: Path(path).stat().st_mtime)).resolve()


def percentile(values, percentile):
    ordered = sorted(values)
    if not ordered:
        return None
    index = min(len(ordered) - 1, (len(ordered) * percentile) // 100)
    return ordered[index]


def parse_counts(value):
    counts = []
    for part in value.split(","):
        count = int(part)
        if count < 1 or count in counts:
            raise argparse.ArgumentTypeError("worker counts must be unique positive integers")
        counts.append(count)
    return counts


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary")
    parser.add_argument("--search-workers", type=parse_counts, default=parse_counts("1,2,4,6,8"))
    parser.add_argument("--reading-workers", type=int, default=1)
    parser.add_argument("--noise-files", type=int, default=900)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--cancel", action="store_true")
    args = parser.parse_args()
    if args.samples < 1 or args.noise_files < 1 or not 1 <= args.reading_workers <= 3:
        parser.error("samples/noise must be positive and reading workers must be 1..=3")

    binary = binary_path(args.binary)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    print(json.dumps({
        "schema": SCHEMA,
        "type": "config",
        "binary": str(binary),
        "binary_sha256": digest,
        "search_workers": args.search_workers,
        "reading_workers": args.reading_workers,
        "noise_files": args.noise_files,
        "samples_per_mode": args.samples,
        "cancel": args.cancel,
        "system": platform.system(),
        "machine": platform.machine(),
        "logical_cpus": os.cpu_count(),
        "measurement": "separate process, real Lindera, engine snapshot not PTY",
    }), flush=True)

    collected = {workers: [] for workers in args.search_workers}
    for sample in range(args.samples):
        order = args.search_workers[sample % len(args.search_workers):]
        order += args.search_workers[:sample % len(args.search_workers)]
        if sample % 2:
            order.reverse()
        for search_workers in order:
            command = [
                str(binary),
                str(args.reading_workers),
                str(args.noise_files),
                "cancel" if args.cancel else "complete",
                str(search_workers),
            ]
            completed = subprocess.run(
                command, capture_output=True, text=True, check=True, timeout=60
            )
            rows = [json.loads(line) for line in completed.stdout.splitlines() if line.strip()]
            if len(rows) != 1 or rows[0].get("schema") != "kasane.reading-pool.v1":
                raise RuntimeError(f"unexpected output for {search_workers} search workers")
            row = rows[0]
            if row["search_workers"] != search_workers:
                raise RuntimeError("benchmark did not apply requested search-worker count")
            if sum(row["outcomes"].values()) != args.noise_files + 1:
                raise RuntimeError("benchmark lost a ticket outcome")
            if not args.cancel and not row["target_visible"]:
                raise RuntimeError("benchmark lost the correct result")
            collected[search_workers].append(row)
            print(json.dumps({
                "schema": SCHEMA,
                "type": "sample",
                "sample": sample,
                "mode_order": order,
                **row,
            }, ensure_ascii=False), flush=True)

    for workers, rows in collected.items():
        query_us = [value for row in rows for value in row["query_complete_us"]]

        def values(key):
            return [row[key] for row in rows if row[key] is not None]

        def value_range(key):
            observed = values(key)
            return [min(observed), max(observed)] if observed else None

        print(json.dumps({
            "schema": SCHEMA,
            "type": "summary",
            "search_workers": workers,
            "samples": len(rows),
            "query_observations": len(query_us),
            "query_complete_p50_us": int(statistics.median(query_us)),
            "query_complete_p95_us": percentile(query_us, 95),
            "query_complete_p99_us": percentile(query_us, 99),
            "first_correct_snapshot_us_range": value_range("first_correct_snapshot_us"),
            "originals_ready_us_range": value_range("originals_ready_us"),
            "reading_completion_p95_us_range": value_range("reading_completion_p95_us"),
            "drain_us_range": value_range("drain_us"),
            "rss_sampled_peak_kib_range": value_range("rss_sampled_peak_kib"),
            "engine_counted_payload_bytes_range": value_range("engine_counted_payload_bytes"),
            "cancelled_count_range": [
                min(row["outcomes"].get("cancelled", 0) for row in rows),
                max(row["outcomes"].get("cancelled", 0) for row in rows),
            ],
        }, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
