"""Unit tests for fetched Android baseline goldens and SHA-256 verification."""

import hashlib
import json
import sys
import tempfile
import unittest
from pathlib import Path

from PIL import Image

BENCH_DIR = Path(__file__).resolve().parent
SCRIPTS_DIR = BENCH_DIR / "scripts"
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import e2e  # noqa: E402


def _make_png_bytes(color: tuple[int, int, int] = (32, 96, 200)) -> bytes:
    with tempfile.NamedTemporaryFile(suffix=".png") as handle:
        Image.new("RGB", (12, 12), color).save(handle.name)
        return Path(handle.name).read_bytes()


class GoldenFetchTests(unittest.TestCase):
    def test_suite_toml_matches_toolchain_lock_hashes(self) -> None:
        lock = json.loads((BENCH_DIR / "toolchain-lock.json").read_text())
        expected = {
            Path(rel).stem: digest
            for rel, digest in lock["imported_artifacts"].items()
            if rel.startswith("e2e/goldens/") and rel.endswith(".png")
        }
        self.assertEqual(len(expected), 19)
        specs = e2e.load_golden_specs(BENCH_DIR / "suite.toml")
        self.assertEqual(set(specs.keys()), set(expected.keys()))
        rev = lock["sources"]["android-backend"]["revision"]
        repo = "water-rs/android-backend"
        for name, digest in expected.items():
            self.assertEqual(specs[name]["sha256"], digest)
            self.assertEqual(specs[name]["revision"], rev)
            self.assertEqual(specs[name]["path"], f"e2e/goldens/{name}.png")
            self.assertEqual(specs[name]["repository"], repo)

    def test_ensure_golden_fetches_verifies_and_caches(self) -> None:
        png = _make_png_bytes()
        digest = hashlib.sha256(png).hexdigest()
        spec = {
            "repository": "water-rs/android-backend",
            "revision": "ebaf59f04b987474ba099e62c94a288b189726cf",
            "path": "e2e/goldens/icons.png",
            "sha256": digest,
        }
        calls: list[tuple[str, str, str]] = []

        def fake_fetch(repo: str, rev: str, path: str) -> bytes:
            calls.append((repo, rev, path))
            return png

        with tempfile.TemporaryDirectory() as tmp:
            goldens_dir = Path(tmp) / "goldens"
            path = e2e.ensure_golden("icons", goldens_dir, spec, fetch=fake_fetch)
            self.assertEqual(path, goldens_dir / "icons.png")
            self.assertEqual(path.read_bytes(), png)
            self.assertEqual(len(calls), 1)

            # Cached file is verified on disk without re-fetching.
            cached = e2e.ensure_golden("icons", goldens_dir, spec, fetch=fake_fetch)
            self.assertEqual(cached, path)
            self.assertEqual(len(calls), 1)

    def test_ensure_golden_rejects_hash_mismatch_on_fetch_and_cache(self) -> None:
        png = _make_png_bytes()
        bad_spec = {
            "repository": "water-rs/android-backend",
            "revision": "ebaf59f04b987474ba099e62c94a288b189726cf",
            "path": "e2e/goldens/icons.png",
            "sha256": "0" * 64,
        }
        with tempfile.TemporaryDirectory() as tmp:
            goldens_dir = Path(tmp) / "goldens"
            with self.assertRaises(e2e.GoldenError):
                e2e.ensure_golden(
                    "icons",
                    goldens_dir,
                    bad_spec,
                    fetch=lambda _r, _rev, _p: png,
                )
            self.assertFalse((goldens_dir / "icons.png").exists())

            # Tampered file on disk must also fail fast.
            goldens_dir.mkdir(parents=True, exist_ok=True)
            (goldens_dir / "icons.png").write_bytes(png)
            with self.assertRaises(e2e.GoldenError):
                e2e.ensure_golden("icons", goldens_dir, bad_spec)

    def test_verify_golden_missing_spec_errors_unless_record(self) -> None:
        png = _make_png_bytes()
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            actual = tmp_dir / "actual.png"
            actual.write_bytes(png)
            cfg = {"tolerance": 0, "max_fraction": 0.0}
            with self.assertRaises(e2e.GoldenError):
                e2e.verify_golden(
                    "anchored_overlay",
                    actual,
                    cfg,
                    "enforce",
                    tmp_dir / "goldens",
                    tmp_dir / "artifacts",
                    golden_specs={},
                )
            self.assertTrue(
                e2e.verify_golden(
                    "anchored_overlay",
                    actual,
                    cfg,
                    "record",
                    tmp_dir / "goldens",
                    tmp_dir / "artifacts",
                    golden_specs={},
                )
            )

    def test_verify_golden_fetches_and_compares(self) -> None:
        png = _make_png_bytes((120, 45, 210))
        digest = hashlib.sha256(png).hexdigest()
        specs = {
            "shape": {
                "repository": "water-rs/android-backend",
                "revision": "ebaf59f04b987474ba099e62c94a288b189726cf",
                "path": "e2e/goldens/shape.png",
                "sha256": digest,
            }
        }
        with tempfile.TemporaryDirectory() as tmp:
            tmp_dir = Path(tmp)
            actual = tmp_dir / "actual.png"
            actual.write_bytes(png)
            ok = e2e.verify_golden(
                "shape",
                actual,
                {"tolerance": 0, "max_fraction": 0.0},
                "enforce",
                tmp_dir / "goldens",
                tmp_dir / "artifacts",
                golden_specs=specs,
                fetch=lambda _r, _rev, _p: png,
            )
            self.assertTrue(ok)

    def test_load_golden_specs_rejects_partial_fixture(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            suite = Path(tmp) / "suite.toml"
            suite.write_text(
                '[provenance.android_backend]\n'
                'repository = "water-rs/android-backend"\n'
                '[fixtures.icons]\n'
                'golden_revision = "abc"\n'
            )
            with self.assertRaises(e2e.GoldenError):
                e2e.load_golden_specs(suite)


if __name__ == "__main__":
    unittest.main()
