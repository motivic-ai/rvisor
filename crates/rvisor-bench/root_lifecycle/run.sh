#!/usr/bin/env bash
# One corpus through the root-disk lifecycle workload on a fresh local stack with a real worker and a
# real guest. Linux only.
#
#   run.sh BIN_DIR FIXTURES_DIR OUT_DIR CORPUS_TAR MANIFEST [REPEATS]
#
# BIN_DIR holds the release binaries (`rvisor`, `rvisor-image`, and what `rvisor local up --worker
# real` starts); FIXTURES_DIR is `target/fixtures/<arch>-linux-musl` from `cargo xtask fixtures` (the
# stack's own guest, and the static `busybox` the probe runs with); CORPUS_TAR and MANIFEST are what
# `rvisor-image`'s `root-disk-corpus` example wrote; OUT_DIR must not exist.
set -euo pipefail
usage='usage: run.sh BIN_DIR FIXTURES_DIR OUT_DIR CORPUS_TAR MANIFEST [REPEATS]'
bin=$(cd "${1:?$usage}" && pwd)
fixtures=$(cd "${2:?$usage}" && pwd)
out=${3:?$usage}
tar=${4:?$usage}
manifest=${5:?$usage}
repeats=${6:-3}
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
export PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$repo/python/src"

mkdir "$out"
out=$(cd "$out" && pwd)
# Short, because the warden's control socket lives under it and a socket path is at most 107 bytes.
# It holds the stack's blobs, so point TMPDIR at a disk with room for the corpus.
state=$(mktemp -d "${TMPDIR:-/tmp}/rvrl.XXXXXX")
stack=
stop() {
  if [ -n "$stack" ]; then kill -TERM -- "-$stack" 2>/dev/null || true; wait "$stack" 2>/dev/null || true; stack=; fi
  rm -rf "$state"
}
trap stop EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

clock() { date +%s.%N; }
since() { python3 -c 'import sys; print(f"{float(sys.argv[2]) - float(sys.argv[1]):.3f}")' "$1" "$(clock)"; }

cp "$manifest" "$out/manifest.json"
t=$(clock)
budgets=$(python3 -B "$here/layout.py" "$tar" "$manifest" --busybox "$fixtures/busybox" --out "$state/layout")
echo "layout_s=$(since "$t")" | tee "$out/prepare.txt"

setsid "$bin/rvisor" local up --mode real --worker real --workers 1 --bin-dir "$bin" --fixtures-dir "$fixtures" \
  --env-file "$state/stack.env" --api-key-file "$state/api.key" --state-dir "$state/state" \
  --log-dir "$out/stack.logs" --startup-timeout-ms 120000 > "$out/stack.log" 2>&1 < /dev/null &
stack=$!
for _ in $(seq 300); do
  [ -s "$state/stack.env" ] && break
  kill -0 "$stack" 2>/dev/null || break
  sleep 0.5
done
[ -s "$state/stack.env" ] || { echo "stack failed to start" >&2; tail -n 20 "$out/stack.log" >&2; exit 1; }

# The image goes into the stack's blob directory the way an operator's import would put it there.
t=$(clock)
# shellcheck disable=SC2086  # the budgets are flags and numbers
"$bin/rvisor-image" import "$state/layout" --format oci --blob-dir "$state/state/blobs" \
  $budgets -- /bin/busybox sleep 86400 > "$out/import.txt"
echo "import_s=$(since "$t")" | tee -a "$out/prepare.txt"
rm -rf "$state/layout"

set +e
(
  unset RVISOR_API_URL RVISOR_API_KEY RVISOR_API_KEY_FILE RVISOR_RPC_URL
  set -a
  . "$state/stack.env"
  set +a
  exec python3 -B "$here/workload.py" --manifest "$out/manifest.json" \
    --spec-digest "$(sed -n 's/^spec_digest=//p' "$out/import.txt")" \
    --image-digest "$(sed -n 's/^image_digest=//p' "$out/import.txt")" \
    --layout "rvisor-warden image root" --repeats "$repeats" --out "$out/rows.jsonl"
)
rc=$?
set -e
python3 -B "$here/report.py" "$out/rows.jsonl" || true
exit "$rc"
