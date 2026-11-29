# Platform (arm64) Swath Status

Owns: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (shared contract crate) and `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `PtracePlatform`, `SeccompTrapPlatform`, and future `KvmPlatform` on arm64 Linux).

Coordinated with:
- `platform-x86` lead ([#7](https://github.com/motivic-ai/rvisor/issues/7), [#22](https://github.com/motivic-ai/rvisor/issues/22), PR [#46](https://github.com/motivic-ai/rvisor/pull/46), PR [#52](https://github.com/motivic-ai/rvisor/pull/52)) — symmetric multi-arch interfaces with zero fork
- `kernel` lead ([#2](https://github.com/motivic-ai/rvisor/issues/2), [#20](https://github.com/motivic-ai/rvisor/issues/20)) — `Host` / `Platform` / `rvisor-kernel-arch` seam
- `orchestrator` ([#14](https://github.com/motivic-ai/rvisor/issues/14), [#20](https://github.com/motivic-ai/rvisor/issues/20), [#51](https://github.com/motivic-ai/rvisor/issues/51)) — hardware constraints, contract decisions, and reproducible benchmarks

## Status Summary

| Package | Crate(s) | Branch / PR | Status | Notes |
|---|---|---|---|---|
| **A1** | `rvisor-kernel-arch` | `platform-arm64-a1` / [#39](https://github.com/motivic-ai/rvisor/pull/39) (`[contract]`) | **Merged (`3821a73`)** | Arm64 `rt_sigframe` build/parse (`fpsimd_context` + `(0,0)` terminator + `pstate` validation incl. `SS_BIT` bit 21 and live `SSBS` bit 12), `mov x8, #139; svc #0` trampoline, shared `stack` (ELF64 + `PT_NULL` + 16B-aligned initial stack builder + duplicate auxv check), shared `Arch` seam. 20/20 tests pass on macOS arm64, Linux arm64, and Linux x86-64 CI. |
| **R3** | `rvisor-kernel-platform` | `platform-arm64-r3` / [#40](https://github.com/motivic-ai/rvisor/pull/40) (`[platform]`) | **Merged (`6493af3`)** | Zero-dep raw Linux syscalls (`aarch64` + `x86_64`), `BackingRegistry` (`Arc<OwnedFd>`), `PortableHost`, `LinuxHost` (arm64 + x86-64), arm64 `PtracePlatform` (raw `SYS_CLONE` ctrl thread with `CLONE_SETTLS(0)`, masked signals, guard page, no glibc `rseq` inheritance; `PTRACE_SYSEMU`; `NT_PRSTATUS`/`NT_PRFPREG`/`NT_ARM_TLS`; `x7` recovery + unconditional `NT_ARM_SYSTEM_CALL = -1`; latched cross-thread `kick`; 4 KiB page-size guard; streaming `/proc/<pid>/maps` unmap; deterministic zero-zombie RAII reap), and `BENCHMARKS.md`. 18/18 tests pass on Linux 6.12 arm64 (via `cargo xtask linux-test`) + both CI runners green. |
| **K3** | `rvisor-kernel-platform` | `platform-arm64-k3` | **In progress** | Arm64 `SeccompTrapPlatform`: zero `ptrace`, `SECCOMP_RET_TRAP` IP-range BPF filter, in-stub `SA_SIGINFO | SA_ONSTACK` signal handlers with stub-local `SA_RESTORER`, exact `ESR_EL1` fault access precision (`ESR_MAGIC = 0x45535201` -> `Access::{READ,WRITE,EXEC}`), shared-memory spin-then-futex MM & vCPU ring, and head-to-head `native` vs `PtracePlatform` vs `SeccompTrapPlatform` benchmarks. |
| **Issue #20 Adaptation** | `rvisor-kernel-arch`, `rvisor-kernel-platform` | Waiting on PR [#46](https://github.com/motivic-ai/rvisor/pull/46) | **Ready to adapt** | Verified PR [#46](https://github.com/motivic-ai/rvisor/pull/46)'s arm64 ABI/arch constants empirically on Linux 6.12 arm64. Once #46 merges (`FpState` out of `Regs`, `CpuFeatures`, unified `RegionId` + private-vs-backing `Host`, object-safe `&dyn Platform`), we will immediately update arm64 `signal.rs`, `PtracePlatform`, and `SeccompTrapPlatform` (and unify `LinuxHost` with PR [#52](https://github.com/motivic-ai/rvisor/pull/52)). |
| **K1 / K2** | `rvisor-kernel-platform` | Blocked by hardware ([#14](https://github.com/motivic-ai/rvisor/issues/14)) | **Deferred** | No `/dev/kvm` in macOS Docker Desktop LinuxKit VM. Module tree reserves `src/kvm/arm64.rs`. |
| **G1 Gate** | `rvisor-warden` + fixtures | Waiting on kernel R8 | **Fixtures verified** | Both `spinloop` and `spinloop-raw-sigaction` (with deterministic `ready\n` from #34) compile cleanly for `aarch64-unknown-linux-musl`. Will run full G1 on arm64 as soon as R8 lands. |

## What Other Swaths Can Rely On Now (Merged on `main`)

### 1. `rvisor-kernel-arch` (PR [#39](https://github.com/motivic-ai/rvisor/pull/39))
- **`#![forbid(unsafe_code)]`**, zero external dependencies (`rvisor-kernel-abi` only).
- **Shared `Arch` trait items:** `PLATFORM_NAME` (`"aarch64"`), `SIGRETURN_TRAMPOLINE`, `RED_ZONE_SIZE` (`0`), `init_user_regs`, `save_syscall_restart_state`, `prepare_syscall_restart`, `prepare_restart_syscall_block`, `fp_state`, `fp_state_mut`.
- **Uniform signal-frame types:** `SignalFrameError`, `SignalFrameLayout`, `BuiltSignalFrame<R>`, `RestoredSignalState<R>`.
- **Arm64 signal frames (`rvisor_kernel_arch::arm64::signal`):**
  - Exact Linux 6.12 arm64 `rt_sigframe` (4688 bytes total, 16-byte aligned): `siginfo_t` at `+0` (128B), `ucontext_t` at `+128` (4560B), `uc_mcontext` at `uc + 176` (4384B), `__reserved` at `sc + 288` (4096B), `fpsimd_context` (`FPSIMD_MAGIC = 0x46508001`, 528B, field order `(head, fpsr, fpcr, vregs)`) at `__reserved + 0`, `(0, 0)` end marker at `__reserved + 528`.
  - Functions: `build_rt_sigframe`, `build_rt_sigframe_into` (zero-allocation), `parse_rt_sigframe`, `parse_rt_sigframe_at`, `restore_rt_sigframe`, `parse_ucontext`, `validate_user_pstate`, `sanitize_user_pstate`.
  - Preserves `tpidr_el0`; loads `ARM64_LAYOUT.sigreturn_trampoline_addr` into `x30` when `SA_RESTORER` is unset; gates `fault_address` on `(SIGSEGV | SIGBUS) && si_code > 0`; enforces altstack underflow checks even for nested non-`SA_ONSTACK` signals already on an enabled altstack; rejects `PSTATE.SS` (bit 21), non-EL0t modes, `MODE32`, `DAIF`, and `RES0_MASK` while accepting real ARMv8.6-A EL0t `0x6000_1000` (`SSBS`).
- **Arm64 trampoline (`rvisor_kernel_arch::arm64::trampoline`):**
  - `SIGRETURN_TRAMPOLINE_BYTES` = `[0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4]` (`mov x8, #139; svc #0`), plus `sigreturn_trampoline_page() -> [u8; 4096]` (remaining bytes zero = `UDF #0`).
- **Shared ELF64 & initial stack builder (`rvisor_kernel_arch::stack`):**
  - `parse_elf64::<A: Arch>` validating `Elf64Ehdr` (64B) and `Elf64Phdr` (56B), ignoring `PT_NULL` slots per gABI.
  - `build_initial_stack::<A: Arch>` building 16-byte-aligned `argc`/`argv`/`envp`/`auxv`/`AT_RANDOM`/`AT_PLATFORM`/`AT_EXECFN` guest stack images and rejecting duplicate non-`AT_NULL` auxv keys.

### 2. `rvisor-kernel-platform` (PR [#40](https://github.com/motivic-ai/rvisor/pull/40))
- **Module tree (aligned with `platform-x86`):**
  - `src/sys/{mod,aarch64,x86_64}.rs` — zero-dep raw Linux syscalls via `core::arch::asm!` (async-signal-safe across `clone`, runs natively on both arm64 and x86-64 Linux).
  - `src/host/{mod,portable,linux}.rs` — `BackingRegistry`, `RegionKind`, `PortableHost`, `LinuxHost`.
  - `src/ptrace/{mod,arm64}.rs` — arm64 `PtracePlatform` (shaped for `x86_64.rs` to slot in beside `arm64.rs`).
  - `src/systrap/{mod,arm64}.rs` — in progress (Package K3).
- **Host/Platform backing contract:** `LinuxHost::alloc_region` backs regions with `memfd_create` + `MAP_SHARED` registered in `BackingRegistry` (`BackingId(region.id.0)`), with `Arc<OwnedFd>` pinning across concurrent `Platform::map` and `release_region`. `PtracePlatform` enforces 4 KiB host page size and Rule H2 (`ARM64_LAYOUT`).

## Empirical Linux 6.12 arm64 Findings & Engineering Decisions

Environment: Apple M3 Pro (11 cores, 18 GiB, macOS `25.1.0`), Docker Desktop `rvisor-dev:arm64` (`Linux 6.12.54-linuxkit #1 SMP aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, default Docker seccomp, `rustc 1.100.0`).

1. **glibc 2.35+ `rseq` inheritance crash in stub processes:** `std::thread::spawn` registers a per-thread glibc `rseq` struct in TLS (`0xffff_...`). Forking a stub via `clone(CLONE_FILES | SIGCHLD)` from a `std::thread` inherits `current->rseq`; once the stub unmaps inherited warden VMAs, the next return to EL0 runs `rseq_handle_notify_resume()` and faults (`SIGSEGV`, `SI_KERNEL`). Spawning the control thread via raw `SYS_CLONE` with `CLONE_SETTLS(0)`, masked signals, and a `PROT_NONE` stack guard page eliminates `rseq` inheritance cleanly.
2. **Unconditional `NT_ARM_SYSTEM_CALL = -1` clearing (settled by benchmark):** On arm64 Linux, `PTRACE_SYSEMU` clobbers `x7` to `0`, requiring a follow-up signal-delivery stop to recover `x7`. That stop runs Linux `do_signal()`, which falsely rewinds `pc -= 4` when `in_syscall(regs)` (`w8 != -1`) and `int32(x0) ∈ {-512, -513, -514, -516}` AND overwrites `x8 = 128` on subsequent guest syscall restart when `int32(x0) == -516`. Clearing `regs->syscallno = -1` unconditionally via `PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL = 0x404, &-1i32)` before the signal-delivery stop fixes both bugs and beat conditional clearing in the same run (`105.89 µs` vs `110.83 µs` avg) because conditional required an extra 272-byte `NT_PRSTATUS` read.
3. **Live `pstate` includes `SSBS` (`0x1000`):** Measured `0x6000_1000` in live EL0 signal handlers on Apple M3 Pro ARMv8.6-A. `pstate::FORBIDDEN_MASK` (`0xFFFF_FFFF_0CFF_E3FF`) permits `SSBS`, `DIT`, `TCO`, `BTYPE`, and `NZCV` while rejecting `SS` (bit 21), non-EL0t modes, `MODE32`, `DAIF`, and `RES0_MASK`.
4. **`/proc/self/pagemap` dirty-page semantics:** `MAP_PRIVATE` read-only files report dirty iff `(PRESENT && !FILE_OR_SHMEM) || SWAPPED`; `MAP_SHARED` `memfd` sets `PM_FILE` on present pages, so `LinuxHost` tracks `RegionKind` per region. Batched 1,024-entry `pread64` scans 16 MiB in `17.12 µs` (~913 GiB/s).
5. **`SECCOMP_RET_TRAP` & `ESR_MAGIC` verified in default Docker:** Confirmed a 4-instruction IP-range BPF filter traps guest `svc #0` below `0x7f00_0000_0000` while allowing stub syscalls above it, and `SIGSEGV` `ucontext_t.__reserved` carries `ESR_MAGIC = 0x45535201` giving exact `Access::{READ,WRITE,EXEC}` precision (`precise_fault_access = true`) for Package K3.

## Benchmark Summary

Full reproducible commands, machine specs, raw output, and decisions live in [`crates/rvisor-kernel-platform/BENCHMARKS.md`](../../crates/rvisor-kernel-platform/BENCHMARKS.md) (measured on Linux `6.12.54-linuxkit` aarch64 Docker on Apple M3 Pro, `rustc 1.100.0`, `--release`, commit `74bf2d4`):

| Operation | Sample Size | Avg | p50 | p95 |
|---|---:|---:|---:|---:|
| `PtracePlatform` `svc #0` (production: `x7` + uncond `NT_ARM_SYSTEM_CALL=-1`) | 2,000 | 105.89 µs | 108.50 µs | 120.71 µs |
| `PtracePlatform` `svc #0` (comparison: `x7` + cond `NT_ARM_SYSTEM_CALL=-1`) | 2,000 | 110.83 µs | 108.67 µs | 123.46 µs |
| `PtracePlatform` `svc #0` (baseline without `x7` workaround) | 2,000 | 75.33 µs | 74.29 µs | 82.71 µs |
| `PtracePlatform::map` (4 KiB) | 500 | 84.30 µs | 80.42 µs | 111.38 µs |
| `PtracePlatform::protect` (4 KiB) | 500 | 81.46 µs | 77.88 µs | 102.08 µs |
| `PtracePlatform::unmap` (4 KiB) | 500 | 82.65 µs | 78.88 µs | 103.58 µs |
| `PtracePlatform::kick` (cross-thread) | 50 | 78.17 µs | 72.46 µs | 112.08 µs |
| `LinuxHost::dirty_pages` (16 MiB / 4,096 pages, 256 dirty) | 100 | 17.12 µs/scan | — | — |

*K3 (`SeccompTrapPlatform` vs `PtracePlatform` vs native Linux) head-to-head numbers will be added as soon as `platform-arm64-k3` completes.*

## Hardware & Environment Constraints (Issue [#14](https://github.com/motivic-ai/rvisor/issues/14))

- **No `/dev/kvm`** in macOS Docker Desktop's LinuxKit VM -> arm64 KVM (K1/K2) cannot be run or benchmarked here.
- **No `CONFIG_USERFAULTFD` / no arm64 soft-dirty** -> M3 async write-protect dirty-page benchmarks cannot be run here.
- **Virtualized 11 vCPU / 7.7 GiB VM / 128B Apple Silicon cache lines** -> 64-thread, 64 GiB, and bare-metal Linux numbers cannot be verified here and will not be extrapolated.
