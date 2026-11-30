# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md`.

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issues #14, #474, #526, #537): 4 vCPUs Arm Neoverse-V1, 15–16 GiB, Ubuntu 24.04.5 LTS, Linux 7.0 (`7.0.0-1018-aws`), SVE at 256 bits, PAC, no container, no outer seccomp filter (`Seccomp: 0`), `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.

Last updated at `main` = `745b93f3` (2026-11-30, about 13:55Z).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` passes in `rvisor-dev:arm64` (and in `Linux (arm64)` CI under `cargo-nextest` with `threads-required = 2`, #773).
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, #46, #307, #454): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures` with `hwcap::GUEST` / `hwcap2::GUEST`, `CpuFeatures::guest_view()`, and `is_superset_of` checking exact non-zero `dczid_el0`/`ctr_el0` geometry (#454), `ARM64_LAYOUT` (Rule H2), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder. Consumers wired on `main`: kernel `AT_HWCAP`/`AT_HWCAP2` + `/proc/cpuinfo` (#590), snapshot manifest `guest_cpu` compatibility + fail-closed arm64 PAC capture guard (#682; warden wiring tracked in #960), and worker arm64 CPU fingerprint (#569).
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358, #364, #571, #937, #987): raw-syscall `LinuxHost` with host vDSO clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME` via `extern "C"` `clock_gettime(2)` with raw-syscall fallback, #571 `f354f6dd`, closes #479, >9.3× faster), `BackingRegistry` descriptor pinning, `PAGEMAP_SCAN` dirty pages with batched `pread64` fallback, `MADV_NOHUGEPAGE`, `register_readonly_file`, `MapSource::Device` on ptrace (#364), uniform `SIGBUS -> Exit::Signal` (#937 `78795309`, #975) and `SIGSEGV` `SEGV_MAPERR|SEGV_ACCERR`-only `Exit::Fault` (#987 `83cf467f`), and the arm64 `PTRACE_SYSEMU` backend (immune to #936's `exit_ptrace` deadlock via dedicated `CtrlHandle`/`ExecRunner` threads).
- **K3, `SeccompTrapPlatform`** (#77, #322, #453, #485, #532, #567, #578, #607, #620, #669, #696, #718):
  - **Concurrent vCPUs per address space (#322):** one stub thread per vCPU slot under separate MM/vCPU/no-clone seccomp filters, sealed stub code (`O_RDONLY` reopen for Linux < 6.13, #620, closes #597), read-only `MmReqPage` and `SlotRo`, kicks on signal 64, `USER_NOTIF` slow path for kernel-clobbered `x0` values. Default arm64 warden backend (#254); `RVISOR_PLATFORM=ptrace` selects the fallback.
  - **Cheaper `map` (#485) + `MapSource::Device` (#532 `a019e0f1`):** 64-slot stub backing-fd cache plus a 1-byte `pwrite64` MM reply into an unmapped memfd; `MapSource::Device` passes descriptors per map and never caches them (`caps().device_mapping == true`). Native Neoverse-V1 (#526, recorded in #607): 4 KiB `map` p50 is **2.02 µs** (down from 5.08 µs pre-#485) and the 4 KiB page-fault round trip is **5.73 µs** (down from 8.50 µs).
  - **M7 fork & run hot-path wave (#578 `b6310933`, #669 `b420926a`, #696 `d84c7963`, #718 `51e7ec9b`):** eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (−22–23% end-to-end `fork+exit+wait`), pipelined slot-0 spawn (−14.6–16.0% further wall time, −8.2–9.2% CPU/fork), parallel Thread 0 / Thread 1 boot + bootstrap `STUB_REPLY_FD` (`new_address_space` 513.7 → 360.0 µs), and per-`run` hot-path trim eliminating unconditional 528-byte `FpState` copies, per-run locks, `Regs` bounces, and `RwLock<HashMap>` contention (−10.2% `SYS_getpid` p50 in 5-round Docker A/B, −8.4–15.2% on 2–8 vCPU separate-space `systrap_smp` in 3-round Docker A/B).
  - **Guest pointer-auth keys disabled (#453) & offline Machine Registry facts (#944 `54f3fd0a`):** `PR_PAC_SET_ENABLED_KEYS` disables address keys in every stub; `host_cpu_features()`, `guest_pac_keys_disabled()`, `arm64_host_info()`, and `arm64_ami_cpu_caps_mask()` expose deterministic hardware/feature facts for `rvisor-infra-ami` and `rvisor-worker` `Hello` (#976). Clean native A/B (#537, recorded in #607) confirms zero measurable cost from disabling PAC keys.
  - **Parallel test isolation (#567):** `fd_shared()` / `fd_exclusive()` in `acceptance_systrap_arm64.rs` eliminates `/proc/self/fd` race failures (closes #544, #553).
- **Trap-cost split and syscall-site patching study (#450; native run #526 in #607):** `benches/trap_split.rs` and `docs/designs/k3-patching-arm64.md`. Decision holds on native Neoverse-V1: do not build arm64 syscall-site patching now (`SeccompTrapPlatform` is already 1.5× faster than `runsc --platform=systrap`, and SVE puts only a 16-byte header-only record in the `SIGSYS` frame with no SVE register payload).
- **K5, arm64 vDSO and `vvar` page** (#82): built and tested at platform level (`acceptance_k5_vdso`, including `VvarUpdater::{freeze_for_snapshot, from_restored_raw}` cross-host 24 MHz → 1 GHz monotonic restore tests). Warden wiring is #297.
- **Gate G1, snapshot/restore, and M8 live handover on arm64** (#269, #467, #561, #671): `rvisor-warden` G1, cross-backend live snapshot/restore, and non-GPU M8 blue-green live warden handover (`m8_live_handover.rs`, RAM-backed snapshot/restore + `SCM_RIGHTS`) run on arm64 in CI.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `dirty_pages`, `cpu_features`, `runsc_scoreboard` (#214), `device_map` (#503 / #532), `fork_cost` (#578). `rvisor-bench` also fixed `runsc` arm64 `.bss` loading (#645), unblocking full 3-column `cargo xtask bench runtime` and `workloads` on arm64 (both dry-run verified in Docker at `a1dd6cb4`: 9/9 `runtime` rows and 6/7 non-pty `workloads` rows). Records live in `crates/rvisor-kernel-platform/BENCHMARKS.md`, Docker and native in separate sections.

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
| Adaptive hand-off spin on arm64 (`systrap_wait`, closes #407) | **#565** (`arm64-adaptive-spin`) | reviewed (`APPROVE`), `MERGEABLE`, green PR CI (`46404585426`); blocked by repo-wide Blacksmith `x86_64` `-p ...` runner loss (#1023) | re-queue via `/trunk merge` once #1023 is resolved, verify `main` CI, delete branch/worktree |
| Live stub descriptor handover on arm64 `SeccompTrapPlatform` (M8/M10, part of #953) | **#1009** (draft, `arm64-live-stub-handover`, stacked on #565) | implemented, independently reviewed (`APPROVE`), polish committed (`c014a48d`), 5/5 `live_stub_handover_arm64` + 24/24 `acceptance_systrap_arm64` + 14/14 `device_mmio` + `xtask check` pass in Docker | once #565 merges: rebase onto `origin/main`, re-verify in Docker, mark ready, post signed review, green CI, `/trunk merge` |
| `live_handover` benchmark + `BENCHMARKS.md` record (lifeline idle CPU & handover cutover latency) | local branch `arm64-handover-bench` (`79d66595`, stacked on #1009) | 3-run Docker measurements complete: 1-vCPU cutover 60.4–145.8 µs, 4-vCPU 163.3–177.6 µs, abort+resume 29.7–47.6 µs; 1 s lifeline idle CPU 0.39–0.58% of 1 core per 100 idle sandboxes, 20 KiB stub PSS | once #1009 merges: rebase onto `origin/main`, open PR, review, CI, `/trunk merge`, update #953 |
| Guest vDSO wired into the warden, both architectures | **#297** (`platform-x86` lead's) | `CONFLICTING` in Trunk | once #297 merges: re-record arm64 `vdso_clock` bench on `main` (closes #443) and clean up `vdso-297-*` worktrees |

---

## Next steps, in order

### Phase 2A — Finish draining the M7 arm64 performance & GPU-parity wave

1. **Land #565 (`arm64-adaptive-spin`, closes #407) once #1023 unblocks Trunk `-p ...` CI.** *(6/7 of the original wave — #642, #578, #532, #718, #669, #696 — are already merged on `main` and cleaned up; #937/#987 completed Step 2; #706 lazy pre-warmer was measured, discarded, and reported on #706 completing Step 3.)*
   - **Done when:** #565 is merged on `main`, its `main` CI run is green, `arm64-adaptive-spin` worktree/branch is deleted, and #407 is closed.
2. **Re-record arm64 `vdso_clock` after #297 merges (closes #443).**
   - **Done when:** `BENCHMARKS.md` has a clean arm64 `vdso_clock` record at or after #297's merge commit, #443 is closed, and stale `vdso-297-*` worktrees are removed.
3. **One batched native Neoverse-V1 run (`[to:orchestrator]`) immediately after #565 lands (combines Phase 2A Step 5 + Phase 2B Step 7).**
   - **Goal:** Measure the combined M7 wave and first full 3-column arm64 scoreboards in one orchestrator VM session: `systrap_wait` (adaptive spin), `fork_cost` (#578 + #669 + #696), `trap_cost`, `systrap_smp`, `trap_split`, `cpu_features` (#944), `runsc_scoreboard`, `cargo xtask bench runtime` (`native | runsc | rvisor`, unblocked by #645), and `cargo xtask bench workloads --iters 5` (6/7 non-pty rows; row 7 pty awaits #694).
   - **Done when:** raw outputs and before/after tables are committed to `crates/rvisor-kernel-platform/BENCHMARKS.md` and `docs/swaths/platform-arm64.md` is refreshed.

### Phase 2B — Cross-swath seams for M5 (C10), M7 (K7), M8/M10 (U3 + GPU), and M11 (L3/L6)

4. *(Done)* **M5 (C10 `rvisor-infra-ami`) arm64 offline Machine Registry profiler seam:** landed in **#944** (`54f3fd0a`: `arm64_host_info()`, `arm64_ami_cpu_caps_mask()`, `cpu_features` bench header); handoff posted in #976 (`[to:control]`).
5. **M7 (K7) 3-column `runtime` + `workloads` scoreboards on arm64:** dry-run verified in Docker at `a1dd6cb4` (`runtime` 9/9 rows; `workloads` 6/7 non-pty rows); batched into the native Neoverse-V1 orchestrator request (Step 3 above).
6. **M8 (U3) / M10 (D12a/D12b) live stub descriptor handover on arm64 `SeccompTrapPlatform` (#1009, part of #953):**
   - **Goal:** Rebase #1009 onto post-#565 `origin/main`, re-verify in Docker, finalize review + green CI + `/trunk merge`, then follow immediately with `arm64-handover-bench` (`benches/live_handover.rs` + `BENCHMARKS.md`) and coordinate the shared `[contract]` trait once `kernel`, `platform-x86`, and `gpu` are ready on #953.
   - **Done when:** #1009 and `benches/live_handover.rs` are merged on `main` with green CI and recorded numbers.
7. **M11 (L3/L6) cross-host arm64 live migration hardening:**
   - **Status:** Platform half (`CpuFeatures::is_superset_of` exact `dczid_el0`/`ctr_el0` + `guest_view()`, `VvarUpdater::{freeze_for_snapshot, from_restored_raw}`, `k5_vvar_cross_host_snapshot_restore_prevents_clock_corruption`) is already on `main`; kernel capture/restore wiring requested in #960 (`[to:kernel]`). Remaining platform item: verify vDSO restore clock-offset refresh after #297 lands, and re-measure `UFFD_FEATURE_WP_ASYNC` re-protect cost on bare-metal arm64 when available.
8. **K1, then K2: arm64 KVM (`src/kvm/arm64.rs`)** *(size: large; hardware-blocked)*
   - **Goal:** Implement arm64 `KvmPlatform` (K1 host-warden KVM, then evaluate K2) enforcing exact `ARM64_LAYOUT` (Rule H2) so sandboxes can live-migrate between KVM and `SeccompTrapPlatform` arm64 workers.
   - **Blocked on:** bare-metal arm64 or nested-virt arm64 `/dev/kvm` (#14, #229). Nothing is built; `src/kvm/` has no arm64 module.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **Adaptive hand-off spin on arm64 seccomp-trap** (#565): `SeccompTrapConfig::adaptive_spin_ns(50_000)` with stub-RO `mm_spin_hint` / `spin_hint`. Docker `systrap_wait`: 1 CPU tight 102.1 → 2.1 µs, fault 206.3 → 8.0 µs; 2 CPU fault 90.2 → 5.3 µs median across 5 runs (one 58.1 µs outlier); free-CPU `tight`/`mm`/`split`/`fault` stay at 0.9 / 2.6 µs. Confirmed needed by native `systrap_smp` (#526/#607). Probe-hint variant measured and discarded for x86-64 parity and simplicity.
2. **One stub thread per vCPU + 64-slot fd cache + 1-byte `pwrite64` MM reply** (#322, #485, #532; native record #526/#607): native 4 KiB `map` p50 is 2.02 µs (down from 5.08 µs), fault round trip 5.73 µs (down from 8.50 µs), and warden 4 KiB anon page fault is **2.08 µs/4KiB** (down from 12.87 µs, matching `runsc --platform=systrap`'s 2.01 µs). `MapSource::Device` descriptors are passed per map and never cached (#532 `a019e0f1`).
3. **Do not build arm64 syscall-site patching now** (#450, native confirmation #526/#607, `docs/designs/k3-patching-arm64.md`): on native Neoverse-V1, `SIGSYS` + `rt_sigreturn` is 67.7% of `F1` (`1,702.8` of `2,513.8 ns`), SVE puts only a 16-byte header-only record in the `SIGSYS` frame, and `SeccompTrapPlatform` is already 1.5× faster than `runsc --platform=systrap` (`2,487` vs `3,780 ns`).
4. **arm64 guest CPU baseline and PAC keys off** (#453, #454, #518, #537/#607, #944, `docs/designs/arm64-cpu-baseline.md`): advertise only stateless ISA features (`hwcap::GUEST`/`hwcap2::GUEST`: CRC32 56×, SHA-256 7.9× on Neoverse-V1), never SVE/PAC/BTI/MTE/`HWCAP_CPUID`; disable guest PAC address keys in every stub for snapshot portability. Clean native A/B (#537/#607) shows overlapping 5-round ranges on every row.
5. **Host vDSO clock reads in `LinuxHost`** (#571 `f354f6dd`, #479): `extern "C"` `clock_gettime(2)` with raw-syscall error fallback beats raw `SYS_clock_gettime` by >9.3× across `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, and `CLOCK_REALTIME` (16.0–16.2 vs 149–154 ns in Docker) with zero new dependencies and exact kernel epochs.
6. **Eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (#578), pipelined slot-0 spawn (#669), and parallel stub boot (#696) for arm64 `fork_cost`; lazy 1-stub pre-warmer discarded (#706):** #578 cuts end-to-end `rvisor-warden systrap` `fork+exit+wait` by 22–23%; #669 and #696 stack further reductions with zero background threads. Both 50 µs-spin and zero-spin lazy 1-stub pre-warmer prototypes were measured in 3-round interleaved Docker A/Bs and discarded (+20–46% CPU/fork regression, slower `map x32` and `first run`, overlapping wall time at 1024/16 dirty pages; numbers posted on #706).
7. **arm64 `SeccompTrapPlatform::run` hot-path cut (#718 `51e7ec9b`):** eliminates unconditional 528-byte `FpState` copy, per-run lock round trips (`kick_mu`/`notif_mu`), `Regs` stack bounces, and `RwLock<HashMap>` contention on `spaces`/`vcpus` (−10.2% `SYS_getpid` p50 in 5-round Docker A/B, −8.4–15.2% on 2–8 vCPU separate-space `systrap_smp` in 3-round Docker A/B).
8. **Zero-thread MM-thread `FUTEX_WAIT` timeout + `recvfrom(MSG_PEEK|MSG_DONTWAIT)` transferable lifeline for live stub handover (#1009, #953; Docker record on `arm64-handover-bench`, pending native confirm):** zero spawn penalty (`396.9–423.2` vs `388.6–433.1 µs`), identical 20 KiB stub PSS, and `0.39–0.58%` of 1 core per 100 idle sandboxes at `lifeline = 1 s`; live handover cutover is `60.4–145.8 µs` (1 vCPU) / `163.3–177.6 µs` (4 vCPUs), abort+resume `29.7–47.6 µs`.
9. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3"), reports host `SIGBUS` as `Exit::Signal` (#937), and restricts `Exit::Fault` on `SIGSEGV` to `SEGV_MAPERR | SEGV_ACCERR` (#987).
10. **`LinuxHost::dirty_pages` uses non-destructive `PAGEMAP_SCAN`** for anonymous and memfd regions and `pread64` for private file mappings (native Neoverse-V1).
11. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes for now** (native VM re-protect cost 16–17 µs/page vs ~0.27 µs on x86-64).
12. **vDSO page layout:** one 64-byte `vvar` record, guard page between trampoline and `vvar` (Docker: 22.5 ns vs 19.0 ns host vDSO).
13. **Installing a range beats one fault per page on every backend** (native: 1.65 vs 7.48 µs/page on seccomp-trap; policy handed to kernel in #326).

### Open

1. **Adaptive spin on native arm64** (`wblock` regression and 1-CPU `fault` gap on real futex wake-up latency; verify in the batched native run after #565 lands).
2. **Full 3-column arm64 `cargo xtask bench runtime` and `workloads`:** unblocked by #645; measure in the batched native run after #565 lands.
3. **`PtracePlatform` is ~1.3× behind `runsc --platform=ptrace` on `getpid`** (low priority fallback).
4. **Cause of arm64 `WP_ASYNC` re-arm cost & KVM on arm64 (K1/K2):** blocked on bare-metal / nested-virt arm64 hardware (#14, #229).
5. **`USER_NOTIF` under an outer container filter:** outer `SECCOMP_RET_ERRNO` pre-empts the slow path for a narrow set of `x0` values; workers on plain VMs are unaffected.

---

## Traps

- **Trunk Merge Queue on `main` (#734):** queue reviewed, green swath PRs by commenting `/trunk merge` (`gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"`). Do NOT use `gh pr merge` or GitHub `merge-async`. Never use `[skip ci]`.
- **Backticks inside a double-quoted shell string** run as commands. Bodies go through `--body-file` or a quoted heredoc.
- **Everything that can wait gets a `timeout`**: `docker run`, a guest run, `gh pr checks --watch`.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after merging `main`.
- **Every test in `acceptance_systrap_arm64.rs` and `live_stub_handover_arm64.rs` must acquire `fd_shared()`** (or `fd_exclusive()` for process-wide fd counting; #567) so parallel tests never perturb `/proc/self/fd` leak assertions.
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

- **devex:** #1023 (Blacksmith `x86_64` Step 14 runner communication loss on `-p ...` runs vs 6/6 pass on `--workspace` — blocking #565, #623, #917, #911 in Trunk).
- **kernel:** #960 (wire `cpu_snapshot` helpers into `SnapshotEngine::capture` and `WardenRuntime::restore` for M11 arm64 cross-host restore); #953 (aligned on platform-first live stub handover in #1009, followed by shared `[contract]` trait and `MemoryManager::adopt_address_space`).
- **platform-x86:** #297 (unblocks #443 arm64 `vdso_clock` re-record and vDSO restore clock-offset check); #953 (aligned on optional arch-specific FDs when unifying into a shared `[contract]` handover trait).
- **gpu:** #975 (arm64 `PtracePlatform` `SIGBUS -> Exit::Signal` parity landed in #937 — GPU docs can drop the old caveat); #953 (`G1`–`G3` feedback on live stub/device-VMA handover).
- **control:** #976 (`arm64_host_info()` + `arm64_ami_cpu_caps_mask()` landed in #944 for `rvisor-infra-ami` / worker `Hello`).
- **orchestrator:** one batched native Neoverse-V1 run ready to file immediately after #565 lands (Phase 2A Step 5 + Phase 2B Step 7); bare-metal / nested-virt arm64 KVM remains unavailable (#14, #229).
