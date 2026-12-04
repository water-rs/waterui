"""Tests for Hydrolysis Android E2E sharding in bench/android/scripts/e2e.py."""

import json
import sys
import tempfile
import unittest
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


if __name__ == "__main__":
    unittest.main()
