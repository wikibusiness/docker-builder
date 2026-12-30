#!/usr/bin/env bash
set -euo pipefail

: "${IMGBUILD:?path to imgbuild}" "${IMGBUILD_CI_IMAGE:?destination repository}"
root=$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/imgbuild-stream.XXXXXXXX")
trap 'kill "$server" 2>/dev/null || true; wait "$server" 2>/dev/null || true; rm -rf "$root"' EXIT
mkdir "$root/context"
printf 'FROM scratch\nCOPY data /data\n' > "$root/context/Dockerfile"

# Stands in for the live registry: accepts every PUT and logs its path and size.
python3 -u - "$root" <<'PY' &
import http.server, sys
root = sys.argv[1]
class Live(http.server.BaseHTTPRequestHandler):
    def do_PUT(self):
        size = int(self.headers.get("content-length", 0))
        while size > 0:
            size -= len(self.rfile.read(min(size, 1 << 20)))
        with open(root + "/puts", "a") as log:
            log.write(f"{self.path} {self.headers.get('content-length')}\n")
        self.send_response(201)
        self.send_header("content-length", "0")
        self.end_headers()
    def log_message(self, *args): pass
server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Live)
open(root + "/port", "w").write(str(server.server_port))
server.serve_forever()
PY
server=$!
until [ -s "$root/port" ]; do sleep 0.1; done
export IMGBUILD_STREAM_URL=http://127.0.0.1:$(cat "$root/port")

export IMGBUILD_TRACE=1 IMGBUILD_PIPELINE_UPLOAD=1 IMGBUILD_LAYER_TIMING=1

build() {
  dd if=/dev/urandom of="$root/context/data" bs=1048576 count=${2:-66} 2>/dev/null
  : > "$root/puts"
  IMGBUILD_CACHE_DIR=$root/cache-$1 "$IMGBUILD" build --dockerfile "$root/context/Dockerfile" --context "$root/context" \
    --platforms linux/arm64 --work "$root/work" --dest "$IMGBUILD_CI_IMAGE:${root##*/}-$1" > /dev/null 2> "$root/$1.log" \
    || { cat "$root/$1.log"; exit 1; }
  cat "$root/puts"
  grep -q '^/_stream/manifest/' "$root/puts"
}

layers() { awk '/^\/_stream\/blob\// && $2 > 1048576' "$root/puts" | wc -l; }

build copied
test "$(layers)" -eq 1
IMGBUILD_STREAM_LAYERS=0 build once
test "$(layers)" -eq 0
# The registry can only serve an upload while it arrives if one request carries the whole layer and its digest.
test "$(grep -c 'ms PATCH ' "$root/once.log")" = 0

IMGBUILD_STREAM_LAYERS=0 IMGBUILD_PIPELINE_UPLOAD=stream build growing 32
test "$(layers)" -eq 0
test "$(grep -c 'ms PATCH ' "$root/growing.log")" = 1
test "$(grep -c 'pipelined upload failed' "$root/growing.log")" = 0
awk '/^layer-timing / {sub(/^layer-timing /, ""); print}' "$root/growing.log" | jq -es '
  length == 2 and .[0].op == "build" and .[1].op == "push" and .[1].result == "ok" and
  .[0].start_unix_ms <= .[1].start_unix_ms and .[1].start_unix_ms < .[0].end_unix_ms'
