#!/usr/bin/env bash
# native_gpu_scrub.sh on GPU 0, with nothing else on it, in the cases a worker meets: an idle
# card; a card a second process holds; a UUID no card has; a card index instead of a UUID; the
# command killed 5 s after its start, with the card read 3 s later; an idle card again. Prints
# one raw report to stdout and exits 1 when a case ended in a way it should not.
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub_check.sh > native_gpu_scrub_check.txt 2>&1
#
# Needs what native_gpu_scrub.sh needs.
set -u

HERE=$(cd "$(dirname "$0")" && pwd)
SCRUB=$HERE/native_gpu_scrub.sh
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-scrub-check.XXXXXX") || exit 1
trap 'rm -rf "$WORK"' EXIT
FAILED=0

card() {
    nvidia-smi --query-gpu=memory.used --format=csv,noheader
    nvidia-smi --query-compute-apps=pid --format=csv,noheader | wc -l
}
# expect <exit status> <first words of the last line> <argument>
expect() {
    local rc last
    "$SCRUB" "$3" | tee "$WORK/out"
    rc=${PIPESTATUS[0]}
    last=$(tail -n 1 "$WORK/out")
    echo "exit=$rc"
    if [ "$rc" != "$1" ] || [[ $last != "$2"* ]]; then
        echo "unexpected: wanted exit=$1 and a last line starting '$2'"
        FAILED=1
    fi
}

date -u +%Y-%m-%dT%H:%M:%SZ
nvidia-smi --query-gpu=name,driver_version,memory.used,memory.total --format=csv,noheader
UUID=$(nvidia-smi -i 0 --query-gpu=uuid --format=csv,noheader) || exit 1

echo "######## idle card"
expect 0 "scrub: clean" "$UUID"

echo "######## a second process has held the card for 6 s"
cc -O2 -I"$CUDA_HOME/include" "$HERE/native_gpu_probe/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda || exit 1
"$WORK/residue" verify max >"$WORK/holder" 2>&1 &
holder=$!
sleep 6
expect 1 "scrub: dirty: before: compute processes on the card" "$UUID"
wait "$holder"
echo "holder exit=$?"
tail -n 1 "$WORK/holder"

echo "######## a UUID no card has"
expect 1 "scrub: dirty: before: nvidia-smi does not know the card" GPU-00000000-0000-0000-0000-000000000000

echo "######## a card index instead of a UUID"
expect 1 "scrub: dirty: usage" 0

echo "######## the command is killed 5 s after its start"
"$SCRUB" "$UUID" >"$WORK/killed" 2>&1 &
victim=$!
sleep 5
kill -9 "$victim"
wait "$victim"
echo "exit=$?"
echo "lines the killed command had printed: $(grep -c . "$WORK/killed")"
sleep 3
echo "the card 3 s later (in use, compute processes):"
card

echo "######## idle card again"
expect 0 "scrub: clean" "$UUID"
card
date -u +%Y-%m-%dT%H:%M:%SZ
exit "$FAILED"
