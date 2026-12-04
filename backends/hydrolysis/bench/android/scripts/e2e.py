#!/usr/bin/env python3
"""Android example E2E driver and screenshot helpers.

Subcommands:
  run-shard
      Run one shard's share of the waterui repo's examples on the attached
      emulator: `water package --release` each example, sign and install the
      APK, then launch it and wait for the real framebuffer signal — two
      consecutive byte-identical captures — then compare against
      e2e/goldens (verify) or assert non-blank content (smoke). Package
      size, cold-start, and memory metrics ride every example — measuring
      the release build is the point; a debug `water run` build is not the
      artifact users ship.
      --golden-mode=record captures verify-mode frames into
      <artifacts-dir>/candidates/ instead of comparing.
  fetch-goldens [--suite PATH] [--goldens-dir DIR] [EXAMPLE...]
      Fetch baseline goldens recorded in suite.toml from the pinned
      android-backend revision and verify each file's SHA-256 hash.
  nonblank <png>
      Exit 1 when the screenshot is effectively a single flat color.
  compare <golden> <actual> <tolerance> <max-fraction> <diff-out>
      Exit 1 when the fraction of pixels whose per-channel difference
      exceeds <tolerance> is greater than <max-fraction>. Writes an
      amplified diff image to <diff-out> on mismatch.
"""

import argparse
import functools
import hashlib
import json
import os
import re
import struct
import subprocess
import sys
import tempfile
import time
try:
    import tomllib
except ModuleNotFoundError:  # Python < 3.11
    import tomli as tomllib
import urllib.error
import urllib.request
import uuid
from collections.abc import Callable, Iterable
from contextlib import contextmanager
from io import BytesIO
from pathlib import Path

BENCH_DIR = Path(__file__).resolve().parents[1]
DEFAULT_SUITE_PATH = BENCH_DIR / "suite.toml"
DEFAULT_GOLDENS_DIR = BENCH_DIR / "reference" / "goldens"
_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")

# sys.path[0] is this script's directory; the release-APK discovery and the
# size breakdown live in release_metrics.py so the standalone tool and the
# shard driver report the same numbers.
from release_metrics import apk_breakdown, find_release_apk

# A settled screen of real content shows a stddev far above this; a flat
# fill — the failure mode "the app opened but rendered nothing" produces —
# sits near zero.
BLANK_STDDEV = 4.0
DOWNSCALE = (64, 64)
# Frames must hold identical+non-blank this long to count as settled — outlives
# transient system overlays like the fading scrollbar.
MIN_STABLE_S = 2.0
# System-rendered chrome excluded from golden comparison: the status bar icons
# depend on whether the demo-mode broadcast landed, and the gesture bar is not
# app content. Fractions of height, so any display size works.
CROP_TOP = 0.04
CROP_BOTTOM = 0.02

# Compose MD3 parity: the reference app renders the registered twin for an
# example, the driver pixel-compares it against the WaterUI capture. Twins are
# listed in e2e/parity-budgets.json; per-example entries override the default
# allowed diff fraction (mirrors the Apple parity harness).
REFERENCE_PACKAGE = "dev.waterui.android.reference"
REFERENCE_ACTIVITY = f"{REFERENCE_PACKAGE}/.MainActivity"
PARITY_DEFAULT = 0.02

# A cold release build of a dependency-heavy example can legitimately run for
# tens of minutes; beyond this the package step is treated as wedged.
PACKAGE_TIMEOUT_S = 2400

# Emulator CPU ABI (`ro.product.cpu.abi`) → the `water --arch` spelling, from
# the CLI's TargetArch value enum.
CLI_ARCH_FOR_ABI = {
    "x86_64": "x86-64",
    "x86": "x86",
    "arm64-v8a": "arm64",
    "armeabi-v7a": "armv7",
}

# Freeze the status bar so screenshots compare run to run: demo mode pins
# the clock, fixes wifi/battery, and hides notification icons. Entered once
# per emulator; the setting persists until the device reboots.
DEMO_MODE_COMMANDS = (
    ("shell", "settings", "put", "global", "sysui_demo_allowed", "1"),
    # The Theme.Material3.DayNight scaffold follows ui_night_mode, and a
    # cached AVD carries whatever theme a previous run left — pin light so
    # golden comparisons are theme-deterministic.
    ("shell", "cmd", "uimode", "night", "no"),
    ("shell", "am", "broadcast", "-a", "com.android.systemui.demo", "-e", "command", "enter"),
    ("shell", "am", "broadcast", "-a", "com.android.systemui.demo", "-e", "command", "clock",
     "-e", "hhmm", "1200"),
    ("shell", "am", "broadcast", "-a", "com.android.systemui.demo", "-e", "command", "network",
     "-e", "wifi", "show", "-e", "level", "4", "-e", "fully", "true"),
    ("shell", "am", "broadcast", "-a", "com.android.systemui.demo", "-e", "command", "mobile",
     "-e", "show", "false"),
    ("shell", "am", "broadcast", "-a", "com.android.systemui.demo", "-e", "command", "battery",
     "-e", "level", "100", "-e", "plugged", "false"),
    ("shell", "am", "broadcast", "-a", "com.android.systemui.demo", "-e", "command",
     "notifications", "-e", "visible", "false"),
)


# ---------- image predicates ----------


# Emulator arch → Rust target triple, the mapping `rustup target add` needs.
RUST_TARGET_FOR_ARCH = {
    "x86_64": "x86_64-linux-android",
    "x86": "i686-linux-android",
    "arm64-v8a": "aarch64-linux-android",
    "armeabi-v7a": "armv7-linux-androideabi",
}

# `water run` gates on the toolchain check for every ABI it could target, not
# just the selected device's, so a runner needs all four triples installed.
ALL_RUST_TARGETS = tuple(dict.fromkeys(RUST_TARGET_FOR_ARCH.values()))


def is_nonblank(png: bytes) -> bool:
    from PIL import Image, ImageStat

    try:
        image = Image.open(BytesIO(png)).convert("L").resize(DOWNSCALE)
    except Exception:
        return False
    return ImageStat.Stat(image).stddev[0] >= BLANK_STDDEV


@functools.lru_cache(maxsize=1)
def _srgb_linear_lut() -> list[float]:
    return [
        u / 12.92 if u <= 0.04045 else ((u + 0.055) / 1.055) ** 2.4
        for u in (i / 255.0 for i in range(256))
    ]


@functools.lru_cache(maxsize=1)
def _display_p3_icc_bytes() -> bytes:
    """Minimal ICC v4.3 Display P3 matrix/TRC profile (D65 -> D50 Bradford)."""
    def s15f16(x: float) -> int:
        return int(round(x * 65536.0))

    def xyz_tag(x: float, y: float, z: float) -> bytes:
        return struct.pack(">4sIiii", b"XYZ ", 0, s15f16(x), s15f16(y), s15f16(z))

    para = struct.pack(
        ">4sIH2x5i",
        b"para", 0, 3,
        s15f16(2.4),
        s15f16(1.0 / 1.055),
        s15f16(0.055 / 1.055),
        s15f16(1.0 / 12.92),
        s15f16(0.04045),
    )
    chad = struct.pack(
        ">4sI9i", b"sf32", 0,
        *[s15f16(v) for v in (
            1.047882, 0.022919, -0.050201,
            0.029587, 0.990479, -0.017059,
            -0.009232, 0.015076, 0.751678,
        )],
    )
    text = "Display P3".encode("utf-16-be")
    mluc = struct.pack(">4sIIII2s2sII", b"mluc", 0, 1, 12, 0, b"en", b"US", len(text), 28) + text
    tags = [
        (b"desc", mluc),
        (b"cprt", mluc),
        (b"wtpt", xyz_tag(0.964188, 1.0, 0.82489)),
        (b"rXYZ", xyz_tag(0.515121, 0.241196, -0.001053)),
        (b"gXYZ", xyz_tag(0.291977, 0.692245, 0.041885)),
        (b"bXYZ", xyz_tag(0.157104, 0.066574, 0.784073)),
        (b"rTRC", para),
        (b"gTRC", para),
        (b"bTRC", para),
        (b"chad", chad),
    ]
    table_size = 4 + 12 * len(tags)
    offset = 128 + table_size
    body = bytearray()
    entries = []
    for sig, payload in tags:
        entries.append((sig, offset + len(body), len(payload)))
        body.extend(payload)
        while len(body) % 4:
            body.append(0)
    total_size = 128 + table_size + len(body)
    header = bytearray(128)
    struct.pack_into(">II4s", header, 0, total_size, 0, bytes.fromhex("04300000"))
    struct.pack_into(">4s4s4s", header, 12, b"mntr", b"RGB ", b"XYZ ")
    struct.pack_into(">6H", header, 24, 2026, 1, 1, 0, 0, 0)
    struct.pack_into(">4sI", header, 36, b"acsp", 0)
    struct.pack_into(">3i", header, 68, s15f16(0.9642), s15f16(1.0), s15f16(0.8249))
    table = bytearray(struct.pack(">I", len(entries)))
    for sig, off, sz in entries:
        table.extend(struct.pack(">4sII", sig, off, sz))
    return bytes(header) + bytes(table) + bytes(body)


def _decode_linear_display_p3_bands(
    image,
    box: tuple[int, int, int, int],
):
    """Convert a PNG image (respecting iCCP / sRGB metadata) into linear Display P3 float bands."""
    from PIL import ImageCms, ImageMath

    icc_profile = image.info.get("icc_profile")
    cropped = image.crop(box).convert("RGB")
    lut = _srgb_linear_lut()
    if icc_profile is not None:
        src_profile = ImageCms.ImageCmsProfile(BytesIO(icc_profile))
        dst_profile = ImageCms.ImageCmsProfile(BytesIO(_display_p3_icc_bytes()))
        p3_rgb = ImageCms.profileToProfile(
            cropped,
            src_profile,
            dst_profile,
            renderingIntent=ImageCms.Intent.RELATIVE_COLORIMETRIC,
            outputMode="RGB",
        )
        return tuple(band.point(lut, mode="F") for band in p3_rgb.split())

    # No embedded iCCP profile (explicit sRGB chunk or Android default sRGB):
    # decode sRGB transfer curve and map linear sRGB -> linear Display P3.
    sr, sg, sb = (band.point(lut, mode="F") for band in cropped.split())
    pr = ImageMath.lambda_eval(
        lambda a: 0.8224619687239154 * a["r"] + 0.1775380312760846 * a["g"],
        r=sr,
        g=sg,
    )
    pg = ImageMath.lambda_eval(
        lambda a: 0.0331941988565726 * a["r"] + 0.9668058011434274 * a["g"],
        r=sr,
        g=sg,
    )
    pb = ImageMath.lambda_eval(
        lambda a: (
            0.0170826307246200 * a["r"]
            + 0.0723974406623800 * a["g"]
            + 0.9105199286130000 * a["b"]
        ),
        r=sr,
        g=sg,
        b=sb,
    )
    return (pr, pg, pb)


