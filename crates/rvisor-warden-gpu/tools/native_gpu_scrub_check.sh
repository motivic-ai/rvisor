#!/usr/bin/env bash
# native_gpu_scrub.sh in the cases a worker meets, with nothing else on GPU 0: GPU 0 idle;
# GPU 0 held by a second process; a UUID no card has; a card index instead of a UUID; the
# command killed with SIGKILL 5 s after its start on GPU 0, with the card read 3 s later; GPU 0
# idle again. Each case is checked: its exit status, its whole last line (for the killed one,
# that it printed nothing), and after the holder and the kill the card's own readings. Prints
# one raw report whose last line is "check: ok", with exit 0, or "check: failed", with exit 1,
# when a case ended in a way it should not or the check could not be set up (the line before
# then says what could not).
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub_check.sh > native_gpu_scrub_check.txt 2>&1
#
# Needs what native_gpu_scrub.sh needs, and `timeout` of coreutils.
set -u +e
shopt -u nocasematch
export LC_ALL=C

give_up() {
    local reason=$*
    printf '\n%s\ncheck: failed\n' "${reason//$'\n'/ }"
    exit 1
}
dir=${BASH_SOURCE[0]%/*}
[ "$dir" != "${BASH_SOURCE[0]}" ] || dir=.
HERE=$(cd -- "$dir" && pwd) || give_up "the script's directory cannot be read"
SCRUB=$HERE/native_gpu_scrub.sh
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-scrub-check.XXXXXX") || give_up "mktemp failed"
holder=''
cleanup() {
    if [ -n "$holder" ]; then
        kill -9 "$holder" 2>/dev/null
        wait "$holder" 2>/dev/null
    fi
    rm -rf "$WORK" 2>/dev/null
}
trap cleanup EXIT
# A scrub that is killed cannot remove its own directory; it is made inside this one.
export TMPDIR=$WORK
FAILED=0
fail() {
    echo "unexpected: $*"
    FAILED=1
}

# card: the card's own readings, which have to be those of an idle card.
card() {
    local used apps row n=0
    used=$(nvidia-smi -i "$UUID" --query-gpu=memory.used --format=csv,noheader,nounits) && [[ $used =~ ^[0-9]{1,7}$ ]] || {
        fail "memory.used could not be read"
        return
    }
    apps=$(nvidia-smi --query-compute-apps=gpu_uuid,pid --format=csv,noheader) || {
        fail "the compute processes could not be listed"
        return
    }
    if [ -n "$apps" ]; then
        while IFS= read -r row; do
            [[ $row =~ $app_re ]] || {
                fail "the list of compute processes has the row '$row'"
                return
            }
            [ "${BASH_REMATCH[1]}" != "$UUID" ] || n=$((n + 1))
        done <<<"$apps" || {
            fail "the list of compute processes could not be read"
            return
        }
    fi
    echo "card: $used MiB in use, $n compute processes"
    [ "$used" -le 64 ] && [ "$n" = 0 ] || fail "the card is not idle"
}

# expect <exit status> <regex of the whole last line> <argument>
expect() {
    local rc lines last=''
    "$SCRUB" "$3" >"$WORK/out" 2>&1
    rc=$?
    mapfile -t lines <"$WORK/out"
    [ "${#lines[@]}" = 0 ] || {
        printf '%s\n' "${lines[@]}"
        last=${lines[${#lines[@]} - 1]}
    }
    echo "exit=$rc"
    [ "$rc" = "$1" ] && [[ $last =~ $2 ]] || fail "wanted exit=$1 and a last line matching $2"
}

date -u +%Y-%m-%dT%H:%M:%SZ
nvidia-smi --query-gpu=name,driver_version,memory.used,memory.total --format=csv,noheader
UUID=$(nvidia-smi -i 0 --query-gpu=uuid --format=csv,noheader) || give_up "GPU 0 has no UUID to read"
uuid_re='GPU-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'
[[ $UUID =~ ^$uuid_re$ ]] || give_up "GPU 0's UUID reads '$UUID'"
app_re="^($uuid_re), ([0-9]+)\$"
clean="^scrub: clean card=$UUID covered_mib=[0-9]+ total_mib=[0-9]+ ecc_uncorrected=(0|\[N/A\]) retirement_pending=(No|\[N/A\]) wall_ms=[0-9]+\$"

echo "######## idle card"
expect 0 "$clean" "$UUID"

echo "######## a second process holds the card"
cc -O2 -I"$CUDA_HOME/include" "$HERE/native_gpu_probe/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda ||
    give_up "the holder did not compile"
CUDA_VISIBLE_DEVICES=$UUID "$WORK/residue" verify max >"$WORK/holder" 2>&1 &
holder=$!
filled=no
for _ in $(seq 600); do
    if grep -x 'FILLED mib=[1-9][0-9]*' "$WORK/holder" >/dev/null; then
        filled=yes
        break
    fi
    sleep 0.1
done
echo "holder pid=$holder filled=$filled"
[ "$filled" = yes ] || fail "the holder did not fill the card within 60 s"
expect 1 "^scrub: dirty: before: compute processes on the card: $holder \$" "$UUID"
wait "$holder"
hrc=$?
holder=''
mapfile -t lines <"$WORK/holder"
printf '%s\n' "${lines[@]}"
echo "holder exit=$hrc"
verify_re='^VERIFY mib=[1-9][0-9]* words=([1-9][0-9]*) nonzero_words=[0-9]+ marked_words=([0-9]+) marked_4k=[0-9]+ first_nonzero_offset=-?[0-9]+$'
[ "$hrc" = 0 ] && [ "${#lines[@]}" = 2 ] && [[ ${lines[1]} =~ $verify_re ]] && [ "${BASH_REMATCH[1]}" = "${BASH_REMATCH[2]}" ] ||
    fail "the holder did not end with every word it wrote read back"
card

echo "######## a UUID no card has"
expect 1 '^scrub: dirty: before: nvidia-smi could not look the card up$' GPU-00000000-0000-0000-0000-000000000000

echo "######## a card index instead of a UUID"
expect 1 '^scrub: dirty: usage: native_gpu_scrub\.sh <card UUID>$' 0

echo "######## the command is killed 5 s after its start"
# --preserve-status makes GNU coreutils 8.32 (Ubuntu 22.04) and 9.x both exit 128+SIG (137) on KILL.
timeout --preserve-status --foreground -s KILL 5 "$SCRUB" "$UUID" >"$WORK/killed" 2>&1
krc=$?
bytes=$(wc -c <"$WORK/killed") || bytes=unread
echo "exit=$krc, bytes the killed command had printed: $bytes"
[ "$krc" = 137 ] && [ "$bytes" = 0 ] || fail "wanted the command killed at 5 s (exit=137) with nothing printed"
if sleep 3; then
    echo "3 s after the kill:"
else
    fail "the wait after the kill was cut short"
    echo "after the kill, the 3 s wait having failed:"
fi
card

echo "######## idle card again"
expect 0 "$clean" "$UUID"
card
date -u +%Y-%m-%dT%H:%M:%SZ
if [ "$FAILED" = 0 ]; then echo "check: ok"; else echo "check: failed"; fi
exit "$FAILED"
