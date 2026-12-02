#!/usr/bin/env bash
# The scrub of one GPU between two jobs (issue 2306), as one command for a worker to run:
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub.sh <card UUID>
#
# <card UUID> is the card's full UUID as `nvidia-smi --query-gpu=uuid` prints it.
#
# Exit 0, with a last line "scrub: clean ...", when all of these held: before and after, the
# card had no compute process and at most 64 MiB in use; `residue scrub` (native_gpu_probe/
# residue.c) on that card set every word it could allocate to zero and read it back as zero,
# and its report was captured whole; the card reports no uncorrected volatile ECC error and
# no pending page retirement. A check that could not be made counts as failed, except that a
# card may answer "[N/A]" for either error field; the last line says what it answered. Any
# other outcome that the script lives to report ends with a last line "scrub: dirty: <reason>"
# and exit 1. The two idle checks are samples: a process that takes the card between them and
# leaves again is not seen.
#
# The probe asks the kernel to kill it when this script dies, and does not start on the card
# when the script is already gone, so killing the script frees the card; nvidia-smi and the
# compiler are not covered by that and end by themselves. Needs nvidia-smi, awk, a C compiler
# and the CUDA toolkit headers (CUDA_HOME, default /usr/local/cuda).
set -u

UUID=${1:-}
dirty() {
    local reason=$*
    printf 'scrub: dirty: %s\n' "${reason//$'\n'/ }"
    exit 1
}
[ $# = 1 ] && [[ $UUID =~ ^GPU-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ ]] ||
    dirty "usage: native_gpu_scrub.sh <card UUID>"
SRC=$(cd "$(dirname "$0")" && pwd)/native_gpu_probe || dirty "the script's directory cannot be read"
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-scrub.XXXXXX") || dirty "mktemp failed"
trap 'rm -rf "$WORK"' EXIT

gpu() { nvidia-smi -i "$UUID" --query-gpu="$1" --format=csv,noheader,nounits; }
number() { [[ $1 =~ ^[0-9]+$ ]]; }

# idle <when>: the card is known by this UUID, has no compute process and at most 64 MiB in use.
idle() {
    local known apps pids used
    known=$(gpu uuid) || dirty "$1: nvidia-smi does not know the card"
    [ "$known" = "$UUID" ] || dirty "$1: nvidia-smi answered '$known' for the card"
    apps=$(nvidia-smi --query-compute-apps=gpu_uuid,pid --format=csv,noheader) ||
        dirty "$1: nvidia-smi could not list compute processes"
    pids=$(awk -F', *' -v card="$UUID" '$1 == card { printf "%s ", $2 }' <<<"$apps") ||
        dirty "$1: the list of compute processes could not be read"
    [ -z "$pids" ] || dirty "$1: compute processes on the card: $pids"
    used=$(gpu memory.used) || dirty "$1: nvidia-smi could not read memory.used"
    number "$used" || dirty "$1: memory.used reads '$used'"
    [ "$used" -le 64 ] || dirty "$1: $used MiB in use on the card"
}

t0=$(date +%s%N)
idle before
cc -O2 -I"$CUDA_HOME/include" "$SRC/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda ||
    dirty "the probe did not compile"
RESIDUE_PARENT=$$ CUDA_VISIBLE_DEVICES=$UUID "$WORK/residue" scrub | tee "$WORK/out"
rc=("${PIPESTATUS[@]}")
[ "${rc[0]}" = 0 ] || dirty "the probe ended with status ${rc[0]}: $(grep '^error=' "$WORK/out" | tr '\n' ' ')"
[ "${rc[1]}" = 0 ] || dirty "the probe's report could not be kept"
[ "$(grep -c '^SCRUB ' "$WORK/out")" = 1 ] && [ "$(grep -c '^SCRUBBED .* nonzero_words=0 ' "$WORK/out")" = 1 ] ||
    dirty "the probe's report is not one SCRUB line and one SCRUBBED line with no word left"
field() { sed -n "/^SCRUB /s/.* $1=\([0-9][0-9]*\) .*/\1/p" "$WORK/out"; }
covered=$(field covered_mib)
total=$(field total_mib)
number "$covered" && number "$total" || dirty "the probe's report has no covered_mib and total_mib"
idle after

health=$(gpu ecc.errors.uncorrected.volatile.total,retired_pages.pending) ||
    dirty "nvidia-smi could not read the card's error counters"
[[ $health != *$'\n'* ]] || dirty "the card's error counters read more than one row"
IFS=, read -r ecc retire extra <<<"$health"
ecc=${ecc// /}
retire=${retire// /}
[ -z "${extra:-}" ] || dirty "the card's error counters read '$health'"
[ "$ecc" = 0 ] || [ "$ecc" = "[N/A]" ] || dirty "uncorrected ECC errors read '$ecc'"
[ "$retire" = No ] || [ "$retire" = "[N/A]" ] || dirty "pending page retirement reads '$retire'"

printf 'scrub: clean card=%s covered_mib=%s total_mib=%s ecc_uncorrected=%s retirement_pending=%s wall_ms=%s\n' \
    "$UUID" "$covered" "$total" "$ecc" "$retire" "$((($(date +%s%N) - t0) / 1000000))"
