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
MAX_PTY_OBSERVATION_BYTES = 128 * 1024
ANSI = re.compile(r"\x1b\[[0-?]*[ -/]*[@-~]")
REPRESENTATION_BITS = ((1, "reading_kana"), (2, "reading_romaji"), (4, "alias"), (8, "typing"))
QUERY_BITS = ((1, "literal"), (2, "kana"), (4, "dictionary_exact"), (8, "dictionary_prefix"))
TERM_MODES = {0: "fuzzy", 1: "contiguous"}
TERM_OUTCOMES = {
    0: "unmatched",
    1: "matched_original",
    2: "matched_reading_kana",
    3: "matched_reading_romaji",
    4: "matched_alias",
    5: "matched_typing",
    6: "matched_other_representation",
    7: "error",
    8: "other",
}
TERM_INTERPRETATIONS = {
    0: None,
    1: "literal",
    2: "kana",
    3: "dictionary_exact",
    4: "dictionary_prefix",
}
EXCLUDED_DIRECTORIES = frozenset((".git", "target", "node_modules"))


def decode_mask(mask, bits):
    return [name for bit, name in bits if mask & bit]


def discoverable_file_count(root):
    return sum(
        1 for entry in root.rglob("*")
        if entry.is_file()
        and not EXCLUDED_DIRECTORIES.intersection(entry.relative_to(root).parts[:-1])
    )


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
    target_events = [record for record in records[1:] if record.get("type") == "target_event"]
    inputs = [event for event in events if event["phase"] == "input"]
    final_generation = max((event["generation"] for event in inputs), default=None)
    phase_totals = {}
    final_phase_totals = {}
    global_phase_totals = {}
    global_phase_first_at = {}
    phase_event_counts = {}
    final_phase_event_counts = {}
    global_phase_event_counts = {}
    for event in events:
        phase = event["phase"]
        phase_totals[phase] = phase_totals.get(phase, 0) + event["duration_us"]
        phase_event_counts[phase] = phase_event_counts.get(phase, 0) + 1
        if event["generation"] == final_generation:
            final_phase_totals[phase] = final_phase_totals.get(phase, 0) + event["duration_us"]
            final_phase_event_counts[phase] = final_phase_event_counts.get(phase, 0) + 1
        if event["generation"] == 0:
            global_phase_totals[phase] = global_phase_totals.get(phase, 0) + event["duration_us"]
            global_phase_first_at[phase] = min(global_phase_first_at.get(phase, event["at_us"]), event["at_us"])
            global_phase_event_counts[phase] = global_phase_event_counts.get(phase, 0) + 1
    final_events = [event for event in events if event["generation"] == final_generation]
    snapshot_counts = {}
    for phase in ("snapshot_known", "snapshot_evaluated", "snapshot_matched", "reading_pending"):
        matching = [event for event in final_events if event["phase"] == phase]
        if matching:
            snapshot_counts[phase] = max(matching, key=lambda event: event["at_us"])["count"]
    outcome_phases = (
        "reading_ticket_added", "reading_ticket_unknown", "reading_ticket_stale",
        "reading_ticket_ineligible", "reading_ticket_limited",
        "reading_ticket_registration_rejected", "reading_ticket_provider_failed",
        "reading_ticket_cancelled", "reading_ticket_retry_pending",
        "reading_ticket_unresolved", "reading_ticket_invalid_outcome",
        "reading_ticket_ledger_peak_bytes_lower_bound",
    )
    outcome_counts = {
        phase: max(
            (event["count"] for event in events
             if event["generation"] == 0 and event["phase"] == phase),
            default=0,
        )
        for phase in outcome_phases
    }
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
    target_global_first_at = {}
    target_global_first_duration = {}
    target_final_first_at = {}
    for event in target_events:
        phase = event["phase"]
        if event["generation"] == 0:
            if phase not in target_global_first_at or event["at_us"] < target_global_first_at[phase]:
                target_global_first_at[phase] = event["at_us"]
                target_global_first_duration[phase] = event["duration_us"]
        if event["generation"] == final_generation:
            target_final_first_at[phase] = min(target_final_first_at.get(phase, event["at_us"]), event["at_us"])
    hint_at = min(
        (event["at_us"] for event in target_events
         if event["phase"] == "hint_rendered" and event["generation"] == final_generation),
        default=None,
    )
    final_target_diagnostics = [
        event for event in target_events
        if event["phase"] == "diagnostic" and event["generation"] == final_generation
    ]
    target_diagnostic_history = [
        {
            "generation": event["generation"],
            "at_us": event["at_us"],
            "item_revision": event.get("item_revision"),
            "evaluation": event.get("evaluation"),
            "displayed_rank": event.get("displayed_rank"),
            "representation_mask": event.get("representation_mask"),
            "source_reading_pending": event.get("source_reading_pending"),
        }
        for event in target_events if event["phase"] == "diagnostic"
    ]
    final_target_diagnostic = final_target_diagnostics[-1].copy() if final_target_diagnostics else None
    if final_target_diagnostic is not None:
        final_target_diagnostic["representation_kinds"] = decode_mask(final_target_diagnostic["representation_mask"], REPRESENTATION_BITS)
        final_target_diagnostic["query_interpretations_by_term"] = [
            decode_mask(mask, QUERY_BITS) for mask in final_target_diagnostic["query_term_masks"]
        ]
        term_vectors = (
            final_target_diagnostic["term_modes"],
            final_target_diagnostic["term_outcomes"],
            final_target_diagnostic["term_interpretations"],
            final_target_diagnostic["term_typing_corrections"],
        )
        if len({len(values) for values in term_vectors}) != 1:
            raise ValueError("CLI target term vectors have different lengths")
        final_target_diagnostic["term_evaluations_by_term"] = [
            {
                "mode": TERM_MODES.get(mode, "other"),
                "outcome": TERM_OUTCOMES.get(outcome, "other"),
                "interpretation": TERM_INTERPRETATIONS.get(interpretation, None),
                "typing_correction": correction,
            }
            for mode, outcome, interpretation, correction in zip(*term_vectors)
        ]
        queue_kind = None
        queue_at = None
        for kind, key in (
            ("priority", "priority_scheduled_us"),
            ("update", "update_scheduled_us"),
            ("initial", "initial_scheduled_us"),
        ):
            if final_target_diagnostic.get(key) is not None:
                queue_kind = kind
                queue_at = final_target_diagnostic[key]
                break
        evaluation_at = final_target_diagnostic.get("evaluation_received_us")
        first_snapshot_at = final_target_diagnostic.get("first_snapshot_us")
        final_target_diagnostic["engine_queue_kind"] = queue_kind
        final_target_diagnostic["engine_queue_to_evaluation_us"] = (
            evaluation_at - queue_at
            if queue_at is not None and evaluation_at is not None else None
        )
        final_target_diagnostic["engine_evaluation_to_first_snapshot_us"] = (
            first_snapshot_at - evaluation_at
            if evaluation_at is not None and first_snapshot_at is not None else None
        )
    return {
        "cli_trace_events": header["events"],
        "cli_trace_dropped": header["dropped"],
        "cli_trace_terminal_events": header.get("terminal_events", 0),
        "cli_final_generation": final_generation,
        "cli_final_input_at_us": last_input_at,
        "cli_input_to_repaint_api_us": repaint_at - last_input_at if repaint_at is not None else None,
        "cli_phase_total_us": phase_totals,
        "cli_final_generation_phase_total_us": final_phase_totals,
        "cli_global_phase_total_us": global_phase_totals,
        "cli_global_phase_first_at_us": global_phase_first_at,
        "cli_phase_event_counts": phase_event_counts,
        "cli_final_generation_phase_event_counts": final_phase_event_counts,
        "cli_global_phase_event_counts": global_phase_event_counts,
        "cli_final_snapshot_counts": snapshot_counts,
        "cli_reading_outcome_counts": outcome_counts,
        "cli_peak_reading_pending": max(
            (event["count"] for event in events if event["phase"] == "reading_pending"),
            default=0,
        ),
        "cli_discovery_open_directory_peak": max(
            (event["count"] for event in events
             if event["phase"] == "discovery_open_directories_peak"),
            default=None,
        ),
        "cli_peak_reading_ticket_bytes_lower_bound": max(
            (event["count"] for event in events
             if event["phase"] == "reading_ticket_backlog_bytes_lower_bound"),
            default=0,
        ),
        "cli_final_reading_ticket_peak_bytes_lower_bound": max(
            (event["count"] for event in events
             if event["phase"] == "reading_ticket_peak_bytes_lower_bound"),
            default=0,
        ),
        "cli_target_tracking": header.get("target_tracking", False),
        "cli_target_trace_events": header.get("target_events", 0),
        "cli_target_trace_dropped": header.get("target_dropped", 0),
        "cli_target_global_first_phase_at_us": target_global_first_at,
        "cli_target_global_first_phase_duration_us": target_global_first_duration,
        "cli_target_final_generation_first_phase_at_us": target_final_first_at,
        "cli_input_to_target_hint_api_us": hint_at - last_input_at if hint_at is not None and last_input_at is not None else None,
        "cli_target_final_diagnostic": final_target_diagnostic,
        "cli_target_diagnostic_history": target_diagnostic_history,
        "cli_target_discovery_after_input_us": (
            target_global_first_at["file_discovered"] - last_input_at
            if "file_discovered" in target_global_first_at and last_input_at is not None else None
        ),
        "cli_target_registration_after_input_us": (
            target_global_first_at["original_registered"] - last_input_at
            if "original_registered" in target_global_first_at and last_input_at is not None else None
        ),
        "cli_target_queue_after_input_us": (
            target_global_first_at["reading_queued"] - last_input_at
            if "reading_queued" in target_global_first_at and last_input_at is not None else None
        ),
        "cli_target_reading_after_input_us": (
            target_global_first_at["reading_analysis"] - last_input_at
            if "reading_analysis" in target_global_first_at and last_input_at is not None else None
        ),
    }


