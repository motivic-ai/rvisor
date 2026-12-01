#!/usr/bin/env bash
# Three-column GPU scoreboard from one run on a native NVIDIA host: nvidia-smi and the two
# CUDA probe programs, each run natively, under `runsc --nvproxy` (systrap and kvm) and
# under the nv_interpose LD_PRELOAD tool (every /dev/nvidia* call through NvidiaProxy and a
# rvisor-warden-gpuio broker child; no rvisor kernel, no sandbox, no trap cost). Prints one
# raw report: per cell and run the exit status, correctness, wall time and per-ioctl cost.
#
#   crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh 2>&1 | tee scoreboard.txt
#   crates/rvisor-warden-gpu/tools/native_gpu_scoreboard.sh --self-test
#
# Per-ioctl numbers come from one recorder format: the C shim of native_gpu_trace.sh in
# statistics mode (NVTRACE_STATS) for the native and runsc cells, and nv_interpose's own
# RVISOR_NV_STATS for the interposed cell. The native and runsc cells therefore run with
# the shim preloaded; its cost is measured by native_gpu_trace.sh ("recorder overhead").
#
# Needs: Rust toolchain, a C compiler, the NVIDIA kernel module, the CUDA toolkit (nvcc),
# runsc and root or passwordless sudo for the runsc cells. Env: CUDA_HOME, RUNSC;
# SCOREBOARD_RUNS (default 3); SCOREBOARD_BUDGET_S (default 1800), a hard ceiling;
# SCOREBOARD_COLD=1: do not hold the GPU open between cells;
# SCOREBOARD_SPLIT=1: add passthrough, interposed-spin (SPLIT_SPIN), optional
# interposed-ns-<ns> (comma-separated SPLIT_SPIN_NS), and interposed-pinned;
# TORCH_PYTHON, a python with a CUDA-enabled torch (a venv's bin/python), adds the
# tools/native_gpu_probe/torch_work.py row (nothing is installed);
# NVIDIA_USERSPACE_ROOT, a directory of <version>/ trees unpacked from NVIDIA's .run
# installer (--extract-only), used when the installed userspace does not match the module.
set -u

ROOT=$(cd "$(dirname "$0")/../../.." && pwd)
cd "$ROOT" || exit 1
TOOLS="$ROOT/crates/rvisor-warden-gpu/tools"
WORK=$(mktemp -d "${TMPDIR:-/tmp}/rvisor-native-gpu-scoreboard.XXXXXX")
# runsc's sandboxed root has no CAP_DAC_OVERRIDE: what it runs from $WORK must be readable.
chmod 755 "$WORK"
HOLDER=""
ACTIVE_RUNSC_ID=""
SUDO=""
RUNSC=""
RUNSC_WHY=""
cleanup() {
    [ -n "$HOLDER" ] && kill "$HOLDER" 2>/dev/null || true
    if [ -n "${RUNSC:-}" ] && [ -d "$WORK/runsc-root" ]; then
        if [ -n "${ACTIVE_RUNSC_ID:-}" ]; then
            # shellcheck disable=SC2086
            $SUDO timeout 30 "$RUNSC" --root "$WORK/runsc-root" delete -force "$ACTIVE_RUNSC_ID" >/dev/null 2>&1 || true
        fi
        # shellcheck disable=SC2086
        for cid in $($SUDO timeout 15 "$RUNSC" --root "$WORK/runsc-root" list -q 2>/dev/null || true); do
            # shellcheck disable=SC2086
            $SUDO timeout 30 "$RUNSC" --root "$WORK/runsc-root" delete -force "$cid" >/dev/null 2>&1 || true
        done
    fi
    if [ -e "$WORK/runsc-root/null-netns" ]; then
        # shellcheck disable=SC2086
        $SUDO timeout 30 umount "$WORK/runsc-root/null-netns" 2>/dev/null || true
    fi
    if [ -d "$WORK/runsc-root" ]; then
        # shellcheck disable=SC2086
        $SUDO timeout 60 rm -rf "$WORK/runsc-root" 2>/dev/null || true
    fi
    rm -rf "$WORK" 2>/dev/null || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
BUDGET_END=$(($(date +%s) + ${SCOREBOARD_BUDGET_S:-1800}))
RUNS=${SCOREBOARD_RUNS:-3}
TARGET=${CARGO_TARGET_DIR:-$ROOT/target}
SUMMARY=()
SELF_TEST=0
[ "${1:-}" = "--self-test" ] && SELF_TEST=1

section() { printf '\n######## %s ########\n' "$1"; }

build_columns() {
    COLUMNS=(native runsc-systrap runsc-kvm interposed)
    SPLIT_COLS=()
    if [ "${SCOREBOARD_SPLIT:-0}" = 1 ]; then
        SPLIT_COLS=(passthrough interposed-spin)
        if [ -n "${SPLIT_SPIN_NS:-}" ]; then
            local _ns_list _ns
            IFS=',' read -ra _ns_list <<< "$SPLIT_SPIN_NS"
            for _ns in "${_ns_list[@]}"; do
                _ns="${_ns#"${_ns%%[![:space:]]*}"}"
                _ns="${_ns%"${_ns##*[![:space:]]}"}"
                [ -n "$_ns" ] && SPLIT_COLS+=("interposed-ns-$_ns")
            done
        fi
        SPLIT_COLS+=(interposed-pinned)
        COLUMNS+=("${SPLIT_COLS[@]}")
    fi
}

column_variant() {
    local col=$1
    VARIANT=()
    case $col in
        passthrough) VARIANT=("RVISOR_NV_PASSTHROUGH=1") ;;
        interposed-spin) VARIANT=("RVISOR_GPUIO_SPIN=$SPLIT_SPIN") ;;
        interposed-ns-*) VARIANT=("RVISOR_GPUIO_SPIN_NS=${col#interposed-ns-}") ;;
        interposed-pinned) VARIANT=("RVISOR_NV_BROKER_CPU=$LAST_CPU" taskset -c "0-$((LAST_CPU - 1))") ;;
    esac
}

