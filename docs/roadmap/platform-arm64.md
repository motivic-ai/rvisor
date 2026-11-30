# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md` (and `crates/rvisor-warden/BENCHMARKS.md` for `vdso_clock`).

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issues #14, #474, #526, #537, #1048): 4 vCPUs Arm Neoverse-V1 r1p1 (AWS `m7g.xlarge` 15 GiB in #526/#537; `c7g.xlarge` 8 GiB in #1048), Ubuntu 24.04.5 LTS, Linux 7.0 (`7.0.0-1018-aws`), SVE at 256 bits, PAC, no container, no outer seccomp filter (`Seccomp: 0`), `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.

Last updated at `main` = `5aa454cc` (2026-11-30, post-#1048).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` passes in `rvisor-dev:arm64` (and in `Linux (arm64)` CI under `cargo-nextest` with `threads-required = 2`, #773).
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, #46, #307, #454): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures` with `hwcap::GUEST` / `hwcap2::GUEST`, `CpuFeatures::guest_view()`, and `is_superset_of` checking exact non-zero `dczid_el0`/`ctr_el0` geometry (#454), `ARM64_LAYOUT` (Rule H2), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder. Consumers wired on `main`: kernel `AT_HWCAP`/`AT_HWCAP2` + `/proc/cpuinfo` (#590), snapshot manifest `guest_cpu` compatibility + fail-closed arm64 PAC capture guard (#682; warden wiring tracked in #960), and worker arm64 CPU fingerprint (#569; `arm64_host_info()` wiring in control #1053).
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358, #364, #571, #937, #987): raw-syscall `LinuxHost` with host vDSO clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME` via `extern "C"` `clock_gettime(2)` with raw-syscall fallback, #571 `f354f6dd`, closes #479; native Neoverse-V1 #1048: 32.0–32.2 ns vs 268.7–274.4 ns raw, **8.5× faster**), `BackingRegistry` descriptor pinning, `PAGEMAP_SCAN` dirty pages with batched `pread64` fallback, `MADV_NOHUGEPAGE`, `register_readonly_file`, `MapSource::Device` on ptrace (#364), uniform `SIGBUS -> Exit::Signal` (#937 `78795309`, #975) and `SIGSEGV` `SEGV_MAPERR|SEGV_ACCERR`-only `Exit::Fault` (#987 `83cf467f`), and the arm64 `PTRACE_SYSEMU` backend (immune to #936's `exit_ptrace` deadlock via dedicated `CtrlHandle`/`ExecRunner` threads).
- **K3, `SeccompTrapPlatform`** (#77, #322, #453, #485, #532, #565, #567, #578, #607, #620, #669, #696, #718):
  - **Concurrent vCPUs per address space (#322):** one stub thread per vCPU slot under separate MM/vCPU/no-clone seccomp filters, sealed stub code (`O_RDONLY` reopen for Linux < 6.13, #620, closes #597), read-only `MmReqPage` and `SlotRo`, kicks on signal 64, `USER_NOTIF` slow path for kernel-clobbered `x0` values. Default arm64 warden backend (#254); `RVISOR_PLATFORM=ptrace` selects the fallback.
  - **Cheaper `map` (#485) + `MapSource::Device` (#532 `a019e0f1`):** 64-slot stub backing-fd cache plus a 1-byte `pwrite64` MM reply into an unmapped memfd; `MapSource::Device` passes descriptors per map and never caches them (`caps().device_mapping == true`). Native Neoverse-V1 (#1048): 4 KiB `map` p50 **1.97 µs**, `protect` **1.44 µs**, `unmap` **1.88 µs**, 4 KiB page-fault round trip **5.45 µs**.
  - **M7 fork & run hot-path wave (#578, #669, #696, #718) + adaptive hand-off spin (#565 `3f9ceef4`, closes #407):** eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep, pipelined slot-0 spawn, parallel Thread 0 / Thread 1 boot + bootstrap `STUB_REPLY_FD`, per-`run` hot-path trim, and adaptive hand-off spin (`DEFAULT_SPIN_NS = 50_000` with stub-RO `mm_spin_hint` / `spin_hint`). Confirmed on native Neoverse-V1 (#1048): `new_address_space` **364.0 µs**, whole lifecycle **659.7 µs**, `SYS_getpid` p50 **2.35 µs**, `systrap_smp` 4-vCPU separate-spaces **~10× faster** (`50.6 → 4.91 µs/trap`, `0.625 Mtraps/s`) and 8-vCPU **~5× faster** (`60.8 → 12.2 µs/trap`, `0.491–0.527 Mtraps/s`).
  - **Guest pointer-auth keys disabled (#453) & offline Machine Registry facts (#944 `54f3fd0a`):** `PR_PAC_SET_ENABLED_KEYS` disables address keys in every stub; `host_cpu_features()`, `guest_pac_keys_disabled()`, `arm64_host_info()`, and `arm64_ami_cpu_caps_mask()` expose deterministic hardware/feature facts for `rvisor-infra-ami` and `rvisor-worker` `Hello` (#976, wired in control #1053). Verified on native Neoverse-V1 (#1048): `ami_cpu_caps_mask=0x3f00000000`, `pac_keys_disabled=true`, CRC32 56.5×, SHA-256 7.86×.
  - **Parallel test isolation (#567):** `fd_shared()` / `fd_exclusive()` in `acceptance_systrap_arm64.rs` eliminates `/proc/self/fd` race failures (closes #544, #553).
- **Trap-cost split and syscall-site patching study (#450; native runs #526, #1048):** `benches/trap_split.rs` and `docs/designs/k3-patching-arm64.md`. Decision holds on native Neoverse-V1 (#1048): do not build arm64 syscall-site patching now (`F1` is `2,326 ns`, `1.65×` faster than `runsc --platform=systrap`, and SVE puts only a 16-byte header-only record in the `SIGSYS` frame).
- **K5, arm64 vDSO wired into warden on `main` (#82, #297 `a6ec20b5`, #1051 `1817a7cb`, closes #443):** guests get the arm64 vDSO and `PooledVvar` by default; `GuestVdso::start` rebuilds a fresh destination-calibrated `vvar` page on restore. Native Neoverse-V1 (#1048): **31.60 ns/call** vs native Linux **31.43 ns/call** (+0.17 ns), **16.0× faster** than `runsc` (`506.47 ns/call`) and **90.8× faster** than trapping `svc #0` (`2,870 ns/call`).
- **Gate G1, snapshot/restore, and M8 live handover on arm64** (#269, #467, #561, #671): `rvisor-warden` G1, cross-backend live snapshot/restore, and non-GPU M8 blue-green live warden handover (`m8_live_handover.rs`) run on arm64 in CI.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `systrap_wait`, `dirty_pages`, `cpu_features`, `runsc_scoreboard`, `device_map`, `fork_cost`; plus `cargo bench -p rvisor-warden --bench vdso_clock` and `cargo xtask bench {runtime,workloads}`.

### Where arm64 stands against `runsc` (native Neoverse-V1 VM, 3 runs, medians; #1048 at `3f9ceef4`)

Whole warden (`cargo xtask bench runtime`, `RVISOR_PLATFORM=systrap`, `runsc release-20261123.2 --platform=systrap`) + `vdso_clock`:

| Metric | native | `runsc` systrap | rvisor (`SeccompTrapPlatform`) | rvisor vs `runsc` |
|---|---:|---:|---:|---|
| Start-up (p50) | 0.26 ms | 26.84 ms | **5.54 ms** | **4.8× faster** |
| `getpid` (raw / libc-shaped) | 216 / 215 ns | 3,522 / 3,573 ns | **2,426 / 2,446 ns** | **1.45× faster** |
| Page fault (4 KiB anon) | 1.29 µs | 1.96 µs | **2.04 µs** | parity |
| Memory per sandbox (host PSS) | 20 KiB | 43,170 KiB | **8,453 KiB** | **5.1× smaller** |
| Snapshot (1024 pages) | — | 16.30 ms | **8.22 ms** (stw 0.31 ms) | **2.0× faster** |
| Restore | — | 28.94 ms | **3.30 ms** (lazy) | **8.8× faster** |
| Loopback TCP 64 B RTT / 16 MiB bulk | 6.93 µs / 31.1 Gbps | 45.96 µs / 2.12 Gbps | **27.44 µs / 4.23 Gbps** | **1.67× / 2.0× faster** |
| Guest vDSO `clock_gettime` (`vdso_clock`) | 31.43 ns | 506.47 ns | **31.60 ns** | **16.0× faster** |

Platform layer (`runsc_scoreboard`, 6-syscall runner, same machine and session): `getpid` **2,323 ns** vs `runsc` 3,831 ns (**1.65× faster**); 16-byte `write` **2,720 ns** vs `runsc` 4,426 ns (**1.63× faster**); 4 KiB `mmap`+touch **7.01 µs** lazy / **1.77 µs** eager vs `runsc` 2.09 µs. Real workloads (`workloads --iters 5`): `busybox sh -c true` **8.18 ms** vs `runsc` 27.93 ms (**3.4× faster**); `file tree (3000 files)` **245.05 ms** vs `runsc` 331.86 ms (**1.35× faster**); Ubuntu-root rows (`145–179 ms`) and `process churn` (`756 ms`) reflect kernel/VFS rootfs & fork/exec costs.

---

## In flight

| What | Where | State | Left |
|---|---|---|---|
| Live stub descriptor handover on arm64 `SeccompTrapPlatform` (M8/M10, part of #953) | **#1009** (`arm64-live-stub-handover`, ready) | independently reviewed (`APPROVE` at `20f39a92`), `MERGEABLE`, 5/5 `live_stub_handover_arm64` + 24/24 `acceptance_systrap_arm64` + 14/14 `device_mmio` + `xtask check` pass in Docker; PR CI blocked on repo-wide Step 14 runner drop **#1054** | rebase onto post-#1054 `origin/main`, green CI on both legs, `/trunk merge`, clean up worktree/branch |
| `live_handover` benchmark + `BENCHMARKS.md` record (lifeline idle CPU & handover cutover latency) | local branch `arm64-handover-bench` (`b272f669`, stacked on #1009) | 3-run Docker measurements complete: 1-vCPU cutover 60.4–145.8 µs, 4-vCPU 163.3–177.6 µs, abort+resume 29.7–47.6 µs; 1 s lifeline idle CPU 0.39–0.58% of 1 core per 100 idle sandboxes, 20 KiB stub PSS | once #1009 merges: rebase onto `origin/main`, open PR, review, green CI, `/trunk merge`, update #953 |
| Arm64 `SeccompTrapPlatform` fault parity (`SEGV_MAPERR\|SEGV_ACCERR` + `ESR_ELx_CM` read aborts) | **#1030** (draft, `arm64-systrap-fault-parity`) | independently reviewed (`APPROVE` at `9cacc21a`), 25/25 `acceptance_systrap_arm64` + `xtask check` pass in Docker; PR CI blocked on **#1054** | rebase onto post-#1054 `origin/main`, `gh pr ready 1030`, green CI, `/trunk merge`, clean up worktree/branch |

---

## Next steps, in order

### Phase 2A — M7 arm64 performance & GPU-parity wave *(COMPLETE)*

1. *(Done)* **Land #565 (`arm64-adaptive-spin`, closes #407):** merged at `3f9ceef4`; #407 closed; `main` CI verified clean for `rvisor-kernel-platform`/`rvisor-kernel-arch`; worktree/branches deleted.
2. *(Done)* **Re-record arm64 `vdso_clock` post-#297 (closes #443):** #297 merged at `a6ec20b5`; Docker 3-run record landed in #1051 (`1817a7cb`, closes #443); native 3-column Neoverse-V1 record landed from #1048 (`31.60 ns/call` vs native `31.43 ns/call`, `16.0×` faster than `runsc`).
3. *(Done)* **Batched native Neoverse-V1 run (#1048 at `3f9ceef4`, Phase 2A Step 5 + Phase 2B Step 7):** completed all 6 blocks (`systrap_wait`, `fork_cost`, `trap_cost`, `systrap_smp`, `trap_split`, `cpu_features`, `runsc_scoreboard`, `vdso_clock`, 3-column `runtime`, 3-column `workloads`), recorded verbatim in `BENCHMARKS.md`.

### Phase 2B — Cross-swath seams for M5 (C10), M7 (K7), M8/M10 (U3 + GPU), and M11 (L3/L6)

4. *(Done)* **M5 (C10 `rvisor-infra-ami`) arm64 offline Machine Registry profiler seam:** landed in **#944** (`54f3fd0a`), verified on native Neoverse-V1 (#1048), wired into `rvisor-worker` in control #1053 (#976).
5. *(Done)* **M7 (K7) 3-column `runtime` + `workloads` scoreboards on arm64:** completed on native Neoverse-V1 (#1048).
6. **M8 (U3) / M10 (D12a/D12b) live stub descriptor handover (#1009 + `arm64-handover-bench`, part of #953) & fault parity (#1030):**
   - **Goal:** As soon as #1054 fixes Step 14 CI, land #1009, then `arm64-handover-bench`, then #1030. Coordinate the shared `[contract]` handover trait in `rvisor-kernel-core` once `platform-x86` and `kernel` are ready on #953, and add `live_handover` to the next native arm64 hardware run once GPU/warden end-to-end handover is wired.
   - **Done when:** #1009, `arm64-handover-bench`, and #1030 are merged on `main` with green CI and clean worktrees.
7. **M11 (L3/L6) cross-host arm64 live migration hardening:**
   - **Status:** Platform half (`CpuFeatures::is_superset_of` exact `dczid_el0`/`ctr_el0` + `guest_view()`, `VvarUpdater::{freeze_for_snapshot, from_restored_raw}`, `k5_vvar_cross_host_snapshot_restore_prevents_clock_corruption`) is on `main`; post-#297 audit confirmed `GuestVdso::start` rebuilds a fresh destination-calibrated `vvar` page on restore; kernel capture/restore wiring requested in #960 (`[to:kernel]`). Remaining item: re-measure `UFFD_FEATURE_WP_ASYNC` re-protect cost on bare-metal arm64 when available.
8. **K1, then K2: arm64 KVM (`src/kvm/arm64.rs`)** *(size: large; hardware-blocked)*
   - **Goal:** Implement arm64 `KvmPlatform` (K1 host-warden KVM, then evaluate K2) enforcing exact `ARM64_LAYOUT` (Rule H2) so sandboxes can live-migrate between KVM and `SeccompTrapPlatform` arm64 workers.
   - **Blocked on:** bare-metal arm64 or nested-virt arm64 `/dev/kvm` (#14, #229). Nothing is built; `src/kvm/` has no arm64 module.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **Adaptive hand-off spin on arm64 seccomp-trap (`DEFAULT_SPIN_NS = 50_000`)** (#565, native confirmation #1048): eliminates oversubscription collapse while keeping fast-path latency. Native Neoverse-V1 `systrap_wait`: 1-CPU `tight` `108.0 → 10.4 µs`, `fault` `233.7 → 36.3 µs`, `burn` `291.6 → 41.5 µs`, `pack` `235.2 → 38.0 µs`; 4-CPU `burn` `30.5 µs` (vs `150.9 µs` `runsc`), `pack` `26.5 µs` (vs `183.9 µs` fixed / `54.5 µs` `runsc`), `wblock` `2.49 µs` (no regression). Native `systrap_smp`: 4-vCPU separate-spaces ~10× faster (`50.6 → 4.91 µs/trap`, `0.625 Mtraps/s`), 8-vCPU ~5× faster (`60.8 → 12.2 µs/trap`, `0.491–0.527 Mtraps/s`, beating `spin_ns=0` by 1.7–2.0×). Keep 50 µs cap over 5/10/20 µs (`adapt 5us` regresses 4-CPU `idle fault` 2.2× and hits 2 ms `burn` outliers).
2. **One stub thread per vCPU + 64-slot fd cache + 1-byte `pwrite64` MM reply** (#322, #485, #532; native records #526, #1048): native 4 KiB `map` p50 **1.97 µs**, fault round trip **5.45 µs**, warden 4 KiB anon page fault **2.04 µs/4KiB** (matching `runsc` `1.96 µs`). `MapSource::Device` descriptors are passed per map and never cached (#532 `a019e0f1`).
3. **Do not build arm64 syscall-site patching now** (#450, native confirmations #526 & #1048, `docs/designs/k3-patching-arm64.md`): on native Neoverse-V1 (#1048), `SIGSYS` + `rt_sigreturn` is `1,703 ns` of `2,326 ns` `F1`, SVE puts only a 16-byte header-only record in the `SIGSYS` frame, and `SeccompTrapPlatform` is already `1.45–1.65×` faster than `runsc --platform=systrap`.
4. **arm64 guest CPU baseline and PAC keys off** (#453, #454, #518, #537/#607, #944, #1048, `docs/designs/arm64-cpu-baseline.md`): advertise only stateless ISA features (`hwcap::GUEST`/`hwcap2::GUEST`: CRC32 56.5×, SHA-256 7.86× on Neoverse-V1), never SVE/PAC/BTI/MTE/`HWCAP_CPUID`; disable guest PAC address keys in every stub for snapshot portability (zero measurable cost in #537 A/B).
5. **Host vDSO clock reads in `LinuxHost`** (#571 `f354f6dd`, #479, native #1048): `extern "C"` `clock_gettime(2)` with raw-syscall fallback beats raw `SYS_clock_gettime` by **8.5×** on native Neoverse-V1 (`32.0–32.2` vs `268.7–274.4 ns`) and >9.3× in Docker.
6. **Eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (#578), pipelined slot-0 spawn (#669), and parallel stub boot (#696) for arm64 `fork_cost`; lazy 1-stub pre-warmer discarded (#706):** native Neoverse-V1 (#1048) `new_address_space` is `364.0 µs`, whole platform lifecycle `659.7 µs`, and at 1024 dirty pages `rvisor-warden systrap` (`1,823 µs` wall, `2,700 µs` CPU) matches `runsc` wall time (`1,606–1,842 µs`) at lower CPU (`2,900–3,867 µs`). Both lazy 1-stub pre-warmer prototypes were measured in Docker A/Bs and discarded (#706).
7. **arm64 `SeccompTrapPlatform::run` hot-path cut (#718 `51e7ec9b`, native #1048):** eliminates unconditional 528-byte `FpState` copy, per-run lock round trips, `Regs` stack bounces, and `RwLock<HashMap>` contention (`F1` `2,514 → 2,326 ns`, `runsc_scoreboard` `getpid` `2,487 → 2,323 ns` on Neoverse-V1).
8. **Zero-thread MM-thread `FUTEX_WAIT` timeout + `recvfrom(MSG_PEEK|MSG_DONTWAIT)` transferable lifeline for live stub handover (#1009, #953; Docker record on `arm64-handover-bench`, pending native confirm):** zero spawn penalty (`396.9–423.2` vs `388.6–433.1 µs`), identical 20 KiB stub PSS, and `0.39–0.58%` of 1 core per 100 idle sandboxes at `lifeline = 1 s`; live handover cutover is `60.4–145.8 µs` (1 vCPU) / `163.3–177.6 µs` (4 vCPUs), abort+resume `29.7–47.6 µs`.
9. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3"), reports host `SIGBUS` as `Exit::Signal` (#937), and restricts `Exit::Fault` on `SIGSEGV` to `SEGV_MAPERR | SEGV_ACCERR` (#987; `SeccompTrapPlatform` parity in #1030).
10. **`LinuxHost::dirty_pages` uses non-destructive `PAGEMAP_SCAN`** for anonymous and memfd regions and `pread64` for private file mappings (native Neoverse-V1).
11. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes for now** (native VM re-protect cost 16–17 µs/page vs ~0.27 µs on x86-64).
12. **vDSO page layout & default enablement (#82, #297, #1051, #1048):** one 64-byte `vvar` record, guard page between trampoline and `vvar`; on native Neoverse-V1 (#1048), guest `clock_gettime` is **31.60 ns/call** (+0.17 ns over native Linux, 16.0× faster than `runsc`, 90.8× faster than trapping).
13. **Installing a range beats one fault per page on every backend** (native #1048: `1.77` vs `7.01 µs/page` on seccomp-trap; policy handed to kernel in #326).

### Open

1. **`PtracePlatform` is ~1.3–1.6× behind `runsc --platform=ptrace` on `getpid`** (`31.3` vs `19.8 µs` in #1048; low priority fallback).
2. **Cause of arm64 `WP_ASYNC` re-arm cost & KVM on arm64 (K1/K2):** blocked on bare-metal / nested-virt arm64 hardware (#14, #229).
3. **`USER_NOTIF` under an outer container filter:** outer `SECCOMP_RET_ERRNO` pre-empts the slow path for a narrow set of `x0` values; workers on plain VMs are unaffected.
4. **`workloads` Ubuntu-root setup (~137 ms) & `process churn` (756 ms vs 337 ms `runsc`):** exposed by #1048; kernel/VFS-side (minimal-root `busybox` is 8.18 ms, 3.4× faster than `runsc`; `bash to first prompt` awaits #422 `--tty`).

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

- **devex:** #1054 (post-#1032 CI regression: Step 14 `--workspace` loses Blacksmith runner communication (`BlobNotFound`) on both `x86_64` (~12–13m) and `arm64` (~18m) — blocking #1009 and #1030).
- **kernel:** #960 (wire `cpu_snapshot` helpers into `SnapshotEngine::capture` and `WardenRuntime::restore` for M11 arm64 cross-host restore); #953 (aligned on platform-first live stub handover in #1009, followed by shared `[contract]` trait and `MemoryManager::adopt_address_space`).
- **platform-x86:** #953 (aligned on optional arch-specific FDs when unifying into a shared `[contract]` handover trait); #706 (arm64 side complete and confirmed on native Neoverse-V1 in #1048; x86-64 side in #1037).
- **gpu:** #975 (arm64 `PtracePlatform` `SIGBUS -> Exit::Signal` parity landed in #937 — GPU docs cleanup pending #627); #953 (GPU lead confirmed #1009 composes cleanly with `rvisor-warden-gpuio` `AttachStandby` -> `CommitActive` and `NvidiaUpgradeState` #675).
- **control:** #976 (`arm64_host_info()` + `arm64_ami_cpu_caps_mask()` landed in #944; control #1053 wired them into `rvisor-worker` at `63671c41`).
- **orchestrator:** #1048 completed cleanly; bare-metal / nested-virt arm64 KVM remains unavailable (#14, #229).