def target_terminal_stage(sample):
    """Report the observed stage, without inferring the user's intended reading."""
    if not sample.get("cli_target_tracking"):
        return None
    global_phases = sample["cli_target_global_first_phase_at_us"]
    final_phases = sample["cli_target_final_generation_first_phase_at_us"]
    if "file_discovered" not in global_phases:
        return "discovery"
    if "original_registered" not in global_phases:
        return "registration"
    diagnostic = sample.get("cli_target_final_diagnostic")
    if diagnostic is None:
        return "diagnostic_unobserved"
    evaluation = diagnostic["evaluation"]
    if evaluation == "not_registered":
        return "removed_or_unregistered"
    if evaluation == "pending":
        return "evaluation_pending"
    if evaluation == "error":
        return "evaluation_limited"
    if evaluation == "unmatched":
        return "model_unmatched"
    if evaluation != "matched":
        return "evaluation_unknown"
    if diagnostic["displayed_rank"] is None:
        return "matched_outside_snapshot"
    if "snapshot_published" not in final_phases:
        return "snapshot_not_delivered"
    if "hint_rendered" not in final_phases:
        return "hint_window_or_render"
    return "pty_visible" if sample["target_found"] else "terminal_output"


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


def latest_prompt_segment(text, query):
    # A selected result can begin with the query (e.g. needlemark.txt), so
    # substring search for "> needlemark" would mistake the candidate for the
    # input prompt. Require a complete prompt line.
    prompt = re.compile(rf"(?:^|[\r\n])> {re.escape(query)}(?=[\r\n]|$)")
    matches = list(prompt.finditer(text))
    return text[matches[-1].end():] if matches else None


