#!/usr/bin/env python3
"""Classify the pinned RustMigemo load profile by allocation call stack.

The dhat ``gb`` values are live bytes at the global requested-byte maximum,
not retained memory at an arbitrary later checkpoint. This classification is
only valid for profiles whose frames retain the pinned adapter's symbols.
"""

import json
import sys
from collections import defaultdict
from pathlib import Path


def category(frames):
    stack = "\n".join(frames)
    if "std::fs::read::inner" in stack:
        return "input_file_buffer"
    if "compact_dictionary::CompactDictionary>::new" in stack:
        return "primary_compact_dictionary"
    if "compact_dictionary::CompactDictionary>::read_trie" in stack:
        return "duplicate_safe_key_trie"
    if "romaji::RomajiTableBuilder" in stack:
        return "shared_romaji_table"
    return "unclassified"


def summarize(path):
    profile = json.loads(path.read_text())
    if profile.get("dhatFileVersion") != 2 or not isinstance(profile.get("pps"), list):
        raise ValueError("expected a dhat heap profile (file version 2)")
    frames = profile["ftbl"]
    categories = defaultdict(lambda: {"at_global_peak_bytes": 0, "at_end_bytes": 0,
                                     "total_requested_bytes": 0, "at_global_peak_blocks": 0})
    for point in profile["pps"]:
        name = category(frames[index] for index in point["fs"])
        values = categories[name]
        values["at_global_peak_bytes"] += point["gb"]
        values["at_end_bytes"] += point["eb"]
        values["total_requested_bytes"] += point["tb"]
        values["at_global_peak_blocks"] += point["gbk"]
    if not categories["primary_compact_dictionary"]["at_global_peak_bytes"]:
        raise ValueError("primary dictionary allocation symbols were not found")
    if not categories["duplicate_safe_key_trie"]["at_global_peak_bytes"]:
        raise ValueError("safe-key trie allocation symbols were not found")
    return {
        "schema": "kasane.dhat-dictionary-summary.v1",
        "profile_pid": profile.get("pid"),
        "at_global_peak_requested_bytes": sum(
            values["at_global_peak_bytes"] for values in categories.values()
        ),
        "categories": dict(sorted(categories.items())),
    }


def main():
    if len(sys.argv) != 2:
        raise SystemExit("usage: summarize_dhat_dictionary.py PATH_TO_DHAT_JSON")
    print(json.dumps(summarize(Path(sys.argv[1])), ensure_ascii=False, sort_keys=True))


if __name__ == "__main__":
    main()
