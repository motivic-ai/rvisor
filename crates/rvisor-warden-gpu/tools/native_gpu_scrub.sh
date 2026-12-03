#!/usr/bin/env bash
# The scrub of one GPU between two jobs (issue 2306), as one command for a worker to run:
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scrub.sh <card UUID>
#
# <card UUID> is the card's full UUID as `nvidia-smi --query-gpu=uuid` prints it.
#
# Exit 0, with a last line "scrub: clean ...", when all of these held: nvidia-smi answers to that
# UUID with the same UUID and, before and after, lists no compute process on the card and at
# most 64 MiB in use; `residue scrub` (native_gpu_probe/residue.c) on that card exited 0 and
# printed exactly its two lines, with no piece whose pattern was not read back and no word left
# (the probe takes the free memory in pieces down to 2 MiB, sets and reads back every word of
# them, and fails when they cover less than the free memory less 64 MiB); the card reports
# "0" or "[N/A]" uncorrected volatile ECC errors and "No" or "[N/A]" for a pending page
# retirement. A text answer of nvidia-smi or of the probe in any other form than the one this
# script expects counts as a failed check, and so does a probe report whose numbers fail one of
# these, which are all the checks made on them: the free memory is at most the total; the
# covered memory is at most the free memory and at least the free memory less 64 MiB; the
# covered memory is what that many pieces, each a power of two from 2 MiB to 1,024 MiB and one
# to 4,095 of them, can add up to; the memory left free, in whole MiB, is at most the total;
# the read-back covers as many MiB as were covered, in 131,072 words each. The tools are
# trusted to be
# themselves, and what bash does not keep of an answer (NUL bytes, line ends after it) is not
# seen. Any other outcome that the script lives to report ends with a last line
# "scrub: dirty: <reason>" and exit 1. The two idle checks are samples: a process that takes
# the card between them and leaves again is not seen.
#
# For the caller the card is clean only when the exit status is 0 and the last non-blank line
# of standard output starts with "scrub: clean card=<the UUID it passed> ". The status alone
# is not enough: a bash that is told not to execute (SHELLOPTS with noexec in the environment)
# exits 0 having run nothing. Lines before the verdict are the tools' own.
#
# The script has no timeout of its own. The probe asks the kernel to kill it when this script
# dies and does not start on the card when the script is already dead, so a killed script does
# not leave a probe holding the card; when the driver has the memory free again after that, and
# a `cc` or `nvidia-smi` that hangs, are outside that. Needs bash 5, nvidia-smi, a C compiler
# and the CUDA toolkit headers (CUDA_HOME, default /usr/local/cuda).
set -u +e
shopt -u nocasematch
export LC_ALL=C