def wait_for(master, deadline, accepts, label, initial=b""):
    # Redraws can be continuous during discovery. Re-decoding all prior PTY
    # output on each redraw makes a large-corpus benchmark quadratic in the
    # number of redraws and consumes a CPU that the CLI is meant to use.
    captured = bytearray(initial[-MAX_PTY_OBSERVATION_BYTES:])
    if captured and accepts(visible_text(captured)):
        return bytes(captured)
    while time.monotonic() < deadline:
        chunk = read_available(master, min(0.05, max(0.0, deadline - time.monotonic())))
        if chunk:
            captured.extend(chunk)
            if len(captured) > MAX_PTY_OBSERVATION_BYTES:
                del captured[:-MAX_PTY_OBSERVATION_BYTES]
            if accepts(visible_text(captured)):
                return bytes(captured)
    raise TimeoutError(f"timed out waiting for {label}; last PTY output: {visible_text(captured)[-500:]!r}")


def one_sample(binary, root, file_count, query, target, dictionary, timeout, sample, key_delay, input_mode, start_mode, cli_trace, target_trace, expect_absent, require_overlap, navigation_steps):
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
            if target_trace:
                os.environ["KASANE_CLI_TRACE_TARGET_PATH"] = target
        try:
            os.execv(str(binary), command)
        except OSError as error:
            print(f"cannot start kasane: {error}", file=sys.stderr)
            os._exit(127)
    reaped = False
    try:
        deadline = time.monotonic() + timeout
        initial = wait_for(
            master, deadline,
            lambda text: latest_prompt_segment(text, "") is not None,
            "empty CLI prompt",
        )
        first_prompt_pty_us = (time.monotonic_ns() - started) // 1000
        ready_us = None
        if start_mode == "ready":
            ready_pattern = re.compile(rf"\d+ matches · {file_count} files")
            if not ready_pattern.search(visible_text(initial)):
                wait_for(master, deadline, lambda text: bool(ready_pattern.search(text)), "completed file discovery")
            ready_us = (time.monotonic_ns() - started) // 1000

        # Drain only already-buffered output. During incremental discovery,
        # redraws may arrive continuously; waiting for a quiet PTY would delay
        # input until the entire reading queue has finished.
        drain_deadline = time.monotonic() + 0.01
        while time.monotonic() < drain_deadline and read_available(master, 0):
            pass
        input_started = time.monotonic_ns()
        last_key_started = input_started
        captured_during_input = bytearray()
        if input_mode == "typed":
            for index, character in enumerate(query):
                if index:
                    time.sleep(key_delay)
                # A real terminal consumes each redraw while the user types.
                # Without draining the PTY here, its small output buffer can
                # block rustyline and turn later timed keys into a byte burst.
                while chunk := read_available(master, 0):
                    captured_during_input.extend(chunk)
                last_key_started = time.monotonic_ns()
                os.write(master, character.encode("utf-8"))
        elif input_mode == "paste":
            os.write(master, b"\x1b[200~" + query.encode("utf-8") + b"\x1b[201~")
        else:
            os.write(master, query.encode("utf-8"))
        # A redraw may be split between PTY reads after the file count and
        # the trailing "readings…" status. Only a terminated status line is
        # evidence that all reading work has actually converged.
        complete_pattern = re.compile(rf"\d+ matches · {file_count} files[^\r\n]*(?=[\r\n])")
        def search_complete(text):
            segment = latest_prompt_segment(text, query)
            if segment is None:
                return False
            statuses = list(complete_pattern.finditer(segment))
            return bool(statuses) and "scanning" not in statuses[-1].group() and "readings" not in statuses[-1].group()

        if expect_absent:
            observed = wait_for(master, time.monotonic() + timeout, search_complete, "completed search with no target", captured_during_input)
            if target in latest_prompt_segment(visible_text(observed), query):
                raise RuntimeError("target appeared even though --expect-absent was requested")
        else:
            def target_visible_after_query(text):
                segment = latest_prompt_segment(text, query)
                if segment is None:
                    return False
                status = re.search(r"\d+ matches ·", segment)
                return status is not None and target in segment[status.end():]

            observed = wait_for(
                master,
                time.monotonic() + timeout,
                target_visible_after_query,
                "target after query input",
                captured_during_input,
            )
        observed_us = (time.monotonic_ns() - input_started) // 1000
        last_key_observed_us = (time.monotonic_ns() - last_key_started) // 1000
        complete_us = observed_us if expect_absent else None
        if require_overlap:
            wait_for(master, time.monotonic() + timeout, search_complete,
                     "discovery and reading queue convergence", observed)
            complete_us = (time.monotonic_ns() - input_started) // 1000
        navigation_us = None
        last_down_to_selected_us = None
        if navigation_steps:
            navigation_started = time.monotonic_ns()
            for step in range(1, navigation_steps + 1):
                expected = f"project-{step:07}-検索.txt"
                down_started = time.monotonic_ns()
                os.write(master, b"\x1b[B")

                def selected_visible(text):
                    segment = latest_prompt_segment(text, query)
                    if segment is None:
                        return False
                    pattern = rf"(?:^|[\r\n])> {re.escape(expected)}(?=[\r\n]|$)"
                    return re.search(pattern, segment) is not None

                observed = wait_for(master, time.monotonic() + timeout,
                                    selected_visible, f"selection {step}")
                last_down_to_selected_us = (time.monotonic_ns() - down_started) // 1000
            navigation_us = (time.monotonic_ns() - navigation_started) // 1000
        cancel_sent_at = time.monotonic_ns()
        os.write(master, b"\x03")
        exit_deadline = time.monotonic() + timeout
        while time.monotonic() < exit_deadline:
            read_available(master, 0.01)
            ended, status, child_usage = os.wait4(pid, os.WNOHANG)
            if ended:
                reaped = True
                cancel_to_exit_observed_us = (time.monotonic_ns() - cancel_sent_at) // 1000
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
            "first_prompt_pty_us": first_prompt_pty_us,
            "input_sent_pty_us": (last_key_started - started) // 1000,
            "ready_us": ready_us,
            "target_found": not expect_absent,
            "input_to_target_pty_us": None if expect_absent else observed_us,
            "last_key_to_target_pty_us": None if expect_absent else last_key_observed_us,
            "input_to_complete_pty_us": complete_us,
            "navigation_steps": navigation_steps,
            "navigation_pty_us": navigation_us,
            "last_down_to_selected_pty_us": last_down_to_selected_us,
            "cancel_to_exit_observed_us": cancel_to_exit_observed_us,
            "exit_code": exit_code,
            "cli_child_peak_rss_kib": (
                child_usage.ru_maxrss // 1024
                if platform.system() == "Darwin" else child_usage.ru_maxrss
            ),
            "cli_child_user_cpu_us": round(child_usage.ru_utime * 1_000_000),
            "cli_child_system_cpu_us": round(child_usage.ru_stime * 1_000_000),
        }
        if trace_path is not None:
            if not trace_path.is_file():
                raise RuntimeError("CLI exited without writing its requested phase trace")
            result.update(summarize_phase_trace(trace_path))
            result["cli_target_terminal_stage"] = target_terminal_stage(result)
            if expect_absent:
                outcomes = result["cli_reading_outcome_counts"]
                if (result["cli_trace_terminal_events"] < 12
                        or outcomes["reading_ticket_unresolved"] != 0
                        or outcomes["reading_ticket_invalid_outcome"] != 0
                        or (result["cli_trace_dropped"] == 0
                            and result["cli_final_snapshot_counts"].get("reading_pending") != 0)):
                    raise RuntimeError("completed PTY status still had unresolved reading tickets")
            if require_overlap:
                for stage in ("discovery", "registration", "queue", "reading"):
                    delta = result[f"cli_target_{stage}_after_input_us"]
                    if delta is None or delta <= 0:
                        raise RuntimeError(f"target {stage} did not follow the final input: {delta}")
                diagnostic = result["cli_target_final_diagnostic"]
                outcomes = result["cli_reading_outcome_counts"]
                # The target diagnostic records its first visible match. Other
                # tickets can still be pending then, and global readiness need
                # not issue another diagnostic for the unchanged target item.
                if (result["cli_final_snapshot_counts"].get("reading_pending") != 0
                        or outcomes["reading_ticket_unresolved"] != 0
                        or outcomes["reading_ticket_invalid_outcome"] != 0
                        or diagnostic is None
                        or diagnostic["representation_mask"] & 1 == 0
                        or result["cli_target_terminal_stage"] != "pty_visible"):
                    raise RuntimeError("target reading did not converge to a visible current result")
        return result
    finally:
        if not reaped:
            os.kill(pid, 9)
            os.wait4(pid, 0)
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
    parser.add_argument("--noise-stems", type=int, help="repeat this many Han stems across directory groups")
    parser.add_argument("--timeout", type=float, default=10.0)
    parser.add_argument("--key-delay-ms", type=float, default=5.0)
    parser.add_argument("--input-mode", choices=("typed", "paste", "burst"), default="typed")
    parser.add_argument("--start-mode", choices=("ready", "immediate"), default="ready")
    parser.add_argument("--cli-trace", action="store_true", help="record CLI phase times without queries or file names")
    parser.add_argument("--target-trace", action="store_true", help="also follow the synthetic target by ID; no name is written to the CLI phase trace")
    parser.add_argument("--expect-absent", action="store_true", help="wait for the final no-reading-pending search instead of requiring the target to appear")
    parser.add_argument("--require-overlap", action="store_true", help="assert target discovery, registration, queue, and reading follow the final input; wait for convergence")
    parser.add_argument("--navigation-steps", type=int, default=0,
                        help="after convergence, press Down to select the numbered project fixture")
    args = parser.parse_args()
    if args.samples < 1 or args.noise_files < 0 or args.timeout <= 0 or args.key_delay_ms < 0:
        parser.error("samples must be positive, noise-files/key-delay nonnegative, and timeout positive")
    if args.noise_stems is not None and (args.noise_stems < 1 or args.noise_stems > args.noise_files):
        parser.error("noise-stems must be between 1 and noise-files")
    target_path = Path(args.target)
    if target_path.is_absolute() or not target_path.parts or any(part in (".", "..") for part in target_path.parts):
        parser.error("target must be a root-relative file path")
    binary = args.binary.resolve()
    if not binary.is_file():
        parser.error(f"binary {binary} is missing; build with cargo build --release -p kasane-cli")
    dictionary = args.dictionary.resolve() if args.dictionary is not None else None
    if dictionary is not None and not dictionary.is_file():
        parser.error(f"dictionary {dictionary} is missing")
    if args.require_overlap and (dictionary is None or not args.target_trace or args.expect_absent):
        parser.error("--require-overlap needs --dictionary, --target-trace, and a visible target")
    if (args.navigation_steps < 0
            or (args.navigation_steps > 0
                and (not args.expect_absent or args.query != "project"
                     or args.noise_stems is not None
                     or args.navigation_steps >= args.noise_files))):
        parser.error("navigation steps need a project no-target fixture with enough distinct files")
    if platform.system() not in ("Darwin", "Linux") or not hasattr(os, "wait4"):
        parser.error("child peak RSS requires wait4 on Darwin or Linux")

    cli_trace = args.cli_trace or args.target_trace
    with tempfile.TemporaryDirectory(prefix="kasane-cli-pty-") as temporary:
        root = Path(temporary)
        for index in range(args.noise_files):
            if args.noise_stems is None:
                (root / f"project-{index:07}-検索.txt").touch()
            else:
                group = root / f"group-{index // args.noise_stems:04}"
                group.mkdir(exist_ok=True)
                (group / f"project-{index % args.noise_stems:04}-検索.txt").touch()
        synthetic_target = root / target_path
        synthetic_target.parent.mkdir(parents=True, exist_ok=True)
        synthetic_target.touch()
        file_count = discoverable_file_count(root)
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
            "noise_stems": args.noise_stems,
            "timeout_seconds": args.timeout,
            "key_delay_ms": args.key_delay_ms,
            "input_mode": args.input_mode,
            "start_mode": args.start_mode,
            "cli_trace": cli_trace,
            "target_trace": args.target_trace,
            "expect_absent": args.expect_absent,
            "require_overlap": args.require_overlap,
            "navigation_steps": args.navigation_steps,
            "system": platform.system(),
            "machine": platform.machine(),
            "cpu": platform.processor(),
            "cpu_count": os.cpu_count(),
            "physical_memory_bytes": physical_memory_bytes(),
            "python": platform.python_version(),
            "child_term": "xterm-256color",
            "terminal_observation": "first PTY bytes with prompt and target after input",
            "pty_observation_buffer_bytes": MAX_PTY_OBSERVATION_BYTES,
            "child_resource_observation": "per-child wait4 rusage at process exit",
            "child_ru_maxrss_raw_unit": "bytes" if platform.system() == "Darwin" else "KiB",
        }
        print(json.dumps(config, ensure_ascii=False), flush=True)
        values = []
        child_peak_rss = []
        cancel_to_exit = []
        for sample in range(args.samples):
            result = one_sample(binary, root, file_count, args.query, args.target, dictionary, args.timeout, sample, args.key_delay_ms / 1000, args.input_mode, args.start_mode, cli_trace, args.target_trace, args.expect_absent, args.require_overlap, args.navigation_steps)
            values.append(result["input_to_complete_pty_us"] if args.expect_absent else result["last_key_to_target_pty_us"])
            child_peak_rss.append(result["cli_child_peak_rss_kib"])
            cancel_to_exit.append(result["cancel_to_exit_observed_us"])
            print(json.dumps(result, ensure_ascii=False), flush=True)
        values.sort()
        child_peak_rss.sort()
        cancel_to_exit.sort()
        print(json.dumps({
            "schema": SCHEMA,
            "type": "summary",
            "metric": "input_to_complete_pty_us" if args.expect_absent else "last_key_to_target_pty_us",
            "unit": "us",
            "samples": len(values),
            "min": values[0],
            "p50": percentile(values, 50),
            "p95": percentile(values, 95),
            "p99": percentile(values, 99),
            "max": values[-1],
            "cli_child_peak_rss_kib_min": child_peak_rss[0],
            "cli_child_peak_rss_kib_p50": percentile(child_peak_rss, 50),
            "cli_child_peak_rss_kib_p95": percentile(child_peak_rss, 95),
            "cli_child_peak_rss_kib_max": child_peak_rss[-1],
            "cancel_to_exit_observed_us_min": cancel_to_exit[0],
            "cancel_to_exit_observed_us_p50": percentile(cancel_to_exit, 50),
            "cancel_to_exit_observed_us_p95": percentile(cancel_to_exit, 95),
            "cancel_to_exit_observed_us_p99": percentile(cancel_to_exit, 99),
            "cancel_to_exit_observed_us_max": cancel_to_exit[-1],
        }, ensure_ascii=False))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(f"kasane CLI PTY benchmark: {error}", file=sys.stderr)
        raise SystemExit(2)
