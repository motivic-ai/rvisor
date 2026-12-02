#!/usr/bin/env bash
# Does device memory written by one process come back to the next, and what does overwriting
# all of it cost? Builds residue.c and runs, on GPU 0 with nothing else on it: a fill read back
# from the same allocation (the control); a scan of fresh memory; fill-and-scan pairs in two processes (the first exits without freeing, frees first,
# or is killed); fill, free and scan in one process; a fill followed by a scan of all that the
# next process can allocate; and a fill followed by a scrub and that scan again. Prints one raw
# report to stdout.
#
#   crates/rvisor-warden-gpu/tools/native_gpu_residue.sh [MiB|max] 2>&1 | tee native_gpu_residue.txt
#
# Needs a C compiler and the CUDA toolkit headers (CUDA_HOME, default /usr/local/cuda).
set -u

SIZE=${1:-max}
SRC=$(cd "$(dirname "$0")" && pwd)/native_gpu_probe
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-residue.XXXXXX")
trap 'rm -rf "$WORK"' EXIT

step() {
    printf -- '--- %s\n' "$*"
    timeout 600 "$@"
    printf 'exit=%s\n' "$?"
}
card() { nvidia-smi --query-gpu=name,driver_version,memory.used,memory.total --format=csv,noheader; }

date -u +%Y-%m-%dT%H:%M:%SZ
uname -srm
card
step cc -O2 -I"$CUDA_HOME/include" "$SRC/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda || exit 1
R=$WORK/residue

step "$R" verify "$SIZE"
step "$R" scan "$SIZE"
for end in exit free kill; do
    step "$R" fill "$SIZE" "$end"
    card
    step "$R" scan "$SIZE"
done
step "$R" reuse "$SIZE"
step "$R" fill "$SIZE" exit
step "$R" sweep
step "$R" fill "$SIZE" exit
step "$R" scrub
card
step "$R" sweep
card
