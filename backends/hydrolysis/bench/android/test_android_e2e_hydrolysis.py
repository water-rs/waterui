"""Tests for Hydrolysis Android E2E sharding in bench/android/scripts/e2e.py."""

import json
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

BENCH_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(BENCH_DIR / "scripts"))

import e2e  # noqa: E402


class HydrolysisE2eShardTests(unittest.TestCase):
    def test_load_manifest_reads_suite_toml(self) -> None:
        manifest = e2e.load_manifest(BENCH_DIR / "suite.toml")
        self.assertIn("defaults", manifest)
        self.assertIn("examples", manifest)
        self.assertEqual(manifest["examples"]["chromium"]["mode"], "skip")
        self.assertEqual(manifest["examples"]["webview-cef"]["mode"], "skip")
        self.assertEqual(manifest["examples"]["form"]["mode"], "verify")
        self.assertEqual(manifest["examples"]["gallery"]["mode"], "smoke")
        self.assertEqual(manifest["examples"]["reply"]["mode"], "smoke")

    def test_golden_mode_smoke_accepts_nonblank_without_fetching_golden(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            actual = tmp_path / "form.actual.png"
            actual.write_bytes(b"png")
            fetch_called = False

            def forbid_fetch(*_args: str) -> bytes:
                nonlocal fetch_called
                fetch_called = True
                raise AssertionError("smoke mode must not fetch baseline goldens")

            ok = e2e.verify_golden(
                "form",
                actual,
                {"tolerance": 8, "max_fraction": 0.005},
                "smoke",
                tmp_path / "goldens",
                tmp_path / "artifacts",
                golden_specs={},
                fetch=forbid_fetch,
            )
            self.assertTrue(ok)
            self.assertFalse(fetch_called)

    def test_build_shard_skips_documented_skips_and_packages_hydrolysis(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "repo"
            for name, pkg in (("chromium", "dev.waterui.examples.chromium"), ("form", "com.waterui.formexample")):
                ex = repo / "examples" / name
                (ex / "src").mkdir(parents=True)
                (ex / "src" / "lib.rs").write_text("", encoding="utf-8")
                (ex / "Water.toml").write_text(
                    f'[package]\ntype = "app"\nname = "{name}"\nbundle_identifier = "{pkg}"\n',
                    encoding="utf-8",
                )
            out_dir = tmp_path / "out"
            built_apk = tmp_path / "built-form.apk"
            built_apk.write_bytes(b"PK\x03\x04fake-apk")
            calls: list[tuple[str, str, str, bool]] = []

            def fake_package(
                _repo_root: Path,
                example_path: Path,
                arch: str,
                _log_file: Path,
                *,
                backend: str = "hydrolysis",
                painter: str = "gpu",
                debug: bool = False,
            ) -> tuple[Path, int]:
                calls.append((example_path.name, arch, f"{backend}:{painter}", debug))
                return built_apk, 1234

            with (
                mock.patch.object(e2e.subprocess, "run", return_value=mock.Mock(returncode=0)),
                mock.patch.object(e2e, "package_example", side_effect=fake_package),
            ):
                rc = e2e.main(
                    [
                        "build-shard",
                        "--repo-root",
                        str(repo),
                        "--shard-index",
                        "0",
                        "--shard-total",
                        "1",
                        "--out-dir",
                        str(out_dir),
                        "--arch",
                        "x86-64",
                        "--backend",
                        "hydrolysis",
                        "--painter",
                        "gpu",
                        "--debug",
                        "--suite",
                        str(BENCH_DIR / "suite.toml"),
                    ]
                )
            self.assertEqual(rc, 0)
            self.assertEqual(calls, [("form", "x86-64", "hydrolysis:gpu", True)])
            self.assertFalse((out_dir / "chromium.apk").exists())
            self.assertTrue((out_dir / "form.apk").is_file())
            meta = json.loads((out_dir / "form.build.json").read_text(encoding="utf-8"))
            self.assertEqual(meta["package"], "com.waterui.formexample")
            self.assertEqual(meta["backend"], "hydrolysis")
            self.assertEqual(meta["painter"], "gpu")
            self.assertTrue(meta["debug"])

    def test_build_shard_returns_nonzero_on_packaging_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "repo"
            ex = repo / "examples" / "form"
            (ex / "src").mkdir(parents=True)
            (ex / "src" / "lib.rs").write_text("", encoding="utf-8")
            (ex / "Water.toml").write_text(
                '[package]\ntype = "app"\nname = "form"\nbundle_identifier = "com.waterui.formexample"\n',
                encoding="utf-8",
            )
            with (
                mock.patch.object(e2e.subprocess, "run", return_value=mock.Mock(returncode=0)),
                mock.patch.object(e2e, "package_example", side_effect=RuntimeError("boom")),
            ):
                rc = e2e.main(
                    [
                        "build-shard",
                        "--repo-root",
                        str(repo),
                        "--shard-index",
                        "0",
                        "--shard-total",
                        "1",
                        "--out-dir",
                        str(tmp_path / "out"),
                        "--suite",
                        str(BENCH_DIR / "suite.toml"),
                    ]
                )
            self.assertEqual(rc, 1)

    def test_parse_statusbar_inset_px_handles_legacy_and_api33_insets(self) -> None:
        self.assertEqual(
            e2e.parse_statusbar_inset_px("overrideNonDecorInsets=[0,136]"),
            136,
        )
        self.assertEqual(
            e2e.parse_statusbar_inset_px(
                "InsetsSource id=30000 type=statusBars frame=[0,0][1080,128] visible=true"
            ),
            128,
        )
        self.assertEqual(e2e.parse_statusbar_inset_px("nothing here"), 0)

    def test_dump_logcat_captures_crash_buffer_and_returns_excerpt(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_path = Path(tmp) / "sample.logcat.txt"

            def fake_adb_out(_serial: str, *args: str) -> bytes:
                if "-b" in args and "crash" in args:
                    return b"FATAL EXCEPTION: main\njava.lang.RuntimeException: boom\n"
                return (
                    b"01-01 00:00:01.000 I chatter: ignored\n"
                    b"01-01 00:00:02.000 E hydrolysis: panicked at test\n"
                )

            with mock.patch.object(e2e, "adb_out", side_effect=fake_adb_out):
                excerpt = e2e.dump_logcat("emulator-5554", out_path)

            content = out_path.read_text(encoding="utf-8")
            self.assertIn("=== logcat -b crash ===", content)
            self.assertIn("FATAL EXCEPTION: main", content)
            self.assertIn("hydrolysis: panicked at test", content)
            self.assertTrue(any("FATAL EXCEPTION" in line for line in excerpt))
            self.assertTrue(any("hydrolysis: panicked at test" in line for line in excerpt))

    def test_run_packaged_example_missing_log_file_does_not_raise_on_failure(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            apk_dir = tmp_path / "apks"
            apk_dir.mkdir()
            apk = apk_dir / "form.apk"
            with zipfile.ZipFile(apk, "w") as zf:
                zf.writestr("classes.dex", b"dex")
            (apk_dir / "form.build.json").write_text(
                json.dumps({"package_ms": 100, "debug": True}),
                encoding="utf-8",
            )
            example_path = tmp_path / "examples" / "form"
            example_path.mkdir(parents=True)
            (example_path / "Water.toml").write_text(
                '[package]\ntype = "app"\nname = "form"\nbundle_identifier = "com.waterui.formexample"\n',
                encoding="utf-8",
            )
            artifacts_dir = tmp_path / "artifacts"
            candidates_dir = artifacts_dir / "candidates"
            candidates_dir.mkdir(parents=True)
            missing_log = tmp_path / "logs" / "form.log"
            results: list[tuple[str, str, str]] = []

            class DummyWatcher:
                def __init__(self, _serial: str, _pkg: str) -> None:
                    self.seen = False

                def abort_reason(self) -> None:
                    return None

            with (
                mock.patch.object(e2e.subprocess, "run", return_value=mock.Mock(returncode=0)),
                mock.patch.object(e2e, "install_apk", return_value="Success"),
                mock.patch.object(e2e, "device_now_ms", return_value=1000),
                mock.patch.object(e2e, "launch_app", return_value="Starting: Intent"),
                mock.patch.object(e2e, "start_proc_sampler", return_value=mock.Mock()),
                mock.patch.object(e2e, "collect_proc_sampler", return_value={}),
                mock.patch.object(e2e, "dump_gfxinfo", return_value={}),
                mock.patch.object(e2e, "dump_meminfo", return_value={}),
                mock.patch.object(e2e, "root_ready_ms", return_value=None),
                mock.patch.object(e2e, "displayed_time_ms", return_value=None),
                mock.patch.object(e2e, "force_stop"),
                mock.patch.object(e2e, "ProcessWatch", DummyWatcher),
                mock.patch.object(e2e, "wait_for_settle", return_value=(False, b"", None)),
                mock.patch.object(e2e, "dump_logcat", return_value=["FATAL EXCEPTION: boom"]),
            ):
                ok = e2e._run_packaged_example(
                    "form",
                    {"mode": "verify", "settle_s": 5.0, "poll_s": 0.5, "env": {}},
                    "emulator-5554",
                    tmp_path,
                    tmp_path,
                    example_path,
                    missing_log,
                    "smoke",
                    tmp_path / "goldens",
                    artifacts_dir,
                    candidates_dir,
                    results,
                    None,
                    "x86-64",
                    None,
                    None,
                    False,
                    {},
                    backend="hydrolysis",
                    painter="gpu",
                    debug=True,
                    apk_dir=apk_dir,
                )
            self.assertFalse(ok)
            self.assertEqual(len(results), 1)
            self.assertEqual(results[0][1], "FAIL")

    def test_build_shard_cpu_painter_skips_gpu_only_fixtures_and_only_gpu_painter_builds_them(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            repo = tmp_path / "repo"
            for name, pkg in (
                ("form", "com.waterui.formexample"),
                ("map", "com.waterui.example.map"),
            ):
                ex = repo / "examples" / name
                (ex / "src").mkdir(parents=True)
                (ex / "src" / "lib.rs").write_text("", encoding="utf-8")
                (ex / "Water.toml").write_text(
                    f'[package]\ntype = "app"\nname = "{name}"\nbundle_identifier = "{pkg}"\n',
                    encoding="utf-8",
                )
            built_apk = tmp_path / "built.apk"
            built_apk.write_bytes(b"PK\x03\x04fake-apk")
            calls: list[tuple[str, str]] = []

            def fake_package(
                _repo_root: Path,
                example_path: Path,
                _arch: str,
                _log_file: Path,
                *,
                backend: str = "hydrolysis",
                painter: str = "gpu",
                debug: bool = False,
            ) -> tuple[Path, int]:
                calls.append((example_path.name, f"{backend}:{painter}:{debug}"))
                return built_apk, 50

            cpu_out = tmp_path / "cpu-out"
            gpu_out = tmp_path / "gpu-out"
            with (
                mock.patch.object(e2e.subprocess, "run", return_value=mock.Mock(returncode=0)),
                mock.patch.object(e2e, "package_example", side_effect=fake_package),
            ):
                rc_cpu = e2e.main(
                    [
                        "build-shard",
                        "--repo-root",
                        str(repo),
                        "--shard-index",
                        "0",
                        "--shard-total",
                        "1",
                        "--out-dir",
                        str(cpu_out),
                        "--painter",
                        "cpu",
                        "--debug",
                        "--suite",
                        str(BENCH_DIR / "suite.toml"),
                    ]
                )
                rc_gpu = e2e.main(
                    [
                        "build-shard",
                        "--repo-root",
                        str(repo),
                        "--shard-index",
                        "0",
                        "--shard-total",
                        "1",
                        "--out-dir",
                        str(gpu_out),
                        "--painter",
                        "gpu",
                        "--only-gpu-painter",
                        "--debug",
                        "--suite",
                        str(BENCH_DIR / "suite.toml"),
                    ]
                )
            self.assertEqual(rc_cpu, 0)
            self.assertEqual(rc_gpu, 0)
            self.assertEqual(
                calls,
                [("form", "hydrolysis:cpu:True"), ("map", "hydrolysis:gpu:True")],
            )
            self.assertTrue((cpu_out / "form.apk").is_file())
            self.assertFalse((cpu_out / "map.apk").exists())
            self.assertTrue((gpu_out / "map.apk").is_file())
            self.assertFalse((gpu_out / "form.apk").exists())

    def test_run_example_skips_gpu_only_fixture_on_cpu_painter(self) -> None:
        manifest = e2e.load_manifest(BENCH_DIR / "suite.toml")
        cfg = e2e.example_config(manifest, "map")
        self.assertTrue(cfg["requires_gpu_painter"])
        results: list[tuple[str, str, str]] = []
        ok = e2e.run_example(
            "map",
            cfg,
            "emulator-5554",
            Path("/tmp"),
            Path("/tmp"),
            Path("/tmp/map"),
            Path("/tmp/map.log"),
            "smoke",
            Path("/tmp/goldens"),
            Path("/tmp/artifacts"),
            Path("/tmp/candidates"),
            results,
            None,
            "x86-64",
            None,
            None,
            False,
            {},
            backend="hydrolysis",
            painter="cpu",
            debug=True,
            apk_dir=Path("/tmp/apks"),
        )
        self.assertTrue(ok)
        self.assertEqual(len(results), 1)
        self.assertEqual(results[0][1], "SKIP")


if __name__ == "__main__":
    unittest.main()
