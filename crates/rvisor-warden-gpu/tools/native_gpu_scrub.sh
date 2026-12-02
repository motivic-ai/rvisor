#!/usr/bin/env bash
# The scrub of one GPU between two jobs (issue 2306), as one command for a worker to run:
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub.sh <card UUID>
#
# Exit 0, with a last line "scrub: clean ...", when all of these held: before and after, the
# card had no compute process and at most 64 MiB in use; `residue scrub` (native_gpu_probe/
# residue.c) on that card set every word it could allocate to zero and read it back as zero;
# the card reports no uncorrected ECC error and no pending page retirement. Anything else ends
# with a last line "scrub: dirty: <reason>" and exit 1. A card that does not report an ECC
# field is not failed for it; the last line says what it reported.
#
# The probe ends when this script does (it asks to be killed with its parent), so killing the
# script frees the card. Needs nvidia-smi, a C compiler and the CUDA toolkit headers
# (CUDA_HOME, default /usr/local/cuda).
set -u

UUID=${1:-}
dirty() {
    printf 'scrub: dirty: %s\n' "$*"
    exit 1
}
[ -n "$UUID" ] && [ $# = 1 ] || dirty "usage: native_gpu_scrub.sh <card UUID>"
SRC=$(cd "$(dirname "$0")" && pwd)/native_gpu_probe
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-scrub.XXXXXX") || dirty "mktemp failed"
trap 'rm -rf "$WORK"' EXIT

gpu() { nvidia-smi -i "$UUID" --query-gpu="$1" --format=csv,noheader,nounits; }

# idle <when>: no compute process on the card and at most 64 MiB in use.
idle() {
    local apps used
    apps=$(nvidia-smi --query-compute-apps=gpu_uuid,pid --format=csv,noheader) ||
        dirty "$1: nvidia-smi could not list compute processes"
    apps=$(printf '%s\n' "$apps" | grep -F -- "$UUID" | tr '\n' ' ')
    [ -z "$apps" ] || dirty "$1: compute processes on the card: $apps"
    used=$(gpu memory.used) || dirty "$1: nvidia-smi does not know the card"
    [[ $used =~ ^[0-9]+$ ]] || dirty "$1: memory.used reads '$used'"
    [ "$used" -le 64 ] || dirty "$1: $used MiB in use on the card"
}

t0=$(date +%s%N)
idle before
cc -O2 -I"$CUDA_HOME/include" "$SRC/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda ||
    dirty "the probe did not compile"
CUDA_VISIBLE_DEVICES=$UUID "$WORK/residue" scrub | tee "$WORK/out"
rc=${PIPESTATUS[0]}
[ "$rc" = 0 ] || dirty "the probe ended with status $rc: $(grep '^error=' "$WORK/out" | tr '\n' ' ')"
line=$(grep '^SCRUB ' "$WORK/out") || dirty "the probe printed no SCRUB line"
idle after

health=$(gpu ecc.errors.uncorrected.volatile.total,retired_pages.pending) ||
    dirty "nvidia-smi could not read the card's error counters"
ecc=${health%%,*}
retire=${health##*, }
if [[ $ecc =~ ^[0-9]+$ ]] && [ "$ecc" -gt 0 ]; then dirty "$ecc uncorrected ECC errors"; fi
[ "$retire" != Yes ] || dirty "a page retirement is pending"

field() { printf '%s\n' "$line" | tr ' ' '\n' | sed -n "s/^$1=//p"; }
printf 'scrub: clean card=%s covered_mib=%s total_mib=%s ecc_uncorrected=%s retirement_pending=%s wall_ms=%s\n' \
    "$UUID" "$(field covered_mib)" "$(field total_mib)" "$ecc" "$retire" "$((($(date +%s%N) - t0) / 1000000))"