print_scoreboard() {
    awk '
        function val(k,   f) { for (f = 1; f <= NF; f++) if (index($f, k "=") == 1) return substr($f, length(k) + 2) }
        function med(list,   n, a, i, j, t) {
            n = split(list, a, " ")
            for (i = 2; i <= n; i++) for (j = i; j > 1 && a[j - 1] + 0 > a[j] + 0; j--) { t = a[j]; a[j] = a[j - 1]; a[j - 1] = t }
            return n ? sprintf("%s [%s-%s]", a[int((n + 1) / 2)], a[1], a[n]) : "-"
        }
        {
            k = val("workload") SUBSEP val("column")
            if (!(val("workload") in seenw)) { seenw[val("workload")] = 1; ws[++nw] = val("workload") }
            if (!(val("column") in seenc)) { seenc[val("column")] = 1; cs[++nc] = val("column") }
            runs[k]++; ok[k] += val("correct") == "yes"
            if (val("correct") == "yes") { wall[k] = wall[k] " " val("wall_ms"); io[k] = io[k] " " val("ioctl_us"); cnt[k] = cnt[k] " " val("ioctls") }
        }
        END {
            printf "%-11s %-20s %-6s %-22s %-10s %s\n", "workload", "column", "ok", "wall_ms", "ioctls", "ioctl_us"
            for (a = 1; a <= nw; a++) for (b = 1; b <= nc; b++) {
                k = ws[a] SUBSEP cs[b]
                if (!runs[k]) continue
                split(med(cnt[k]), c, " ")
                printf "%-11s %-20s %d/%-4d %-22s %-10s %s\n", ws[a], cs[b], ok[k], runs[k], med(wall[k]), c[1], med(io[k])
            }
        }' "$1" 2>/dev/null
}

print_split_summary() {
    local kinds_file=$1 w col
    for w in "${WORKLOADS[@]}"; do
        for col in interposed "${SPLIT_COLS[@]}"; do
            awk -v w="workload=$w" -v c="column=$col" '
                function med(list,   n, a, i, j, t) {
                    n = split(list, a, " ")
                    for (i = 2; i <= n; i++) for (j = i; j > 1 && a[j - 1] + 0 > a[j] + 0; j--) { t = a[j]; a[j] = a[j - 1]; a[j - 1] = t }
                    return a[int((n + 1) / 2)]
                }
                function val(f,   kv) { split(f, kv, "="); return kv[2] }
                $3 != w { next }
                $2 == "column=native" { k = $5 " " $6 " " $7; nat[k] = nat[k] " " val($9) }
                $2 == c { k = $5 " " $6 " " $7; tot[k] = tot[k] " " val($9); ring[k] = ring[k] " " val($13); cnt[k] = val($8) }
                END {
                    for (k in tot) if (k in nat) { T += med(tot[k]); R += med(ring[k]); N += med(nat[k]); n += cnt[k] }
                    if (n) printf "%-11s %-20s calls=%d call=%.1f ring=%.1f driver=%.1f proxy=%.1f hop=%.1f\n", substr(w, 10), substr(c, 8), n, T / 1e6, R / 1e6, N / 1e6, (T - R) / 1e6, (R - N) / 1e6
                }' "$kinds_file" 2>/dev/null
        done
    done
}

