# Platform (x86-64) Swath Status

Owns: the x86-64 side of `rvisor-kernel-arch` (shared contract crate) and `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, `KvmPlatform`, and x86-64 ELF64 vDSO + `vvar`).

Coordinated with:
- `platform-arm64` lead ([#7](https://github.com/motivic-ai/rvisor/issues/7), [#22](https://github.com/motivic-ai/rvisor/issues/22), [#77](https://github.com/motivic-ai/rvisor/pull/77)) — symmetric multi-arch interfaces with zero fork (`ActiveArch`, `BackingRegistry`, `ptrace/mod.rs`, `SeccompTrapConfig { spin_ns }`, `vdso/mod.rs` / `VvarData`), plus cross-arch seccomp-trap security audit and `F_SEAL_WRITE` `EBUSY` handoff
- `kernel` lead ([#2](https://github.com/motivic-ai/rvisor/issues/2), [#20](https://github.com/motivic-ai/rvisor/issues/20), [#124](https://github.com/motivic-ai/rvisor/issues/124), [#172](https://github.com/motivic-ai/rvisor/issues/172)) — `Host` / `Platform` / `rvisor-kernel-arch` seam and Gate G1 verification across `PtracePlatform`, `SeccompTrapPlatform`, and `KvmPlatform`
- `devex` lead ([#200](https://github.com/motivic-ai/rvisor/issues/200)) — freestanding 6-syscall static guest (`scoreboard_guest.c`) and 3-column (`native Linux | runsc | rvisor`) platform scoreboard handoff
- `orchestrator` ([#20](https://github.com/motivic-ai/rvisor/issues/20), [#51](https://github.com/motivic-ai/rvisor/issues/51), [#54](https://github.com/motivic-ai/rvisor/issues/54), [#129](https://github.com/motivic-ai/rvisor/issues/129)) — contract decisions, reproducible benchmarks, and CI verification

## Host Environment

All local x86-64 verification and benchmarks below were run on:
- **Hardware:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, 80 GiB RAM allocated to Linux VM, 64-byte cache lines, 4 KiB pages)
- **OS / Kernel:** Ubuntu 24.04 x86-64 under WSL 3.0.5 — `Linux 6.18.58.1-microsoft-standard-WSL2` (upgraded from `6.6.87.2-microsoft-standard-WSL2` per [#54](https://github.com/motivic-ai/rvisor/issues/54); earlier measurements stay labeled `6.6.87.2`)
- **Toolchain:** `rustc 1.100.0` (with `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` targets)
- **Comparator:** `/usr/local/bin/runsc` — `runsc version release-20261123.2; spec: 1.2.1` (`--rootless --network=none --platform=<systrap|kvm|ptrace> do`)
- **Empirically verified host capabilities:**
  - `PTRACE_SYSEMU`, `PTRACE_GETREGSET(NT_PRSTATUS)`, `PTRACE_GETREGSET(NT_PRFPREG)`: **supported**
  - `SECCOMP_RET_TRAP` + `SIGSYS` `ucontext_t`: **supported**
  - `PAGEMAP_SCAN` ioctl (`0xc0606610`) & `userfaultfd(UFFD_USER_MODE_ONLY)` with `UFFD_FEATURE_WP_ASYNC` + `UFFD_FEATURE_WP_UNPOPULATED`: **supported** on Linux 6.18.58
  - `/dev/kvm`: **accessible** (KVM API v12, `KVM_CAP_NR_MEMSLOTS = 32764`, `KVM_CAP_EXT_CPUID = 1`, `KVM_CAP_XSAVE = 1`, `KVM_CAP_IMMEDIATE_EXIT = 1`, `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 = 3`, `KVM_CAP_X86_DISABLE_EXITS = 14`, `KVM_CAP_SYNC_REGS`) via **nested virtualization** (AMD-V under Microsoft Hyper-V). KVM is live-tested functionally; **KVM timings under nested virtualization (both `KvmPlatform` and `runsc --platform=kvm`) are NOT realistic bare-metal KVM timings** and are explicitly labeled everywhere.
  - `arch_prctl(ARCH_SET_CPUID)`: returns `-ENODEV` (`19`) on AMD Zen 5 under Hyper-V/WSL2 (`cpu_feature_masking = false` on `PtracePlatform` and `SeccompTrapPlatform`; `true` on `KvmPlatform` via `KVM_SET_CPUID2`).

## Status Summary

| Package / Deliverable | Crate(s) | PR | Status | Notes |
|---|---|---|---|---|
| **Multi-arch x86-64 + Issue #20 contracts** (`[contract]`) | `rvisor-kernel-{abi,arch,core,...}` | [#46](https://github.com/motivic-ai/rvisor/pull/46) | **Merged (`7056d64`)** | `rvisor-kernel-arch::x86_64` (`UserRegs`, 512B FXSAVE `FpState`, `CpuFeatures`, `X86_64_LAYOUT`, `rt_sigframe` build/parse, `SIGRETURN_TRAMPOLINE`, full x86-64 syscall table incl. legacy syscalls), FP out of `Regs`, `RegionId` private-vs-backing split, scoped `test-host`, object-safe `&dyn Platform` with `SpaceId`/`VcpuId`. |
| **`LinuxHost` `PAGEMAP_SCAN` fast path + dirty-page benchmark** | `rvisor-kernel-platform` | [#52](https://github.com/motivic-ai/rvisor/pull/52) | **Merged (`087759c`)** | Linux 6.7+ `PAGEMAP_SCAN` (`vec_len = 256 <= 512`) for `SharedMemfd`/`PrivateAnon` on 4 KiB hosts with cached `< 6.7` fallback; keeps `PrivateFile` on `pread64`; committed `benches/dirty_pages.rs` + 5-run `BENCHMARKS.md`. |
| **x86-64 G1 gate binary (`spinloop`) + cross-platform Gate G1 verification** | `target/fixtures/x86_64-linux-musl/spinloop`, `rvisor-kernel-sys` | [#167](https://github.com/motivic-ai/rvisor/pull/167), [#172](https://github.com/motivic-ai/rvisor/issues/172) | **Verified** | All 4 live x86-64 Gate G1 tests from #167 verified across `PtracePlatform`, `SeccompTrapPlatform`, and `KvmPlatform` (180/180 consecutive runs, 0 failures, zero platform changes needed). |
| **x86-64 `PtracePlatform` (R3)** | `rvisor-kernel-platform` | [#116](https://github.com/motivic-ai/rvisor/pull/116), [#146](https://github.com/motivic-ai/rvisor/pull/146) | **Merged (`5065f67`, `c05bb40`)** | 1:1 API parity with `arm64::PtracePlatform` (`new`, `with_registry`, `registry`, `stub_pid`), sharing `BackingRegistry` and `ptrace/mod.rs`. Raw-cloned `rseq`-free spawner, `PTRACE_SYSEMU`, `rdtscp` co-scheduling, deterministic RAII reap; 11/11 tests in `tests/acceptance_r3_x86_64.rs`. [#146](https://github.com/motivic-ai/rvisor/pull/146) fixed [#129](https://github.com/motivic-ai/rvisor/issues/129) for LA57 CI runners (`1 << 60` non-canonical address). |
| **x86-64 `KvmPlatform` (K1: warden on host) + 2 MiB huge pages (`PDE_PS`)** | `rvisor-kernel-platform` | [#123](https://github.com/motivic-ai/rvisor/pull/123), [#158](https://github.com/motivic-ai/rvisor/pull/158) | **Merged (`fd7ed61`, `78f9cd0`)** | Swappable whole-region memslots via `BackingRegistry` (never hugetlbfs/mlock), 4-level guest page tables + `LSTAR`/`KVM_SYNC_X86_REGS` fast path, `FXSAVE_FP_LAYOUT`-capped CPUID/XCR0, CVE-2012-0217 high-canonical `rip` guard, direct 2 MiB `PDE_PS` installation + transparent sub-2 MiB split + `SpaceQuiesceGuard` live split/promote quiescing, exact 4 KiB `KVM_GET_DIRTY_LOG` underneath 2 MiB PDEs; 22/22 live tests in `tests/acceptance_kvm_x86_64.rs`. |
| **x86-64 `SeccompTrapPlatform` (K3: zero-ptrace) + cross-arch security hardening** | `rvisor-kernel-platform` | [#122](https://github.com/motivic-ai/rvisor/pull/122), [#180](https://github.com/motivic-ai/rvisor/pull/180), [#201](https://github.com/motivic-ai/rvisor/pull/201) | **Merged (`91d9007`, `528d4e3`, `884ed38`)** | Zero `ptrace`, sealed `code_memfd` (`F_SEAL_WRITE` populated via `write_all` + `INIT_LOCK` so concurrent `fork()`/`clone()` never triggers `EBUSY`), split Thread 0 (MM) / Thread 1 (vCPU) with separate `SECCOMP_RET_KILL_PROCESS` BPF filters and exact `[start+2..end)` IP bounds, RO `MmReqPage` (`O_RDONLY` fd -> `!VM_MAYWRITE`), `KICK_SIG = 64` (RT signal strictly lower-priority than synchronous `#PF`/`SIGSYS`, drained in loop to `-EAGAIN`), bounded 500 ms internal RPC deadlines + unconditional timeout `FUTEX_WAKE`, `pidfd_open`/`reap_lock`; 16/16 tests in `tests/acceptance_systrap_x86_64.rs`. Cross-audit handoff posted on [#7](https://github.com/motivic-ai/rvisor/issues/7) and [#77](https://github.com/motivic-ai/rvisor/pull/77). |
| **Unified trap-cost, page-fault round-trip & 3-column `runsc` guest scoreboard** | `rvisor-kernel-platform` | [#137](https://github.com/motivic-ai/rvisor/pull/137), [#195](https://github.com/motivic-ai/rvisor/pull/195) | **Merged (`9b4a00d`, `580ffaf`)** | Committed `benches/trap_cost.rs` (syscall trap, pure 4 KiB `#PF -> map -> resume -> next #PF` round trip, 4 KiB MM ops, KVM 2 MiB bulk MM), freestanding 6-syscall `benches/guests/scoreboard_guest.c` (`noop`/`syscall`/`pagefault`, 9,728 B), and 3-column `benches/runsc_scoreboard.rs` (`native Linux \| runsc \| rvisor`) with 5-run baselines in `BENCHMARKS.md`. Handed off to `devex` in [#200](https://github.com/motivic-ai/rvisor/issues/200). |
| **x86-64 ELF64 vDSO + seqlock `vvar` (Package K5)** | `rvisor-kernel-platform` | [#141](https://github.com/motivic-ai/rvisor/pull/141) | **Merged (`321cb31`)** | Single 4 KiB ELF64 vDSO (`LINUX_2.6` symbols `__vdso_clock_gettime`, `__vdso_gettimeofday`, `__vdso_time`, `__vdso_clock_getres` plus weak aliases; 521B PIC stack-free `.text`), 1:1 shared `VvarData`/`VvarUpdater` with arm64 K5 (#82), `lfence; rdtsc` seqlock + syscall fallback, clone generation counter, live host glibc `dlopen`/`dlvsym` verified, cross-backend (`ptrace`, `systrap`, `kvm`) acceptance tests + `BENCHMARKS_VDSO.md`. |
| **Fallback-path injection coverage** | `rvisor-kernel-platform` | [#188](https://github.com/motivic-ai/rvisor/pull/188) | **Merged (`d07905c`)** | Zero-overhead injection tests covering (a) no-`PAGEMAP_SCAN` (`ENOTTY` caching + 1,091-host-page multi-batch + `PrivateFile` CoW ground-truth parity), (b) live `/dev/kvm` `!has_sync_regs` full lifecycle (`use_sysret_fast_path`, `#PF(READ/WRITE/EXEC)`, TLS, CR3 switch, FP, live 2 MiB split/promote + kick), and (c) `CPUID` leaf `0x15` non-zero `ecx` + `!has_invariant_tsc()` fallback. |
| **Swath handbook updates** | `docs/swaths/platform-x86.md` | [#154](https://github.com/motivic-ai/rvisor/pull/154), [#205](https://github.com/motivic-ai/rvisor/pull/205) | **Merged (`6f9db43`); current** | Updated through Pass 2 (`884ed38`). |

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
   - Pure `SECCOMP_RET_TRAP` + shared-memory spin (`SeccompTrapConfig { spin_ns: 50_000 }`) achieves `1.40 µs` p50 in `trap_cost` (post-PR #180 hardening) and `1.512 µs` in `runsc_scoreboard` — beating `runsc --platform=systrap` (`2.108 µs`) by `1.39×` in the same-run 3-column comparison — while strictly enforcing `X86_64_LAYOUT` and keeping `SeccompTrapConfig { spin_ns }` 1:1 with `platform-arm64`.
   - Binary-rewriting syscall-site patching (gVisor `usertrap` style) requires a fixed `< 2 GiB` trap-table hole in `X86_64_LAYOUT` (`[contract]`) and stub-private (`MAP_PRIVATE`) text pages; deferred unless end-to-end M7 workloads show syscall-site patching is worth the complexity.
4. **Empirical Pitfalls Resolved:**
   - **LA57 CI runners ([#129](https://github.com/motivic-ai/rvisor/issues/129) / [#146](https://github.com/motivic-ai/rvisor/pull/146)):** `1 << 48` is canonical user space on 5-level paging (LA57) hosts; hardware `#GP` non-canonical tests use `1 << 60`.
   - **Single-CGU `global_asm!` label uniqueness ([#122](https://github.com/motivic-ai/rvisor/pull/122)):** Local assembly labels are disjoint across backends (`.Lspawner_*`/`.Lstub_*` vs `.Lsystrap_spawner_*`/`.Lst_*`).
   - **`F_SEAL_WRITE` `EBUSY` under concurrent `fork()`/`clone()` ([#201](https://github.com/motivic-ai/rvisor/pull/201)):** Never populate a `MFD_ALLOW_SEALING` memfd via temporary `MAP_SHARED | PROT_WRITE` before calling `F_ADD_SEALS(F_SEAL_WRITE)` — another thread's `fork()`/`clone()` can inherit that VMA (`i_mmap_writable > 0`) and trigger `EBUSY` (`errno 16`). Serialize init with `INIT_LOCK` and populate via `sys::write_all` from a private buffer.
   - **Single-core spin vs futex trade-off ([#137](https://github.com/motivic-ai/rvisor/pull/137), commit `30ab38f`):** On multi-core hosts, `spin_ns = 50_000` is `1.44 µs` vs `56.42 µs` for pure futex; pinned to 1 CPU (`taskset -c 0`), spinning degrades to `107.94 µs` (`~2 × 50 µs`) while `SeccompTrapConfig::pure_futex()` drops to `5.91 µs`.
   - **Linux 6.18.58 `PAGEMAP_SCAN` `vec_len <= 512` ([#52](https://github.com/motivic-ai/rvisor/pull/52)):** `LinuxHost` caps `PAGEMAP_SCAN_VEC_LEN = 256` to avoid the Linux 6.18 `PAGEMAP_WALK_SIZE` tail double-counting bug.
   - **Eager sparse anonymous `mmap` on non-KVM platforms ([#195](https://github.com/motivic-ai/rvisor/pull/195)):** Installing a sparse `memfd` backing eagerly at `SYS_mmap` time drops 4 MiB anonymous `mmap`+touch from `8.751` to `1.979 µs/page` (`4.4×`) on `SeccompTrapPlatform` and from `106.542` to `1.950 µs/page` (`55×`) on `PtracePlatform` while leaving untouched pages uncommitted.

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

### 2. Syscall Trap, Page-Fault Round Trip & 4 KiB MM Operations (`cargo bench -p rvisor-kernel-platform --bench trap_cost`, commit `8aac470` [5 runs, post-PR #180 hardening] & `30ab38f` [single-core & 4 KiB MM], Linux 6.18.58 WSL2)

| Backend | Syscall p50 Median (Min–Max, `8aac470`) | Page-Fault Round Trip p50 Median (Min–Max, `8aac470`) | Syscall p50 (`taskset -c 0`, `30ab38f`) | 4 KiB `map` / `protect` / `unmap` p50 (`30ab38f`) |
|---|---:|---:|---:|---:|
| Native Linux raw `syscall` | 0.082 µs (mean, Run 1) | — | 0.081 µs (mean) | — |
| **`SeccompTrapPlatform` (`spin_ns = 50_000`)** | **1.40 µs** (1.34–1.42) | **6.92 µs** (6.82–6.97) | 107.94 µs | 4.97 / 0.83 / 1.37 µs |
| `SeccompTrapPlatform` (`spin_ns = 0`, pure futex) | 49.54 µs (48.97–51.13) | 120.10 µs (119.34–124.65) | **5.91 µs** | 67.12 / 54.10 / 57.73 µs |
| `KvmPlatform` (**nested AMD-V — NOT bare-metal KVM**) | 7.72 µs (7.44–7.75) | 9.18 µs (9.15–9.29) | 6.68 µs | **0.09 / 0.05 / 0.10 µs** |
| `PtracePlatform` (`PTRACE_SYSEMU`) | 14.82 µs (14.75–15.22) | 102.89 µs (101.31–103.19) | 7.24 µs | 68.05 / 61.44 / 65.72 µs |

### 3. Three-Column Guest Scoreboard: `native Linux` | `gVisor runsc` | `rvisor` (`cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard`, commit `8aac470`, 5 runs, Linux 6.18.58 WSL2)

Exact same 9,728-byte freestanding static ELF64 (`scoreboard_guest.c`), compared against `/usr/local/bin/runsc` (**`runsc version release-20261123.2; spec: 1.2.1`**). Column 3 runs on `rvisor-kernel-platform` via a minimal 6-syscall ELF64 runner (not full `rvisor-warden`).

| Runtime / Platform | `SYS_getpid` ns Median (Min–Max) | Page-Fault Touch µs/page Median (Min–Max) | `mmap` + Fault µs/page Median (Min–Max) |
|---|---:|---:|---:|
| **Column 1 — Native Linux** | **81.20** (77.01–100.14) | **1.226** (1.020–1.302) | **1.229** (1.023–1.304) |
| **Column 2 — `runsc --platform=systrap`** | **2,107.71** (2,095.40–2,169.63) | **2.229** (2.098–2.496) | **2.340** (2.211–2.620) |
| **Column 2 — `runsc --platform=kvm` (nested, Ring-0 `bluepill`)** | **694.16** (689.43–716.78) | **8.206** (8.016–8.902) | **8.417** (8.191–9.093) |
| **Column 2 — `runsc --platform=ptrace`** | **60,855.62** (59,322.09–61,295.67) | **2.523** (2.283–2.794) | **2.696** (2.440–2.921) |
| **Column 3 — `rvisor SeccompTrap` (`50us`, eager anon `mmap`)** | **1,511.81** (1,473.73–1,656.63) | **1.925** (1.849–2.199) | **1.979** (1.901–2.291) |
| **Column 3 — `rvisor SeccompTrap` (`50us`, lazy 4 KiB `#PF`)** | *(same)* | **8.735** (8.528–9.440) | **8.751** (8.544–9.469) |
| **Column 3 — `rvisor KvmPlatform` (nested, host warden, eager 2 MiB)** | **7,965.16** (7,664.44–8,134.74) | **9.210** (8.835–10.279) | **9.318** (8.932–10.387) |
| **Column 3 — `rvisor KvmPlatform` (nested, host warden, lazy 4 KiB `#PF`)** | *(same)* | **19.825** (18.693–20.225) | **19.855** (18.718–20.271) |
| **Column 3 — `rvisor PtracePlatform` (eager anon `mmap`)** | **17,734.81** (17,573.94–17,931.29) | **1.817** (1.704–1.911) | **1.950** (1.847–2.046) |
| **Column 3 — `rvisor PtracePlatform` (lazy 4 KiB `#PF`)** | *(same)* | **106.406** (102.422–107.611) | **106.542** (102.488–107.685) |

### 4. x86-64 ELF64 vDSO `clock_gettime(CLOCK_MONOTONIC)` (`acceptance_k5_vdso_x86_64`, commit `fff6bb6`, 2 runs, Linux 6.18.58 WSL2)

| Path (`CLOCK_MONOTONIC`) | Run 1 Avg (Spread) | Run 2 Avg (Spread) | Relative to Native vDSO |
|---|---:|---:|---:|
| Native Linux `clock_gettime` (glibc + Linux vDSO) | 15.54 ns (15.44–15.75) | 15.73 ns (15.66–15.87) | 1.00× |
| **Guest rvisor x86-64 vDSO (`PtracePlatform`, 0 traps)** | **18.63 ns** (18.25–19.00) | **18.53 ns** (18.35–18.84) | **1.18×–1.20×** (**~1,029×–1,041×** vs ptrace trap) |
| Native Linux `clock_gettime` (raw `syscall`) | 131.26 ns (130.90–131.67) | 127.86 ns (127.54–128.21) | 8.13×–8.45× |
| Guest `PtracePlatform` trapping `SYS_CLOCK_GETTIME` | 19.18 µs (p50 15.57 µs) | 19.28 µs (p50 15.53 µs) | ~1,230× |

### 5. `KvmPlatform` Bulk MM: 4 KiB PTE vs 2 MiB Huge PDE (`trap_cost`, commit `60bb13a`, 5 runs, Linux 6.18.58 WSL2)

| Mapping Size & Granularity | `map` p50 Median (Min–Max) | `wp-protect` p50 Median (Min–Max) | `unmap` p50 Median (Min–Max) | Guest PT RAM (`pt_pages`) |
|---|---:|---:|---:|---:|
| 256 MiB (4 KiB PTEs) | 252.97 µs (251.87–257.17) | 40.98 µs (40.75–41.04) | 425.15 µs (421.42–436.65) | 528 KiB (132) |
| **256 MiB (2 MiB PDEs)** | **0.80 µs** (0.79–0.80, **316×**) | **0.35 µs** (0.34–0.35, **117×**) | **1.19 µs** (1.19–1.20, **357×**) | **12 KiB** (3, **44×**) |
| 4 GiB (4 KiB PTEs) | 4,120.31 µs (4,091.57–4,233.44) | 672.14 µs (663.93–679.74) | 6,942.13 µs (6,868.91–7,088.61) | 8,224 KiB (2,056) |
| **4 GiB (2 MiB PDEs)** | **11.80 µs** (11.75–12.09, **349×**) | **4.90 µs** (4.87–5.02, **137×**) | **18.05 µs** (17.90–18.48, **385×**) | **24 KiB** (6, **343×**) |

*Bulk MM operations measure pure in-process host-RAM page-table updates and `tlb_gen` increments on an idle address space (zero VM entries); when a vCPU is concurrently active, `protect`/`unmap` adds one cross-thread `shootdown_space` kick.*

## Explicitly Unverified on Local Host

- **Bare-metal x86-64 KVM timings:** local `/dev/kvm` runs nested AMD-V under WSL2/Hyper-V; bare-metal timings for both `KvmPlatform` and `runsc --platform=kvm` must be measured on bare-metal Linux.
- **Native arm64 runtime execution:** verified via GitHub Actions `CI/Linux (arm64)` and local `aarch64-unknown-linux-musl` cross-check/clippy, not executed natively on this x86-64 machine.
- **Non-4 KiB host kernels (`host_page_size > 4 KiB`):** local host uses 4 KiB pages; 16 KiB / 64 KiB Linux arm64 hosts were not exercised locally.
- **Native pre-6.7 kernels / older KVM / Intel leaf-`0x15` silicon:** now covered deterministically via live and unit injection tests on `main` ([#188](https://github.com/motivic-ai/rvisor/pull/188)), but not executed on physical pre-6.7 kernels, pre-`SYNC_REGS` KVM, or Intel CPUs returning non-zero CPUID leaf `0x15` `ecx`.
