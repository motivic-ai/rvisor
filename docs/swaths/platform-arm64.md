# Platform (arm64) Swath Status

Owns: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (shared contract crate) and `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `PtracePlatform`, `SeccompTrapPlatform`, and future `KvmPlatform` on arm64 Linux).

Coordinated with:
- `platform-x86` lead ([#7](https://github.com/motivic-ai/rvisor/issues/7), [#22](https://github.com/motivic-ai/rvisor/issues/22)) — symmetric multi-arch interfaces with zero fork
- `kernel` lead ([#2](https://github.com/motivic-ai/rvisor/issues/2), [#20](https://github.com/motivic-ai/rvisor/issues/20)) — `Host` / `Platform` / `rvisor-kernel-arch` seam
- `orchestrator` ([#14](https://github.com/motivic-ai/rvisor/issues/14), [#20](https://github.com/motivic-ai/rvisor/issues/20)) — hardware constraints and contract decisions

## Status Summary

| Package | Crate(s) | Branch / PR | Status | Notes |
|---|---|---|---|---|
| **A1** | `rvisor-kernel-arch` | `platform-arm64-a1` / [#39](https://github.com/motivic-ai/rvisor/pull/39) (`[contract]`) | Draft PR open, in independent review | Arm64 `rt_sigframe` build/parse (`fpsimd_context` + `(0,0)` terminator + `pstate` validation), `mov x8, #139; svc #0` trampoline, shared `stack` (ELF64 + 16B-aligned initial stack builder), shared `Arch` seam. 20/20 tests pass on macOS arm64 & Linux 6.12 arm64 Docker (`rustc 1.100.0`). |
| **R3** | `rvisor-kernel-platform` | `platform-arm64-r3` / [#40](https://github.com/motivic-ai/rvisor/pull/40) (`[platform]`) | Draft PR open, debugging `ptrace` `map` (`Backend(5)`) | Zero-dep raw Linux syscalls (`aarch64` + `x86_64`), `BackingRegistry`, `PortableHost`, `LinuxHost` (`r3_linux_host_alloc_private_map_and_pagemap_dirty_pages` already passes on Linux 6.12 arm64), arm64 `PtracePlatform` (`PTRACE_SYSEMU`, `NT_PRSTATUS`/`NT_PRFPREG`/`NT_ARM_TLS`, `x7` workaround, false PC rewind fix, latched kick, RAII reap). |
| **K3** | `rvisor-kernel-platform` | Planned (`platform-arm64-k3`) | Next after R3 | Arm64 `SeccompTrapPlatform` (`SECCOMP_RET_TRAP` verified working under Docker default profile; exact `ESR_EL1` fault precision via `ESR_MAGIC = 0x45535201`). |
| **K1 / K2** | `rvisor-kernel-platform` | Blocked by hardware ([#14](https://github.com/motivic-ai/rvisor/issues/14)) | Deferred | No `/dev/kvm` in macOS Docker Desktop LinuxKit VM. Module tree reserves `src/kvm/arm64.rs`. |
| **G1 Gate** | `rvisor-warden` + fixtures | Waiting on kernel R8 | Fixtures verified | Both `spinloop` and `spinloop-raw-sigaction` (now with deterministic `ready\n` from #34) compile cleanly for `aarch64-unknown-linux-musl`. |

## What Other Swaths Can Rely On

### 1. `rvisor-kernel-arch` (PR [#39](https://github.com/motivic-ai/rvisor/pull/39))
- **`#![forbid(unsafe_code)]`**, zero external dependencies (`rvisor-kernel-abi` only).
- **Shared `Arch` trait additions:** `PLATFORM_NAME` (`"aarch64"`), `SIGRETURN_TRAMPOLINE`, `RED_ZONE_SIZE` (`0`), `init_user_regs`, `save_syscall_restart_state`, `prepare_syscall_restart`, `prepare_restart_syscall_block`, `fp_state`, `fp_state_mut`.
- **Uniform signal-frame types:** `SignalFrameError`, `SignalFrameLayout`, `BuiltSignalFrame<R>`, `RestoredSignalState<R>`.
- **Arm64 signal frames (`rvisor_kernel_arch::arm64::signal`):**
  - Exact Linux 6.12 arm64 `rt_sigframe` (4688 bytes total, 16-byte aligned): `siginfo_t` at `+0` (128B), `ucontext_t` at `+128` (4560B), `uc_mcontext` at `uc + 176` (4384B), `__reserved` at `sc + 288` (4096B), `fpsimd_context` (`FPSIMD_MAGIC = 0x46508001`, 528B, field order `(head, fpsr, fpcr, vregs)`) at `__reserved + 0`, `(0, 0)` end marker at `__reserved + 528`.
  - Functions: `build_rt_sigframe`, `build_rt_sigframe_into` (zero-allocation), `parse_rt_sigframe`, `parse_rt_sigframe_at`, `restore_rt_sigframe`, `parse_ucontext`, `validate_user_pstate`, `sanitize_user_pstate`.
  - Preserves `tpidr_el0` across signal delivery and return; loads `ARM64_LAYOUT.sigreturn_trampoline_addr` into `x30` when `SA_RESTORER` is unset.
- **Arm64 trampoline (`rvisor_kernel_arch::arm64::trampoline`):**
  - `SIGRETURN_TRAMPOLINE_BYTES` = `[0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4]` (`mov x8, #139; svc #0`), plus `sigreturn_trampoline_page() -> [u8; 4096]` (remaining bytes zero = `UDF #0`).
- **Shared ELF64 & initial stack builder (`rvisor_kernel_arch::stack`):**
  - `parse_elf64::<A: Arch>` validating `Elf64Ehdr` (64B) and `Elf64Phdr` (56B).
  - `build_initial_stack::<A: Arch>` building 16-byte-aligned `argc`/`argv`/`envp`/`auxv`/`AT_RANDOM`/`AT_PLATFORM`/`AT_EXECFN` guest stack images.

### 2. `rvisor-kernel-platform` (PR [#40](https://github.com/motivic-ai/rvisor/pull/40))
- **Module tree (shared with `platform-x86`):**
  - `src/sys/{mod,aarch64,x86_64}.rs` — zero-dep raw Linux syscalls via `core::arch::asm!` (async-signal-safe across `clone`, runs natively on both arm64 and x86-64 Linux).
  - `src/host/{mod,portable,linux}.rs` — `BackingRegistry`, `RegionKind`, `PortableHost`, `LinuxHost`.
  - `src/ptrace/{mod,arm64}.rs` — arm64 `PtracePlatform` (shaped for `x86_64.rs` to slot in beside `arm64.rs`).
  - `src/systrap/{mod,arm64}.rs` — planned K3 arm64 `SeccompTrapPlatform`.
- **Host/Platform backing contract:** Current R3 uses `BackingId(region.id.0)` via `BackingRegistry` (backed by `memfd_create` + `MAP_SHARED` for `alloc_region`, `MAP_PRIVATE` for `map_readonly_private`). Will migrate cleanly to the unified `RegionId` + private-vs-backing split + separate `FpState` + object-safe `Platform` as soon as the Issue #20 `[contract]` PR merges.

## Empirical Linux 6.12 arm64 Verification & Engineering Decisions

Environment: Apple M3 Pro (11 cores, 18 GiB, macOS 25.1.0), Docker Desktop `rvisor-dev:arm64` (`Linux 6.12.54-linuxkit #1 SMP aarch64`, 11 vCPUs, 7.7 GiB RAM, `rustc 1.100.0`).

1. **Live `pstate` includes `SSBS` (`0x1000`):** Empirically measured `uc_mcontext.pstate = 0x6000_1000` in a live signal handler on Apple M3 Pro ARMv8.6-A. `pstate::RES0_MASK` (`0xFFFF_FFFF_0CDF_E020`) permits `SSBS` while rejecting non-EL0t mode bits, `MODE32_BIT`, `DAIF`, and RES0 bits.
2. **Real Linux `rt_sigframe` vs gVisor shortcut:** Empirically confirmed Linux 6.12 places `siginfo_t` at `sp + 0` and `ucontext_t` at `sp + 128` (`uc - info = 128`, total 4688B) with `fpsimd_context` (`head, fpsr, fpcr, vregs`) at `__reserved + 0` and `(0, 0)` at `__reserved + 528`. We implement the real Linux layout rather than gVisor's out-of-band FP stack.
3. **`PTRACE_SYSEMU` `x7` clobber is real on Linux 6.12 arm64:** Empirically verified `PTRACE_GETREGSET(NT_PRSTATUS)` at a `PTRACE_SYSEMU` stop (`SIGTRAP | 0x80`) reports `x7 = 0x0` when guest set `x7 = 0x7777_7777_7777_7777`. Queuing an interrupt signal + `PTRACE_SYSEMU` to catch the signal-delivery stop recovers the true `x7`, paired with undoing the kernel's false `pc -= 4` rewind when `int32(x8) >= 0` and `int32(x0) ∈ {-512, -513, -514, -516}`.
4. **48-bit VA (`TASK_SIZE = 1 << 48`) & Rule H2:** Confirmed `MAP_FIXED_NOREPLACE` succeeds across `0x7eff_0000_0000`, `0x7eff_ffff_0000` (trampoline), `0x7f00_0000_0000`, `0x7f80_0000_0000`, and `0xfff0_0000_0000`. Stub code maps strictly inside `ARM64_LAYOUT.stub_reserved` (`>= 0x7f00_0000_0000`) and unmaps `[0, stub_start)`.
5. **`/proc/self/pagemap` dirty-page semantics:** Empirically verified on Linux 6.12 arm64:
   - `MAP_PRIVATE` read-only file: untouched/read-only pages have `present=1, file=1` (or `present=0`); written pages have `present=1, file=0` -> dirty iff `(present && !file) || swapped`.
   - `MAP_SHARED` `memfd`: present pages set `file=1` (`PM_FILE` includes shmem), so `LinuxHost` tracks `RegionKind` per region.
6. **`SECCOMP_RET_TRAP` & `ESR_MAGIC` verified in default Docker:** Confirmed `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)` with a 4-instruction IP-range BPF filter traps guest `svc #0` below `0x7f00_0000_0000` while allowing stub syscalls above `0x7f00_0000_0000`, AND `SIGSEGV` `ucontext_t.__reserved` carries `ESR_MAGIC = 0x45535201` distinguishing `Access::WRITE` (`EC=0x24, WnR=1`) from `Access::READ` (`EC=0x24, WnR=0`) and `Access::EXEC` (`EC=0x20`). This unlocks arm64 `SeccompTrapPlatform` (K3) with `precise_fault_access = true` on this machine.
7. **Zero external dependencies in `rvisor-kernel-platform`:** Raw `asm!` Linux syscalls keep `clone` async-signal-safe in multi-threaded processes, avoid touching root `Cargo.toml`, and build offline inside Docker.

## Hardware & Environment Constraints (Issue [#14](https://github.com/motivic-ai/rvisor/issues/14))

- **No `/dev/kvm`** in macOS Docker Desktop's LinuxKit VM -> arm64 KVM (K1/K2) cannot be run or benchmarked here.
- **No `CONFIG_USERFAULTFD` / no arm64 soft-dirty** -> M3 async write-protect dirty-page benchmarks cannot be run here.
- **11 vCPUs / 7.7 GiB VM RAM / 128B Apple Silicon cache lines** -> 64-thread and 64 GiB scaling numbers cannot be verified here and will not be extrapolated.

## Measurements

*Populated as R3 and K3 microbenchmarks complete on Linux 6.12 arm64 Docker (`M3 Pro`).*
