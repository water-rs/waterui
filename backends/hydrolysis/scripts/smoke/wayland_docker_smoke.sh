#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
IMAGE="waterui-hydrolysis-wayland-smoke:latest"
DOCKERFILE="${ROOT_DIR}/backends/hydrolysis/scripts/docker/wayland-smoke.Dockerfile"

docker build -f "${DOCKERFILE}" -t "${IMAGE}" "${ROOT_DIR}"

exec docker run --rm -t \
    -v "${ROOT_DIR}:/work" \
    -w /work \
    -e "HYDROLYSIS_WAYLAND_EXAMPLE=${HYDROLYSIS_WAYLAND_EXAMPLE:-wayland_smoke}" \
    -e "HYDROLYSIS_WAYLAND_ARTIFACT=${HYDROLYSIS_WAYLAND_ARTIFACT:-}" \
    -e "HYDROLYSIS_WAYLAND_SECONDS=${HYDROLYSIS_WAYLAND_SECONDS:-15}" \
    -e "HYDROLYSIS_WAYLAND_OUTPUT_WIDTH=${HYDROLYSIS_WAYLAND_OUTPUT_WIDTH:-1920}" \
    -e "HYDROLYSIS_WAYLAND_OUTPUT_HEIGHT=${HYDROLYSIS_WAYLAND_OUTPUT_HEIGHT:-1080}" \
    -e "HYDROLYSIS_WAYLAND_OUTPUT_SCALE=${HYDROLYSIS_WAYLAND_OUTPUT_SCALE:-1}" \
    -e "HYDROLYSIS_WAYLAND_WGPU_BACKEND=${HYDROLYSIS_WAYLAND_WGPU_BACKEND:-vulkan}" \
    "${IMAGE}" \
    hydrolysis-smoke "$@"
