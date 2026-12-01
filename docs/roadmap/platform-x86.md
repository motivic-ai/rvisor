# platform-x86 Handover Roadmap

Owns the x86-64 side of `rvisor-kernel-arch` (shared contract crate; changes via `[contract]` PR) and `rvisor-kernel-platform` (`LinuxHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, `KvmPlatform`, x86-64 vDSO, x86-64 `cpu.rs`). All local Linux measurements below ran on AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`, `CPUID(7,0).ECX PKU=0 OSPKE=0`, `rustc 1.100.0`, `runsc version release-20261123.2; spec: 1.2.1`).

Last updated at `main` = `97205658` (2026-12-01, after the roadmap scrum on `#1362`; work stretch opened by `#1363`). The numbers in "State on `main`" predate that and are unchanged.

## State on `main`

- **x86-64 arch module & multi-arch contract (K6 arch, PR #46):** `UserRegs`, 512 B FXSAVE `FpState`, `CpuFeatures`, `X86_64_LAYOUT` (Rule H2), `rt_sigframe` build/parse, `SIGRETURN_TRAMPOLINE`, and x86-64 syscall numbers (incl. legacy syscalls). Proved by `cargo test -p rvisor-kernel-arch --test acceptance_x86_64 --test arch_contracts` (`8 + 2` passed, exit 0; compiles on arm64 too).
- **Linux `Host` + `BackingRegistry` + `cachestat_hybrid` dirty tracking + lock-held `dup_backing_fd` + vDSO host clocks (R3 Host, PRs #46, #52, #188, #571 `f354f6dd`, #1075 `28e326ec8`, #1168 `8c2b0bb1b`):**
  - Private `alloc_region` vs swappable `memfd` `alloc_backing`, `BackingRegistry::dup_backing_fd(RegionId) -> Option<(OwnedFd, u64)>` (`F_DUPFD_CLOEXEC` under lock without `/proc/self/fd`, `#1168`, closes `#1161`).
  - `LinuxHost::dirty_pages` uses `cachestat_hybrid` (`cachestat(2)` + `PAGEMAP_SCAN` `vec_len = 256` with cached `< 6.7` `pread64` fallback) on `SharedMemfd` so cross-mapped and `MADV_PAGEOUT`-swapped dirty pages are never missed, with THP (`MADV_HUGEPAGE`) and swap integration tests (`#1075`); `PrivateFile` stays on `pread64`.
  - `CLOCK_MONOTONIC`/`CLOCK_BOOTTIME`/`CLOCK_REALTIME` via `libc::clock_gettime` (host vDSO) with raw-syscall fallback (`#571`, closes `#479`; `16.3–18.0 ns` vs `112.6–136.5 ns` raw).
  - Proved by `cargo test -p rvisor-kernel-platform --lib host` and `cargo bench -p rvisor-kernel-platform --bench dirty_pages`.
- **x86-64 `PtracePlatform` (R3, PRs #116, #146, #936 `9e5ef4924`, #1280 `0eeca1b5`, #1300 `e53575be`):** Raw-cloned `rseq`-free stub, `PTRACE_SYSEMU`, lazy ref-counted restore-on-drop tracer/vCPU/MM co-pinning (`#1280`, `trap_cost` 3-round interleaved A/B in `#1300`: `SYS_getpid` mean `18.48 -> 8.23 µs` [`2.25×`], p99 `51.56 -> 13.90 µs` [`3.71×`], `fault+map+resume` p50 `105.13 -> 24.57 µs` [`4.28×`], 0% post-drop regression on `SeccompTrapPlatform`), deterministic RAII reap (including `#936` preventing `Space::destroy` vs `exit_ptrace` reap deadlock), `SEGV_MAPERR|SEGV_ACCERR`-only `Exit::Fault`, LA57-safe `#GP` test (`1 << 60`). Proved by `cargo test -p rvisor-kernel-platform --lib ptrace` and `--test acceptance_r3_x86_64`.
- **x86-64 `KvmPlatform` (K1: host warden) + 2 MiB `PDE_PS` huge pages + `KVM_CAP_DIRTY_LOG_RING` + AVX/AVX2/AVX-512 XSAVE pass-through + M11 readiness tests (PRs #123, #158, #188, #346, #431, #629 `416b8f34`, #653 `bc0534dad`, #715 `1569d79b`, #1133 `612d4d8db`):**
  - Whole-region swappable memslots via `BackingRegistry`, 4-level guest PTs + `LSTAR`/`KVM_SYNC_X86_REGS` fast path, CVE-2012-0217 canonical `rip` guard, direct 2 MiB `PDE_PS` + live sub-2 MiB split/promote under `SpaceQuiesceGuard`, no-op shootdown/resync skip (`#629`), and queued `#PF` drain across `KVM_EXIT_INTR` (`#346`).
  - `KVM_CAP_DIRTY_LOG_RING` (64 KiB / 4,096-entry dirty ring) with automatic `KVM_GET_DIRTY_LOG` fallback (`#653`): 4 GiB clean pass `15.1–17.6 µs -> 0.0 µs`, 1 dirty `20.0–21.2 -> 4.2–4.6 µs` (`4.6–4.9×`), 4,096 sparse `2,332.7–4,069.4 -> 109.6–174.5 µs` (`20.6–23.3×` faster on nested AMD-V).
  - Full AVX / AVX2 / AVX-512 XSAVE pass-through and coherent `XCR0`/`CPUID` exposure (`#715`).
  - Permanent M11 live-migration readiness test suite (`tests/x86_64_m11_readiness.rs`, `#1133`): multi-round `512 -> 64 -> 4 -> 0` KVM pre-copy dirty convergence over 2 MiB `PDE_PS` huge pages + destination VM resume under both `KvmDirtyMode::DirtyRing` and `KvmDirtyMode::LegacyBitmap`, cross-backend `PlatformCaps`/`x86_64_host_info()` consistency, and 12-case `CpuFeatures::guest_view()`/`is_superset_of()` matrix.
  - Proved by `acceptance_kvm_x86_64`, `x86_64_m11_readiness`, `xsave_fp_state`, and `rvisor-warden --test xsave_signals` (bare-metal KVM timings **not verified** — nested AMD-V only).
- **x86-64 `SeccompTrapPlatform` (K3 hardened, multi-vCPU, syscall-site patching, adaptive spin, parallel slot-0 boot, live stub handover, per-`run()` hot-path trim — PRs #122, #180, #201, #217, #259, #323, #350, #498, #503, #515 `a00367477`, #530, #576, #598, #1037 `6700b98ab`, #1127 `252c8c374`, #1153 `df0d37498`, #1177 `c38d61e25`):**
  - Default x86-64 warden backend (`RVISOR_PLATFORM=auto|systrap|kvm|ptrace`, `#217`), using adaptive stub/warden hand-off spin (`SeccompTrapConfig::adaptive`, `#515`) by default.
  - Sealed `code_memfd` (`F_SEAL_WRITE` populated via `write_all` under `INIT_LOCK` and reopened `O_RDONLY | O_CLOEXEC` for Linux < 6.13 compatibility — `#598`, closes `#581`).
  - Split Thread 0 (MM) / per-vCPU stub threads with stacked `SECCOMP_RET_KILL_PROCESS` BPF filters, RO `MmReqPage`, unforgeable `pwrite64` MM completion byte, backing-fd cache, `MapSource::Device` via per-map uncached `SCM_RIGHTS` (`#503`, closes `#365`), `KICK_SIG = 64` drained to `-EAGAIN`, `pidfd_open`/`reap_lock` (`#323`).
  - Production syscall-site patching (`#350`) + patched-page `copy_out` write seam (`#498`).
  - Fast fork/spawn path (`#576`, `#1037`, `#1127`, closes `#706`): `/proc`-free slot-0 spawn, bounded non-blocking `DyingStubs` reap sweep, pipelined & parallel slot-0 boot with self-`BOOT_SIG`, standalone 15/16-insn vCPU seccomp filter, consolidated single `rw_shm_fd` (6→5 FDs), direct `reply_fd` `dup2`, and skipped 8 redundant `SIG_DFL` resets.
  - Per-`run()` hot-path trim (`#1177`): 64-shard `#[repr(align(128))]` `ShardedMap<K, V>`, `kick_mu` 4→2 locks + raw `*const StubProcess` under `ActiveGuard`, `vcpu.inner` 3→0 locks on steady state, and direct word-wise volatile `UserRegs` SHM handoff (`trap_cost` patched `getpid` p50 `0.28 -> 0.21 µs` [`-25%`], `systrap_mt` 8-vCPU separate-space `10.235 -> 20.206 Mtraps/s` [`1.97×`], end-to-end warden libc-shaped `getpid` `312.48 -> 236.51 ns` [`-24.3%`]).
  - Live stub descriptor handover (`#1153`, closed `#953` via kernel `#1232` `8173023e` + gpu `#1190` `bbc1e2ef`, matching arm64 `#1009`): 5-FD export/import (`mm_req_fd`, `mm_rep_fd`, `rw_shm_fd`, `stub_pidfd`, `lifeline_fd`), zero-extra-thread MM-thread `FUTEX_WAIT` + `recvfrom(MSG_PEEK)` lifeline, strict 64-bit `build_mm_bpf`, `ut_unpatch_all_for_export`, adopted-stub `pidfd` liveness, 7 tests in `tests/live_stub_handover_x86_64.rs`, 4 warden integration tests in `rvisor-warden --test live_stub_handover`, and `benches/live_handover.rs` (`185.7 µs` 1-vCPU / `318.4 µs` 4-vCPU cutover, `0.183% core`/100 idle spaces at `lifeline = 1000 ms`, `14 KiB` stub PSS).
  - Proved by `acceptance_systrap_x86_64` (54/54), `live_stub_handover_x86_64` (7/7), `device_mmio` (17/17), `rvisor-warden --test acceptance_r8`, and `cargo xtask linux-test rvisor-conformance acceptance_i1`.
- **Full XSAVE state across x86-64 signals & `xsave_signals` altstack fix (PRs #466 `e0ba402b`, #726 `ebc4fb33`):** Preserves full AVX / AVX2 / AVX-512 XSAVE state across signal delivery and `rt_sigreturn` on all three backends (`#466`, `#715`), with `AT_MINSIGSTKSZ.max(2048)` clamp (`#726`, closes `#720`).
- **x86-64 `host_cpu_features()`, `CpuFeatures::guest_view()`, and `x86_64_host_info()` / `x86_64_ami_cpu_caps_mask()` (PRs #625 `c1dc854a`, #1042 `841bde1db`):** Probes host CPUID/XCR0 features, computes guest-visible feature masks (`docs/designs/x86-64-cpu-baseline.md`; wired into `rvisor-warden/src/cpu_snapshot.rs` by kernel `#1083`), and exposes `x86_64_host_info()` / `x86_64_ami_cpu_caps_mask()` wired into `rvisor-worker` `Hello` / Machine Registry by control `#1186` (closing `#1129`).
- **x86-64 ELF64 vDSO + seqlock `vvar` + warden wiring & follow-ups (K5, PRs #141, #188, #297 `a6ec20b55`, #325, #1050 `a5a18e845`):** 4 KiB ELF64 vDSO (`__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres`), shared `VvarData`/`VvarUpdater`, wired into `rvisor-warden` (`#297`, closes `#291`), with bracketed clock sampling, 500 ms minimum tracking interval, recent-interval slew clamping, and doc fixes (`#1050`, closes `#437`, `#438`, `#439`, `#444`).
- **Post-Phase-2 3-column end-to-end scoreboards (`cfc91f48`, recorded in `BENCHMARKS.md`):** `rvisor systrap` vs `runsc --platform=systrap` (3-run medians): start-up `20.98` vs `38.74 ms` (`1.85×`), libc-shaped `getpid` `236.51` vs `432.47 ns` (`1.83×`), host PSS `6.49` vs `49.68 MiB` (`7.6×`), snapshot `11.00` vs `13.26 ms` (stw `0.19 ms`), lazy restore `2.79` vs `34.46 ms` (`12.4×`), loopback TCP 64 B RTT `13.90` vs `94.14 µs` (`6.8×`), `busybox sh -c true` `22.82` vs `35.23 ms`, 3,000-file tree `169.75` vs `380.96 ms`.
- **Repo hygiene & cross-arch build:** Proved by `cargo xtask check` (exit 0) and `cargo clippy --target aarch64-unknown-linux-musl -p rvisor-kernel-platform --all-targets -- -D warnings` (exit 0; native arm64 runtime execution **not verified** locally, covered by `CI/Linux (arm64)`).

## Next Steps

The scrum on `#1362` gave this swath the Vivid machine core, virtio transport, console and block. Steps 1 to 4 are that work, in order; each is its own pull request.

1. **Vivid machine core (x86-64 first):**
   1. **Split `kvm/x86_64.rs`, behaviour-neutral (`#1393`, open).** ISA-neutral KVM UAPI, `kvm_ioctl` and the dirty ring move to `kvm/sys.rs` and `kvm/dirty_ring.rs` (compiled on arm64 too); x86-64 UAPI and CPUID helpers move to `kvm/x86_64/`. Proof: unchanged pass counts for `acceptance_kvm_x86_64`, `x86_64_m11_readiness` and `xsave_fp_state` on a host with `/dev/kvm`.
   2. **Owned handles.** `Kvm`, `Vm` and `RunPage` in `kvm/vm.rs`, crate-private, with `KvmPlatform` moved onto them. Proof: unchanged tests plus back-to-back `trap_cost` KVM rows.
   3. **Cross-ISA machine interface.** `VcpuFd`, `VmExit`, `Machine` and the `MachineArch` trait as settled on `#7`: the ISA owns the order of VM, vCPU and interrupt-controller creation (`build`) and of save and restore (`flush_to_guest_ram`, `save`, `restore`). x86-64 `impl` with in-kernel interrupt controller, `irqfd` and `ioeventfd`, tested in this crate with a hand-written guest payload. Needs the platform-arm64 lead's signed review.
   4. **Machine loop, virtio-mmio transport, console, block, Linux direct boot** in the new crate `rvisor-vivid`, which carries `#![forbid(unsafe_code)]` (owner approval on `#1381`). Proof: stock Linux kernel to guest exec, a committed bench with a Firecracker column on the same host, and a resume test that keeps a value in RAM and a file offset. Guest kernel and root filesystem build: `#1388`.
   5. **`JobRuntime::Vivid` `[contract]` pull request**, after the boot-to-exec proof is on `main`. Control reviews the wire change; devex renames the Python `vm` placeholder in it.
   - Joins: network's virtio-net on `NicPort` after the transport passes a frame loopback test; devex's agent over a second virtio console (`#1365`); gpu's passthrough device needs a host with both KVM and a GPU, which does not exist yet.
   - Windows and UEFI are a later proposal, after the Linux boot proof.
2. **amd64 build-variant predicate (`#1394`, open):** `x86_64_microarch_level(&CpuFeatures)` in `cpu.rs`, for control's image-build placement hook (`linux/amd64` `variant` `v1`..`v4`).
3. **Extended FP state (`#1382`):** kernel takes the storage, after `#1351` and `#1352`. This swath owes the tests: AVX and AVX-512 state surviving a mid-stream snapshot and `fork` on all three backends.
4. **Hardware-gated x86-64 milestones (`#261`):**
   - **Second nested-Intel run:** the test half passed at `97205658` on a nested Intel host with Linux 7.0 (results on `#261`). The bench half is owed, three runs each on a quiet host, recorded in `BENCHMARKS.md`.
   - **Bare-metal KVM run:** settle K2 Arrangement (a) vs (b) (`docs/designs/k2-ring0-kvm.md`), bare-metal `WRPKRU` reference numbers, and whether KVM becomes the default backend on bare-metal hosts. No bare-metal host exists yet.
   - **Production K2 (warden in KVM guest ring 0):** depends on the bare-metal KVM measurement.

## Decisions

### Made

- **The Vivid VMM is a new crate `rvisor-vivid` with `#![forbid(unsafe_code)]`; KVM and guest-memory `unsafe` stays in `rvisor-kernel-platform/src/kvm/`; Linux direct boot comes first, Windows and UEFI stay in scope (owner, `#1381`).**
- **The cross-ISA machine trait lets each ISA own creation and save/restore order (`#7`):** x86-64 KVM refuses `KVM_CREATE_IRQCHIP` once a vCPU exists and arm64 KVM refuses a vCPU once the vGIC is initialised, both observed on 2026-12-01 and recorded on `#7`.
- **Cold wardens take the TSC frequency from the KVM timing leaf when CPUID leaf `0x15` is empty (PR #1355, `849b0a24`):** Settled by the fresh-warden benchmark in `BENCHMARKS.md`.
- **Default x86-64 warden backend is `SeccompTrapPlatform` with `SeccompTrapConfig::adaptive` spin (PRs #217, #515):** Settled by `crates/rvisor-kernel-platform/BENCHMARKS.md` (`trap_cost`, `runsc_scoreboard`, `systrap_wait`). Adaptive back-off eliminates 2–10× contention regressions under CPU scarcity while keeping idle latency intact.
- **`LinuxHost::dirty_pages` uses `cachestat_hybrid` (`cachestat` + `PAGEMAP_SCAN` `vec_len = 256` + cached `< 6.7` `pread64` fallback) on `SharedMemfd`, `PAGEMAP_SCAN` on `PrivateAnon`, and `pread64` on `PrivateFile` (PRs #52, #1075):** Settled by `BENCHMARKS.md`. Preserves `PAGEMAP_SCAN` speed while guaranteeing cross-mapping and `MADV_PAGEOUT` swap correctness on `SharedMemfd`.
- **`LinuxHost` clock reads use `libc::clock_gettime` (host vDSO) with raw-syscall fallback (PR #571, #479):** Settled by `BENCHMARKS.md` (`16.3–18.0 ns` vs `112.6–136.5 ns`, `~7–8×` speedup).
- **`KvmPlatform` uses 2 MiB huge PDEs (`PDE_PS`) with live sub-2 MiB splitting and `KVM_CAP_DIRTY_LOG_RING` with legacy `KVM_GET_DIRTY_LOG` fallback (PRs #158, #653):** Settled by `BENCHMARKS.md` (`316–385×` faster map/protect/unmap and `343×` less PT RAM at 4 GiB; `4.6–23.3×` faster sparse dirty tracking via 64 KiB / 4,096-entry dirty ring, while `KVM_CLEAR_DIRTY_LOG` regressed `3–6×` and was rejected). Reopen only if bare-metal dense whole-region writes outstrip ring drains or multi-tens-of-GiB sandboxes justify 1 GiB `PDPTE_PS`.
- **Eager sparse anonymous `mmap` installation on non-KVM platforms (PR #195):** Settled by `BENCHMARKS.md` (`1.979` vs `8.751 µs/page` [`4.4×`] on `SeccompTrapPlatform`).
- **x86-64 vDSO uses `lfence; rdtsc` + shared seqlock `VvarData`, enabled in warden by default (PRs #141, #297, #1050):** Settled by `BENCHMARKS.md` (`18.5–18.6 ns` vs native `15.5–15.7 ns`, 0 traps).
- **Package K2 (Ring-0 KVM) over K1 (host-warden KVM) (PR #226):** Settled by `BENCHMARKS.md` (`24.2–26.9 ns` pure syscall floor vs K1 `8,638.5 ns`). Reopen only if KVM is dropped.
- **Production K3 syscall-site patching adopted; K4 (in-process MPK/PKU) rejected for multi-tenant hosts (PRs #253, #350, #530):** `docs/designs/k3-patching-and-k4-mpk.md`. End-to-end patched libc-shaped `getpid` reaches `236.51 ns` vs `runsc` `432.47 ns` (`cfc91f48`). K4 gives up the process boundary; reopen only for single-tenant/outer-VM deployments after a bare-metal `OSPKE=1` run and security sign-off.
- **x86-64 `SeccompTrapPlatform` thread, fork, and hot-path model (PRs #323, #503, #576, #1037, #1127, #1177):** One stub thread per running vCPU cloned by Thread 0, stacked MM + vCPU filters (standalone vCPU filter on parallel slot-0 boot), consolidated single `rw_shm_fd`, fd-cached extent maps, uncached `MapSource::Device`, `/proc`-free parallel slot-0 spawn, bounded non-blocking `DyingStubs` reap sweep, no pre-warmed idle stub pool, and sharded `spaces`/`vcpus` + atomic `kick`/`vcpu.inner` fast paths + zero-copy volatile `UserRegs` SHM handoff. Settled by `fork_cost`, `trap_cost`, `systrap_mt`, and `device_map` in `BENCHMARKS.md`.
- **Live stub descriptor handover uses zero-extra-thread MM-thread `FUTEX_WAIT` + `recvfrom(MSG_PEEK)` lifeline and 5-FD `SCM_RIGHTS` transfer (PR #1153, `live_handover` bench, #953):** Settled by `BENCHMARKS.md`: zero spawn/teardown penalty, `14 KiB` stub PSS, `0.183% core`/100 idle spaces at `lifeline = 1000 ms`, and `185.7 µs` (1 vCPU) / `318.4 µs` (4 vCPUs) live cutover.
- **Per-thread identity for syscall-site patching is the `%gs` base, validated, with fallback to the trap path (PR #350):** Reopen if Linux grows a per-thread user-readable register.
- **x86-64 `PtracePlatform` uses lazy, ref-counted, restore-on-drop tracer/vCPU/MM co-pinning instead of per-trap `rdtscp`/`getcpu` chasing (PRs #1280, #1300):** Settled by 3-round interleaved A/B in `BENCHMARKS.md` (`SYS_getpid` mean `18.48 -> 8.23 µs` [`2.25×`], p99 `51.56 -> 13.90 µs` [`3.71×`], `fault+map+resume` p50 `105.13 -> 24.57 µs` [`4.28×`], 0% post-drop regression on `SeccompTrapPlatform`), deleting ~146 lines of per-trap CPU probing.

### Open

- **K2 Arrangement (a) (hosted Rust in Ring 0 + VMEXIT on host I/O, or hybrid + shm I/O ring) vs Arrangement (b) (freestanding `#![no_std]` Ring-0 kernel + shm Host I/O Ring):** Nested AMD-V inflates VMEXIT `~7–15×` (`6,218.5 ns` K2a vs `337.4 ns` K2b on `write(2,16B)`). Settled by running `cargo bench -p rvisor-kernel-platform --bench k2_ring0` on a **bare-metal** x86-64 KVM host (Issue #261 / #229).
- **Real bare-metal hardware `WRPKRU` cost for K4:** Unavailable on WSL2/Hyper-V (`CPUID PKU=0 OSPKE=0`, `SYS_pkey_alloc = -ENOSPC`). One nested-Intel run with `ospke` (PR #431, `BENCHMARKS.md`) measured hardware `WRPKRU` at `28.6 ns` vs `507.2 ns` for the K3 prototype; single nested run, so bare-metal reference remains open (multi-tenant rejection still rests on the process boundary).
- **Where a task's extended FP state lives (`#1382`):** Signal frames carry full XSAVE across handlers on all three backends (`#466`, `#715`), but `CapturedTaskState.fp_state` in the snapshot manifest is a 528-byte `TaskFpState`, so a snapshot keeps only the FXSAVE part; `fork` is unconfirmed. Proposed on `#1382`: a variable-length per-task extension plus the `XCR0` it was captured under. The kernel lead picks the shape.
- **Guest kernel and root filesystem for the Vivid boot proof (`#1388`, devex):** where the build script lives and which kernel version the Firecracker and Modal comparisons share.
- **Ubuntu-root `workloads` setup gap (~100 ms vs minimal `busybox` `22.82 ms`):** Exposed by `cfc91f48` `rvisor-bench workloads` (matching arm64's `#1048` finding); kernel/VFS rootfs mount path, not platform trap cost.

## Traps

### Shell & tooling hazards
- **NEVER put backticks inside double-quoted strings on a command line** (for example `gh pr create --body "...\`x86_64\`..."`): bash executes the backticks as a subshell, and `x86_64` is a real Linux command (`setarch` alias) that spawns an interactive shell and hangs forever waiting on stdin. Always use `--body-file - <<'EOF'` (single-quoted heredoc delimiter) without wrapping it in `bash -c '...'` when the text contains apostrophes.
- **Wrap every command in `timeout <sec>`:** A hung stub or subprocess without a timeout can block an agent turn indefinitely.
- **Trunk Merge Queue batching (`#734`):** Never queue two PRs simultaneously that both append to the bottom of `crates/rvisor-kernel-platform/BENCHMARKS.md` or add struct fields to `OwnedRegion` in `host/linux.rs`; let one drain first to avoid batch compile/conflict evictions.
- **Public repo hygiene:** Never paste hostnames, account IDs, local worktree paths, or private notes into commits, `BENCHMARKS.md`, PRs, or issues. Always verify `cargo clippy --target aarch64-unknown-linux-musl -p rvisor-kernel-platform --all-targets -- -D warnings` after any change to `rvisor-kernel-platform` (cross-checking `rvisor-warden` locally needs `aarch64-linux-musl-gcc` for `ring`; use `CI/Linux (arm64)` for `rvisor-warden`).

### Flaky tests & runner quirks
- **`xsave_signals` on AVX2-only hosts (fixed in `#726`, `ebc4fb33`):** On hosts where `AT_MINSIGSTKSZ < 2048` (AVX2 without AVX-512), passing raw `AT_MINSIGSTKSZ` directly to `SYS_SIGALTSTACK` fails with `ENOMEM` because Linux requires `ss_size >= MINSIGSTKSZ` (`2048` on x86-64). Always clamp to `AT_MINSIGSTKSZ.max(2048)`.
- `rvisor-warden` `live_snapshot_restore::live_x86_64_clone_isolation_and_optional_kvm_snapshot_restore` (`#227`), `rvisor-kernel-task` stop-the-world tests (`#150`), and `rvisor-infra-log::raft_async_snapshot` have historically flaked intermittently.
- `cargo xtask test rvisor-warden` passes `-- --include-ignored`, which executes `#[ignore = "benchmark"]` `snapshot_runsc_bench` in **debug** mode (unoptimized 16 MiB Full snapshot hashing exceeds the guest's 180 ms sleep; it is a `--release` benchmark).

### Limits of this x86-64 WSL2 / Hyper-V host
- **Nested AMD-V KVM:** `/dev/kvm` runs nested under Hyper-V; VMEXITs are inflated `~7–15×` (`~6–8.6 µs`) and lazy nested NPT faults cost `~5.6 µs`. Never settle bare-metal KVM architecture choices here.
- **No hardware PKU/MPK:** Hyper-V masks `CPUID(7,0).ECX` (`PKU=0`, `OSPKE=0`) and `SYS_pkey_alloc(0, 0)` returns `-ENOSPC`.
- **No `ARCH_SET_CPUID`:** `arch_prctl(ARCH_SET_CPUID)` returns `-ENODEV` on AMD Zen 5 under Hyper-V (`cpu_feature_masking = false` on non-KVM backends).
- **Dual-CCD Zen 5 benchmark noise:** Shared-memory spin loops show bimodal latency (`48–63 ns` same-CCD vs `79–90 ns` cross-CCD), and concurrent builds/benchmarks ruin spreads. Commit benchmark code first, then run 3–5× quietly one benchmark at a time (or strictly interleaved A/B) and report `loadavg` / spreads truthfully.
- **`runsc` unprivileged mode:** `runsc create`/`checkpoint` rejects `--rootless`; use `runsc --rootless --network=none --platform=<systrap|kvm|ptrace> do`.

### Kernel & x86-64 implementation traps
- **LA57 CI runners (`#129` / `#146`):** `1 << 48` is canonical on 5-level paging runners; always use `1 << 60` for non-canonical `#GP` tests.
- **`F_SEAL_WRITE` on Linux < 6.13 and under concurrent `fork`/`clone` (`#194` / `#201`, `#581` / `#598`):** Serialize sealing under `INIT_LOCK`, populate via `write_all`, and reopen the sealed memfd `O_RDONLY | O_CLOEXEC` before `MAP_SHARED` mapping so `VM_MAYWRITE` is clear on pre-6.13 kernels (`Linux 6.8`).
- **Linux 6.18 `PAGEMAP_SCAN` bug (`#52`):** Cap `PAGEMAP_SCAN_VEC_LEN = 256` (`<= 512`) to avoid tail double-counting in `PAGEMAP_WALK_SIZE`.
- **KVM setup & guest TSC:** Call `KVM_GET_SUPPORTED_CPUID` + `KVM_SET_CPUID2` before Long Mode `KVM_SET_SREGS` (else `EINVAL`); fresh KVM vCPUs initialize guest TSC near `0`, so measure deltas relative to guest TSC and cross-check with host `Instant::now()`.
- **K3 dynamic patching `ucontext.rip` & probe shape:** Redirect `ucontext.rip` to `slot_resume` before `rt_sigreturn` when patching `[syscall_va .. syscall_va + 2 + post_len)`. Benchmarks of patched syscalls need the glibc `b8 imm32 0f 05` shape (gcc hoists constant syscall numbers out of loops). Before live stub export (`#1153`), unpatch all user-space trap sites back to `0x0f 0x05`.
- **systrap stub threads share `sighand`:** Unpatched `SIGSYS` + `rt_sigreturn` contends on `sighand->siglock`, flattening same-space throughput near ~1 M/s; syscall-site patching plus `#1177`'s sharded maps & zero-copy hot path reaches `9.35 Mtraps/s` same-space and `20.21 Mtraps/s` separate-space at 8 vCPUs (`systrap_mt`).
- **Never trust completions, results, or fd numbers from stub RW memory (`#323`):** MM RPCs complete only via the byte Thread 0 `pwrite64`s from sealed code into an unmapped reply memfd; `SCM_RIGHTS` always lands on fd 0.
- **KVM keeps an interrupted exception queued across `KVM_EXIT_INTR` (`#346`):** Drain `exception.injected = 1` via `KVM_GET/SET_VCPU_EVENTS` in `handle_async_exit`.
- **Single-CGU `global_asm!` labels & non-movable vCPUs:** Prefix local asm labels uniquely per backend (`.Lsystrap_*` vs `.Lspawner_*`), and always create/run/destroy `PtracePlatform` vCPUs on the same OS thread (`vcpu_thread_movable == false`).
- **Run real guests under CPU scarcity:** Static glibc guests under `target/release/rvisor-warden --run <elf> -- <args>` with `taskset -c 0` and `taskset -c 0-1` catch XSAVE, fork-cost, and spin-contention bugs that idle micro-benchmarks hide.
- **Pre-check before opening PRs:** Full 16-XMM save/restore + 16-byte stack alignment + `cld` + `CS.CPL == 3` guard before `swapgs` in Ring-0 handlers; validate guest pointer alignment and 4-level `PTE_USER` / `!PDE_PS` / `CANONICAL_USER_MAX`; never create Rust `&[u8]`/`&mut` references into shared guest/stub memory (use `addr_of!`/`addr_of_mut!` and volatile/atomic ops).

## Asked of others

### Waiting on other swaths and the orchestrator

- **kernel:** extended FP state in task tables, `fork` and snapshot manifests (`#1382`).
- **platform-arm64:** signed review of the step 3 pull request against the shape settled on `#7`.
- **devex:** where the guest kernel and root filesystem build lives, and the Firecracker column (`#1388`).
- **orchestrator:** a bare-metal x86-64 KVM host when one exists (`#261`).

### Answered or done recently

- **Closed `#953` (live stub descriptor handover):** Landed x86-64 `#1153` (`df0d37498`) + `#1218` (`d9c5aae63`); wired directly in `rvisor-warden` over `RVHO` by kernel `#1232` (`8173023e`) and gpu `#1190` (`bbc1e2ef`).
- **Closed `#1129` (`x86_64_host_info()` / `x86_64_ami_cpu_caps_mask()`):** Landed `#1042` (`841bde1db`); wired into `rvisor-worker` `Hello` / Machine Registry by control `#1186`.
- **Closed `#1161` (`[to:platform]` `BackingRegistry::dup_backing_fd` for `gpu`):** Landed `#1168` (`8c2b0bb1b`).
- **Closed `#706` (x86-64 systrap fork/spawn cost):** Landed `#1037` (`6700b98ab`) and `#1127` (`252c8c374`).
- **Closed `#437`, `#438`, `#439`, `#444` (vDSO `vvar` follow-ups):** Landed `#297` (`a6ec20b55`) and `#1050` (`a5a18e845`).
- **Closed `#365`, `#581`, `#720`, `#809`:** `MapSource::Device` (`#503`), Linux < 6.13 `F_SEAL_WRITE` (`#598`), `xsave_signals` altstack (`#726`), and kernel `cpu_snapshot.rs` x86-64 wiring (`#1083`).
- **Landed `#515` (`a00367477`), `#653` (`bc0534dad`), `#936` (`9e5ef4924`), `#1042` (`841bde1db`), `#1075` (`28e326ec8`), `#1133` (`612d4d8db`), `#1153` (`df0d37498`), `#1177` (`c38d61e25`), `#1218` (`d9c5aae63`), `#1280` (`0eeca1b55`), and `#1300` (`e53575bef`).**
