#!/usr/bin/env bash
# Does device memory written by one process come back to the next, and what does overwriting
# all of it cost? Builds residue.c and runs, on GPU 0 with nothing else on it: a scan before
# this invocation fills anything; a fill read back from the same allocation (the control);
# fill-and-scan pairs in two processes (the first exits without freeing, frees first, or is
# killed); fill, free and scan in one process; a fill followed by a scan of all that the next
# process can allocate; and a fill followed by a scrub and that scan again. Prints one raw
# report to stdout, with each step's exit status and wall time, and exits 1 when a step ended
# in a way the sequence does not expect.
#
#   crates/rvisor-warden-gpu/tools/native_gpu_residue.sh [MiB|max] > native_gpu_residue.txt 2>&1
#
# Needs a C compiler and the CUDA toolkit headers (CUDA_HOME, default /usr/local/cuda).
set -u

SIZE=${1:-max}
SRC=$(cd "$(dirname "$0")" && pwd)/native_gpu_probe
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-residue.XXXXXX") || exit 1
trap 'rm -rf "$WORK"' EXIT
FAILED=0

# step <expected exit status> <command...>
step() {
    local want=$1 t0 rc
    shift
    printf -- '--- %s\n' "$*"
    t0=$(date +%s%N)
    timeout -k 10 600 "$@" | tee "$WORK/step.out"
    rc=("${PIPESTATUS[@]}")
    printf 'exit=%s wall_ms=%s\n' "${rc[0]}" "$((($(date +%s%N) - t0) / 1000000))"
    if [ "${rc[0]}" != "$want" ] || [ "${rc[1]}" != 0 ]; then
        printf 'unexpected: wanted exit=%s, and the output kept (tee exit=%s)\n' "$want" "${rc[1]}"
        FAILED=1
    fi
}
card() {
    nvidia-smi --query-gpu=name,driver_version,memory.used,memory.total --format=csv,noheader ||
        { echo 'unexpected: nvidia-smi failed'; FAILED=1; }
}

date -u +%Y-%m-%dT%H:%M:%SZ
uname -srm
cc --version | head -1
card
step 0 cc -O2 -I"$CUDA_HOME/include" "$SRC/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda
[ "$FAILED" = 0 ] || exit 1
R=$WORK/residue

step 0 "$R" scan "$SIZE"
step 0 "$R" verify "$SIZE"
for end in exit free kill; do
    if [ "$end" = kill ]; then
        step 137 "$R" fill "$SIZE" kill
        grep -q '^FILLED mib=[0-9]' "$WORK/step.out" || { echo 'unexpected: killed before FILLED'; FAILED=1; }
    else
        step 0 "$R" fill "$SIZE" "$end"
    fi
    card
    step 0 "$R" scan "$SIZE"
done
step 0 "$R" reuse "$SIZE"
step 0 "$R" fill "$SIZE" exit
step 0 "$R" sweep
step 0 "$R" fill "$SIZE" exit
step 0 "$R" scrub
card
step 0 "$R" sweep
card
exit "$FAILED"