def compare_images(
    golden_path: Path, actual_path: Path, tolerance: int, max_fraction: float, diff_out: Path
) -> int:
    from PIL import Image, ImageChops, ImageMath

    golden_raw = Image.open(golden_path)
    actual_raw = Image.open(actual_path)
    if golden_raw.size != actual_raw.size:
        print(
            f"compare: size mismatch golden={golden_raw.size} actual={actual_raw.size}",
            file=sys.stderr,
        )
        return 2
    w, h = golden_raw.size
    box = (0, int(h * CROP_TOP), w, h - int(h * CROP_BOTTOM))
    golden_bands = _decode_linear_display_p3_bands(golden_raw, box)
    actual_bands = _decode_linear_display_p3_bands(actual_raw, box)

    threshold = tolerance / 255.0
    diff_bands = [
        ImageMath.lambda_eval(lambda a: abs(a["g"] - a["a"]), g=gb, a=ab)
        for gb, ab in zip(golden_bands, actual_bands)
    ]
    masks = [
        ImageMath.lambda_eval(lambda a, t=threshold: (a["d"] > t) * 255, d=db).convert("L")
        for db in diff_bands
    ]
    mask = masks[0]
    for other in masks[1:]:
        mask = ImageChops.lighter(mask, other)

    differing = mask.histogram()[255]
    crop_w = box[2] - box[0]
    crop_h = box[3] - box[1]
    total = crop_w * crop_h
    fraction = differing / total
    print(
        f"compare: {differing}/{total} pixels differ beyond tolerance {tolerance} "
        f"({fraction:.4%}, max {max_fraction:.4%})"
    )

    if fraction > max_fraction:
        amplified = [
            ImageMath.lambda_eval(lambda a: a["d"] * (255.0 * 8.0), d=db).convert("L")
            for db in diff_bands
        ]
        Image.merge("RGB", amplified).save(diff_out)
        return 1
    return 0


# ---------- adb ----------


def detect_serial() -> str:
    out = subprocess.run(
        ["adb", "devices"], check=True, capture_output=True, text=True
    ).stdout
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[0].startswith("emulator-") and parts[1] == "device":
            return parts[0]
    sys.exit("No Android emulator/device detected and ANDROID_SERIAL is unset.")


def adb(serial: str, *args: str) -> None:
    subprocess.run(["adb", "-s", serial, *args], check=True)


def adb_out(serial: str, *args: str) -> bytes:
    return subprocess.run(["adb", "-s", serial, *args], check=True, capture_output=True).stdout


class EmulatorLostError(Exception):
    """The emulator/device vanished mid-shard; no example can proceed."""


def device_alive(serial: str) -> bool:
    result = subprocess.run(
        ["adb", "-s", serial, "get-state"], capture_output=True, text=True
    )
    return result.returncode == 0 and result.stdout.strip() == "device"


def capture_screen(serial: str) -> bytes:
    # exec-out keeps the PNG binary-safe; `adb shell screencap` runs through a
    # pty that can corrupt bytes on some devices. A failed capture is empty
    # bytes so callers keep polling — unless the device itself is gone, which
    # no amount of polling fixes.
    try:
        return adb_out(serial, "exec-out", "screencap", "-p")
    except subprocess.CalledProcessError:
        if not device_alive(serial):
            raise EmulatorLostError(serial)
        return b""


def enter_demo_mode(serial: str) -> None:
    try:
        for args in DEMO_MODE_COMMANDS:
            adb(serial, *args)
    except subprocess.CalledProcessError:
        if not device_alive(serial):
            raise EmulatorLostError(serial)
        # Demo mode only stabilizes the status bar in screenshots; a rejected
        # command on a live device is not worth failing the shard over.
        print(f"::warning::demo mode not fully enabled on {serial}")


# Logcat snapshot size kept per failed example — enough for the FATAL block
# plus context, small enough to stay artifact-friendly.
LOGCAT_TAIL_LINES = 4000


class ProcessWatch:
    """`pidof` liveness for a launched package. `am start` returns before the
    fork lands, so "not seen yet" is not a death — but a captured frame is
    only evidence while the process is actually alive: a process that dies
    before the first poll leaves a non-blank crash dialog on screen, which
    must not count toward settle/content."""
    def __init__(self, serial: str, package: str):
        self.serial = serial
        self.package = package
        self.seen = False

    def poll(self) -> bool:
        try:
            alive = bool(
                adb_out(self.serial, "shell", "pidof", self.package).strip()
            )
        except subprocess.CalledProcessError:
            alive = False
        self.seen = self.seen or alive
        return alive

    def abort_reason(self) -> str | None:
        return (
            f"app process {self.package} exited"
            if self.seen and not self.poll()
            else None
        )


def bundle_id(example_path: Path) -> str | None:
    """The application id lives in the example's Water.toml rather than
    following a naming rule (`dev.waterui.edge_list`,
    `com.waterui.example.drop_and_drop`), so it is read out of the manifest
    instead of derived."""
    try:
        match = re.search(
            r'^\s*bundle_identifier\s*=\s*"([^"]+)"',
            (example_path / "Water.toml").read_text(),
            re.MULTILINE,
        )
    except OSError:
        return None
    return match.group(1) if match else None


def pin_android_backend(example_path: Path, backend_dir: Path) -> str:
    """Point the example at the android-backend checkout under test.

    `water package` resolves the runtime from the JitPack coordinate the
    pinned framework revision declares unless the manifest names a local
    checkout, so the shard writes `[backends.android] backend_path` into each
    example's Water.toml before packaging — a manifest that already sets one
    is a deliberate override and is kept. Returns the effective backend path.
    """
    manifest_path = example_path / "Water.toml"
    text = manifest_path.read_text()
    existing = (
        tomllib.loads(text)
        .get("backends", {})
        .get("android", {})
        .get("backend_path")
    )
    if existing:
        return str(existing)

    # tomlkit rewrites in place so comments and sibling keys survive; the
    # import stays local because only run-shard needs it.
    import tomlkit

    document = tomlkit.parse(text)
    backends = document.get("backends")
    if backends is None:
        backends = tomlkit.table()
        document["backends"] = backends
    android = backends.get("android")
    if android is None:
        android = tomlkit.table()
        backends["android"] = android
    android["backend_path"] = str(backend_dir)
    manifest_path.write_text(tomlkit.dumps(document))
    return str(backend_dir)


def parse_meminfo(data: bytes) -> dict:
    """Pull the headline numbers out of `dumpsys meminfo` so the nightly can
    trend them instead of archiving raw text. Values are kilobytes."""
    text = data.decode("utf-8", "replace")
    metrics: dict = {}
    match = re.search(
        r"TOTAL PSS:\s*(\d+)\s+TOTAL RSS:\s*(\d+)\s+TOTAL SWAP PSS:\s*(\d+)",
        text,
    )
    if match:
        metrics["total_pss_kb"] = int(match.group(1))
        metrics["total_rss_kb"] = int(match.group(2))
        metrics["swap_pss_kb"] = int(match.group(3))
    for key, label in (("java_heap_pss_kb", "Java Heap"),
                       ("native_heap_pss_kb", "Native Heap")):
        match = re.search(rf"^\s*{label}:\s*(\d+)", text, re.MULTILINE)
        if match:
            metrics[key] = int(match.group(1))
    return metrics


def dump_meminfo(serial: str, example_path: Path, out_path: Path) -> dict:
    """Per-example `dumpsys meminfo` snapshot for the nightly artifact bundle.
    Returns the parsed metrics (empty dict when unavailable)."""
    package = bundle_id(example_path)
    if not package:
        return {}
    try:
        data = adb_out(serial, "shell", "dumpsys", "meminfo", package)
    except subprocess.CalledProcessError:
        return {}
    out_path.write_bytes(data)
    return parse_meminfo(data)


def displayed_time_ms(serial: str, example_path: Path) -> int | None:
    """Time-to-initial-display from the ActivityTaskManager `Displayed` logcat
    line — the canonical cold-start number Android itself reports. The buffer
    may hold launches from earlier examples, so the last match wins."""
    package = bundle_id(example_path)
    if not package:
        return None
    try:
        data = adb_out(
            serial, "logcat", "-d", "-b", "main", "-s", "ActivityTaskManager"
        ).decode("utf-8", "replace")
    except subprocess.CalledProcessError:
        return None
    displayed = None
    for match in re.finditer(rf"Displayed {re.escape(package)}[^\n]*", data):
        seconds = re.search(r"\+(\d+)s(\d+)ms", match.group(0))
        millis = re.search(r"\+(\d+)ms", match.group(0))
        if seconds:
            displayed = int(seconds.group(1)) * 1000 + int(seconds.group(2))
        elif millis:
            displayed = int(millis.group(1))
    return displayed


def write_metrics(
    artifacts_dir: Path, example: str, cfg: dict, status: str, metrics: dict
) -> None:
    """One small JSON per example — the shard merges them into
    `metrics-shard-N.json`, and the nightly's aggregation job merges the
    shards into `nightly-metrics.json` for the run summary."""
    payload = {
        "example": example,
        "mode": cfg["mode"],
        "status": status,
        **metrics,
    }
    (artifacts_dir / f"{example}.metrics.json").write_text(
        json.dumps(payload, indent=2) + "\n"
    )


LOGCAT_DIAGNOSTIC_RE = re.compile(
    r"(FATAL|AndroidRuntime|F DEBUG|panicked|SIGABRT|SIGSEGV|SIGBUS|hydrolysis|waterui|WaterUI|wgpu|cherenkov|Exception)",
    re.IGNORECASE,
)


def configure_logcat_buffer(serial: str) -> None:
    """Enlarge the emulator logcat ring buffer so startup crashes survive GMS chatter."""
    subprocess.run(
        ["adb", "-s", serial, "logcat", "-G", "16M"],
        capture_output=True,
    )


def clear_logcat(serial: str) -> None:
    """Clear logcat buffers before launching an example so captured logs belong to it."""
    subprocess.run(
        ["adb", "-s", serial, "logcat", "-c"],
        capture_output=True,
    )


def dump_logcat(serial: str, out_path: Path) -> list[str]:
    """Capture both the untruncated crash buffer and recent main/system logs for a failed example.

    Returns a short diagnostic excerpt suitable for CI job stdout.
    """
    sections: list[bytes] = []
    crash_text = ""
    try:
        crash_data = adb_out(serial, "logcat", "-d", "-b", "crash")
        if crash_data.strip():
            sections.append(b"=== logcat -b crash ===\n" + crash_data)
            crash_text = crash_data.decode("utf-8", "replace")
    except subprocess.CalledProcessError:
        pass
    main_text = ""
    try:
        main_data = adb_out(
            serial, "logcat", "-d", "-b", "main,system,events", "-t", str(LOGCAT_TAIL_LINES)
        )
        if main_data:
            sections.append(b"=== logcat -b main,system,events ===\n" + main_data)
            main_text = main_data.decode("utf-8", "replace")
    except subprocess.CalledProcessError:
        pass
    if sections:
        out_path.write_bytes(b"\n".join(sections))

    excerpt: list[str] = []
    if crash_text.strip():
        excerpt.extend(crash_text.splitlines()[-40:])
    diag_lines = [
        line for line in main_text.splitlines() if LOGCAT_DIAGNOSTIC_RE.search(line)
    ]
    if diag_lines:
        if excerpt:
            excerpt.append("--- diagnostic main/system logcat lines ---")
        excerpt.extend(diag_lines[-40:])
    return excerpt


