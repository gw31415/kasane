#!/usr/bin/env python3
"""Replay a query through a real PTY and time the target's terminal output."""

import argparse
import errno
import hashlib
import json
import os
import platform
import pty
import re
import select
import sys
import tempfile
import time
from pathlib import Path


SCHEMA = "kasane.cli-pty-benchmark.v1"
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")


def percentile(sorted_values, percent):
    rank = (percent * len(sorted_values) + 99) // 100
    return sorted_values[max(0, min(rank - 1, len(sorted_values) - 1))]


def file_sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        while chunk := source.read(1024 * 1024):
            digest.update(chunk)
    return digest.hexdigest()


def physical_memory_bytes():
    try:
        return os.sysconf("SC_PHYS_PAGES") * os.sysconf("SC_PAGE_SIZE")
    except (AttributeError, ValueError, OSError):
        return None


def summarize_phase_trace(path):
    records = [json.loads(line) for line in path.read_text().splitlines()]
    header = records[0]
    events = [record for record in records[1:] if record.get("type") == "event"]
    inputs = [event for event in events if event["phase"] == "input"]
    final_generation = max((event["generation"] for event in inputs), default=None)
    phase_totals = {}
    final_phase_totals = {}
    global_phase_totals = {}
    for event in events:
        phase = event["phase"]
        phase_totals[phase] = phase_totals.get(phase, 0) + event["duration_us"]
        if event["generation"] == final_generation:
            final_phase_totals[phase] = final_phase_totals.get(phase, 0) + event["duration_us"]
        if event["generation"] == 0:
            global_phase_totals[phase] = global_phase_totals.get(phase, 0) + event["duration_us"]
    final_events = [event for event in events if event["generation"] == final_generation]
    snapshot_counts = {}
    for phase in ("snapshot_known", "snapshot_evaluated", "snapshot_matched", "reading_pending"):
        matching = [event for event in final_events if event["phase"] == phase]
        if matching:
            snapshot_counts[phase] = max(matching, key=lambda event: event["at_us"])["count"]
    last_input_at = max(
        (event["at_us"] for event in inputs if event["generation"] == final_generation),
        default=None,
    )
    repaint_at = min(
        (
            event["at_us"] for event in events
            if event["phase"] == "repaint_print"
            and event["count"] > 0
            and event["generation"] == final_generation
            and last_input_at is not None
            and event["at_us"] >= last_input_at
        ),
        default=None,
    )
    return {
        "cli_trace_events": header["events"],
        "cli_trace_dropped": header["dropped"],
        "cli_final_generation": final_generation,
        "cli_input_to_repaint_api_us": repaint_at - last_input_at if repaint_at is not None else None,
        "cli_phase_total_us": phase_totals,
        "cli_final_generation_phase_total_us": final_phase_totals,
        "cli_global_phase_total_us": global_phase_totals,
        "cli_final_snapshot_counts": snapshot_counts,
    }


def read_available(master, timeout):
    readable, _, _ = select.select([master], [], [], timeout)
    if not readable:
        return b""
    try:
        return os.read(master, 65536)
    except OSError as error:
        if error.errno == errno.EIO:
            return b""
        raise


def visible_text(data):
    return ANSI.sub("", data.decode("utf-8", errors="replace"))


def wait_for(master, deadline, accepts, label):
    captured = bytearray()
    while time.monotonic() < deadline:
        chunk = read_available(master, min(0.05, max(0.0, deadline - time.monotonic())))
        if chunk:
            captured.extend(chunk)
            if accepts(visible_text(captured)):
                return bytes(captured)
    raise TimeoutError(f"timed out waiting for {label}; last PTY output: {visible_text(captured)[-500:]!r}")


