#!/usr/bin/env bash
# Native NVIDIA confirmation probe: builds and runs every probe but `identity` (it prints
# card UUIDs) with a timeout and prints one raw report to stdout. Steps are independent; a failing or hanging step is
# reported and the next one runs.
#
#   crates/rvisor-warden-gpu/tools/native_gpu_probe.sh 2>&1 | tee native_gpu_probe.txt
#   crates/rvisor-warden-gpu/tools/native_gpu_probe.sh --self-test
#
# Needs: Rust toolchain (rust-toolchain.toml), a C compiler, and on the GPU host the
# NVIDIA open kernel module, CUDA toolkit (nvcc, cuda.h 12.8+), cuda-checkpoint on PATH,
# runsc on PATH, and passwordless sudo (runsc only). Env: CUDA_HOME, RUNSC, NO_IPC_BENCH=1,
# PROBE_BUDGET_S (default 1800): a hard ceiling on the whole run; each step's timeout is
# capped to what is left and steps past the ceiling are reported as skipped.
set -u

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$ROOT" || exit 1
SRC="$ROOT/crates/rvisor-warden-gpu/tools/native_gpu_probe"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-probe.XXXXXX")
# runsc's sandboxed root has no CAP_DAC_OVERRIDE: binaries in $WORK must be world-readable.
chmod 755 "$WORK"
trap 'rm -rf "$WORK"' EXIT
BUDGET_END=$(($(date +%s) + ${PROBE_BUDGET_S:-1800}))
SELF_TEST=0
[ "${1:-}" = "--self-test" ] && SELF_TEST=1
SUMMARY=()

section() { printf '\n######## %s ########\n' "$1"; }

