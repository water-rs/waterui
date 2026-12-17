#!/usr/bin/env python3
"""Parses and merges Apple E2E startup phase timings and layout statistics."""

from __future__ import annotations

import argparse
import glob
import json
import re
from pathlib import Path
from typing import Any

PHASE_NAMES = (
    "process_to_main",
    "root_view_materialized",
    "first_layout_done",
    "gpu_participants_ready",
    "first_frame_committed",
)

PHASE_RE = re.compile(
    r"\[(?P<pid>\d+):[0-9a-fA-F]+\]\s+.*?"
    r"waterui_phase_ms\.(?P<phase>" + "|".join(PHASE_NAMES) + r")=(?P<ms>\d+)"
)

LAYOUT_STATS_RE = re.compile(
    r"\[(?P<pid>\d+):[0-9a-fA-F]+\]\s+.*?"
    r"waterui_layout_stats:\s+"
    r"layout_sessions=(?P<sessions>\d+)\s+"
    r"child_measures=(?P<measures>\d+)\s+"
    r"distinct_proposals=(?P<proposals>\d+)"
)


def parse_log_text(text: str, pid: str) -> dict[str, Any]:
    """Extracts startup phase timings and layout counters for `pid` from compact `os_log` output."""
    phases: dict[str, int | None] = {name: None for name in PHASE_NAMES}
    layout_stats: dict[str, int] | None = None

    for line in text.splitlines():
        phase_match = PHASE_RE.search(line)
        if phase_match and phase_match.group("pid") == pid:
            phase = phase_match.group("phase")
            if phases[phase] is None:
                phases[phase] = int(phase_match.group("ms"))

        if layout_stats is None:
            stats_match = LAYOUT_STATS_RE.search(line)
            if stats_match and stats_match.group("pid") == pid:
                layout_stats = {
                    "layout_sessions": int(stats_match.group("sessions")),
                    "child_measures": int(stats_match.group("measures")),
                    "distinct_proposals": int(stats_match.group("proposals")),
                }

    return {"phases": phases, "layout_stats": layout_stats}


def merge_shard_files(pattern: str, kind: str) -> dict[str, dict[str, Any]]:
    """Merges shard JSON files matched by `pattern` into `{ios, macos}` maps."""
    prefix = "startup-phases" if kind == "phases" else "layout-stats"
    file_re = re.compile(rf"{re.escape(prefix)}-(ios|macos)-\d+\.json$")
    merged: dict[str, dict[str, Any]] = {"ios": {}, "macos": {}}

    for raw_path in sorted(glob.glob(pattern, recursive=True)):
        match = file_re.search(raw_path)
        if not match:
            continue
        platform = match.group(1)
        try:
            data = json.loads(Path(raw_path).read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError):
            continue
        if isinstance(data, dict):
            merged[platform].update(data)

    return merged


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    subparsers = parser.add_subparsers(dest="command", required=True)

    parse_cmd = subparsers.add_parser("parse-log")
    parse_cmd.add_argument("--log", required=True, help="Path to compact os_log file")
    parse_cmd.add_argument("--pid", required=True, help="Target app process ID")

    merge_cmd = subparsers.add_parser("merge-shards")
    merge_cmd.add_argument("--kind", choices=("phases", "layout-stats"), required=True)
    merge_cmd.add_argument("--pattern", required=True, help="Glob for shard JSON files")
    merge_cmd.add_argument("--output", required=True, help="Merged output JSON path")

    args = parser.parse_args()
    if args.command == "parse-log":
        log_path = Path(args.log)
        text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.is_file() else ""
        print(json.dumps(parse_log_text(text, str(args.pid)), sort_keys=True))
        return 0

    merged = merge_shard_files(args.pattern, args.kind)
    out_path = Path(args.output)
    out_path.write_text(json.dumps(merged, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
