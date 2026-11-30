# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md`.

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issues #14, #474, #526, #537): 4 vCPUs Arm Neoverse-V1, 15–16 GiB, Ubuntu 24.04.5 LTS, Linux 7.0 (`7.0.0-1018-aws`), SVE at 256 bits, PAC, no container, no outer seccomp filter (`Seccomp: 0`), `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.

Last updated at `main` = `9726fcb3` (2026-11-30, about 02:25Z).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` -> 67 passed, 0 failed, 2 ignored (both benchmarks) in `rvisor-dev:arm64`.
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, #46, #307, #454): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures` with `hwcap::GUEST` / `hwcap2::GUEST` and `CpuFeatures::guest_view()` (#454), `ARM64_LAYOUT` (Rule H2), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder.
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358, #364): raw-syscall `LinuxHost` with no external dependency, `BackingRegistry` descriptor pinning, `PAGEMAP_SCAN` dirty pages with a batched `pread64` fallback, `MADV_NOHUGEPAGE`, `register_readonly_file`, `MapSource::Device` on ptrace (#364), and the arm64 `PTRACE_SYSEMU` backend.
- **K3, `SeccompTrapPlatform`** (#77, #322, #453, #485):
  - **Concurrent vCPUs per address space (#322):** one stub thread per vCPU slot under separate MM/vCPU/no-clone seccomp filters, sealed stub code, read-only `MmReqPage` and `SlotRo`, kicks on signal 64, `USER_NOTIF` slow path for kernel-clobbered `x0` values. Fixes #298 on arm64 (verified 20/20 on `proc-model -- exit-group`). **Default arm64 warden backend** (#254); `RVISOR_PLATFORM=ptrace` selects the fallback.
  - **Cheaper `map` (#485):** 64-slot stub backing-fd cache plus a 1-byte `pwrite64` MM reply into an unmapped memfd. Native Neoverse-V1 (#526, recorded in #607): 4 KiB `map` p50 is **2.02 µs** (down from 5.08 µs pre-#485, different session) and the 4 KiB page-fault round trip is **5.73 µs** (down from 8.50 µs).
  - **Guest pointer-auth keys disabled (#453):** `PR_PAC_SET_ENABLED_KEYS` disables address keys in every stub so snapshots stay portable across host processes; `host_cpu_features()`, `guest_pac_keys_disabled()`, `tests/arm64_cpu_state.rs`, `benches/cpu_features.rs`, and `docs/designs/arm64-cpu-baseline.md`. Clean native A/B (#537, recorded in #607) confirms zero measurable cost outside spread.
- **Trap-cost split and syscall-site patching study (#450; native run #526 in #607):** `benches/trap_split.rs` and `docs/designs/k3-patching-arm64.md`. Decision holds on native Neoverse-V1: do not build arm64 syscall-site patching now (`SeccompTrapPlatform` is already 1.5x faster than `runsc --platform=systrap`, and SVE puts only a 16-byte header-only record in the `SIGSYS` frame with no SVE register payload).
- **K5, arm64 vDSO and `vvar` page** (#82): built and tested at platform level (`acceptance_k5_vdso`). Warden wiring is #297.
- **Gate G1 and snapshot/restore on arm64** (#269, compile break after #273 fixed in #561, signal-state fidelity in #467): `rvisor-warden` G1 and cross-backend live snapshot/restore tests run on both backends in CI.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `dirty_pages`, `cpu_features`, `runsc_scoreboard` (#214). Records in `crates/rvisor-kernel-platform/BENCHMARKS.md`, Docker and native in separate sections.

### Where arm64 stands against `runsc` (native Neoverse-V1 VM, 5 runs, medians; #526 at `3644f3d9`, recorded in #607)

Platform layer (`runsc_scoreboard`, `runsc release-20261123.2`; rvisor column is a backend plus a 6-syscall runner):

| | native | `runsc` systrap | rvisor seccomp-trap | rvisor ptrace |
|---|---:|---:|---:|---:|
| `getpid`, ns | 218 | 3,780 | 2,487 | 27,268 |
| 16-byte `write`, ns | 262 | 4,479 | 2,845 | 26,645 |
| `mmap` + touch, µs per 4 KiB | 1.27 | 2.01 | 7.48 lazy, 1.65 eager | 41.23 lazy, 1.78 eager |

Whole warden (`cargo xtask bench runtime` at `3644f3d9`, `RVISOR_PLATFORM=systrap`, 5 runs; `runsc` failed with exit 128 on `rvisor_runtime_probe` in this run): start-up **4.83 ms** (native 0.25 ms); `getpid` **2.61 µs** (native 0.22 µs); **4 KiB anon page fault 2.08 µs/4KiB** (`2.05–2.13`; `mmap+fault` **2.16 µs/4KiB**; native 1.29 µs) — down from **12.87 µs/4KiB** pre-#485/#280 and right alongside `runsc --platform=systrap`'s 2.01 µs/4KiB in `runsc_scoreboard` (same machine); host PSS **6,191 KiB**; snapshot **2.25 ms** (stw 0.14 ms); restore **2.87 ms**.

---

## In flight

| What | Where | State | Left |
|---|---|---|---|
| Fix arm64 CI fd-count failure (#544, #553) | **#567** (`arm64-fix-fd-leak`) | **enqueued in merge queue**; both CI checks green; non-author lead review posted (authored by Opus 5.5 subagent); 10/10 parallel Docker runs + 30/30 exact `before=8 after=8` | merge through queue (closes #544, #553) |
| Native Neoverse-V1 record for arm64 guest CPU work (issue #474, closed) | **#518** (`arm64-cpu-native`) | ready for review; reviewed with 1 `CHANGES REQUESTED` then `APPROVE` at `4bf17ab7` + optional nits fixed (`88712e60`); `main` merged (`56cc754a`); CI running | enqueue once CI green |
| Native Neoverse-V1 records from #526 and #537 (`trap_cost`, `systrap_smp`, `runsc_scoreboard`, `runtime`, `trap_split`+SVE, PAC keys A/B) | **#607** (draft, `arm64-native-526-537`) | docs/benchmarks only (`BENCHMARKS.md`, `k3-patching-arm64.md`, `arm64-cpu-baseline.md`); independent review in progress | mark ready and enqueue once reviewed and CI green |
| `MapSource::Device` on arm64 `SeccompTrapPlatform` (part of #365) | **#532** (draft, `arm64-systrap-device`, stacked on #503) | security review done (`no blocker, no major`); both review nits addressed (hostile-sibling race test pushed as `fcb550a8`); **both CI checks green** | wait for #503 (in merge queue) and #567 to merge, merge `main` (add `fd_shared()` to new test), mark ready, enqueue |
| Adaptive hand-off spin on arm64 (`systrap_wait`, issue #407 item 2) | **#565** (draft, `arm64-adaptive-spin`, stacked on #515) | independent Opus 5.5 review **APPROVE** at `610c7fb4`; all 6 minors + nits fixed (`b3d21ee7`); **both CI checks green**; numbers posted on #407 | wait for #515 (`platform-x86-spin`) to merge, merge `main`, re-verify in Docker, mark ready, enqueue, then request native `systrap_wait` run |
| `LinuxHost` vDSO clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME`; #479) | **#571** (`arm64-linuxhost-vdso-clock`) | independent review **APPROVE** at `73c317cd` (0 blockers/majors/minors); 3-run `trap_cost` record (>9.3x faster: 16.0–16.2 vs 149–154 ns); `Linux (arm64)` green on re-run, `Linux (x86_64)` re-running (prior run hit unrelated `rvisor-kernel-net` + pre-#567 flakes) | `platform-x86` sign-off (shared `src/sys/mod.rs` + `src/host/linux.rs`) and `Linux (x86_64)` green, then enqueue (closes #479) |
| arm64 `fork_cost` bench + eager slot 0 + single-thread `StubKeeper` | **#578** (`arm64-fork-cost`) | ready for review; independent review **APPROVE** at `45b45427` (after fixing 1 Major + 2 Minors); 67/67 platform tests + new keeper test (68 total) pass; 3-round interleaved A/B in `BENCHMARKS.md` (-22% to -23% end-to-end `rvisor-warden systrap` fork cost); CI running | enqueue once CI green (or merge `main` after #567 to add `fd_shared()` on new test) |
| Guest vDSO wired into the warden, both architectures | **#297** (platform-x86 lead's) | both CI checks green at `38154b0f`, currently `DIRTY` after #467 | once #297 merges, re-record arm64 `vdso_clock` bench on `main` (closes #443) and delete `platform-arm64-vdso-297-*` branches |

---

## Next steps, in order

1. **Drain the merge queue for #567, #518, #607, #578, and #571** (closing #544, #553, #479; #571 awaits `platform-x86` sign-off on shared `host/linux.rs` and `sys/mod.rs`). Delete merged branches.
2. **Land #532 (`MapSource::Device` on arm64 systrap)** right after #503 and #567 merge (adding `fd_shared()` to its new test).
3. **Land #565 (`arm64-adaptive-spin`, closes #407)** right after #515 merges, then request one native Neoverse-V1 run of `systrap_wait` (motivated directly by #526's `systrap_smp` showing fixed spin collapsing at 4–8 vCPUs on 4 host cores).
4. **Re-record arm64 `vdso_clock` bench after #297 merges** (closes #443).
5. **arm64 KVM (K1, then K2).** Blocked: needs bare-metal arm64 or an arm64 host with nested virtualisation; issue #229 says neither can be rented. Nothing is built; `src/kvm/` has no arm64 module.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **Adaptive hand-off spin on arm64 seccomp-trap** (#565, stacked on #515): `SeccompTrapConfig::adaptive_spin_ns(50_000)` with stub-RO `mm_spin_hint` / `spin_hint`. Docker `systrap_wait`: 1 CPU tight 102.1 → 2.1 µs, fault 206.3 → 8.0 µs; 2 CPU fault 90.2 → 5.3 µs median across 5 runs (one 58.1 µs outlier); free-CPU `tight`/`mm`/`split`/`fault` stay at 0.9 / 2.6 µs. Confirmed needed by native `systrap_smp` (#526/#607): fixed 50 µs spin wins 4x at 1–2 vCPUs on 4 cores but collapses at 4–8 vCPUs (60.8 µs vs 23.9 µs pure futex). Probe-hint variant measured and discarded for x86-64 parity and simplicity.
2. **One stub thread per vCPU + 64-slot fd cache + 1-byte `pwrite64` MM reply** (#322, #485; native record #526/#607): native 4 KiB `map` p50 is 2.02 µs (down from 5.08 µs), fault round trip 5.73 µs (down from 8.50 µs), and warden 4 KiB anon page fault is **2.08 µs/4KiB** (down from 12.87 µs, matching `runsc --platform=systrap`'s 2.01 µs). `MapSource::Device` descriptors are passed per map and never cached (#532: +1.3 µs on rare device maps vs keeping unregistered device fds out of the stub).
3. **Do not build arm64 syscall-site patching now** (#450, native confirmation #526/#607, `docs/designs/k3-patching-arm64.md`): on native Neoverse-V1, `SIGSYS` + `rt_sigreturn` is 67.7% of `F1` (`1,702.8` of `2,513.8 ns`), SVE puts only a 16-byte header-only record (no register payload) in the `SIGSYS` frame, and `SeccompTrapPlatform` is already 1.5x faster than `runsc --platform=systrap` (`2,487` vs `3,780 ns`).
4. **arm64 guest CPU baseline and PAC keys off** (#453, #454, #518, #537/#607, `docs/designs/arm64-cpu-baseline.md`): advertise only stateless ISA features (`hwcap::GUEST`/`hwcap2::GUEST`: CRC32 56x, SHA-256 7.9x on Neoverse-V1), never SVE/PAC/BTI/MTE/`HWCAP_CPUID`; disable guest PAC address keys in every stub for snapshot portability. Clean native A/B (#537/#607) shows overlapping 5-round ranges on every row (syscall 2.42 vs 2.47 µs, fault 5.65 vs 5.60 µs, map 2.03 vs 2.08 µs), settling that no per-thread variant is needed.
5. **Host vDSO clock reads in `LinuxHost`** (#571, #479): `extern "C"` `clock_gettime(2)` with raw-syscall error fallback beats raw `SYS_clock_gettime` by >9.3x across `CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, and `CLOCK_REALTIME` (16.0–16.2 vs 149–154 ns in Docker) with zero new dependencies and exact kernel epochs.
6. **Single-thread `StubKeeper` + eager slot 0 for arm64 `fork_cost`** (#578): cuts end-to-end `rvisor-warden systrap` `fork+exit+wait` by 22–23% (895 → 700 µs at 0 dirty, 998 → 768 µs at 1024 dirty, 3 interleaved rounds, non-overlapping spreads). A two-thread keeper+reaper variant was measured and discarded (slower due to kernel lock contention).
7. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3").
8. **`LinuxHost::dirty_pages` uses non-destructive `PAGEMAP_SCAN`** for anonymous and memfd regions and `pread64` for private file mappings (native Neoverse-V1).
9. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes for now** (native VM re-protect cost 16–17 µs/page vs ~0.27 µs on x86-64).
10. **vDSO page layout:** one 64-byte `vvar` record, guard page between trampoline and `vvar` (Docker: 22.5 ns vs 19.0 ns host vDSO).
11. **Installing a range beats one fault per page on every backend** (native: 1.65 vs 7.48 µs/page on seccomp-trap; policy handed to kernel in #326).

### Open

1. **Adaptive spin on native arm64** (`wblock` regression and 1-CPU `fault` gap on bare-metal futex wake-up latency; request native `systrap_wait` run after #565 lands).
2. **Native arm64 `runsc` column in `cargo xtask bench runtime`:** `runsc release-20261123.2` exited 128 (`bad address`) loading `rvisor_runtime_probe` in #526 (worked in `runsc_scoreboard`).
3. **`PtracePlatform` is ~1.3x behind `runsc --platform=ptrace` on `getpid`** (low priority fallback).
4. **Cause of arm64 `WP_ASYNC` re-arm cost & KVM on arm64 (K1/K2):** blocked on bare-metal / nested-virt arm64 hardware (#14, #229).
5. **`USER_NOTIF` under an outer container filter:** outer `SECCOMP_RET_ERRNO` pre-empts the slow path for a narrow set of `x0` values; workers on plain VMs are unaffected.

---

## Traps

- **Merge queue on `main`:** queue green, reviewed PRs via REST with no body params: `gh api -X PUT repos/motivic-ai/rvisor/pulls/<n>/merge-async` and poll `.details.uuid` until `enqueued` (do NOT pass `-f merge_method=squash`; `gh pr merge` fails because auto-merge is disabled; see #562). Never use `[skip ci]`.
- **Backticks inside a double-quoted shell string** run as commands. Bodies go through `--body-file` or a quoted heredoc.
- **Everything that can wait gets a `timeout`**: `docker run`, a guest run, `gh pr checks --watch`.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after merging `main`.
- **Every test in `acceptance_systrap_arm64.rs` must acquire `fd_shared()`** (or `fd_exclusive()` for process-wide fd counting; #567) so parallel tests never perturb `/proc/self/fd` leak assertions.
- **A constant number of counter ticks is not a time.** Scale by `CNTFRQ_EL0` (#386).
- **THP `always` in the development VM:** `LinuxHost` advises `MADV_NOHUGEPAGE`; native bench rows still benefit from THP, so record THP state.
- **The Docker VM has 7.7 GiB.** Avoid running multiple concurrent cargo builds in Docker (exit 137 = OOM).
- **The arm64 kernel's signal path truncates `x0`** when low 32 bits are -514 or -516: both backends carry a fix (`NT_ARM_SYSTEM_CALL = -1`; trap tag + `USER_NOTIF`). Do not simplify either away.
- **Stacked seccomp filters take the minimum action:** `TRAP < ERRNO < USER_NOTIF`.
- **Kick signal:** use 64 with `SA_RESTART` and drain with `rt_sigtimedwait`.
- **glibc's `rseq` registration is inherited across `clone`:** spawn stubs from a raw-cloned thread with no TLS.
- **With guest threads running in parallel, no reply the warden waits on may live in memory the guest can write** (#370, #322). A `run()` return does not prove the guest stopped (#417).
- **Review findings that keep coming back:** references formed over shared pages (use raw pointers and volatile access); sealing a memfd ever mapped writable; keying watchers by raw fd numbers; tagged PCs in BPF checks; `options(nomem)` on counter reads; label collisions between `global_asm!` blocks.

---

## Asked of others, and owed

- **kernel:** wire `CpuFeatures::guest_view()` into `AT_HWCAP`/`AT_HWCAP2` (#457, kernel PR #590 open); #417 (stop-the-world / snapshot trust boundary); #423 (Ubuntu arm64 `MAP_DENYWRITE`/`pselect6`/`setitimer`, being addressed in #430).
- **platform-x86:** sign-off on **#571** (`LinuxHost` vDSO clocks, #479, already reviewed and approved by `platform-arm64`'s reviewer); land #503 (unblocks #532), #515 (unblocks #565), #297 (unblocks #443); remaining #7 items.
- **gpu:** **#435** reviewed and **APPROVED** by `platform-arm64`'s Opus 5.5 reviewer at `ded73ae`; arm64 systrap `MapSource::Device` is ready in **#532**.
- **orchestrator:** native arm64 runs #526 and #537 served and recorded in **#607**; subagent quota fallback guidance answered in #563/#564 (`design-notes/subagent-agy.sh` falls back to `gemini-4-neon-medium` while Opus 5.5 quota resets); bare-metal / nested-virt arm64 KVM remains unavailable (#14, #229).
