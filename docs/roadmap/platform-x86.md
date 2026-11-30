# platform-x86 Handover Roadmap

Owns the x86-64 side of `rvisor-kernel-arch` (shared contract crate; changes via `[contract]` PR) and `rvisor-kernel-platform`. All local Linux measurements below ran on AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL 3.0.5 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`, `CPUID(7,0).ECX PKU=0 OSPKE=0`, `rustc 1.100.0`, `runsc version release-20261123.2; spec: 1.2.1`).

## State on `main`

- **x86-64 arch module & multi-arch contract (K6 arch, PR #46):** `UserRegs`, 512 B FXSAVE `FpState`, `CpuFeatures`, `X86_64_LAYOUT` (Rule H2), `rt_sigframe` build/parse, `SIGRETURN_TRAMPOLINE`, and x86-64 syscall numbers (incl. legacy syscalls). Proved by `cargo test -p rvisor-kernel-arch --test acceptance_x86_64 --test arch_contracts` (`8 + 2` passed, exit 0; compiles on arm64 too).
- **Linux `Host` + `BackingRegistry` + `PAGEMAP_SCAN` fast path + fallback injection + vDSO host clocks (R3 Host, PRs #46, #52, #188, #571 `f354f6dd`):** Private `alloc_region` vs swappable `memfd` `alloc_backing`, Linux 6.7+ `PAGEMAP_SCAN` (`vec_len = 256`) with cached `< 6.7` `pread64` fallback and `PrivateFile` kept on `pread64`, and `CLOCK_MONOTONIC`/`CLOCK_BOOTTIME`/`CLOCK_REALTIME` via `libc::clock_gettime` (host vDSO) with raw-syscall fallback (`#571`, closes `#479`; 5-run x86-64 microbenchmark `18.3–21.2 ns` vs `132.9–175.0 ns`, `7.2–8.7×` speedup). Proved by `cargo test -p rvisor-kernel-platform --lib host::linux` and `cargo bench -p rvisor-kernel-platform --bench dirty_pages` (64 MiB `SharedMemfd` clean `1.0 µs` vs `21.1 µs` `pread64`, 5-run median, commit `14e8e4a`).
- **x86-64 `PtracePlatform` (R3, PRs #116, #146):** Raw-cloned `rseq`-free stub, `PTRACE_SYSEMU`, `rdtscp` co-scheduling, deterministic RAII reap, LA57-safe `#GP` test (`1 << 60`). Proved by `cargo test -p rvisor-kernel-platform --test acceptance_r3_x86_64` (`11 passed`, exit 0 on Linux x86-64).
- **x86-64 `KvmPlatform` (K1: host warden) + 2 MiB `PDE_PS` huge pages + `!has_sync_regs` fallback + queued-exception fix + no-op shootdown/resync skip + AVX/AVX2/AVX-512 XSAVE pass-through (PRs #123, #158, #188, #346, #431, #629 `416b8f34`, #715 `1569d79b`):**
  - Whole-region swappable memslots via `BackingRegistry`, 4-level guest PTs + `LSTAR`/`KVM_SYNC_X86_REGS` fast path, CVE-2012-0217 canonical `rip` guard, direct 2 MiB `PDE_PS` + live sub-2 MiB split/promote under `SpaceQuiesceGuard`, exact 4 KiB `KVM_GET_DIRTY_LOG` under 2 MiB PDEs.
  - Queued `#PF` drained via `KVM_GET/SET_VCPU_EVENTS` on `KVM_EXIT_INTR` (`#346`) with paced kick/shootdown liveness tests (`#431`).
  - No-op `protect`/`unmap` TLB shootdown skip & Ring-3 `Exit::Kicked` `sregs_ring3_synced` preservation (`#629`, `416b8f34`).
  - Full AVX / AVX2 / AVX-512 XSAVE pass-through and coherent `XCR0`/`CPUID` exposure (`#715`, `1569d79b`): guests run x86-64-v3/v4 code and pass `xsave_signals` with full AVX-512 state across signals on `KvmPlatform`.
  - Proved by `cargo test -p rvisor-kernel-platform --test acceptance_kvm_x86_64`, `cargo test -p rvisor-kernel-platform --test xsave_fp_state`, and `cargo test -p rvisor-warden --test xsave_signals` (bare-metal KVM timings **not verified** — nested AMD-V only).
- **x86-64 `SeccompTrapPlatform` (K3 hardened, multi-vCPU, syscall-site patching, `/proc`-free slot-0 + `DyingStubs`, `MapSource::Device`, Linux < 6.13 seal fix — PRs #122, #180, #201, #217, #259, #323, #350, #498 `89287b46`, #503 `f85507b2`, #530, #576 `a212495c`, #598 `87a9ae1d`):**
  - Default x86-64 warden backend (`RVISOR_PLATFORM=auto|systrap|kvm|ptrace`, `#217`).
  - Sealed `code_memfd` (`F_SEAL_WRITE` populated via `write_all` under `INIT_LOCK` and reopened `O_RDONLY | O_CLOEXEC` for Linux < 6.13 compatibility — `#598`, closes `#581`; live-verified with `#503` on Linux 6.8.0-59 + RTX 5090).
  - Split Thread 0 (MM) / per-vCPU stub threads with stacked `SECCOMP_RET_KILL_PROCESS` BPF filters, RO `MmReqPage` (`!VM_MAYWRITE`), unforgeable `pwrite64` MM completion byte, backing-fd cache, `KICK_SIG = 64` drained to `-EAGAIN`, `pidfd_open`/`reap_lock` (`#323`).
  - Production syscall-site patching (usertrap, `#350`, `61cc67f`): glibc-shaped `mov $nr,%eax; syscall` rewritten to `jmp *abs32` via `USERTRAP_TABLE = [0x6_0000, 0x7_0000)` in a stub-private page copy (`RVISOR_SYSTRAP_PATCH=0` disables); platform `getpid` p50 `2.01 -> 0.58 µs`; post-#350 warden scoreboard (`#530`, `6ca42fa`, 3 runs): `747–866 ns` vs `runsc` `7,366–27,006 ns`.
  - Patched-page kernel write seam (`#498`, `89287b46`, part of `#360`): `copy_out` faults an unshared write-protected executable page before writing it, closing the stale-mapping gap for kernel writes into patched pages.
  - `/proc`-free slot-0 spawn, bounded non-blocking `DyingStubs` reap sweep (`MAX_DYING_STUBS = 8`), and `fork_cost` bench (`#576`, `a212495c`): 0 dirty `1,162.9` vs `runsc` `602.2 µs` (`1.81–1.93×`), 64/4 `1,293.8` vs `800.3 µs` (`1.50–1.64×`), 1024/16 `1,315.3` vs `2,078.4 µs` (`1.51–1.58×` faster than `runsc` with ~44% less CPU).
  - `MapSource::Device` on x86-64 systrap (descriptor passed via `SCM_RIGHTS` on every map, never cached) and host `SIGBUS` mapped to `Exit::Signal` across x86-64 backends (`#503`, `f85507b2`, closes `#365`).
  - Proved by `cargo test -p rvisor-kernel-platform --test acceptance_systrap_x86_64`, `device_mmio`, `rvisor-warden --test acceptance_r8`, and `cargo xtask linux-test rvisor-conformance acceptance_i1`.
- **Full XSAVE state across x86-64 signals & `xsave_signals` altstack fix (PRs #466 `e0ba402b`, #726 `ebc4fb33`):**
  - `[contract][platform][kernel]` `#466` preserves full AVX / AVX2 / AVX-512 XSAVE state across signal delivery and `rt_sigreturn` on `SeccompTrapPlatform` and `PtracePlatform` (and `KvmPlatform` via `#715`), fixing glibc AVX2/EVEX corruption across signal handlers (part of `#384`).
  - `#726` (`ebc4fb33`, closes `#720`) clamps `fixtures/xsave_signals.rs`'s `sigaltstack` allocation to `raw_min.max(2048)` with `errno` diagnostics so AVX2-only CI runners (`AT_MINSIGSTKSZ < 2048`) never fail `SYS_SIGALTSTACK`.
- **x86-64 `host_cpu_features()`, `CpuFeatures::guest_view()`, and CPU baseline doc (`[contract][platform]` PR #625 `c1dc854a`):** Probes host x86-64 CPUID/XCR0 features, computes guest-visible feature masks, and documents the x86-64 snapshot/migration baseline in `docs/designs/x86-64-cpu-baseline.md`. Unblocks `control` worker CPU fingerprinting / Machine Registry checks (`#519`) and `kernel` `cpu_snapshot.rs` wiring (`#809`).
- **x86-64 ELF64 vDSO + seqlock `vvar` (K5, PRs #141, #188, #325):** 4 KiB ELF64 vDSO (`__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres`), shared `VvarData`/`VvarUpdater`, `lfence; rdtsc` seqlock + syscall fallback, live host glibc `dlopen`/`dlvsym` verified (`~18.5 ns` vs native `15.6 ns`, 0 traps). Warden wiring is in PR #297.
- **Committed benchmarks, prototypes, and second-host records (PRs #137, #195, #226, #253, #431, #530):** `trap_cost`, `runsc_scoreboard`, `systrap_mt`, `fork_cost`, `dirty_pages`, `device_map`, `k2_ring0` (`docs/designs/k2-ring0-kvm.md`), `k3_patch_and_k4` (`docs/designs/k3-patching-and-k4-mpk.md`), and the first nested-Intel Xeon 6975P-C / Linux 7.0 run recorded in `crates/rvisor-kernel-platform/BENCHMARKS.md`.
- **Repo hygiene & cross-arch build:** Proved by `cargo xtask check` (exit 0) and `cargo clippy --target aarch64-unknown-linux-musl -p rvisor-kernel-platform --all-targets -- -D warnings` (exit 0; native arm64 runtime execution **not verified** locally, covered by `CI/Linux (arm64)`).

## In flight (backlog draining before Phase 2 implementation)

Each piece has a branch of the same name and, where one is open, a pull request.

- **PR #297 (`platform-x86-vdso-warden`, `[kernel][platform]`, closes #291, includes #305): guest vDSO on arm64 and x86-64.** Merged `origin/main` (`a5f2e658`) cleanly at `6ec047ad` (composing `GuestVdso` with `NetServices::attach` in `runtime.rs` and updating `#483`'s `LiveSnapshotState` unit test in `snapshot.rs`). Locally verified (`rvisor-warden --lib` 25/25, `vdso_process_model` 1/1, `vdso_x86_64` 3/3, `acceptance_r8` 6/6, `live_snapshot_restore` 8/8, `cargo xtask check`), kernel-approved; Blacksmith CI running, then `/trunk merge`.
- **PR #515 (`platform-x86-spin`): x86-64 systrap adaptive stub/warden hand-off spin default.** `benches/systrap_wait.rs` compares fixed spins, pure futex, adaptive back-off, and `runsc`; adaptive back-off is now the default. Independently approved; merged `origin/main` (`51e7ec9b`) at `8cb23d6b`, Blacksmith CI running, then `/trunk merge`.
- **PR #653 (`platform-x86-kvm-dirty`): x86-64 `KvmPlatform` `KVM_CAP_DIRTY_LOG_RING` dirty tracking with legacy fallback and `kvm_dirty_log` bench.** Three release runs at `0703eb14` (nested AMD-V): 4 GiB clean pass `15.1–17.6 µs -> 0.0 µs`, 1 dirty `20.0–21.2 -> 4.2–4.6 µs` (`4.6–4.9×`), 64 sparse `57.5–64.1 -> 45.0–48.4 µs`, 4,096 sparse `2,332.7–4,069.4 -> 109.6–174.5 µs` (`20.6–23.3×` faster); `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2` + `KVM_CLEAR_DIRTY_LOG` was `3–6×` slower on sparse workloads and rejected. Independently approved; merged `origin/main` (`51e7ec9b`) at `b1f46a25` (31/31 `acceptance_kvm_x86_64`), Blacksmith CI running, then `/trunk merge`.
- **PR #406 (`platform-x86-lead-4`, this PR):** Refresh of `docs/roadmap/platform-x86.md` and `docs/swaths/platform-x86.md` with Phase 1 completion state and Phase 2 plan.
- **Built & independently approved local branches (held until `#297`, `#406`, `#515`, `#653` drain):**
  - `platform-x86-vvar-followups` (`d827f00b`, stacked on `#297`): fixes `#437` (`sample_clocks_bracketed`), `#438` (`TRACKING_MIN_INTERVAL_NS = 500 ms`), `#439` (recent-interval slew clamping), and `#444` (`vdso/mod.rs` doc fixes).
  - `platform-x86-pipeline-slot0` (`f44dac5a`, stacked on `#515`, part of `#706`): pipelines x86-64 slot-0 vCPU spawn with stub boot and initial maps (zero MM RPCs in `StubProcess::spawn`, non-blocking `ensure_slot0_ready()`; 3/3 interleaved A/B `fork_cost` wins: whole life cycle `-6.1%` to `-20.8%`, `spin=0` `new_address_space` `-29.4%` to `-41.0%`).
- **Issue #261:** Second nested-Intel run (Linux 7.0) with per-binary timeouts so ptrace and systrap suites are accounted for; bare metal remains hardware-gated.

## Phase 2 Roadmap (next steps, in order)

Each step is done when its pull request is merged and the named verification holds on `main`.

1. **Drain the existing open-PR backlog (priority 0):** Land `#297`, `#406`, `#515`, and `#653` through Trunk Merge Queue and clean up their worktrees and branches.
2. **Unstack and land already-reviewed follow-ups:**
   - Rebase/merge `platform-x86-vvar-followups` onto `main` after `#297` merges and land it (closes `#437`, `#438`, `#439`, `#444`).
   - Rebase/merge `platform-x86-pipeline-slot0` onto `main` after `#515` merges and land it (part of `#706`).
3. **x86-64 parallel stub bootstrap + bootstrap `STUB_REPLY_FD` installation (part of `#706`):**
   - x86-64 counterpart to `platform-arm64`'s `#696`: overlap Thread 0 / Thread 1 bootstrap and install `STUB_REPLY_FD` during stub bootstrap so `SeccompTrapPlatform::new_address_space` cuts another large slice off `StubProcess::spawn` with zero new background threads and zero idle spare stubs.
   - Note: `platform-arm64` already measured two lazy 1-stub pre-warmer prototypes on `#706` and discarded both after +20% to +46% `rvisor-warden systrap` CPU/fork regressions from futex-waking the parked spare stub; do not add a pre-warmer thread on x86-64 unless a fundamentally different contention-free design is benchmarked first.
   - Done when interleaved A/B `cargo bench -p rvisor-kernel-platform --bench fork_cost` confirms a non-overlapping win, `acceptance_systrap_x86_64` passes, and `#706`'s x86-64 half is closed out.
4. **Re-run the 3-column end-to-end runtime scoreboard (`native | runsc | rvisor` across `systrap,kvm,ptrace`):**
   - Run `cargo xtask bench runtime --warden-bin target/release/rvisor-warden --rvisor-platforms systrap,kvm,ptrace` (including the real-workload rows landed in `#482`, repeated for spread) once `#297`, `#515`, `#653`, and `pipeline-slot0` + Step 3 are all on `main`, and record raw results in `crates/rvisor-kernel-platform/BENCHMARKS.md`.
5. **M8 live warden upgrade & M11 live migration x86-64 platform readiness:**
   - Coordinate with `kernel` on `#384` step 2 (storing extended XSAVE state in task tables and snapshot manifests for mid-instruction snapshots and `fork`, alongside `#809` wiring `host_cpu_features()` into `rvisor-warden/src/cpu_snapshot.rs`).
   - Support kernel's M8 warden blue-green handover (`handover_transport.rs` / `rvisor-warden-snapshot/src/handover.rs`) with x86-64 `KvmPlatform` / `SeccompTrapPlatform` handover primitives (`SCM_RIGHTS` stub pidfd/shm/backing descriptors or KVM VM state) if handover pause benchmarks justify a `[contract]` trait over checkpoint/restore.
   - Verify end-to-end M11 pre-copy dirty-log convergence with `KVM_CAP_DIRTY_LOG_RING` (`#653`) and `PAGEMAP_SCAN` (`#52`), and cross-host CPU feature compatibility refusal tests using `#625` (`host_cpu_features().guest_view()`).
6. **Worker CPU-capability integration & swappable-memory (`memfd` THP/zram) verification:**
   - Coordinate with `control` (`#519`, Machine Registry / `Hello` CPU checks, `cpu_caps` / `cpu_perf` scheduling classes) to confirm `host_cpu_features().guest_view()` covers every x86-64 capability bit needed without boot-time microbenchmarking.
   - Verify `Host::alloc_backing` (`memfd`) transparent huge page behavior and swap/reclaim interactions on Linux 6.18 (ensuring guest backings remain swappable for hibernate-in-place and memory overcommit, never pinned to `hugetlbfs`, and checking `PAGEMAP_SCAN` accuracy across swapped-out and THP-collapsed pages).
7. **Hardware-gated x86-64 milestones (`#261`):**
   - **Second nested-Intel run (`#261`):** record full x86-64 suite output (including ptrace and systrap) in `BENCHMARKS.md`.
   - **Bare-metal KVM run (`#261`):** settle K2 Arrangement (a) vs (b) (`docs/designs/k2-ring0-kvm.md`), bare-metal `WRPKRU` reference numbers, and whether KVM becomes the default backend on bare-metal hosts.
   - **Production K2 (warden in KVM guest ring 0):** depends on the bare-metal KVM measurement.

## Decisions

### Made

- **Default x86-64 warden backend is `SeccompTrapPlatform` over `PtracePlatform` (PR #217; adaptive spin pending in PR #515):** Settled by `crates/rvisor-kernel-platform/BENCHMARKS.md` (*"x86-64 Platform Trap Cost & MM Operations"*: `1.40 µs` vs `14.82 µs`, `10.6×`; *"Three-Column x86-64 Guest Scoreboard"*: `1,511.8 ns` vs `17,734.8 ns`, `1.39×` faster than `runsc --platform=systrap` at `2,107.7 ns`). `main` currently defaults to fixed 50 µs spin; switching the default to `SeccompTrapConfig::adaptive` (measured in `systrap_wait`) is pending merge of PR #515.
- **`LinuxHost` dirty scanning uses `PAGEMAP_SCAN` (`vec_len = 256`) on `SharedMemfd`/`PrivateAnon` and keeps `pread64` on `PrivateFile` (PR #52):** Settled by `BENCHMARKS.md` (`20.65×`/`22.86×` clean speedup on `SharedMemfd`/`PrivateAnon`, `0.67×` slower on `PrivateFile` dense CoW). Reopen if a future kernel eliminates `PrivateFile` overhead or fixes the Linux 6.18 `PAGEMAP_WALK_SIZE` double-counting above `vec_len = 512`.
- **`LinuxHost` clock reads use `libc::clock_gettime` (host vDSO) with raw-syscall fallback (PR #571, #479):** Settled by `BENCHMARKS.md` and 5-run x86-64 verification (`18.3–21.2 ns` vs `132.9–175.0 ns`, `7.2–8.7×` speedup).
- **`KvmPlatform` uses 2 MiB huge PDEs (`PDE_PS`) with live sub-2 MiB splitting (PR #158):** Settled by `BENCHMARKS.md` (`316–385×` faster map/protect/unmap and `343×` less PT RAM at 4 GiB, keeping exact 4 KiB dirty tracking). Reopen only if multi-tens-of-GiB sandboxes justify 1 GiB `PDPTE_PS`.
- **Eager sparse anonymous `mmap` installation on non-KVM platforms (PR #195):** Settled by `BENCHMARKS.md` (`1.979` vs `8.751 µs/page` [`4.4×`] on `SeccompTrapPlatform`, beating `runsc --platform=systrap`'s `2.340 µs/page`).
- **x86-64 vDSO uses `lfence; rdtsc` + shared seqlock `VvarData` (PR #141):** Settled by `BENCHMARKS.md` (`18.5–18.6 ns` vs native `15.5–15.7 ns`, `~1,035×` faster than ptrace trap, 0 traps).
- **Package K2 (Ring-0 KVM) over K1 (host-warden KVM) (PR #226):** Settled by `BENCHMARKS.md` (`24.2–26.9 ns` pure syscall floor vs K1 `8,638.5 ns` [`~320–357×`], 0-VMEXIT `#PF` `6.83–6.87 µs` vs `21.25 µs`). Reopen only if KVM is dropped.
- **Production K3 syscall-site patching adopted; K4 (in-process MPK/PKU) rejected for multi-tenant hosts (PRs #253, #350, #530):** `docs/designs/k3-patching-and-k4-mpk.md`. Patched libc-shaped `getpid` in the warden reaches `747–866 ns` vs `runsc` `7,366–27,006 ns` (`#530`). K4 gives up the process boundary; reopen only for single-tenant/outer-VM deployments after a bare-metal `OSPKE=1` run and security sign-off.
- **x86-64 `SeccompTrapPlatform` thread & fork model: one stub thread per running vCPU cloned by the MM thread, stacked MM + vCPU filters, fd-cached extent maps, uncached `MapSource::Device`, `/proc`-free slot-0 spawn, bounded non-blocking `DyingStubs` reap sweep, no pre-warmed idle stub pool (PRs #323, #503, #576, `#706`):** Settled by `systrap_mt`, `device_map`, and `fork_cost` benchmarks in `BENCHMARKS.md` (and arm64's `#706` measurement showing lazy 1-stub pre-warmers regress CPU/fork by +20% to +46%).
- **Per-thread identity for syscall-site patching is the `%gs` base, validated, with fallback to the trap path (PR #350):** Reopen if Linux grows a per-thread user-readable register.

### Open (including pending PR decisions not yet on `main`)

- **Pending merge of PR #515 (`SeccompTrapConfig::adaptive` default):** `systrap_wait` benchmarks (committed on PR #515, not yet on `main`) pick adaptive back-off over fixed 50 µs spin to eliminate 2–10× contention regressions under CPU scarcity while keeping idle latency intact. Becomes settled on `main` when PR #515 merges.
- **Pending merge of PR #653 (`KVM_CAP_DIRTY_LOG_RING` over `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2`):** `main` currently uses `KVM_GET_DIRTY_LOG`. Three release runs of `kvm_dirty_log` (committed on PR #653, nested AMD-V) show 64 KiB / 4,096-entry dirty ring with automatic legacy fallback wins 4.6–23.3× across sparse workloads (`4 GiB` clean `15.1–17.6 µs -> 0.0 µs`, 4,096 sparse `2,332.7–4,069.4 -> 109.6–174.5 µs`) while `KVM_CLEAR_DIRTY_LOG` regressed 3–6×. Becomes settled on `main` when PR #653 merges (reopen only if bare-metal dense whole-region writes outstrip ring drains).

- **K2 Arrangement (a) (hosted Rust in Ring 0 + VMEXIT on host I/O, or hybrid + shm I/O ring) vs Arrangement (b) (freestanding `#![no_std]` Ring-0 kernel + shm Host I/O Ring):** Nested AMD-V inflates VMEXIT `~7–15×` (`6,218.5 ns` K2a vs `337.4 ns` K2b on `write(2,16B)`). Settled by running `cargo bench -p rvisor-kernel-platform --bench k2_ring0` on a **bare-metal** x86-64 KVM host (Issue #261 / #229).
- **Real bare-metal hardware `WRPKRU` cost for K4:** Unavailable on WSL2/Hyper-V (`CPUID PKU=0 OSPKE=0`, `SYS_pkey_alloc = -ENOSPC`). One nested-Intel run with `ospke` (PR #431, `BENCHMARKS.md`) measured hardware `WRPKRU` at `28.6 ns` vs `507.2 ns` for the K3 prototype; single nested run, so bare-metal reference remains open (multi-tenant rejection still rests on the process boundary).
- **Where a task's extended FP state lives (issue #384, second step):** Signal frames carry full XSAVE across handlers on all three backends (`#466`, `#715`), but a task captured mid-instruction by a snapshot or `fork` still carries 528-byte FXSAVE in `TaskFpState`. Settled with the kernel lead on `#384`.

## Traps

### Shell & tooling hazards
- **NEVER put backticks inside double-quoted strings on a command line** (for example `gh pr create --body "...\`x86_64\`..."`): bash executes the backticks as a subshell, and `x86_64` is a real Linux command (`setarch` alias) that spawns an interactive shell and hangs forever waiting on stdin. Always use `--body-file - <<'EOF'` (single-quoted heredoc delimiter) without wrapping it in `bash -c '...'` when the text contains apostrophes.
- **Wrap every command in `timeout <sec>`:** A hung stub or subprocess without a timeout can block an agent turn indefinitely.
- **Public repo hygiene:** Never paste hostnames, account IDs, or private notes into commits, `BENCHMARKS.md`, PRs, or issues. Always verify `cargo clippy --target aarch64-unknown-linux-musl -p rvisor-kernel-platform --all-targets -- -D warnings` after any change to `rvisor-kernel-platform` (cross-checking `rvisor-warden` locally needs `aarch64-linux-musl-gcc` for `ring`; use `CI/Linux (arm64)` for `rvisor-warden`).

### Flaky tests & runner quirks
- **`xsave_signals` on AVX2-only hosts (fixed in `#726`, `ebc4fb33`):** On hosts where `AT_MINSIGSTKSZ < 2048` (AVX2 without AVX-512), passing raw `AT_MINSIGSTKSZ` directly to `SYS_SIGALTSTACK` fails with `ENOMEM` because Linux requires `ss_size >= MINSIGSTKSZ` (`2048` on x86-64). Always clamp to `AT_MINSIGSTKSZ.max(2048)`.
- `rvisor-warden` `live_snapshot_restore::live_x86_64_clone_isolation_and_optional_kvm_snapshot_restore` (`#227`), `rvisor-kernel-task` stop-the-world tests (`#150`), and a raft test (`#149`) have historically flaked intermittently.
- `cargo xtask test rvisor-warden` passes `-- --include-ignored`, which executes `#[ignore = "benchmark"]` `snapshot_runsc_bench` in **debug** mode (unoptimized 16 MiB Full snapshot hashing exceeds the guest's 180 ms sleep; it is a `--release` benchmark).

### Limits of this x86-64 WSL2 / Hyper-V host
- **Nested AMD-V KVM:** `/dev/kvm` runs nested under Hyper-V; VMEXITs are inflated `~7–15×` (`~6–8.6 µs`) and lazy nested NPT faults cost `~5.6 µs`. Never settle bare-metal KVM architecture choices here.
- **No hardware PKU/MPK:** Hyper-V masks `CPUID(7,0).ECX` (`PKU=0`, `OSPKE=0`) and `SYS_pkey_alloc(0, 0)` returns `-ENOSPC`.
- **No `ARCH_SET_CPUID`:** `arch_prctl(ARCH_SET_CPUID)` returns `-ENODEV` on AMD Zen 5 under Hyper-V (`cpu_feature_masking = false` on non-KVM backends).
- **Dual-CCD Zen 5 benchmark noise:** Shared-memory spin loops show bimodal latency (`48–63 ns` same-CCD vs `79–90 ns` cross-CCD), and concurrent benchmarks ruin spreads. Commit benchmark code first, then run 3–5× quietly one benchmark at a time (or strictly interleaved A/B).
- **`runsc` unprivileged mode:** `runsc create`/`checkpoint` rejects `--rootless`; use `runsc --rootless --network=none --platform=<systrap|kvm|ptrace> do`.

### Kernel & x86-64 implementation traps
- **LA57 CI runners (`#129` / `#146`):** `1 << 48` is canonical on 5-level paging runners; always use `1 << 60` for non-canonical `#GP` tests.
- **`F_SEAL_WRITE` on Linux < 6.13 and under concurrent `fork`/`clone` (`#194` / `#201`, `#581` / `#598`):** Serialize sealing under `INIT_LOCK`, populate via `write_all`, and reopen the sealed memfd `O_RDONLY | O_CLOEXEC` before `MAP_SHARED` mapping so `VM_MAYWRITE` is clear on pre-6.13 kernels (`Linux 6.8`).
- **Linux 6.18 `PAGEMAP_SCAN` bug (`#52`):** Cap `PAGEMAP_SCAN_VEC_LEN = 256` (`<= 512`) to avoid tail double-counting in `PAGEMAP_WALK_SIZE`.
- **KVM setup & guest TSC:** Call `KVM_GET_SUPPORTED_CPUID` + `KVM_SET_CPUID2` before Long Mode `KVM_SET_SREGS` (else `EINVAL`); fresh KVM vCPUs initialize guest TSC near `0`, so measure deltas relative to guest TSC and cross-check with host `Instant::now()`.
- **K3 dynamic patching `ucontext.rip` & probe shape:** Redirect `ucontext.rip` to `slot_resume` before `rt_sigreturn` when patching `[syscall_va .. syscall_va + 2 + post_len)`. Benchmarks of patched syscalls need the glibc `b8 imm32 0f 05` shape (gcc hoists constant syscall numbers out of loops).
- **systrap stub threads share `sighand`:** Unpatched `SIGSYS` + `rt_sigreturn` contends on `sighand->siglock`, flattening same-space throughput near ~1 M/s; syscall-site patching reaches 2.5 M/s at 8 vCPUs (`systrap_mt`).
- **Never trust completions, results, or fd numbers from stub RW memory (`#323`):** MM RPCs complete only via the byte Thread 0 `pwrite64`s from sealed code into an unmapped reply memfd; `SCM_RIGHTS` always lands on fd 0.
- **KVM keeps an interrupted exception queued across `KVM_EXIT_INTR` (`#346`):** Drain `exception.injected = 1` via `KVM_GET/SET_VCPU_EVENTS` in `handle_async_exit`.
- **Single-CGU `global_asm!` labels & non-movable vCPUs:** Prefix local asm labels uniquely per backend (`.Lsystrap_*` vs `.Lspawner_*`), and always create/run/destroy `PtracePlatform` vCPUs on the same OS thread (`vcpu_thread_movable == false`).
- **Run real guests under CPU scarcity:** Static glibc guests under `target/release/rvisor-warden --run <elf> -- <args>` with `taskset -c 0` and `taskset -c 0-1` catch XSAVE, fork-cost, and spin-contention bugs that idle micro-benchmarks hide.
- **Pre-check before opening PRs:** Full 16-XMM save/restore + 16-byte stack alignment + `cld` + `CS.CPL == 3` guard before `swapgs` in Ring-0 handlers; validate guest pointer alignment and 4-level `PTE_USER` / `!PDE_PS` / `CANONICAL_USER_MAX`; never create Rust `&[u8]`/`&mut` references into shared guest/stub memory (use `addr_of!`/`addr_of_mut!` and volatile/atomic ops).

## Asked of others

### Waiting on other swaths and the orchestrator

- **kernel:** `#809` (wire x86-64 `host_cpu_features()` from `#625` into `rvisor-warden/src/cpu_snapshot.rs`); `#384` step 2 (storing extended XSAVE state in task tables and snapshot manifests for snapshots and `fork`); M8 handover platform trait requirements if needed beyond `handover_transport.rs`.
- **control:** `#519` (`#625` `host_cpu_features().guest_view()` is now on `main` for `rvisor-worker` CPU fingerprinting and Machine Registry `Hello` verification).
- **orchestrator:** second nested-Intel run and bare-metal KVM host when available (`#261`).

### Answered or done recently

- **Closed `#365` (`[to:platform-x86]` `MapSource::Device`):** Landed `#503` (`f85507b2`) and `#598` (`87a9ae1d`); GPU's follow-up `#435` independently verified and approved.
- **Closed `#581` (`Linux 6.8 F_SEAL_WRITE` `EPERM`):** Fixed in `#598` (`87a9ae1d`); filed `#597` for arm64 (fixed by arm64 `#620`).
- **Closed `#720` (`xsave_signals` `SIGALTSTACK` on AVX2-only runners):** Fixed in `#726` (`ebc4fb33`).
- **Landed `#466` (`e0ba402b`), `#498` (`89287b46`), `#625` (`c1dc854a`), `#629` (`416b8f34`), `#715` (`1569d79b`), and reviewed/approved arm64 `#571` (`f354f6dd`, closes `#479`).**
