#!/usr/bin/env bash
set -euo pipefail

for target in wgpu_canvas wgpu_canvas_edges wgpu_canvas/support; do
    result=$(printf 'crates/gpui_platform/tests/%s.rs\0' "$target" | "$(dirname "$0")/ci-changes.sh")
    for expected in platform=true linux=true windows=true native_macos=true web=false test_crates=gpui_platform; do
        grep -Fx "$expected" <<< "$result" >/dev/null || { echo "$target: expected $expected" >&2; exit 1; }
    done
done
