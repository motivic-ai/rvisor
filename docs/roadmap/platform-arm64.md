# `platform-arm64` Handover Roadmap

Swath scope: arm64 (`aarch64`) side of `rvisor-kernel-arch` (shared contract) and `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, arm64 vDSO, future arm64 `KvmPlatform`), plus arm64 benchmarks and Gate G1 / warden integration seams.

Host where arm64 verification ran: Apple M3 Pro (arm64, 11 cores, 18 GiB, macOS `25.1.0`, `rustc 1.100.0`) running Linux inside Docker Desktop `rvisor-dev:arm64` (`Linux 6.12.54-linuxkit #1 SMP aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `CNTFRQ_EL0 = 24 MHz`, `transparent_hugepage/enabled = [always]`, default Docker seccomp profile, no `/dev/kvm`, no `CONFIG_USERFAULTFD`, no `runsc`).

---

## State on `main`

- **A1 (`rvisor-kernel-arch`, arm64) — PR #39 (`3821a73`), Issue #20 adapted in PR #46:** Arm64 `Regs`/`FpState`/`CpuFeatures`, 4,688-byte `rt_sigframe` build/parse (`fpsimd_context`, `pstate::FORBIDDEN_MASK = 0xFFFF_FFFF_0CFF_E3FF`, `si_code > 0` `fault_address`), `mov x8, #139; svc #0` trampoline, ELF64 parser + 16B-aligned stack builder.
  - Check: `cargo test -p rvisor-kernel-arch --test acceptance_a1` -> arm64 A1 acceptance suite passes (20/20 verified at PR #39 on macOS + Linux 6.12 arm64 Docker; post-#46 exact test count not re-run locally, verified green on `CI/Linux (arm64)`).
- **R3 (`rvisor-kernel-platform`: `LinuxHost`, `PortableHost`, `BackingRegistry`, arm64 `PtracePlatform`) — PR #40 (`6493af3`), Issue #20 adapted in PR #46, `PAGEMAP_SCAN` in PR #52, `MADV_NOHUGEPAGE` fix in PR #208 (`d38b67b`):** Zero-external-dep raw `svc #0` Linux `Host`, `BackingRegistry` fd pinning, `PAGEMAP_SCAN` + batched `pread64` fallback, `MADV_NOHUGEPAGE` on `alloc_region`/`map_readonly_private` (fixes 512x dirty-page inflation under `THP=always`), and arm64 `PTRACE_SYSEMU` backend with `x7` recovery + unconditional `NT_ARM_SYSTEM_CALL = -1`.
  - Check (Linux 6.12 arm64 Docker): `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 180 cargo test -p rvisor-kernel-platform`
  - Expected: `32 passed, 0 failed, 2 ignored` (`lib`: 4/4 incl. `dirty_pages_pread64_fallback_matches_live_pagemap_scan_byte_for_byte`, `acceptance_r3`: 6/6, `r3_edge_cases`: 11/11 + 1 bench ign, `acceptance_k5_vdso`: 9/9 + 1 bench ign, `acceptance_k5_vdso_x86_64`: 2/2).
- **K5 (`rvisor-kernel-platform`: arm64 ELF64 vDSO + seqlock `vvar`) — PR #82 (`b586417`):** Rule H2 layout inside `ARM64_LAYOUT.vdso_reserved` (Page 0 trampoline, Page 1 unmapped guard, Page 2 `ARM64_VVAR_PAGE`, Page 3 `ARM64_VDSO_PAGE`), 64B `VvarData` + `VvarUpdater` (`from_restored_raw`, `freeze_for_snapshot`, `set_fallback_required`), 4 KiB `linux-vdso.so.1` (`__kernel_rt_sigreturn`, `__kernel_clock_gettime`, `__kernel_clock_getres`, `__kernel_gettimeofday`).
  - Check (tests): `cargo xtask linux-test rvisor-kernel-platform acceptance_k5_vdso` -> `9 passed, 0 failed` (1 bench ignored; 10/10 with `--include-ignored`).
  - Check (bench, `--release`): `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 120 cargo test --release -p rvisor-kernel-platform --test acceptance_k5_vdso bench_k5_arm64_vdso_vs_ptrace_vs_native -- --ignored --nocapture` -> guest vDSO `22.53-22.60 ns/call` (0 traps) vs native kernel vDSO `18.96-18.98 ns/call` vs `PtracePlatform` `svc #0` `111.30-111.91 us/call` (`~4,940x-4,953x`, recorded in `crates/rvisor-kernel-platform/BENCHMARKS.md`, section "Package K5: Arm64 vDSO & `vvar`").
- **Arm64 `dirty_pages` benchmark (`benches/dirty_pages.rs`):** Works on arm64 Linux after PR #208.
  - Check: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 120 cargo bench -p rvisor-kernel-platform --bench dirty_pages` -> single run at `65bec7c`: `64 MiB PrivateAnon 0%_clean` `PAGEMAP_SCAN` `0.6 us` vs `pread64` `60.0 us` (`102.29x`); `64 MiB SharedMemfd 0%_clean` `1.0 us` vs `57.2 us` (`58.17x`); `UFFD_FEATURE_WP_ASYNC unavailable on this kernel (errno 1)`. (5-run spread not yet recorded in `BENCHMARKS.md`.)
- **K3 (`SeccompTrapPlatform`, arm64) — PR #77 (`c8d35cd`):** merged; `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 cargo test -p rvisor-kernel-platform` -> 49 passed, 0 failed, 2 ignored (run at `c8d35cd`). Native arm64 numbers (rented Neoverse-V1 VM, kernel 7.0, no outer seccomp): syscall trap p50 `2.36 µs`, page fault `8.50 µs` (5 runs, `BENCHMARKS.md`).
- **Gate G1 end-to-end on arm64 `PtracePlatform`:** Verified passing on `main` (`b485e69`) in `rvisor-dev:arm64` after rebuilding fixtures (`cargo xtask fixtures --arch arm64`):
  - `cargo test -p rvisor-kernel-sys` -> `40 passed, 0 failed` (incl. live `r6_deliver_handler_without_sa_restorer_uses_rule_h2_trampoline` in `0.09s`).
  - `cargo test -p rvisor-warden` -> `17 passed, 0 failed` (`acceptance_r8` 2/2 in `0.45s`, `warden_cli_and_control` 9/9 in `0.56s`, unit 6/6).
  - `cargo test -p rvisor-conformance --test acceptance_i1` -> `2 passed, 0 failed` (`i1_gate_g1_spinloop_end_to_end`, `i1_gate_g1_raw_sigaction_trampoline_end_to_end`).
- **Swath handbook (`docs/swaths/platform-arm64.md`) — PR #65 (`362dfbb`):** Merged on `main`, covers A1 + R3; stale for K5, PR #208, and K3.

---

## In flight

1. **PR #77 — branch `platform-arm64-k3` (`eb21a8e`, worktree `rvisor-worktrees/platform-arm64-k3`, clean working tree, pushed):**
   - **What:** Package K3 — hardened Linux arm64 `SeccompTrapPlatform` (zero-ptrace), full Issue #20 object-safe `Platform` parity, strict parity with x86-64 PR #180 + PR #201 (two-thread MM/vCPU split, sealed `code_memfd` via `write_all`, `O_RDONLY` `MmReqPage`, `SCM_RIGHTS` without `CLONE_FILES`, dual exact-IP BPF filters defeating TBI0 tagged-PC bypasses, `KICK_SIG = 64` + `SA_RESTART` + `rt_sigtimedwait` drain loop, hybrid `SECCOMP_RET_TRAP | tag` + `SECCOMP_RET_USER_NOTIF` with monotonic `u64` token `NotifWatcherShared` for `-514`/`-516` + arbitrary 64-bit `x0`, lazy FP, `pidfd_open`/`pidfd_send_signal` + `reap_lock`), `tests/acceptance_systrap_arm64.rs` (11 tests), arm64 `benches/trap_cost.rs`, and 5-run post-hardening `BENCHMARKS.md` (`1.21 us` p50 syscall trap, `4.83 us` p50 4 KiB page-fault round trip).
   - **Build/Pass:** Verified locally in `rvisor-dev:arm64`: **49/49** `cargo test -p rvisor-kernel-platform` passed (`acceptance_systrap_arm64` 11/11), `RUSTFLAGS="-C codegen-units=1"` clean, `clippy` clean on Linux arm64 / macOS / x86-64 musl, `rustfmt` clean. GitHub Actions CI on `eb21a8e`: `CI/Linux (x86_64)` green (`4m50s`), `CI/Linux (arm64)` was still running at handover (previous commit `d641fd5` was green on both runners).
   - **Review findings unanswered:** None. Independent non-author adversarial reviewer (`1f3d01ec`) issued **APPROVE** on `eb21a8e` after all 6 round-1 findings (1 Blocker, 2 Majors, 1 Minor, 2 Nits) were fixed and verified.
   - **What is left:** Confirm `CI/Linux (arm64)` green on `eb21a8e`, merge PR #77 into `main`, and remove the `platform-arm64-k3` worktree.

2. **PR #214 (Draft) — branch `platform-arm64-scoreboard` (`bfde7e0`, worktree `rvisor-worktrees/platform-arm64-scoreboard`, clean working tree, pushed):**
   - **What:** Arm64 support for the freestanding 6-syscall guest `benches/guests/scoreboard_guest.c` (`3,456` bytes, compiles warning-free under `-Wall -Wextra -Werror` with top-level `__asm__` `_start`), `benches/runsc_scoreboard.rs` (`arch_ops` shared between `x86_64` and `aarch64`), and `benches/trap_cost.rs` (`PtracePlatform` baseline only — predates PR #77's `trap_cost.rs` with `SeccompTrapPlatform`).
   - **Build/Pass:** Builds and passes cleanly; GitHub Actions CI is **GREEN** on both `CI/Linux (arm64)` (`5m21s`) and `CI/Linux (x86_64)` (`4m31s`). Verified `scoreboard_guest` executes end-to-end under both `runsc_scoreboard` (`PtracePlatform`) and full `rvisor-warden --run` (`noop` rc=0, `syscall` `112.49 us`, `pagefault` `313.69 us/page` on `PtracePlatform`).
   - **Review findings unanswered:** Not yet independently reviewed (Draft).
   - **What is left:** After PR #77 merges, merge `origin/main` into `platform-arm64-scoreboard` (keeping PR #77's `benches/trap_cost.rs` which already includes `SeccompTrapPlatform`), add arm64 `SeccompTrapPlatform` (`spin_ns=50us` and `spin_ns=0`) to `benches/runsc_scoreboard.rs`, run 5 back-to-back `--release` invocations of `runsc_scoreboard` and `dirty_pages` on an idle Docker VM, fold `BENCHMARKS_VDSO.md` into `BENCHMARKS.md` (and delete duplicate `BENCHMARKS_VDSO.md`), obtain independent non-author review, and merge.

3. **Branch `lead-platform-arm64` (`b485e69`, worktree `rvisor-worktrees/lead-platform-arm64`, clean working tree):**
   - **What:** Fast-forwarded copy of `origin/main` (`b485e69`), zero local commits ahead of `origin/main`, zero uncommitted changes.

4. **PR #247 (this handover PR) — branch `platform-arm64-roadmap` (worktree `rvisor-worktrees/platform-arm64-roadmap`):**
   - **What:** `docs/roadmap/platform-arm64.md` only.

---

## Next steps, in order

1. **Merge PR #77 (`platform-arm64-k3`, Package K3 — arm64 `SeccompTrapPlatform`)**
   - **Goal:** Land the already-approved hardened arm64 `SeccompTrapPlatform` and arm64 `benches/trap_cost.rs` onto `main` and remove the `platform-arm64-k3` worktree.
   - **Touches:** Already complete in PR #77 (`crates/rvisor-kernel-platform/src/{lib.rs,sys/aarch64.rs,systrap/{mod,arm64}.rs}`, `tests/acceptance_systrap_arm64.rs`, `benches/trap_cost.rs`, `BENCHMARKS.md`).
   - **Done when:** `gh pr checks 77` reports `CI/Linux (arm64)` and `CI/Linux (x86_64)` green, `gh pr merge 77 --merge --delete-branch` succeeds, and on `main` `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 180 cargo test -p rvisor-kernel-platform` prints `49 passed; 0 failed`.
   - **Depends on:** Nothing (independent non-author `APPROVE` already posted on `eb21a8e`).
   - **Size:** `small`.

2. **Finish, review, and merge PR #214 (`platform-arm64-scoreboard` — Issue #200 arm64 scoreboard & consolidated `BENCHMARKS.md`)**
   - **Goal:** Wire arm64 `SeccompTrapPlatform` (`spin_ns=50us` and `spin_ns=0`) into `benches/runsc_scoreboard.rs`, record 5-run arm64 `runsc_scoreboard` and `dirty_pages` medians + spreads in `BENCHMARKS.md`, and fold `BENCHMARKS_VDSO.md` into `BENCHMARKS.md`.
   - **Touches:** `crates/rvisor-kernel-platform/benches/guests/scoreboard_guest.c`, `crates/rvisor-kernel-platform/benches/runsc_scoreboard.rs`, `crates/rvisor-kernel-platform/BENCHMARKS.md`, delete `crates/rvisor-kernel-platform/BENCHMARKS_VDSO.md`. (Keep PR #77's `benches/trap_cost.rs` on merge.)
   - **Done when:** Independent non-author `APPROVE`, CI green on arm64 + x86-64, and `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 180 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard` prints all 3 columns (`native Linux`, `runsc` [detected or explicitly marked unavailable], `rvisor SeccompTrap (spin_ns=50us)`, `rvisor SeccompTrap (spin_ns=0)`, `rvisor PtracePlatform`) with exit 0.
   - **Depends on:** Step 1 (PR #77).
   - **Size:** `small`.

3. **Wire arm64 `SeccompTrapPlatform` into `rvisor-warden` and `rvisor-kernel-sys` Gate G1 tests (Issue #172 seam PR for `kernel` review)**
   - **Goal:** Enable arm64 `SeccompTrapPlatform` as the Linux `aarch64` default in `rvisor-warden` (`PlatformBackend::{Auto, SeccompTrap, Ptrace}` + `RVISOR_PLATFORM` selection, mirroring x86-64 PR #217), add arm64 `SeccompTrapPlatform` coverage alongside `PtracePlatform` in `rvisor-kernel-sys` live tests, and measure end-to-end `rvisor-warden --run` on arm64 `SeccompTrapPlatform`.
   - **Touches:** `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden/tests/acceptance_r8.rs`, `crates/rvisor-kernel-sys/tests/{common/mod.rs,acceptance_r6_delivery.rs,acceptance_r7a.rs}`. (Cross-swath into `kernel`: open PR for `kernel` lead review; do not self-merge.)
   - **Done when:** Inside `rvisor-dev:arm64` (`timeout 180`), `cargo test -p rvisor-kernel-sys`, `cargo test -p rvisor-warden` (verified with both `RVISOR_PLATFORM=systrap` and `RVISOR_PLATFORM=ptrace`), and `cargo test -p rvisor-conformance --test acceptance_i1` all exit 0 with 0 failures, AND `cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/linux-arm64/release/rvisor-warden` completes cleanly on arm64 `SeccompTrapPlatform`.
   - **Depends on:** Step 1 (PR #77) and PR #217 (coordinate with `kernel` on Issue #172 to avoid conflicts in `rvisor-warden/src/runtime.rs`).
   - **Size:** `medium`.

4. **Measure true 3-column arm64 scoreboard (`native | runsc | rvisor-warden`) and `UFFD_FEATURE_WP_ASYNC` on rented native arm64 Linux (Issues #14, #200, #229)**
   - **Goal:** Replace empty `runsc` and `UFFD_FEATURE_WP_ASYNC` cells on arm64 with same-machine, same-run numbers on a native 4-vCPU arm64 Linux host with `runsc` and `CONFIG_USERFAULTFD` (available now per Issue #229).
   - **Touches:** Comment on Issue #14 requesting the rented run (exact commands below); then commit verbatim output to `crates/rvisor-kernel-platform/BENCHMARKS.md` (and `crates/rvisor-bench/BENCHMARKS.md` with `devex`).
   - **Done when:** On a native arm64 Linux >= 6.10 host with `runsc` installed, `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard`, `cargo bench -p rvisor-kernel-platform --bench trap_cost`, `cargo bench -p rvisor-kernel-platform --bench dirty_pages`, and `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` all print non-empty `native`, `runsc --platform=systrap`, `runsc --platform=ptrace`, and `rvisor` columns (plus `UFFD_FEATURE_WP_ASYNC` rows), and verbatim 5-run medians + spreads are committed in `BENCHMARKS.md`.
   - **Depends on:** Steps 2 and 3; Issue #229 orchestrator run.
   - **Size:** `small`.

5. **Wire K5 arm64 vDSO into `rvisor-kernel-sys` / `rvisor-warden` (M2/M3/M7 seam PR for `kernel` review)**
   - **Goal:** Map `ARM64_VVAR_PAGE` + `ARM64_VDSO_PAGE` via `install_arm64_vdso`, emit `AT_SYSINFO_EHDR = ARM64_VDSO_PAGE` in `load_static_elf64`, periodically recalibrate via `VvarUpdater::calibrate_from_host`, and hook `freeze_for_snapshot` / `from_restored_raw` + `bump_clone_generation` into M3 snapshot/restore/clone.
   - **Touches:** `crates/rvisor-kernel-sys/src/elf.rs`, `crates/rvisor-warden/src/runtime.rs`, `crates/rvisor-warden-snapshot` (hooks), plus a live arm64 test in `rvisor-kernel-sys`. (Cross-swath: open for `kernel` lead review.)
   - **Done when:** A live arm64 static musl or freestanding guest calling `clock_gettime(CLOCK_MONOTONIC)` through `AT_SYSINFO_EHDR` under `rvisor-warden` executes 10,000 calls with 0 `SYS_clock_gettime` exits, and snapshot/restore across a shifted `CNTVCT_EL0` preserves monotonic time.
   - **Depends on:** Step 3 (and PR #170 / M3 snapshot hooks).
   - **Size:** `medium`.

6. **Refresh `docs/swaths/platform-arm64.md` and close/update Issues #7, #172, #200**
   - **Goal:** Bring the swath handbook up to date with merged K5 (PR #82), PR #208, K3 (PR #77), PR #214, and arm64 Gate G1 `SeccompTrapPlatform` status.
   - **Touches:** `docs/swaths/platform-arm64.md`.
   - **Done when:** PR touching `docs/swaths/platform-arm64.md` is reviewed and merged with CI green, and every command/number matches `BENCHMARKS.md`.
   - **Depends on:** Steps 1–3.
   - **Size:** `small`.

7. **Concurrent multi-vCPU threads in `SeccompTrapPlatform` (unblocks M2 `F7` multi-threaded guests: Go, Python, Rust threads)**
   - **Goal:** Extend the hardened 2-thread stub (`Thread 0 MM` + `Thread 1 vCPU`) so multiple vCPUs in one `SpaceId` execute concurrently across cores without serializing on `stub.rpc_lock` (while preserving separate MM vs vCPU seccomp filters, RO `MmReqPage`, and `KICK_SIG = 64` isolation). Coordinate symmetrically with `platform-x86` on Issue #7.
   - **Touches:** `crates/rvisor-kernel-platform/src/systrap/{arm64.rs,x86_64.rs}`, `crates/rvisor-kernel-platform/tests/acceptance_systrap_arm64.rs`.
   - **Done when:** A live test in `acceptance_systrap_arm64` runs vCPU 0 spinning on an atomic flag in guest memory while vCPU 1 in the **same** `SpaceId` writes the flag concurrently on another host thread, completing without kicking vCPU 0; all existing security tests stay green.
   - **Depends on:** Step 1; coordinate on Issue #7 with `platform-x86`.
   - **Size:** `medium`.

8. **K3 syscall-site patching experiment & M7 application scoreboard (K3/K7)**
   - **Goal:** Benchmark patching frequent `svc #0` call sites to jump to an in-stub trampoline against plain `SECCOMP_RET_TRAP` on arm64 (keeping snapshots unpatched per Hazard B:F7.2), and run M7 microbenchmarks + applications (Python/Node startup, SQLite, Redis, nginx) vs native and `runsc` on native arm64 Linux.
   - **Touches:** `crates/rvisor-kernel-platform/src/systrap/arm64.rs`, `crates/rvisor-kernel-platform/BENCHMARKS.md`, `crates/rvisor-bench/`.
   - **Done when:** Reproducible bench committed comparing unpatched vs patched arm64 `SeccompTrapPlatform` (keep only if speedup justifies complexity) and M7 arm64 3-column application numbers committed.
   - **Depends on:** Steps 3, 4, 7, and M2 (`F5` dynamic ELF / `W3` syscalls).
   - **Size:** `large`.

9. **Arm64 host-mode KVM backend (Package K1)**
   - **Goal:** Implement `crates/rvisor-kernel-platform/src/kvm/arm64.rs` mirroring `kvm/x86_64.rs` (`KVM_CREATE_VM`, 48-bit 4-level stage-1 guest page tables with 2 MiB block descriptors, fixed guest-physical memslots, minimal EL1 exception vector table leaving to EL2/host via HVC/MMIO, dirty-log translation to `(RegionId, page_offset, page_count)`).
   - **Touches:** `crates/rvisor-kernel-platform/src/{kvm/{mod,arm64}.rs,lib.rs}`, `tests/acceptance_kvm_arm64.rs`, `benches/{trap_cost,runsc_scoreboard}.rs`, `BENCHMARKS.md`.
   - **Done when:** On a bare-metal arm64 Linux host with `/dev/kvm`, `cargo test -p rvisor-kernel-platform --test acceptance_kvm_arm64` passes all tests and `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard` reports non-empty `rvisor KvmPlatform` vs `runsc --platform=kvm` columns.
   - **Depends on:** Rented bare-metal arm64 Linux with `/dev/kvm` (Issue #14 & Issue #229 quota increase).
   - **Size:** `large`.

10. **Arm64 ring-0 KVM (Package K2) and M10 device mapping (`MapSource::Device`)**
    - **Goal:** Follow `platform-x86`'s PR #226 K2(a)/K2(b) design and benchmark methodology on arm64 bare-metal KVM once K1 lands; implement `MapSource::Device` in arm64 `SeccompTrapPlatform` / `KvmPlatform` when M10 D2 lands.
    - **Touches:** `crates/rvisor-kernel-platform/src/{kvm/,systrap/arm64.rs}`.
    - **Done when:** K2(a) vs K2(b) arm64 prototype numbers settled in `BENCHMARKS.md` on bare-metal arm64 KVM; `MapSource::Device` passes M10 D2 acceptance tests.
    - **Depends on:** Step 9, PR #226 K2 decision, Issue #229 bare-metal KVM / M10 D2.
    - **Size:** `large`.

---

## Decisions

### Made

1. **`PtracePlatform`: unconditional `PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL, &-1i32)` before the `x7` recovery signal-delivery stop.**
   - **Settled by:** `crates/rvisor-kernel-platform/BENCHMARKS.md` -> *"rvisor-kernel-platform Benchmarks (Package R3)"* (`74bf2d4`, Linux 6.12 arm64 Docker): unconditional `105.89 us` avg / `108.50 us` p50 vs conditional `110.83 us` avg / `108.67 us` p50 (`-4.94 us` avg, avoids extra 272B `NT_PRSTATUS` read and eliminates restart-errno branching).
   - **Would reopen:** Only if a Linux arm64 kernel breaks `NT_ARM_SYSTEM_CALL = -1` semantics (not observed on Linux 6.12).

2. **`SeccompTrapPlatform`: spin-then-futex (`SeccompTrapConfig::DEFAULT_SPIN_NS = 50_000`) over pure futex (`spin_ns = 0`).**
   - **Settled by:** `crates/rvisor-kernel-platform/BENCHMARKS.md` (PR #77 `eb21a8e` -> *"Arm64 SeccompTrapPlatform vs PtracePlatform (`trap_cost`)"*, 5-run median at `8ff9608`): `1.21 us` p50 (`1.17-1.21`) vs `37.58 us` p50 (`31.1x` faster on syscalls) and `4.83 us` p50 vs `80.29 us` p50 (`16.6x` faster on 4 KiB page-fault round trips).
   - **Would reopen:** High overcommit / multi-tenant CPU density benchmarks showing 50 us busy-spin degrades tail latency when vCPU count >> host cores; `SeccompTrapConfig::with_spin_ns` already exposes tuning.

3. **`SeccompTrapPlatform`: two-thread hardened stub (Thread 0 MM-only with RO `MmReqPage` + `SCM_RIGHTS` + sealed `code_memfd` via `write_all`; Thread 1 vCPU-only with lazy FP via `CMD_GET_FP`/`CMD_SET_FP` and hybrid `SECCOMP_RET_TRAP | tag` + `SECCOMP_RET_USER_NOTIF`).**
   - **Settled by:** Cross-arch security audit parity with x86-64 PR #180 + PR #201 plus PR #77 `BENCHMARKS.md` (`8ff9608`): removing hot-path 528B NEON copy improved syscall trap p50 from `1.38-1.42 us` (pre-hardening `633d566`) to `1.21 us` (`1.17-1.21 us`) while eliminating `CLONE_FILES`, guest MM RPC forgery, TBI0 tagged-PC bypasses, and silent 64-bit `x0` clobber on `-514`/`-516`.
   - **Would reopen:** Multi-threaded guest workloads (`F7`) requiring true concurrent multi-vCPU execution within one `SpaceId` (Next Step 7 extends Thread 1 to a vCPU thread pool while keeping all PR #180/#201 invariants).

4. **`LinuxHost::dirty_pages`: `PAGEMAP_SCAN` fast path for `SharedMemfd` and `PrivateAnon`, batched `pread64` for `PrivateFile`, plus `MADV_NOHUGEPAGE` on `alloc_region` and `map_readonly_private`.**
   - **Settled by:** `crates/rvisor-kernel-platform/BENCHMARKS.md` -> *"Linux Dirty-Page Scanning"* (x86-64 Linux 6.18) and arm64 Linux 6.12 `dirty_pages` run at `65bec7c` (PR #208): `PAGEMAP_SCAN` is `102.3x` faster on clean 64 MiB `PrivateAnon` (`0.6 us` vs `60.0 us`) and `58.2x` faster on clean 64 MiB `SharedMemfd` (`1.0 us` vs `57.2 us`), while `PrivateFile` `100%_dense` is faster on `pread64` (`0.84x` on `PAGEMAP_SCAN`). `MADV_NOHUGEPAGE` fixes 512x THP inflation under `THP=always`.
   - **Would reopen:** Linux 6.10+ arm64 `UFFD_FEATURE_WP_ASYNC` incremental write-protect benchmarks (once measured on native arm64 Linux with `CONFIG_USERFAULTFD`).

5. **K5 arm64 vDSO: single-cache-line 64B `VvarData`, `udiv`/`msub` conversion, fake address dependency + `dmb ishld` seqlock (zero stack accesses), Rule H2 Page 1 unmapped guard (`vvar` = Page 2, `vdso` = Page 3).**
   - **Settled by:** `crates/rvisor-kernel-platform/BENCHMARKS.md` -> *"Package K5: Arm64 vDSO & `vvar`"* (`641e09a`, 2 runs, Linux 6.12 arm64 Docker): `22.53-22.60 ns/call` (`+3.6 ns` vs native Linux kernel vDSO `18.96-18.98 ns`, `~4,940x-4,953x` faster than `PtracePlatform` `svc #0`, `10.3x` faster than raw native Linux `svc #0` at `233 ns`), all 4 `__kernel_*` routines fit in 476 bytes inside one 4 KiB page.
   - **Would reopen:** If `CLOCK_BOOTTIME` or vDSO `getrandom` (Linux 6.11+/glibc 2.41+) shows up as a hotspot in M7 application profiles.

### Open

1. **Arm64 `SeccompTrapPlatform` vs `runsc --platform=systrap` and `rvisor-warden` end-to-end 3-column gap.**
   - **Settled by:** Running `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard` and `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` on rented native arm64 Linux with `runsc` installed (Next Step 4).
2. **Arm64 `UFFD_FEATURE_WP_ASYNC` incremental dirty-page tracking vs non-destructive `PAGEMAP_SCAN`.** Measured on a rented native arm64 VM (issue #14, `BENCHMARKS.md` -> *"Native arm64 Linux"*): non-destructive `PAGEMAP_SCAN` stays; WP_ASYNC re-arm costs ~16–17 µs per dirty page there (vs ~0.27 µs/page on x86-64) plus ~1.1 µs per first write. Still open: what causes the arm64 re-arm cost (both measured machines are VMs).
   - **Settled by:** the same `dirty_pages` bench on bare-metal arm64 (issue #229 quota).
3. **Eager sparse `mmap` installation vs lazy 4 KiB demand faulting in `rvisor-kernel-mm` / `rvisor-warden` on arm64.**
   - **Settled by:** Comparing `lazy_pf` vs `eager_mmap` in `runsc_scoreboard` on arm64 `SeccompTrapPlatform` (on arm64 `PtracePlatform`, eager already dropped `mmap+pf` from `155.52 us/page` to `1.52 us/page`, `102x`) and measuring `rvisor-warden` RSS + `pagefault` cost with `kernel` swath.
4. **K3 arm64 `svc #0` syscall-site patching (gVisor-style trampoline rewrite) vs plain `SECCOMP_RET_TRAP`.**
   - **Settled by:** Same-machine arm64 benchmark of patched vs unpatched `SeccompTrapPlatform` on syscall-heavy workloads (Next Step 8).
5. **Arm64 KVM host-mode (K1) vs ring-0 K2(a) vs K2(b) and `runsc --platform=kvm`.**
   - **Settled by:** Bare-metal arm64 Linux `/dev/kvm` trap-cost and 2 MiB block-mapping benchmarks once Issue #229 bare-metal KVM quota is granted (Next Steps 9–10).
6. **Outer container `SECCOMP_RET_ERRNO` interaction with `USER_NOTIF` slow path.**
   - **Settled by:** Operational decision on whether production arm64 workers run `rvisor-warden` without an outer `SECCOMP_RET_ERRNO` filter (normal bare-metal/VM workers have `Seccomp_filters == 0`, so `USER_NOTIF` is never preempted; only Docker default seccomp / K8s `RuntimeDefault` preempts `USER_NOTIF` on container-blocked syscall numbers when `args[0]_lo in {-514, -516}` AND `args[0]_hi not in {0, 0xFFFF_FFFF}`).

---

## Traps

- **Backticks inside double-quoted shell strings (`gh ... --body "..."`):** The shell executes backticked tokens as commands before invoking `gh` (for example `x86_64` is a real Linux command that hangs waiting on stdin forever, and backticked `cargo xtask check` actually runs cargo). ALWAYS pass bodies via `--body-file` or a single-quoted heredoc `<<'EOF'`.
- **Unbounded `docker run` / C probe hangs:** A C probe without `timeout` inside `docker run` once hung for 10.5 hours until the 12-hour tool limit killed the run (and an orphaned `strace` container from `step-0` held one Docker VM core at 100% for 13 hours, tainting benchmarks). ALWAYS wrap every container command with `docker run --rm --init ... timeout <secs> ...`, verify `docker ps` is clean of your own containers before measuring benchmarks, and never touch a container you did not start.
- **Stale `target/fixtures/aarch64-linux-musl/*` binaries:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/spinloop-raw-sigaction` if present without checking mtime; a pre-PR-#34 binary lacks `ready\n` and causes `r6_deliver_handler_without_sa_restorer_uses_rule_h2_trampoline` to hang until the 10 s timeout. Run `cargo xtask fixtures --arch arm64` after pulling `fixtures/*.rs` changes.
- **Linux 6.12 Docker `transparent_hugepage/enabled = [always]`:** Any `MAP_PRIVATE | MAP_ANONYMOUS` mapping `>= 2 MiB` without `MADV_NOHUGEPAGE` faults entire 2 MiB THPs on 1-byte writes (inflating `dirty_pages` 512x; fixed in `LinuxHost` by PR #208). Note that native Linux `scoreboard_guest pagefault 1024` still benefits from `THP=always` on this VM (`0.215 us/page`) — disclose `THP=always` in arm64 benchmark notes.
- **Host / Docker VM limits (Apple M3 Pro):** macOS host has 16 KiB pages and 128B cache lines; `rvisor-warden-gpuio` does not compile on macOS, so run workspace `cargo xtask check` inside `rvisor-dev:arm64` Docker rather than natively on macOS. The Docker VM (`6.12.54-linuxkit`) has 11 vCPUs, 7.7 GiB RAM (+ 1 GiB swap — parallel heavy cargo builds can hit exit 137 OOM), no `/dev/kvm`, no `CONFIG_USERFAULTFD` (`UFFD_FEATURE_WP_ASYNC` returns `EPERM`), no arm64 soft-dirty, no `runsc`, and Docker's default seccomp profile (`Seccomp_filters: 1`).
- **Arm64 Linux `do_signal()` truncates `x0` to 32-bit `int`:**
  - On `PTRACE_SYSEMU`, `x7` is clobbered to `0` at syscall-enter; recovering `x7` via signal-delivery invokes `do_signal()`, which falsely rewinds `pc -= 4` or clobbers `x0 = -EINTR` / `x8 = 128` unless `NT_ARM_SYSTEM_CALL = -1` is set unconditionally.
  - On `SECCOMP_RET_TRAP`, ANY 64-bit `x0` whose low 32 bits are `-514` (`0xFFFF_FDFE`) or `-516` (`0xFFFF_FDFC`) — including valid user pointers like `0x0000_7EFD_FFFF_FDFC` in the first top-down `mmap` page below `ARM64_LAYOUT.default_mmap_top` — is unconditionally overwritten to `-4 (-EINTR)` by `do_signal()`. Fixed in PR #77 via hybrid `SECCOMP_RET_TRAP | tag` (for `hi in {0, 0xFFFF_FFFF}`) + `SECCOMP_RET_USER_NOTIF` (for arbitrary `hi`).
- **Stacked seccomp precedence under Docker default seccomp:** Linux selects `min(filter_actions)`: `SECCOMP_RET_TRAP (0x30000) < SECCOMP_RET_ERRNO (0x50000) < SECCOMP_RET_USER_NOTIF (0x7fc00000)`. Inside Docker default seccomp, outer `SECCOMP_RET_ERRNO(EPERM)` preempts `USER_NOTIF` on container-blocked or negative syscall numbers.
- **Signal priority (`SIGUSR1` vs `SIGSEGV`/`SIGSYS`):** Linux `next_signal()` dequeues signals in ascending order `1..=64`. Using `SIGUSR1 (10)` for `kick()` preempts synchronous `SIGSEGV (11)` and `SIGSYS (31)`, leaking stale traps across runs. Always use `KICK_SIG = 64` (`SIGRTMAX`) with `SA_RESTART` and drain with looped `rt_sigtimedwait`.
- **glibc 2.35+ `rseq` inheritance across `clone`:** Spawning stub children from `std::thread::spawn` inherits glibc's TLS `rseq` pointer; unmapping inherited warden VMAs then triggers `SIGSEGV (SI_KERNEL)`. Always spawn stubs from a raw `SYS_CLONE` spawner thread with `CLONE_SETTLS(0)` (`rseq == NULL`) and all signals masked.
- **GCC on aarch64 ignores `__attribute__((naked))`:** Defining `_start` in C with `__attribute__((naked))` emits a warning and can emit a stack prologue shifting `sp` (`argc`/`argv`). Use top-level `__asm__(".global _start\n...")` on aarch64 (fixed in PR #214 `scoreboard_guest.c`).
- **Recurring review findings across K3 / K5 / R3 (check on every new PR):**
  - **Rust aliasing UB on IPC/shared memory:** Never form `&Shm` / `&mut Shm` or `&[u8; 4096]` over shared/interior-mutable pages; use `UnsafeCell` or raw-pointer `&raw const`/`&raw mut` + volatile + `raw_atomic`, and wrap `VvarPage` in `Arc` *before* taking raw pointers.
  - **`F_SEAL_WRITE` `EBUSY` race (PR #201):** Populate sealed `code_memfd` via `sys::write_all` under `Mutex` + `OnceLock`, never `mmap(MAP_SHARED | PROT_WRITE)` + `munmap` (concurrent `fork`/`clone` inherits `i_mmap_writable > 0`).
  - **FD-reuse ABA in `epoll` watchers:** Never key `epoll_event.data` or watcher maps by raw OS `fd`; use monotonic `u64` tokens and unregister *before* killing/reaping children.
  - **TBI0 tagged PCs on ARMv8.0-8.2:** Always check exact `ip_hi == stub_hi` (`JEQ`) in seccomp BPF and mask/check tag bits (`bit 55`) when rejecting `stub_reserved` PCs.
  - **Inline asm `options(nomem)` on `isb; mrs cntvct_el0`:** Omit `nomem` so LLVM cannot reorder surrounding loads/stores across the counter sample.
  - **Single-CGU `global_asm!` label collisions:** Prefix all local labels uniquely per module (`.Lst_arm64_...`) and verify with `RUSTFLAGS="-C codegen-units=1"`.
  - **Live M3 Pro ARMv8.6-A EL0 `pstate`:** Includes `SSBS` (bit 12, `0x6000_1000`); keep `pstate::FORBIDDEN_MASK = 0xFFFF_FFFF_0CFF_E3FF` (rejecting `SS_BIT` bit 21, non-EL0t modes, `MODE32`, `DAIF`, `RES0`).
- **Unrelated workspace CI flakes:** Issue #149 (raft cluster test) and Issue #150 (two `rvisor-kernel-task` stop-the-world tests) can fail intermittently in workspace runs; re-run if hit outside `rvisor-kernel-platform`.

---

## Asked of others

### Waiting on other swaths / owner

- **`kernel` swath (Issue #172, PR #217):** Review and merge PR #217 (which wires `PlatformBackend::{Auto, SeccompTrap, Kvm, Ptrace}` into `rvisor-warden`), then review our follow-up arm64 seam PR (Next Step 3) enabling `SeccompTrapPlatform` as the Linux `aarch64` default in `rvisor-warden` and adding arm64 `SeccompTrapPlatform` live tests in `rvisor-kernel-sys`, plus K5 vDSO integration (Next Step 5).
- **`devex` swath (Issue #200):** Wire the freestanding 6-syscall guest pattern from `crates/rvisor-kernel-platform/benches/guests/scoreboard_guest.c` (x86-64 + arm64 once PR #214 merges) into `crates/rvisor-bench/src/runtime.rs` so `cargo xtask bench runtime` runs cleanly on both architectures without waiting on glibc CRT syscalls.
- **`platform-x86` swath (Issue #7, PR #226):** Coordinate on symmetric multi-vCPU `SeccompTrapPlatform` thread-pool design (Next Step 7) and the K2(a) vs K2(b) ring-0 KVM benchmark decision (PR #226) so arm64 stays a strict peer implementation.
- **Orchestrator / owner (Issue #14, Issue #229):** Merge this handover PR (#247), and run the rented arm64 hardware measurements below once Steps 1–3 land on `main`.

### Hardware asks (per Issue #229, tracked on Issue #14)

1. **Available now — 1× small native arm64 Linux VM (4 vCPUs, kernel `>= 6.10` with `CONFIG_USERFAULTFD`, `Seccomp_filters: 0`, no KVM needed, ~15 minutes):**
   - **Needs installed:** `rustc 1.100.0` (via `rustup`), `cc` (gcc/clang with static linking), and gVisor `runsc` (arm64 release binary on `$PATH` or `/usr/local/bin/runsc`).
   - **When to request:** Immediately after Next Steps 1–3 merge to `main`.
   - **One command from a clean checkout of `main` (5 back-to-back runs, prints raw output):**
     ```sh
     cargo build --release -p rvisor-warden && \
     for i in 1 2 3 4 5; do
       echo "=== RUN $i ==="
       cargo bench -p rvisor-kernel-platform --bench dirty_pages
       cargo bench -p rvisor-kernel-platform --bench trap_cost
       cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
       cargo xtask bench runtime --startup-iters 5 --syscall-iters 20000 --pagefault-pages 256 --warden-bin target/release/rvisor-warden
     done
     ```
   - **Settles:** True arm64 3-column (`native | runsc --platform=systrap|ptrace | rvisor`) platform & `rvisor-warden` numbers without Docker VM jitter, `UFFD_FEATURE_WP_ASYNC` incremental dirty-page tracking on arm64 Linux 6.10+, and bare-seccomp (`Seccomp_filters == 0`) verification of arm64 `SeccompTrapPlatform`.

2. **Pending quota — 1× bare-metal arm64 Linux host with non-nested `/dev/kvm` (kernel `>= 6.10`, `runsc` installed):**
   - **Purpose:** Development and same-run benchmarking of arm64 `KvmPlatform` (Package K1, Next Step 9) and ring-0 KVM (Package K2, Next Step 10) head-to-head against `runsc --platform=kvm` and `SeccompTrapPlatform`, plus 64-thread bare-metal scaling (cannot be run or extrapolated on the 11-vCPU macOS Docker VM).
   - **Arrangement:** Needs iterative dev access (or short multi-hour blocks during K1/K2 implementation), then a ~15-minute clean 5-run benchmark pass via `cargo bench -p rvisor-kernel-platform --bench trap_cost` and `--bench runsc_scoreboard`.
