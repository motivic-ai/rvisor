# Platform (x86-64) Swath Status

Owns: the x86-64 side of `rvisor-kernel-arch` (shared contract crate) and `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, `KvmPlatform`, and x86-64 ELF64 vDSO + `vvar`).

Coordinated with:
- `platform-arm64` lead ([#7](https://github.com/motivic-ai/rvisor/issues/7), [#22](https://github.com/motivic-ai/rvisor/issues/22)) — symmetric multi-arch interfaces with zero fork (`ActiveArch`, `BackingRegistry`, `ptrace/mod.rs`, `SeccompTrapConfig { spin_ns }`, `vdso/mod.rs` / `VvarData`)
- `kernel` lead ([#2](https://github.com/motivic-ai/rvisor/issues/2), [#20](https://github.com/motivic-ai/rvisor/issues/20), [#124](https://github.com/motivic-ai/rvisor/issues/124)) — `Host` / `Platform` / `rvisor-kernel-arch` seam
- `orchestrator` ([#20](https://github.com/motivic-ai/rvisor/issues/20), [#51](https://github.com/motivic-ai/rvisor/issues/51), [#54](https://github.com/motivic-ai/rvisor/issues/54), [#129](https://github.com/motivic-ai/rvisor/issues/129)) — contract decisions, reproducible benchmarks, and CI verification

## Host Environment

All local x86-64 verification and benchmarks below were run on:
- **Hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, 80 GiB RAM allocated to Linux VM, 64-byte cache lines, 4 KiB pages)
- **OS / Kernel:** Ubuntu 24.04 x86-64 under WSL 3.0.5 — `Linux 6.18.58.1-microsoft-standard-WSL2` (upgraded from `6.6.87.2-microsoft-standard-WSL2` per [#54](https://github.com/motivic-ai/rvisor/issues/54); earlier measurements stay labeled `6.6.87.2`)
- **Toolchain:** `rustc 1.100.0` (with `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` targets)
- **Empirically verified host capabilities:**
  - `PTRACE_SYSEMU`, `PTRACE_GETREGSET(NT_PRSTATUS)`, `PTRACE_GETREGSET(NT_PRFPREG)`: **supported**
  - `SECCOMP_RET_TRAP` + `SIGSYS` `ucontext_t`: **supported**
  - `PAGEMAP_SCAN` ioctl (`0xc0606610`) & `userfaultfd(UFFD_USER_MODE_ONLY)` with `UFFD_FEATURE_WP_ASYNC` + `UFFD_FEATURE_WP_UNPOPULATED`: **supported** on Linux 6.18.58
  - `/dev/kvm`: **accessible** (KVM API v12, `KVM_CAP_NR_MEMSLOTS = 32764`, `KVM_CAP_EXT_CPUID = 1`, `KVM_CAP_XSAVE = 1`, `KVM_CAP_IMMEDIATE_EXIT = 1`, `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 = 3`, `KVM_CAP_X86_DISABLE_EXITS = 14`, `KVM_CAP_SYNC_REGS`) via **nested virtualization** (AMD-V under Microsoft Hyper-V). KVM is live-tested functionally; **KVM timings under nested virtualization are NOT realistic bare-metal KVM timings** and are explicitly labeled everywhere.
  - `arch_prctl(ARCH_SET_CPUID)`: returns `-ENODEV` (`19`) on AMD Zen 5 under Hyper-V/WSL2 (`cpu_feature_masking = false` on `PtracePlatform` and `SeccompTrapPlatform`; `true` on `KvmPlatform` via `KVM_SET_CPUID2`).

## Status Summary

| Package / Deliverable | Crate(s) | PR | Status | Notes |
|---|---|---|---|---|
| **Multi-arch x86-64 + Issue #20 contracts** (`[contract]`) | `rvisor-kernel-{abi,arch,core,...}` | [#46](https://github.com/motivic-ai/rvisor/pull/46) | **Merged (`7056d64`)** | `rvisor-kernel-arch::x86_64` (`UserRegs`, 512B FXSAVE `FpState`, `CpuFeatures`, `X86_64_LAYOUT`, `rt_sigframe` build/parse, `SIGRETURN_TRAMPOLINE`, full x86-64 syscall table incl. legacy syscalls), FP out of `Regs`, `RegionId` private-vs-backing split, scoped `test-host`, object-safe `&dyn Platform` with `SpaceId`/`VcpuId`. |
| **`LinuxHost` `PAGEMAP_SCAN` fast path + dirty-page benchmark** | `rvisor-kernel-platform` | [#52](https://github.com/motivic-ai/rvisor/pull/52) | **Merged (`087759c`)** | Linux 6.7+ `PAGEMAP_SCAN` (`vec_len = 256 <= 512`) for `SharedMemfd`/`PrivateAnon` on 4 KiB hosts with cached `< 6.7` fallback; keeps `PrivateFile` on `pread64`; committed `benches/dirty_pages.rs` + 5-run `BENCHMARKS.md`. |
| **x86-64 G1 gate binary (`spinloop`)** | `target/fixtures/x86_64-linux-musl/spinloop` | `main` (`cargo xtask fixtures --arch all`) | **Verified** | Static musl ELF64 verified emitting `ready\n` and exiting `0` on `SIGTERM`. |
| **x86-64 `PtracePlatform` (R3)** | `rvisor-kernel-platform` | [#116](https://github.com/motivic-ai/rvisor/pull/116), [#146](https://github.com/motivic-ai/rvisor/pull/146) | **Merged (`5065f67`, `c05bb40`)** | 1:1 API parity with `arm64::PtracePlatform` (`new`, `with_registry`, `registry`, `stub_pid`), sharing `BackingRegistry` and `ptrace/mod.rs`. Raw-cloned `rseq`-free spawner, `PTRACE_SYSEMU`, `rdtscp` co-scheduling, deterministic RAII reap; 11/11 tests in `tests/acceptance_r3_x86_64.rs`. [#146](https://github.com/motivic-ai/rvisor/pull/146) fixed [#129](https://github.com/motivic-ai/rvisor/issues/129) for LA57 CI runners (`1 << 60` non-canonical address). |
| **x86-64 `KvmPlatform` (K1: warden on host)** | `rvisor-kernel-platform` | [#123](https://github.com/motivic-ai/rvisor/pull/123) | **Merged (`fd7ed61`)** | Swappable `KvmPlatform`-owned whole-region memslots via `BackingRegistry` (never hugetlbfs/mlock), 4-level guest page tables + `LSTAR`/`KVM_SYNC_X86_REGS` fast path, `FXSAVE_FP_LAYOUT`-capped CPUID/XCR0, CVE-2012-0217 high-canonical `rip` guard, `KVM_GET_DIRTY_LOG` -> `DirtyRange`; 16/16 live tests in `tests/acceptance_kvm_x86_64.rs` (skipping cleanly when `/dev/kvm` is absent). |
| **x86-64 `SeccompTrapPlatform` (K3: zero-ptrace)** | `rvisor-kernel-platform` | [#122](https://github.com/motivic-ai/rvisor/pull/122) | **Merged (`91d9007`)** | Zero `ptrace`, sealed `code_memfd` (`F_SEAL_WRITE` blocks guest `mprotect(RWX)` with `-EACCES`), raw-cloned `rseq`-free spawner + pure-asm stub bootstrap, `SECCOMP_RET_TRAP` IP-range BPF filter, spin-then-futex shm ring (`SeccompTrapConfig { spin_ns }` 1:1 parity with `platform-arm64`), precise `#PF` vs `#GP`, `pidfd_open`/`reap_lock`; 12/12 tests in `tests/acceptance_systrap_x86_64.rs`. |
| **Unified trap-cost & MM head-to-head benchmark** | `rvisor-kernel-platform` | [#137](https://github.com/motivic-ai/rvisor/pull/137) | **Merged (`9b4a00d`)** | Committed `benches/trap_cost.rs` + 5-run unpinned & `taskset -c 0` results in `BENCHMARKS.md` comparing native, `PtracePlatform`, `SeccompTrapPlatform` (`spin_ns = 50_000` & `0`), and nested `KvmPlatform`. |
| **x86-64 ELF64 vDSO + seqlock `vvar` (Package K5)** | `rvisor-kernel-platform` | [#141](https://github.com/motivic-ai/rvisor/pull/141) | **Merged (`321cb31`)** | Single 4 KiB ELF64 vDSO (`LINUX_2.6` symbols `__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres` plus weak aliases; 521B PIC stack-free `.text`), 1:1 shared `VvarData`/`VvarUpdater` with arm64 K5 (#82), `lfence; rdtsc` seqlock + syscall fallback, clone generation counter, live host glibc `dlopen`/`dlvsym` verified, cross-backend (`ptrace`, `systrap`, `kvm`) acceptance tests + `BENCHMARKS_VDSO.md`. |
| **x86-64 `KvmPlatform` 2 MiB huge pages (`PDE_PS`)** | `rvisor-kernel-platform` | `platform-x86-kvm-hugepages` | **Implemented & verified (PR open)** | Direct 2 MiB leaf PDE installation on aligned mappings (`MemSlots::alloc_gpa` 2 MiB alignment for backings `>= 2 MiB`), transparent split on sub-2 MiB `map`/`protect`/`unmap`, deferred break-before-free PT retirement on full-2 MiB promote/unmap, exact 4 KiB `KVM_GET_DIRTY_LOG` dirty granularity underneath 2 MiB PDEs, `KvmPageTableStats` introspection; 19/19 live KVM tests + 5-run 256 MiB / 4 GiB benchmark in `BENCHMARKS.md`. |

## Shared Contracts & Architecture Notes

1. **Multi-arch `rvisor-kernel-arch` & `rvisor-kernel-abi` ([#46](https://github.com/motivic-ai/rvisor/pull/46)):**
   - Both `arm64` and `x86_64` modules compile unconditionally on every host (`#![forbid(unsafe_code)]`), sharing `rvisor_kernel_arch::stack` (ELF64 validation + 16-byte-aligned initial stack builder).
   - `ActiveArch` selects `x86_64::X86_64` on `x86_64` targets and `arm64::Arm64` otherwise.
   - FP state lives outside `Regs` (`x86_64::UserRegs` is 216B; `FpState` is a 16-byte-aligned 512B FXSAVE area; `FpStateLayout { size, align, feature_mask }` describes active layout).
   - `X86_64_LAYOUT` enforces Rule H2 identically across `PtracePlatform`, `SeccompTrapPlatform`, and `KvmPlatform`:
     - `low_reserved`: `[0x0, 0x1_0000)` (64 KiB)
     - `user_mappable`: `[0x1_0000, 0x7eff_ffff_0000)`
     - `vdso_reserved`: `[0x7eff_ffff_0000, 0x7f00_0000_0000)` (64 KiB: Page 0 = signal-return trampoline `0x7eff_ffff_0000`, Page 2 = `vvar` `0x7eff_ffff_2000`, Page 3 = `vdso` `0x7eff_ffff_3000`)
     - `stub_reserved`: `[0x7f00_0000_0000, 0x0000_8000_0000_0000)` (1 TiB below 47-bit canonical user VA ceiling)
2. **Host / Platform Backing Split ([#46](https://github.com/motivic-ai/rvisor/pull/46), [#52](https://github.com/motivic-ai/rvisor/pull/52)):**
   - `Host::alloc_region(len)` allocates private anonymous memory (`MAP_PRIVATE | MAP_ANONYMOUS`, zero host fds; rejected by `Platform::map`).
   - `Host::alloc_backing(len)` allocates swappable guest backing memory (`memfd_create` + `MAP_SHARED`, never `hugetlbfs` or `mlock`; accepted by `Platform::map`).
   - `BackingRegistry` maps `RegionId` -> `Arc<OwnedFd>` pinned across concurrent `Platform::map` and `release_region`.
3. **Rule H2 & K3 Syscall-Site Patching Trade-off:**
   - Pure `SECCOMP_RET_TRAP` + shared-memory spin (`SeccompTrapConfig { spin_ns: 50_000 }`) achieves `1.44 µs` p50 (11.1× faster than `PtracePlatform`) while strictly enforcing `X86_64_LAYOUT` and keeping `SeccompTrapConfig { spin_ns }` 1:1 with `platform-arm64`.
   - Binary-rewriting syscall-site patching (gVisor `usertrap` style: replacing 7-byte `mov $sysno, %eax; syscall` with `jmp *abs32`) requires a fixed `< 2 GiB` trap-table hole (e.g., `0x60000..0x70000` in gVisor) because x86-64 `ff 24 25 <disp32>` is sign-extended 32-bit; placing such a hole inside `user_mappable` would violate Rule H2 unless reserved in `X86_64_LAYOUT` via a `[contract]` PR, and patching must remain strictly stub-private (`MAP_PRIVATE`) so patched text never mutates shared `RegionId` memfds or leaks into snapshots. Deferred until end-to-end M7 workloads show syscall-site patching is worth reserving a Rule H2 hole.
4. **Empirical Pitfalls Resolved:**
   - **LA57 CI runners ([#129](https://github.com/motivic-ai/rvisor/issues/129) / [#146](https://github.com/motivic-ai/rvisor/pull/146)):** `0x0001_0000_0000_0000` (`1 << 48`) is canonical user space on 5-level paging (LA57) hosts; hardware `#GP` non-canonical tests must use `0x1000_0000_0000_0000` (`1 << 60`).
   - **Single-CGU `global_asm!` label uniqueness ([#122](https://github.com/motivic-ai/rvisor/pull/122)):** Multiple x86-64 backends in one crate share one assembler unit under `-C codegen-units=1`; local assembly labels are kept disjoint across backends (e.g. `.Lspawner_*` / `.Lstub_*` in `ptrace/x86_64.rs` vs `.Lsystrap_spawner_*` in `systrap/x86_64.rs`).
   - **Single-core spin vs futex trade-off ([#137](https://github.com/motivic-ai/rvisor/pull/137)):** On multi-core hosts, `spin_ns = 50_000` is `1.44 µs` vs `56.42 µs` for pure futex; pinned to 1 CPU (`taskset -c 0`), spinning degrades to `107.94 µs` (`~2 × 50 µs`) while `SeccompTrapConfig::pure_futex()` drops to `5.91 µs`.
   - **Linux 6.18.58 `PAGEMAP_SCAN` `vec_len <= 512`:** `LinuxHost` caps `PAGEMAP_SCAN_VEC_LEN = 256` to avoid the Linux 6.18 `PAGEMAP_WALK_SIZE` tail double-counting bug.
   - **x86-64 G1 `spinloop` syscalls:** `arch_prctl(ARCH_SET_FS)` (158), `set_tid_address` (218), `rt_sigprocmask` (14), `rt_sigaction` (13), `write` (1), `rt_sigreturn` (15), `exit_group` (231).

## Reproducible Benchmarks (Committed Code, `--release`)

Full commands, commits, hardware/OS details, raw outputs, and decisions live in:
- [`crates/rvisor-kernel-platform/BENCHMARKS.md`](../../crates/rvisor-kernel-platform/BENCHMARKS.md)
- [`crates/rvisor-kernel-platform/BENCHMARKS_VDSO.md`](../../crates/rvisor-kernel-platform/BENCHMARKS_VDSO.md)

### 1. Dirty-Page Scanning (`cargo bench -p rvisor-kernel-platform --bench dirty_pages`, commit `14e8e4a`, 5 runs, Linux 6.18.58 WSL2)

| Backing (64 MiB / 16,384 pages) | Pattern | `pread64` Median | `PAGEMAP_SCAN` Median | Speedup |
|---|---|---:|---:|---:|
| `SharedMemfd` | `0% clean` | 21.1 µs | **1.0 µs** | **20.65×** |
| `SharedMemfd` | `1% sparse` | 29.1 µs | **16.1 µs** | **1.85×** |
| `SharedMemfd` | `100% dense` | 212.3 µs | **147.5 µs** | **1.46×** |
| `PrivateAnon` | `0% clean` | 23.5 µs | **1.0 µs** | **22.86×** |
| `PrivateFile` | `100% dense` | **208.9 µs** | 316.6 µs | 0.67× (`pread64` kept) |

*`UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` (64 MiB `SharedMemfd`, zero fault-handler thread): `10.4 µs` clean scan, `43.9 µs` 1%-dirty scan+rearm, `553.3 ns/page` in-kernel WP fault.*

### 2. Syscall Trap & 4 KiB MM Operations (`cargo bench -p rvisor-kernel-platform --bench trap_cost`, commit `30ab38f`, 5 runs, Linux 6.18.58 WSL2)

| Backend | Syscall p50 Median (Min–Max, Unpinned) | Syscall p50 (`taskset -c 0`) | 4 KiB `map` p50 | 4 KiB `protect` p50 | 4 KiB `unmap` p50 |
|---|---:|---:|---:|---:|---:|
| Native Linux raw `syscall` | 0.085 µs (mean, 0.079–0.090) | 0.081 µs (mean) | — | — | — |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`)** | **1.44 µs** (1.40–1.82) | 107.94 µs | 4.97 µs | 0.83 µs | 1.37 µs |
| `SeccompTrapPlatform` (`spin_ns = 0`, pure futex) | 56.42 µs (53.48–58.10) | **5.91 µs** | 67.12 µs | 54.10 µs | 57.73 µs |
| `KvmPlatform` (**nested AMD-V under WSL2/Hyper-V — NOT realistic bare-metal KVM**) | 8.01 µs (6.63–8.34) | 6.68 µs | **0.09 µs** | **0.05 µs** | **0.10 µs** |
| `PtracePlatform` (`PTRACE_SYSEMU`) | 16.01 µs (15.44–16.24) | 7.24 µs | 68.05 µs | 61.44 µs | 65.72 µs |

### 3. x86-64 ELF64 vDSO `clock_gettime(CLOCK_MONOTONIC)` (`cargo test --release -p rvisor-kernel-platform --test acceptance_k5_vdso_x86_64 bench_k5_x86_64_vdso_vs_ptrace_vs_native -- --ignored --nocapture`, commit `fff6bb6`, 2 runs, Linux 6.18.58 WSL2)

| Path (`CLOCK_MONOTONIC`) | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO |
|---|---:|---:|---:|
| Native Linux `clock_gettime` (glibc + Linux vDSO) | 15.54 ns (15.44–15.75) | 15.73 ns (15.66–15.87) | 1.00× |
| **Guest rvisor x86-64 vDSO (`PtracePlatform`, 0 traps)** | **18.63 ns** (18.25–19.00) | **18.53 ns** (18.35–18.84) | **1.18×–1.20×** (**~1,029×–1,041×** vs ptrace trap) |
| Native Linux `clock_gettime` (raw `syscall`) | 131.26 ns (130.90–131.67) | 127.86 ns (127.54–128.21) | 8.13×–8.45× |
| Guest `PtracePlatform` trapping `SYS_CLOCK_GETTIME` | 19.18 µs (p50 15.57 µs) | 19.28 µs (p50 15.53 µs) | ~1,230× |

### 4. `KvmPlatform` Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (`cargo bench -p rvisor-kernel-platform --bench trap_cost`, commit `60bb13a`, 5 runs, Linux 6.18.58 WSL2)

| Mapping Size & Granularity | `map` p50 Median (Min–Max) | `wp-protect` p50 Median (Min–Max) | `unmap` p50 Median (Min–Max) | Guest PT RAM (`pt_pages`) |
|---|---:|---:|---:|---:|
| 256 MiB (4 KiB PTEs) | 252.97 µs (251.87–257.17) | 40.98 µs (40.75–41.04) | 425.15 µs (421.42–436.65) | 528 KiB (132) |
| **256 MiB (2 MiB PDEs)** | **0.80 µs** (0.79–0.80, **316×**) | **0.35 µs** (0.34–0.35, **117×**) | **1.19 µs** (1.19–1.20, **357×**) | **12 KiB** (3, **44×**) |
| 4 GiB (4 KiB PTEs) | 4,120.31 µs (4,091.57–4,233.44) | 672.14 µs (663.93–679.74) | 6,942.13 µs (6,868.91–7,088.61) | 8,224 KiB (2,056) |
| **4 GiB (2 MiB PDEs)** | **11.80 µs** (11.75–12.09, **349×**) | **4.90 µs** (4.87–5.02, **137×**) | **18.05 µs** (17.90–18.48, **385×**) | **24 KiB** (6, **343×**) |

*Bulk MM operations measure pure in-process host-RAM page-table updates and `tlb_gen` increments on an idle address space (zero VM entries); when a vCPU is concurrently active, `protect`/`unmap` adds one cross-thread `shootdown_space` kick.*

## Explicitly Unverified on Local Host

- **Bare-metal x86-64 KVM trap latency:** local `/dev/kvm` runs nested AMD-V under WSL2/Hyper-V; bare-metal KVM timings must be measured on bare-metal Linux.
- **Native arm64 runtime execution:** verified via GitHub Actions `CI/Linux (arm64)` and local `aarch64-unknown-linux-musl` cross-check/clippy, not executed natively on this x86-64 machine.
- **Kernel/hardware fallback branches not active on this host:** Linux `< 6.7` `PAGEMAP_SCAN` `ENOTTY` fallback (host is 6.18.58), host page sizes `> 4 KiB` (host is 4 KiB), `KvmPlatform` `!has_sync_regs` fallback (host supports `KVM_CAP_SYNC_REGS`), and `CPUID` leaf `0x15` non-zero `ecx` TSC frequency path (Zen 5 returns `ecx == 0`, exercising the calibrated `CLOCK_MONOTONIC_RAW` fallback).
