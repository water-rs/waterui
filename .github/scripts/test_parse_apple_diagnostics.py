"""Unit tests for parse-apple-diagnostics.py."""

import importlib.util
import json
import sys
import tempfile
import unittest
from pathlib import Path

MODULE_PATH = Path(__file__).with_name("parse-apple-diagnostics.py")
SPEC = importlib.util.spec_from_file_location("parse_apple_diagnostics", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = MODULE
SPEC.loader.exec_module(MODULE)


SAMPLE_LOG = """\
2026-12-17 03:00:00.100 Df DemoApp[999:1a2b] [dev.waterui:Startup] waterui_phase_ms.process_to_main=999
2026-12-17 03:00:01.005 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_phase_ms.process_to_main=14
2026-12-17 03:00:01.020 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_phase_ms.root_view_materialized=38
2026-12-17 03:00:01.041 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_phase_ms.first_layout_done=59
2026-12-17 03:00:01.060 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_phase_ms.gpu_participants_ready=72
2026-12-17 03:00:01.075 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_phase_ms.first_frame_committed=84
2026-12-17 03:00:01.075 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_first_paint_ms=84
2026-12-17 03:00:01.076 N  DemoApp[4242:10f0] [dev.waterui:Startup] waterui_layout_stats: layout_sessions=5 child_measures=23 distinct_proposals=8
"""


class ParseAppleDiagnosticsTest(unittest.TestCase):
    def test_parse_log_filters_pid_and_extracts_phases_and_layout_stats(self) -> None:
        parsed = MODULE.parse_log_text(SAMPLE_LOG, "4242")
        self.assertEqual(
            parsed["phases"],
            {
                "process_to_main": 14,
                "root_view_materialized": 38,
                "first_layout_done": 59,
                "gpu_participants_ready": 72,
                "first_frame_committed": 84,
            },
        )
        self.assertEqual(
            parsed["layout_stats"],
            {
                "layout_sessions": 5,
                "child_measures": 23,
                "distinct_proposals": 8,
            },
        )

    def test_parse_log_handles_missing_markers(self) -> None:
        parsed = MODULE.parse_log_text("", "4242")
        self.assertEqual(
            parsed["phases"],
            {
                "process_to_main": None,
                "root_view_materialized": None,
                "first_layout_done": None,
                "gpu_participants_ready": None,
                "first_frame_committed": None,
            },
        )
        self.assertIsNone(parsed["layout_stats"])

    def test_merge_shard_files_combines_ios_and_macos_preserving_nulls(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "startup-phases-ios-0.json").write_text(
                json.dumps({"hello": {"process_to_main": 10}, "broken": None}),
                encoding="utf-8",
            )
            (root / "startup-phases-macos-1.json").write_text(
                json.dumps({"hello": {"process_to_main": 4}}),
                encoding="utf-8",
            )
            (root / "layout-stats-ios-0.json").write_text(
                json.dumps({"hello": {"layout_sessions": 3, "child_measures": 9, "distinct_proposals": 4}}),
                encoding="utf-8",
            )
            (root / "layout-stats-macos-1.json").write_text("not json", encoding="utf-8")

            merged_phases = MODULE.merge_shard_files(str(root / "startup-phases-*.json"), "phases")
            self.assertEqual(
                merged_phases,
                {
                    "ios": {"hello": {"process_to_main": 10}, "broken": None},
                    "macos": {"hello": {"process_to_main": 4}},
                },
            )

            merged_stats = MODULE.merge_shard_files(str(root / "layout-stats-*.json"), "layout-stats")
            self.assertEqual(
                merged_stats,
                {
                    "ios": {"hello": {"layout_sessions": 3, "child_measures": 9, "distinct_proposals": 4}},
                    "macos": {},
                },
            )


if __name__ == "__main__":
    unittest.main()