if [ "$SELF_TEST" = 1 ]; then
    section "native_gpu_scoreboard.sh --self-test"
    SPLIT_SPIN=4096
    LAST_CPU=1
    SCOREBOARD_SPLIT=0 SPLIT_SPIN_NS="" build_columns
    [ "${COLUMNS[*]}" = "native runsc-systrap runsc-kvm interposed" ] || { echo "FAIL default columns: ${COLUMNS[*]}"; exit 1; }
    SCOREBOARD_SPLIT=1 SPLIT_SPIN_NS="10000,50000" build_columns
    [ "${COLUMNS[*]}" = "native runsc-systrap runsc-kvm interposed passthrough interposed-spin interposed-ns-10000 interposed-ns-50000 interposed-pinned" ] || { echo "FAIL split columns: ${COLUMNS[*]}"; exit 1; }
    SCOREBOARD_SPLIT=1 SPLIT_SPIN_NS=$' 10000 ,\t50000 , ' build_columns
    [ "${COLUMNS[*]}" = "native runsc-systrap runsc-kvm interposed passthrough interposed-spin interposed-ns-10000 interposed-ns-50000 interposed-pinned" ] || { echo "FAIL split columns whitespace: ${COLUMNS[*]}"; exit 1; }
    column_variant interposed-spin
    [ "${VARIANT[*]}" = "RVISOR_GPUIO_SPIN=4096" ] || { echo "FAIL interposed-spin variant: ${VARIANT[*]}"; exit 1; }
    column_variant interposed-ns-10000
    [ "${VARIANT[*]}" = "RVISOR_GPUIO_SPIN_NS=10000" ] || { echo "FAIL interposed-ns-10000 variant: ${VARIANT[*]}"; exit 1; }
    column_variant interposed
    [ "${#VARIANT[@]}" -eq 0 ] || { echo "FAIL interposed variant: ${VARIANT[*]}"; exit 1; }
    cat > "$WORK/cells.txt" <<'EOF'
column=native workload=nvidia-smi run=1 correct=yes wall_ms=50 ioctls=40 ioctl_us=2000
column=interposed workload=nvidia-smi run=1 correct=yes wall_ms=60 ioctls=40 ioctl_us=3500
column=interposed-ns-10000 workload=nvidia-smi run=1 correct=yes wall_ms=52 ioctls=40 ioctl_us=2200
EOF
    cat > "$WORK/kinds" <<'EOF'
K column=native workload=nvidia-smi run=1 ctl 0x2a 0x1 count=40 total_ns=2000000 p50_ns=50000 p95_ns=60000 p99_ns=70000 ring_ns=0
K column=interposed workload=nvidia-smi run=1 ctl 0x2a 0x1 count=40 total_ns=3500000 p50_ns=80000 p95_ns=90000 p99_ns=100000 ring_ns=3000000
K column=interposed-ns-10000 workload=nvidia-smi run=1 ctl 0x2a 0x1 count=40 total_ns=2200000 p50_ns=55000 p95_ns=65000 p99_ns=75000 ring_ns=2100000
EOF
    WORKLOADS=(nvidia-smi)
    out=$(print_scoreboard "$WORK/cells.txt")
    echo "$out" | grep -q 'interposed-ns-10000' || { echo "FAIL scoreboard output: $out"; exit 1; }
    split_out=$(print_split_summary "$WORK/kinds")
    echo "$split_out" | grep -q 'interposed-ns-10000.*hop=0.1' || { echo "FAIL split output: $split_out"; exit 1; }
    echo "native_gpu_scoreboard.sh --self-test: PASS"
    exit 0
fi

left() { echo $((BUDGET_END - $(date +%s))); }

