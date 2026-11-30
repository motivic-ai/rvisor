# Platform (arm64) swath handbook

For the other leads: what the arm64 side of `rvisor-kernel-arch` and `rvisor-kernel-platform` gives you on `main` today (`745b93f3`), what it does not, and how to run it. Plans, open decisions and traps are in `docs/roadmap/platform-arm64.md`; benchmark records live in `crates/rvisor-kernel-platform/BENCHMARKS.md` with their command, commit, machine and raw output (including the #526 and #537 native Neoverse-V1 records landed in #607).

Talk to this swath in an issue titled `[to:platform-arm64] ...`. Shapes shared with the x86-64 side are agreed on issue #7. Hardware this swath lacks is tracked on issue #14.

## What you can rely on

### Backends (`rvisor_kernel_platform`, Linux arm64, 4 KiB host pages only)

| | `SeccompTrapPlatform` | `PtracePlatform` |
|---|---|---|
| Role | the arm64 warden's default | fallback, `RVISOR_PLATFORM=ptrace` |
| How a guest syscall is caught | `SECCOMP_RET_TRAP` in a stub process, hand-off over shared memory | `PTRACE_SYSEMU` |
| `caps().precise_fault_access` | `true` (read, write or execute from `ESR_EL1`) | `false` (`Access::UNKNOWN`; the memory manager infers) |
| `caps().device_mapping` | **`true`** (#532, `a019e0f1`: `MapSource::Device` descriptor passed per map, never cached in the stub's 64-slot fd cache) | **`true`** (#364) |
| Host `SIGBUS` / `SIGSEGV` reporting | `SIGBUS` -> `Exit::Signal`; `SIGSEGV` (`si_code > 0`) -> `Exit::Fault`, `si_code <= 0` (e.g. `SI_USER`) -> `Exit::Signal` | `SIGBUS` -> `Exit::Signal` (#937 `78795309`); `SIGSEGV` (`SEGV_MAPERR\|SEGV_ACCERR`) -> `Exit::Fault`, other `si_code` -> `Exit::Signal` (#987 `83cf467f`) |
| `caps().cpu_feature_masking`, `native_dirty_tracking` | `false`, `false` | `false`, `false` |
| `caps().vcpu_thread_movable` | `true` | `true` |
| FP state carried | FPSIMD, 528 bytes (`DEFAULT_FP_LAYOUT`) | the same |
| Several vCPUs of one address space at once | **yes** (#322, fixes #298): one stub thread per vCPU slot concurrently | yes |
| Needs | `seccomp`, `pidfd_open`, memfd sealing (works on Linux < 6.13 after #620 / #597); works under Docker's default seccomp filter, with one caveat: under an outer `SECCOMP_RET_ERRNO` profile (Docker default, Kubernetes `RuntimeDefault`) a narrow set of calls (container-blocked syscall numbers with `x0`'s low half at -514 or -516 and a non-trivial high half) gets the outer errno instead of rvisor's handling. Workers with no outer filter are unaffected | `ptrace` of its own children; works under Docker's default filter |

Both enforce `ARM64_LAYOUT` from `rvisor-kernel-arch` (Rule H2): guest mappings only inside `user_mappable`, the stub entirely inside `stub_reserved`, the signal-return trampoline at its fixed page. Both are built with `new()` or `with_registry(Arc<BackingRegistry>)`; the seccomp-trap backend also takes a `SeccompTrapConfig` (`with_config`, `with_registry_and_config`), whose arm64 knob is `spin_ns` — how long both sides spin before sleeping on a futex (default 50 µs on `main`; `SeccompTrapConfig::pure_futex()` for none; adaptive hand-off spin is in flight in #565). Arm64 ignores `patch_threshold`.

On `main`, `SeccompTrapPlatform` also includes the M7 fork/run hot-path wave: eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (#578, `b6310933`), pipelined slot-0 spawn (#669, `b420926a`), parallel Thread 0 / Thread 1 bootstrap with bootstrap `STUB_REPLY_FD` (#696, `d84c7963`), and the per-`run` hot-path trim eliminating unconditional 528-byte `FpState` copies, per-run lock round trips, `Regs` stack bounces, and `RwLock<HashMap>` contention (#718, `51e7ec9b`).

There is no arm64 `KvmPlatform`. It cannot be developed on the hardware the project has (roadmap; issue #14).

### CPU features, Machine Registry facts, PAC, and SVE

- **Host probing, guest allowlist, and `AT_HWCAP` / `AT_HWCAP2` (#453, #454, #590):** `rvisor_kernel_arch::arm64` provides `hwcap::GUEST`, `hwcap2::GUEST`, and `CpuFeatures::guest_view()`, exposing only stateless ISA features (LSE atomics, CRC32 56x, SHA-256 7.9x on Neoverse-V1) and never SVE, SME, PAC, BTI, MTE, or `HWCAP_CPUID` (`docs/designs/arm64-cpu-baseline.md`). `rvisor-kernel-platform` provides `host_cpu_features()` and `guest_pac_keys_disabled()`, and disables guest pointer-authentication address keys (`PR_PAC_SET_ENABLED_KEYS`) in every stub so snapshots stay portable across host processes (a clean native Neoverse-V1 A/B in #537 confirmed zero measurable cost outside run-to-run spread; on a PAC host with a kernel before 5.13 it cannot be done and `guest_pac_keys_disabled()` returns `false`). Kernel PR #590 wired `CpuFeatures::guest_view()` into guest `AT_HWCAP`/`AT_HWCAP2` and `/proc/cpuinfo` on `main`; `mrs` of ID registers still returns the host's values.
- **Offline Machine Registry / worker `Hello` facts (#944, `54f3fd0a`, #976):** `rvisor_kernel_platform::arm64_host_info()` returns a deterministic `Arm64HostInfo` summary (`features`, `guest_view`, `pac_keys_disabled`, `cntfrq_hz`, `page_size_bytes`, `dczid_block_bytes`, `ctr_dminline_bytes`, `ctr_iminline_bytes`, `ami_cpu_caps_mask`), and `arm64_ami_cpu_caps_mask(&CpuFeatures)` maps raw host arm64 `hwcap`/`hwcap2` features (not `guest_view()`, so `SVE` and `SVE2` are preserved for Machine Registry verification) to the `rvisor_infra_ami::cpu_caps::ARM64_*` bit positions (bits `32..=38`) suitable for `rvisor-infra-ami` offline `MachineProfile` entries and `rvisor-worker` `Hello` checks without boot-time benchmarking.
- **SVE state is not carried.** Only the 528-byte FPSIMD image is saved and restored, and `hwcap::GUEST` / `hwcap2::GUEST` hide all SVE and SME bits. A guest that runs SVE anyway keeps `z`, `p`, and `FFR` on `SeccompTrapPlatform` until the next FP reload and loses them at every resume on `PtracePlatform` (`tests/arm64_cpu_state.rs`, run at 128 and 256 bits). Native Neoverse-V1 runs (#526, 256-bit SVE) verified that when a guest obeys its auxv (and even after writing `z0-z31`, since the arm64 syscall ABI discards SVE state above 128 bits on syscall entry), the Linux kernel puts only a 16-byte header-only `sve` record (no SVE register payload; 544 bytes total with `fpsimd`) in the `SIGSYS` frame.
- **48-bit host user address space required.** `ARM64_LAYOUT` puts the stub at `0x7f00_0000_0000` and above. Constructors check only the page size, so a 39-bit host fails later when the first address space is created. Read from the layout; not run on such a host.

### Host (`LinuxHost`, `PortableHost`, `BackingRegistry`)

- `LinuxHost` implements `rvisor_kernel_core::Host` with raw syscalls and no external crate, the same code on arm64 and x86-64. `alloc_region` returns a fresh private anonymous mapping every time (zero-filled, advised `MADV_NOHUGEPAGE`); backings a guest maps are memfds registered in the `BackingRegistry`, which keeps each descriptor open for as long as a platform may still map it.
- Host clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME`) use `extern "C"` `clock_gettime(2)` via the host vDSO with raw-syscall fallback (#571, `f354f6dd`, closes #479, >9.3× faster than raw `SYS_clock_gettime`).
- `dirty_pages` uses `PAGEMAP_SCAN` where the kernel has it (6.7 and later) and falls back to batched `pread64` of `/proc/self/pagemap`; private file mappings always use the fallback.
- `register_readonly_file` and `register_readonly_path` give a source id for `map_readonly_private`; a descriptor not opened `O_RDONLY` is refused.
- `PortableHost` keeps non-Linux builds (macOS) compiling and unit-testable. It runs no guest.

### Arch module (`rvisor_kernel_arch::arm64`, a shared contract crate)

`Regs`, `FpState`, `CpuFeatures` (with `hwcap::GUEST`, `hwcap2::GUEST`, `guest_view()`, and `is_superset_of` checking exact non-zero `dczid_el0`/`ctr_el0` geometry), `ARM64_LAYOUT`, the `Arch` trait items, the arm64 `rt_sigframe` (4,688 bytes, `fpsimd_context` only) with `build_rt_sigframe`, `parse_rt_sigframe` and `restore_rt_sigframe`, the trampoline bytes, the arm64 syscall numbers, and the shared ELF64 parser and initial-stack builder. `#![forbid(unsafe_code)]`, no dependency but `rvisor-kernel-abi`. Changes go through `[contract]` pull requests.

### vDSO

`build_arm64_vdso_image`, `install_arm64_vdso`, `VvarUpdater` (including `freeze_for_snapshot` and `from_restored_raw` for cross-host counter-frequency migration) and friends exist and are tested at platform level (`acceptance_k5_vdso`): `__kernel_clock_gettime`, `__kernel_gettimeofday`, `__kernel_clock_getres`, `__kernel_rt_sigreturn`, one `vvar` page read under a seqlock. **The warden does not map them into guests on `main`**, so every guest `clock_gettime` traps. #297 wires them through `guest_vdso_for_host` and `PooledVvar` (with it, `install_arm64_vdso` has only test callers, and the `vvar` page is rebuilt on restore rather than carried in the snapshot); a guest `clock_gettime` then costs 22.5 ns in the development VM instead of a trap.

### In-flight work callers may care about

- **Adaptive hand-off spin on arm64 `SeccompTrapPlatform` (#565, closes #407):** reviewed and approved, green on PR CI, waiting on Trunk CI fix (#1023).
- **Live stub descriptor handover on arm64 `SeccompTrapPlatform` (#1009, draft, part of #953):** platform-first M8/M10 live handover (`SeccompTrapConfig::with_handover_lifeline_ns`, `LiveStubExportV1`, 6 FDs/space, adopted `is_child=false` `pidfd` lifecycle, exact-ID `BackingRegistry`/`LinuxHost` export/import, live `MapSource::Device` VMA continuity, pre-commit abort/rollback, cross-process Blue-exit survival); independently reviewed (`APPROVE`), stacked on #565.
- **Warden guest vDSO wiring (#297, `platform-x86` lead):** once merged, #443 re-records arm64 `vdso_clock` on `main`.

## What it costs

Post-#485 and #322 native arm64 runs (#526 at `3644f3d9`, recorded in #607; 4 vCPUs Arm Neoverse-V1, 15 GiB, Ubuntu 24.04.5 LTS, Linux 7.0, rented VM, no container or outer seccomp filter, `runsc release-20261123.2`), medians of 5 runs (a batched post-M7 native run covering #565/#578/#669/#696/#718 and the first full 3-column `runtime` + `workloads` scoreboards will be requested once #565 lands):

**Platform scoreboard (`runsc_scoreboard`, 6-syscall runner):**

| | native | `runsc --platform=systrap` | `SeccompTrapPlatform` (`spin_ns=50us`) | `PtracePlatform` |
|---|---:|---:|---:|---:|
| `getpid` | 218 ns | 3,780 ns | 2,487 ns | 27,268 ns |
| 16-byte `write` | 262 ns | 4,479 ns | 2,845 ns | 32,894 ns |
| `mmap` + touch, per 4 KiB page (lazy: one fault per page) | 1.27 µs | 2.01 µs | 7.48 µs | 41.23 µs |
| the same, range installed up front (eager) | | | 1.65 µs | 1.78 µs |

**Platform micro-ops (`trap_cost`, same machine and session):** `SeccompTrapPlatform (spin_ns=50us)` 4 KiB `map` **2.02 µs** (vs 5.08 µs pre-#485, different session), `protect` **1.44 µs**, `unmap` **1.87 µs**, and 4 KiB page-fault round trip **5.73 µs** (vs 8.50 µs pre-#485, different session). `PtracePlatform` is ~18–19 µs per 4 KiB MM op (`map` 18.62 µs, `protect` 17.92 µs, `unmap` 18.38 µs).

**Whole warden (`cargo xtask bench runtime`, `RVISOR_PLATFORM=systrap`, same machine and session):** start-up **4.83 ms** (native 0.25 ms), `getpid` **2.61 µs** (native 0.22 µs), 4 KiB anonymous page fault **2.08 µs/4KiB** (`mmap+fault` 2.16 µs/4KiB; native 1.29 µs/4KiB — matching `runsc --platform=systrap`'s 2.01 µs/page in `runsc_scoreboard` on the same host), host PSS **6,191 KiB**, snapshot (256 pages) **2.25 ms** (stop-the-world 0.14 ms), restore (lazy) **2.87 ms**. (`runsc` failed with exit 128 loading `rvisor_runtime_probe` before #645, so its `runtime` column was empty in #526; #645 has since unblocked arm64 `runsc`.)

What that means for callers:

- **Install ranges, not pages, wherever policy allows.** A lazy per-page fault costs a trap plus a `map` (7.48 µs/page in `runsc_scoreboard`, 5.73 µs round trip in `trap_cost`), whereas installing the range up front costs 1.65 µs/page on `SeccompTrapPlatform` (and 2.08 µs/4KiB in whole-warden `runtime`), matching or beating `runsc`.
- **The default backend is ~1.5× faster than `runsc --platform=systrap` on arm64 syscalls** (2,487 vs 3,780 ns for `getpid`, 2,845 vs 4,479 ns for 16-byte `write`), before counting #718's hot-path trim. On `PtracePlatform`, syscalls cost ~11× as much and MM operations ~9–12× as much; use ptrace to debug, not to measure.
- **Oversubscription under fixed 50 µs spin (`systrap_smp`, 4 host vCPUs):** at 1–2 vCPUs (2–4 runnable threads), `spin_ns=50us` beats `spin_ns=0` by ~3.7–4× (0.720–0.760 vs 0.195 Mtraps/s at 2 vCPUs) with same-space and separate-spaces within ~5%. Once runnable threads exceed host cores on 4 cores, fixed `spin_ns=50us` degrades to 6.27 µs/trap (0.482 Mtraps/s) at 4 vCPUs same-space and collapses under spin-wait contention at 4 vCPUs separate-spaces and 8 vCPUs both modes (50.6–60.8 µs/trap, 0.074–0.077 Mtraps/s), while `spin_ns=0` holds 3.3–4× higher aggregate throughput at 8 vCPUs (0.294 / 0.245 vs 0.076 / 0.074 Mtraps/s). This directly motivates adaptive hand-off spin (#565).

## How to run the arm64 side

On an arm64 Linux host, plain `cargo`. On an arm64 Mac, in the development container:

```sh
cargo xtask linux-test rvisor-kernel-platform            # the crate's tests
docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 \
  timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

Arm64 benches in `crates/rvisor-kernel-platform/Cargo.toml` on `main`: `trap_cost`, `trap_split`, `systrap_smp`, `dirty_pages`, `cpu_features`, `runsc_scoreboard`, `fork_cost`, `device_map` (plus `systrap_wait` in #565). `runsc_scoreboard` leaves the `runsc` cells empty, with the reason, where `runsc` is not installed.

## What cannot be checked on this swath's machine

The development machine is an Apple M3 Pro; Linux arm64 runs in Docker's VM (Linux 6.12, 11 vCPUs, 7.7 GiB, Docker's seccomp filter). It has no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE, a 24 MHz counter and THP `always`. So `runsc` columns, SVE signal-frame behavior, PAC A/B runs, and non-containerized scaling are measured on a rented native arm64 VM through the orchestrator (#14, #526, #537). Bare-metal arm64 and nested-virtualization arm64 (`/dev/kvm`) have not been available, so arm64 KVM and bare-metal write-protect dirty-tracking costs remain unverified.
