#!/usr/bin/env python3
"""Compare the real CLI reading provider with and without the bounded stem cache."""

import argparse
import glob
import hashlib
import json
import os
import platform
import subprocess
from pathlib import Path

SCHEMA = "kasane.provider-cache-comparison.v1"


def latest_binary(value):
    if value:
        return Path(value).resolve()
    candidates = [
        path for path in glob.glob("target/release/deps/provider_cache-*")
        if Path(path).is_file() and os.access(path, os.X_OK)
    ]
    if not candidates:
        raise SystemExit("build with cargo bench -p kasane-cli --bench provider_cache --no-run")
    return Path(max(candidates, key=lambda path: Path(path).stat().st_mtime)).resolve()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary")
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--workload", choices=("repeat", "unique"), default="repeat")
    args = parser.parse_args()
    if args.samples < 1:
        parser.error("samples must be positive")
    binary = latest_binary(args.binary)
    print(json.dumps({
        "schema": SCHEMA, "type": "config", "binary": str(binary),
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "samples_per_mode": args.samples, "workload": args.workload,
        "system": platform.system(),
        "machine": platform.machine(), "mode_order": "on/off alternated",
        "measurement": "separate process, real provider, sampled RSS not peak",
    }), flush=True)
    collected = {"off": [], "on": []}
    for sample in range(args.samples):
        order = ("off", "on") if sample % 2 == 0 else ("on", "off")
        rows = {}
        for mode in order:
            completed = subprocess.run(
                [str(binary), mode, args.workload], capture_output=True, text=True,
                check=True, timeout=30
            )
            output = [json.loads(line) for line in completed.stdout.splitlines() if line.strip()]
            if len(output) != 1 or output[0].get("schema") != "kasane.provider-cache.v1":
                raise RuntimeError(f"unexpected benchmark output for mode {mode}")
            rows[mode] = output[0]
            collected[mode].append(output[0])
            print(json.dumps({
                "schema": SCHEMA, "type": "sample", "sample": sample,
                "mode_order": order, **output[0],
            }, ensure_ascii=False), flush=True)
        if rows["off"]["output_checksum"] != rows["on"]["output_checksum"]:
            raise RuntimeError("the cache changed reading or origin output")
        expected_hits = 900 if args.workload == "repeat" else 0
        expected_misses = 100 if args.workload == "repeat" else 900
        if (rows["on"]["hits_after_warm"] != expected_hits
                or rows["on"]["misses_after_warm"] != expected_misses):
            raise RuntimeError("the cache did not serve the expected repeated stems")
    for mode, rows in collected.items():
        def span(key):
            values = [row[key] for row in rows if row[key] is not None]
            return [min(values), max(values)] if values else None
        print(json.dumps({
            "schema": SCHEMA, "type": "summary", "mode": mode,
            "samples": len(rows),
            "cold_call_p95_ns_range": span("cold_call_p95_ns"),
            "warm_call_p95_ns_range": span("warm_call_p95_ns"),
            "cold_total_us_range": span("cold_total_us"),
            "warm_total_us_range": span("warm_total_us"),
            "workload": args.workload,
            "rss_after_warm_kib_range": span("rss_after_warm_kib"),
            "cache_retained_payload_bytes_lower_bound_range":
                span("cache_retained_payload_bytes_lower_bound"),
        }, ensure_ascii=False), flush=True)


if __name__ == "__main__":
    main()
