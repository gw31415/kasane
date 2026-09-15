#!/usr/bin/env python3
"""Compare the CLI's actual full-directory and bounded walk on one synthetic tree."""

import argparse
import glob
import hashlib
import json
import os
import platform
import subprocess
import tempfile
from pathlib import Path

SCHEMA = "kasane.walk-schedule-comparison.v1"


def latest_binary(value):
    if value:
        return Path(value).resolve()
    candidates = [
        path for path in glob.glob("target/release/deps/walk_schedule-*")
        if Path(path).is_file() and os.access(path, os.X_OK)
    ]
    if not candidates:
        raise SystemExit("build with cargo bench -p kasane-cli --bench walk_schedule --no-run")
    return Path(max(candidates, key=lambda path: Path(path).stat().st_mtime)).resolve()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary")
    parser.add_argument("--large-files", type=int, default=8_000)
    parser.add_argument("--samples", type=int, default=3)
    parser.add_argument("--stop-after", type=int, default=0)
    args = parser.parse_args()
    if args.large_files < 1 or args.samples < 1 or args.stop_after < 0:
        parser.error("large-files and samples must be positive; stop-after nonnegative")
    if args.stop_after > args.large_files + 3:
        parser.error("stop-after must not exceed the fixture file count")
    binary = latest_binary(args.binary)
    with tempfile.TemporaryDirectory(prefix="kasane-walk-schedule-") as temporary:
        root = Path(temporary)
        large = root / "large"
        large.mkdir()
        for index in range(args.large_files):
            (large / f"item-{index:07}.txt").touch()
        sibling = root / "sibling-a"
        sibling.mkdir()
        (sibling / "desired.txt").touch()
        deep = root / "sibling-b" / "deep"
        deep.mkdir(parents=True)
        (deep / "leaf.txt").touch()
        (root / "root.txt").touch()
        expected = args.stop_after or args.large_files + 3
        print(json.dumps({
            "schema": SCHEMA, "type": "config", "binary": str(binary),
            "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
            "large_files": args.large_files, "samples_per_mode": args.samples,
            "stop_after": args.stop_after, "system": platform.system(),
            "machine": platform.machine(), "mode_order": "alternated",
            "fixture": "same filesystem tree for every process",
            "read_dir_order": "observed per sample, never assumed",
        }), flush=True)
        collected = {"full": [], "round-robin": []}
        for sample in range(args.samples):
            order = ("full", "round-robin") if sample % 2 == 0 else ("round-robin", "full")
            for mode in order:
                completed = subprocess.run(
                    [str(binary), str(root), mode, str(args.stop_after)],
                    capture_output=True, text=True, check=True, timeout=60
                )
                output = [json.loads(line) for line in completed.stdout.splitlines() if line.strip()]
                if len(output) != 1 or output[0].get("schema") != "kasane.walk-schedule.v1":
                    raise RuntimeError(f"unexpected benchmark output for mode {mode}")
                row = output[0]
                if row["visited_files"] != expected or row["skipped_unreadable"] != 0:
                    raise RuntimeError("the walker missed or rejected a synthetic file")
                if row["peak_open_directories"] > (1 if mode == "full" else 16):
                    raise RuntimeError("the walker exceeded its open-directory cap")
                collected[mode].append(row)
                print(json.dumps({
                    "schema": SCHEMA, "type": "sample", "sample": sample,
                    "mode_order": order, **row,
                }, ensure_ascii=False), flush=True)
        for mode, rows in collected.items():
            def span(key):
                values = [row[key] for row in rows if row[key] is not None]
                return [min(values), max(values)] if values else None
            print(json.dumps({
                "schema": SCHEMA, "type": "summary", "mode": mode,
                "samples": len(rows),
                "root_orders_observed": [list(order) for order in sorted({
                    tuple(row["root_order"]) for row in rows
                })],
                "first_sibling_registration_us_range":
                    span("first_sibling_registration_us"),
                "enumerate_elapsed_us_range": span("enumerate_elapsed_us"),
                "visit_elapsed_us_range": span("visit_elapsed_us"),
                "walk_return_us_range": span("walk_return_us"),
                "stop_response_us_range": span("stop_response_us"),
                "peak_open_directories_range": span("peak_open_directories"),
                "registration_batch_p95_us_range": span("registration_batch_p95_us"),
            }, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
