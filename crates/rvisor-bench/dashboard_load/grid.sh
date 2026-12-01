#!/usr/bin/env bash
# The first grid: one axis at a time around a baseline cell, with a fresh null-worker stack for every
# run so that retained history is what the cell says it is. Linux only (`setsid`, `timeout`).
#
#   grid.sh BIN_DIR OUT_DIR [REPS] [CELL...]
#
# BIN_DIR holds the release binaries `rvisor local up` starts; OUT_DIR receives `<cell>.<rep>.jsonl`.
# A run whose file is already complete is skipped, so an interrupted grid can be started again.
set -uo pipefail
bin=${1:?usage: grid.sh BIN_DIR OUT_DIR [REPS] [CELL...]}
out=${2:?usage: grid.sh BIN_DIR OUT_DIR [REPS] [CELL...]}
reps=${3:-3}
shift $(($# < 3 ? $# : 3))
only=" $* "
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
export PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=$repo/python/src
mkdir -p "$out"

# name, live resources, viewers, events per second, exited history
cells=(
  "res-1k 1000 10 100 0"
  "base 10000 10 100 0"
  "res-100k 100000 10 100 0"
  "view-1 10000 1 100 0"
  "view-100 10000 100 100 0"
  "rate-10 10000 10 10 0"
  "rate-1000 10000 10 1000 0"
  "hist-10k 10000 10 100 10000"
  "hist-100k 10000 10 100 100000"
)

stack= load= state=
stop() {
  # The load ends first so that it can terminate what it created; then the stack, by its own process group.
  if [ -n "$load" ]; then kill -TERM "$load" 2>/dev/null; wait "$load" 2>/dev/null; load=; fi
  if [ -n "$stack" ]; then kill -TERM -- "-$stack" 2>/dev/null; wait "$stack" 2>/dev/null; stack=; fi
  if [ -n "$state" ]; then rm -rf "$state"; state=; fi
}
trap 'stop; exit 130' INT
trap 'stop; exit 143' TERM

for rep in $(seq "$reps"); do
  for cell in "${cells[@]}"; do
    read -r name resources viewers rate history <<<"$cell"
    if [ "$only" != "  " ] && [[ "$only" != *" $name "* ]]; then continue; fi
    file=$out/$name.$rep.jsonl
    if [ -s "$file" ] && grep -q '"type": "complete"' "$file"; then continue; fi
    state=$(mktemp -d "$out/state.XXXXXX")
    setsid "$bin/rvisor" local up --mode real --worker null --workers 8 --capacity 40000 --bin-dir "$bin" \
      --env-file "$state/stack.env" --api-key-file "$state/api.key" --state-dir "$state/state" \
      --startup-timeout-ms 60000 >"$state/stack.log" 2>&1 </dev/null &
    stack=$!
    for _ in $(seq 120); do [ -s "$state/stack.env" ] && break; sleep 0.5; done
    if [ ! -s "$state/stack.env" ]; then
      echo "### $name.$rep stack failed"
      stop
      continue
    fi
    set -a
    . "$state/stack.env"
    set +a
    echo "### $name.$rep start $(date -u +%H:%M:%S) load=$(cut -d' ' -f1-3 /proc/loadavg)"
    timeout 3600 python3 "$here/load.py" --resources "$resources" --viewers "$viewers" --event-rate "$rate" \
      --history "$history" --duration 60 --interval 2 --detail-per-poll 2 --burst-factor 10 --burst-seconds 5 \
      --check-viewers 2 --seed-concurrency 64 --churn-concurrency 64 --seed "$rep" --out "$file" &
    load=$!
    wait "$load"
    echo "### $name.$rep exit=$? end $(date -u +%H:%M:%S)"
    load=
    stop
  done
done
echo "### GRID DONE"
