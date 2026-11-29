# Swath Status: `platform-x86`

Owned crates (x86-64 side, shared with `platform-arm64`):
- `rvisor-kernel-arch` (`x86_64`, shared `stack` / ELF64 / auxv, multi-arch `ActiveArch`, `FpStateLayout`, `CpuFeatures`)
- `rvisor-kernel-platform` (shared `LinuxHost` / `PortableHost` / `BackingRegistry`, plus x86-64 `ptrace`, `seccomp-trap`, and `kvm` backends)

Host environment for all local measurements below:
- Hardware: AMD Ryzen 9 9950X3D (16 cores / 32 threads, 80 GiB RAM)
- OS/Kernel: Ubuntu 24.04 x86-64 under WSL 3.0.5 — currently `Linux 6.18.58.1-microsoft-standard-WSL2` (upgraded from `6.6.87.2-microsoft-standard-WSL2` per `#54`; earlier numbers remain labeled with `6.6.87.2`)
- Toolchain: `rustc 1.100.0` (installed `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl` targets via `rustup target add`)
- Hardware/kernel probes verified empirically:
  - `PTRACE_SYSEMU`, `PTRACE_GETREGSET(NT_PRSTATUS)`, `PTRACE_GETREGSET(NT_PRFPREG)`: **supported**
  - `SECCOMP_RET_TRAP` + `SIGSYS` `ucontext_t`: **supported**
  - `PAGEMAP_SCAN` ioctl (`0xc0606610`) & `userfaultfd(UFFD_USER_MODE_ONLY)` with `UFFD_FEATURE_WP_ASYNC` + `UFFD_FEATURE_WP_UNPOPULATED`: **supported** on Linux 6.18.58
  - `/dev/kvm`: **accessible** (KVM API v12, `KVM_CAP_NR_MEMSLOTS = 32764`, `KVM_CAP_EXT_CPUID = 1`, `KVM_CAP_XSAVE = 1`, `KVM_CAP_IMMEDIATE_EXIT = 1`, `KVM_CAP_MANUAL_DIRTY_LOG_PROTECT2 = 3`, `KVM_CAP_X86_DISABLE_EXITS = 14`) via **nested virtualization** (AMD-V under Microsoft Hyper-V). KVM works for full functional verification; **KVM timings under nested virtualization are NOT realistic bare-metal timings** and are always explicitly labeled as such.
  - `arch_prctl(ARCH_SET_CPUID)`: returns `-1` (`ENODEV`, errno 19) on AMD Zen 5 under Hyper-V/WSL2 (`cpu_feature_masking = false` on ptrace/seccomp-trap, `true` on KVM via `KVM_SET_CPUID2`).

## Status