# ---------- package, sign, install, launch ----------


def device_abi(serial: str) -> str:
    abi = adb_out(serial, "shell", "getprop", "ro.product.cpu.abi").decode().strip()
    if abi not in CLI_ARCH_FOR_ABI:
        sys.exit(f"emulator {serial} reports unsupported ABI {abi!r}")
    return abi


def _find_packaged_apk(output_text: str, example_path: Path, *, debug: bool) -> Path | None:
    ansi = re.compile(r"\x1b\[[0-9;]*m")
    matches = re.findall(r"Packaged at (\S+\.apk)", ansi.sub("", output_text))
    for match in reversed(matches):
        candidate = Path(match)
        if candidate.is_file():
            return candidate
    package_dir = example_path / "target" / "package"
    if not debug:
        release = find_release_apk(package_dir)
        if release is not None:
            return release
    if package_dir.is_dir():
        apks = sorted(package_dir.rglob("*.apk"))
        if apks:
            return apks[-1]
    return None


def package_example(
    repo_root: Path,
    example_path: Path,
    arch: str,
    log_file: Path,
    *,
    backend: str = "hydrolysis",
    painter: str = "gpu",
    debug: bool = False,
) -> tuple[Path, int]:
    """Package one Android example through `water package`.

    Returns `(apk_path, wall_ms)` and raises `RuntimeError` on build failure.
    """
    started = time.time()
    log_file.parent.mkdir(parents=True, exist_ok=True)
    with open(log_file, "wb") as log:
        # Remote font declarations resolve out of the host font cache —
        # `water package` reads it without fetching (the build's no-network
        # guarantee), so the fetch is the suite's step: without it any
        # example declaring a remote font fails packaging outright.
        try:
            fetch = subprocess.run(
                ["water", "fetch",
                 "--path", str(example_path),
                 "--backend", backend],
                cwd=repo_root,
                stdout=log,
                stderr=subprocess.STDOUT,
                timeout=PACKAGE_TIMEOUT_S,
            )
        except subprocess.TimeoutExpired:
            raise RuntimeError(
                f"water fetch hit the {PACKAGE_TIMEOUT_S}s cap"
            ) from None
        if fetch.returncode != 0:
            raise RuntimeError(
                f"water fetch --backend {backend} exited {fetch.returncode}"
            )
        package_cmd = [
            "water", "package",
            "--platform", "android",
            "--backend", backend,
            "--arch", arch,
            "--path", str(example_path),
            "--yes",
        ]
        if backend == "hydrolysis":
            package_cmd += ["--painter", painter]
        if debug:
            package_cmd.append("--debug")
        else:
            package_cmd.append("--release")
            if backend == "hydrolysis":
                package_cmd.append("--unsigned")
        try:
            result = subprocess.run(
                package_cmd,
                cwd=repo_root,
                stdout=log,
                stderr=subprocess.STDOUT,
                timeout=PACKAGE_TIMEOUT_S,
            )
        except subprocess.TimeoutExpired:
            raise RuntimeError(
                f"water package hit the {PACKAGE_TIMEOUT_S}s cap"
            ) from None
    package_ms = int((time.time() - started) * 1000)
    if result.returncode != 0:
        profile = "--debug" if debug else "--release"
        raise RuntimeError(f"water package {profile} exited {result.returncode}")
    output_text = log_file.read_text(errors="replace")
    apk = _find_packaged_apk(output_text, example_path, debug=debug)
    if apk is None:
        raise RuntimeError(
            "water package succeeded but produced no APK under "
            "the example's target/package"
        )
    return apk, package_ms


def package_release(
    repo_root: Path, example_path: Path, arch: str, log_file: Path
) -> tuple[Path, int]:
    """`water package --release` the example. Returns (unsigned apk, wall ms).
    Raises RuntimeError with the log tail on build failure."""
    return package_example(
        repo_root,
        example_path,
        arch,
        log_file,
        backend="android",
        debug=False,
    )


def find_apksigner() -> str:
    sdk = os.environ.get("ANDROID_HOME") or os.environ.get("ANDROID_SDK_ROOT")
    if not sdk:
        sys.exit("ANDROID_HOME/ANDROID_SDK_ROOT unset — cannot locate apksigner")
    candidates = sorted(
        Path(sdk).glob("build-tools/*/apksigner"),
        key=lambda path: [int(part) for part in path.parent.name.split(".")],
    )
    if not candidates:
        sys.exit(f"no apksigner under {sdk}/build-tools — install a build-tools package")
    return str(candidates[-1])


def ensure_keystore(path: Path) -> None:
    """One throwaway debug keystore per shard run — the release APK must be
    signed to install, and nothing about the suite depends on the identity."""
    if path.is_file():
        return
    subprocess.run(
        ["keytool", "-genkeypair",
         "-keystore", str(path),
         "-alias", "e2e",
         "-keyalg", "RSA",
         "-keysize", "2048",
         "-validity", "10000",
         "-storepass", "android",
         "-keypass", "android",
         "-dname", "CN=WaterUI E2E"],
        check=True,
        capture_output=True,
    )


def sign_apk(apksigner: str, keystore: Path, apk: Path) -> None:
    subprocess.run(
        [apksigner, "sign",
         "--ks", str(keystore),
         "--ks-pass", "pass:android",
         "--key-pass", "pass:android",
         str(apk)],
        check=True,
        capture_output=True,
    )


def install_apk(serial: str, apk: Path) -> str:
    return adb_out(serial, "install", "-r", str(apk)).decode("utf-8", "replace")


@contextmanager
def launch_environment(serial: str, package: str, env: dict, *, compose: bool = False):
    """Own a launch environment through the complete launch/capture cycle."""
    if compose:
        yield [arg for key, value in env.items() for arg in ("--es", f"waterui.env.{key}", value)]
        return
    if not env:
        yield []
        return
    handoff = str(uuid.uuid4())
    uri = f"content://{package}.waterui.launch-environment/{handoff}"
    try:
        staged = subprocess.run(
            ["adb", "-s", serial, "shell", "content", "write", "--uri", uri],
            input=json.dumps(env).encode(), capture_output=True, timeout=30, check=True,
        )
        if staged.stdout.strip() or staged.stderr.strip():
            raise RuntimeError("could not stage the launch environment")
        # A provider write starts the application process. Stop it before
        # the caller starts any launch timer.
        adb(serial, "shell", "am", "force-stop", package)
        yield ["--es", "waterui.launch.environment", handoff]
    finally:
        try:
            removed = subprocess.run(
                ["adb", "-s", serial, "shell", "content", "delete", "--uri", uri],
                capture_output=True, timeout=30, check=True,
            )
            if removed.stdout.strip() or removed.stderr.strip():
                raise RuntimeError("could not remove the launch environment")
        finally:
            adb(serial, "shell", "am", "force-stop", package)


def launch_app(serial: str, package: str, environment_args: list[str]) -> str:
    """Launch the example after its private environment has been staged."""
    args = ["shell", "am", "start", "-S", "-n", f"{package}/.MainActivity", *environment_args]
    return adb_out(serial, *args).decode("utf-8", "replace")


def force_stop(serial: str, package: str) -> None:
    subprocess.run(
        ["adb", "-s", serial, "shell", "am", "force-stop", package],
        capture_output=True,
    )


def dumpsys_displays(serial: str) -> str:
    return subprocess.run(
        ["adb", "-s", serial, "shell", "dumpsys", "window", "displays"],
        capture_output=True,
    ).stdout.decode("utf-8", "replace")


def parse_statusbar_inset_px(displays_dump: str) -> int:
    """Extract the top status-bar inset in pixels from `dumpsys window displays`."""
    m = re.search(r"overrideNonDecorInsets=\[\d+,(\d+)\]", displays_dump)
    if m:
        return int(m.group(1))
    # Android 13+ (API 33+) reports InsetsSource entries like:
    #   InsetsSource id=... type=statusBars frame=[0,0][1080,128] visible=true
    m = re.search(
        r"type=statusBars\b[^\n]*frame=\[\d+,\d+\]\[\d+,(\d+)\]",
        displays_dump,
    )
    if m:
        return int(m.group(1))
    return 0


def statusbar_inset_px(serial: str) -> int:
    """The top inset the window manager currently grants app windows, read
    from the display's decor-insets table. A status bar that paints without
    publishing its insets provider leaves every app at top=0 — content slides
    under the bar and goldens mismatch by exactly its height."""
    return parse_statusbar_inset_px(dumpsys_displays(serial))


def ensure_system_bars(serial: str) -> bool:
    """Restart SystemUI once if it has not published a nonzero status-bar inset.
    Multiple rapid `am crash` calls trigger Android's 'System UI keeps stopping'
    crash dialog, so at most one restart is attempted."""
    if statusbar_inset_px(serial) > 0:
        return True
    subprocess.run(
        ["adb", "-s", serial, "shell", "am", "crash", "com.android.systemui"],
        capture_output=True,
    )
    time.sleep(6)
    return statusbar_inset_px(serial) > 0


# ---------- performance probes ----------
#
# Everything below is pure external instrumentation — adb, dumpsys, /proc,
# perfetto. No backend or framework code is touched: the generated
# MainActivity's existing WATERUI_ROOT_READY logcat line is the only marker
# the startup split relies on.

SAMPLER_PATH = "/data/local/tmp/wui_proc_sampler.sh"
# 1 Hz /proc sampler running on-device: epoch-second, utime+stime jiffies
# (USER_HZ=100), VmRSS kB. Re-resolves the pid every tick so a mid-run
# process restart keeps sampling instead of going silent.
SAMPLER_SCRIPT = b"""\
p="$1"; end=$(( $(date +%s) + $2 ))
while [ "$(date +%s)" -lt "$end" ]; do
  pid=$(pidof "$p" | tr ' ' '\\n' | head -1)
  if [ -n "$pid" ]; then
    j=$(awk '{print $14+$15}' /proc/$pid/stat 2>/dev/null)
    r=$(awk '/VmRSS/{print $2}' /proc/$pid/status 2>/dev/null)
    [ -n "$j" ] && echo "$(date +%s) $j ${r:-0}"
  fi
  sleep 1
done
"""


def install_proc_sampler(serial: str, workdir: Path) -> None:
    local = workdir / "wui_proc_sampler.sh"
    local.write_bytes(SAMPLER_SCRIPT)
    adb(serial, "push", str(local), SAMPLER_PATH)


