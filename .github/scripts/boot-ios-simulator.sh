#!/usr/bin/env bash
# Boot an existing iOS simulator and verify it actually reached the Booted state.
#
# `xcrun simctl bootstatus -b` can exit 0 after `Status=4294967295` while the
# simulator remains `Shutdown` (for example when CoreSimulator/cryptexd rejects
# an initial runtime mount during Data Migration). Waiting on runtimes and
# checking `simctl list devices -j` ensures we never proceed against a Shutdown
# device.

set -euo pipefail

simulator_udid="${1:-}"
if [[ -z "${simulator_udid}" ]]; then
  echo "::error::Usage: $0 <simulator-udid>" >&2
  exit 2
fi

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

device_status() {
  python3 - "${simulator_udid}" <<'PY'
import json
import subprocess
import sys

udid = sys.argv[1]
proc = subprocess.run(
    ["xcrun", "simctl", "list", "devices", "-j"],
    capture_output=True,
    text=True,
    check=False,
)
if proc.returncode != 0:
    print(f"error|unknown|{proc.stderr.strip()}")
    sys.exit(0)

data = json.loads(proc.stdout)
for devices in data.get("devices", {}).values():
    for dev in devices:
        if dev.get("udid") == udid:
            avail = "true" if dev.get("isAvailable", False) else "false"
            state = dev.get("state", "Unknown")
            err = (dev.get("availabilityError") or "").replace("\n", " ").replace("|", "/")
            print(f"{avail}|{state}|{err}")
            sys.exit(0)

print("missing|Missing|device UDID not listed")
PY
}

max_attempts=6
for attempt in $(seq 1 "${max_attempts}"); do
  IFS='|' read -r is_available state avail_error <<<"$(device_status)"
  if [[ "${is_available}" == "true" && "${state}" == "Booted" ]]; then
    echo "Simulator ${simulator_udid} is Booted." >&2
    exit 0
  fi

  if [[ "${is_available}" != "true" ]]; then
    "${script_dir}/wait-simulator-runtimes.sh" --require-ios || true
  fi

  xcrun simctl boot "${simulator_udid}" >/dev/null 2>&1 || true
  xcrun simctl bootstatus "${simulator_udid}" -b || true

  IFS='|' read -r is_available state avail_error <<<"$(device_status)"
  if [[ "${is_available}" == "true" && "${state}" == "Booted" ]]; then
    echo "Simulator ${simulator_udid} booted (attempt ${attempt}/${max_attempts})." >&2
    exit 0
  fi

  echo "boot-ios-simulator: attempt ${attempt}/${max_attempts} left ${simulator_udid} in state=${state} isAvailable=${is_available} (${avail_error})" >&2
  if (( attempt < max_attempts )); then
    sleep 5
  fi
done

echo "::error::Simulator ${simulator_udid} failed to reach Booted state after ${max_attempts} attempts (state=${state}, isAvailable=${is_available}, error=${avail_error})." >&2
exit 1