| Piece | Branch / PR | Status | Notes |
|---|---|---|---|
| `[contract]` Multi-arch x86-64, per-arch ABI, FP-out-of-Regs, Host region split, object-safe `Platform` (#20) | `platform-x86-arch` / [PR #46](https://github.com/motivic-ai/rvisor/pull/46) | Review fixes #1–#10 applied, merged with `main` (PR #39/#40/#61/#76); re-review running, adapting newly merged PR #78 (`rvisor-kernel-task`) next | Zero-dep `rvisor-kernel-platform` + `rvisor-kernel-mm` + `rvisor-kernel-table` + `rvisor-kernel-frames` + `rvisor-warden-gpu` adapted to #20 |
| `LinuxHost` `PAGEMAP_SCAN` fast path + `benches/dirty_pages.rs` + `BENCHMARKS.md` | `platform-x86-host` / [PR #52](https://github.com/motivic-ai/rvisor/pull/52) | Re-basing onto unified `main` `host/` (PR #40 + PR #46) | Adding 5-run repeat spread on Linux 6.18.58 + `riscv64` bench constants |
| x86-64 `PtracePlatform` (`PTRACE_SYSEMU`, Rule H2 stub, `rdtscp` co-scheduling) | `platform-x86-ptrace` | Implemented (9/9 tests passing), independent non-author review running | 18.2 µs/trap unpinned (co-scheduled), 7.33 µs/trap single-core pinned |
| x86-64 `SeccompTrapPlatform` (`SECCOMP_RET_TRAP` + spin/futex + opt-in syscall patching) | `platform-x86-systrap` | Implemented (8/8 tests passing), independent non-author review running | 51.4 µs futex-sleep, 1.33 µs spin, **227 ns** patched trampoline p50 |
| x86-64 `KvmPlatform` (K1: warden on host, large memslots + `LSTAR`/`KVM_SYNC_X86_REGS` + `KVM_GET_DIRTY_LOG`) | `platform-x86-kvm` | Implemented (10/10 live `/dev/kvm` tests passing), independent non-author review running | ~7.6 µs/trap median under WSL2 nested AMD-V (**NOT realistic bare-metal KVM**) |
| Unified trap-cost comparison (`benches/trap_cost.rs` + `BENCHMARKS.md`) | Pending integration | Queued once all 3 backends merge onto #46/`main` | Single `--release` command comparing native vs ptrace vs seccomp-trap vs nested KVM |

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
   - `Host::alloc_backing(len)` allocates shareable swappable guest backing memory (`memfd_create` + `MAP_SHARED` on Linux, never hugetlbfs; accepted by `Platform::map`).
   - `Host::map_readonly_private(source_id, offset, len)` maps CoW in the warden and registers `fd: Some(src_fd), file_offset: offset, writable: false, shareable: true` in `BackingRegistry` so `Platform::map` can map it read-only/exec while rejecting writable mappings.
   - `BackingRegistry` pins shareable descriptors via `Arc<OwnedFd>` so concurrent `release_region`/`unregister_source` cannot close an fd mid-map; `lookup_shareable_backing(RegionId)` rejects private anonymous regions.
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

### Linux Dirty-Page Scanning (`crates/rvisor-kernel-platform/BENCHMARKS.md`)
Reproducible command (commit `bb450f8` on `platform-x86-host`):
`cargo bench -p rvisor-kernel-platform --bench dirty_pages`

Measured on AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM, WSL 3.0.5, **Linux 6.18.58.1-microsoft-standard-WSL2**, 4 KiB pages, `--release`):
- **`SharedMemfd` 64 MiB (16,384 pages):**
  - `0% clean`: `pread(2048)` **21.6 µs** vs `PAGEMAP_SCAN` **1.0 µs** (**21.1x faster**, 16.0 G pages/s)
  - `1% sparse` (164 dirty): `pread` **30.2 µs** vs `PAGEMAP_SCAN` **15.9 µs** (**1.90x faster**)
  - `25% contiguous` (4,096 dirty): `pread` **64.0 µs** vs `PAGEMAP_SCAN` **37.8 µs** (**1.69x faster**)
  - `100% dense` (16,384 dirty): `pread` **199.0 µs** vs `PAGEMAP_SCAN` **141.0 µs** (**1.41x faster**)
  - `25% strided` (4,096 isolated pages): `pread` **67.4 µs** vs `PAGEMAP_SCAN` **73.5 µs** (0.92x)
- **`PrivateFile` 64 MiB (with read fault-around):** `pread` wins 25%–100% (`152.9–209.5 µs` vs `179.7–308.0 µs` on `PAGEMAP_SCAN`, due to `PAGE_IS_FILE` per-PTE folio lookup).
- **`UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental tracking (64 MiB `SharedMemfd`, zero fault-handler thread):** `10.0 µs` clean scan, `43.7 µs` 1%-dirty scan+rearm, `533.0 ns/page` in-kernel WP fault.
- **Decision:** `LinuxHost::dirty_pages` uses `PAGEMAP_SCAN` for `SharedMemfd` and `PrivateAnon` on 4 KiB-page Linux 6.7+ (cached runtime fallback to `pread` on `< 6.7`), and batched `pread(2048)` for `PrivateFile`.

Prior Linux 6.6.87.2 measurement (before `#54`, `tests/host_tests.rs`, `--release`, 25% strided dirty, sparse file without explicit fault-around, batched `pread(2048)` only):
- `PrivateFile`: 16 MiB `9.3 µs` (441.8 Mp/s), 64 MiB `35.8 µs` (457.3 Mp/s)
- `SharedMemfd`: 16 MiB `8.4 µs` (487.5 Mp/s), 64 MiB `34.5 µs` (475.1 Mp/s)

### Trap Cost Across Backends (Preliminary Per-Backend `--release` Microbenchmarks, Linux 6.18.58 WSL2)
*(10,000 back-to-back `SYS_getpid` guest traps after 500 warmup iterations; unified single-run `benches/trap_cost.rs` with repeat-run spread will follow once all 3 backends merge onto `#46`/`main`.)*
- `PtracePlatform` (`platform-x86-ptrace`, `6b850f0`):
  - Default unpinned caller with `rdtscp` tracee CPU co-scheduling: **18.2–18.3 µs/trap mean** (p50 18.1–18.2 µs; down from 53.3 µs/trap without co-scheduling)
  - Caller pinned to single core (`taskset -c 0`): **7.33 µs/trap mean** (p50 7.21 µs)
- `SeccompTrapPlatform` (`platform-x86-systrap`, `357040d`):
  - `SECCOMP_RET_TRAP` futex-sleep (`spin_ns = 0`): **53.9–61.1 µs/trap mean** (p50 51.4–58.3 µs)
  - `SECCOMP_RET_TRAP` shared-mem spin (`spin_ns = 50_000`): **1.47–2.62 µs/trap mean** (p50 **1.33–2.32 µs**)
  - Opt-in syscall-patched trampoline (`spin_ns = 50_000`, `patch_syscalls = true`): **264–291 ns/trap mean** (p50 **227–231 ns**)
- `KvmPlatform` (`platform-x86-kvm`, `8f4d7c3`, **nested AMD-V under WSL2/Hyper-V — NOT realistic bare-metal KVM timings**):
  - `LSTAR` + `KVM_SYNC_X86_REGS` fast path (3 back-to-back runs): **7.73–7.87 µs/trap mean** (median **7.50–7.65 µs**)
