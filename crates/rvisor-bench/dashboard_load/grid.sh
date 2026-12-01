#!/usr/bin/env bash
# The first grid: one axis at a time around a baseline cell, with a fresh null-worker stack for every
# run so that retained history is what the cell says it is. Linux only (`setsid`, `timeout`).
#
#   grid.sh BIN_DIR OUT_DIR [REPS] [CELL...]
#
# BIN_DIR holds the release binaries `rvisor local up` starts; OUT_DIR receives `<cell>.<rep>.jsonl`.
# A run whose file ends with a finished, uninterrupted measurement is skipped, so an interrupted grid
# can be started again.
set -uo pipefail
usage='usage: grid.sh BIN_DIR OUT_DIR [REPS] [CELL...]'
bin=${1:?$usage}
out=${2:?$usage}
reps=${3:-3}
shift $(($# < 3 ? $# : 3))
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
export PYTHONDONTWRITEBYTECODE=1 PYTHONPATH=$repo/python/src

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
names=" $(printf '%s\n' "${cells[@]}" | cut -d' ' -f1 | tr '\n' ' ')"
[[ "$reps" =~ ^[1-9][0-9]*$ ]] || { echo "$usage (REPS is a positive number)" >&2; exit 2; }
for name in "$@"; do
  [[ "$names" == *" $name "* ]] || { echo "unknown cell '$name'; cells are:$names" >&2; exit 2; }
done
only=" $* "
mkdir -p "$out"

stack= load= state=
stop() {
  # The load ends first so that it can terminate what it created; then the stack, by its own process group.
  if [ -n "$load" ]; then kill -TERM "$load" 2>/dev/null; wait "$load" 2>/dev/null; load=; fi
  if [ -n "$stack" ]; then kill -TERM -- "-$stack" 2>/dev/null; wait "$stack" 2>/dev/null; stack=; fi
  if [ -n "$state" ]; then rm -rf "$state"; state=; fi
}
trap 'trap "" INT TERM; stop; exit 130' INT
trap 'trap "" INT TERM; stop; exit 143' TERM

for rep in $(seq "$reps"); do
  for cell in "${cells[@]}"; do
    read -r name resources viewers rate history <<<"$cell"
    if [ $# -gt 0 ] && [[ "$only" != *" $name "* ]]; then continue; fi
    file=$out/$name.$rep.jsonl
    if [ -s "$file" ] && tail -n 1 "$file" | grep -q '^{"type":"complete".*"interrupted":false.*"error":null}$'; then
      continue
    fi
    state=$(mktemp -d "$out/state.XXXXXX")
    setsid "$bin/rvisor" local up --mode real --worker null --workers 8 --capacity 40000 --bin-dir "$bin" \
      --env-file "$state/stack.env" --api-key-file "$state/api.key" --state-dir "$state/state" \
      --startup-timeout-ms 60000 >"$state/stack.log" 2>&1 </dev/null &
    stack=$!
    for _ in $(seq 120); do
      [ -s "$state/stack.env" ] && break
      kill -0 "$stack" 2>/dev/null || break
      sleep 0.5
    done
    if [ ! -s "$state/stack.env" ]; then
      echo "### $name.$rep stack failed"
      tail -n 5 "$state/stack.log"
      stop
      continue
    fi
    echo "### $name.$rep start $(date -u +%H:%M:%S) load=$(cut -d' ' -f1-3 /proc/loadavg)"
    (
      # This run's stack only: nothing from the caller or from the previous cell.
      unset RVISOR_API_URL RVISOR_API_KEY RVISOR_API_KEY_FILE RVISOR_RPC_URL
      set -a
      . "$state/stack.env"
      set +a
      exec timeout 3600 python3 "$here/load.py" --resources "$resources" --viewers "$viewers" \
        --event-rate "$rate" --history "$history" --duration 60 --interval 2 --detail-per-poll 2 \
        --burst-factor 10 --burst-seconds 5 --check-viewers 2 --seed-concurrency 64 --churn-concurrency 64 \
        --seed "$rep" --out "$file"
    ) &
    load=$!
    wait "$load"
    echo "### $name.$rep exit=$? end $(date -u +%H:%M:%S)"
    load=
    stop
  done
done
echo "### GRID DONE"
