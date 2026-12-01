#!/usr/bin/env bash
# Records what the real NVIDIA userspace asks the driver (nvidia-smi, CUDA with and
# without unified memory) and replays each trace offline through NvidiaProxy. Prints
# one report: counts, names, sizes and verdicts, never payload bytes. Steps are
# independent; a failing or hanging step is reported and the next one runs.
#
#   crates/rvisor-warden-gpu/tools/native_gpu_trace.sh 2>&1 | tee native_gpu_trace.txt
#   crates/rvisor-warden-gpu/tools/native_gpu_trace.sh --self-test
#
# Needs: Rust toolchain (rust-toolchain.toml), a C compiler, and on the GPU host the
# NVIDIA kernel module, nvidia-smi and the CUDA toolkit (nvcc); strace if present.
# Env: CUDA_HOME; TRACE_BUDGET_S (default 900): no step's timeout reaches past it, though a
# step's 10 s kill grace and the cleanup can, and the summary prints the time used;
# TRACE_DIR, where the raw traces stay, private to the invoking user (default a fresh
# target/native_gpu_trace/<utc>.XXXXXX);
# NVIDIA_USERSPACE_ROOT, a directory of <version>/ trees unpacked from NVIDIA's .run
# installer (--extract-only), used when the installed userspace does not match the
# loaded module; TORCH_PYTHON, a python with a CUDA-enabled torch (a venv's bin/python),
# to also record tools/native_gpu_probe/torch_work.py. Nothing is installed.
set -u

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$ROOT" || exit 1
TOOLS="$ROOT/crates/rvisor-warden-gpu/tools"
# Raw traces carry device identities: everything this script writes is private.
umask 077
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-trace.XXXXXX") || exit 1
SUDO=""
[ "$(id -u)" != 0 ] && SUDO="sudo -n"
RUNSC=${RUNSC:-$(command -v runsc || true)}
RUNSC_ID=""
CKPT_TARGET_PID=""
CKPT_TARGET_PGID=""
CKPT_TARGET_WAIT_PID=""
CKPT_TARGET_RC=""
CKPT_TARGET_APP_PID=""
CKPT_TARGET_TRACED=0
CKPT_HOLD_FD=""
RUN_CHILD_PID=""
RUN_CHILD_PGID=""
NVENV=()

have() { command -v "$1" >/dev/null 2>&1; }

clear_ckpt_target() {
    CKPT_TARGET_PID=""
    CKPT_TARGET_PGID=""
    CKPT_TARGET_APP_PID=""
    CKPT_TARGET_TRACED=0
}

close_ckpt_hold() {
    if [ -n "$CKPT_HOLD_FD" ]; then
        exec {CKPT_HOLD_FD}>&- 2>/dev/null || true
        CKPT_HOLD_FD=""
    fi
}

signal_ckpt_target() {
    local sig=$1
    if [ -n "$CKPT_TARGET_PGID" ]; then
        kill "-$sig" -- "-$CKPT_TARGET_PGID" 2>/dev/null || true
    elif [ -n "$CKPT_TARGET_PID" ]; then
        kill "-$sig" "$CKPT_TARGET_PID" 2>/dev/null || true
    fi
}

ckpt_target_alive() {
    if [ -n "$CKPT_TARGET_PID" ] && ! kill -0 "$CKPT_TARGET_PID" 2>/dev/null; then
        CKPT_TARGET_PID=""
    fi
    if [ -n "$CKPT_TARGET_PGID" ]; then
        kill -0 -- "-$CKPT_TARGET_PGID" 2>/dev/null && return 0
    fi
    [ -n "$CKPT_TARGET_PID" ] && return 0
    clear_ckpt_target
    return 1
}

recover_ckpt_target() {
    local app_pid=$1
    [ -n "$app_pid" ] || return 0
    have cuda-checkpoint || return 0
    if [ -n "$CKPT_TARGET_PGID" ]; then
        local pgid
        pgid=$(ps -o pgid= -p "$app_pid" 2>/dev/null | tr -d ' ')
        [ "$pgid" = "$CKPT_TARGET_PGID" ] || return 0
    elif [ -n "$CKPT_TARGET_PID" ]; then
        local tppid ppid
        tppid=$(ps -o ppid= -p "$CKPT_TARGET_PID" 2>/dev/null | tr -d ' ')
        [ "$tppid" = "${BASHPID:-$$}" ] || return 0
        if [ "$CKPT_TARGET_TRACED" = 1 ]; then
            ppid=$(ps -o ppid= -p "$app_pid" 2>/dev/null | tr -d ' ')
            [ "$ppid" = "$CKPT_TARGET_PID" ] || return 0
        else
            [ "$app_pid" = "$CKPT_TARGET_PID" ] || return 0
        fi
    else
        return 0
    fi
    local state
    state=$(timeout 10 env "${NVENV[@]}" cuda-checkpoint --get-state --pid "$app_pid" 2>/dev/null | tr '[:upper:]' '[:lower:]')
    case "$state" in
        *checkpoint*)
            timeout 30 env "${NVENV[@]}" cuda-checkpoint --action restore --pid "$app_pid" >/dev/null 2>&1 || true
            timeout 30 env "${NVENV[@]}" cuda-checkpoint --action unlock --pid "$app_pid" >/dev/null 2>&1 || true
            ;;
        *lock*)
            timeout 30 env "${NVENV[@]}" cuda-checkpoint --action unlock --pid "$app_pid" >/dev/null 2>&1 || true
            ;;
        *running*)
            ;;
        *)
            timeout 30 env "${NVENV[@]}" cuda-checkpoint --action restore --pid "$app_pid" >/dev/null 2>&1 || true
            timeout 30 env "${NVENV[@]}" cuda-checkpoint --action unlock --pid "$app_pid" >/dev/null 2>&1 || true
            ;;
    esac
}

stop_ckpt_target() {
    local grace=${1:-0}
    close_ckpt_hold
    if [ -n "$CKPT_TARGET_PID" ] || [ -n "$CKPT_TARGET_PGID" ]; then
        if [ "$grace" -gt 0 ]; then
            local i
            for i in $(seq "$grace"); do
                ckpt_target_alive || break
                sleep 1
            done
        fi
        if ckpt_target_alive; then
            recover_ckpt_target "$CKPT_TARGET_APP_PID"
            if [ "$grace" -gt 0 ]; then
                local i
                for i in $(seq 5); do
                    ckpt_target_alive || break
                    sleep 0.2
                done
            fi
        fi
        if ckpt_target_alive; then
            signal_ckpt_target TERM
            local i
            for i in $(seq 10); do
                ckpt_target_alive || break
                sleep 0.1
            done
            if ckpt_target_alive; then
                signal_ckpt_target KILL
            fi
        fi
        clear_ckpt_target
    fi
    local tpid=$CKPT_TARGET_WAIT_PID trc=$CKPT_TARGET_RC
    CKPT_TARGET_WAIT_PID=""
    CKPT_TARGET_RC=""
    if [ -n "$tpid" ]; then
        wait "$tpid" 2>/dev/null
    elif [ -n "$trc" ]; then
        return "$trc"
    else
        return 0
    fi
}

