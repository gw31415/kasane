#!/usr/bin/env python3
"""Run the P04 reading-pool prototype in separate processes and rotate mode order."""

import argparse
import glob
import hashlib
import json
import os
import platform
import subprocess
from pathlib import Path

SCHEMA = "kasane.reading-pool-comparison.v1"


def binary_path(value):
    if value:
        return Path(value).resolve()
    candidates = [
        path for path in glob.glob("target/release/deps/reading_pool-*")
        if Path(path).is_file() and os.access(path, os.X_OK)
    ]
    if not candidates:
        raise SystemExit("build the benchmark with cargo bench -p kasane-cli --bench reading_pool --no-run")
    return Path(max(candidates, key=lambda path: Path(path).stat().st_mtime)).resolve()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary")
    parser.add_argument("--noise-files", type=int, default=900)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--cancel", action="store_true")
    args = parser.parse_args()
    if args.samples < 1 or args.noise_files < 1:
        parser.error("samples and noise files must be positive")
    binary = binary_path(args.binary)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    print(json.dumps({
        "schema": SCHEMA, "type": "config", "binary": str(binary),
        "binary_sha256": digest, "noise_files": args.noise_files,
        "samples_per_mode": args.samples, "cancel": args.cancel,
        "system": platform.system(), "machine": platform.machine(),
        "mode_order": "rotated and alternately reversed",
        "measurement": "separate process, 20 ms sampled RSS, engine snapshot not PTY",
    }), flush=True)
    collected = {worker: [] for worker in (1, 2, 3)}
    for sample in range(args.samples):
        order = [1, 2, 3]
        order = order[sample % 3:] + order[:sample % 3]
        if sample % 2:
            order.reverse()
        for workers in order:
            command = [str(binary), str(workers), str(args.noise_files)]
            if args.cancel:
                command.append("cancel")
            completed = subprocess.run(
                command, capture_output=True, text=True, check=True, timeout=60
            )
            rows = [json.loads(line) for line in completed.stdout.splitlines() if line.strip()]
            if len(rows) != 1 or rows[0].get("schema") != "kasane.reading-pool.v1":
                raise RuntimeError(f"unexpected benchmark output for {workers} workers")
            row = rows[0]
            if sum(row["outcomes"].values()) != args.noise_files + 1:
                raise RuntimeError("the benchmark lost a ticket outcome")
            if not args.cancel and not row["target_visible"]:
                raise RuntimeError("the benchmark lost the correct result")
            collected[workers].append(row)
            print(json.dumps({
                "schema": SCHEMA, "type": "sample", "sample": sample,
                "mode_order": order, **row,
            }, ensure_ascii=False), flush=True)
    for workers, rows in collected.items():
        def range_of(key):
            values = [row[key] for row in rows if row[key] is not None]
            return [min(values), max(values)] if values else None
        print(json.dumps({
            "schema": SCHEMA, "type": "summary", "workers": workers,
            "samples": len(rows),
            "first_correct_snapshot_us_range": range_of("first_correct_snapshot_us"),
            "reading_completion_p95_us_range": range_of("reading_completion_p95_us"),
            "query_complete_p95_us_range": range_of("query_complete_p95_us"),
            "query_complete_p99_us_range": range_of("query_complete_p99_us"),
            "admission_p95_us_range": range_of("admission_p95_us"),
            "drain_us_range": range_of("drain_us"),
            "rss_sampled_peak_kib_range": range_of("rss_sampled_peak_kib"),
            "cancelled_count_range": [
                min(row["outcomes"].get("cancelled", 0) for row in rows),
                max(row["outcomes"].get("cancelled", 0) for row in rows),
            ],
        }, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
