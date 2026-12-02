#!/usr/bin/env bash
# The first grid: one axis at a time around a baseline cell, with a fresh null-worker stack for every
# run so that retained history is what the cell says it is. Linux only (`setsid`, `timeout`).
#
#   grid.sh [--calibrate] [--calibrate-start R] [--calibrate-step S] [--calibrate-seconds T]
#           [--dry-run] [--dry-run-rate R] BIN_DIR OUT_DIR [REPS] [CELL...]
#
# BIN_DIR holds the release binaries `rvisor local up` starts; OUT_DIR receives `<cell>.<rep>.jsonl`
# and `<cell>.<rep>.logs/` (and `calibrate.jsonl` / `calibrate.logs/` when `--calibrate` is passed).
# Without `--calibrate`, every cell uses the recorded fixed event rates and `--burst-factor 10`.
# With `--calibrate`, an optional first stage runs `load.py --calibrate --resolve-in-doubt` once
# against a fresh stack to measure the held write rate C (`last_held_rate_per_s`), then runs each
# cell with `--resolve-in-doubt` and derived `--event-rate` and `--burst-rate`:
#   - baseline and axis cells: event_rate = 0.50 * C, burst_rate = 1.25 * C
#   - rate-10:                 event_rate = 0.10 * C, burst_rate = 0.50 * C
#   - rate-1000:               event_rate = 1.25 * C, burst_rate = 1.50 * C
# A run whose file ends with a finished, clean, uninterrupted measurement is skipped on restart.

is_finished() {
  [ -s "$1" ] && tail -n 1 "$1" | python3 -c '
import json, math, sys
need_cal = len(sys.argv) > 1 and sys.argv[1] == "calibrate"
try:
    r = json.loads(sys.stdin.read())
except Exception:
    sys.exit(1)
ok = (
    isinstance(r, dict)
    and r.get("type") == "complete"
    and type(r.get("auth_errors")) is int
    and r.get("auth_errors") == 0
    and r.get("cleanup_all_terminated") is True
    and r.get("interrupted") is False
    and r.get("error") is None
)
if ok and (need_cal or "calibrate" in r):
    cal = r.get("calibrate")
    rate = cal.get("last_held_rate_per_s") if isinstance(cal, dict) else None
    ok = (
        isinstance(rate, (int, float))
        and not isinstance(rate, bool)
        and math.isfinite(rate)
        and rate > 0.0
    )
sys.exit(0 if ok else 1)
' "${2:-}"
}

if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then
  return 0
fi

set -uo pipefail
usage='usage: grid.sh [--calibrate] [--calibrate-start R] [--calibrate-step S] [--calibrate-seconds T] [--dry-run] [--dry-run-rate R] BIN_DIR OUT_DIR [REPS] [CELL...]'

do_calibrate=0
cal_start=50
cal_step=50
cal_seconds=5
dry_run=0
dry_run_rate=200

while [ $# -gt 0 ]; do
  case "$1" in
    --calibrate) do_calibrate=1; shift ;;
    --calibrate-start) cal_start=${2:?$usage}; shift 2 ;;
    --calibrate-step) cal_step=${2:?$usage}; shift 2 ;;
    --calibrate-seconds) cal_seconds=${2:?$usage}; shift 2 ;;
    --dry-run) dry_run=1; shift ;;
    --dry-run-rate) dry_run_rate=${2:?$usage}; shift 2 ;;
    --) shift; break ;;
    -*) echo "unknown option '$1'; $usage" >&2; exit 2 ;;
    *) break ;;
  esac
done

