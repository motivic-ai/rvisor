# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md`.

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issues #14, #474, #526, #537): 4 vCPUs Arm Neoverse-V1, 15–16 GiB, Ubuntu 24.04.5 LTS, Linux 7.0 (`7.0.0-1018-aws`), SVE at 256 bits, PAC, no container, no outer seccomp filter (`Seccomp: 0`), `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.

Last updated at `main` = `73a74ea9` (2026-11-30, about 08:30Z).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` passes in `rvisor-dev:arm64` (and in `Linux (arm64)` CI under `cargo-nextest` with `threads-required = 2`, #773).
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, #46, #307, #454): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures` with `hwcap::GUEST` / `hwcap2::GUEST` and `CpuFeatures::guest_view()` (#454), `ARM64_LAYOUT` (Rule H2), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder. Consumers wired on `main`: kernel `AT_HWCAP`/`AT_HWCAP2` + `/proc/cpuinfo` (#590), snapshot manifest `guest_cpu` compatibility + fail-closed arm64 PAC capture guard (#682), and worker arm64 CPU fingerprint (#569).
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358, #364, #571): raw-syscall `LinuxHost` with host vDSO clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME` via `extern "C"` `clock_gettime(2)` with raw-syscall fallback, #571, closes #479, >9.3x faster), `BackingRegistry` descriptor pinning, `PAGEMAP_SCAN` dirty pages with a batched `pread64` fallback, `MADV_NOHUGEPAGE`, `register_readonly_file`, `MapSource::Device` on ptrace (#364), and the arm64 `PTRACE_SYSEMU` backend.
- **K3, `SeccompTrapPlatform`** (#77, #322, #453, #485, #567, #607, #620):
  - **Concurrent vCPUs per address space (#322):** one stub thread per vCPU slot under separate MM/vCPU/no-clone seccomp filters, sealed stub code (`O_RDONLY` reopen for Linux < 6.13, #620, closes #597), read-only `MmReqPage` and `SlotRo`, kicks on signal 64, `USER_NOTIF` slow path for kernel-clobbered `x0` values. Default arm64 warden backend (#254); `RVISOR_PLATFORM=ptrace` selects the fallback.
  - **Cheaper `map` (#485):** 64-slot stub backing-fd cache plus a 1-byte `pwrite64` MM reply into an unmapped memfd. Native Neoverse-V1 (#526, recorded in #607): 4 KiB `map` p50 is **2.02 µs** (down from 5.08 µs pre-#485, different session) and the 4 KiB page-fault round trip is **5.73 µs** (down from 8.50 µs).
  - **Guest pointer-auth keys disabled (#453):** `PR_PAC_SET_ENABLED_KEYS` disables address keys in every stub so snapshots stay portable across host processes; `host_cpu_features()`, `guest_pac_keys_disabled()`, `tests/arm64_cpu_state.rs`, `benches/cpu_features.rs`, and `docs/designs/arm64-cpu-baseline.md`. Clean native A/B (#537, recorded in #607) confirms zero measurable cost outside spread.
  - **Parallel test isolation (#567):** `fd_shared()` / `fd_exclusive()` in `acceptance_systrap_arm64.rs` eliminates `/proc/self/fd` race failures (closes #544, #553).
- **Trap-cost split and syscall-site patching study (#450; native run #526 in #607):** `benches/trap_split.rs` and `docs/designs/k3-patching-arm64.md`. Decision holds on native Neoverse-V1: do not build arm64 syscall-site patching now (`SeccompTrapPlatform` is already 1.5x faster than `runsc --platform=systrap`, and SVE puts only a 16-byte header-only record in the `SIGSYS` frame with no SVE register payload).
- **K5, arm64 vDSO and `vvar` page** (#82): built and tested at platform level (`acceptance_k5_vdso`). Warden wiring is #297.
- **Gate G1, snapshot/restore, and M8 live handover on arm64** (#269, #467, #561, #671): `rvisor-warden` G1, cross-backend live snapshot/restore, and non-GPU M8 blue-green live warden handover (`m8_live_handover.rs`, RAM-backed snapshot/restore + `SCM_RIGHTS`) run on arm64 in CI.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `dirty_pages`, `cpu_features`, `runsc_scoreboard` (#214), and `device_map` (#503 x86-64; arm64 in #532). `rvisor-bench` also fixed `runsc` arm64 `.bss` loading (#645), unblocking the 3-column `cargo xtask bench runtime` run on the next native arm64 batch. Records live in `crates/rvisor-kernel-platform/BENCHMARKS.md`, Docker and native in separate sections.

### Where arm64 stands against `runsc` (native Neoverse-V1 VM, 5 runs, medians; #526 at `3644f3d9`, recorded in #607)

Platform layer (`runsc_scoreboard`, `runsc release-20261123.2`; rvisor column is a backend plus a 6-syscall runner):

| | native | `runsc` systrap | rvisor seccomp-trap | rvisor ptrace |
|---|---:|---:|---:|---:|
| `getpid`, ns | 218 | 3,780 | 2,487 | 27,268 |
| 16-byte `write`, ns | 262 | 4,479 | 2,845 | 32,894 |
| `mmap` + touch, µs per 4 KiB | 1.27 | 2.01 | 7.48 lazy, 1.65 eager | 41.23 lazy, 1.78 eager |

Whole warden (`cargo xtask bench runtime` at `3644f3d9`, `RVISOR_PLATFORM=systrap`, 5 runs; `runsc` failed with exit 128 on `rvisor_runtime_probe` before #645): start-up **4.83 ms** (native 0.25 ms); `getpid` **2.61 µs** (native 0.22 µs); **4 KiB anon page fault 2.08 µs/4KiB** (`2.05–2.13`; `mmap+fault` **2.16 µs/4KiB**; native 1.29 µs) — down from **12.87 µs/4KiB** pre-#485/#280 and right alongside `runsc --platform=systrap`'s 2.01 µs/4KiB in `runsc_scoreboard` (same machine); host PSS **6,191 KiB**; snapshot **2.25 ms** (stw 0.14 ms); restore **2.87 ms**.

---

## In flight

| What | Where | State | Left |
|---|---|---|---|
| Refresh `docs/swaths/platform-arm64.md` | **#642** (`arm64-handbook-update`) | queued in Trunk Merge Queue; both CI legs green | merge through Trunk, delete branch |
| arm64 `fork_cost` bench + eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep | **#578** (`arm64-fork-cost`) | queued in Trunk Merge Queue; reviewed and APPROVED; both CI legs green; `-22%` to `-23%` end-to-end `rvisor-warden systrap` fork cost | merge through Trunk, delete branch |
| `MapSource::Device` on arm64 `SeccompTrapPlatform` (part of #365) | **#532** (`arm64-systrap-device`) | ready for review; `origin/main` (including #503) merged; `fd_shared()` added; security-reviewed; 21/21 `acceptance_systrap_arm64` + 14/14 `device_mmio` pass in Docker; CI running | queue via `/trunk merge` once CI green |
| Cut per-`run` FP copy, locks, `Regs` bounces, and map contention on arm64 systrap | **#718** (draft, `arm64-run-hotpath`) | `origin/main` merged; local Docker check passed; 3-round Docker A/B shows −10.2% `SYS_getpid` p50 and −8.4% to −15.2% on 2–8 vCPU separate-space `systrap_smp` | independent review, mark ready, CI, `/trunk merge` |
| Pipeline slot-0 spawn with stub boot and initial maps (stacked on #578) | **#669** (draft, `arm64-pipeline-slot0`) | independent review **APPROVED**; 3-round Docker A/B cuts `fork_cost` further | once #578 merges: merge `origin/main`, fix 1-line `BENCHMARKS.md` net-line nit, verify, ready, CI, `/trunk merge` |
| Parallel stub boot and bootstrap `STUB_REPLY_FD` (stacked on #669) | **#696** (draft, `arm64-parallel-boot`) | both CI legs green at `fbcd7e3b`; 3-round Docker A/B cuts `fork_cost` further | independent review; once #669 merges: merge `origin/main`, verify, ready, CI, `/trunk merge` |
| Adaptive hand-off spin on arm64 (`systrap_wait`, issue #407 item 2; stacked on #515) | **#565** (draft, `arm64-adaptive-spin`) | independent review **APPROVED**; all review items fixed (`b3d21ee7`) | once #515 merges: merge `origin/main`, verify in Docker, ready, CI, `/trunk merge` (closes #407) |
| Guest vDSO wired into the warden, both architectures | **#297** (platform-x86 lead's) | `CONFLICTING` on `platform-x86` | once #297 merges: re-record arm64 `vdso_clock` bench on `main` (closes #443) and clean up `vdso-297-*` worktrees |
| Zero-spin lazy 1-stub pre-warmer experiment (issue #706) | local branch `arm64-lazy-prewarm` (`2b82071d`, stacked on #696) | 50 µs-spin prototype won wall time (-8% to -11%) but regressed CPU +43%; zero-spin handoff implemented | run 3-round interleaved `fork_cost` A/B in Docker; keep + test + PR only if CPU regression disappears, else discard and report on #706 |

---

## Next steps, in order

### Phase 2A — Drain the M7 arm64 performance & GPU-parity wave

1. **Drain Trunk queue and land the in-flight M7/GPU wave (#642, #578, #532, #718, #669, #696, #565).**
   - **Done when:** all seven PRs are merged on `main`, their `main` CI runs are green, branches/worktrees are deleted, and #407 is closed.
2. **arm64 `PtracePlatform` `SIGBUS` -> `Exit::Signal` parity (unblocked by #503).**
   - **Goal:** Change `crates/rvisor-kernel-platform/src/ptrace/arm64.rs` so host `SIGBUS` maps to `Exit::Signal(SignalInfo { signo: SIGBUS, code, addr })` like x86-64 `ptrace` and both systrap backends, and remove the `cfg!(target_arch = "aarch64")` workaround in `tests/device_mmio.rs` and `crates/rvisor-kernel-platform/AGENTS.md`.
   - **Done when:** `cargo test -p rvisor-kernel-platform --test device_mmio --test acceptance_r3` and `cargo xtask check` pass in `rvisor-dev:arm64` and CI with uniform `Exit::Signal` across all four non-KVM backends.
3. **Settle #706 (`arm64-lazy-prewarm`) via 3-round interleaved `fork_cost` A/B.**
   - **Goal:** Measure `2b82071d` (zero-spin spare stub promoted to `config.spin_ns` on handoff) against `#696` (`fbcd7e3b`) in Docker on `fork_cost`.
   - **Done when:** either the zero-spin pre-warmer keeps the wall-time win without the +43% CPU regression and lands with single-space zero-overhead, idle-eviction, and teardown tests + `BENCHMARKS.md` record, OR it is discarded with exact measured numbers posted on #706.
4. **Re-record arm64 `vdso_clock` after #297 merges (closes #443).**
   - **Done when:** `BENCHMARKS.md` has a clean arm64 `vdso_clock` record at or after #297's merge commit, #443 is closed, and stale `vdso-297-*` worktrees are removed.
5. **One batched native Neoverse-V1 run (`[to:orchestrator]`) after #565, #578, #669, #696, and #718 land.**
   - **Goal:** Measure the combined M7 wave on real arm64 silicon in a single orchestrator job: `systrap_wait` (adaptive spin), `fork_cost`, `trap_cost`, `systrap_smp`, `trap_split`, and the **first full 3-column `cargo xtask bench runtime`** (`native | runsc | rvisor`, now unblocked on arm64 by #645).
   - **Done when:** raw outputs and before/after tables are committed to `crates/rvisor-kernel-platform/BENCHMARKS.md` and `docs/swaths/platform-arm64.md` is refreshed.

### Phase 2B — Cross-swath seams for M5 (C10), M7 (K7), M8/M10 (U3 + GPU), and M11 (L3/L6)

6. **M5 (C10 `rvisor-infra-ami`) arm64 offline Machine Registry profiler seam** *(size: small; coordinates with `control`)*
   - **Goal:** Provide a fast, deterministic arm64 hardware-fact + capability summary (using `host_cpu_features()`, `CpuFeatures::guest_view()`, `guest_pac_keys_disabled()`, `CNTFRQ_EL0`, page size, and `DCZID_EL0`/`CTR_EL0` geometry) plus a single-command offline `cpu_perf` baseline hook so `rvisor-infra-ami` populates arm64 `MachineProfile` entries offline and `rvisor-worker` verifies host facts at `Hello` without boot-time benchmarking.
   - **Crates / files:** `crates/rvisor-kernel-platform/src/cpu.rs`, `crates/rvisor-kernel-platform/benches/cpu_features.rs` (plus `[contract]` if a shared struct in `rvisor-kernel-arch` is needed).
   - **Done when:** `rvisor-infra-ami` can query arm64 hardware/feature facts directly from `rvisor-kernel-platform` with zero external deps and unit/contract tests pass on Linux arm64 and x86-64.
7. **M7 (K7) 6-workload 3-column microbenchmark suite on arm64** *(size: medium; coordinates with `platform-x86` and `devex`)*
   - **Goal:** Ensure the K7 6-workload microbenchmark suite (`k7_microbench` / `rvisor-bench`) builds and runs cleanly on arm64 Linux (`native | runsc --platform=systrap | rvisor`), and include it in a native Neoverse-V1 run.
   - **Done when:** one command runs all 6 workloads on arm64 Linux and native Neoverse-V1 3-column results are recorded in `BENCHMARKS.md`.
8. **M8 (U3) / M10 (D12a/D12b) live stub descriptor handover on arm64 `SeccompTrapPlatform`** *(size: large; coordinates with `kernel`, `gpu`, `platform-x86`)*
   - **Goal:** Non-GPU sandboxes already upgrade across blue/green wardens via RAM-backed snapshot/restore (#671). For live GPU sandboxes (CUDA + UVM on arm64 GPU hosts such as Grace-Hopper/Grace-Blackwell) where live device VMAs cannot be rebuilt in a fresh stub, implement live `SeccompTrapPlatform` stub handover: serialize/transfer stub `pidfd`, `parent_sock`, `ro_fd`, `shm_fd`, `mm_reply`, `notif_fd`, slot metadata, and `BackingRegistry` fds (including registered device descriptors) over `SCM_RIGHTS` with atomic commit/abort and rollback on standby crash.
   - **Crates / files:** `crates/rvisor-kernel-core` (`[contract]` handover trait aligned with `platform-x86` and `kernel`), `crates/rvisor-kernel-platform/src/{host/linux.rs,systrap/arm64.rs}`, and a live arm64 stub-handover acceptance test (including live `MapSource::Device` VMA continuity across warden handoff + pre-commit rollback).
   - **Done when:** an acceptance test hands a live arm64 `SeccompTrapPlatform` space with an active `MapSource::Device` mapping between two platform instances over `UnixStream`/`SCM_RIGHTS` with zero guest exit, zero dropped syscalls, intact device mapping, clean rollback on pre-commit abort, and zero fd/process leaks.
9. **M11 (L3/L6) cross-host arm64 live migration hardening** *(size: medium; coordinates with `kernel` and `control`)*
   - **Goal:** Complete the platform half of cross-host arm64 live migration: validate `DCZID_EL0`/`CTR_EL0` cache-line geometry & `guest_view()` restore compatibility across heterogeneous arm64 CPUs, wire vDSO monotonic-clock offset preservation across restore/migration (after #297), and re-measure `UFFD_FEATURE_WP_ASYNC` re-protect cost on bare-metal arm64 when available.
   - **Crates / files:** `crates/rvisor-kernel-arch/src/arm64.rs` (`[contract]`), `crates/rvisor-kernel-platform/src/{cpu.rs,vdso/arm64.rs,host/linux.rs}`, `tests/arm64_cpu_state.rs`.
   - **Done when:** heterogeneous feature/geometry mismatch fails closed before resume, vDSO clocks remain strictly monotonic across live restore/migration on arm64, and `cargo xtask test rvisor-kernel-platform` passes in CI.
10. **K1, then K2: arm64 KVM (`src/kvm/arm64.rs`)** *(size: large; hardware-blocked)*
    - **Goal:** Implement arm64 `KvmPlatform` (K1 host-warden KVM, then evaluate K2) enforcing exact `ARM64_LAYOUT` (Rule H2) so sandboxes can live-migrate between KVM and `SeccompTrapPlatform` arm64 workers.
    - **Blocked on:** bare-metal arm64 or nested-virt arm64 `/dev/kvm` (#14, #229). Nothing is built; `src/kvm/` has no arm64 module.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **Adaptive hand-off spin on arm64 seccomp-trap** (#565, stacked on #515): `SeccompTrapConfig::adaptive_spin_ns(50_000)` with stub-RO `mm_spin_hint` / `spin_hint`. Docker `systrap_wait`: 1 CPU tight 102.1 → 2.1 µs, fault 206.3 → 8.0 µs; 2 CPU fault 90.2 → 5.3 µs median across 5 runs (one 58.1 µs outlier); free-CPU `tight`/`mm`/`split`/`fault` stay at 0.9 / 2.6 µs. Confirmed needed by native `systrap_smp` (#526/#607): fixed 50 µs spin wins 4x at 1–2 vCPUs on 4 cores but collapses at 4–8 vCPUs (60.8 µs vs 23.9 µs pure futex). Probe-hint variant measured and discarded for x86-64 parity and simplicity.
2. **One stub thread per vCPU + 64-slot fd cache + 1-byte `pwrite64` MM reply** (#322, #485; native record #526/#607): native 4 KiB `map` p50 is 2.02 µs (down from 5.08 µs), fault round trip 5.73 µs (down from 8.50 µs), and warden 4 KiB anon page fault is **2.08 µs/4KiB** (down from 12.87 µs, matching `runsc --platform=systrap`'s 2.01 µs). `MapSource::Device` descriptors are passed per map and never cached (#532: +1.3 µs on rare device maps vs keeping unregistered device fds out of the stub).
3. **Do not build arm64 syscall-site patching now** (#450, native confirmation #526/#607, `docs/designs/k3-patching-arm64.md`): on native Neoverse-V1, `SIGSYS` + `rt_sigreturn` is 67.7% of `F1` (`1,702.8` of `2,513.8 ns`), SVE puts only a 16-byte header-only record (no register payload) in the `SIGSYS` frame, and `SeccompTrapPlatform` is already 1.5x faster than `runsc --platform=systrap` (`2,487` vs `3,780 ns`).
4. **arm64 guest CPU baseline and PAC keys off** (#453, #454, #518, #537/#607, `docs/designs/arm64-cpu-baseline.md`): advertise only stateless ISA features (`hwcap::GUEST`/`hwcap2::GUEST`: CRC32 56x, SHA-256 7.9x on Neoverse-V1), never SVE/PAC/BTI/MTE/`HWCAP_CPUID`; disable guest PAC address keys in every stub for snapshot portability. Clean native A/B (#537/#607) shows overlapping 5-round ranges on every row (syscall 2.42 vs 2.47 µs, fault 5.65 vs 5.60 µs, map 2.03 vs 2.08 µs), settling that no per-thread variant is needed.
5. **Host vDSO clock reads in `LinuxHost`** (#571, #479): `extern "C"` `clock_gettime(2)` with raw-syscall error fallback beats raw `SYS_clock_gettime` by >9.3x across `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, and `CLOCK_REALTIME` (16.0–16.2 vs 149–154 ns in Docker) with zero new dependencies and exact kernel epochs.
6. **Eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (#578), pipelined slot-0 spawn (#669), and parallel stub boot (#696) for arm64 `fork_cost`:** #578 cuts end-to-end `rvisor-warden systrap` `fork+exit+wait` by 22–23% (895 → 700 µs at 0 dirty, 998 → 768 µs at 1024 dirty, 3 interleaved rounds, non-overlapping spreads); #669 and #696 stack further reductions on top. A two-thread keeper+reaper variant was measured and discarded (slower due to kernel lock contention).
7. **arm64 `SeccompTrapPlatform::run` hot-path cut (#718):** eliminates unconditional 528-byte `FpState` copy, per-run lock round trips (`kick_mu`/`notif_mu`), `Regs` stack bounces, and `RwLock<HashMap>` contention on `spaces`/`vcpus` (−10.2% `SYS_getpid` p50, −8.4% to −15.2% on 2–8 vCPU separate-space `systrap_smp`, and −4.3% to −11.1% on 2–4 vCPU same-space in 3-round Docker A/B).
8. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3").
9. **`LinuxHost::dirty_pages` uses non-destructive `PAGEMAP_SCAN`** for anonymous and memfd regions and `pread64` for private file mappings (native Neoverse-V1).
10. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes for now** (native VM re-protect cost 16–17 µs/page vs ~0.27 µs on x86-64).
11. **vDSO page layout:** one 64-byte `vvar` record, guard page between trampoline and `vvar` (Docker: 22.5 ns vs 19.0 ns host vDSO).
12. **Installing a range beats one fault per page on every backend** (native: 1.65 vs 7.48 µs/page on seccomp-trap; policy handed to kernel in #326).

### Open

1. **Adaptive spin on native arm64** (`wblock` regression and 1-CPU `fault` gap on real futex wake-up latency; verify in the batched native run after #565 lands).
2. **Full 3-column arm64 `cargo xtask bench runtime`:** unblocked by #645; measure in the batched native run after the M7 wave lands.
3. **Zero-spin lazy 1-stub pre-warmer (#706):** pending 3-round interleaved `fork_cost` A/B on `arm64-lazy-prewarm`.
4. **`PtracePlatform` is ~1.3x behind `runsc --platform=ptrace` on `getpid`** (low priority fallback).
5. **Cause of arm64 `WP_ASYNC` re-arm cost & KVM on arm64 (K1/K2):** blocked on bare-metal / nested-virt arm64 hardware (#14, #229).
6. **`USER_NOTIF` under an outer container filter:** outer `SECCOMP_RET_ERRNO` pre-empts the slow path for a narrow set of `x0` values; workers on plain VMs are unaffected.

---

## Traps

- **Trunk Merge Queue on `main` (#734):** queue reviewed, green swath PRs by commenting `/trunk merge` (`gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"`). Do NOT use `gh pr merge` or GitHub `merge-async`. Never use `[skip ci]`.
- **Backticks inside a double-quoted shell string** run as commands. Bodies go through `--body-file` or a quoted heredoc.
- **Everything that can wait gets a `timeout`**: `docker run`, a guest run, `gh pr checks --watch`.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after merging `main`.
- **Every test in `acceptance_systrap_arm64.rs` must acquire `fd_shared()`** (or `fd_exclusive()` for process-wide fd counting; #567) so parallel tests never perturb `/proc/self/fd` leak assertions.
- **A constant number of counter ticks is not a time.** Scale by `CNTFRQ_EL0` (#386).
- **THP `always` in the development VM:** `LinuxHost` advises `MADV_NOHUGEPAGE`; native bench rows still benefit from THP, so record THP state.
- **The Docker VM has 7.7 GiB.** Never run concurrent cargo builds in Docker (exit 137 = OOM).
- **The arm64 kernel's signal path truncates `x0`** when low 32 bits are -514 or -516: both backends carry a fix (`NT_ARM_SYSTEM_CALL = -1`; trap tag + `USER_NOTIF`). Do not simplify either away.
- **Stacked seccomp filters take the minimum action:** `TRAP < ERRNO < USER_NOTIF`.
- **Kick signal:** use 64 with `SA_RESTART` and drain with `rt_sigtimedwait`.
- **glibc's `rseq` registration is inherited across `clone`:** spawn stubs from a raw-cloned thread with no TLS.
- **With guest threads running in parallel, no reply the warden waits on may live in memory the guest can write** (#370, #322). A `run()` return does not prove the guest stopped (#417).
- **Review findings that keep coming back:** references formed over shared pages (use raw pointers and volatile access); sealing a memfd ever mapped writable; keying watchers by raw fd numbers; tagged PCs in BPF checks; `options(nomem)` on counter reads; label collisions between `global_asm!` blocks.

---

## Asked of others, and owed

- **kernel:** #457 wired on `main` (`#590`, `#682`); M8 non-GPU handover on `main` (`#671`). Next shared seam: `[contract]` live stub descriptor handover trait for M8/M10 GPU sandboxes (step 8) and vDSO restore clock-offset refresh after #297 (step 9).
- **platform-x86:** land #515 (unblocks #565 / #407) and #297 (unblocks #443); align on `[contract]` live stub handover trait for M8/M10 (step 8) and K7 arm64 enablement (step 7).
- **gpu:** arm64 systrap `MapSource::Device` is in **#532** (ready for CI/Trunk); align on M8/M10 live stub/device-VMA handover seam (step 8).
- **control:** align on `rvisor-infra-ami` arm64 offline Machine Registry profiler seam (step 6).
- **orchestrator:** one batched native Neoverse-V1 run to be requested once #565, #578, #669, #696, and #718 land (step 5); bare-metal / nested-virt arm64 KVM remains unavailable (#14, #229).
