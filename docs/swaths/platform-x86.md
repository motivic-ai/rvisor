# Swath Status: `platform-x86`

Owned crates (x86-64 side, shared with `platform-arm64`):
- `rvisor-kernel-arch` (`x86_64`, shared `stack` / ELF64 / auxv, multi-arch `ActiveArch`, `FpStateLayout`, `CpuFeatures`)
- `rvisor-kernel-platform` (shared `LinuxHost` / `PortableHost` / `BackingRegistry`, plus x86-64 `ptrace`, `seccomp-trap`, `kvm`, and `vdso` backends)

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
| `[contract]` Multi-arch x86-64, per-arch ABI, FP-out-of-Regs, Host region split, object-safe `Platform` (#20) | `platform-x86-arch` / [PR #46](https://github.com/motivic-ai/rvisor/pull/46) | **Merged (`7056d64`)** | Adapted `rvisor-kernel-{abi,arch,core,frames,table,task,mm,platform}` (incl. PR #82 arm64 vDSO) & `rvisor-warden-gpu`; green x86-64 + arm64 CI & approved |
| `LinuxHost` `PAGEMAP_SCAN` fast path + `benches/dirty_pages.rs` + 5-run `BENCHMARKS.md` | `platform-x86-host` / [PR #52](https://github.com/motivic-ai/rvisor/pull/52) | **Merged (`087759c`)** | 20.65×–22.86× faster clean 64 MiB `SharedMemfd`/`PrivateAnon` scans on Linux 6.18.58; preserves `PrivateFile` `pread64` and arm64 R3 benchmarks |
| x86-64 `PtracePlatform` (`PTRACE_SYSEMU`, Rule H2 stub, `rdtscp` co-scheduling) | `platform-x86-ptrace` / [PR #116](https://github.com/motivic-ai/rvisor/pull/116) | **Merged (`5065f67`)** | 1:1 API parity with `arm64::PtracePlatform` over `BackingRegistry` & `ptrace/mod.rs`; 11/11 acceptance tests passing, approved & green CI |
| x86-64 G1 gate binary (`spinloop`) | `main` (`cargo xtask fixtures --arch x86_64`) | **Verified** | Musl-static x86-64 ELF emits `ready\n` and exits 0 on `SIGTERM` |
| x86-64 `SeccompTrapPlatform` (`SECCOMP_RET_TRAP` + spin/futex) | `platform-x86-systrap` | Review fixes + `BackingRegistry` unification running | Sealing `code_memfd`, fixing B1/B5/B6/M1–M6, removing `patch_syscalls` for v1 to match `platform-arm64`'s `SeccompTrapConfig { spin_ns }` 1:1 |
| x86-64 `KvmPlatform` (K1: warden on host, large memslots + `LSTAR`/`KVM_SYNC_X86_REGS` + `KVM_GET_DIRTY_LOG`) | `platform-x86-kvm` | Review fixes + `BackingRegistry` unification running | Fixing all 14 review findings + `KvmPlatform`-owned backing mmaps + 7 new acceptance tests |
| Unified trap-cost comparison (`benches/trap_cost.rs` + `BENCHMARKS.md`) | Queued after `systrap` + `kvm` merge | Pending | Single `--release` command comparing native vs `PtracePlatform` vs `SeccompTrapPlatform` vs nested `KvmPlatform` with 5-run spread |
| x86-64 ELF64 vDSO + `vvar` (Package K5) | Queued after trap-cost bench | Pending | Peer to merged arm64 K5 (`src/vdso/arm64.rs`) inside shared `src/vdso/mod.rs` |

## Contracts & Decisions Other Swaths Can Rely On (Merged on `main`)

1. **Multi-arch seam (`rvisor-kernel-arch` & `rvisor-kernel-abi`, PR [#46](https://github.com/motivic-ai/rvisor/pull/46)):**
   - Both `rvisor_kernel_arch::arm64` and `rvisor_kernel_arch::x86_64` compile unconditionally on every host (`#![forbid(unsafe_code)]`), with shared ELF64 validation & 16-byte-aligned initial stack builder in `rvisor_kernel_arch::stack`.
   - `ActiveArch` selects `x86_64::X86_64` on `x86_64` targets and `arm64::Arm64` otherwise (`Regs`, `FpState`, `CpuFeatures`, `syscall` follow `ActiveArch`).
   - **FP state is out of `Regs` (#20 §1):** `arm64::Regs` (288B) and `x86_64::Regs` (`UserRegs`, 216B) hold general registers + TLS only; `FpStateLayout { size, align, feature_mask }` describes the separate FP/XSAVE state buffer.
   - **Architecture-defined `CpuFeatures` (#20 §3):** zero-padding 72B structs in `arm64::CpuFeatures` and `x86_64::CpuFeatures` with `is_superset_of` checks.
   - `X86_64_LAYOUT` enforces Rule H2 with `user_mappable = [0x1_0000, 0x7eff_ffff_0000)`, `sigreturn_trampoline_page = 0x7eff_ffff_0000`, `vvar` at Page 2 (`0x7eff_ffff_2000`), `vdso` at Page 3 (`0x7eff_ffff_3000`), and `stub_reserved = [0x7f00_0000_0000, 0x0000_8000_0000_0000)` (47-bit canonical user VA ceiling).
   - `rvisor-kernel-abi` defines per-arch `O_DIRECTORY`/`O_NOFOLLOW`/`O_DIRECT`/`O_LARGEFILE`, `EpollEvent` (12B packed on x86-64 vs 16B on arm64), and `Stat` (144B on x86-64 vs 128B on arm64).
2. **`Host` region split, `BackingRegistry`, & `PAGEMAP_SCAN` (PR [#46](https://github.com/motivic-ai/rvisor/pull/46), PR [#52](https://github.com/motivic-ai/rvisor/pull/52)):**
   - Single ID type `RegionId(u64)` (replaces `BackingId`).
   - `Host::alloc_region(len)` allocates private anonymous memory (`MAP_PRIVATE | MAP_ANONYMOUS`, zero host fds; rejected by `Platform::map`).
   - `Host::alloc_backing(len)` allocates shareable swappable guest backing memory (`memfd_create` + `MAP_SHARED` on Linux, never hugetlbfs; accepted by `Platform::map`).
   - `Host::map_readonly_private(source_id, offset, len)` maps CoW in the warden and registers `RegionKind::PrivateFile` in `BackingRegistry` (`Arc<OwnedFd>` pinned across concurrent `Platform::map` and `release_region`).
   - Additive G1 methods: `discard_pages`, `fill_random`, `boottime_nanos`, plus scoped `test-host` override (`enter_scoped_host` / `with_scoped_host`).
   - `LinuxHost::dirty_pages` uses Linux 6.7+ `PAGEMAP_SCAN` (`vec_len = 256 <= 512`) for `SharedMemfd`/`PrivateAnon` on 4 KiB-page hosts with cached runtime fallback to `pread64` on `< 6.7`, keeping `PrivateFile` on `pread64`.
3. **Object-safe `&dyn Platform` & x86-64 `PtracePlatform` (PR [#46](https://github.com/motivic-ai/rvisor/pull/46), PR [#116](https://github.com/motivic-ai/rvisor/pull/116)):**
   - Opaque `SpaceId(u64)` and `VcpuId(u32)` handles (`Vcpu` is not `Send`; `PlatformCaps::vcpu_thread_movable` reports thread mobility).
   - `Platform::run(vcpu, space, &mut Regs)` transfers general registers only; `get_fp_state` / `set_fp_state` transfer the FP/XSAVE buffer on demand.
   - `Platform::kick(vcpu)` latches kicks arriving before `run`.
   - `Platform::set_dirty_tracking(bool)` and `Platform::take_dirty() -> Option<DirtyFrames>` report `DirtyRange { region: RegionId, page_offset, page_count }`.
   - `x86_64::PtracePlatform` matches `arm64::PtracePlatform` constructors (`new`, `with_registry`, `registry`, `stub_pid`) and shares `ptrace/mod.rs` (`validate_guest_range`, `prot_to_linux`, `resolve_map_source`).
4. **Empirical x86-64 G1 `spinloop` syscall surface (straced on Linux 6.6):**
   - `arch_prctl(ARCH_SET_FS, ...)` (158), `set_tid_address` (218), `rt_sigprocmask` (14), `rt_sigaction` (13), `write` (`ready\n`, 1), `rt_sigreturn` (15), `exit_group` (231).
   - Native Linux x86-64 kills processes with `SIGSEGV` (`-11`) if `rt_sigaction` omits `SA_RESTORER`; musl/glibc always set `SA_RESTORER`, while rvisor still maps `X86_64_LAYOUT.sigreturn_trampoline_page` (`movq $15, %rax; syscall`).

## Measurements

### Linux Dirty-Page Scanning (Committed in `crates/rvisor-kernel-platform/BENCHMARKS.md`, PR [#52](https://github.com/motivic-ai/rvisor/pull/52))
Reproducible command (commit `14e8e4a`, 5 back-to-back runs, median and min–max spread):
`cargo bench -p rvisor-kernel-platform --bench dirty_pages`

Measured on AMD Ryzen 9 9950X3D (16C/32T, 80 GiB RAM, WSL 3.0.5, **Linux 6.18.58.1-microsoft-standard-WSL2**, 4 KiB pages, `rustc 1.100.0`, `--release`):
- **`SharedMemfd` 64 MiB (16,384 pages):**
  - `0% clean`: `pread` **21.1 µs** (20.6–30.5) vs `PAGEMAP_SCAN` **1.0 µs** (1.0–1.4) — **20.65× faster**
  - `1% sparse` (164 dirty): `pread` **29.1 µs** vs `PAGEMAP_SCAN` **16.1 µs** — **1.85× faster**
  - `25% contiguous` (4,096 dirty): `pread` **63.9 µs** vs `PAGEMAP_SCAN` **38.2 µs** — **1.67× faster**
  - `100% dense` (16,384 dirty): `pread` **212.3 µs** vs `PAGEMAP_SCAN` **147.5 µs** — **1.46× faster**
  - `25% strided` (4,096 isolated pages): `pread` **67.5 µs** vs `PAGEMAP_SCAN` **68.5 µs** (0.98×, parity)
- **`PrivateAnon` 64 MiB:** `0% clean` **22.86× faster** (`1.0 µs` vs `23.5 µs`), `1% sparse` **1.98×**, `25% contig` **1.74×**, `100% dense` **1.42×**.
- **`PrivateFile` 64 MiB (with read fault-around):** `pread` wins `25%_strided` (0.85×) and `100%_dense` (0.67×: `208.9 µs` vs `316.6 µs`), validating keeping `PrivateFile` on `pread64`.
- **`UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental tracking (64 MiB `SharedMemfd`, zero fault-handler thread):** `10.4 µs` clean scan, `43.9 µs` 1%-dirty scan+rearm, `553.3 ns/page` in-kernel WP fault (`474–553 ns/page` across 16/64 MiB).

Prior Linux 6.6.87.2 measurement (before `#54`, `--release`, 25% strided dirty, sparse file without explicit fault-around, batched `pread(2048)` only):
- `PrivateFile`: 16 MiB `9.3 µs` (441.8 Mp/s), 64 MiB `35.8 µs` (457.3 Mp/s)
- `SharedMemfd`: 16 MiB `8.4 µs` (487.5 Mp/s), 64 MiB `34.5 µs` (475.1 Mp/s)

### Trap Cost Across Backends (Preliminary Pre-Unification `--release` Numbers, Linux 6.18.58 WSL2)
*(Interim measurements from pre-unification branches; will be superseded by committed single-run 5-trial `benches/trap_cost.rs` + `BENCHMARKS.md` once `systrap` and `kvm` merge onto `main`.)*
- `PtracePlatform` (`6b850f0`): **18.2–18.3 µs/trap** unpinned (co-scheduled; down from 53.3 µs without co-scheduling), **7.33 µs/trap** single-core (`taskset -c 0`).
- `SeccompTrapPlatform` (`357040d`): futex-sleep (`spin_ns = 0`) **51.4–58.3 µs** p50; shared-mem spin (`spin_ns = 50_000`) **1.33–2.32 µs** p50. *(Note: binary-rewriting syscall trampoline patching was prototyped at 227–231 ns p50 and intentionally omitted from v1 due to Rule H2, shared-mapping/snapshot mutation, and `SA_RESTART` complexity; pure `SECCOMP_RET_TRAP` + shm-spin matches `platform-arm64`'s `SeccompTrapConfig` 1:1 while delivering ~10× speedup over `ptrace`.)*
- `KvmPlatform` (`8f4d7c3`, **nested AMD-V under WSL2/Hyper-V — NOT realistic bare-metal KVM timings**): **7.50–7.65 µs/trap** median across 3 runs.