# Also on Ctrl-C or a kill: the sandbox, runsc's netns mount and its root-owned files.
cleanup() {
    trap '' INT TERM
    close_ckpt_hold
    if [ -n "$RUN_CHILD_PID" ]; then
        if jobs -p 2>/dev/null | grep -qx "$RUN_CHILD_PID"; then
            if [ -n "$RUN_CHILD_PGID" ]; then
                kill -TERM -- "-$RUN_CHILD_PGID" 2>/dev/null || true
                sleep 0.2
                kill -KILL -- "-$RUN_CHILD_PGID" 2>/dev/null || true
            else
                kill -TERM "$RUN_CHILD_PID" 2>/dev/null || true
                sleep 0.2
                kill -KILL "$RUN_CHILD_PID" 2>/dev/null || true
            fi
            wait "$RUN_CHILD_PID" 2>/dev/null || true
        fi
        RUN_CHILD_PID=""
        RUN_CHILD_PGID=""
    fi
    if [ -n "$CKPT_TARGET_PID" ] || [ -n "$CKPT_TARGET_PGID" ]; then
        stop_ckpt_target 0 || true
    fi
    if [ -d "$WORK/runsc" ]; then
        # shellcheck disable=SC2086 # $SUDO is empty or "sudo -n"
        [ -n "$RUNSC_ID" ] && $SUDO timeout 30 "$RUNSC" --root "$WORK/runsc/root" delete -force "$RUNSC_ID" >/dev/null 2>&1
        # shellcheck disable=SC2086
        $SUDO timeout 30 umount "$WORK/runsc/root/null-netns" 2>/dev/null
        # shellcheck disable=SC2086
        $SUDO timeout 60 rm -rf "$WORK/runsc"
    fi
    rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
START=$(date +%s)
BUDGET_END=$((START + ${TRACE_BUDGET_S:-900}))
SELF_TEST=0
[ "${1:-}" = "--self-test" ] && SELF_TEST=1
if [ "$SELF_TEST" = 1 ]; then
    TRACE_DIR="$WORK/traces"
    mkdir "$TRACE_DIR" || exit 1
elif [ -n "${TRACE_DIR:-}" ]; then
    mkdir -p "$TRACE_DIR" && chmod 700 "$TRACE_DIR" || exit 1
else
    mkdir -p "$ROOT/target/native_gpu_trace" || exit 1
    TRACE_DIR=$(mktemp -d "$ROOT/target/native_gpu_trace/$(date -u +%Y%m%dT%H%M%SZ).XXXXXX") || exit 1
fi
BIN="${CARGO_TARGET_DIR:-$ROOT/target}/release/examples"
SUMMARY=()
STATUS=0

section() { printf '\n######## %s ########\n' "$1"; }

# run LABEL TIMEOUT_S CMD...: prints the command, its output, exit status and wall time.
run() {
    local label=$1 secs=$2 t0 t1 rc left cmd_pid
    shift 2
    left=$((BUDGET_END - $(date +%s)))
    if [ "$left" -lt 5 ]; then
        printf -- '--- %s: skipped (TRACE_BUDGET_S exhausted)\n' "$label"
        SUMMARY+=("$label: skipped (budget)")
        return 125
    fi
    [ "$secs" -gt "$left" ] && secs=$left
    local shown="$*"
    shown=${shown//"$WORK"/\$WORK}
    shown=${shown//"$TRACE_DIR"/\$TRACE_DIR}
    shown=${shown//"$BIN"/\$BIN}
    shown=${shown//"$ROOT"/.}
    [ -n "${NVIDIA_USERSPACE_ROOT:-}" ] && shown=${shown//"$NVIDIA_USERSPACE_ROOT"/\$NVIDIA_USERSPACE_ROOT}
    [ -n "${TORCH_PYTHON:-}" ] && shown=${shown//"$TORCH_PYTHON"/\$TORCH_PYTHON}
    [ -n "${HOME:-}" ] && [ "$HOME" != / ] && shown=${shown//"$HOME"/\$HOME}
    printf -- '--- %s\n$ %s\n' "$label" "$shown"
    t0=$(date +%s%N)
    if have setsid; then
        setsid timeout -k 10 "$secs" "$@" 2>&1 &
        cmd_pid=$!
        RUN_CHILD_PGID=$cmd_pid
    else
        timeout -k 10 "$secs" "$@" 2>&1 &
        cmd_pid=$!
        RUN_CHILD_PGID=""
    fi
    RUN_CHILD_PID=$cmd_pid
    if [ -n "$CKPT_TARGET_PID" ] || [ -n "$CKPT_TARGET_PGID" ]; then
        local done_pid="" wrc=0 cmd_done=0
        while [ "$cmd_done" = 0 ]; do
            if [ -n "$CKPT_TARGET_WAIT_PID" ] && (( BASH_VERSINFO[0] > 5 || (BASH_VERSINFO[0] == 5 && BASH_VERSINFO[1] >= 1) )); then
                done_pid=""
                wait -n -p done_pid "$cmd_pid" "$CKPT_TARGET_WAIT_PID"
                wrc=$?
                if [ "$done_pid" = "$cmd_pid" ]; then
                    rc=$wrc
                    cmd_done=1
                elif [ "$done_pid" = "$CKPT_TARGET_WAIT_PID" ]; then
                    CKPT_TARGET_RC=$wrc
                    CKPT_TARGET_WAIT_PID=""
                    CKPT_TARGET_PID=""
                    ckpt_target_alive || true
                elif ! kill -0 "$cmd_pid" 2>/dev/null; then
                    wait "$cmd_pid"
                    rc=$?
                    cmd_done=1
                fi
            elif [ -n "$CKPT_TARGET_PGID" ]; then
                ckpt_target_alive || continue
                if ! kill -0 "$cmd_pid" 2>/dev/null; then
                    wait "$cmd_pid"
                    rc=$?
                    cmd_done=1
                else
                    sleep 0.2 &
                    wait $!
                fi
            else
                wait "$cmd_pid"
                rc=$?
                cmd_done=1
            fi
        done
        ckpt_target_alive || true
    else
        wait "$cmd_pid"
        rc=$?
    fi
    RUN_CHILD_PID=""
    RUN_CHILD_PGID=""
    t1=$(date +%s%N)
    [ "$rc" -eq 124 ] && echo "(timed out after ${secs}s)"
    printf -- '--- %s: exit=%d wall_ms=%d\n' "$label" "$rc" $(((t1 - t0) / 1000000))
    SUMMARY+=("$label: exit=$rc")
    return "$rc"
}

STRACE_ARGS=(-f -y -qq -e trace=ioctl)
STRACE_KILL_ON_EXIT=0
if have strace && strace --help 2>&1 | grep -q -- '--kill-on-exit'; then
    STRACE_ARGS+=(--kill-on-exit)
    STRACE_KILL_ON_EXIT=1
fi

section "native_gpu_trace.sh"
echo "date_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "commit: $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
echo "mode: $([ "$SELF_TEST" = 1 ] && echo self-test || echo trace)"
echo "kernel: $(uname -srm)"
grep -m1 PRETTY_NAME /etc/os-release 2>/dev/null
rustc --version 2>&1
cc --version 2>&1 | head -n 1
have strace && strace -V 2>&1 | head -n 1 || echo "strace: not found (no cross-check)"

section "driver and userspace"
LOADED=$(cat /sys/module/nvidia/version 2>/dev/null)
HAVE_NV=0
[ -e /dev/nvidiactl ] && [ -n "$LOADED" ] && HAVE_NV=1
SMI=""
LIBDIR=""
if [ "$HAVE_NV" = 0 ]; then
    echo "native_gpu_trace.sh: no NVIDIA device nodes (/dev/nvidiactl absent): nothing to record"
else
    echo "loaded module: $LOADED"
    ls /dev/nvidiactl /dev/nvidia[0-9]* /dev/nvidia-uvm /dev/nvidia-uvm-tools 2>&1
    SYSTEM=$(readlink -f "$(ldconfig -p 2>/dev/null | awk '/libnvidia-ml\.so\.1 /{print $NF; exit}')" 2>/dev/null)
    SYSTEM=${SYSTEM##*libnvidia-ml.so.}
    echo "installed userspace: ${SYSTEM:-<none>}"
    TREE="${NVIDIA_USERSPACE_ROOT:-}/$LOADED"
    if [ "$SYSTEM" = "$LOADED" ] && have nvidia-smi; then
        SMI=$(command -v nvidia-smi)
        echo "userspace used: $LOADED (installed)"
    elif [ -n "${NVIDIA_USERSPACE_ROOT:-}" ] && [ -x "$TREE/nvidia-smi" ]; then
        # The unpacked tree has no SONAME links: make them.
        LIBDIR="$WORK/nvlib"
        mkdir -p "$LIBDIR"
        for f in "$TREE"/lib*.so*; do
            [ -f "$f" ] || continue
            ln -sf "$f" "$LIBDIR/$(basename "$f")"
            soname=$(readelf -d "$f" 2>/dev/null | sed -n 's/.*(SONAME).*\[\(.*\)\]/\1/p')
            [ -n "$soname" ] && ln -sf "$f" "$LIBDIR/$soname"
        done
        SMI="$TREE/nvidia-smi"
        echo "userspace used: $LOADED (unpacked under \$NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)"
    else
        echo "native_gpu_trace.sh: no userspace matching the loaded module (set NVIDIA_USERSPACE_ROOT): nothing to record"
        HAVE_NV=0
    fi
fi
DRIVER=$LOADED
CUDA_HOME=${CUDA_HOME:-}
if [ -z "$CUDA_HOME" ]; then
    if [ -f /usr/local/cuda/include/cuda.h ]; then CUDA_HOME=/usr/local/cuda
    elif have nvcc; then CUDA_HOME=$(dirname "$(dirname "$(command -v nvcc)")"); fi
fi
NVCC=nvcc
[ -n "$CUDA_HOME" ] && [ -x "$CUDA_HOME/bin/nvcc" ] && NVCC="$CUDA_HOME/bin/nvcc"
have "$NVCC" && "$NVCC" --version | tail -n 2
# What every recorded program runs with.
NVENV=("LD_LIBRARY_PATH=${LIBDIR:+$LIBDIR:}${CUDA_HOME:+$CUDA_HOME/lib64:}${LD_LIBRARY_PATH:-}")

section "build"
EXAMPLES=(-p rvisor-warden-gpu --example nv_trace_audit -p rvisor-warden-gpuio --example nv_trace_selftest)
run "cargo build nv_trace_audit nv_trace_selftest" 900 \
    cargo build --quiet --release --manifest-path "$ROOT/Cargo.toml" "${EXAMPLES[@]}" || STATUS=1
AUDIT="$BIN/nv_trace_audit"
# Without a driver the self-test uses the newest profile in the version tree.
[ -z "$DRIVER" ] && DRIVER=$("$AUDIT" --newest-profile 2>/dev/null)
echo "driver version for layouts: ${DRIVER:-<none>}"
run "layout tables" 30 sh -c '"$0" --driver "$1" --shim-tables > "$2"' \
    "$AUDIT" "$DRIVER" "$WORK/nvtrace_tables.h" || STATUS=1
run "cc nvtrace.c" 60 cc -O2 -Wall -Wextra -fPIC -shared -pthread -DNVT_TABLES='"nvtrace_tables.h"' \
    -I"$WORK" -o "$WORK/libnvtrace.so" "$TOOLS/native_gpu_trace/nvtrace.c" -ldl || STATUS=1
if [ "$HAVE_NV" = 1 ]; then
    for p in cuda_plain cuda_uvm; do
        if have "$NVCC"; then
            run "nvcc $p.cu" 180 "$NVCC" -O2 -o "$WORK/$p" "$TOOLS/native_gpu_probe/$p.cu"
        else
            echo "nvcc not found: $p not recorded"
        fi
    done
    TORCH=0
    if [ -z "${TORCH_PYTHON:-}" ]; then
        echo "TORCH_PYTHON not set: torch_work not recorded"
    elif run "torch check" 120 env "${NVENV[@]}" "$TORCH_PYTHON" -B -W ignore -c \
        'import torch, sys; print("torch", torch.__version__, "cuda runtime", torch.version.cuda); sys.exit(not torch.cuda.is_available())'; then
        TORCH=1
        # The runsc sandbox cannot read the checkout or the venv in place: copy the
        # program and bind-mount the venv root.
        cp "$TOOLS/native_gpu_probe/torch_work.py" "$WORK/"
        TORCH_VENV=$(cd "$(dirname "$TORCH_PYTHON")/.." && pwd)
    else
        echo "TORCH_PYTHON has no CUDA-enabled torch: torch_work not recorded"
    fi
    CKPT_SKIP=""
    if ! have cuda-checkpoint; then
        CKPT_SKIP="cuda-checkpoint not found on PATH"
    elif [ -z "$CUDA_HOME" ] || [ ! -f "$CUDA_HOME/include/cuda.h" ] || [ ! -d "$CUDA_HOME/lib64/stubs" ]; then
        CKPT_SKIP="CUDA toolkit headers/stubs not found"
    else
        have "$NVCC" && run "nvcc -ptx ckpt_kernel.cu" 60 "$NVCC" -ptx \
            -o "$WORK/ckpt_kernel.ptx" "$TOOLS/native_gpu_probe/ckpt_kernel.cu"
        CKPT_FLAGS=(-O2 -I"$CUDA_HOME/include" -L"$CUDA_HOME/lib64/stubs")
        if ! run "cc ckpt.c" 60 cc "${CKPT_FLAGS[@]}" -o "$WORK/ckpt" \
            "$TOOLS/native_gpu_probe/ckpt.c" -lcuda -ldl -lpthread; then
            run "cc ckpt.c -DNO_CUSTOM_STORAGE (fallback)" 60 cc "${CKPT_FLAGS[@]}" \
                -DNO_CUSTOM_STORAGE -o "$WORK/ckpt" \
                "$TOOLS/native_gpu_probe/ckpt.c" -lcuda -ldl -lpthread \
                || CKPT_SKIP="ckpt.c failed to build"
        fi
    fi
fi

LABELS=()
# record NAME TIMEOUT_S CMD...: runs CMD under the recorder (and strace when present);
# the program's own output and the raw trace stay in $TRACE_DIR.
record() {
    local name=$1 secs=$2 trace="$TRACE_DIR/$1.trace" n=0 sn=0 sa=0 rc=0
    shift 2
    local cmd=(env "${NVENV[@]}" "NVTRACE_OUT=$trace" ${NVTRACE_PATHS:+"NVTRACE_PATHS=$NVTRACE_PATHS"}
        "LD_PRELOAD=$WORK/libnvtrace.so" "$@")
    have strace && cmd=(strace "${STRACE_ARGS[@]}" -o "$TRACE_DIR/$name.strace" "${cmd[@]}")
    rm -f "$trace"
    run "record $name" "$secs" sh -c 'out=$0; exec "$@" > "$out" 2>&1' "$TRACE_DIR/$name.out" "${cmd[@]}"
    rc=$?
    echo "program output: $(wc -l < "$TRACE_DIR/$name.out") lines (kept in \$TRACE_DIR/$name.out)"
    grep -m1 -E '^(cuda_[a-z]+|torch_work|nv_trace_selftest): ' "$TRACE_DIR/$name.out"
    [ -s "$trace" ] || { echo "record $name: no trace written"; return $((rc != 0 ? rc : 1)); }
    n=$(grep -c '^I ' "$trace")
    if [ -f "$TRACE_DIR/$name.strace" ]; then
        sa=$(grep -c -E '(^| )ioctl\(' "$TRACE_DIR/$name.strace")
        sn=$(grep -c -E "(^| )ioctl\([0-9]+<(${STRACE_PATHS:-/dev/nvidia})" "$TRACE_DIR/$name.strace")
        echo "cross-check $name: recorder ioctls=$n; strace ioctls on the recorded nodes=$sn (all ioctls=$sa); missed by the recorder=$((sn - n))"
    else
        echo "cross-check $name: recorder ioctls=$n; strace absent"
    fi
    echo "raw trace: $(stat -c %s "$trace") bytes, sha256 $(sha256sum "$trace" | cut -d' ' -f1)"
    LABELS+=("$name")
    return "$rc"
}

# record_checkpoint: records ckpt.c in hold mode (ckpt-target) across a full
# lock/checkpoint/restore/unlock cycle driven by cuda-checkpoint (ckpt-caller).
record_checkpoint() {
    local left=$((BUDGET_END - $(date +%s)))
    if [ "$left" -lt 30 ]; then
        echo "--- checkpoint traces: skipped (TRACE_BUDGET_S exhausted)"
        SUMMARY+=("record ckpt-target: skipped (budget)" "record ckpt-caller: skipped (budget)")
        return 125
    fi
    local trace="$TRACE_DIR/ckpt-target.trace" out="$TRACE_DIR/ckpt-target.out"
    local strace_out="$TRACE_DIR/ckpt-target.strace" fifo="$WORK/ckpt-hold.in"
    local state_file="$WORK/ckpt-caller.state"
    local ptx="" line="" pid="" rc=0 t0 t1 n=0 sn=0 sa=0
    local ready_secs=${CKPT_READY_TIMEOUT_S:-60}
    [ -f "$WORK/ckpt_kernel.ptx" ] && ptx="$WORK/ckpt_kernel.ptx"
    rm -f "$trace" "$out" "$strace_out" "$fifo" "$state_file"
    mkfifo "$fifo" || return 1
    local tcmd=(env "${NVENV[@]}" ${ptx:+"CKPT_PTX=$ptx"} "NVTRACE_OUT=$trace"
        "LD_PRELOAD=$WORK/libnvtrace.so" "$WORK/ckpt" hold 64)
    local strace_skip=""
    CKPT_TARGET_TRACED=0
    if have strace; then
        if have setsid || [ "$STRACE_KILL_ON_EXIT" = 1 ]; then
            tcmd=(strace "${STRACE_ARGS[@]}" -o "$strace_out" "${tcmd[@]}")
            CKPT_TARGET_TRACED=1
        else
            strace_skip="skipped (setsid absent and strace lacks --kill-on-exit)"
        fi
    fi
    printf -- '--- record ckpt-target\n'
    [ -n "$strace_skip" ] && echo "ckpt-target: strace $strace_skip"
    t0=$(date +%s%N)
    CKPT_TARGET_RC=""
    if have setsid; then
        setsid "${tcmd[@]}" <"$fifo" >"$out" 2>&1 &
        CKPT_TARGET_PID=$!
        CKPT_TARGET_PGID=$CKPT_TARGET_PID
    else
        "${tcmd[@]}" <"$fifo" >"$out" 2>&1 &
        CKPT_TARGET_PID=$!
        CKPT_TARGET_PGID=""
    fi
    CKPT_TARGET_WAIT_PID=$CKPT_TARGET_PID
    exec {CKPT_HOLD_FD}>"$fifo"
    for _ in $(seq "$ready_secs"); do
        line=$(grep -m1 '^READY ' "$out" 2>/dev/null) && break
        ckpt_target_alive || break
        sleep 1
    done
    local caller_ok=0 caller_rc=0 caller_state="" failed_action="" target_note=""
    local labels_before=${#LABELS[@]}
    if [ -n "$line" ]; then
        echo "ckpt-target: $line"
        pid=${line#READY pid=}
        pid=${pid%% *}
        [[ "$pid" =~ ^[0-9]+$ ]] && CKPT_TARGET_APP_PID=$pid
        record ckpt-caller 240 sh -c '
            state_file=$1
            pid=$2
            for a in lock checkpoint restore unlock; do
                printf "%s\n" "$a" > "$state_file"
                echo "cuda-checkpoint: action=$a"
                cuda-checkpoint --action "$a" --pid "$pid" || exit $?
            done
            printf "done\n" > "$state_file"
        ' _ "$state_file" "$pid"
        caller_rc=$?
        caller_state=$(cat "$state_file" 2>/dev/null || true)
        if [ "$caller_rc" -eq 0 ] && [ "$caller_state" = "done" ]; then
            caller_ok=1
        else
            failed_action=${caller_state:-startup}
            [ "$failed_action" = "done" ] && failed_action="trace"
            echo "record ckpt-caller: failed at action=$failed_action (exit=$caller_rc)"
            if [ "${#SUMMARY[@]}" -gt 0 ] && [[ "${SUMMARY[-1]}" == "record ckpt-caller: exit="* ]]; then
                SUMMARY[-1]="record ckpt-caller: failed at $failed_action (exit=$caller_rc)"
            fi
            recover_ckpt_target "$CKPT_TARGET_APP_PID"
        fi
        if [ "$caller_ok" = 1 ]; then
            (printf 'verify\n' >&"$CKPT_HOLD_FD") 2>/dev/null || true
            for _ in $(seq 60); do
                grep -q '^VERIFY ' "$out" 2>/dev/null && break
                ckpt_target_alive || break
                sleep 1
            done
        fi
    else
        target_note=" (no READY)"
        echo "record ckpt-target: target did not report READY"
    fi
    stop_ckpt_target "$([ -n "$line" ] && echo 10 || echo 0)"
    rc=$?
    t1=$(date +%s%N)
    printf -- '--- record ckpt-target: exit=%d%s wall_ms=%d\n' "$rc" "$target_note" $(((t1 - t0) / 1000000))
    SUMMARY+=("record ckpt-target: exit=$rc$target_note")
    echo "program output: $(wc -l < "$out") lines (kept in \$TRACE_DIR/ckpt-target.out)"
    grep -m1 '^VERIFY ' "$out"
    if [ ! -s "$trace" ]; then
        echo "record ckpt-target: no trace written"
        return 1
    fi
    n=$(grep -c '^I ' "$trace")
    if [ -f "$strace_out" ]; then
        sa=$(grep -c -E '(^| )ioctl\(' "$strace_out")
        sn=$(grep -c -E "(^| )ioctl\([0-9]+<(${STRACE_PATHS:-/dev/nvidia})" "$strace_out")
        echo "cross-check ckpt-target: recorder ioctls=$n; strace ioctls on the recorded nodes=$sn (all ioctls=$sa); missed by the recorder=$((sn - n))"
    elif [ -n "$strace_skip" ]; then
        echo "cross-check ckpt-target: recorder ioctls=$n; strace $strace_skip"
    else
        echo "cross-check ckpt-target: recorder ioctls=$n; strace absent"
    fi
    echo "raw trace: $(stat -c %s "$trace") bytes, sha256 $(sha256sum "$trace" | cut -d' ' -f1)"
    if [ "${#LABELS[@]}" -gt "$labels_before" ] && [ "${LABELS[-1]}" = "ckpt-caller" ]; then
        # Keep ckpt-target before ckpt-caller in the audit table.
        LABELS=("${LABELS[@]:0:${#LABELS[@]}-1}" ckpt-target ckpt-caller)
    else
        LABELS+=(ckpt-target)
    fi
}

selftest_ckpt_fallback() {
    (
        set +e
        local st="$WORK/selftest-ckpt"
        local st_pids=()
        cleanup_st() {
            local p
            for p in ${st_pids[@]+"${st_pids[@]}"}; do
                kill -KILL "$p" 2>/dev/null || true
                wait "$p" 2>/dev/null || true
            done
            rm -rf "$st"
        }
        trap cleanup_st EXIT
        trap 'exit 130' INT
        trap 'exit 143' TERM

        mkdir -p "$st/bin" "$st/work" "$st/traces" || return 1
        local u p
        for u in date rm mkfifo env grep seq sleep cat wc stat sha256sum cut timeout tr ps sh; do
            p=$(command -v "$u" 2>/dev/null) || { echo "self-test ckpt: missing $u"; return 1; }
            ln -s "$p" "$st/bin/$u"
        done
        cat > "$st/bin/strace" <<'STUB'
#!/bin/sh
if [ "${1:-}" = "--help" ]; then
    echo "usage: strace [-f] [-o file] PROG"
    exit 0
fi
out=""
while [ "$#" -gt 0 ]; do
    case "$1" in
        -f|-y|-qq) shift ;;
        -e) shift 2 ;;
        -o) out=$2; shift 2 ;;
        --) shift; break ;;
        *) break ;;
    esac
done
case "$out" in
    *ckpt-target.strace) echo "$out" >> "$ST_DIR/target-strace.called" ;;
esac
[ -n "$out" ] && : > "$out"
exec "$@"
STUB
        cat > "$st/bin/cuda-checkpoint" <<'STUB'
#!/bin/sh
echo "$*" >> "$ST_DIR/cuda-checkpoint.log"
[ -n "${NVTRACE_OUT:-}" ] && printf 'I 0 0 0 /dev/nvidiactl 0xc020462a 0 0\n' >> "$NVTRACE_OUT"
case "$*" in
    *--get-state*) echo "locked" ;;
esac
exit 0
STUB
        cat > "$st/work/ckpt" <<'STUB'
#!/bin/sh
if [ "${ST_CKPT_MODE:-ok}" = "hang" ]; then
    echo "$$" > "$ST_DIR/hang.pid"
    exec sleep 30
fi
[ -n "${NVTRACE_OUT:-}" ] && printf 'I 0 0 0 /dev/nvidiactl 0xc020462a 0 0\n' >> "$NVTRACE_OUT"
echo "READY pid=$$"
read -r _ || true
echo "VERIFY ok"
exit 0
STUB
        chmod +x "$st/bin/strace" "$st/bin/cuda-checkpoint" "$st/work/ckpt"
        ln -s "$WORK/libnvtrace.so" "$st/work/libnvtrace.so"

        local orig_path=$PATH
        export ST_DIR="$st"
        WORK="$st/work"
        TRACE_DIR="$st/traces"
        NVENV=()
        LABELS=()
        SUMMARY=()
        CKPT_TARGET_PID=""
        CKPT_TARGET_PGID=""
        CKPT_TARGET_WAIT_PID=""
        CKPT_TARGET_RC=""
        CKPT_TARGET_APP_PID=""
        CKPT_TARGET_TRACED=0
        CKPT_HOLD_FD=""
        PATH="$st/bin"
        STRACE_ARGS=(-f -y -qq -e trace=ioctl)
        STRACE_KILL_ON_EXIT=0

        ST_CKPT_MODE=ok record_checkpoint > "$st/case1.out" 2>&1 || {
            cat "$st/case1.out"
            echo "self-test ckpt: fallback record_checkpoint failed"
            return 1
        }
        if [ -e "$st/target-strace.called" ] || [ -e "$TRACE_DIR/ckpt-target.strace" ]; then
            echo "self-test ckpt: strace ran on ckpt-target without setsid or --kill-on-exit"
            return 1
        fi
        if ! grep -q 'strace skipped (setsid absent and strace lacks --kill-on-exit)' "$st/case1.out"; then
            cat "$st/case1.out"
            echo "self-test ckpt: output did not state why strace was skipped"
            return 1
        fi

        rm -f "$st/hang.pid" "$st/target-strace.called"
        ST_CKPT_MODE=hang CKPT_READY_TIMEOUT_S=2 record_checkpoint > "$st/case2.out" 2>&1 || true
        if [ -e "$st/target-strace.called" ]; then
            echo "self-test ckpt: strace ran on hanging fallback target"
            return 1
        fi
        local hpid
        hpid=$(cat "$st/hang.pid" 2>/dev/null || true)
        if [ -z "$hpid" ]; then
            echo "self-test ckpt: hanging stub did not record its pid"
            return 1
        fi
        if kill -0 "$hpid" 2>/dev/null; then
            st_pids+=("$hpid")
            echo "self-test ckpt: hanging target pid $hpid survived stop_ckpt_target"
            return 1
        fi

        rm -f "$st/cuda-checkpoint.log" "$st/child.pid"
        sh -c 'sleep 30 & echo $! > "$1"; wait' _ "$st/child.pid" &
        local tracer_pid=$!
        st_pids+=("$tracer_pid")
        sleep 30 &
        local other_pid=$!
        st_pids+=("$other_pid")
        local child_pid="" i
        for i in $(seq 20); do
            child_pid=$(cat "$st/child.pid" 2>/dev/null || true)
            [ -n "$child_pid" ] && break
            sleep 0.1
        done
        [ -n "$child_pid" ] && st_pids+=("$child_pid") || { echo "self-test ckpt: no tracer child pid"; return 1; }
        CKPT_TARGET_PID=$tracer_pid
        CKPT_TARGET_PGID=""
        CKPT_TARGET_TRACED=1
        recover_ckpt_target "$other_pid"
        if [ -s "$st/cuda-checkpoint.log" ]; then
            echo "self-test ckpt: recover_ckpt_target acted on non-child pid"
            return 1
        fi
        recover_ckpt_target "$child_pid"
        if ! grep -q -- "--pid $child_pid" "$st/cuda-checkpoint.log" 2>/dev/null; then
            echo "self-test ckpt: recover_ckpt_target did not act on tracer child pid"
            return 1
        fi
        rm -f "$st/cuda-checkpoint.log"
        CKPT_TARGET_PID=$other_pid
        CKPT_TARGET_TRACED=0
        recover_ckpt_target "$tracer_pid"
        if [ -s "$st/cuda-checkpoint.log" ]; then
            echo "self-test ckpt: untraced recover_ckpt_target acted on mismatched pid"
            return 1
        fi
        recover_ckpt_target "$other_pid"
        if ! grep -q -- "--pid $other_pid" "$st/cuda-checkpoint.log" 2>/dev/null; then
            echo "self-test ckpt: untraced recover_ckpt_target did not act on target pid"
            return 1
        fi
        kill -KILL "$child_pid" "$tracer_pid" "$other_pid" 2>/dev/null || true
        wait "$tracer_pid" "$other_pid" 2>/dev/null || true
        clear_ckpt_target

        PATH="$orig_path"
        if have setsid; then
            setsid sh -c 'sleep 0.1; exit 7' &
            CKPT_TARGET_PID=$!
            CKPT_TARGET_PGID=$CKPT_TARGET_PID
        else
            sh -c 'sleep 0.1; exit 7' &
            CKPT_TARGET_PID=$!
            CKPT_TARGET_PGID=""
        fi
        CKPT_TARGET_WAIT_PID=$CKPT_TARGET_PID
        CKPT_TARGET_RC=""
        run "selftest early-exit" 10 sleep 0.6 > /dev/null
        if [ -n "$CKPT_TARGET_PID" ] || [ -n "$CKPT_TARGET_PGID" ]; then
            echo "self-test ckpt: target pid/pgid not cleared after early group exit"
            return 1
        fi
        local trc=0
        stop_ckpt_target 0
        trc=$?
        if [ "$trc" -ne 7 ]; then
            echo "self-test ckpt: stop_ckpt_target returned $trc instead of 7"
            return 1
        fi
        echo "self-test ckpt-target fallback: PASS"
    )
}

section "record"
ALIASES=()
if [ "$SELF_TEST" = 1 ]; then
    if have python3; then
        run "extract_gvisor_nvproxy --self-test" 30 \
            python3 "$TOOLS/native_gpu_trace/extract_gvisor_nvproxy.py" --self-test || STATUS=1
    fi
    selftest_ckpt_fallback || STATUS=1
    # Stand-in devices: every ioctl fails, and the recorder must still log each one.
    export NVTRACE_PATHS=/dev/null:/dev/zero:/dev/full
    STRACE_PATHS='/dev/null|/dev/zero|/dev/full'
    ALIASES=(--alias /dev/null=/dev/nvidiactl --alias /dev/zero=/dev/nvidia0 --alias /dev/full=/dev/nvidia-uvm)
    record selftest 60 "$BIN/nv_trace_selftest" /dev/null /dev/zero /dev/full || STATUS=1
    unset NVTRACE_PATHS
    # The program's vfork child closes a recorded descriptor: nothing of it may be recorded,
    # and the parent's next ioctl must be on a descriptor the recorder still knows.
    # (Rust's runtime polls fds 0-2 at start, which are /dev/null here: those adoptions are fine.)
    if grep -q -E '^F |^A ([0-9]+ ){4}([3-9]|[1-9][0-9]+) ' "$TRACE_DIR/selftest.trace" 2>/dev/null; then
        echo "self-test: the vfork child changed the recorder's state"
        STATUS=1
    fi
fi
if [ "$HAVE_NV" = 1 ]; then
    record nvidia-smi 60 "$SMI"
    record nvidia-smi-q 60 "$SMI" -q
    record nvidia-smi-csv 60 "$SMI" --query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu --format=csv
    for p in cuda_plain cuda_uvm; do
        [ -x "$WORK/$p" ] && record "$p" 120 "$WORK/$p"
    done
    [ "${TORCH:-0}" = 1 ] && record torch_work 300 "$TORCH_PYTHON" -B "$WORK/torch_work.py"
    if [ -n "${CKPT_SKIP:-}" ]; then
        echo "checkpoint traces skipped: $CKPT_SKIP"
    else
        record_checkpoint
    fi
fi

# record_runsc NAME TIMEOUT_S CMD...: CMD under the recorder inside runsc --nvproxy
# (systrap), in an OCI bundle over the read-only host root. The trace shows what gVisor
# answered; strace cannot see into the sandbox, so there is no cross-check.
record_runsc() {
    local name=$1-runsc secs=$2 rw="$WORK/runsc" arg args="" devs="" mounts="" d id rc
    shift 2
    for arg in "$@"; do args+="${args:+, }\"$arg\""; done
    for d in /dev/nvidiactl /dev/nvidia[0-9]* /dev/nvidia-uvm /dev/nvidia-uvm-tools; do
        [ -c "$d" ] || continue
        devs+="${devs:+,}{\"path\":\"$d\",\"type\":\"c\",\"major\":$((16#$(stat -c %t "$d"))),\"minor\":$((16#$(stat -c %T "$d"))),\"fileMode\":438,\"uid\":0,\"gid\":0}"
    done
    [ -n "$LIBDIR" ] && mounts=", {\"destination\": \"/nvu\", \"type\": \"bind\", \"source\": \"$TREE\", \"options\": [\"rbind\", \"ro\"]}"
    [ "${TORCH:-0}" = 1 ] && mounts+=", {\"destination\": \"/torchenv\", \"type\": \"bind\", \"source\": \"$TORCH_VENV\", \"options\": [\"rbind\", \"ro\"]}"
    cat > "$rw/bundle/config.json" <<EOF
{
  "ociVersion": "1.0.0",
  "process": {
    "user": {"uid": 0, "gid": 0},
    "args": [$args],
    "env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "CUDA_CACHE_DISABLE=1",
            "LD_LIBRARY_PATH=$RUNSC_LIBS", "NVTRACE_OUT=/trace/$name.trace", "LD_PRELOAD=$WORK/libnvtrace.so"],
    "cwd": "/"
  },
  "root": {"path": "/", "readonly": true},
  "hostname": "trace",
  "mounts": [
    {"destination": "/proc", "type": "proc", "source": "proc"},
    {"destination": "/dev", "type": "tmpfs", "source": "tmpfs"},
    {"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", "ro"]},
    {"destination": "/trace", "type": "bind", "source": "$rw/out", "options": ["rbind", "rw"]}$mounts
  ],
  "linux": {
    "namespaces": [{"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"}],
    "devices": [$devs]
  }
}
EOF
    id="rvisor-trace-$$-${name//[^a-z0-9]/-}"
    RUNSC_ID=$id
    # shellcheck disable=SC2086 # $SUDO is empty or "sudo -n"
    run "record $name" "$secs" sh -c 'out=$0; exec "$@" > "$out" 2>&1' "$TRACE_DIR/$name.out" \
        $SUDO "$RUNSC" --root "$rw/root" --platform=systrap --network=none --ignore-cgroups \
        "${RUNSC_FLAGS[@]}" run --bundle "$rw/bundle" "$id"
    rc=$?
    # shellcheck disable=SC2086
    $SUDO timeout 30 "$RUNSC" --root "$rw/root" delete -force "$id" >/dev/null 2>&1
    RUNSC_ID=""
    # Some runsc releases take ownership of the file they are given as stdout.
    # shellcheck disable=SC2086
    [ -e "$TRACE_DIR/$name.out" ] || { echo "record $name: no program output"; return 1; }
    [ -n "$SUDO" ] && $SUDO chown -h -- "$(id -u):$(id -g)" "$TRACE_DIR/$name.out"
    echo "program output: $(wc -l < "$TRACE_DIR/$name.out") lines (kept in \$TRACE_DIR/$name.out); exit=$rc"
    grep -m1 -E '^(cuda_[a-z]+|torch_work): ' "$TRACE_DIR/$name.out"
    # The out directory is root's and private; still, never follow a link out of it.
    # shellcheck disable=SC2086
    $SUDO timeout 60 dd if="$rw/out/$name.trace" iflag=nofollow status=none > "$TRACE_DIR/$name.trace" 2>/dev/null
    [ -s "$TRACE_DIR/$name.trace" ] || { echo "record $name: no trace written"; return 1; }
    echo "recorder ioctls: $(grep -c '^I ' "$TRACE_DIR/$name.trace")"
    echo "raw trace: $(stat -c %s "$TRACE_DIR/$name.trace") bytes, sha256 $(sha256sum "$TRACE_DIR/$name.trace" | cut -d' ' -f1)"
    LABELS+=("$name")
}

section "record under runsc --nvproxy"
if [ "$HAVE_NV" = 0 ]; then
    echo "runsc --nvproxy traces skipped: no NVIDIA device"
elif [ -z "$RUNSC" ]; then
    echo "runsc --nvproxy traces skipped: runsc not found"
elif [ -n "$SUDO" ] && ! timeout 10 sudo -n true 2>/dev/null; then
    echo "runsc --nvproxy traces skipped: needs root or passwordless sudo"
else
    timeout 30 "$RUNSC" --version 2>&1 | head -n 1
    RUNSC_FLAGS=(--nvproxy)
    timeout 30 "$RUNSC" nvproxy list-supported-drivers 2>/dev/null | grep -qx "$LOADED" \
        || RUNSC_FLAGS+=(--nvproxy-allow-unsupported-driver)
    echo "runsc flags: --platform=systrap ${RUNSC_FLAGS[*]}"
    # Run as root, the sandbox reads and writes these private directories as their owner.
    # Through sudo it is not their owner: what it runs is made readable, nothing writable.
    # An unpacked userspace is bind-mounted at /nvu with its own SONAME links.
    mkdir -p "$WORK/runsc/bundle" "$WORK/runsc/root" "$WORK/runsc/nvlib"
    # shellcheck disable=SC2086
    $SUDO mkdir -m 700 "$WORK/runsc/out"
    if [ -n "$SUDO" ]; then
        chmod 711 "$WORK" "$WORK/runsc" "$WORK/runsc/nvlib"
        chmod 755 "$WORK"/libnvtrace.so "$WORK"/cuda_plain "$WORK"/cuda_uvm "$WORK"/torch_work.py 2>/dev/null
    fi
    RUNSC_LIBS=${CUDA_HOME:+$CUDA_HOME/lib64}
    RSMI=$SMI
    if [ -n "$LIBDIR" ]; then
        for f in "$LIBDIR"/*; do ln -sf "/nvu/$(basename "$(readlink "$f")")" "$WORK/runsc/nvlib/$(basename "$f")"; done
        RUNSC_LIBS="$WORK/runsc/nvlib${RUNSC_LIBS:+:$RUNSC_LIBS}"
        RSMI=/nvu/nvidia-smi
    fi
    record_runsc nvidia-smi 90 "$RSMI"
    record_runsc nvidia-smi-q 90 "$RSMI" -q
    record_runsc nvidia-smi-csv 90 "$RSMI" --query-gpu=name,driver_version,memory.total,memory.used,utilization.gpu --format=csv
    for p in cuda_plain cuda_uvm; do
        [ -x "$WORK/$p" ] && record_runsc "$p" 120 "$WORK/$p"
    done
    [ "${TORCH:-0}" = 1 ] && record_runsc torch_work 300 "/torchenv/bin/$(basename "$TORCH_PYTHON")" -B "$WORK/torch_work.py"
    # shellcheck disable=SC2086
    $SUDO timeout 30 umount "$WORK/runsc/root/null-netns" 2>/dev/null
    # shellcheck disable=SC2086
    $SUDO timeout 60 rm -rf "$WORK/runsc"
fi

# overhead LABEL CMD...: CMD without the recorder, with statistics only and with the full
# trace, five interleaved rounds. The value is the program's own ns_per_ioctl when it
# prints one, else its wall time in microseconds.
overhead() {
    local label=$1 i mode t0 t1 out v pre left
    shift
    local none=() stats=() trace=()
    for i in 1 2 3 4 5; do
        for mode in none stats trace; do
            if [ $((BUDGET_END - $(date +%s))) -lt 60 ]; then
                echo "overhead $label: stopped (TRACE_BUDGET_S nearly exhausted)"
                break 2
            fi
            pre=("${NVENV[@]}" ${NVTRACE_PATHS:+"NVTRACE_PATHS=$NVTRACE_PATHS"})
            [ "$mode" = stats ] && pre+=("NVTRACE_STATS=$WORK/ov.stats" "LD_PRELOAD=$WORK/libnvtrace.so")
            [ "$mode" = trace ] && pre+=("NVTRACE_OUT=$WORK/ov.trace" "LD_PRELOAD=$WORK/libnvtrace.so")
            rm -f "$WORK"/ov.trace "$WORK"/ov.stats.*
            t0=$(date +%s%N)
            left=$((BUDGET_END - $(date +%s) - 5))
            out=$(timeout -k 5 $((left < 120 ? left : 120)) env "${pre[@]}" "$@" 2>&1) || { echo "overhead $label: $mode run failed"; break 2; }
            t1=$(date +%s%N)
            v=$(sed -n 's/.*ns_per_ioctl=\([0-9]*\).*/\1/p' <<< "$out")
            [ -z "$v" ] && v=$(((t1 - t0) / 1000))
            eval "$mode+=(\"\$v\")"
        done
        echo "overhead $label round $i: none=${none[-1]} stats=${stats[-1]} trace=${trace[-1]}"
    done
    for mode in none stats trace; do
        eval "out=\${$mode[*]-}"
        # shellcheck disable=SC2086 # one value per word
        [ -n "$out" ] && echo "overhead $label $mode: $(printf '%s\n' $out | sort -n \
            | awk '{a[NR]=$1} END {printf "median=%s min=%s max=%s n=%d", a[int((NR+1)/2)], a[1], a[NR], NR}')"
    done
    rm -f "$WORK"/ov.trace "$WORK"/ov.stats.*
}

section "recorder overhead"
echo "per-call cost: ns per control-shaped ioctl on /dev/null (fails in the kernel at once), 100000 calls"
NVTRACE_PATHS=/dev/null overhead "loop (ns per ioctl)" "$BIN/nv_trace_selftest" --bench 100000 /dev/null
if [ -x "$WORK/cuda_plain" ]; then
    echo "whole program: wall time of cuda_plain in microseconds"
    overhead "cuda_plain (wall us)" "$WORK/cuda_plain"
    run "statistics of one cuda_plain run" 120 env "${NVENV[@]}" "NVTRACE_STATS=$WORK/stats" \
        "LD_PRELOAD=$WORK/libnvtrace.so" "$WORK/cuda_plain"
    echo "busiest five by total time (of $(grep -c '^K ' "$WORK"/stats.* 2>/dev/null) kinds):"
    head -n 1 "$WORK"/stats.* 2>/dev/null | sed -E 's/pid=[0-9]+/pid=N/'
    grep -h '^K ' "$WORK"/stats.* 2>/dev/null | sort -t= -k3 -n -r | head -n 5
fi
if [ "$SELF_TEST" = 1 ]; then
    run "statistics of the stand-in program" 60 env NVTRACE_PATHS=/dev/null:/dev/zero:/dev/full \
        "NVTRACE_STATS=$WORK/stats" "LD_PRELOAD=$WORK/libnvtrace.so" \
        "$BIN/nv_trace_selftest" /dev/null /dev/zero /dev/full || STATUS=1
    cat "$WORK"/stats.* 2>/dev/null | sed -E 's/pid=[0-9]+/pid=N/'
    for want in '^nvstat 1 pid=[0-9]+ mode=native ioctls=10 ' '^K other 0x2a 0x1f0 count=2 ' \
        '^K other 0x2b 0xdead00 count=1 ' '^K other 0x30000001 0x0 count=2 total_ns=[0-9]+ p50_ns=[0-9]+ p99_ns=[0-9]+ max_ns=[0-9]+$'; do
        grep -q -E "$want" "$WORK"/stats.* 2>/dev/null || { echo "self-test: statistics lack: $want"; STATUS=1; }
    done
fi

section "audit"
ARGS=()
GVISOR_TSV="$TOOLS/native_gpu_trace/gvisor_nvproxy_$DRIVER.tsv"
# The self-test exercises the split with whichever table there is.
[ "$SELF_TEST" = 1 ] && GVISOR_TSV=$(ls "$TOOLS"/native_gpu_trace/gvisor_nvproxy_*.tsv 2>/dev/null | tail -n 1)
if [ -f "$GVISOR_TSV" ]; then ARGS=(--gvisor "$GVISOR_TSV")
else echo "no gVisor table for driver $DRIVER: the worklist is not split by what gVisor allows"; fi
for l in ${LABELS[@]+"${LABELS[@]}"}; do ARGS+=(--label "$l" "$TRACE_DIR/$l.trace"); done
if [ "${#LABELS[@]}" -eq 0 ]; then
    echo "no trace recorded: nothing to audit"
else
    run "nv_trace_audit" 300 "$AUDIT" --driver "$DRIVER" ${ALIASES[@]+"${ALIASES[@]}"} "${ARGS[@]}" \
        | tee "$WORK/audit.txt"
    [ "${PIPESTATUS[0]}" -eq 0 ] || STATUS=1
fi
if [ "$SELF_TEST" = 1 ]; then
    # The worklist lines the stand-in program must produce.
    for want in 'RM_ALLOC class 0x0041' 'RM_ALLOC class 0x0080' 'RM_ALLOC class 0xdead00' \
        'RM_CONTROL 0x000001f0' 'NV_ESC_REGISTER_FD' 'UVM_INITIALIZE' '^denied: [1-9]' \
        'RM_ALLOC class 0xdead00 .*\| \(c\) denies \(not in table\): status NV_ERR_INVALID_CLASS \|$' \
        '^denied where gVisor allows: [0-9]+ of [1-9][0-9]*; gVisor denies too: [0-9]+; in neither table: [1-9]'; do
        grep -q -E "$want" "$WORK/audit.txt" 2>/dev/null || { echo "self-test: report lacks: $want"; STATUS=1; }
    done
fi

section "summary"
echo "raw traces are not posted: they stay in \$TRACE_DIR on the host that recorded them"
printf '%s\n' ${SUMMARY[@]+"${SUMMARY[@]}"}
grep -E '^denied' "$WORK/audit.txt" 2>/dev/null
echo "wall time: $(($(date +%s) - START)) s of TRACE_BUDGET_S=${TRACE_BUDGET_S:-900}"
if [ "$SELF_TEST" = 1 ]; then
    [ "$STATUS" = 0 ] && echo "native_gpu_trace.sh --self-test: PASS" || echo "native_gpu_trace.sh --self-test: FAIL"
fi
exit "$STATUS"