# run LABEL TIMEOUT_S CMD...: prints the command, its output, exit status and wall time.
run() {
    local label=$1 secs=$2 t0 t1 rc
    shift 2
    if [ "$(left)" -lt 5 ]; then
        printf -- '--- %s: skipped (SCOREBOARD_BUDGET_S exhausted)\n' "$label"
        SUMMARY+=("$label: skipped (budget)")
        return 125
    fi
    [ "$secs" -gt "$(left)" ] && secs=$(left)
    local shown="$*"
    shown=${shown//"$WORK"/\$WORK}
    shown=${shown//"$TARGET"/\$TARGET}
    shown=${shown//"$ROOT"/.}
    [ -n "${TORCH_PYTHON:-}" ] && shown=${shown//"$TORCH_PYTHON"/\$TORCH_PYTHON}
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

section "native_gpu_scoreboard.sh"
echo "date_utc: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "commit: $(git -C "$ROOT" rev-parse HEAD 2>/dev/null || echo unknown)"
echo "kernel: $(uname -srm)"
grep -m1 PRETTY_NAME /etc/os-release 2>/dev/null
have lscpu && lscpu | grep -E '^(Model name|CPU\(s\))'
grep -m1 MemTotal /proc/meminfo
rustc --version 2>&1
echo "runs per cell: $RUNS"

section "driver and userspace"
LOADED=$(cat /sys/module/nvidia/version 2>/dev/null)
if [ ! -e /dev/nvidiactl ] || [ -z "$LOADED" ]; then
    echo "native_gpu_scoreboard.sh: no NVIDIA device nodes or no loaded module: nothing to measure"
    exit 1
fi
echo "loaded module: $LOADED"
SYSTEM=$(readlink -f "$(ldconfig -p 2>/dev/null | awk '/libnvidia-ml\.so\.1 /{print $NF; exit}')" 2>/dev/null)
SYSTEM=${SYSTEM##*libnvidia-ml.so.}
echo "installed userspace: ${SYSTEM:-<none>}"
TREE="${NVIDIA_USERSPACE_ROOT:-}/$LOADED"
LIBDIR=""
RLIBDIR=""
if [ "$SYSTEM" = "$LOADED" ] && have nvidia-smi; then
    SMI=$(command -v nvidia-smi)
    RSMI=$SMI
    echo "userspace used: $LOADED (installed)"
elif [ -n "${NVIDIA_USERSPACE_ROOT:-}" ] && [ -x "$TREE/nvidia-smi" ]; then
    # The unpacked tree has no SONAME links: make them, once for the host and once for
    # runsc, which sees the tree bind-mounted at /nvidia-userspace.
    LIBDIR="$WORK/nvlib"
    RLIBDIR="$WORK/nvlib-runsc"
    mkdir -p "$LIBDIR" "$RLIBDIR"
    for f in "$TREE"/lib*.so*; do
        [ -f "$f" ] || continue
        b=$(basename "$f")
        soname=$(readelf -d "$f" 2>/dev/null | sed -n 's/.*(SONAME).*\[\(.*\)\]/\1/p')
        for n in "$b" $soname; do
            ln -sf "$f" "$LIBDIR/$n"
            ln -sf "/nvidia-userspace/$b" "$RLIBDIR/$n"
        done
    done
    SMI="$TREE/nvidia-smi"
    RSMI=/nvidia-userspace/nvidia-smi
    echo "userspace used: $LOADED (unpacked under \$NVIDIA_USERSPACE_ROOT, selected by LD_LIBRARY_PATH)"
else
    echo "native_gpu_scoreboard.sh: no userspace matching the loaded module (set NVIDIA_USERSPACE_ROOT)"
    exit 1
fi
CUDA_HOME=${CUDA_HOME:-}
if [ -z "$CUDA_HOME" ]; then
    if [ -f /usr/local/cuda/include/cuda.h ]; then CUDA_HOME=/usr/local/cuda
    elif have nvcc; then CUDA_HOME=$(dirname "$(dirname "$(command -v nvcc)")"); fi
fi
NVCC=nvcc
[ -n "$CUDA_HOME" ] && [ -x "$CUDA_HOME/bin/nvcc" ] && NVCC="$CUDA_HOME/bin/nvcc"
have "$NVCC" && "$NVCC" --version | tail -n 2
RUNSC=${RUNSC:-$(command -v runsc || true)}
SUDO=""
[ "$(id -u)" -ne 0 ] && SUDO="sudo -n"
RUNSC_WHY=""
if [ -z "$RUNSC" ]; then
    RUNSC_WHY="runsc not found"
elif [ -n "$SUDO" ] && ! sudo -n true 2>/dev/null; then
    RUNSC_WHY="needs root or passwordless sudo"
else
    "$RUNSC" --version 2>&1 | head -n 2
fi
RUNSC_FLAGS=(--network=none --ignore-cgroups --nvproxy)
if [ -z "$RUNSC_WHY" ] && ! "$RUNSC" nvproxy list-supported-drivers 2>/dev/null | grep -qx "$LOADED"; then
    echo "driver $LOADED not in runsc's supported list: adding --nvproxy-allow-unsupported-driver"
    RUNSC_FLAGS+=(--nvproxy-allow-unsupported-driver)
fi
[ -e /dev/kvm ] && echo "/dev/kvm: present" || echo "/dev/kvm: absent"

section "build"
run "cargo build nv_interpose + broker + nv_trace_audit" 900 cargo build --quiet --release \
    --manifest-path "$ROOT/Cargo.toml" -p rvisor-warden-gpuio --example nv_interpose --bin rvisor-warden-gpuio \
    -p rvisor-warden-gpu --example nv_trace_audit || BUILD_FAILED=1
INTERPOSER="$TARGET/release/examples/libnv_interpose.so"
BROKER="$TARGET/release/rvisor-warden-gpuio"
# The tables let the shim tell RM controls and allocations apart by command and class.
run "layout tables" 30 sh -c '"$0" --driver "$1" --shim-tables > "$2"' \
    "$TARGET/release/examples/nv_trace_audit" "$LOADED" "$WORK/nvtrace_tables.h" || BUILD_FAILED=1
run "cc nvtrace.c" 60 cc -O2 -fPIC -shared -pthread -DNVT_TABLES='"nvtrace_tables.h"' -I"$WORK" \
    -o "$WORK/libnvtrace.so" "$TOOLS/native_gpu_trace/nvtrace.c" -ldl || BUILD_FAILED=1
for p in cuda_plain cuda_uvm; do
    run "nvcc $p.cu" 180 "$NVCC" -O2 -o "$WORK/$p" "$TOOLS/native_gpu_probe/$p.cu" || BUILD_FAILED=1
done
if [ -n "${BUILD_FAILED:-}" ]; then
    echo "native_gpu_scoreboard.sh: a build step failed: nothing measured (older binaries could be stale)"
    exit 1
fi
TORCH_VENV=""
if [ -z "${TORCH_PYTHON:-}" ]; then
    echo "TORCH_PYTHON not set: no torch_work row"
elif run "torch check" 120 env "LD_LIBRARY_PATH=${LIBDIR:+$LIBDIR:}${CUDA_HOME:+$CUDA_HOME/lib64}" \
    "$TORCH_PYTHON" -B -W ignore -c \
    'import torch, sys; print("torch", torch.__version__, "cuda runtime", torch.version.cuda); sys.exit(not torch.cuda.is_available())'; then
    # runsc cannot read the venv in place: it is bind-mounted at /torchenv.
    cp "$TOOLS/native_gpu_probe/torch_work.py" "$WORK/"
    TORCH_VENV=$(cd "$(dirname "$TORCH_PYTHON")/.." && pwd)
else
    echo "TORCH_PYTHON has no CUDA-enabled torch: no torch_work row"
fi
chmod -R a+rX "$WORK"

QUERY=--query-gpu=index,name,uuid,pci.bus_id
WORKLOADS=(nvidia-smi cuda_plain cuda_uvm)
[ -n "$TORCH_VENV" ] && WORKLOADS+=(torch_work)
# SCOREBOARD_SPLIT=1: interposed variants that split its overhead. `passthrough`: the same
# hooks, no proxy, the driver called directly (interposition alone). `interposed-spin`: both
# ring sides spin SPLIT_SPIN iterations before sleeping on the futex (`interposed` itself uses
# the ring's default, a time budget).
# `interposed-ns-<ns>`: comma-separated nanosecond budgets from SPLIT_SPIN_NS.
# `interposed-pinned`: the broker on the last CPU, the program on the others.
SPLIT_SPIN=${SPLIT_SPIN:-262144}
SPLIT_SPIN_NS=${SPLIT_SPIN_NS:-}
LAST_CPU=$(($(nproc) - 1))
build_columns

# argv WORKLOAD COLUMN: the workload's command line as that column sees it.
argv() {
    case $1 in
        nvidia-smi) if [ "${2%%-*}" = runsc ]; then echo "$RSMI $QUERY --format=csv,noheader"
                    else echo "$SMI $QUERY --format=csv,noheader"; fi ;;
        torch_work) if [ "${2%%-*}" = runsc ]; then echo "/torchenv/bin/$(basename "$TORCH_PYTHON") -B -W ignore $WORK/torch_work.py"
                    else echo "$TORCH_PYTHON -B -W ignore $WORK/torch_work.py"; fi ;;
        *) echo "$WORK/$1" ;;
    esac
}

# correct WORKLOAD OUT RC: the workload's own verdict on its output.
correct() {
    [ "$3" -eq 0 ] || return 1
    case $1 in
        nvidia-smi) [ "$(grep -c . "$2")" -eq 1 ] && grep -q '^0, ' "$2" ;;
        *) grep -q "^$1: OK " "$2" ;;
    esac
}

redact() {
    sed -E -e 's/[0-9a-fA-F]{4,8}:[0-9a-fA-F]{2}:[0-9a-fA-F]{2}\.[0-7]/<pci>/g; s/GPU-[0-9a-fA-F-]{36}/<uuid>/g' \
        -e "s|${TORCH_VENV:-/nonexistent-venv}|\$TORCH_VENV|g"
}

# shown WORKLOAD OUT: the output with identifiers replaced by whether they equal native's.
shown() {
    if [ "$1" = nvidia-smi ]; then
        awk -F', ' -v n="$WORK/smi-native-ids" 'BEGIN { getline ids < n; split(ids, h, ", ") }
            NF >= 4 { printf "%s, %s, uuid=%s, bus=%s\n", $1, $2, ($3 == h[3] ? "as-native" : "differs"),
                      ($4 == h[4] ? "as-native" : "differs"); next } { print }' "$2"
    elif grep -q "^$1: OK " "$2"; then
        grep -m1 "^$1: OK " "$2"
    else
        tail -n 5 "$2"
    fi | redact
}

# bundle PROGRAM_ARGV STATS_DIR: an OCI bundle over the read-only host root.
bundle() {
    local args="" a mounts="" env
    for a in $1; do args+="${args:+, }\"$a\""; done
    env="\"PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin\", \"CUDA_CACHE_DISABLE=1\""
    env+=", \"LD_LIBRARY_PATH=${RLIBDIR:+$RLIBDIR:}${CUDA_HOME:+$CUDA_HOME/lib64}\""
    env+=", \"NVTRACE_STATS=$2/st\", \"LD_PRELOAD=$WORK/libnvtrace.so\""
    [ -n "$RLIBDIR" ] && mounts+=", {\"destination\": \"/nvidia-userspace\", \"type\": \"bind\", \"source\": \"$TREE\", \"options\": [\"rbind\", \"ro\"]}"
    [ -n "$TORCH_VENV" ] && mounts+=", {\"destination\": \"/torchenv\", \"type\": \"bind\", \"source\": \"$TORCH_VENV\", \"options\": [\"rbind\", \"ro\"]}"
    mounts+=", {\"destination\": \"$2\", \"type\": \"bind\", \"source\": \"$2\", \"options\": [\"rbind\", \"rw\"]}"
    mkdir -p "$WORK/bundle"
    cat > "$WORK/bundle/config.json" <<EOF
{
  "ociVersion": "1.0.0",
  "process": {"user": {"uid": 0, "gid": 0}, "args": [$args], "env": [$env], "cwd": "/"},
  "root": {"path": "/", "readonly": true},
  "hostname": "scoreboard",
  "mounts": [
    {"destination": "/proc", "type": "proc", "source": "proc"},
    {"destination": "/dev", "type": "tmpfs", "source": "tmpfs"},
    {"destination": "/sys", "type": "sysfs", "source": "sysfs", "options": ["nosuid", "noexec", "nodev", "ro"]}$mounts
  ],
  "linux": {
    "namespaces": [{"type": "pid"}, {"type": "ipc"}, {"type": "uts"}, {"type": "mount"}],
    "devices": [$DEVICES]
  }
}
EOF
}
DEVICES=""
for d in /dev/nvidiactl /dev/nvidia[0-9]* /dev/nvidia-uvm /dev/nvidia-uvm-tools; do
    [ -c "$d" ] || continue
    DEVICES+="${DEVICES:+,}{\"path\":\"$d\",\"type\":\"c\",\"major\":$((16#$(stat -c %t "$d"))),\"minor\":$((16#$(stat -c %T "$d"))),\"fileMode\":438,\"uid\":0,\"gid\":0}"
done

# cell COLUMN WORKLOAD RUN: one timed run; prints a `C` line and, for a first or failed
# run, the program's output and statistics.
cell() {
    local col=$1 w=$2 i=$3 dir="$WORK/cells/$1/$2/$3" t0 t1 rc ok ioctls ns id holders
    mkdir -p "$dir"
    chmod 777 "$dir"
    local host_env=("CUDA_CACHE_DISABLE=1" "LD_LIBRARY_PATH=${LIBDIR:+$LIBDIR:}${CUDA_HOME:+$CUDA_HOME/lib64}")
    # shellcheck disable=SC2046 # argv is split on purpose
    case $col in
        native) set -- env "${host_env[@]}" "NVTRACE_STATS=$dir/st" "LD_PRELOAD=$WORK/libnvtrace.so" $(argv "$w" "$col") ;;
        interposed | passthrough | interposed-spin | interposed-ns-* | interposed-pinned)
            column_variant "$col"
            set -- env -u RVISOR_GPUIO_SPIN -u RVISOR_GPUIO_SPIN_NS "${host_env[@]}" \
                "RVISOR_NV_BROKER=$BROKER" "RVISOR_NV_STATS=$dir/st" \
                "RVISOR_NV_LOG=$dir/log" "LD_PRELOAD=$INTERPOSER" "${VARIANT[@]}" $(argv "$w" "$col") ;;
        runsc-*)
            id="rvisor-scoreboard-$$-$w-$i"
            ACTIVE_RUNSC_ID="$id"
            bundle "$(argv "$w" "$col")" "$dir"
            # shellcheck disable=SC2086 # $SUDO is empty or "sudo -n"
            set -- $SUDO "$RUNSC" --root "$WORK/runsc-root" --platform="${col#runsc-}" "${RUNSC_FLAGS[@]}" \
                run --bundle "$WORK/bundle" "$id" ;;
    esac
    # Another process holding the GPU open spares the run the adapter's initialisation.
    holders=$(find /proc/[0-9]*/fd -lname '/dev/nvidia[0-9]*' 2>/dev/null | wc -l)
    t0=$(date +%s%N)
    timeout -k 10 120 "$@" > "$dir/out" 2>&1
    rc=$?
    t1=$(date +%s%N)
    if [ -n "${id:-}" ]; then
        # shellcheck disable=SC2086
        $SUDO timeout 30 "$RUNSC" --root "$WORK/runsc-root" delete -force "$id" >/dev/null 2>&1
        ACTIVE_RUNSC_ID=""
    fi
    correct "$w" "$dir/out" "$rc" && ok=yes || ok=no
    ioctls=$(cat "$dir"/st.* 2>/dev/null | awk '/^nvstat/ { for (f = 1; f <= NF; f++) if ($f ~ /^ioctls=/) s += substr($f, 8) } END { print s + 0 }')
    ns=$(cat "$dir"/st.* 2>/dev/null | awk '/^nvstat/ { for (f = 1; f <= NF; f++) if ($f ~ /^ioctl_ns=/) s += substr($f, 10) } END { print s + 0 }')
    echo "C column=$col workload=$w run=$i exit=$rc correct=$ok wall_ms=$(((t1 - t0) / 1000000)) ioctls=$ioctls ioctl_us=$((ns / 1000)) gpu_holders_before=$holders"
    if [ "$i" = 1 ] || [ "$ok" = no ]; then
        shown "$w" "$dir/out" | sed 's/^/    out: /'
        cat "$dir"/st.* 2>/dev/null | grep -v '^K ' | sed -E 's/pid=[0-9]+/pid=N/; s/^/    stat: /'
        cat "$dir"/st.* 2>/dev/null | grep '^K ' | sort -t= -k3 -n -r | head -n 8 | sed 's/^/    stat: /'
        [ -f "$dir/log" ] && grep -E 'refused|errno|failed|denied' "$dir/log" | head -n 8 | redact | sed -E 's/^[0-9]+ /    log: /'
    fi
    cat "$dir"/st.* 2>/dev/null | sed -n "s/^K /K column=$col workload=$w run=$i /p" >> "$WORK/kinds"
    echo "column=$col workload=$w run=$i correct=$ok wall_ms=$(((t1 - t0) / 1000000)) ioctls=$ioctls ioctl_us=$((ns / 1000))" >> "$WORK/cells.txt"
}