def start_proc_sampler(serial: str, package: str, duration_s: float) -> subprocess.Popen:
    return subprocess.Popen(
        ["adb", "-s", serial, "shell", "sh", SAMPLER_PATH, package,
         str(max(1, int(duration_s)))],
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    )


def collect_proc_sampler(proc: subprocess.Popen, out_path: Path) -> dict:
    """Stop the sampler (terminating adb hangs up the device-side loop) and
    turn its `ts jiffies rss` lines into launch-window metrics."""
    proc.terminate()
    try:
        out, _ = proc.communicate(timeout=10)
    except subprocess.TimeoutExpired:
        proc.kill()
        out, _ = proc.communicate()
    if out:
        out_path.write_bytes(out)
    samples = []
    for line in (out or b"").decode("utf-8", "replace").splitlines():
        parts = line.split()
        if len(parts) == 3 and all(p.isdigit() for p in parts):
            samples.append(tuple(int(p) for p in parts))
    if len(samples) < 2:
        return {}
    (t0, j0, _), (t1, j1, rss1) = samples[0], samples[-1]
    metrics = {
        "cpu_ms": (j1 - j0) * 10,  # jiffies at USER_HZ=100
        "rss_final_kb": rss1,
        "rss_peak_kb": max(s[2] for s in samples),
        "proc_samples": len(samples),
    }
    if t1 > t0:
        metrics["cpu_pct"] = round(metrics["cpu_ms"] / ((t1 - t0) * 10), 1)
    return metrics


GFXINFO_PATTERNS = {
    "frames_total": r"Total frames rendered:\s*(\d+)",
    "janky_frames": r"Janky frames:\s*(\d+)",
    "frame_ms_p50": r"50th percentile:\s*(\d+)ms",
    "frame_ms_p90": r"90th percentile:\s*(\d+)ms",
    "frame_ms_p95": r"95th percentile:\s*(\d+)ms",
    "frame_ms_p99": r"99th percentile:\s*(\d+)ms",
    "missed_vsync": r"Number Missed Vsync:\s*(\d+)",
    "deadline_missed": r"Number Frame deadline missed:\s*(\d+)",
}


def dump_gfxinfo(serial: str, package: str, out_path: Path, raw_path: Path) -> dict:
    """Frame-render distribution over the process's whole life — for a
    launch-window capture that is exactly the cold-start profile. The
    `framestats` CSV is kept raw for forensics: the summary's percentile
    buckets top out at 4950ms, so deep dives need the per-frame rows."""
    try:
        data = adb_out(serial, "shell", "dumpsys", "gfxinfo", package)
    except subprocess.CalledProcessError:
        return {}
    out_path.write_bytes(data)
    try:
        raw_path.write_bytes(
            adb_out(serial, "shell", "dumpsys", "gfxinfo", package, "framestats")
        )
    except subprocess.CalledProcessError:
        pass
    text = data.decode("utf-8", "replace")
    return {
        key: int(m.group(1))
        for key, pattern in GFXINFO_PATTERNS.items()
        if (m := re.search(pattern, text))
    }


def device_now_ms(serial: str) -> float:
    """Device wallclock in ms — the epoch logcat stamps and the launch both
    land on it, so host/emulator clock skew never enters the delta."""
    try:
        return float(adb_out(serial, "shell", "date", "+%s%3N").strip())
    except (subprocess.CalledProcessError, ValueError):
        return time.time() * 1000


def root_ready_ms(serial: str, launch_device_ms: float) -> int | None:
    """Delta `am start` -> WATERUI_ROOT_READY: the native/env/view-inflate
    half of cold start, split from the window/displayed and first-pixel
    halves we already measure."""
    try:
        # No -t: it counts raw buffer lines before tag filtering, and a busy
        # emulator fills 300 lines in seconds — the tag-filtered stream is a
        # handful of lines per launch anyway.
        data = adb_out(
            serial, "shell", "logcat", "-d", "-v", "epoch",
            "-s", "WaterUI.MainActivity:I",
        ).decode("utf-8", "replace")
    except subprocess.CalledProcessError:
        return None
    ready = None
    for m in re.finditer(
        r"^(\d+\.\d+)\s+\d+\s+\d+\s+I\s+WaterUI\.MainActivity: WATERUI_ROOT_READY$",
        data, re.MULTILINE,
    ):
        ts = float(m.group(1)) * 1000
        if ts >= launch_device_ms - 5000:
            ready = ts
    return int(ready - launch_device_ms) if ready is not None else None


PERFETTO_CONFIG = """\
duration_ms: {duration}
buffers {{ size_kb: 65536 fill_policy: DISCARD }}
data_sources {{ config {{
  name: "linux.ftrace"
  ftrace_config {{
    ftrace_events: "sched/sched_switch"
    ftrace_events: "sched/sched_wakeup"
    ftrace_events: "sched/sched_waking"
    ftrace_events: "sched/sched_process_exit"
    ftrace_events: "sched/sched_process_free"
    ftrace_events: "power/cpu_frequency"
    ftrace_events: "power/cpu_idle"
    ftrace_events: "mm_event/mm_event_record"
    atrace_categories: "am"
    atrace_categories: "wm"
    atrace_categories: "view"
    atrace_categories: "gfx"
    atrace_categories: "dalvik"
    atrace_categories: "binder_driver"
    atrace_categories: "binder_lock"
    atrace_apps: "*"
  }}
}} }}
data_sources {{ config {{ name: "linux.process_stats"
  process_stats_config {{ scan_all_processes_on_start: true }} }} }}
data_sources {{ config {{ name: "android.packages_list" }} }}
"""


# The perfetto SELinux domain cannot touch /data/local/tmp: config must
# arrive over stdin (`-c -`) and output must land in the traced-owned dir,
# which shell can still pull on userdebug/eng builds.
PERFETTO_REMOTE_DIR = "/data/misc/perfetto-traces"