def one_sample(binary, root, query, target, dictionary, timeout, sample, key_delay, input_mode, start_mode, cli_trace):
    command = [str(binary)]
    if dictionary is not None:
        command.extend(["--dictionary", str(dictionary)])
    started = time.monotonic_ns()
    trace_path = root.parent / f"kasane-phase-{os.getpid()}-{root.name}-{sample}.ndjson" if cli_trace else None
    pid, master = pty.fork()
    if pid == 0:
        os.chdir(root)
        # Codex exec sessions may inherit TERM=dumb, which rustyline explicitly
        # rejects for its external repaint channel even with a valid PTY.
        os.environ["TERM"] = "xterm-256color"
        if trace_path is not None:
            os.environ["KASANE_CLI_TRACE_PATH"] = str(trace_path)
        try:
            os.execv(str(binary), command)
        except OSError as error:
            print(f"cannot start kasane: {error}", file=sys.stderr)
            os._exit(127)
    reaped = False
    try:
        deadline = time.monotonic() + timeout
        initial = wait_for(master, deadline, lambda text: "> " in text, "CLI prompt")
        ready_us = None
        if start_mode == "ready":
            file_count = sum(1 for entry in root.iterdir() if entry.is_file())
            ready_pattern = re.compile(rf"\d+ matches · {file_count} files")
            if not ready_pattern.search(visible_text(initial)):
                wait_for(master, deadline, lambda text: bool(ready_pattern.search(text)), "completed file discovery")
            ready_us = (time.monotonic_ns() - started) // 1000

        # A ready repaint may have more bytes in flight. Drain them so an old
        # target line cannot be mistaken for the new query's result.
        while read_available(master, 0.02):
            pass
        input_started = time.monotonic_ns()
        last_key_started = input_started
        if input_mode == "typed":
            for index, character in enumerate(query):
                if index:
                    time.sleep(key_delay)
                last_key_started = time.monotonic_ns()
                os.write(master, character.encode("utf-8"))
        elif input_mode == "paste":
            os.write(master, b"\x1b[200~" + query.encode("utf-8") + b"\x1b[201~")
        else:
            os.write(master, query.encode("utf-8"))
        observed = wait_for(
            master,
            time.monotonic() + timeout,
            lambda text: (index := text.rfind(f"> {query}")) >= 0 and target in text[index:],
            "target after query input",
        )
        visible_us = (time.monotonic_ns() - input_started) // 1000
        last_key_visible_us = (time.monotonic_ns() - last_key_started) // 1000
        os.write(master, b"\x03")
        exit_deadline = time.monotonic() + timeout
        while time.monotonic() < exit_deadline:
            read_available(master, 0.01)
            ended, status = os.waitpid(pid, os.WNOHANG)
            if ended:
                reaped = True
                exit_code = os.waitstatus_to_exitcode(status)
                break
        else:
            raise TimeoutError("CLI did not exit after Ctrl-C")
        if exit_code != 1:
            raise RuntimeError(f"CLI exited with {exit_code}, expected Ctrl-C cancellation; output={visible_text(observed)[-500:]!r}")
        result = {
            "schema": SCHEMA,
            "type": "sample",
            "sample": sample,
            "ready_us": ready_us,
            "input_to_target_pty_us": visible_us,
            "last_key_to_target_pty_us": last_key_visible_us,
            "exit_code": exit_code,
        }
        if trace_path is not None:
            if not trace_path.is_file():
                raise RuntimeError("CLI exited without writing its requested phase trace")
            result.update(summarize_phase_trace(trace_path))
        return result
    finally:
        if not reaped:
            os.kill(pid, 9)
            os.waitpid(pid, 0)
        os.close(master)
        if trace_path is not None:
            trace_path.unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/release/kasane"))
    parser.add_argument("--query", default="needlemark")
    parser.add_argument("--target", default="needlemark.txt")
    parser.add_argument("--dictionary", type=Path)
    parser.add_argument("--samples", type=int, default=5)
    parser.add_argument("--noise-files", type=int, default=1000)
    parser.add_argument("--timeout", type=float, default=10.0)
    parser.add_argument("--key-delay-ms", type=float, default=5.0)
    parser.add_argument("--input-mode", choices=("typed", "paste", "burst"), default="typed")
    parser.add_argument("--start-mode", choices=("ready", "immediate"), default="ready")
    parser.add_argument("--cli-trace", action="store_true", help="record CLI phase times without queries or file names")
    args = parser.parse_args()
    if args.samples < 1 or args.noise_files < 0 or args.timeout <= 0 or args.key_delay_ms < 0:
        parser.error("samples must be positive, noise-files/key-delay nonnegative, and timeout positive")
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"binary {binary} is missing; build with cargo build --release -p kasane-cli")
    dictionary = args.dictionary.resolve() if args.dictionary is not None else None
    if dictionary is not None and not dictionary.is_file():
        parser.error(f"dictionary {dictionary} is missing")

    with tempfile.TemporaryDirectory(prefix="kasane-cli-pty-") as temporary:
        root = Path(temporary)
        for index in range(args.noise_files):
            (root / f"project-{index:07}-検索.txt").touch()
        (root / args.target).touch()
        config = {
            "schema": SCHEMA,
            "type": "config",
            "binary": str(binary),
            "binary_sha256": file_sha256(binary),
            "dictionary": str(dictionary) if dictionary is not None else None,
            "dictionary_sha256": file_sha256(dictionary) if dictionary is not None else None,
            "query": args.query,
            "target": args.target,
            "samples": args.samples,
            "noise_files": args.noise_files,
            "timeout_seconds": args.timeout,
            "key_delay_ms": args.key_delay_ms,
            "input_mode": args.input_mode,
            "start_mode": args.start_mode,
            "cli_trace": args.cli_trace,
            "system": platform.system(),
            "machine": platform.machine(),
            "cpu": platform.processor(),
            "cpu_count": os.cpu_count(),
            "physical_memory_bytes": physical_memory_bytes(),
            "python": platform.python_version(),
            "child_term": "xterm-256color",
            "terminal_observation": "first PTY bytes with prompt and target after input",
        }
        print(json.dumps(config, ensure_ascii=False), flush=True)
        values = []
        for sample in range(args.samples):
            result = one_sample(binary, root, args.query, args.target, dictionary, args.timeout, sample, args.key_delay_ms / 1000, args.input_mode, args.start_mode, args.cli_trace)
            values.append(result["last_key_to_target_pty_us"])
            print(json.dumps(result, ensure_ascii=False), flush=True)
        values.sort()
        print(json.dumps({
            "schema": SCHEMA,
            "type": "summary",
            "metric": "last_key_to_target_pty_us",
            "unit": "us",
            "samples": len(values),
            "min": values[0],
            "p50": percentile(values, 50),
            "p95": percentile(values, 95),
            "p99": percentile(values, 99),
            "max": values[-1],
        }, ensure_ascii=False))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"kasane CLI PTY benchmark: {error}", file=sys.stderr)
        raise SystemExit(2)
