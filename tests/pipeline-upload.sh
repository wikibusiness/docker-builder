#!/usr/bin/env bash
set -euo pipefail

: "${IMGBUILD:?path to imgbuild}" "${IMGBUILD_CI_IMAGE:?destination repository}"
root=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/imgbuild-pipeline.XXXXXXXX")
trap 'rm -rf "$root"' EXIT
mkdir "$root/context"
printf 'FROM scratch\nCOPY data /data\n' > "$root/context/Dockerfile"
dd if=/dev/urandom of="$root/context/data" bs=1048576 count=130 2>/dev/null
export IMGBUILD_CACHE_DIR=$root/cache IMGBUILD_LAYER_TIMING=1 IMGBUILD_TRACE=1 IMGBUILD_PIPELINE_UPLOAD=1

build() {
  "$IMGBUILD" build --dockerfile "$root/context/Dockerfile" --context "$root/context" --platforms linux/arm64 \
    --work "$root/work" --dest "$IMGBUILD_CI_IMAGE:${root##*/}-$1" > "$root/$1.digest" 2> "$root/$1.log" \
    || { cat "$root/$1.log"; exit 1; }
  cat "$root/$1.log"
}

build cold
patches=$(grep -c 'ms PATCH ' "$root/cold.log")
test "$patches" -ge 1 && test "$patches" -le 3
awk '/^layer-timing / {sub(/^layer-timing /, ""); print}' "$root/cold.log" | jq -es '
  length == 2 and .[0].op == "build" and .[1].op == "push" and .[1].result == "ok" and
  .[0].start_unix_ms <= .[1].start_unix_ms and .[1].start_unix_ms < .[0].end_unix_ms'
build warm
cmp "$root/cold.digest" "$root/warm.digest"
test "$(grep -c 'ms PATCH ' "$root/warm.log")" = 0
IMGBUILD_CACHE_DIR=$root/rebuilt build rebuilt
cmp "$root/cold.digest" "$root/rebuilt.digest"
grep -q 'ms DELETE .*/blobs/uploads/' "$root/rebuilt.log"
IMGBUILD_CI_IMAGE=$IMGBUILD_CI_IMAGE-serial IMGBUILD_CACHE_REPO=$IMGBUILD_CI_IMAGE-serial-cache \
  IMGBUILD_CACHE_DIR=$root/other IMGBUILD_PIPELINE_UPLOAD=0 build serial
cmp "$root/cold.digest" "$root/serial.digest"
test "$(grep -c 'ms PATCH ' "$root/serial.log")" = 1