def start_perfetto(serial: str, example: str, duration_s: float) -> tuple[subprocess.Popen | None, str]:
    remote = f"{PERFETTO_REMOTE_DIR}/wui-{example}.pftrace"
    try:
        proc = subprocess.Popen(
            ["adb", "-s", serial, "shell", "perfetto", "--txt", "-c", "-", "-o", remote],
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        proc.stdin.write(
            PERFETTO_CONFIG.format(duration=int(duration_s * 1000)).encode()
        )
        proc.stdin.close()
        return proc, remote
    except OSError:
        return None, ""


def stop_perfetto(serial: str, proc: subprocess.Popen | None, remote: str, out_path: Path) -> None:
    """Finalize and pull the trace. SIGTERM stops the session early and
    flushes the buffer instead of waiting out duration_ms."""
    if proc is None:
        return
    subprocess.run(
        ["adb", "-s", serial, "shell", "kill", "-TERM", "$(pidof perfetto)"],
        capture_output=True,
    )
    try:
        proc.wait(timeout=15)
    except subprocess.TimeoutExpired:
        proc.kill()
    subprocess.run(
        ["adb", "-s", serial, "pull", remote, str(out_path)], capture_output=True
    )
    subprocess.run(
        ["adb", "-s", serial, "shell", "rm", "-f", remote], capture_output=True
    )


def parse_anr_package(dump: str) -> str | None:
    m = re.search(r"Application Not Responding: ([\w.]+)", dump)
    return m.group(1) if m else None


def anr_dialog_package(serial: str) -> str | None:
    """Package named by a focused "Application Not Responding" window, or None.
    A launcher ANR overlay holds a static dimmed frame long enough to read as
    settled — and in record mode that polluted frame becomes a golden."""
    return parse_anr_package(dumpsys_displays(serial))


def parse_focused_window(dump: str) -> str | None:
    """Title of the window holding input focus in a `dumpsys window displays`
    dump — `<package>/<component>` for app windows, a bare label for system
    surfaces (`NotificationShade`, `Application Error: <pkg>`, the ANR
    dialog) — or None when no window holds focus (`mCurrentFocus=null`)."""
    m = re.search(
        r"mCurrentFocus=Window\{[0-9a-fA-F]+ u\d+ ([^}]+)\}", dump
    ) or re.search(r"mFocusedWindow=Window\{[0-9a-fA-F]+ u\d+ ([^}]+)\}", dump)
    return m.group(1).strip() if m else None


def window_package(title: str) -> str | None:
    """Owning package of a `<package>/<component>` window title; system
    surfaces title themselves freely and report None."""
    return title.split("/", 1)[0] if "/" in title else None


def tap_text(serial: str, text: str) -> bool:
    """Tap the center of the on-screen node showing `text` — the generic
    mechanism for system dialogs whose affordances adb has no action for."""
    subprocess.run(
        ["adb", "-s", serial, "shell", "uiautomator", "dump", "/sdcard/e2e-ui.xml"],
        capture_output=True,
    )
    xml = subprocess.run(
        ["adb", "-s", serial, "shell", "cat", "/sdcard/e2e-ui.xml"],
        capture_output=True,
    ).stdout.decode("utf-8", "replace")
    m = re.search(
        rf'text="{re.escape(text)}"[^>]*bounds="\[(\d+),(\d+)\]\[(\d+),(\d+)\]"',
        xml,
    )
    if not m:
        return False
    left, top, right, bottom = (int(g) for g in m.groups())
    adb(serial, "shell", "input", "tap",
        str((left + right) // 2), str((top + bottom) // 2))
    return True


def dismiss_anr(serial: str, package: str, seen: set[str]) -> None:
    """Dismiss a foreign package's ANR dialog. Prefer the "Wait" row — killing
    or restarting the offender just produces a cold-start ANR loop under load.
    `am kill` is a no-op on a foreground app anyway, so a package seen twice
    escalates straight to force-stop for a clean slate."""
    if package in seen:
        adb(serial, "shell", "am", "force-stop", package)
    elif not tap_text(serial, "Wait"):
        adb(serial, "shell", "am", "kill", package)
    seen.add(package)


# ---------- readiness waits ----------


def wait_for_settle(
    serial: str,
    timeout_s: float,
    poll_s: float,
    watch: ProcessWatch | None = None,
    package: str | None = None,
    anr: list[str] | None = None,
    foreign: list[str] | None = None,
) -> tuple[bool, bytes | None, float | None]:
    """Poll the framebuffer until captures stay byte-identical AND non-blank
    for MIN_STABLE_S — the "the app finished drawing something" signal.
    Single identical pairs are not enough: an app can hold an empty background
    before content arrives, or hold a transient overlay (a scrollbar mid-fade)
    static for one poll interval. With a `watch`, only frames captured while
    the process is alive count — an app that dies before first sight leaves a
    static crash dialog that would otherwise read as settled. Every poll is
    checked for an ANR dialog — a foreign package's dialog is dismissed and
    keeps the frame from counting, while an ANR in `package` itself fails the
    wait early and is reported through `anr`. A frame only counts while the
    focused window belongs to `package` — a crash dialog, the launcher, or
    any other system surface holding focus rejects the frame, and each
    rejected title is logged and reported through `foreign`. Returns
    (settled, last frame, monotonic timestamp of the first non-blank
    frame)."""
    deadline = time.monotonic() + timeout_s
    prev: bytes | None = None
    cur: bytes | None = None
    stable_since: float | None = None
    content_at: float | None = None
    wedged: set[str] = set()
    last_foreign: str | None = None
    while time.monotonic() < deadline:
        cur = capture_screen(serial)
        if watch is not None:
            alive = watch.poll()
            if watch.seen and not alive:
                return False, cur, content_at
            if not alive:
                prev = None
                stable_since = None
                time.sleep(poll_s)
                continue
        dump = dumpsys_displays(serial)
        anr_pkg = parse_anr_package(dump)
        if anr_pkg and anr_pkg != package:
            dismiss_anr(serial, anr_pkg, wedged)
            prev = None
            stable_since = None
            time.sleep(poll_s)
            continue
        if anr_pkg:
            if anr is not None:
                anr.append(anr_pkg)
            return False, cur, content_at
        if package is not None:
            focus = parse_focused_window(dump)
            if focus is None or window_package(focus) != package:
                if focus != last_foreign:
                    last_foreign = focus
                    label = focus if focus is not None else "<no focused window>"
                    if foreign is not None:
                        foreign.append(label)
                    print(
                        f"e2e: frame rejected — focused window "
                        f"'{label}' is not {package}",
                        flush=True,
                    )
                prev = None
                stable_since = None
                time.sleep(poll_s)
                continue
            last_foreign = None
        if content_at is None and cur and is_nonblank(cur):
            content_at = time.monotonic()
        if cur and cur == prev and is_nonblank(cur):
            if stable_since is None:
                stable_since = time.monotonic()
            if time.monotonic() - stable_since >= MIN_STABLE_S:
                return True, cur, content_at
        else:
            stable_since = None
        prev = cur
        time.sleep(poll_s)
    return False, cur, content_at


def wait_for_content(
    serial: str,
    timeout_s: float,
    poll_s: float,
    watch: ProcessWatch | None = None,
    package: str | None = None,
    anr: list[str] | None = None,
    foreign: list[str] | None = None,
) -> tuple[bytes | None, float | None]:
    """A smoke-mode example animates forever by definition, so "non-blank
    content on screen" is the assertion. Poll captures until content appears;
    a frame that stays flat past the deadline is the failure this exists to
    catch. With a `watch`, frames only count while the process is alive, so an
    app dead before first sight times out instead of passing on its crash
    dialog. A foreign window is non-blank too, and can wedge the compositor
    hard enough to keep the screen black — so every poll checks: an ANR
    dialog in another package is dismissed and ignored, an ANR in `package`
    itself fails the wait early and is reported through `anr`, and any
    focused window outside `package` keeps its frame from counting, with
    each rejected title logged and reported through `foreign`.
    Returns (frame, monotonic timestamp of the first non-blank capture)."""
    deadline = time.monotonic() + timeout_s
    frame = b""
    wedged: set[str] = set()
    last_foreign: str | None = None
    while time.monotonic() < deadline:
        frame = capture_screen(serial)
        if watch is not None:
            alive = watch.poll()
            if watch.seen and not alive:
                return None, None
            if not alive:
                time.sleep(poll_s)
                continue
        dump = dumpsys_displays(serial)
        anr_pkg = parse_anr_package(dump)
        if anr_pkg and anr_pkg != package:
            dismiss_anr(serial, anr_pkg, wedged)
            time.sleep(poll_s)
            continue
        if anr_pkg:
            if anr is not None:
                anr.append(anr_pkg)
            return None, None
        if package is not None:
            focus = parse_focused_window(dump)
            if focus is None or window_package(focus) != package:
                if focus != last_foreign:
                    last_foreign = focus
                    label = focus if focus is not None else "<no focused window>"
                    if foreign is not None:
                        foreign.append(label)
                    print(
                        f"e2e: frame rejected — focused window "
                        f"'{label}' is not {package}",
                        flush=True,
                    )
                time.sleep(poll_s)
                continue
            last_foreign = None
        if frame and is_nonblank(frame):
            return frame, time.monotonic()
        time.sleep(poll_s)
    return None, None


def capture_twin(
    serial: str,
    example: str,
    timeout_s: float,
    poll_s: float,
    foreign: list[str],
) -> bytes | None:
    """Launch the Compose MD3 reference host for `example` and return its
    settled screenshot, or None when no settled twin frame arrived — a frame
    the settle wait rejected for a foreign focused window is not the twin and
    is never handed back; `foreign` names the offender. The reference
    activity is force-stopped afterwards so the next launch starts cold."""
    # The twin honors the same kill-switch so both sides render the static
    # MD3 baseline — see example_config's env comment.
    adb(serial, "shell", "am", "start", "-W", "-n", REFERENCE_ACTIVITY,
        "--es", "E2EExample", example,
        "--es", "waterui.env.WATERUI_DISABLE_DYNAMIC_COLORS", "1")
    try:
        settled, frame, _ = wait_for_settle(
            serial, timeout_s, poll_s, package=REFERENCE_PACKAGE, foreign=foreign
        )
        return frame if settled else None
    finally:
        subprocess.run(
            ["adb", "-s", serial, "shell", "am", "force-stop", REFERENCE_PACKAGE],
            capture_output=True,
        )


def verify_parity(
    example: str,
    actual: Path,
    serial: str,
    cfg: dict,
    budget: float,
    artifacts_dir: Path,
) -> str | None:
    """Render the registered Compose twin and pixel-compare it against the
    WaterUI capture. Returns the failure detail — None when the twin renders
    and the diff stays inside the example's parity budget. A foreign window
    holding focus during the twin's settle wait is the failure itself: no
    twin frame is written and no comparison runs on the rejected capture."""
    twin_png = artifacts_dir / f"{example}.twin.png"
    foreign: list[str] = []
    frame = capture_twin(serial, example, cfg["settle_s"], cfg["poll_s"], foreign)
    if frame is None:
        detail = (
            f"foreign window '{foreign[-1]}' held focus"
            if foreign else f"twin for {example} produced no frame"
        )
        print(f"parity: {detail}", file=sys.stderr)
        return detail
    twin_png.write_bytes(frame)
    result = compare_images(
        twin_png, actual, cfg["tolerance"], budget,
        artifacts_dir / f"{example}.parity.diff.png",
    )
    if result == 2:
        return f"twin for {example} could not be compared"
    if result != 0:
        detail = (
            f"{example} diverges from its Compose twin beyond budget "
            f"{budget:.4%} — see {example}.parity.diff.png"
        )
        print(f"parity: {detail}", file=sys.stderr)
        return detail
    return None


# ---------- shard driver ----------


def load_manifest(manifest_path: Path) -> dict:
    if manifest_path.suffix == ".toml":
        with open(manifest_path, "rb") as handle:
            suite = tomllib.load(handle)
        return {
            "defaults": suite.get("defaults", {}),
            "examples": suite.get("fixtures", {}),
        }
    with open(manifest_path, encoding="utf-8") as handle:
        return json.load(handle)


def example_config(manifest: dict, example: str) -> dict:
    defaults = manifest.get("defaults", {})
    entry = manifest.get("examples", {}).get(example, {})
    return {
        "mode": entry.get("mode", "verify"),
        "reason": entry.get("reason", ""),
        "requires_gpu_painter": bool(entry.get("requires_gpu_painter", False)),
        "settle_s": float(entry.get("settle_timeout_seconds",
                                    defaults.get("settle_timeout_seconds", 25))),
        "poll_s": float(entry.get("poll_interval_ms",
                                  defaults.get("poll_interval_ms", 400))) / 1000,
        "tolerance": int(entry.get("pixel_tolerance",
                                   defaults.get("pixel_tolerance", 8))),
        "max_fraction": float(entry.get("max_diff_fraction",
                                        defaults.get("max_diff_fraction", 0.005))),
        # Environment delivered through the private launch-environment provider;
        # the generated MainActivity applies it via `Os.setenv` before the
        # native library loads. An example whose workload exceeds emulator
        # capacity tunes itself down here rather than being skipped.
        # WATERUI_DISABLE_DYNAMIC_COLORS pins the static MD3 baseline palette:
        # the wallpaper-seeded Material You scheme is not reproducible across
        # emulator instances, so it can never back a pixel golden.
        "env": {"WATERUI_DISABLE_DYNAMIC_COLORS": "1", **entry.get("env", {})},
    }


def run_example(
    example: str,
    cfg: dict,
    serial: str,
    repo_root: Path,
    backend_dir: Path,
    example_path: Path,
    log_file: Path,
    golden_mode: str,
    goldens_dir: Path,
    artifacts_dir: Path,
    candidates_dir: Path,
    results: list,
    parity_budget: float | None,
    arch: str,
    apksigner: str | None,
    keystore: Path | None,
    perfetto: bool,
    golden_specs: dict[str, dict[str, str]] | None = None,
    *,
    backend: str = "hydrolysis",
    painter: str = "gpu",
    debug: bool = False,
    apk_dir: Path | None = None,
) -> bool:
    if cfg["mode"] == "skip":
        print(f"Skipping {example}: {cfg['reason'] or 'no reason given'}")
        results.append((example, "SKIP", cfg["reason"]))
        return True
    if painter == "cpu" and cfg.get("requires_gpu_painter", False):
        reason = "requires GPU painter (GpuView/ExternalFrameView)"
        print(f"Skipping {example}: {reason}")
        results.append((example, "SKIP", reason))
        return True

    print(f"::group::android-e2e:{example} (mode={cfg['mode']})", flush=True)
    try:
        return _run_packaged_example(
            example, cfg, serial, repo_root, backend_dir, example_path, log_file,
            golden_mode, goldens_dir, artifacts_dir, candidates_dir, results,
            parity_budget, arch, apksigner, keystore, perfetto, golden_specs,
            backend=backend, painter=painter, debug=debug, apk_dir=apk_dir,
        )
    finally:
        print("::endgroup::", flush=True)


def _run_packaged_example(
    example: str,
    cfg: dict,
    serial: str,
    repo_root: Path,
    backend_dir: Path,
    example_path: Path,
    log_file: Path,
    golden_mode: str,
    goldens_dir: Path,
    artifacts_dir: Path,
    candidates_dir: Path,
    results: list,
    parity_budget: float | None,
    arch: str,
    apksigner: str | None,
    keystore: Path | None,
    perfetto: bool,
    golden_specs: dict[str, dict[str, str]] | None = None,
    *,
    backend: str = "hydrolysis",
    painter: str = "gpu",
    debug: bool = False,
    apk_dir: Path | None = None,
) -> bool:
    actual = artifacts_dir / f"{example}.actual.png"
    metrics: dict = {}

    def fail(detail: str) -> bool:
        # Whatever is on screen right now — a crash dialog, the installer
        # error, a black flash — is exactly the diagnostic this artifact is for.
        frame = capture_screen(serial)
        if frame:
            actual.write_bytes(frame)
        metrics.update(
            dump_meminfo(
                serial, example_path, artifacts_dir / f"{example}.meminfo.txt"
            )
        )
        dump_logcat(serial, artifacts_dir / f"{example}.logcat.txt")
        write_metrics(artifacts_dir, example, cfg, "FAIL", metrics)
        print(f"::error::Example {example}: {detail}")
        if log_file.is_file():
            print("\n".join(log_file.read_text(errors="replace").splitlines()[-100:]))
        results.append((example, "FAIL", detail))
        return False

    if backend == "android" and apk_dir is None:
        try:
            pin_android_backend(example_path, backend_dir)
        except OSError as error:
            return fail(f"cannot update {example}'s Water.toml: {error}")

    package = bundle_id(example_path)
    if not package:
        return fail("no bundle_identifier in the example's Water.toml")

    apk_is_debug = debug
    if apk_dir is not None:
        apk = apk_dir / f"{example}.apk"
        if not apk.is_file():
            return fail(f"pre-built APK missing: {apk}")
        build_meta = apk_dir / f"{example}.build.json"
        if build_meta.is_file():
            try:
                meta = json.loads(build_meta.read_text(encoding="utf-8"))
                if "package_ms" in meta:
                    metrics["package_ms"] = meta["package_ms"]
                if "debug" in meta:
                    apk_is_debug = bool(meta["debug"])
            except (OSError, json.JSONDecodeError):
                pass
    else:
        try:
            apk, metrics["package_ms"] = package_example(
                repo_root,
                example_path,
                arch,
                log_file,
                backend=backend,
                painter=painter,
                debug=debug,
            )
        except RuntimeError as error:
            return fail(str(error))
    metrics["apk_bytes"] = apk.stat().st_size
    metrics.update(apk_breakdown(apk))

    try:
        if not apk_is_debug:
            if apksigner is None or keystore is None:
                return fail("release APK requires apksigner and keystore")
            sign_apk(apksigner, keystore, apk)
        # A previous install under a different signature (a debug `water run`,
        # an older e2e keystore) makes `install -r` fail with
        # INSTALL_FAILED_UPDATE_INCOMPATIBLE — uninstall first, it is cheap.
        subprocess.run(
            ["adb", "-s", serial, "shell", "pm", "uninstall", package],
            capture_output=True,
        )
        install_out = install_apk(serial, apk)
    except subprocess.CalledProcessError as error:
        return fail(f"sign/install failed: {error}")
    if "Success" not in install_out:
        return fail(f"adb install rejected the APK: {install_out.strip()}")

    with launch_environment(serial, package, cfg["env"]) as environment_args:
        trace_proc = None
        trace_remote = ""
        if perfetto:
            trace_proc, trace_remote = start_perfetto(
                serial, example, cfg["settle_s"] + 15
            )
        clear_logcat(serial)
        launch_device_ms = device_now_ms(serial)
        launch_t = time.monotonic()
        try:
            launch_out = launch_app(serial, package, environment_args)
        except subprocess.CalledProcessError as error:
            return fail(f"am start failed: {error}")
        if "Error" in launch_out:
            return fail(f"am start rejected the activity: {launch_out.strip()}")

        sampler = start_proc_sampler(serial, package, cfg["settle_s"] + 20)
        watch = ProcessWatch(serial, package)
        status = "PASS"
        abort = watch.abort_reason()
        died: str | None = None
        settled_at_ms: int | None = None
        try:
            if cfg["mode"] == "verify":
                anr_pkgs: list[str] = []
                foreign_windows: list[str] = []
                settled, frame, content_at = wait_for_settle(
                    serial, cfg["settle_s"], cfg["poll_s"], watch=watch,
                    package=package, anr=anr_pkgs, foreign=foreign_windows,
                )
                if settled:
                    settled_at_ms = int((time.monotonic() - launch_t) * 1000)
                abort = abort or watch.abort_reason()
                detail = "settled" if settled else (
                    f"app ANR: {anr_pkgs[0]} not responding" if anr_pkgs else
                    f"{abort}, compared the final frame" if abort else
                    "app process never appeared after am start" if not watch.seen else
                    f"foreign window '{foreign_windows[-1]}' held focus"
                    if foreign_windows else
                    f"no settled frame within {cfg['settle_s']:g}s; compared the final frame"
                )
                if not frame:
                    detail += "; no framebuffer capture at all"
                    status = "FAIL"
                elif not watch.seen:
                    # The frame is a crash dialog or the launcher, not the app —
                    # keep it as a forensic artifact but do not compare it.
                    actual.write_bytes(frame)
                    status = "FAIL"
                elif not settled and foreign_windows:
                    # Focus never returned to the app — the captured frame is
                    # the foreign window. Keep it for forensics but never
                    # compare it or record it as a golden.
                    actual.write_bytes(frame)
                    status = "FAIL"
                else:
                    actual.write_bytes(frame)
                    if not is_nonblank(frame):
                        status = "FAIL"
                        detail += "; screen stayed blank"
                    elif not verify_golden(
                        example,
                        actual,
                        cfg,
                        golden_mode,
                        goldens_dir,
                        artifacts_dir,
                        golden_specs=golden_specs,
                    ):
                        status = "FAIL"
                        detail += "; diverges from golden"
                    elif parity_budget is not None and golden_mode != "record":
                        parity_detail = verify_parity(
                            example, actual, serial, cfg, parity_budget, artifacts_dir
                        )
                        if parity_detail is not None:
                            status = "FAIL"
                            detail += f"; {parity_detail}"
                if abort and status != "FAIL":
                    status = "FAIL"
            else:  # smoke
                anr_pkgs = []
                foreign_windows = []
                frame, content_at = wait_for_content(
                    serial, cfg["settle_s"], cfg["poll_s"], watch=watch,
                    package=package, anr=anr_pkgs, foreign=foreign_windows,
                )
                abort = abort or watch.abort_reason()
                if frame is None:
                    status = "FAIL"
                    detail = (
                        f"app ANR: {anr_pkgs[0]} not responding" if anr_pkgs else
                        abort or (
                            "app process never appeared after am start"
                            if not watch.seen else
                            f"foreign window '{foreign_windows[-1]}' held focus"
                            if foreign_windows else
                            f"screen stayed blank for {cfg['settle_s']:g}s after startup"
                        )
                    )
                    last = capture_screen(serial)
                    if last:
                        actual.write_bytes(last)
                else:
                    actual.write_bytes(frame)
                    detail = "non-blank content on screen"
            # All probes run while the process is still alive — after force_stop
            # pidof is empty and every one of them reports nothing.
            try:
                metrics.update(
                    collect_proc_sampler(
                        sampler, artifacts_dir / f"{example}.procstats.txt"
                    )
                )
                metrics.update(
                    dump_gfxinfo(
                        serial, package,
                        artifacts_dir / f"{example}.gfxinfo.txt",
                        artifacts_dir / f"{example}.framestats.txt",
                    )
                )
                metrics.update(
                    dump_meminfo(
                        serial, example_path,
                        artifacts_dir / f"{example}.meminfo.txt"
                    )
                )
                if trace_proc is not None:
                    stop_perfetto(
                        serial, trace_proc, trace_remote,
                        artifacts_dir / f"{example}.pftrace",
                    )
                ready_ms = root_ready_ms(serial, launch_device_ms)
                if ready_ms is not None:
                    metrics["root_ready_ms"] = ready_ms
            except (subprocess.CalledProcessError, OSError) as error:
                print(f"::warning::{example}: perf probes incomplete: {error}")
            # Sample before force_stop — afterwards pidof is always empty and the
            # watcher would report a death we caused ourselves.
            died = watch.abort_reason()
        finally:
            force_stop(serial, package)
        displayed = displayed_time_ms(serial, example_path)
        if displayed is not None:
            metrics["displayed_ms"] = displayed
        if content_at is not None:
            metrics["launch_to_first_frame_ms"] = int((content_at - launch_t) * 1000)
        if settled_at_ms is not None:
            metrics["settle_ms"] = settled_at_ms
        write_metrics(artifacts_dir, example, cfg, status, metrics)

        logcat_excerpt: list[str] = []
        if status == "FAIL":
            logcat_excerpt = dump_logcat(serial, artifacts_dir / f"{example}.logcat.txt")
            if died:
                detail += f"; {died} during capture — see logcat"

        if golden_mode == "record" and cfg["mode"] == "verify" and settled:
            (candidates_dir / f"{example}.png").write_bytes(actual.read_bytes())

        if status == "FAIL":
            print(f"::error::Example {example}: {detail}")
            if log_file.is_file():
                print("\n".join(log_file.read_text(errors="replace").splitlines()[-50:]))
            if logcat_excerpt:
                print("\n".join(logcat_excerpt))
        else:
            print(f"Example {example}: {detail}")
        results.append((example, status, detail))
        return status != "FAIL"


class GoldenError(RuntimeError):
    """Raised when a baseline golden cannot be fetched or fails verification."""


def load_golden_specs(suite_path: Path = DEFAULT_SUITE_PATH) -> dict[str, dict[str, str]]:
    """Load per-fixture golden source revisions and SHA-256 hashes from suite.toml."""
    if not suite_path.is_file():
        raise GoldenError(f"golden manifest not found: {suite_path}")
    with suite_path.open("rb") as handle:
        suite = tomllib.load(handle)

    provenance = suite.get("provenance", {}).get("android_backend", {})
    default_repo = str(provenance.get("repository", "")).strip()
    specs: dict[str, dict[str, str]] = {}
    for name, fixture in suite.get("fixtures", {}).items():
        if not isinstance(fixture, dict):
            continue
        fields = ("golden_revision", "golden_path", "golden_sha256")
        present = [key for key in fields if key in fixture]
        if not present:
            continue
        if len(present) != len(fields):
            missing = [key for key in fields if key not in fixture]
            raise GoldenError(
                f"{suite_path}: fixture {name!r} is missing {', '.join(missing)}"
            )
        repo = str(fixture.get("golden_repository", default_repo)).strip()
        revision = str(fixture["golden_revision"]).strip()
        golden_path = str(fixture["golden_path"]).strip().lstrip("/")
        sha256 = str(fixture["golden_sha256"]).strip().lower()
        if not repo or not revision or not golden_path:
            raise GoldenError(
                f"{suite_path}: fixture {name!r} has an empty golden source field"
            )
        if not _SHA256_RE.match(sha256):
            raise GoldenError(
                f"{suite_path}: fixture {name!r} has invalid golden_sha256 {sha256!r}"
            )
        specs[name] = {
            "repository": repo,
            "revision": revision,
            "path": golden_path,
            "sha256": sha256,
        }
    return specs


def _sha256_verify(data: bytes, expected_sha256: str, label: str) -> None:
    actual_sha256 = hashlib.sha256(data).hexdigest()
    if actual_sha256 != expected_sha256.lower():
        raise GoldenError(
            f"golden SHA-256 mismatch for {label}: "
            f"expected {expected_sha256.lower()}, got {actual_sha256}"
        )


def fetch_golden_bytes(
    repository: str, revision: str, golden_path: str, *, timeout: float = 30.0
) -> bytes:
    """Download a pinned golden image from GitHub raw content."""
    url = f"https://raw.githubusercontent.com/{repository}/{revision}/{golden_path.lstrip('/')}"
    try:
        with urllib.request.urlopen(url, timeout=timeout) as response:
            status = getattr(response, "status", 200)
            if status != 200:
                raise GoldenError(f"HTTP {status} fetching golden {url}")
            return response.read()
    except (urllib.error.URLError, OSError) as exc:
        raise GoldenError(f"failed to fetch golden {url}: {exc}") from exc


def ensure_golden(
    example: str,
    goldens_dir: Path,
    spec: dict[str, str] | None,
    *,
    fetch: Callable[[str, str, str], bytes] = fetch_golden_bytes,
) -> Path:
    """Return the local golden path after fetching (if needed) and verifying its SHA-256."""
    if spec is None:
        raise GoldenError(
            f"missing golden specification for {example!r} in suite.toml"
        )
    golden = goldens_dir / f"{example}.png"
    expected_sha256 = spec["sha256"]
    if golden.is_file():
        _sha256_verify(golden.read_bytes(), expected_sha256, str(golden))
        return golden

    data = fetch(spec["repository"], spec["revision"], spec["path"])
    _sha256_verify(
        data,
        expected_sha256,
        f"{spec['repository']}@{spec['revision']}:{spec['path']}",
    )
    goldens_dir.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{example}.", suffix=".tmp", dir=goldens_dir)
    try:
        with os.fdopen(fd, "wb") as handle:
            handle.write(data)
        os.replace(tmp_name, golden)
    except Exception:
        if os.path.exists(tmp_name):
            os.unlink(tmp_name)
        raise
    return golden


def fetch_goldens(
    examples: Iterable[str] | None = None,
    goldens_dir: Path = DEFAULT_GOLDENS_DIR,
    suite_path: Path = DEFAULT_SUITE_PATH,
    *,
    fetch: Callable[[str, str, str], bytes] = fetch_golden_bytes,
) -> dict[str, Path]:
    """Fetch and SHA-256-verify goldens listed in suite.toml."""
    specs = load_golden_specs(suite_path)
    targets = sorted(specs.keys()) if examples is None else list(examples)
    resolved: dict[str, Path] = {}
    for example in targets:
        resolved[example] = ensure_golden(
            example, goldens_dir, specs.get(example), fetch=fetch
        )
    return resolved


def verify_golden(
    example: str,
    actual: Path,
    cfg: dict,
    golden_mode: str,
    goldens_dir: Path,
    artifacts_dir: Path,
    *,
    suite_path: Path | None = None,
    golden_specs: dict[str, dict[str, str]] | None = None,
    fetch: Callable[[str, str, str], bytes] = fetch_golden_bytes,
) -> bool:
    golden = goldens_dir / f"{example}.png"
    diff_out = artifacts_dir / f"{example}.diff.png"

    if golden_mode == "smoke":
        return True

    if golden_mode == "record":
        if not golden.is_file():
            return True
        compare_images(
            golden, actual, cfg["tolerance"], cfg["max_fraction"], diff_out
        )
        return True

    specs = (
        golden_specs
        if golden_specs is not None
        else load_golden_specs(suite_path or DEFAULT_SUITE_PATH)
    )
    golden = ensure_golden(example, goldens_dir, specs.get(example), fetch=fetch)
    result = compare_images(
        golden, actual, cfg["tolerance"], cfg["max_fraction"], diff_out
    )
    return result == 0


def _discover_examples(examples_root: Path) -> list[str]:
    examples = sorted(
        entry.name
        for entry in examples_root.iterdir()
        if entry.is_dir() and (entry / "src" / "lib.rs").is_file()
    )
    if not examples:
        sys.exit(f"No runnable examples found under {examples_root}")
    return examples


def _resolve_manifest_path(
    args: argparse.Namespace,
    backend_dir: Path,
    suite_path: Path,
    backend: str,
) -> Path:
    if args.manifest:
        return Path(args.manifest)
    if backend == "hydrolysis" and suite_path.is_file():
        return suite_path
    if (BENCH_DIR / "reference" / "manifest.json").is_file():
        return BENCH_DIR / "reference" / "manifest.json"
    if suite_path.is_file():
        return suite_path
    return backend_dir / "e2e" / "manifest.json"


def cmd_build_shard(args: argparse.Namespace) -> int:
    repo_root = Path(args.repo_root).resolve()
    backend_dir = Path(__file__).resolve().parents[2]
    examples_root = repo_root / "examples"
    suite_path = Path(args.suite) if args.suite else DEFAULT_SUITE_PATH
    if args.suite and not suite_path.is_file():
        sys.exit(f"Suite manifest not found: {suite_path}")
    manifest_path = _resolve_manifest_path(args, backend_dir, suite_path, args.backend)
    out_dir = Path(args.out_dir).resolve()
    log_dir = Path(args.log_dir) if args.log_dir else out_dir / "logs"
    out_dir.mkdir(parents=True, exist_ok=True)
    log_dir.mkdir(parents=True, exist_ok=True)

    if not manifest_path.is_file():
        sys.exit(f"Example manifest not found: {manifest_path}")
    if not examples_root.is_dir():
        sys.exit(f"Examples directory not found: {examples_root}")
    if subprocess.run(["which", "water"], capture_output=True).returncode != 0:
        sys.exit("water not found in PATH.")

    examples = _discover_examples(examples_root)
    assigned = [
        name for index, name in enumerate(examples)
        if index % args.shard_total == args.shard_index
    ]
    if not assigned:
        print(f"Build shard {args.shard_index}/{args.shard_total} has no examples assigned.")
        return 0

    manifest = load_manifest(manifest_path)
    print(
        f"Build shard {args.shard_index}/{args.shard_total} packaging {len(assigned)} "
        f"examples (backend={args.backend}, painter={args.painter}, arch={args.arch}, "
        f"debug={args.debug})"
    )
    print(f"Assigned examples: {' '.join(assigned)}")

    failures: list[str] = []
    for example in assigned:
        cfg = example_config(manifest, example)
        if cfg["mode"] == "skip":
            print(f"Skipping {example}: {cfg['reason'] or 'no reason given'}")
            continue
        if args.only_gpu_painter and not cfg["requires_gpu_painter"]:
            continue
        if args.painter == "cpu" and cfg["requires_gpu_painter"]:
            print(f"Skipping {example}: requires GPU painter (GpuView/ExternalFrameView)")
            continue
        example_path = examples_root / example
        log_file = log_dir / f"{example}.build.log"
        print(f"::group::android-e2e-build:{example}", flush=True)
        try:
            apk, package_ms = package_example(
                repo_root,
                example_path,
                args.arch,
                log_file,
                backend=args.backend,
                painter=args.painter,
                debug=args.debug,
            )
            dst_apk = out_dir / f"{example}.apk"
            dst_apk.write_bytes(apk.read_bytes())
            (out_dir / f"{example}.build.json").write_text(
                json.dumps(
                    {
                        "example": example,
                        "package": bundle_id(example_path),
                        "apk": dst_apk.name,
                        "apk_bytes": dst_apk.stat().st_size,
                        "package_ms": package_ms,
                        "debug": args.debug,
                        "backend": args.backend,
                        "painter": args.painter,
                        "arch": args.arch,
                    },
                    indent=2,
                )
                + "\n",
                encoding="utf-8",
            )
            print(f"Packaged {example} -> {dst_apk} ({dst_apk.stat().st_size} bytes, {package_ms} ms)")
        except RuntimeError as error:
            print(f"::error::Build failed for {example}: {error}")
            if log_file.is_file():
                print("\n".join(log_file.read_text(errors="replace").splitlines()[-100:]))
            failures.append(example)
        finally:
            print("::endgroup::", flush=True)

    if failures:
        print(f"Failed builds: {' '.join(failures)}", file=sys.stderr)
        return 1
    return 0


def cmd_run_shard(args: argparse.Namespace) -> int:
    repo_root = Path(args.repo_root).resolve()
    # The backend is its own repository now — the script's location is the
    # backend root wherever the workflow checked it out.
    backend_dir = Path(__file__).resolve().parents[2]
    examples_root = repo_root / "examples"

    suite_path = Path(args.suite) if args.suite else DEFAULT_SUITE_PATH
    if args.suite and not suite_path.is_file():
        sys.exit(f"Suite manifest not found: {suite_path}")
    log_dir = Path(args.log_dir or backend_dir / "ci-logs")
    manifest_path = _resolve_manifest_path(args, backend_dir, suite_path, args.backend)
    goldens_dir = Path(
        args.goldens_dir
        or (DEFAULT_GOLDENS_DIR if suite_path.is_file() else backend_dir / "e2e" / "goldens")
    )
    golden_specs = load_golden_specs(suite_path) if suite_path.is_file() else {}
    artifacts_dir = Path(args.artifacts_dir or backend_dir / "ci-artifacts")
    candidates_dir = artifacts_dir / "candidates"
    apk_dir = Path(args.apk_dir).resolve() if args.apk_dir else None
    for directory in (log_dir, artifacts_dir, candidates_dir):
        directory.mkdir(parents=True, exist_ok=True)

    if not manifest_path.is_file():
        sys.exit(f"Example manifest not found: {manifest_path}")
    if not examples_root.is_dir():
        sys.exit(f"Examples directory not found: {examples_root}")
    required_tools = ["adb"]
    if apk_dir is None:
        required_tools.append("water")
    if not args.debug:
        required_tools.append("keytool")
    for tool in required_tools:
        if subprocess.run(["which", tool], capture_output=True).returncode != 0:
            sys.exit(f"{tool} not found in PATH.")

    serial = os.environ.get("ANDROID_SERIAL") or detect_serial()
    abi = device_abi(serial)
    arch = CLI_ARCH_FOR_ABI[abi]
    apksigner: str | None = None
    keystore: Path | None = None
    if not args.debug:
        apksigner = find_apksigner()
        keystore = artifacts_dir / "e2e.keystore"
        ensure_keystore(keystore)

    # Runnable examples: directories carrying a src/lib.rs, sorted once and
    # split round-robin across shards.
    examples = _discover_examples(examples_root)
    assigned = [
        name for index, name in enumerate(examples)
        if index % args.shard_total == args.shard_index
    ]
    if not assigned:
        print(f"Shard {args.shard_index}/{args.shard_total} has no examples assigned.")
        return 0

    print(
        f"Shard {args.shard_index}/{args.shard_total} running {len(assigned)} "
        f"examples on {serial} (backend={args.backend}, painter={args.painter}, "
        f"golden-mode={args.golden_mode})"
    )
    print(f"Assigned examples: {' '.join(assigned)}")
    print(f"Android backend under test: {backend_dir}")

    manifest = load_manifest(manifest_path)

    # Compose MD3 parity: twins registered in parity-budgets.json get a
    # pixel-compare against the reference host after the golden check. Only
    # active when the workflow built and passed --reference-apk.
    parity_budgets: dict[str, float] = {}
    if args.reference_apk:
        budgets_path = backend_dir / "e2e" / "parity-budgets.json"
        if budgets_path.is_file():
            budgets = json.loads(budgets_path.read_text())
            parity_budgets = {
                name: float(budgets.get("examples", {}).get(name, budgets.get("default", PARITY_DEFAULT)))
                for name in budgets.get("examples", {})
            }
        if parity_budgets:
            adb(serial, "install", "-r", args.reference_apk)
        else:
            print("::warning::--reference-apk given but no twins are registered in parity-budgets.json")

    results: list[tuple[str, str, str]] = []
    failures: list[str] = []
    try:
        configure_logcat_buffer(serial)
        enter_demo_mode(serial)
        install_proc_sampler(serial, artifacts_dir)
        if args.golden_mode != "smoke" and not ensure_system_bars(serial):
            print(
                "::warning::status-bar inset is zero after SystemUI restart — "
                "verify-mode examples on this emulator may compare offset"
            )
        for example in assigned:
            try:
                ok = run_example(
                    example,
                    example_config(manifest, example),
                    serial,
                    repo_root,
                    backend_dir,
                    examples_root / example,
                    log_dir / f"{example}.log",
                    args.golden_mode,
                    goldens_dir,
                    artifacts_dir,
                    candidates_dir,
                    results,
                    parity_budgets.get(example),
                    arch,
                    apksigner,
                    keystore,
                    args.perfetto,
                    golden_specs,
                    backend=args.backend,
                    painter=args.painter,
                    debug=args.debug,
                    apk_dir=apk_dir,
                )
            except EmulatorLostError:
                results.append((example, "FAIL", f"emulator {serial} lost mid-run"))
                failures.append(example)
                raise
            if not ok:
                failures.append(example)
    except EmulatorLostError:
        # Nothing downstream of a dead emulator can run; account for every
        # un-attempted example so the results table tells the whole story.
        for example in assigned:
            if all(name != example for name, _, _ in results):
                results.append((example, "SKIP", f"emulator {serial} lost"))
        print(f"Emulator {serial} is no longer reachable.", file=sys.stderr)

    print(f"---- shard {args.shard_index}/{args.shard_total} results ----", flush=True)
    width = max(len(name) for name, _, _ in results)
    for name, status, detail in results:
        print(f"{name:<{width}}  {status:<5}  {detail}", flush=True)

    # Merge the per-example metric files this shard produced into one
    # manifest — the nightly aggregation job collects these across shards.
    shard_metrics = []
    for name in assigned:
        metrics_file = artifacts_dir / f"{name}.metrics.json"
        if not metrics_file.is_file():
            continue
        try:
            shard_metrics.append(json.loads(metrics_file.read_text()))
        except (OSError, json.JSONDecodeError):
            continue
    if shard_metrics:
        (artifacts_dir / f"metrics-shard-{args.shard_index}.json").write_text(
            json.dumps(shard_metrics, indent=2) + "\n"
        )
        print(f"---- shard {args.shard_index} metrics ----", flush=True)
        for entry in shard_metrics:
            pss = entry.get("total_pss_kb")
            pss_mb = f"{pss / 1024:.1f} MB" if pss else "-"
            apk = entry.get("apk_bytes")
            apk_mb = f"{apk / 1024 / 1024:.1f} MB" if apk else "-"
            displayed = entry.get("displayed_ms")
            first = entry.get("launch_to_first_frame_ms")
            print(
                f"{entry['example']:<{width}}  APK {apk_mb:<9}  PSS {pss_mb:<9}  "
                f"displayed {displayed or '-'} ms  "
                f"first frame {first or '-'} ms",
                flush=True,
            )

    if failures:
        print(f"Failed examples: {' '.join(failures)}", file=sys.stderr)
        return 1
    return 0


def cmd_nonblank(path: str) -> int:
    from PIL import Image, ImageStat

    data = Path(path).read_bytes()
    image = Image.open(BytesIO(data)).convert("L").resize(DOWNSCALE)
    stddev = ImageStat.Stat(image).stddev[0]
    print(f"nonblank: luminance stddev {stddev:.2f} (min {BLANK_STDDEV})")
    if stddev < BLANK_STDDEV:
        print("nonblank: screen is effectively a flat color", file=sys.stderr)
        return 1
    return 0


def cmd_compare(args: argparse.Namespace) -> int:
    return compare_images(
        Path(args.golden), Path(args.actual),
        args.tolerance, args.max_fraction, Path(args.diff_out),
    )


def cmd_guard_anr(args: argparse.Namespace) -> int:
    """Until the deadline or SIGTERM: dismiss ANR dialogs naming packages
    outside --protect. Runs beside the instrumentation leg, where an overlay
    holding window focus makes Espresso time out waiting for a focused root;
    an ANR in the test app itself is a real failure and left alone."""
    serial = detect_serial()
    protected = set(args.protect)
    wedged: set[str] = set()
    deadline = time.monotonic() + args.duration_s
    while time.monotonic() < deadline:
        pkg = anr_dialog_package(serial)
        if pkg and pkg not in protected:
            print(f"guard-anr: dismissing ANR dialog for {pkg}", flush=True)
            dismiss_anr(serial, pkg, wedged)
        elif pkg:
            print(f"guard-anr: ANR in protected {pkg} — leaving it", flush=True)
        time.sleep(1)
    return 0


def cmd_rust_target(args: argparse.Namespace) -> int:
    if args.arch == "all":
        print(" ".join(ALL_RUST_TARGETS))
    else:
        print(RUST_TARGET_FOR_ARCH[args.arch])
    return 0


def cmd_pin_backend(args: argparse.Namespace) -> int:
    # Same derivation as run-shard: the script lives under the backend
    # repository root wherever the workflow checked it out.
    backend_dir = Path(__file__).resolve().parents[2]
    print(pin_android_backend(Path(args.example_path), backend_dir))
    return 0


def cmd_fetch_goldens(args: argparse.Namespace) -> int:
    suite_path = Path(args.suite) if args.suite else DEFAULT_SUITE_PATH
    goldens_dir = Path(args.goldens_dir) if args.goldens_dir else DEFAULT_GOLDENS_DIR
    examples = args.examples or None
    try:
        resolved = fetch_goldens(examples, goldens_dir, suite_path)
    except GoldenError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1
    for example, path in resolved.items():
        print(f"{example}\t{path}")
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    build = sub.add_parser("build-shard", help="package this shard's share of the examples into APKs")
    build.add_argument("--repo-root", required=True,
                       help="path to the checked-out waterui repository")
    build.add_argument("--shard-index", required=True, type=int)
    build.add_argument("--shard-total", required=True, type=int)
    build.add_argument("--out-dir", required=True,
                       help="directory to write <example>.apk and <example>.build.json files")
    build.add_argument("--arch", choices=sorted(CLI_ARCH_FOR_ABI.values()), default="x86-64")
    build.add_argument("--backend", choices=("hydrolysis", "android"), default="hydrolysis")
    build.add_argument("--painter", choices=("gpu", "cpu", "hwui"), default="gpu")
    build.add_argument("--only-gpu-painter", action="store_true",
                       help="package only fixtures marked requires_gpu_painter = true")
    build.add_argument("--debug", action="store_true",
                       help="package debug APKs instead of release APKs")
    build.add_argument("--log-dir")
    build.add_argument("--manifest")
    build.add_argument("--suite")
    build.set_defaults(func=cmd_build_shard)

    shard = sub.add_parser("run-shard", help="run this shard's share of the examples")
    shard.add_argument("--repo-root", required=True,
                       help="path to the checked-out waterui repository")
    shard.add_argument("--shard-index", required=True, type=int)
    shard.add_argument("--shard-total", required=True, type=int)
    shard.add_argument("--golden-mode", choices=("enforce", "record", "smoke"), default="enforce")
    shard.add_argument("--backend", choices=("hydrolysis", "android"), default="hydrolysis")
    shard.add_argument("--painter", choices=("gpu", "cpu", "hwui"), default="gpu")
    shard.add_argument("--debug", action="store_true",
                       help="use debug-signed APKs (skip ephemeral release signing)")
    shard.add_argument("--apk-dir",
                       help="directory containing pre-built <example>.apk files from build-shard")
    shard.add_argument("--log-dir")
    shard.add_argument("--manifest")
    shard.add_argument("--suite")
    shard.add_argument("--goldens-dir")
    shard.add_argument("--artifacts-dir")
    shard.add_argument("--reference-apk",
                       help="Compose MD3 reference APK; enables twin parity checks")
    shard.add_argument("--perfetto", action="store_true",
                       help="record a perfetto system trace around each example "
                            "launch; one <example>.pftrace artifact per example")
    shard.set_defaults(func=cmd_run_shard)

    nonblank = sub.add_parser("nonblank", help="reject a flat-color screenshot")
    nonblank.add_argument("png")
    nonblank.set_defaults(func=lambda a: cmd_nonblank(a.png))

    compare = sub.add_parser("compare", help="compare a screenshot to its golden")
    compare.add_argument("golden")
    compare.add_argument("actual")
    compare.add_argument("tolerance", type=int)
    compare.add_argument("max_fraction", type=float)
    compare.add_argument("diff_out")
    compare.set_defaults(func=cmd_compare)

    guard = sub.add_parser(
        "guard-anr",
        help="dismiss foreign-package ANR dialogs until the deadline",
    )
    guard.add_argument("--duration-s", type=int, default=1200)
    guard.add_argument("--protect", action="append", default=[],
                       help="package whose own ANR is a real failure, not an overlay to dismiss")
    guard.set_defaults(func=cmd_guard_anr)

    rt = sub.add_parser(
        "rust-target",
        help="print the Rust target triples for an emulator arch, or 'all'",
    )
    rt.add_argument("arch", choices=[*sorted(RUST_TARGET_FOR_ARCH), "all"])
    rt.set_defaults(func=cmd_rust_target)

    pin = sub.add_parser(
        "pin-backend",
        help="point an example's Water.toml at this android-backend checkout",
    )
    pin.add_argument("example_path",
                     help="path to the example whose Water.toml gains backend_path")
    pin.set_defaults(func=cmd_pin_backend)

    fetch_cmd = sub.add_parser(
        "fetch-goldens",
        help="fetch and SHA-256-verify baseline goldens from suite.toml",
    )
    fetch_cmd.add_argument("--suite", help="path to suite.toml")
    fetch_cmd.add_argument("--goldens-dir", help="destination directory for cached PNGs")
    fetch_cmd.add_argument("examples", nargs="*", help="optional fixture names (defaults to all recorded baselines)")
    fetch_cmd.set_defaults(func=cmd_fetch_goldens)

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if getattr(args, "shard_total", 1) <= 0:
        sys.exit("--shard-total must be > 0")
    if hasattr(args, "shard_index") and not (0 <= args.shard_index < args.shard_total):
        sys.exit("--shard-index must be within [0, shard-total)")
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