section "cells"
echo "columns: native = the program on the host kernel (with the statistics shim preloaded);"
echo "  runsc-<platform> = runsc --nvproxy on that platform (shim preloaded inside the sandbox);"
echo "  interposed = the program on the host kernel with nv_interpose preloaded: every /dev/nvidia*"
echo "  call through NvidiaProxy and a broker child. Not a sandbox; no rvisor kernel, no trap cost."
# The first open of an idle GPU initialises the adapter (about 1 s here); whether another
# process holds it open would decide which cells pay that. One open descriptor held for the
# whole run makes every cell start warm, as under persistence mode.
if [ "${SCOREBOARD_COLD:-0}" = 1 ]; then
    echo "adapter: not held (SCOREBOARD_COLD=1): a cell pays initialisation when no other process holds the GPU"
else
    sleep infinity 3< /dev/nvidia0 &
    HOLDER=$!
    echo "adapter: held open by the script for the whole run (gpu_holders_before counts that descriptor)"
fi
# Native ids for the comparison in `shown`.
env "LD_LIBRARY_PATH=${LIBDIR:+$LIBDIR}" "$SMI" "$QUERY" --format=csv,noheader 2>/dev/null | head -n 1 > "$WORK/smi-native-ids"
for w in "${WORKLOADS[@]}"; do
    for i in $(seq "$RUNS"); do
        # Columns interleaved within a round so drift hits every column alike.
        for col in "${COLUMNS[@]}"; do
            if [ "$(left)" -lt 150 ]; then
                echo "C column=$col workload=$w run=$i skipped=budget"
                continue
            fi
            case $col in
                runsc-*)
                    if [ -n "$RUNSC_WHY" ]; then
                        [ "$i" = 1 ] && echo "C column=$col workload=$w skipped=\"$RUNSC_WHY\""
                        continue
                    fi
                    if [ "$col" = runsc-kvm ] && [ ! -e /dev/kvm ]; then
                        [ "$i" = 1 ] && echo "C column=$col workload=$w skipped=\"/dev/kvm absent\""
                        continue
                    fi ;;
            esac
            cell "$col" "$w" "$i"
        done
    done
