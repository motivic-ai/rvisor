# Platform (arm64) swath handbook

For the other leads: what the arm64 side of `rvisor-kernel-arch` and `rvisor-kernel-platform` gives you on `main` today (`97205658`, 2026-12-01; docs refresh after the #1362 roadmap scrum, no arm64 platform implementation change since `ab11aa40`), what it does not, and how to run it. Plans, open decisions and traps are in `docs/roadmap/platform-arm64.md`; benchmark records live in `crates/rvisor-kernel-platform/BENCHMARKS.md` (and `crates/rvisor-warden/BENCHMARKS.md` for `vdso_clock`) with their command, commit, machine and raw output (including the #1048 post-M7 native Neoverse-V1 record at `3f9ceef4`, #1128 arm64 `live_handover` Docker record at `12efdd44`, post-#1205 arm64 `PtracePlatform` A/B and arm64 `dirty_pages` `cachestat_hybrid` records at `c5b2f3b9`, post-#1270 arm64 `PtracePlatform` co-pinning A/B at `d8005435` vs `ab11aa40`, and earlier #526/#537 records).

Talk to this swath in an issue titled `[to:platform-arm64] ...`. Shapes shared with the x86-64 side are agreed on issue #7 (and #953 for live stub handover). Rented hardware is tracked on #229 (details in `docs/roadmap/platform-arm64.md`, under "Hardware this swath still needs").

## What you can rely on

### Backends (`rvisor_kernel_platform`, Linux arm64, 4 KiB host pages only)

| | `SeccompTrapPlatform` | `PtracePlatform` |
|---|---|---|
| Role | the arm64 warden's default | fallback, `RVISOR_PLATFORM=ptrace` |
| How a guest syscall is caught | `SECCOMP_RET_TRAP` in a stub process, hand-off over shared memory | `PTRACE_SYSEMU` |
| `caps().precise_fault_access` | `true` (read, write or execute from `ESR_EL1`) | `false` (`Access::UNKNOWN`; the memory manager infers) |
| `caps().device_mapping` | **`true`** (#532, `a019e0f1`: `MapSource::Device` descriptor passed per map, never cached in the stub's 64-slot fd cache) | **`true`** (#364) |
| Host `SIGBUS` / `SIGSEGV` reporting | `SIGBUS` -> `Exit::Signal`; `SIGSEGV` (`SEGV_MAPERR\|SEGV_ACCERR`) -> `Exit::Fault` (with `ESR_ELx_CM` bit-8 cache-maintenance aborts decoded as `Access::READ` and `DC ZVA` kept as `Access::WRITE`, #1030 `90c1f4d9`), other `si_code` -> `Exit::Signal` | same `SIGBUS`/`SIGSEGV` policy (#937 `78795309`, #987 `83cf467f` — uniform across all four non-KVM backends) |
| Live stub descriptor handover (M8/M10) | **`yes`** (#1009 `06fa4bd4`, #1128 `12efdd44`, #953): `with_handover_lifeline_ns`, `export_space_live` / `commit_space_handoff` / `abort_space_handoff` / `import_space_live` / `activate_live_space`, `LiveStubExportV1`, `stub_abi_digest()`, exact-ID `BackingRegistry` + `LinuxHost` transfer, live `MapSource::Device` VMA continuity | not supported (re-spawns stub via snapshot/restore) |
| `caps().cpu_feature_masking`, `native_dirty_tracking` | `false`, `false` | `false`, `false` |
| `caps().vcpu_thread_movable` | `true` | `true` |
| FP state carried | FPSIMD, 528 bytes (`DEFAULT_FP_LAYOUT`) | the same |
| Several vCPUs of one address space at once | **yes** (#322, fixes #298): one stub thread per vCPU slot concurrently | yes |
| Needs | `seccomp`, `pidfd_open`, memfd sealing (works on Linux < 6.13 after #620 / #597); works under Docker's default seccomp filter, with one caveat: under an outer `SECCOMP_RET_ERRNO` profile (Docker default, Kubernetes `RuntimeDefault`) a narrow set of calls (container-blocked syscall numbers with `x0`'s low half at -514 or -516 and a non-trivial high half) gets the outer errno instead of rvisor's handling. Workers with no outer filter are unaffected | `ptrace` of its own children; works under Docker's default filter |

Both enforce `ARM64_LAYOUT` from `rvisor-kernel-arch` (Rule H2): guest mappings only inside `user_mappable`, the stub entirely inside `stub_reserved`, the signal-return trampoline at its fixed page. Both are built with `new()` or `with_registry(Arc<BackingRegistry>)`; the seccomp-trap backend also takes a `SeccompTrapConfig` (`with_config`, `with_registry_and_config`), whose arm64 default is **adaptive hand-off spin** with a 50 µs cap (`SeccompTrapConfig::adaptive_spin_ns(50_000)`, #565 `3f9ceef4`, closes #407; `SeccompTrapConfig::pure_futex()` for no spin; `SeccompTrapConfig::fixed_spin_ns(...)` for legacy fixed spin; `.with_handover_lifeline_ns(ns)` to arm the transferable lifeline for live handover). Arm64 ignores `patch_threshold`.

On `main`, `SeccompTrapPlatform` includes the complete M7 fork/run hot-path wave (#578, #669, #696, #718, #565), uniform fault parity + `ESR_ELx_CM` cache-maintenance decoding (#1030 `90c1f4d9`), and M8/M10 live stub descriptor handover (#1009 `06fa4bd4`, matching x86-64 #1153 `df0d3749` method-for-method, plus `benches/live_handover.rs` in #1128 `12efdd44`).

There is no arm64 `KvmPlatform`. `src/kvm/arm64/` holds the arm64 half of the Vivid machine core: `Arm64`, the `MachineArch` implementation on the neutral `Kvm` / `Vm` / `VcpuFd` (vGICv3, PSCI, SPI lines, and save and restore of vCPU, timer and vGICv3 state), tested only under emulated EL2 (`tests/arm64_el2.sh`). As of the #1362 scrum, the fleet has x86-64 KVM hosts and no arm64 `/dev/kvm` host with an in-kernel GICv3; arm64 KVM remains a separate evidence request (#229; details in `docs/roadmap/platform-arm64.md`), and nothing can be measured without it. Correctness work proceeds under emulated EL2 on the x86-64 fleet (QEMU TCG `virt,virtualization=on`; decided on #1373), which is never a source of numbers. For Vivid, this swath reviews the arch-neutral machine interface that `platform-x86` authors before devices depend on it, and owns the arm64 machine core.

### CPU features, Machine Registry facts, M11 live-migration readiness, PAC, and SVE

- **Host probing, guest allowlist, and `AT_HWCAP` / `AT_HWCAP2` (#453, #454, #590):** `rvisor_kernel_arch::arm64` provides `hwcap::GUEST`, `hwcap2::GUEST`, and `CpuFeatures::guest_view()`, exposing only stateless ISA features (LSE atomics, CRC32 56.5×, SHA-256 7.86× on Neoverse-V1) and never SVE, SME, PAC, BTI, MTE, or `HWCAP_CPUID` (`docs/designs/arm64-cpu-baseline.md`). `rvisor-kernel-platform` provides `host_cpu_features()` and `guest_pac_keys_disabled()`, and disables guest pointer-authentication address keys (`PR_PAC_SET_ENABLED_KEYS`) in every stub so snapshots stay portable across host processes (a clean native Neoverse-V1 A/B in #537 confirmed zero measurable cost outside run-to-run spread; on a PAC host with a kernel before 5.13 it cannot be done and `guest_pac_keys_disabled()` returns `false`). Kernel PR #590 wired `CpuFeatures::guest_view()` into guest `AT_HWCAP`/`AT_HWCAP2` and `/proc/cpuinfo` on `main`; kernel PR #1083 (closes #960) wired `cpu_snapshot` capture/restore; `mrs` of ID registers still returns the host's values.
- **Offline Machine Registry / worker `Hello` facts (#944 `54f3fd0a`, #976 / control #1053 `63671c41`):** `rvisor_kernel_platform::arm64_host_info()` returns a deterministic `Arm64HostInfo` summary (`features`, `guest_view`, `pac_keys_disabled`, `cntfrq_hz`, `page_size_bytes`, `dczid_block_bytes`, `ctr_dminline_bytes`, `ctr_iminline_bytes`, `ami_cpu_caps_mask`), and `arm64_ami_cpu_caps_mask(&CpuFeatures)` maps raw host arm64 `hwcap`/`hwcap2` features (preserving `SVE` and `SVE2` for Machine Registry verification) to the `rvisor_infra_ami::cpu_caps::ARM64_*` bit positions (bits `32..=38`) without boot-time benchmarking. Verified on native Neoverse-V1 (#1048): `cntfrq_hz=1050000000`, `page_size_bytes=4096`, `dczid/ctr_dminline/ctr_iminline=64`, `pac_keys_disabled=true`, `ami_cpu_caps_mask=0x3f00000000`.
- **M11 cross-host live-migration readiness (`tests/arm64_m11_readiness.rs`, #1143 `6a00e3f3`):** Permanent 4-test arm64 regression suite covering iterative write-protect pre-copy dirty convergence (`512 -> 65/64 -> 4 -> 0` pages on a 2 MiB region, `DC CVAU` non-write + gated `DC ZVA` `Access::WRITE`, `tpidr_el0` + 528-byte FPSIMD + guest checksum across both `SeccompTrapPlatform -> SeccompTrapPlatform` and cross-backend `SeccompTrapPlatform -> PtracePlatform` destination resume), baseline/Neoverse-V1/Neoverse-V2 upgrade & 18 single-feature downgrade + `dczid_el0`/`ctr_el0` geometry refusal matrix, `arm64_host_info()`/caps consistency, and vDSO bracketed calibration -> `freeze_for_snapshot_from_host` -> `from_restored_raw` -> destination calibration monotonicity.
- **SVE state is not carried.** Only the 528-byte FPSIMD image is saved and restored, and `hwcap::GUEST` / `hwcap2::GUEST` hide all SVE and SME bits. A guest that runs SVE anyway keeps `z`, `p`, and `FFR` across untouched faults until the next FP reload on both `SeccompTrapPlatform` and `PtracePlatform` (after `#1205` `d008222f` lazy FPSIMD sync; `tests/arm64_cpu_state.rs`, run at 128 and 256 bits). Native Neoverse-V1 runs (#526, #1048, 256-bit SVE) verified that the Linux kernel puts only a 16-byte header-only `sve` record (no SVE register payload; 544 bytes total with `fpsimd`) in the `SIGSYS` frame.
- **48-bit host user address space required.** `ARM64_LAYOUT` puts the stub at `0x7f00_0000_0000` and above. Constructors check only the page size, so a 39-bit host fails later when the first address space is created. Read from the layout; not run on such a host.

### Host (`LinuxHost`, `PortableHost`, `BackingRegistry`)

- `LinuxHost` implements `rvisor_kernel_core::Host` with raw syscalls and no external crate, the same code on arm64 and x86-64. `alloc_region` returns a fresh private anonymous mapping every time (zero-filled, advised `MADV_NOHUGEPAGE`); backings a guest maps are memfds registered in the `BackingRegistry`, which keeps each descriptor open for as long as a platform may still map it.
- Exact-ID live handover helpers (`LinuxHost::export_regions` / `import_region`, `BackingRegistry::export_devices` / `import_device`, #1009 `06fa4bd4`) and lock-held `BackingRegistry::dup_backing_fd` (`F_DUPFD_CLOEXEC` without `/proc`, #1168 `8c2b0bb1`) are on `main`.
- Host clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME`) use `extern "C"` `clock_gettime(2)` via the host vDSO with raw-syscall fallback (#571 `f354f6dd`, closes #479; native Neoverse-V1 #1048: **32.0–32.2 ns** vs **268.7–274.4 ns** raw syscall, **8.5× faster**).
- `dirty_pages` uses `cachestat_hybrid` for `RegionKind::SharedMemfd` (#1075 `28e326ec`, catching 100% of stub cross-mapping writes and `MADV_PAGEOUT`/swapped pages with `lseek(SEEK_DATA/SEEK_HOLE)` fallback; arm64 Docker 64 MiB `25%_strided`: `63.5` vs `1,454.2 µs` `seek_data`, **22.9× faster**), `PAGEMAP_SCAN` (6.7+) with batched `pread64` fallback for `PrivateAnon`, and `pread64` for `PrivateFile`.
- `register_readonly_file` and `register_readonly_path` give a source id for `map_readonly_private`; a descriptor not opened `O_RDONLY` is refused.
- `PortableHost` keeps non-Linux builds (macOS) compiling and unit-testable. It runs no guest.

### Arch module (`rvisor_kernel_arch::arm64`, a shared contract crate)

`Regs`, `FpState`, `CpuFeatures` (with `hwcap::GUEST`, `hwcap2::GUEST`, `guest_view()`, and `is_superset_of` checking exact non-zero `dczid_el0`/`ctr_el0` geometry), `ARM64_LAYOUT` (including Rule H2 vDSO window offsets and guard-page validation, #1151 `86124588`), the `Arch` trait items, the arm64 `rt_sigframe` (4,688 bytes, `fpsimd_context` only) with `build_rt_sigframe`, `parse_rt_sigframe` and `restore_rt_sigframe`, the trampoline bytes, the arm64 syscall numbers, and the shared ELF64 parser and initial-stack builder. `#![forbid(unsafe_code)]`, no dependency but `rvisor-kernel-abi`. Changes go through `[contract]` pull requests.

### vDSO (wired into guests on `main` via #297, hardened in #1050 & #1151)

`build_arm64_vdso_image`, `guest_vdso_for_host`, `PooledVvar`, `VvarUpdater` (including bracketed calibration `sample_clocks_bracketed`, slew tracking, and `freeze_for_snapshot_from_host` / `from_restored_raw` for cross-host counter-frequency migration, #1050 `a5a18e84`), and `rvisor-warden/src/vdso.rs` are **enabled by default on Linux arm64** (#297 `a6ec20b5`): guests resolve `__kernel_clock_gettime`, `__kernel_gettimeofday`, `__kernel_clock_getres`, and `__kernel_rt_sigreturn` from `AT_SYSINFO_EHDR` with zero syscall traps (`vdso_clock` on native Neoverse-V1 #1048: **31.60 ns/call** vs native Linux **31.43 ns/call**, **16.0× faster** than `runsc` `506.47 ns/call` and **90.8× faster** than trapping `svc #0`). On restore (`GuestVdso::start`), the warden rebuilds a fresh `vvar` page calibrated against the destination host's `CNTFRQ_EL0`/`CNTVCT_EL0` and restored `ClockRebase` offsets before the first guest instruction.

### `PtracePlatform` hot-path & co-pinning wave (#1205 `d008222f`, #1270 `ab11aa40`, merged on `main`)

Arm64 `PtracePlatform` uses spawn-time tracer+tracee round-robin CPU co-pinning (`SYS_sched_getaffinity(0)` + `COSCHED_RR`, with rollback on failure and zero per-stop affinity syscalls), lazy FPSIMD (`NT_PRFPREG`) sync (matching `SeccompTrapPlatform` on SVE across untouched faults), cached `tpidr_el0` write elision, and lock-free monotonic-sequence futex handoff with bounded adaptive spin (`50 µs` cap, `SPIN_MAX_LEVEL = 10`, and spin bypassed when `allowed_cpu_count <= 1`). Across the 3-round interleaved Docker A/Bs (`697cc867` vs `c5b2f3b9` for `#1205`, and `d8005435` vs `ab11aa40` for `#1270` in `BENCHMARKS.md`): `trap_cost` `SYS_getpid` p50 `76.96 → 18.75 → 4.21 µs` (**18.3×** faster than pre-#1205; p99 `43.21 → 5.50 µs`), 4 KiB fault round trip `99.33 → 23.21 → 10.29 µs` (**9.65×**), 4 KiB MM ops `43.6–45.4 → 15.0–15.7 → 6.38–6.79 µs`, `runsc_scoreboard` `getpid` `78.19 → 20.45 → 4.21 µs` / `lazy_pf` `103.74 → 23.69 → 11.22 µs`, and 1-CPU `taskset -c 0` `SYS_getpid` p99 `105.42 → 7.33 µs` (**14.38×**). Native confirmation (Neoverse-V2, #1415): `getpid` 5.65–5.80 µs against 13.07–13.30 µs for `runsc --platform=ptrace` in each of three runs.

## What it costs

Post-M7 native arm64 runs (#1048 at `3f9ceef4`: AWS `c7g.xlarge`, 4 vCPUs Arm Neoverse-V1 r1p1, 8 GiB RAM, Ubuntu 24.04.5 LTS, Linux `7.0.0-1018-aws`, bare VM with `Seccomp: 0`, `runsc release-20261123.2`), medians of 3 runs (full raw outputs and ranges in `crates/rvisor-kernel-platform/BENCHMARKS.md`):

**Whole warden — full 3-column arm64 `runtime` scoreboard (`cargo xtask bench runtime`, `RVISOR_PLATFORM=systrap`):**

| Metric | native (host) | `runsc --platform=systrap` | rvisor (`SeccompTrapPlatform`) | rvisor vs `runsc` |
|---|---:|---:|---:|---|
| Start-up (p50) | 0.26 ms | 26.84 ms | **5.54 ms** | **4.8× faster** |
| Syscall (`getpid`) | 216 ns | 3,522 ns | **2,426 ns** | **1.45× faster** |
| Syscall (`getpid`, libc-shaped site) | 215 ns | 3,573 ns | **2,446 ns** | **1.46× faster** |
| Page fault (4 KiB anon) | 1.29 µs | 1.96 µs | **2.04 µs** | parity |
| Memory per sandbox (host PSS) | 20 KiB | 43,170 KiB (8 procs) | **8,453 KiB** (3 procs) | **5.1× smaller** |
| Snapshot (1024 pages, 4 MiB) | — | 16.30 ms | **8.22 ms** (stw 0.31 ms) | **2.0× faster** |
| Restore | — | 28.94 ms | **3.30 ms** (lazy) | **8.8× faster** |
| Loopback TCP 64 B RTT (p50) | 6.93 µs | 45.96 µs | **27.44 µs** (p99 32 µs) | **1.67× faster** |
| Loopback TCP bulk (16 MiB one way) | 31,077 Mbps | 2,124 Mbps | **4,228 Mbps** | **2.0× faster** |
| Guest vDSO `clock_gettime` (`vdso_clock`) | 31.43 ns | 506.47 ns | **31.60 ns** (3 exits) | **16.0× faster** |

**Whole warden — 3-column arm64 `workloads` scoreboard (`cargo xtask bench workloads --iters 5`):** `busybox sh -c true` **8.18 ms** vs `runsc` 27.93 ms (**3.4× faster**); `file tree (3000 files)` **245.05 ms** vs `runsc` 331.86 ms (**1.35× faster**); Ubuntu-root `busybox` 145.10 ms / `glibc true` 150.62 ms / `bash -lc true` 179.28 ms (~137 ms rootfs setup cost); `process churn (200 x /bin/true)` 756.49 ms vs `runsc` 336.54 ms; `bash to first prompt (pty)` was skipped at `3f9ceef4` before `--tty` (#422 `3af7024a`) merged on `main`.

**Platform scoreboard (`runsc_scoreboard`, 6-syscall runner, same machine and session):**

| | native | `runsc --platform=systrap` | `SeccompTrapPlatform` (adaptive 50 µs) | `PtracePlatform` (pre-#1205) |
|---|---:|---:|---:|---:|
| `getpid` | 216 ns | 3,831 ns | **2,323 ns** | 31,264 ns |
| 16-byte `write` | 262 ns | 4,426 ns | **2,720 ns** | 27,955 ns |
| `mmap` + touch, per 4 KiB page (lazy) | 1.30 µs | 2.09 µs | **7.01 µs** | 39.98 µs |
| the same, range installed up front (eager) | | | **1.77 µs** | 1.77 µs |

**Platform micro-ops (`trap_cost` & `fork_cost`, same machine and session):** `SeccompTrapPlatform` (default adaptive 50 µs): `SYS_getpid` p50 **2.35 µs**, 4 KiB page-fault round trip **5.45 µs**, 4 KiB `map` **1.97 µs**, `protect` **1.44 µs**, `unmap` **1.88 µs**, `new_address_space` **364.0 µs**, whole lifecycle **659.7 µs**. `PtracePlatform` (pre-#1205) is ~18 µs per 4 KiB MM op and ~26 µs per syscall; use ptrace to debug, not to measure.

**Live stub handover (`live_handover`, #1128 `12efdd44`, 3 runs in Docker on M3 Pro; native Neoverse-V2 runs recorded from #1371 and #1415, Neoverse-V1 not run):** zero spawn/PSS penalty (`new_address_space` `396.9–423.2 µs` vs `388.6–433.1 µs` baseline, `20 KiB` stub PSS); `1000 ms` lifeline idle CPU `0.389–0.582%` of 1 core per 100 idle sandboxes; 1-vCPU Blue -> Green cutover `60.4–145.8 µs`, 4-vCPU `163.3–177.6 µs`, pre-commit abort+resume `29.7–47.6 µs`.

What that means for callers:

- **Install ranges, not pages, wherever policy allows.** A lazy per-page fault costs a trap plus a `map` (7.01 µs/page in `runsc_scoreboard`, 5.45 µs round trip in `trap_cost`), whereas installing the range up front costs 1.77 µs/page on `SeccompTrapPlatform` (and 2.04 µs/4KiB in whole-warden `runtime`), matching `runsc`.
- **The default backend beats `runsc --platform=systrap` on arm64 syscalls by ~1.45–1.65×** (`2,323` vs `3,831 ns` in `runsc_scoreboard`; `2,426` vs `3,522 ns` in `runtime`) and on guest `clock_gettime` by **16×** (`31.60` vs `506.47 ns`).
- **Adaptive hand-off spin (#565) eliminates oversubscription collapse on arm64:** on 4 host vCPUs (`systrap_smp`), 4-vCPU separate-spaces improved ~10× (`50.6 → 4.91 µs/trap`, `0.625 Mtraps/s`) and 8-vCPU improved ~5× (`60.8 → 12.2 µs/trap`, `0.491–0.527 Mtraps/s`), beating pure futex (`0.246–0.316 Mtraps/s`) even at 2× oversubscription, while keeping 1-CPU `tight` at `10.4 µs` (vs `108 µs` fixed spin) and 4-CPU `burn`/`pack` at `30.5`/`26.5 µs` (vs `151`/`54 µs` `runsc`).

## How to run the arm64 side

On an arm64 Linux host, plain `cargo`. On an arm64 Mac, in the development container:

```sh
cargo xtask linux-test rvisor-kernel-platform            # the crate's tests
docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work \
  -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 \
  timeout 900 cargo bench -p rvisor-kernel-platform --bench runsc_scoreboard
```

Arm64 benches in `crates/rvisor-kernel-platform/Cargo.toml` on `main`: `trap_cost`, `trap_split`, `systrap_smp`, `systrap_wait`, `dirty_pages`, `cpu_features`, `runsc_scoreboard`, `fork_cost`, `device_map`, `live_handover`. `runsc_scoreboard` leaves the `runsc` cells empty, with the reason, where `runsc` is not installed.

## What cannot be checked on this swath's machine

The development machine is an Apple M3 Pro; Linux arm64 runs in Docker's VM (Linux 6.12, 11 vCPUs, 7.7 GiB, Docker's seccomp filter). It has no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE, a 24 MHz counter and THP `always`. So `runsc` columns, SVE signal-frame behavior, PAC A/B runs, and non-containerized scaling are measured on a rented native arm64 VM through the orchestrator (#14, #526, #537, #1048). Bare-metal arm64 and nested-virtualization arm64 (`/dev/kvm`) have not been available, so arm64 KVM and bare-metal write-protect dirty-tracking costs remain unverified.