# The verdict starts on a line of its own whatever a tool left unfinished before it.
dirty() {
    local reason=$*
    printf '\nscrub: dirty: %s\n' "${reason//$'\n'/ }"
    exit 1
}
uuid_re='GPU-[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}'
[ $# = 1 ] && [[ $1 =~ ^$uuid_re$ ]] || dirty "usage: native_gpu_scrub.sh <card UUID>"
UUID=$1
app_re="^($uuid_re), ([0-9]+)\$"
scrub_re='^SCRUB total_mib=([0-9]{1,9}) free_before_mib=([0-9]{1,9}) covered_mib=([0-9]{1,9}) pieces=([0-9]{1,9}) left_free_kib=([0-9]{1,12}) pattern_unset_pieces=0 init_ms=[0-9]+ alloc_ms=[0-9]+ pattern_ms=[0-9]+ set_ms=[0-9]+ read_ms=[0-9]+ total_ms=[0-9]+$'
scrubbed_re='^SCRUBBED mib=([0-9]{1,9}) words=([0-9]{1,15}) nonzero_words=0 marked_words=0 marked_4k=0 first_nonzero_offset=-1$'
health_re='^(0|\[N/A\]), (No|\[N/A\])$'

# now_us: microseconds since the epoch in NOW, from bash itself.
now_us() {
    NOW=${EPOCHREALTIME:-}
    NOW=${NOW/[.,]/}
    [[ $NOW =~ ^[0-9]{16}$ ]] || dirty "this bash has no EPOCHREALTIME"
}
now_us
t0=$NOW

dir=${BASH_SOURCE[0]%/*}
[ "$dir" != "${BASH_SOURCE[0]}" ] || dir=.
SRC=$(cd -- "$dir" && pwd) && [ -f "$SRC/native_gpu_probe/residue.c" ] ||
    dirty "native_gpu_probe/residue.c is not beside the script"
CUDA_HOME=${CUDA_HOME:-/usr/local/cuda}
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-scrub.XXXXXX") && [ -d "$WORK" ] || dirty "mktemp failed"
trap 'rm -rf "$WORK" 2>/dev/null' EXIT

gpu() { nvidia-smi -i "$UUID" --query-gpu="$1" --format=csv,noheader,nounits; }

# idle <when>: the card answers to its UUID, has no compute process and at most 64 MiB in use.
idle() {
    local known apps row pids='' used
    known=$(gpu uuid) || dirty "$1: nvidia-smi could not look the card up"
    [ "$known" = "$UUID" ] || dirty "$1: nvidia-smi answered '$known' for the card"
    apps=$(nvidia-smi --query-compute-apps=gpu_uuid,pid --format=csv,noheader) ||
        dirty "$1: nvidia-smi could not list compute processes"
    if [ -n "$apps" ]; then
        while IFS= read -r row; do
            [[ $row =~ $app_re ]] || dirty "$1: the list of compute processes has the row '$row'"
            [ "${BASH_REMATCH[1]}" != "$UUID" ] || pids+="${BASH_REMATCH[2]} "
        done <<<"$apps" || dirty "$1: the list of compute processes could not be read"
    fi
    [ -z "$pids" ] || dirty "$1: compute processes on the card: $pids"
    used=$(gpu memory.used) || dirty "$1: nvidia-smi could not read memory.used"
    [[ $used =~ ^[0-9]{1,7}$ ]] || dirty "$1: memory.used reads '$used'"
    [ "$used" -le 64 ] || dirty "$1: $used MiB in use on the card"
}

idle before
cc -O2 -I"$CUDA_HOME/include" "$SRC/native_gpu_probe/residue.c" -o "$WORK/residue" -L"$CUDA_HOME/lib64/stubs" -lcuda ||
    dirty "the probe did not compile"
RESIDUE_PARENT=$$ CUDA_VISIBLE_DEVICES=$UUID "$WORK/residue" scrub >"$WORK/out"
rc=$?
mapfile -t report <"$WORK/out" || dirty "the probe's report could not be read"
[ "${#report[@]}" = 0 ] || printf '%s\n' "${report[@]}"
[ "$rc" = 0 ] || dirty "the probe ended with status $rc"
[ "${#report[@]}" = 2 ] || dirty "the probe's report has ${#report[@]} lines, not two"
[[ ${report[0]} =~ $scrub_re ]] || dirty "the probe's first line is not a SCRUB line with every pattern read back"
total=$((10#${BASH_REMATCH[1]}))
free=$((10#${BASH_REMATCH[2]}))
covered=$((10#${BASH_REMATCH[3]}))
pieces=$((10#${BASH_REMATCH[4]}))
left=$((10#${BASH_REMATCH[5]}))
[ "$free" -le "$total" ] && [ "$covered" -le "$free" ] && [ $((covered + 64)) -ge "$free" ] ||
    dirty "the probe's sizes do not add up: $covered MiB covered of $free MiB free, $total MiB in all"
# fewest: the fewest pieces of 2 MiB to 1,024 MiB, each a power of two, that add up to covered.
half=$((covered / 2))
fewest=$((half >> 9))
for ((bits = half & 511; bits; bits >>= 1)); do fewest=$((fewest + (bits & 1))); done
[ "$covered" -ge 2 ] && [ $((covered % 2)) = 0 ] && [ "$pieces" -ge "$fewest" ] && [ "$pieces" -le "$half" ] && [ "$pieces" -le 4095 ] ||
    dirty "the probe's pieces do not add up: $covered MiB in $pieces pieces"
[ "$left" -lt $(((total + 1) * 1024)) ] || dirty "the probe left $left KiB free on a card of $total MiB"
[[ ${report[1]} =~ $scrubbed_re ]] || dirty "the probe's second line is not a SCRUBBED line with no word left"
[ $((10#${BASH_REMATCH[1]})) = "$covered" ] || dirty "the probe read back ${BASH_REMATCH[1]} MiB of the $covered MiB it set"
[ $((10#${BASH_REMATCH[2]})) = $((covered * 131072)) ] ||
    dirty "the probe read back ${BASH_REMATCH[2]} words, which is not $covered MiB"
idle after

health=$(gpu ecc.errors.uncorrected.volatile.total,retired_pages.pending) ||
    dirty "nvidia-smi could not read the card's error counters"
[[ $health =~ $health_re ]] || dirty "the card's error counters read '$health'"
ecc=${BASH_REMATCH[1]}
retire=${BASH_REMATCH[2]}

now_us
printf '\nscrub: clean card=%s covered_mib=%s total_mib=%s ecc_uncorrected=%s retirement_pending=%s wall_ms=%s\n' \
    "$UUID" "$covered" "$total" "$ecc" "$retire" "$(((NOW - t0) / 1000))" || exit 1
