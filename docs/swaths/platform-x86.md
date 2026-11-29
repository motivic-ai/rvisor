# Swath Status: `platform-x86`

Owned crates (x86-64 side, shared with `platform-arm64`):
- `rvisor-kernel-arch` (`x86_64`, shared `stack` / ELF64 / auxv, multi-arch `ActiveArch`, `FpStateLayout`, `CpuFeatures`)
- `rvisor-kernel-platform` (shared `LinuxHost` / `PortableHost` / `BackingRegistry`, plus x86-64 `ptrace`, `seccomp-trap`, and `kvm` backends)

Host environment for all local measurements below:
- Machine: `wolfram-rtx` (AMD Ryzen 9 9950X3D, 16 cores / 32 threads, 80 GiB RAM)
- OS/Kernel: Ubuntu 24.04 x86-64 under WSL2 (`Linux 6.6.87.2-microsoft-standard-WSL2`)
- Toolchain: `rustc 1.100.0` (installed `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` targets via `rustup target add`)
- Hardware/kernel probes verified empirically:
  - `PTRACE_SYSEMU`, `PTRACE_GETREGSET(NT_PRSTATUS)`, `PTRACE_GETREGSET(NT_PRFPREG)`: **supported**
  - `SECCOMP_RET_TRAP` + `SIGSYS` `ucontext_t`: **supported**
  - `/dev/kvm`: **accessible** (KVM API v12, `KVM_CAP_NR_MEMSLOTS = 32764`, `KVM_CAP_EXT_CPUID = 1`, `KVM_CAP_XSAVE = 1`, `KVM_CAP_IMMEDIATE_EXIT = 1`, `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 = 3`, `KVM_CAP_X86_DISABLE_EXITS = 14`) via **nested virtualization** (AMD-V under Microsoft Hyper-V). KVM works for full functional verification; **KVM timings under nested virtualization are NOT realistic bare-metal timings** and are always explicitly labeled as such.
  - `arch_prctl(ARCH_SET_CPUID)`: returns `-1` (`ENODEV`, errno 19) on AMD Zen 5 under Hyper-V/WSL2 (`cpu_feature_masking = false` on ptrace/seccomp-trap, `true` on KVM via `KVM_SET_CPUID2`).

## Status