# run LABEL TIMEOUT_S CMD...: prints the command, its output, exit status and wall time.
run() {
    local label=$1 secs=$2 t0 t1 rc left
    shift 2
    left=$((BUDGET_END - $(date +%s)))
    if [ "$left" -lt 5 ]; then
        printf -- '--- %s: skipped (PROBE_BUDGET_S exhausted)\n' "$label"
        SUMMARY+=("$label: skipped (budget)")
        return 125
    fi
    [ "$secs" -gt "$left" ] && secs=$left
    local shown="$*"
    shown=${shown//"$WORK"/\$WORK}
    shown=${shown//"$ROOT"/.}
    printf -- '--- %s\n$ %s\n' "$label" "$shown"
    t0=$(date +%s%N)
    timeout -k 10 "$secs" "$@" 2>&1
    rc=$?
    t1=$(date +%s%N)
    [ "$rc" -eq 124 ] && echo "(timed out after ${secs}s)"
    printf -- '--- %s: exit=%d wall_ms=%d\n' "$label" "$rc" $(((t1 - t0) / 1000000))
    SUMMARY+=("$label: exit=$rc")
    return "$rc"
}

have() { command -v "$1" >/dev/null 2>&1; }

redact() { sed -E 's/^(\s*(Serial Number|GPU UUID|UUID|GPU PDI|Board ID|Board Part Number|GPU Part Number|Bus Id|Bus|Device|Domain|Module ID|GPU Fabric GUID|Platform Info|Chassis Serial Number)\s*:).*/\1 <redacted>/I; s/^(GPU) [0-9A-Fa-f]{4,8}:[0-9A-Fa-f]{2}:[0-9A-Fa-f]{2}\.[0-9A-Fa-f].*/\1 <redacted>/'; }

section "native_gpu_probe.sh"
echo "date_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "commit: $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
echo "mode: $([ "$SELF_TEST" = 1 ] && echo self-test || echo probe)"
HAVE_NV=0
[ -e /dev/nvidiactl ] && HAVE_NV=1
[ "$HAVE_NV" = 0 ] && echo "native_gpu_probe.sh: no NVIDIA device nodes (/dev/nvidiactl absent)"

section "q6 environment"
echo "kernel: $(uname -srm)"
grep -m1 PRETTY_NAME /etc/os-release 2>/dev/null
have lscpu && lscpu | grep -E '^(Model name|Socket|Core|Thread|CPU\(s\)|NUMA node\(s\))'
grep -m1 MemTotal /proc/meminfo
echo "/proc/driver/nvidia/version:"
cat /proc/driver/nvidia/version 2>&1
ls -l /dev/nvidia* 2>&1
lsmod 2>/dev/null | grep -E '^nvidia' || echo "lsmod: no nvidia modules"
if have nvidia-smi; then
    nvidia-smi --query-gpu=name,driver_version,memory.total,mig.mode.current,persistence_mode,compute_mode,pci.device_id --format=csv 2>&1
    nvidia-smi -q 2>&1 | head -n 60 | redact
else
    echo "nvidia-smi: not found"
fi
CUDA_HOME=${CUDA_HOME:-}
if [ -z "$CUDA_HOME" ]; then
    if [ -f /usr/local/cuda/include/cuda.h ]; then CUDA_HOME=/usr/local/cuda
    elif have nvcc; then CUDA_HOME=$(dirname "$(dirname "$(command -v nvcc)")"); fi
fi
NVCC=nvcc
[ -n "$CUDA_HOME" ] && [ -x "$CUDA_HOME/bin/nvcc" ] && NVCC="$CUDA_HOME/bin/nvcc"
echo "CUDA_HOME: ${CUDA_HOME:-<none>}"
have "$NVCC" && "$NVCC" --version | tail -n 2
have cuda-checkpoint && { echo "cuda-checkpoint: $(command -v cuda-checkpoint)"; cuda-checkpoint --help 2>&1 | head -n 5; } || echo "cuda-checkpoint: not found"
RUNSC=${RUNSC:-$(command -v runsc || true)}
if [ -n "$RUNSC" ]; then
    "$RUNSC" --version 2>&1 | head -n 3
    echo "runsc nvproxy supported drivers: $("$RUNSC" nvproxy list-supported-drivers 2>&1 | tr '\n' ' ')"
else
    echo "runsc: not found"
fi
[ -e /dev/kvm ] && echo "/dev/kvm: present" || echo "/dev/kvm: absent"
rustc --version 2>&1

section "build"
run "cargo build native_gpu_probe + ipc_bench" 900 \
    cargo build --release --manifest-path "$ROOT/Cargo.toml" -p rvisor-warden-gpuio \
    --example native_gpu_probe --example ipc_bench
PROBE="$ROOT/target/release/examples/native_gpu_probe"
IPC_BENCH="$ROOT/target/release/examples/ipc_bench"
if have "$NVCC"; then
    run "nvcc cuda_uvm.cu" 180 "$NVCC" -O2 -o "$WORK/cuda_uvm" "$SRC/cuda_uvm.cu"
    run "nvcc -ptx ckpt_kernel.cu" 60 "$NVCC" -ptx -o "$WORK/ckpt_kernel.ptx" "$SRC/ckpt_kernel.cu" &&
        export CKPT_PTX="$WORK/ckpt_kernel.ptx"
else
    echo "nvcc not found: q1 skipped; q5 targets launch no kernel"
fi
CKPT_FLAGS=(-O2 -I"${CUDA_HOME:-/usr/local/cuda}/include" -L"${CUDA_HOME:-/usr/local/cuda}/lib64/stubs")
if ! run "cc ckpt.c" 60 cc "${CKPT_FLAGS[@]}" -o "$WORK/ckpt" "$SRC/ckpt.c" -lcuda -ldl -lpthread; then
    run "cc ckpt.c -DNO_CUSTOM_STORAGE (fallback)" 60 \
        cc "${CKPT_FLAGS[@]}" -DNO_CUSTOM_STORAGE -o "$WORK/ckpt" "$SRC/ckpt.c" -lcuda -ldl -lpthread
fi

section "q2-q4 + probe environment: native_gpu_probe"
STATUS=0
if [ "$SELF_TEST" = 1 ]; then
    run "native_gpu_probe --self-test" 300 "$PROBE" --self-test || STATUS=1
fi
if [ "$HAVE_NV" = 0 ]; then
    run "native_gpu_probe" 60 "$PROBE"
else
    for p in env q2 q3-sysmem q3-vidmem q4-flags0 q4-mps; do
        t=120
        q2_args=()
        if [ "$p" = q2 ]; then
            t=180
            if [ -n "${PROBE_SPIN_NS:-}" ]; then
                t=600
                q2_args=(--spin-ns "$PROBE_SPIN_NS")
            fi
        fi
        run "native_gpu_probe --only $p${q2_args:+ ${q2_args[*]}}" "$t" "$PROBE" --only "$p" "${q2_args[@]}"
    done
fi

# write_bundle PROGRAM DEVICES_JSON: an OCI bundle over the read-only host root.
write_bundle() {
    BUNDLE="$WORK/bundle"
    mkdir -p "$BUNDLE"
    cat > "$BUNDLE/config.json" <<EOF
{
  "ociVersion": "1.0.0",
  "process": {
    "user": {"uid": 0, "gid": 0},
    "args": ["$1"],
    "env": ["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin", "CUDA_CACHE_DISABLE=1"],
    "cwd": "/"
  },
  "root": {"path": "/", "readonly": true},
  "hostname": "probe",
  "mounts": [
    {"destination": "/proc", "type": "proc", "source": "proc"},
    {"destination": "/dev", "type": "tmpfs", "source": "tmpfs"},
    {"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", "ro"]}
  ],
  "linux": {
    "namespaces": [{"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"}],
    "devices": [$2]
  }
}
EOF
}

# runsc_runs LABEL RUNS RUNSC_FLAGS...: times the bundle on systrap, ptrace and kvm. Timed
# runs carry no debug logging; after the first failure of a platform its remaining runs
# are skipped, and a non-timeout failure gets one untimed --debug rerun for the log.
runsc_runs() {
    local label=$1 runs=$2 p i id rroot logs rc bad=0
    shift 2
    for p in systrap ptrace kvm; do
        if [ "$p" = kvm ] && [ ! -e /dev/kvm ]; then
            echo "$label --platform=kvm skipped: /dev/kvm absent"
            continue
        fi
        rroot="$WORK/runsc-root-$p"
        logs="$WORK/runsc-logs-$p"
        mkdir -p "$rroot" "$logs"
        for i in $(seq "$runs"); do
            id="rvisor-probe-$p-$$-$i"
            # shellcheck disable=SC2086 # $SUDO is empty or "sudo -n"
            run "$label --platform=$p run $i" 90 $SUDO "$RUNSC" --root "$rroot" \
                --platform="$p" --network=none --ignore-cgroups "$@" \
                run --bundle "$BUNDLE" "$id"
            rc=$?
            $SUDO "$RUNSC" --root "$rroot" delete -force "$id" >/dev/null 2>&1
            [ "$rc" -eq 0 ] && continue
            bad=1
            if [ "$rc" -ne 124 ] && [ "$rc" -ne 125 ]; then
                # shellcheck disable=SC2086
                run "$label --platform=$p --debug rerun (for the log; not a timing)" 90 $SUDO "$RUNSC" \
                    --root "$rroot" --platform="$p" --network=none --ignore-cgroups "$@" \
                    --debug --debug-log="$logs/" run --bundle "$BUNDLE" "$id-debug"
                $SUDO "$RUNSC" --root "$rroot" delete -force "$id-debug" >/dev/null 2>&1
                echo "runsc log excerpt (nvproxy/error lines):"
                $SUDO sh -c "cat '$logs'/*" 2>/dev/null | grep -i -E 'nvproxy|error|fatal|unsupported' | tail -n 30
            fi
            echo "$label --platform=$p: remaining runs skipped after a failure"
            break
        done
        $SUDO umount "$rroot/null-netns" 2>/dev/null
        $SUDO rm -rf "$rroot" "$logs"
    done
    return "$bad"
}

section "q1 unified memory + kernel: native vs runsc --nvproxy"
if [ -x "$WORK/cuda_uvm" ]; then
    for i in 1 2 3; do run "q1 native run $i" 60 "$WORK/cuda_uvm"; done
fi
SUDO=""
[ "$(id -u)" -ne 0 ] && SUDO="sudo -n"
if [ -z "$RUNSC" ]; then
    echo "runsc comparison skipped: runsc not found"
elif [ -n "$SUDO" ] && ! sudo -n true 2>/dev/null; then
    echo "runsc comparison skipped: needs root or passwordless sudo"
elif [ "$HAVE_NV" = 0 ]; then
    echo "runsc --nvproxy comparison skipped: no /dev/nvidiactl"
    if [ "$SELF_TEST" = 1 ]; then
        cp /bin/true "$WORK/true"
        write_bundle "$WORK/true" ""
        runsc_runs "runsc bundle smoke (\$WORK/true, no GPU)" 1 || STATUS=1
    fi
elif [ ! -x "$WORK/cuda_uvm" ]; then
    echo "runsc --nvproxy comparison skipped: q1 binary not built"
else
    RUNSC_EXTRA=(--nvproxy)
    DRV=$(nvidia-smi --query-gpu=driver_version --format=csv,noheader 2>/dev/null | head -n 1)
    if ! "$RUNSC" nvproxy list-supported-drivers 2>/dev/null | grep -qx "$DRV"; then
        echo "driver $DRV not in runsc's supported list: adding --nvproxy-allow-unsupported-driver"
        RUNSC_EXTRA+=(--nvproxy-allow-unsupported-driver)
    fi
    DEVICES=""
    for d in /dev/nvidiactl /dev/nvidia[0-9]* /dev/nvidia-uvm /dev/nvidia-uvm-tools; do
        [ -c "$d" ] || continue
        DEVICES+="${DEVICES:+,}{\"path\":\"$d\",\"type\":\"c\",\"major\":$((16#$(stat -c %t "$d"))),\"minor\":$((16#$(stat -c %T "$d"))),\"fileMode\":438,\"uid\":0,\"gid\":0}"
    done
    write_bundle "$WORK/cuda_uvm" "$DEVICES"
    runsc_runs "q1 runsc --nvproxy" 3 "${RUNSC_EXTRA[@]}"
fi

section "q5 checkpoint"
if [ ! -x "$WORK/ckpt" ]; then
    echo "ckpt not built: q5 skipped"
else
    run "ckpt symbols" 30 "$WORK/ckpt" symbols
    if have cuda-checkpoint; then
        echo "--- cuda-checkpoint CLI on a child holding 1024 MiB"
        mkfifo "$WORK/hold.in"
        "$WORK/ckpt" hold 1024 <"$WORK/hold.in" >"$WORK/hold.out" 2>&1 &
        HOLD_PID=$!
        exec {HOLD_IN}>"$WORK/hold.in"
        line=""
        for _ in $(seq 60); do
            line=$(grep -m1 '^READY' "$WORK/hold.out" 2>/dev/null) && break
            kill -0 "$HOLD_PID" 2>/dev/null || break
            sleep 1
        done
        if [ -n "$line" ]; then
            echo "$line"
            pid=${line#READY pid=}
            pid=${pid%% *}
            run "cuda-checkpoint --get-state" 30 cuda-checkpoint --get-state --pid "$pid"
            run "cuda-checkpoint --toggle (suspend)" 120 cuda-checkpoint --toggle --pid "$pid"
            run "cuda-checkpoint --get-state" 30 cuda-checkpoint --get-state --pid "$pid"
            run "cuda-checkpoint --toggle (resume)" 120 cuda-checkpoint --toggle --pid "$pid"
            run "cuda-checkpoint --get-state" 30 cuda-checkpoint --get-state --pid "$pid"
            for a in lock checkpoint restore unlock; do
                run "cuda-checkpoint --action $a" 120 cuda-checkpoint --action "$a" --pid "$pid"
            done
            echo verify >&"$HOLD_IN"
            for _ in $(seq 60); do
                grep -q '^VERIFY' "$WORK/hold.out" && break
                kill -0 "$HOLD_PID" 2>/dev/null || break
                sleep 1
            done
        fi
        echo "hold child output:"
        cat "$WORK/hold.out"
        exec {HOLD_IN}>&-
        kill "$HOLD_PID" 2>/dev/null
        for _ in $(seq 10); do
            kill -0 "$HOLD_PID" 2>/dev/null || break
            sleep 1
        done
        kill -9 "$HOLD_PID" 2>/dev/null
        wait "$HOLD_PID" 2>/dev/null
    else
        echo "cuda-checkpoint not found: CLI timings skipped"
    fi
    run "ckpt api 256 MiB" 120 "$WORK/ckpt" api 256
    run "ckpt api 2048 MiB" 180 "$WORK/ckpt" api 2048
    run "ckpt uvm (expect refusal)" 120 "$WORK/ckpt" uvm
    run "ckpt uvm, lock and unlock only" 120 "$WORK/ckpt" uvm lock
    run "ckpt maps" 120 "$WORK/ckpt" maps
    run "ckpt custom 256 MiB" 150 "$WORK/ckpt" custom 256
    run "ckpt custom 256 MiB, target frozen during copies" 150 "$WORK/ckpt" custom 256 freeze
fi

section "broker transport baseline: ipc_bench"
if [ "$SELF_TEST" = 1 ] || [ "${NO_IPC_BENCH:-0}" = 1 ]; then
    echo "ipc_bench skipped (self-test or NO_IPC_BENCH=1)"
elif [ -x "$IPC_BENCH" ]; then
    run "ipc_bench" 180 "$IPC_BENCH"
fi

section "summary"
printf '%s\n' "${SUMMARY[@]}"
if [ "$SELF_TEST" = 1 ]; then
    [ "$STATUS" = 0 ] && echo "native_gpu_probe.sh --self-test: PASS" || echo "native_gpu_probe.sh --self-test: FAIL"
fi
exit "$STATUS"
