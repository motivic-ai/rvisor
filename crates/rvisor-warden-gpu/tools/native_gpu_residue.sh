#!/usr/bin/env bash
# Does device memory written by one process come back to the next? Builds residue.c and runs,
# on GPU 0 with nothing else on it: a scan of fresh memory, then fill-and-scan pairs in two
# processes (the first exits without freeing, frees first, or is killed), then fill, free and
# scan in one process. Prints one raw report to stdout.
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

step "$R" scan "$SIZE"
for end in exit free kill; do
    step "$R" fill "$SIZE" "$end"
    card
    step "$R" scan "$SIZE"
done
step "$R" reuse "$SIZE"
card