| Piece | Branch / PR | Status | Notes |
|---|---|---|---|
| `[contract]` Multi-arch x86-64, per-arch ABI, FP-out-of-Regs, Host region split, object-safe `Platform` (#20) | `platform-x86-arch` / [PR #46](https://github.com/motivic-ai/rvisor/pull/46) | Draft PR open, non-author review running | Next: merge `origin/main` & adapt newly merged `rvisor-kernel-frames` (`R2`) call sites + address review findings |
| Shared `LinuxHost` + `PortableHost` + `BackingRegistry` (#20 Host contract) | `platform-x86-host` / [PR #52](https://github.com/motivic-ai/rvisor/pull/52) | Draft PR open (stacked on #46), 12/12 passing | Will retarget to `main` after #46 merges; non-author review queued |
| x86-64 `PtracePlatform` (`PTRACE_SYSEMU`, Rule H2 stub) | `platform-x86-ptrace` | Parallel agent running | Unblocks `kernel` on x86-64 |
| x86-64 `SeccompTrapPlatform` (`SECCOMP_RET_TRAP` + shared-mem spin/futex + patching arm) | `platform-x86-systrap` | Parallel agent running | Non-KVM fast backend |
| x86-64 `KvmPlatform` (K1: warden on host, large memslots + `KVM_GET_DIRTY_LOG` + 4-level PT) | `platform-x86-kvm` | Parallel agent running | KVM baseline + native dirty tracking |
| Unified trap-cost comparison (native vs ptrace vs seccomp-trap vs KVM) | Pending integration | Queued after backends land | Side-by-side numbers in repo |

## Contracts & Decisions Other Swaths Can Rely On (Issue #20 / PR #46)

1. **Multi-arch seam (`rvisor-kernel-arch` & `rvisor-kernel-abi`):**
   - Both `rvisor_kernel_arch::arm64` and `rvisor_kernel_arch::x86_64` compile unconditionally on every host (`#![forbid(unsafe_code)]`), with shared ELF64 validation & 16-byte-aligned initial stack builder in `rvisor_kernel_arch::stack`.
   - `ActiveArch` selects `x86_64::X86_64` on `x86_64` targets and `arm64::Arm64` otherwise (`Regs`, `FpState`, `CpuFeatures`, `syscall` follow `ActiveArch`).
   - **FP state is out of `Regs` (#20 §1):** `arm64::Regs` (288B) and `x86_64::Regs` (`UserRegs`, 216B) hold general registers + TLS only; `FpStateLayout { size, align, feature_mask }` describes the separate FP/XSAVE state buffer.
   - **Architecture-defined `CpuFeatures` (#20 §3):** zero-padding 72B structs in `arm64::CpuFeatures` and `x86_64::CpuFeatures` with `is_superset_of` checks.
   - `X86_64_LAYOUT` enforces Rule H2 with `user_mappable = [0x1_0000, 0x7eff_ffff_0000)`, `sigreturn_trampoline_page = 0x7eff_ffff_0000`, and `stub_reserved = [0x7f00_0000_0000, 0x0000_8000_0000_0000)` (47-bit canonical user VA ceiling).
   - `rvisor-kernel-abi` defines per-arch `O_DIRECTORY`/`O_NOFOLLOW`/`O_DIRECT`/`O_LARGEFILE`, `EpollEvent` (12B packed on x86-64 vs 16B on arm64), and `Stat` (144B on x86-64 vs 128B on arm64).
2. **`Host` region split & test isolation (`rvisor-kernel-core` & `rvisor-kernel-platform::host`):**
   - Single ID type `RegionId(u64)` (replaces `BackingId`).
   - `Host::alloc_region(len)` allocates private anonymous memory (`MAP_PRIVATE | MAP_ANONYMOUS`, zero host fds; rejected by `Platform::map`).
   - `Host::alloc_backing(len)` allocates shareable guest backing memory (`memfd_create` + `MAP_SHARED` on Linux; accepted by `Platform::map`).
   - `BackingRegistry` pins shareable descriptors via `Arc<OwnedFd>` so concurrent `release_region`/`unregister_source` cannot close an fd mid-map; `lookup_shareable_backing(RegionId)` rejects private regions.
   - Additive G1 methods: `discard_pages` (`MADV_DONTNEED` for private anon; `fallocate(FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE)` for memfd; `Unsupported` for private file), `fill_random` (`getrandom`), `boottime_nanos` (`CLOCK_BOOTTIME`).
   - Scoped test override under `rvisor-kernel-core` feature `test-host` (`enter_scoped_host` / `with_scoped_host`).
3. **Object-safe `&dyn Platform` (`rvisor-kernel-core`):**
   - Opaque `SpaceId(u64)` and `VcpuId(u32)` handles (`Vcpu` is not required to be `Send`; `PlatformCaps::vcpu_thread_movable` reports thread mobility).
   - `Platform::run(vcpu, space, &mut Regs)` transfers general registers only; `get_fp_state` / `set_fp_state` transfer the FP/XSAVE buffer on demand.
   - `Platform::kick(vcpu)` latches kicks arriving before `run`.
   - `Platform::set_dirty_tracking(bool)` and `Platform::take_dirty() -> Option<DirtyFrames>` report `DirtyRange { region: RegionId, page_offset, page_count }` (never GPAs).
4. **Empirical x86-64 G1 `spinloop` syscall surface (straced on Linux 6.6):**
   - `arch_prctl(ARCH_SET_FS, ...)` (158), `set_tid_address` (218), `rt_sigprocmask` (14), `rt_sigaction` (13), `write` (`ready\n`, 1), `rt_sigreturn` (15), `exit_group` (231).
   - Native Linux x86-64 kills processes with `SIGSEGV` (`-11`) if `rt_sigaction` omits `SA_RESTORER`; musl/glibc always set `SA_RESTORER`, while rvisor still maps `X86_64_LAYOUT.sigreturn_trampoline_page` (`movq $15, %rax; syscall`).

## Measurements

### `/proc/self/pagemap` Batched `Host::dirty_pages` Scan (`LinuxHost`, `--release`)
Measured on `wolfram-rtx` (AMD Ryzen 9 9950X3D, WSL2 Linux 6.6.87.2, 4 KiB pages, 2,048-entry `pread` chunks, 25% pages dirtied, 100 iterations):
- `PrivateFile` 16 MiB (4,096 pages, 1,024 dirty): **9.3 µs/scan** (441.8 M pages/s, 1,685.2 GiB/s)
- `SharedMemfd` 16 MiB (4,096 pages, 1,024 dirty): **8.4 µs/scan** (484.9 M pages/s, 1,849.9 GiB/s)
- `PrivateFile` 64 MiB (16,384 pages, 4,096 dirty): **35.8 µs/scan** (458.2 M pages/s, 1,747.9 GiB/s)
- `SharedMemfd` 64 MiB (16,384 pages, 4,096 dirty): **34.5 µs/scan** (474.4 M pages/s, 1,809.7 GiB/s)

### Trap Cost Across Backends
*(Pending completion of `platform-x86-ptrace`, `platform-x86-systrap`, and `platform-x86-kvm`.)*
