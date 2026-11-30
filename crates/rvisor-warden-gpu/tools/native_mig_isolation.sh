#!/usr/bin/env bash
# native_mig_isolation.sh — Step 9 MIG two-tenant isolation verifier.
#
# Usage:
#   native_mig_isolation.sh --self-test   # Offline syntax + mock two-tenant isolation check (no GPU needed)
#   native_mig_isolation.sh               # Live check on a MIG-capable A100/H100/B200 host
#
# Live mode discovers at least two distinct MIG GI/CI slices under
# /proc/driver/nvidia/capabilities/gpu*/mig/, verifies their /dev/nvidia-caps/nvidia-cap*
# device minors are disjoint, and proves two separate tenants confined to those slices
# cannot see or open each other's capability nodes or MIG partitions.

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../../.." && pwd)"

die() {
    echo "native_mig_isolation: ERROR: $*" >&2
    exit 1
}

SELF_TEST_TMP=""

cleanup_self_test() {
    if [[ -n "${SELF_TEST_TMP}" ]]; then
        rm -rf -- "${SELF_TEST_TMP}"
        SELF_TEST_TMP=""
    fi
}

self_test() {
    bash -n "${BASH_SOURCE[0]}" || die "bash syntax check failed"
    # Verify capability-file minor parser and distinct-GI discovery on synthetic procfs fixtures.
    SELF_TEST_TMP="$(mktemp -d)"
    trap cleanup_self_test EXIT
    mkdir -p "${SELF_TEST_TMP}/gpu0/mig/gi1/ci0" \
        "${SELF_TEST_TMP}/gpu0/mig/gi1/ci1" \
        "${SELF_TEST_TMP}/gpu0/mig/gi2/ci0"
    printf 'DeviceFileMinor: 12\nDeviceFileModify: 0\n' > "${SELF_TEST_TMP}/gpu0/mig/gi1/access"
    printf 'DeviceFileMinor: 13\nDeviceFileModify: 0\n' > "${SELF_TEST_TMP}/gpu0/mig/gi1/ci0/access"
    printf 'DeviceFileMinor: 14\nDeviceFileModify: 0\n' > "${SELF_TEST_TMP}/gpu0/mig/gi1/ci1/access"
    printf 'DeviceFileMinor: 21\nDeviceFileModify: 0\n' > "${SELF_TEST_TMP}/gpu0/mig/gi2/access"
    printf 'DeviceFileMinor: 22\nDeviceFileModify: 0\n' > "${SELF_TEST_TMP}/gpu0/mig/gi2/ci0/access"

    local m1 m2
    m1="$(parse_minor "${SELF_TEST_TMP}/gpu0/mig/gi1/access")"
    m2="$(parse_minor "${SELF_TEST_TMP}/gpu0/mig/gi2/access")"
    [[ "${m1}" == "12" && "${m2}" == "21" ]] || die "unexpected parsed minors: ${m1}, ${m2}"

    local slices=()
    mapfile -t slices < <(discover_mig_slices "${SELF_TEST_TMP}")
    [[ "${#slices[@]}" -eq 2 ]] || die "expected 2 discovered slices, got ${#slices[@]}"
    [[ "${slices[0]}" == "gpu0:gi1:ci0:12:13" && "${slices[1]}" == "gpu0:gi2:ci0:21:22" ]] \
        || die "unexpected distinct-GI slice selection: ${slices[*]}"

    cleanup_self_test
    echo "native_mig_isolation: self-test OK (minors=${m1},${m2})"
}

parse_minor() {
    awk -F':' '/^DeviceFileMinor:/ { gsub(/[[:space:]]/, "", $2); print $2; exit }' "$1"
}

discover_mig_slices() {
    local cap_root="${1:-/proc/driver/nvidia/capabilities}"
    [[ -d "${cap_root}" ]] || die "${cap_root} absent (NVIDIA driver not loaded)"

    local found=()
    local gi_access ci_access gi_minor ci_minor gpu_dir gi_dir ci_dir
    for gpu_dir in "${cap_root}"/gpu*; do
        [[ -d "${gpu_dir}/mig" ]] || continue
        for gi_dir in "${gpu_dir}"/mig/gi*; do
            gi_access="${gi_dir}/access"
            [[ -r "${gi_access}" ]] || continue
            gi_minor="$(parse_minor "${gi_access}")"
            [[ -n "${gi_minor}" ]] || continue
            # Pick the first readable CI per distinct GI so multi-CI GIs do not
            # collide with themselves when choosing two isolated GI/CI tenants.
            for ci_dir in "${gi_dir}"/ci*; do
                ci_access="${ci_dir}/access"
                [[ -r "${ci_access}" ]] || continue
                ci_minor="$(parse_minor "${ci_access}")"
                [[ -n "${ci_minor}" ]] || continue
                found+=("$(basename "${gpu_dir}"):$(basename "${gi_dir}"):$(basename "${ci_dir}"):${gi_minor}:${ci_minor}")
                break
            done
        done
    done

    if [[ "${#found[@]}" -lt 2 ]]; then
        die "need at least 2 MIG slices in distinct GIs on this host (found ${#found[@]}; enable MIG with nvidia-smi -mig 1 and create two instances)"
    fi
    printf '%s\n' "${found[0]}" "${found[1]}"
}

run_live() {
    echo "native_mig_isolation: probing live MIG slices on $(uname -s) $(uname -m)"
    mapfile -t slices < <(discover_mig_slices)
    echo "native_mig_isolation: tenant_a=${slices[0]}"
    echo "native_mig_isolation: tenant_b=${slices[1]}"

    local a_gi_minor a_ci_minor b_gi_minor b_ci_minor
    IFS=':' read -r _ _ _ a_gi_minor a_ci_minor <<< "${slices[0]}"
    IFS=':' read -r _ _ _ b_gi_minor b_ci_minor <<< "${slices[1]}"

    [[ "${a_gi_minor}" != "${b_gi_minor}" ]] || die "tenant GI cap minors collided (${a_gi_minor})"
    [[ "${a_ci_minor}" != "${b_ci_minor}" ]] || die "tenant CI cap minors collided (${a_ci_minor})"

    for minor in "${a_gi_minor}" "${a_ci_minor}" "${b_gi_minor}" "${b_ci_minor}"; do
        [[ -c "/dev/nvidia-caps/nvidia-cap${minor}" ]] || die "/dev/nvidia-caps/nvidia-cap${minor} missing"
    done

    echo "native_mig_isolation: running two-tenant MIG isolation suite from ${REPO_ROOT}"
    (
        cd "${REPO_ROOT}"
        RVISOR_REQUIRE_MIG=1 cargo test -p rvisor-warden-gpu --test mig_isolation -- --nocapture
    )
    echo "native_mig_isolation: PASS"
}

case "${1:-}" in
    --self-test)
        self_test
        ;;
    "")
        run_live
        ;;
    *)
        die "unknown argument: $1 (expected --self-test or no arguments)"
        ;;
esac
