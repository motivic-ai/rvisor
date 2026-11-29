# platform-x86 Handover Roadmap

Owns the x86-64 side of `rvisor-kernel-arch` (shared contract crate; changes via `[contract]` PR) and `rvisor-kernel-platform`. All local Linux measurements below ran on AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM), Ubuntu 24.04 x86-64 under WSL 3.0.5 (`Linux 6.18.58.1-microsoft-standard-WSL2`, nested AMD-V `/dev/kvm`, `CPUID(7,0).ECX PKU=0 OSPKE=0`, `rustc 1.100.0`, `runsc version release-20261123.2; spec: 1.2.1`).

## State on `main`

- **x86-64 arch module & multi-arch contract (K6 arch, PR #46):** `UserRegs`, 512 B FXSAVE `FpState`, `CpuFeatures`, `X86_64_LAYOUT` (Rule H2), `rt_sigframe` build/parse, `SIGRETURN_TRAMPOLINE`, and x86-64 syscall numbers (incl. legacy syscalls). Proved by `cargo test -p rvisor-kernel-arch --test acceptance_x86_64 --test arch_contracts` (`8 + 2` passed, exit 0; compiles on arm64 too).
- **Linux `Host` + `BackingRegistry` + `PAGEMAP_SCAN` fast path + fallback injection (R3 Host, PRs #46, #52, #188):** Private `alloc_region` vs swappable `memfd` `alloc_backing`, Linux 6.7+ `PAGEMAP_SCAN` (`vec_len = 256`) with cached `< 6.7` `pread64` fallback and `PrivateFile` kept on `pread64`. Proved by `cargo test -p rvisor-kernel-platform --lib host::linux` (exit 0, all unit + injected fallback tests pass) and `cargo bench -p rvisor-kernel-platform --bench dirty_pages` (64 MiB `SharedMemfd` clean `1.0 µs` vs `21.1 µs` `pread64`, 5-run median, commit `14e8e4a`).
- **x86-64 `PtracePlatform` (R3, PRs #116, #146):** Raw-cloned `rseq`-free stub, `PTRACE_SYSEMU`, `rdtscp` co-scheduling, deterministic RAII reap, LA57-safe `#GP` test (`1 << 60`). Proved by `cargo test -p rvisor-kernel-platform --test acceptance_r3_x86_64` (`11 passed`, exit 0 on Linux x86-64).
- **x86-64 `KvmPlatform` (K1: host warden) + 2 MiB `PDE_PS` huge pages + `!has_sync_regs` fallback (PRs #123, #158, #188):** Whole-region swappable memslots via `BackingRegistry`, 4-level guest PTs + `LSTAR`/`KVM_SYNC_X86_REGS` fast path, CVE-2012-0217 canonical `rip` guard, direct 2 MiB `PDE_PS` + live sub-2 MiB split/promote under `SpaceQuiesceGuard`, exact 4 KiB `KVM_GET_DIRTY_LOG` under 2 MiB PDEs, queued-exception drain on kick/shootdown exits. Proved by `cargo test -p rvisor-kernel-platform --test acceptance_kvm_x86_64` (`23 passed` when `/dev/kvm` is accessible; bare-metal KVM timings **not verified** — nested AMD-V only).
- **x86-64 `SeccompTrapPlatform` (K3 unpatched, zero-ptrace, hardened, PRs #122, #180, #201):** Sealed `code_memfd` (`F_SEAL_WRITE` populated via `write_all` under `INIT_LOCK` to prevent `EBUSY` on concurrent `fork`/`clone`), split Thread 0 (MM) / Thread 1 (vCPU) with dual `SECCOMP_RET_KILL_PROCESS` BPF filters and exact `[start+2..end)` IP bounds, RO `MmReqPage` (`!VM_MAYWRITE`), `KICK_SIG = 64` drained to `-EAGAIN`, bounded 500 ms RPC timeouts + `FUTEX_WAKE`, `pidfd_open`/`reap_lock`. Proved by `cargo test -p rvisor-kernel-platform --test acceptance_systrap_x86_64` (`16 passed`, exit 0 on Linux x86-64).
- **x86-64 ELF64 vDSO + seqlock `vvar` (K5, PR #141):** 4 KiB ELF64 vDSO (`__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres`), shared `VvarData`/`VvarUpdater` with arm64, `lfence; rdtsc` seqlock + syscall fallback, clone generation counter, live host glibc `dlopen`/`dlvsym` verified, cross-backend (`ptrace`, `systrap`, `kvm`) tests + CPUID leaf `0x15` fallback injection (#188). Proved by `cargo test -p rvisor-kernel-platform --test acceptance_k5_vdso_x86_64` (`2 passed`, `~18.5 ns` vs native `15.6 ns`, 0 traps; physical Intel leaf-`0x15` silicon **not verified**).
- **Committed trap-cost & 3-column `runsc` platform scoreboards (PRs #137, #195):** Proved by `cargo bench -p rvisor-kernel-platform --bench trap_cost` (`SeccompTrap` 50 µs spin `1.40 µs` syscall / `6.92 µs` lazy `#PF`; KVM 4 GiB 2 MiB PDE `11.80 µs` vs `4,120.31 µs` 4 KiB) and `cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard` (same 9,728 B `scoreboard_guest.c` across native `81.2 ns` | `runsc --platform=systrap` `2,107.7 ns` | `rvisor SeccompTrap` `1,511.8 ns` + eager `mmap` `1.979 µs/page` vs `runsc` `2.340 µs/page`; 5-run medians at `8aac470` in `BENCHMARKS.md`).
- **Repo hygiene & cross-arch build:** Proved by `cargo xtask check` (exit 0) and `cargo clippy --target aarch64-unknown-linux-musl -p rvisor-kernel-platform --all-targets -- -D warnings` (exit 0; native arm64 runtime execution **not verified** locally, covered by `CI/Linux (arm64)`).
- **x86-64 Gate G1 through the warden (PR #217, merged `d5c963a`):** `SeccompTrapPlatform` is the Linux x86-64 default (`RVISOR_PLATFORM=auto|systrap|kvm|ptrace`). Proved by `cargo test -p rvisor-warden --test acceptance_r8` (`4 passed`) and `cargo xtask linux-test rvisor-conformance acceptance_i1` (`2 passed`), both run on x86-64 before merge.
- **Package K2 Ring-0 KVM design + prototypes (PR #226, merged `1479fa0`):** `docs/designs/k2-ring0-kvm.md`, `cargo bench -p rvisor-kernel-platform --bench k2_ring0` (nested KVM: not bare-metal numbers).
- **Without-KVM K3 patching prototype + K4 probe (PR #253, merged):** `cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4`; interim decision only (see Decisions).
- **Usertrap jump-table window (PR #259, merged contract):** `X86_64_LAYOUT.low_reserved = [0, 0x7_0000)`, `USERTRAP_TABLE = [0x6_0000, 0x7_0000)`. Proved by `cargo test -p rvisor-kernel-arch --test acceptance_x86_64`.
- **Multi-vCPU x86-64 `SeccompTrapPlatform` (PR #323, merged `c708cbd`):** one stub thread per vCPU cloned by the MM thread with stacked seccomp filters, per-slot `VcpuShm` + guarded altstacks, `tgkill` kicks (tids from `/proc`), MM ops on a separate lock completed by an unforgeable reply byte (`pwrite64` from sealed code into a memfd the stub never maps), backing-fd cache. `cargo bench -p rvisor-kernel-platform --bench systrap_mt` (before/after in `BENCHMARKS.md`): map p50 4.83 -> 2.19 us, map beside a spinning vCPU 12.31 -> 2.19 us, 2/4/8-vCPU same-space getpid 0.28/0.27/0.27 -> 0.91/0.82/0.67 M/s. Proved by `cargo test -p rvisor-kernel-platform --test acceptance_systrap_x86_64` (cross-thread tests run on systrap, ptrace and KVM). Fixes issue 298.
- **`KvmPlatform` queued-exception fix (PR #346, merged):** a `#PF` still queued in KVM at `KVM_EXIT_INTR` is taken with `KVM_GET/SET_VCPU_EVENTS` and reported with its real address (was `Fault { addr: 0 }` under kicks/shootdowns). Proved by `cargo test -p rvisor-kernel-platform --test acceptance_kvm_x86_64` (`kvm_x86_64_revoke_and_kick_racing_a_faulting_vcpu_report_the_real_fault`: 20/20 failed before, 50/50 pass after).
- **k5 seqlock test de-flaked (PR #325, merged).**
- **Warden scoreboard at `c708cbd`** (3 runs, `crates/rvisor-kernel-platform/BENCHMARKS.md` last section): systrap `getpid` rvisor 1,761-2,149 ns vs runsc 2,494-3,301 ns; 4 KiB fault rvisor 2.57-2.95 us vs runsc 2.30-2.88 us (parity; was 14.86 us at `1479fa0` before #323 and kernel #280). Start-up, PSS, snapshot and restore all ahead of runsc.
- **First x86-64 runtime scoreboard with an rvisor column** (`cargo build --release --bin rvisor-warden && cargo xtask bench runtime --warden-bin target/release/rvisor-warden --startup-iters 10 --syscall-iters 200000 --pagefault-pages 1024`, 1 run at `1479fa0`, busy shared host, posted on issue 172): start-up native 0.25 / runsc 42.20 / rvisor 3.65 ms; `getpid` 84.7 / 2,791.9 / 1,862.8 ns; 4 KiB fault 1.20 / 2.32 / **14.86** us; PSS 20 / 49,329 / 4,556 KiB. The fault row is the gap (4 KiB demand faults, each a trap plus a ~5 us `map` RPC).

## In flight

- **PR #350 (`platform-x86-usertrap`, head `6564cb6`):** production syscall-site patching on x86-64 `SeccompTrapPlatform` (gVisor-style `mov $nr,%eax; syscall` -> `jmp *abs32` via `USERTRAP_TABLE`, whole-page swap of a stub-private copy, `%gs`-found `VcpuShm`, needs `FSGSBASE`, `#UD` recovery at site+5, only shared-memfd backings patched). Platform getpid p50 2.01 -> 0.58 us; warden getpid on the new libc-shaped probe row 1,724 -> 350 ns vs runsc 534 ns (runsc patches that site too), 5 runs, busy host. CI green on both arches; independent re-review APPROVE (nits: cite issue 360 in the design doc; MXCSR clamp on the patched FP restore or a doc line). **Left: devex lead's approval of the `crates/rvisor-bench` row (issue 351), then merge.** Limitation (documented, matches gVisor): in-place writes to a patched page's backing are not seen; kernel hook proposed on issue 360.
- **PR #297 (`platform-x86-vdso-warden`, head `101d32b`):** the single vDSO PR for both arches; contains the platform-arm64 lead's PR #305 commits unchanged plus the x86-64 increment (x86-64 image, `KVM_VCPU_TSC_OFFSET = 0` pin, x86-64 tests incl. after live restore) and calibration fixes to the shared updater; `AT_SYSINFO_EHDR` via main's `ElfLoadSpec::vdso_base`. `clock_gettime` native 17.7 ns, rvisor vDSO 21.2-21.3 ns on systrap/ptrace/KVM, runsc 509.6 ns (5 runs). **Left: re-review at `101d32b`, kernel lead approval (issue 316), platform-arm64 lead's consent (comment on #305), CI, then merge and close #305.**
- **PR #262 (`platform-x86-lead-3`):** this roadmap, the warden scoreboard at `c708cbd`, PR #346 review nits. Needs a non-author review, then merge.
- **Issue 261:** bare metal unavailable; a second nested-KVM host (Intel, Linux 7.0) run requested, to be recorded as nested.

## Next steps, in order

1. **Bare-metal KVM run (issue 261)** — **Size: small, blocked**
   - Bare metal cannot be rented yet. When it can, the orchestrator runs the command on issue 261 (`k2_ring0`, `k3_patch_and_k4`, `runsc_scoreboard`, `trap_cost` x3, `bench runtime` with `RVISOR_PLATFORM=systrap|kvm`). Done when its raw output is in `crates/rvisor-kernel-platform/BENCHMARKS.md` and the K2 arrangement and KVM-as-default decisions are settled. Meanwhile a second nested host (Intel, Linux 7.0) runs the platform tests and benches; record it as nested.
3. **Merge PR #350 (syscall-site patching)** — **Size: small**
   - Done when devex approves the probe row (issue 351), #350 merges, and `cargo xtask bench runtime --warden-bin target/release/rvisor-warden` on `main` shows the libc-shaped getpid row below runsc in 3 of 3 runs. Follow-ups: issue 360 invalidation hook (`[contract]`), same-space throughput past 2 vCPUs on unpatchable sites (`sighand->siglock`, unprofiled).
4. **Merge PR #297 (vDSO, both arches)** — **Size: small**
   - Done when: `cargo test -p rvisor-warden --test vdso_x86_64` shows 0 added exits over 100k calls on systrap/ptrace/kvm; kernel and platform-arm64 leads approve; CI green; #305 closed as included. Then the restore clock-offset item on issue 316 (kernel).
5. **Page faults: from parity to ahead (with kernel)** — **Size: small on our side**
   - At `c708cbd` systrap faults are at parity with runsc (2.57-2.95 vs 2.30-2.88 us). Remaining platform cost per fault is one trap plus one `map` RPC (~2.2 us p50 after #323); fault-around in `rvisor-kernel-mm` amortises both. Done when `cargo xtask bench runtime` shows rvisor faults below runsc in 3 of 3 runs.
6. **Package K7 M7 microbenchmark suite (6 workloads, 3 columns)** — **Size: medium**
   - Done when: `cargo bench -p rvisor-kernel-platform --bench k7_microbench` prints all 6 rows, with rvisor cells empty and the missing syscall named until kernel M2 lands; 5-run results in `BENCHMARKS.md`.
7. **Adaptive spin under oversubscription** — **Size: small**
   - Fixed 50 us spin regresses at 1 CPU per sandbox (107.94 us vs 5.91 us pure futex). Done when a multi-sandbox oversubscribed sweep picks a policy and records it.
8. **Refresh `docs/swaths/platform-x86.md`** — **Size: small**

9. **Implement production Package K2 (Warden in KVM Guest Ring 0, Arrangement (a) or (b) per the bare-metal run in Step 1)** — **Size: large**
   - **Goal:** Move hot syscalls and slab-backed `#PF` out of host-mode `KvmPlatform` (K1) into guest Ring 0 with a host half owning memslots, `KVM_GET_DIRTY_LOG`, host I/O ring (if hybrid/K2b), and multi-vCPU LAPIC IPI TLB shootdowns.
   - **Touches:** New module `crates/rvisor-kernel-platform/src/kvm/ring0/` (and host-half contract seam in `rvisor-kernel-core` / `rvisor-warden` via `[contract]` PR).
   - **Done when:** Gate G1 (`spinloop`, `spinloop-raw-sigaction`) and M7 K7 suite run on K2 with `0` VMEXITs on pure syscalls and slab `#PF`, beating `runsc --platform=kvm` on bare-metal KVM across `getpid` and `#PF`.
   - **Depends on:** Step 1 (bare-metal KVM decision) and `kernel` M2/M3 readiness.

10. **M8 (U3) live warden upgrade platform handover** — **Size: medium**
    - **Goal:** Hand live `SeccompTrapPlatform` stub (`pidfd`, control/shm `memfd`s, `BackingRegistry` fds) and `KvmPlatform` VM/vCPU state from an old warden process to a standby warden over `SCM_RIGHTS` with atomic commit/abort and zero guest exit.
    - **Touches:** `crates/rvisor-kernel-core` (`[contract]` handover trait), `crates/rvisor-kernel-platform/src/{host/linux.rs,systrap/x86_64.rs,kvm/x86_64.rs}` + handover acceptance test.
    - **Done when:** Acceptance test upgrades a live running x86-64 guest across two warden binaries with `0` dropped syscalls and `live_frames_after_teardown == 0`.
    - **Depends on:** `kernel` M8 U3 upgrade protocol.

11. **M10 (D12a/D12b) GPU brokered stub / device-`mmap` seam on `SeccompTrapPlatform` (K3)** — **Size: medium**
    - **Goal:** Support GPU sandboxes on K3 (and plain CUDA on K1) by letting the M10 device broker pass device fds / unified-memory `mmap` ranges into the stub process without weakening seccomp filters, plus broker re-attach across M8 upgrades.
    - **Touches:** `crates/rvisor-kernel-platform/src/systrap/x86_64.rs`, `crates/rvisor-kernel-core` (`[contract]` if device-backing kind is needed).
    - **Done when:** Brokered device-fd mapping and standby re-attach tests pass on native Linux with NVIDIA hardware (tracked under Issue #134 / #229).
    - **Depends on:** `gpu` swath (D12a/D12b) and native Linux GPU host (Issue #229).

12. **M11 (L3 + L6) live migration dirty tracking & CPU feature baseline** — **Size: large**
    - **Goal:** Deliver L3 iterative dirty tracking (`KVM_GET_DIRTY_LOG` on KVM, `PAGEMAP_SCAN` + `UFFD_FEATURE_WP_ASYNC` on K3/ptrace, always keeping driver-pinned ranges in the freeze residue set) and L6 CPU feature baseline (per-platform CPUID masking, clock refresh on resume, refusal when target cannot honor baseline, KVM <-> K3 cross-platform move).
    - **Touches:** `crates/rvisor-kernel-arch/src/x86_64.rs`, `crates/rvisor-kernel-platform/src/{host/linux.rs,kvm/x86_64.rs,systrap/x86_64.rs,ptrace/x86_64.rs}`.
    - **Done when:** Live x86-64 guest migrates between a KVM worker and a non-KVM K3 worker (and back) preserving CPUID fingerprint, monotonic clock, and memory contents.
    - **Depends on:** Steps 6, 9, 10 and `kernel`/`control` M11 L1 protocol.
## Decisions

### Made

- **Default x86-64 warden backend is `SeccompTrapPlatform` (`spin_ns = 50_000`) over `PtracePlatform` (PR #217):** Settled by `crates/rvisor-kernel-platform/BENCHMARKS.md` (*"x86-64 Platform Trap Cost & MM Operations"*: `1.40 µs` vs `14.82 µs`, `10.6×`; *"Three-Column x86-64 Guest Scoreboard"*: `1,511.8 ns` vs `17,734.8 ns`, and `1.39×` faster than `runsc --platform=systrap` at `2,107.7 ns`). Reopen on heavily oversubscribed 1-CPU-per-sandbox hosts where fixed spinning regresses (`107.94 µs` vs `5.91 µs` pure futex at `taskset -c 0`).
- **`LinuxHost` dirty scanning uses `PAGEMAP_SCAN` (`vec_len = 256`) on `SharedMemfd`/`PrivateAnon` and keeps `pread64` on `PrivateFile` (PR #52):** Settled by `BENCHMARKS.md` (*"Linux Dirty-Page Scanning: `pread64` vs `PAGEMAP_SCAN` vs `UFFD_FEATURE_WP_ASYNC` (`x86_64`)"*: `20.65×`/`22.86×` clean speedup on `SharedMemfd`/`PrivateAnon`, `0.67×` slower on `PrivateFile` dense CoW). Reopen if a future kernel eliminates `PrivateFile` overhead or fixes the Linux 6.18 `PAGEMAP_WALK_SIZE` double-counting above `vec_len = 512`.
- **`KvmPlatform` uses 2 MiB huge PDEs (`PDE_PS`) with live sub-2 MiB splitting (PR #158):** Settled by `BENCHMARKS.md` (*"`KvmPlatform` Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (`PDE_PS`)"*: `316–385×` faster map/protect/unmap and `343×` less PT RAM at 4 GiB, keeping exact 4 KiB `KVM_GET_DIRTY_LOG`). Reopen only if multi-tens-of-GiB sandboxes justify 1 GiB `PDPTE_PS`.
- **Eager sparse anonymous `mmap` installation on non-KVM platforms (PR #195):** Settled by `BENCHMARKS.md` (*"Three-Column x86-64 Guest Scoreboard"*: `1.979` vs `8.751 µs/page` [`4.4×`] on `SeccompTrapPlatform` and `1.950` vs `106.542 µs/page` [`55×`] on `PtracePlatform`, beating `runsc --platform=systrap`'s `2.340 µs/page`). Reopen only if an M3/M11 dirty-tracking edge case requires lazy non-KVM traps.
- **x86-64 vDSO uses `lfence; rdtsc` + shared seqlock `VvarData` (PR #141):** Settled by `crates/rvisor-kernel-platform/BENCHMARKS_VDSO.md` (`18.5–18.6 ns` vs native `15.5–15.7 ns`, `~1,035×` faster than ptrace trap, 0 traps). Reopen only if non-invariant TSC hosts require `rdtscp` per-vCPU scaling.
- **Package K2 (Ring-0 KVM) over K1 (host-warden KVM) (PR #226):** Settled by `BENCHMARKS.md` on PR #226 (*"Package K2: Ring-0 KVM Prototypes"*: `24.2–26.9 ns` pure syscall floor vs K1 `8,638.5 ns` [`~320–357×`], 0-VMEXIT `#PF` `6.83–6.87 µs` vs `21.25 µs`; 16-XMM save/restore in hosted Rust costs only `~2.7 ns`). Reopen only if KVM is dropped.
- **Interim: build production K3 syscall-site patching; reject K4 (in-process MPK/PKU) for multi-tenant hosts (PR #253):** The prototype (`cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4`) drops the platform floor from ~1.5 us to tens-hundreds of ns, but is not like-for-like (hand-rolled handlers, forked stub, unbounded spin; `docs/designs/k3-patching-and-k4-mpk.md` section 2), so the size of the win is unsettled until production patching is measured in the warden against `runsc`. K4's no-`WRPKRU` lower bound (3.6 ns) gains little and gives up the process boundary. Reopen K4 only for single-tenant/outer-VM deployments after a bare-metal `OSPKE=1` run and security sign-off.

- **x86-64 `SeccompTrapPlatform` thread model: one stub thread per running vCPU, cloned by the MM thread, stacked MM + vCPU filters, fd-cached map (branch `platform-x86-systrap-mt`):** Settled by `BENCHMARKS.md` (*"x86-64 `SeccompTrapPlatform` multi-vCPU (`systrap_mt`)"*). Rejected alternatives: a filterless cloner thread (would leave a stub thread without seccomp), pre-created thread pools (kernel memory per idle thread), process-directed kicks (land on any thread).
- **Per-thread identity for future syscall-site patching is the `%gs` base, validated, with fallback to the trap path:** 64-bit Linux has no per-thread descriptor (`set_thread_area` returns `ENOSYS` from 64-bit code on this host; the LDT is per mm), and patched sites may not touch the guest stack or registers. With `FSGSBASE` a guest can `wrgsbase`, so the patched path must validate the page and fall back; guests that use `%gs` lose only the fast path. Reopen if Linux grows a per-thread user-readable register.

### Open

- **K2 Arrangement (a) (hosted Rust in Ring 0 + VMEXIT on host I/O, or hybrid + shm I/O ring) vs Arrangement (b) (freestanding `#![no_std]` Ring-0 kernel + shm Host I/O Ring):** Nested AMD-V inflates VMEXIT `~7–15×` (`6,218.5 ns` K2a vs `337.4 ns` K2b on `write(2,16B)`). Settled by running `cargo bench -p rvisor-kernel-platform --bench k2_ring0` on a **bare-metal** x86-64 KVM host (Issue #229) and weighing bare-metal VMEXIT latency against K2(b)'s `no_std` + scheduler + polling-CPU cost.
- **Real bare-metal hardware `WRPKRU` cost for K4:** Unavailable on WSL2/Hyper-V (`CPUID PKU=0 OSPKE=0`, `SYS_pkey_alloc = -ENOSPC`). Settled by running `cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4` on a bare-metal x86-64 Linux host with `OSPKE=1` (Issue #229).
- **Adaptive vs fixed `spin_ns` in `SeccompTrapPlatform` under host oversubscription:** Fixed `50 µs` spin regresses when warden and stub share 1 CPU (`107.94 µs` vs `5.91 µs` pure futex). Settled by multi-sandbox oversubscribed `k7_microbench` / `rvisor-bench runtime` sweeps.
- **Usertrap jump-table window:** proposed as `USERTRAP_TABLE = [0x6_0000, 0x7_0000)` inside an enlarged `low_reserved` (`[contract]` PR #259). Settled when the orchestrator merges or rejects it.
## Traps

### Shell & tooling hazards
- **NEVER put backticks inside double-quoted strings on a command line** (for example `gh pr create --body "...\`x86_64\`..."`): bash executes the backticks as a subshell, and `x86_64` is a real Linux command (`setarch` alias) that spawns an interactive shell and hangs forever waiting on stdin. Always use `--body-file - <<'EOF'` (single-quoted heredoc delimiter).
- **Wrap every command in `timeout <sec>`:** A hung stub or subprocess without a timeout can block an agent turn indefinitely.
- **Public repo hygiene:** Never paste hostnames, account IDs, or private `design-notes/` files into commits, `BENCHMARKS.md`, PRs, or issues. Always verify `cargo clippy --target aarch64-unknown-linux-musl -p rvisor-kernel-platform --all-targets -- -D warnings` after any change to `rvisor-kernel-platform` (note: cross-checking `rvisor-warden` fails locally in `ring`'s C build because `aarch64-linux-musl-gcc` is not installed; use `CI/Linux (arm64)` for `rvisor-warden`).

### Flaky tests unrelated to `platform-x86`
- `rvisor-warden` `live_snapshot_restore::live_x86_64_clone_isolation_and_optional_kvm_snapshot_restore` fails intermittently (`live_frames_after_teardown` = 35 or 67 instead of 0; **Issue #227**, `[to:storage]`). Re-run CI if it flakes on a platform PR.
- `rvisor-kernel-task` stop-the-world tests (**Issue #150**) and a raft test (**Issue #149**) also flake occasionally on `main`.
- `cargo xtask test rvisor-warden` passes `-- --include-ignored`, which executes `#[ignore = "benchmark"]` `snapshot_runsc_bench` in **debug** mode; unoptimized 16 MiB Full snapshot hashing exceeds the guest's 180 ms sleep and panics (`live Delta snapshot: SandboxExited`) on both `ptrace` and `systrap` (it is a `--release` benchmark).

### Limits of this x86-64 WSL2 / Hyper-V host
- **Nested AMD-V KVM:** `/dev/kvm` runs nested under Hyper-V; VMEXITs are inflated `~7–15×` (`~6–8.6 µs`) and lazy nested NPT faults cost `~5.6 µs` even on pre-touched host RAM slabs. Never settle bare-metal KVM architecture choices here.
- **No hardware PKU/MPK:** Hyper-V masks `CPUID(7,0).ECX` (`PKU=0`, `OSPKE=0`) and `SYS_pkey_alloc(0, 0)` returns `-1` (`errno 28 ENOSPC`).
- **No `ARCH_SET_CPUID`:** `arch_prctl(ARCH_SET_CPUID)` returns `-ENODEV` (`19`) on AMD Zen 5 under Hyper-V (`cpu_feature_masking = false` on non-KVM backends).
- **Dual-CCD Zen 5 benchmark noise:** Shared-memory spin loops show bimodal latency (`48–63 ns` same-CCD vs `79–90 ns` cross-CCD), and running two benchmarks simultaneously ruins spreads. Always commit benchmark code first, then run 5× quietly one benchmark at a time.
- **`runsc` unprivileged mode:** `runsc create`/`checkpoint` rejects `--rootless`; use `runsc --rootless --network=none --platform=<systrap|kvm|ptrace> do`.

### Kernel & x86-64 implementation traps
- **LA57 CI runners (Issue #129 / PR #146):** `1 << 48` is canonical on 5-level paging runners; always use `1 << 60` for non-canonical `#GP` tests.
- **`F_SEAL_WRITE` `EBUSY` under concurrent `fork`/`clone` (Issue #194 / PR #201):** Never write a `MFD_ALLOW_SEALING` memfd via temporary `MAP_SHARED | PROT_WRITE` before sealing; a concurrent `fork()` inherits `i_mmap_writable > 0` and fails `F_ADD_SEALS(F_SEAL_WRITE)` with `EBUSY`. Serialize under `INIT_LOCK` and populate via `write_all` from a private buffer.
- **Linux 6.18 `PAGEMAP_SCAN` bug (PR #52):** Cap `PAGEMAP_SCAN_VEC_LEN = 256` (`<= 512`) to avoid tail double-counting in `PAGEMAP_WALK_SIZE`.
- **KVM setup & guest TSC:** Call `KVM_GET_SUPPORTED_CPUID` + `KVM_SET_CPUID2` before Long Mode `KVM_SET_SREGS` (else `EINVAL`); fresh KVM vCPUs initialize guest TSC near `0` (not `host_rdtsc()`), so measure deltas relative to guest TSC and cross-check with host `Instant::now()`.
- **K3 dynamic patching `ucontext.rip`:** When replacing `[syscall_va .. syscall_va + 2 + post_len)` during a `SIGSYS` trap, `ucontext.rip` (`syscall_va + 2`) points into bytes `2..5` of the new `e9 <rel32>` jump; always redirect `ucontext.rip` to `slot_resume` before `rt_sigreturn`.
- **systrap stub threads share `sighand`:** every trap is a SIGSYS delivery plus `rt_sigreturn`, both under the process-wide `sighand->siglock`, so aggregate `getpid` throughput of many vCPUs in ONE space flattens near 1 M traps/s here while N spaces scale linearly (`systrap_mt`). Not profiled; syscall-site patching (no signal per syscall) is the expected fix.
- **Never trust completions or results from stub RW memory (PR #323 review):** with guest code running while MM RPCs are in flight, any RW ack/result word can be forged (a 5-instruction guest loop made `protect(NONE)` return before the `mprotect` and mixed `map` requests). MM RPCs complete only via the byte Thread 0 `pwrite64`s from sealed code into a reply memfd the stub never maps; `systrap_x86_64_mt_forged_mm_completions_do_not_skip_or_mix_requests` guards it. Likewise thread creation waits for `/proc/<pid>/task/<tid>/status` `Seccomp_filters: 2`, not the slot's `STATE_STUB_READY`.
- **Never trust fd numbers from stub RW memory:** the stub must not `mmap` an fd number read from its guest-writable `recvmsg` cmsg buffer once other backing fds live in the stub; `SCM_RIGHTS` always lands on fd 0 there.
- **KVM keeps an interrupted exception queued across `KVM_EXIT_INTR`:** If a host exit (nested NPF on the IDT/TSS pages, typically the first exception a fresh VM delivers) interrupts guest exception delivery and a kick/shootdown `SIGUSR1` is pending, `KVM_RUN` returns `-EINTR` with the `#PF` still queued for re-injection (`KVM_GET_VCPU_EVENTS`: `exception.injected = 1`) and `rip` on the Ring-3 instruction. Rewriting `regs`/`sregs` and re-entering then delivers it with our `cr2 = 0` and, via the TLB-flush stub, on the Ring-0 stack below the frame the decoder reads (`Fault { addr: 0, access: READ }`, PR #323). `handle_async_exit` must drain it with `KVM_GET/SET_VCPU_EVENTS` and report it itself; regression `kvm_x86_64_revoke_and_kick_racing_a_faulting_vcpu_report_the_real_fault` (fresh VM per round).
- **Single-CGU `global_asm!` labels & non-movable vCPUs:** Prefix local asm labels uniquely per backend (`.Lsystrap_*` vs `.Lspawner_*`), and always create/run/destroy `PtracePlatform` vCPUs on the same OS thread (`vcpu_thread_movable == false`).

### Recurring review findings (pre-check before opening PRs)
- **Full 16-XMM save/restore + `cld` + CPL guard:** Compiled Rust emits SSE2/XMM instructions; Linux `syscall` ABI preserves all `xmm0..xmm15` and does not guarantee `DF=0`. Always save/restore `xmm0..xmm15` with 16-byte stack alignment + `cld`, and check `CS.CPL == 3` before `swapgs` in `#PF` handlers.
- **Guest pointer alignment & 4-level PT isolation:** Validate `(ts_va & 7) == 0` in `clock_gettime`, enforce `PTE_USER` on all 4 PT levels, `!PDE_PS`, `CANONICAL_USER_MAX`, overflow checks, and `(err_code & 1) == 0` + prot checks in Ring-0 `#PF` handlers.
- **No Rust `&[u8]`/`&mut` references into shared guest/stub memory:** Use `addr_of!`/`addr_of_mut!` and volatile/raw-pointer copies into owned local buffers.
- **Exact committed-SHA citations & prototype framing:** Cross-check every baseline table against its exact committed SHA and clearly state when a 6-syscall platform prototype is compared against full gVisor Sentry.
## Asked of others

### Waiting on other swaths / orchestrator
- **`kernel` (PR #217, Issue #172):** Final approval and merge of cross-swath PR #217 (`8f1ad8a`, x86-64 Gate G1 in `rvisor-warden`/`rvisor-conformance`/`rvisor-kernel-sys`/CI); M2 syscalls (`pipe2`, `clone`/`futex`, `fork`/`execve`/`wait4`) so all 6 K7 microbenchmarks run in `rvisor-warden`; `AT_SYSINFO_EHDR` auxv + M3 clone-generation hook for K5 vDSO wiring.
- **`devex` (Issue #200, future K7 handoff):** Integrate `benches/guests/scoreboard_guest.c` (and upcoming K7 6-workload guest suite) into `rvisor-bench`, and run the full 3-column `rvisor-bench runtime` + `rvisor-conformance` baseline once PR #217 lands.
- **`storage` (Issue #227):** Fix intermittent `live_snapshot_restore::live_x86_64_clone_isolation_and_optional_kvm_snapshot_restore` frame leak (`35`/`67` residual frames) that causes spurious `CI/Linux (x86_64)` failures on unrelated platform PRs.
- **`platform-arm64` (Issue #7, Issue #22, PR #77):** Keep shared interfaces (`SeccompTrapConfig`, `VvarData`, `BackingRegistry`) symmetric and mirror the PR #201 `F_SEAL_WRITE` `INIT_LOCK` + `write_all` fix.
- **`orchestrator` (upcoming `[contract]` PRs):** Review and merge `[contract]` changes needed for production K3 syscall-site patching (`< 2 GiB` trampoline reservation in `X86_64_LAYOUT`), K2 host-half seam, and M8 U3 platform handover.

### Rented hardware to request (Issue #229)

Not yet filed as a `[to:orchestrator]` issue; file immediately after PR #226 and `platform-x86-k3-patch-and-k4` merge to `main`:

1. **M7 bare-metal KVM + PKU run (~10 minutes total):**
   - **Shape:** 1 bare-metal x86-64 Linux machine (kernel `>= 6.10`, non-nested `/dev/kvm`, `CPUID(7,0).ECX.OSPKE=1` / hardware PKU enabled; no NVMe or GPU required).
   - **Needs installed:** `rustc 1.100.0`, `cc` (gcc/clang), `runsc` (`--rootless`), `/dev/kvm` read/write for the runner user.
   - **Commands (from a clean checkout of `main` once Steps 2 & 3 — and Step 4 if ready — are merged):**
     ```sh
     for i in 1 2 3 4 5; do cargo bench -p rvisor-kernel-platform --bench k2_ring0; done
     for i in 1 2 3 4 5; do cargo bench -p rvisor-kernel-platform --bench k3_patch_and_k4; done
     for i in 1 2 3 4 5; do cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard; done
     ```
   - **What it settles:** Bare-metal `K1` vs `K2(a)` vs `K2(b)` vs `runsc --platform=kvm` (deciding K2 Arrangement (a) vs (b) + real EPT/NPT `#PF` cost), plus actual bare-metal hardware `WRPKRU` cost for K4 (`k3_patch_and_k4` auto-enables `WRPKRU` when `OSPKE=1`).
2. **M10 GPU brokered-stub verification (later, shared with `gpu` Issue #134):**
   - **Shape:** 1 native Linux x86-64 machine with an NVIDIA GPU (`/dev/nvidia*`, `/dev/nvidia-uvm`, real CUDA driver) once `gpu` D12a/D12b is ready for K3 device-fd `mmap` testing.
