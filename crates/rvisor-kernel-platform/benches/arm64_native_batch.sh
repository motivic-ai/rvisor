#!/usr/bin/env bash
# One native arm64 Linux run for BENCHMARKS.md (#1244): host facts, then each bench RUNS times.
# Needs no /dev/kvm. With `runsc` on PATH the comparator columns fill; without it they stay empty.
# On an SVE host set RVISOR_REQUIRE_SVE=1 so `arm64_cpu_state` fails instead of skipping SVE.
# Each cargo step is cut off after STEP_TIMEOUT seconds (default 1800).
set -uo pipefail
cd "$(git rev-parse --show-toplevel)" || exit 1
runs=${RUNS:-3}
limit=${STEP_TIMEOUT:-1800}
warden=${CARGO_TARGET_DIR:-target}/release/rvisor-warden

run() {
    local name=$1 rc=0
    shift
    printf '\n=== %s ===\n' "$name"
    "$@" || rc=$?
    echo "step=$name exit=$rc"
}

host_facts() {
    git rev-parse HEAD
    rustc --version
    uname -srm
    lscpu
    grep -m1 Features /proc/cpuinfo
    grep -H . /sys/kernel/mm/transparent_hugepage/enabled /sys/kernel/mm/transparent_hugepage/shmem_enabled
    grep -E 'Seccomp|NoNewPrivs' /proc/self/status
    runsc --version || echo 'runsc: not on PATH'
}

kvm_probe() {
    python3 - <<'PY'
import fcntl, os, struct

try:
    kvm = os.open("/dev/kvm", os.O_RDWR)
except OSError as e:
    raise SystemExit(f"/dev/kvm: {e.strerror}")
print("KVM_GET_API_VERSION", fcntl.ioctl(kvm, 0xAE00))
caps = {
    "IRQFD": 32, "IOEVENTFD": 36, "ONE_REG": 70, "ARM_PSCI_0_2": 102, "ARM_USER_IRQ": 144,
    "ARM_VM_IPA_SIZE": 165, "ARM_SVE": 170, "ARM_PTRAUTH_ADDRESS": 171, "ARM_MTE": 205,
    "DIRTY_LOG_RING_ACQ_REL": 223, "COUNTER_OFFSET": 227,
}
for name, cap in caps.items():
    print(f"KVM_CAP_{name}", fcntl.ioctl(kvm, 0xAE03, cap))
vm = fcntl.ioctl(kvm, 0xAE01, 0)
try:
    fcntl.ioctl(vm, 0xC00CAEE0, struct.pack("III", 7, 0, 1))
    print("in-kernel GICv3: creatable")
except OSError as e:
    print(f"in-kernel GICv3: {e.strerror}")
PY
}

run host host_facts
run kvm_probe kvm_probe
run arm64_cpu_state timeout "$limit" cargo test --release -p rvisor-kernel-platform --test arm64_cpu_state -- --nocapture --test-threads=1
for bench in trap_cost runsc_scoreboard live_handover dirty_pages; do
    for r in $(seq "$runs"); do
        run "$bench.$r" timeout "$limit" cargo bench -p rvisor-kernel-platform --bench "$bench"
    done
done
run build_warden timeout "$limit" cargo build --release -p rvisor-warden
run fixtures timeout "$limit" cargo xtask fixtures --arch arm64 --ubuntu
for r in $(seq "$runs"); do
    run "workloads.$r" timeout "$limit" cargo xtask bench workloads --warden-bin "$warden" --iters 5
done