bin=${1:?$usage}
out=${2:?$usage}
reps=${3:-3}
shift $(($# < 3 ? $# : 3))
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../../.." && pwd)
export PYTHONDONTWRITEBYTECODE=1 PYTHONPATH="$repo/python/src"

# name, live resources, viewers, fixed events/s, exited history, event fraction of C, burst fraction of C
cells=(
  "res-1k 1000 10 100 0 0.50 1.25"
  "base 10000 10 100 0 0.50 1.25"
  "res-100k 100000 10 100 0 0.50 1.25"
  "view-1 10000 1 100 0 0.50 1.25"
  "view-100 10000 100 100 0 0.50 1.25"
  "rate-10 10000 10 10 0 0.10 0.50"
  "rate-1000 10000 10 1000 0 1.25 1.50"
  "hist-10k 10000 10 100 10000 0.50 1.25"
  "hist-100k 10000 10 100 100000 0.50 1.25"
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

scale_rate() {
  python3 -c 'import sys; print(f"{float(sys.argv[1]) * float(sys.argv[2]):.2f}")' "$1" "$2"
}

stack_cmd() {
  local state_dir=$1 log_dir=$2
  stack_argv=(
    "$bin/rvisor" local up --mode real --worker null --workers 8 --capacity 40000
    --bin-dir "$bin" --env-file "$state_dir/stack.env" --api-key-file "$state_dir/api.key"
    --state-dir "$state_dir/state" --log-dir "$log_dir" --startup-timeout-ms 60000
  )
}

# A run that is repeated keeps the earlier attempt's logs as <dir>.prevN. Fails, creating nothing,
# when the earlier directory cannot be set aside: the caller must not start a stack then.
fresh_log_dir() {
  local dir=$1 n=1
  if [ -e "$dir" ] || [ -L "$dir" ]; then
    while [ -e "$dir.prev$n" ] || [ -L "$dir.prev$n" ]; do n=$((n + 1)); done
    mv -- "$dir" "$dir.prev$n" || return 1
  fi
  (umask 077 && mkdir -- "$dir")
}

read_cal_rate() {
  python3 -c '
import json, sys
rate = 0.0
with open(sys.argv[1], "r", encoding="utf-8") as fh:
    for line in fh:
        line = line.strip()
        if not line:
            continue
        rec = json.loads(line)
        if rec.get("type") == "complete" and isinstance(rec.get("calibrate"), dict):
            rate = float(rec["calibrate"].get("last_held_rate_per_s", 0.0))
print(f"{rate:.2f}")
' "$1"
}

cal_rate=
if [ "$do_calibrate" -eq 1 ]; then
  cal_file=$out/calibrate.jsonl
  cal_logs=$out/calibrate.logs
  if [ "$dry_run" -eq 1 ]; then
    stack_cmd "$out/state.XXXXXX" "$cal_logs"
    echo "DRY_RUN calibrate stack: ${stack_argv[*]} >$cal_logs/stack.log 2>&1"
    echo "DRY_RUN calibrate: python3 $here/load.py --calibrate --resolve-in-doubt --resources 10000 --calibrate-start $cal_start --calibrate-step $cal_step --calibrate-seconds $cal_seconds --seed-concurrency 64 --churn-concurrency 64 --seed 1 --out $cal_file"
    if is_finished "$cal_file" calibrate; then
      cal_rate=$(read_cal_rate "$cal_file")
    else
      cal_rate=$dry_run_rate
    fi
    echo "### calibrate dry_run rate=$cal_rate/s"
  else
    if ! is_finished "$cal_file" calibrate; then
      if ! fresh_log_dir "$cal_logs"; then
        echo "### calibrate log directory failed"
        exit 1
      fi
      state=$(mktemp -d "$out/state.XXXXXX")
      stack_cmd "$state" "$cal_logs"
      setsid "${stack_argv[@]}" >"$cal_logs/stack.log" 2>&1 </dev/null &
      stack=$!
      for _ in $(seq 120); do
        [ -s "$state/stack.env" ] && break
        kill -0 "$stack" 2>/dev/null || break
        sleep 0.5
      done
      if [ ! -s "$state/stack.env" ]; then
        echo "### calibrate stack failed"
        tail -n 5 "$cal_logs/stack.log"
        stop
        exit 1
      fi
      echo "### calibrate start $(date -u +%H:%M:%S) load=$(cut -d' ' -f1-3 /proc/loadavg)"
      (
        unset RVISOR_API_URL RVISOR_API_KEY RVISOR_API_KEY_FILE RVISOR_RPC_URL
        set -a
        . "$state/stack.env"
        set +a
        exec timeout 3600 python3 "$here/load.py" --calibrate --resolve-in-doubt --resources 10000 \
          --calibrate-start "$cal_start" --calibrate-step "$cal_step" --calibrate-seconds "$cal_seconds" \
          --seed-concurrency 64 --churn-concurrency 64 --seed 1 --out "$cal_file"
      ) &
      load=$!
      wait "$load"
      cal_exit=$?
      echo "### calibrate exit=$cal_exit end $(date -u +%H:%M:%S)"
      load=
      stop
      if [ "$cal_exit" -ne 0 ] || ! is_finished "$cal_file" calibrate; then
        echo "### calibrate failed (exit=$cal_exit)" >&2
        exit 1
      fi
    fi
    cal_rate=$(read_cal_rate "$cal_file")
    echo "### calibrate held_rate=$cal_rate/s"
  fi
  if ! python3 -c 'import sys; raise SystemExit(0 if float(sys.argv[1]) > 0.0 else 1)' "$cal_rate"; then
    echo "### calibrate produced non-positive held rate ($cal_rate); aborting grid" >&2
    exit 1
  fi
fi

for rep in $(seq "$reps"); do
  for cell in "${cells[@]}"; do
    read -r name resources viewers rate history ev_frac burst_frac <<<"$cell"
    if [ $# -gt 0 ] && [[ "$only" != *" $name "* ]]; then continue; fi
    file=$out/$name.$rep.jsonl
    log_dir=$out/$name.$rep.logs
    if is_finished "$file"; then
      continue
    fi
    if [ "$do_calibrate" -eq 1 ]; then
      cell_rate=$(scale_rate "$cal_rate" "$ev_frac")
      cell_burst_rate=$(scale_rate "$cal_rate" "$burst_frac")
      burst_args=(--burst-rate "$cell_burst_rate" --burst-seconds 5 --resolve-in-doubt)
    else
      cell_rate=$rate
      burst_args=(--burst-factor 10 --burst-seconds 5)
    fi
    if [ "$dry_run" -eq 1 ]; then
      stack_cmd "$out/state.XXXXXX" "$log_dir"
      echo "DRY_RUN $name.$rep stack: ${stack_argv[*]} >$log_dir/stack.log 2>&1"
      echo "DRY_RUN $name.$rep: python3 $here/load.py --resources $resources --viewers $viewers --event-rate $cell_rate --history $history --duration 60 --interval 2 --detail-per-poll 2 ${burst_args[*]} --check-viewers 2 --seed-concurrency 64 --churn-concurrency 64 --seed $rep --out $file"
      continue
    fi
    if ! fresh_log_dir "$log_dir"; then
      echo "### $name.$rep log directory failed"
      continue
    fi
    state=$(mktemp -d "$out/state.XXXXXX")
    stack_cmd "$state" "$log_dir"
    setsid "${stack_argv[@]}" >"$log_dir/stack.log" 2>&1 </dev/null &
    stack=$!
    for _ in $(seq 120); do
      [ -s "$state/stack.env" ] && break
      kill -0 "$stack" 2>/dev/null || break
      sleep 0.5
    done
    if [ ! -s "$state/stack.env" ]; then
      echo "### $name.$rep stack failed"
      tail -n 5 "$log_dir/stack.log"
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
        --event-rate "$cell_rate" --history "$history" --duration 60 --interval 2 --detail-per-poll 2 \
        "${burst_args[@]}" --check-viewers 2 --seed-concurrency 64 --churn-concurrency 64 \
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