done
if [ -z "$RUNSC_WHY" ]; then
    # shellcheck disable=SC2086
    $SUDO timeout 30 umount "$WORK/runsc-root/null-netns" 2>/dev/null || true
    # shellcheck disable=SC2086
    $SUDO timeout 60 rm -rf "$WORK/runsc-root" 2>/dev/null || true
fi

section "scoreboard"
echo "wall_ms and ioctl_us: median [min-max] over the runs; ok: correct runs / runs"
print_scoreboard "$WORK/cells.txt"

section "hot ioctl kinds"
echo "per workload the five kinds with the most native time; p50/p99 in us, median [min-max] over correct and failed runs alike"
for w in "${WORKLOADS[@]}"; do
    hot=$(awk -v w="workload=$w" '$2 == "column=native" && $3 == w { split($9, t, "="); s[$5 " " $6 " " $7] += t[2] }
        END { for (k in s) print s[k], k }' "$WORK/kinds" 2>/dev/null | sort -n -r | head -n 5 | cut -d' ' -f2-)
    [ -z "$hot" ] && { echo "$w: no native statistics"; continue; }
    echo "$w:"
    while read -r node nr sub; do
        for col in "${COLUMNS[@]}"; do
            awk -v c="column=$col" -v w="workload=$w" -v k="$node $nr $sub" '
                function med(list,   n, a, i, j, t) {
                    n = split(list, a, " ")
                    for (i = 2; i <= n; i++) for (j = i; j > 1 && a[j - 1] + 0 > a[j] + 0; j--) { t = a[j]; a[j] = a[j - 1]; a[j - 1] = t }
                    return sprintf("%.1f [%.1f-%.1f]", a[int((n + 1) / 2)] / 1000, a[1] / 1000, a[n] / 1000)
                }
                $2 == c && $3 == w && $5 " " $6 " " $7 == k {
                    for (f = 8; f <= NF; f++) { split($f, kv, "="); v[kv[1]] = kv[2] }
                    n++; cnt = cnt " " v["count"]; p50 = p50 " " v["p50_ns"]; p99 = p99 " " v["p99_ns"]
                }
                END { if (n) printf "  %-26s %-20s count=%s p50_us=%s p99_us=%s\n", k, substr(c, 8), substr(cnt, 2), med(p50), med(p99) }
            ' "$WORK/kinds"
        done
    done <<< "$hot"
done

section "where the interposed column spends more"
echo "per workload: per ioctl kind, median over runs of its total time, interposed minus native;"
echo "the ten largest differences, then the sum over every kind both columns issued"
for w in "${WORKLOADS[@]}"; do
    awk -v w="workload=$w" '
        function med(list,   n, a, i, j, t) {
            n = split(list, a, " ")
            for (i = 2; i <= n; i++) for (j = i; j > 1 && a[j - 1] + 0 > a[j] + 0; j--) { t = a[j]; a[j] = a[j - 1]; a[j - 1] = t }
            return a[int((n + 1) / 2)]
        }
        $3 == w && ($2 == "column=native" || $2 == "column=interposed") {
            k = $5 " " $6 " " $7; split($9, t, "="); split($8, c, "=")
            tot[$2, k] = tot[$2, k] " " t[2]; cnt[k] = c[2]; kinds[k] = 1
        }
        END {
            for (k in kinds) {
                if (!(("column=native", k) in tot) || !(("column=interposed", k) in tot)) continue
                d = med(tot["column=interposed", k]) - med(tot["column=native", k])
                sum += d; calls += cnt[k]
                printf "%12.1f us  %-26s count=%s\n", d / 1000, k, cnt[k] | "sort -n -r | head -n 10"
            }
            close("sort -n -r | head -n 10")
            printf "%12.1f us  over %d calls of the kinds both columns issued\n", sum / 1000, calls
        }' "$WORK/kinds" 2>/dev/null | sed "s/^/$w: /"
done

if [ "${SCOREBOARD_SPLIT:-0}" = 1 ]; then
    section "split of the interposed time"
    echo "SPLIT_SPIN=$SPLIT_SPIN (interposed-spin)${SPLIT_SPIN_NS:+ SPLIT_SPIN_NS=$SPLIT_SPIN_NS (interposed-ns-*)}"
    echo "per workload and interposed column, summed over the kinds it shares with native (median"
    echo "over runs per kind), ms: call = in the interposer's hook; ring = of it, ring submission"
    echo "to completion; driver = the native column's time for the same kinds; proxy = call - ring;"
    echo "hop = ring - driver (the broker's hop, its staging and the driver call there)"
    print_split_summary "$WORK/kinds"
fi

section "summary"
printf '%s\n' "${SUMMARY[@]}"
STATUS=0
grep -q 'correct=no' "$WORK/cells.txt" 2>/dev/null && STATUS=1
echo "native_gpu_scoreboard.sh: $([ "$STATUS" = 0 ] && echo "every cell correct" || echo "some cells not correct (see C lines)")"
exit "$STATUS"
