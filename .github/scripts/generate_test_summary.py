#!/usr/bin/env python3

from __future__ import annotations

import sys
from collections import defaultdict
from pathlib import Path


def heading_for_artifact(name: str) -> str:
    prefix = "test-snapshots-"
    if name.startswith(prefix):
        return name[len(prefix) :]
    return name


def main() -> int:
    if len(sys.argv) != 2:
        raise SystemExit("usage: generate_test_summary.py <artifacts-dir>")

    root = Path(sys.argv[1])
    pngs = sorted(root.rglob("*.png"))

    print("## WaterUI Test Snapshots")
    print()

    if not pngs:
        print("No PNG test artifacts were downloaded.")
        return 0

    grouped: dict[str, dict[str, list[tuple[str, str, Path]]]] = defaultdict(
        lambda: defaultdict(list)
    )

    for path in pngs:
        relative = path.relative_to(root)
        if len(relative.parts) == 3 and relative.parts[1] == "golden-diffs":
            # Standalone golden comparisons have no case directory.
            suite = "golden-diffs"
            case, _, stage = path.stem.rpartition(".")
            if not case or stage not in {"actual", "diff"}:
                raise RuntimeError(f"unexpected golden diff name: {relative}")
        elif len(relative.parts) >= 4:
            suite = "/".join(relative.parts[1:-2])
            case = relative.parts[-2]
            stage = path.stem
        else:
            raise RuntimeError(
                f"unexpected snapshot artifact path: {relative}"
            )
        artifact = relative.parts[0]
        grouped[artifact][suite].append((case, stage, path))

    for artifact_name in sorted(grouped):
        print(f"### {heading_for_artifact(artifact_name)}")
        print()
        for suite in sorted(grouped[artifact_name]):
            print(f"#### `{suite}`")
            print()
            print("| Case | Stage | Snapshot |")
            print("| --- | --- | --- |")
            entries = sorted(grouped[artifact_name][suite])
            for case, stage, path in entries:
                print(
                    f"| `{case}` | `{stage}` | ![{case}-{stage}]({path.as_posix()}) |"
                )
            print()

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
