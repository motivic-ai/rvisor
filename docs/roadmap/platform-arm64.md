# `platform-arm64` roadmap

Swath: the arm64 (`aarch64`) side of `rvisor-kernel-arch` (a shared contract crate; changes go in `[contract]` pull requests) and of `rvisor-kernel-platform` (`LinuxHost`, `PortableHost`, `BackingRegistry`, `PtracePlatform`, `SeccompTrapPlatform`, the arm64 vDSO, a future arm64 `KvmPlatform`), plus the arm64 benchmarks. The handbook other swaths read is `docs/swaths/platform-arm64.md`; numbers live in `crates/rvisor-kernel-platform/BENCHMARKS.md` (and `crates/rvisor-warden/BENCHMARKS.md` for `vdso_clock`).

Machines the numbers below come from. They are never mixed in one comparison:

- **Development machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB), macOS; Linux arm64 runs in Docker (`rvisor-dev:arm64`: Linux 6.12 LinuxKit, 11 vCPUs, 7.7 GiB, 4 KiB pages, `CNTFRQ_EL0` 24 MHz, THP `always`, Docker's default seccomp filter, no `/dev/kvm`, no userfaultfd, no `runsc`, no SVE). Shared with other agents: every number from it is noisy.
- **Rented native arm64 machine** (run by the orchestrator on request, issues #14, #474, #526, #537, #1048): 4 vCPUs Arm Neoverse-V1 r1p1 (AWS `m7g.xlarge` 15 GiB in #526/#537; `c7g.xlarge` 8 GiB in #1048), Ubuntu 24.04.5 LTS, Linux 7.0 (`7.0.0-1018-aws`), SVE at 256 bits, PAC, no container, no outer seccomp filter (`Seccomp: 0`), `runsc release-20261123.2`. A VM, not bare metal; no `/dev/kvm`.
- **CI-class native arm64 VM** (run by devex on request, issue #1371): 12 CPUs Arm Neoverse-V2 r0p1 (four reserved, burst to twelve), about 8.8 GiB, Linux 7.3.4, SVE and SVE2 at 128 bits, THP `madvise`, `Seccomp: 0`, no `/dev/kvm`. `runsc` was installed without its sentry sidecar in that run, so that record has no `runsc` column. The repeat (#1415) ran on a fresh VM of the same class with 12 CPUs reserved and 16.6 GiB visible, a different machine row, with `runsc release-20261123.2` working on `systrap` and `ptrace`; it is a separate record.

Last updated at `main` = `97205658` (2026-12-01, after the #1362 roadmap scrum and the first CI-class native record from #1371; no arm64 platform implementation change since `ab11aa40`).

---

## State on `main`

What exists, and the command that shows it. Run in the arm64 Linux container unless it says otherwise: `docker run --rm --init --platform linux/arm64 -v "$(pwd):/work" -w /work -e CARGO_TARGET_DIR=/work/target/linux-arm64 rvisor-dev:arm64 timeout 900 <command>`.

- **Whole crate, one command:** `cargo test -p rvisor-kernel-platform` passes in `rvisor-dev:arm64` (and in `Linux (arm64)` CI under `cargo-nextest` with `threads-required = 2`, #773).
- **A1, arm64 arch module** (`rvisor-kernel-arch`, #39, #46, #307, #454, #1151): `Regs`, 528-byte FPSIMD `FpState`, `CpuFeatures` with `hwcap::GUEST` / `hwcap2::GUEST`, `CpuFeatures::guest_view()`, and `is_superset_of` checking exact non-zero `dczid_el0`/`ctr_el0` geometry (#454), `ARM64_LAYOUT` (Rule H2, including vDSO window offsets and guard-page validation #1151), the 4,688-byte `rt_sigframe` build and parse, the `mov x8, #139; svc #0` trampoline, the shared ELF64 parser and initial-stack builder. Consumers wired on `main`: kernel `AT_HWCAP`/`AT_HWCAP2` + `/proc/cpuinfo` (#590), snapshot manifest `guest_cpu` compatibility + fail-closed arm64 PAC capture guard + warden capture/restore (#682, #1083, closes #960), and worker arm64 CPU fingerprint (`arm64_host_info()` wired in control #1053, closes #976).
- **R3, Linux `Host` and `PtracePlatform`** (#40, #46, #52, #208, #358, #364, #571, #937, #987, #1009, #1075, #1168, #1205, #1270): raw-syscall `LinuxHost` with host vDSO clock reads (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`, `CLOCK_REALTIME` via `extern "C"` `clock_gettime(2)` with raw-syscall fallback, #571 `f354f6dd`, closes #479; native Neoverse-V1 #1048: 32.0–32.2 ns vs 268.7–274.4 ns raw, **8.5× faster**), `BackingRegistry` descriptor pinning + exact-ID live handover export/import (#1009) + `dup_backing_fd` (#1168, closes #1161), `cachestat_hybrid` `SharedMemfd` dirty pages (#1075, arm64 Docker record at `c5b2f3b9`: 22.9× vs `seek_data` on 64 MiB `25%_strided`, 100% cross-mapping + swap exact) + `PAGEMAP_SCAN` for `PrivateAnon` + `pread64` for `PrivateFile`, `MADV_NOHUGEPAGE`, `register_readonly_file`, `MapSource::Device` on ptrace (#364), uniform `SIGBUS -> Exit::Signal` (#937 `78795309`, closes #975 via #1146) and `SIGSEGV` `SEGV_MAPERR|SEGV_ACCERR`-only `Exit::Fault` (#987 `83cf467f`), and the optimized arm64 `PTRACE_SYSEMU` backend (#1205 `d008222f` + #1270 `ab11aa40`: spawn-time tracer+tracee round-robin CPU co-pinning via zero-TLS `SYS_sched_getaffinity(0)`, lazy FPSIMD `NT_PRFPREG` sync, cached `tpidr_el0` write elision, and lock-free adaptive handoff with 1-CPU spin bypass and `SPIN_MAX_LEVEL = 10`; Docker `SYS_getpid` p50 `76.96 → 18.75 → 4.21 µs`, **18.3× faster** than pre-#1205, and 1-CPU `taskset -c 0` p99 `105.42 → 7.33 µs`; immune to #936's `exit_ptrace` deadlock via dedicated `CtrlHandle`/`ExecRunner` threads).
- **K3, `SeccompTrapPlatform`** (#77, #322, #453, #485, #532, #565, #567, #578, #607, #620, #669, #696, #718, #1009, #1030, #1128):
  - **Concurrent vCPUs per address space (#322):** one stub thread per vCPU slot under separate MM/vCPU/no-clone seccomp filters, sealed stub code (`O_RDONLY` reopen for Linux < 6.13, #620, closes #597), read-only `MmReqPage` and `SlotRo`, kicks on signal 64, `USER_NOTIF` slow path for kernel-clobbered `x0` values. Default arm64 warden backend (#254); `RVISOR_PLATFORM=ptrace` selects the fallback.
  - **Cheaper `map` (#485) + `MapSource::Device` (#532 `a019e0f1`):** 64-slot stub backing-fd cache plus a 1-byte `pwrite64` MM reply into an unmapped memfd; `MapSource::Device` passes descriptors per map and never caches them (`caps().device_mapping == true`). Native Neoverse-V1 (#1048): 4 KiB `map` p50 **1.97 µs**, `protect` **1.44 µs**, `unmap` **1.88 µs**, 4 KiB page-fault round trip **5.45 µs**.
  - **M7 fork & run hot-path wave (#578, #669, #696, #718) + adaptive hand-off spin (#565 `3f9ceef4`, closes #407):** eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep, pipelined slot-0 spawn, parallel Thread 0 / Thread 1 boot + bootstrap `STUB_REPLY_FD`, per-`run` hot-path trim, and adaptive hand-off spin (`DEFAULT_SPIN_NS = 50_000` with stub-RO `mm_spin_hint` / `spin_hint`). Confirmed on native Neoverse-V1 (#1048): `new_address_space` **364.0 µs**, whole lifecycle **659.7 µs**, `SYS_getpid` p50 **2.35 µs**, `systrap_smp` 4-vCPU separate-spaces **~10× faster** (`50.6 → 4.91 µs/trap`, `0.625 Mtraps/s`) and 8-vCPU **~5× faster** (`60.8 → 12.2 µs/trap`, `0.491–0.527 Mtraps/s`).
  - **Live stub descriptor handover (#1009 `06fa4bd4`, #1128 `12efdd44`, part of #953):** zero-thread MM-thread `FUTEX_WAIT` timeout + `recvfrom(MSG_PEEK|MSG_DONTWAIT)` transferable lifeline on `STUB_SOCK_FD = 3`, `LiveStubExportV1` (6 FDs/space + active `USER_NOTIF` FDs), `export_space_live` / `commit_space_handoff` / `abort_space_handoff` / `import_space_live` / `activate_live_space` (matching x86-64 #1153 `df0d3749`), live `MapSource::Device` VMA continuity, pre-commit rollback, cross-process Blue-exit survival, and `benches/live_handover.rs` (`BENCHMARKS.md` Docker record: `0.389–0.582%` of 1 core per 100 idle sandboxes at `1000 ms`, 1-vCPU cutover `60.4–145.8 µs`, 4-vCPU `163.3–177.6 µs`).
  - **Fault parity & `ESR_ELx_CM` decoding (#1030 `90c1f4d9`):** restricts `SIGSEGV -> Exit::Fault` to `SEGV_MAPERR | SEGV_ACCERR`, decodes `ESR_ELx_CM` (bit 8) cache-maintenance aborts (`DC CVAU`/`DC CVAC`/`DC CIVAC`) as `Access::READ` while keeping `DC ZVA` as `Access::WRITE`.
  - **Guest pointer-auth keys disabled (#453) & offline Machine Registry facts (#944 `54f3fd0a`):** `PR_PAC_SET_ENABLED_KEYS` disables address keys in every stub; `host_cpu_features()`, `guest_pac_keys_disabled()`, `arm64_host_info()`, and `arm64_ami_cpu_caps_mask()` expose deterministic hardware/feature facts for `rvisor-infra-ami` and `rvisor-worker` `Hello` (#976, wired in control #1053). Verified on native Neoverse-V1 (#1048): `ami_cpu_caps_mask=0x3f00000000`, `pac_keys_disabled=true`, CRC32 56.5×, SHA-256 7.86×.
  - **Parallel test isolation (#567):** `fd_shared()` / `fd_exclusive()` in `acceptance_systrap_arm64.rs` and `live_stub_handover_arm64.rs` eliminates `/proc/self/fd` race failures (closes #544, #553).
- **M11 live-migration readiness suite (`tests/arm64_m11_readiness.rs`, #1143 `6a00e3f3`):** 4 permanent arm64 integration tests verifying write-protect pre-copy dirty convergence + cross-backend (`SeccompTrapPlatform` -> `SeccompTrapPlatform` and `PtracePlatform`) destination resume, cross-host `CpuFeatures` upgrade/downgrade + geometry refusal matrix, `arm64_host_info()`/caps consistency, and vDSO bracketed calibration + cross-host monotonicity.
- **Trap-cost split and syscall-site patching study (#450; native runs #526, #1048):** `benches/trap_split.rs` and `docs/designs/k3-patching-arm64.md`. Decision holds on native Neoverse-V1 (#1048): do not build arm64 syscall-site patching now (`F1` is `2,326 ns`, `1.65×` faster than `runsc --platform=systrap`, and SVE puts only a 16-byte header-only record in the `SIGSYS` frame).
- **K5, arm64 vDSO wired into warden on `main` (#82, #297 `a6ec20b5`, #1050 `a5a18e84`, #1051 `1817a7cb`, closes #443):** guests get the arm64 vDSO and `PooledVvar` by default; `GuestVdso::start` rebuilds a fresh destination-calibrated `vvar` page on restore. Native Neoverse-V1 (#1048): **31.60 ns/call** vs native Linux **31.43 ns/call** (+0.17 ns), **16.0× faster** than `runsc` (`506.47 ns/call`) and **90.8× faster** than trapping `svc #0` (`2,870 ns/call`).
- **Gate G1, snapshot/restore, exit-group stop, and M8 live handover on arm64** (#269, #467, #561, #671, #1157): `rvisor-warden` G1, cross-backend live snapshot/restore, exit-group spinning-sibling stop (#1157), and non-GPU M8 blue-green live warden handover (`m8_live_handover.rs`) run on arm64 in CI.
- **Benchmarks, one command each** (`cargo bench -p rvisor-kernel-platform --bench <name>`): `trap_cost`, `trap_split`, `systrap_smp`, `systrap_wait`, `dirty_pages`, `cpu_features`, `runsc_scoreboard`, `device_map`, `fork_cost`, `live_handover`; plus `cargo bench -p rvisor-warden --bench vdso_clock` and `cargo xtask bench {runtime,workloads}`.

### Where arm64 stands against `runsc` (native Neoverse-V1 VM, 3 runs, medians; #1048 at `3f9ceef4`)

Whole warden (`cargo xtask bench runtime`, `RVISOR_PLATFORM=systrap`, `runsc release-20261123.2 --platform=systrap`) + `vdso_clock`:

| Metric | native | `runsc` systrap | rvisor (`SeccompTrapPlatform`) | rvisor vs `runsc` |
|---|---:|---:|---:|---|
| Start-up (p50) | 0.26 ms | 26.84 ms | **5.54 ms** | **4.8× faster** |
| `getpid` (raw / libc-shaped) | 216 / 215 ns | 3,522 / 3,573 ns | **2,426 / 2,446 ns** | **1.45× faster** |
| Page fault (4 KiB anon) | 1.29 µs | 1.96 µs | **2.04 µs** | parity |
| Memory per sandbox (host PSS) | 20 KiB | 43,170 KiB | **8,453 KiB** | **5.1× smaller** |
| Snapshot (1024 pages) | — | 16.30 ms | **8.22 ms** (stw 0.31 ms) | **2.0× faster** |
| Restore | — | 28.94 ms | **3.30 ms** (lazy) | **8.8× faster** |
| Loopback TCP 64 B RTT / 16 MiB bulk | 6.93 µs / 31.1 Gbps | 45.96 µs / 2.12 Gbps | **27.44 µs / 4.23 Gbps** | **1.67× / 2.0× faster** |
| Guest vDSO `clock_gettime` (`vdso_clock`) | 31.43 ns | 506.47 ns | **31.60 ns** | **16.0× faster** |

Platform layer (`runsc_scoreboard`, 6-syscall runner, same machine and session): `getpid` **2,323 ns** vs `runsc` 3,831 ns (**1.65× faster**); 16-byte `write` **2,720 ns** vs `runsc` 4,426 ns (**1.63× faster**); 4 KiB `mmap`+touch **7.01 µs** lazy / **1.77 µs** eager vs `runsc` 2.09 µs. Real workloads (`workloads --iters 5`): `busybox sh -c true` **8.18 ms** vs `runsc` 27.93 ms (**3.4× faster**); `file tree (3000 files)` **245.05 ms** vs `runsc` 331.86 ms (**1.35× faster**); Ubuntu-root rows (`145–179 ms`) and `process churn` (`756 ms`) reflect kernel/VFS rootfs & fork/exec costs.

---

## In flight

None — all Phase 2A, Phase 2B, and Phase 2C software PRs (`#565`, `#1009`, `#1030`, `#1051`, `#1072`, `#1128`, `#1143`, `#1205`, `#1213`, `#1243`, `#1270`) are merged on `main`.

---

## Next steps, in order

### Phase 2A — M7 arm64 performance & GPU-parity wave *(COMPLETE)*

1. *(Done)* **Land #565 (`arm64-adaptive-spin`, closes #407):** merged at `3f9ceef4`.
2. *(Done)* **Re-record arm64 `vdso_clock` post-#297 (closes #443):** #297 (`a6ec20b5`), Docker 3-run record #1051 (`1817a7cb`), native Neoverse-V1 record #1048 (`31.60 ns/call`, `16.0×` faster than `runsc`).
3. *(Done)* **Batched native Neoverse-V1 run (#1048 at `3f9ceef4`):** completed all 6 blocks, recorded verbatim in `BENCHMARKS.md` (#1072 `05a89acc`).

### Phase 2B — Cross-swath seams for M5 (C10), M7 (K7), M8/M10 (U3 + GPU), and M11 (L3/L6) *(SOFTWARE COMPLETE)*

4. *(Done)* **M5 (C10 `rvisor-infra-ami`) arm64 offline Machine Registry profiler seam:** landed in **#944** (`54f3fd0a`), verified on native Neoverse-V1 (#1048), wired into `rvisor-worker` in control #1053 (closes #976).
5. *(Done)* **M7 (K7) 3-column `runtime` + `workloads` scoreboards on arm64:** completed on native Neoverse-V1 (#1048).
6. *(Done)* **M8 (U3) / M10 (D12a/D12b) live stub descriptor handover (#1009 `06fa4bd4`, #1128 `12efdd44`, #953) & fault parity (#1030 `90c1f4d9`):** all three PRs merged on `main` with green CI and exact method-signature parity with x86-64 #1153 (`df0d3749`).
7. *(Done — software)* **M11 (L3/L6) cross-host arm64 live migration readiness:** kernel `cpu_snapshot` wiring landed (#1083, closes #960); permanent 4-test arm64 M11 readiness suite landed (#1143 `6a00e3f3`). Remaining hardware item: re-measure `UFFD_FEATURE_WP_ASYNC` re-protect cost on bare-metal arm64 when available.

### Phase 2C — Fallback parity, cross-swath integration, and hardware-gated milestones

8. *(Done)* **Land #1205 (`arm64-ptrace-hotpath`, `d008222f`) & #1270 (`arm64-ptrace-cosched-exp`, `ab11aa40`) and record A/Bs + arm64 `dirty_pages` numbers in `BENCHMARKS.md`:**
   - `#1205` (`d008222f`) and `#1243` (`61ba20e7`) landed the hot-path wave and recorded the 3-round interleaved Docker A/B (`697cc867` vs `c5b2f3b9`) plus 3-round arm64 `dirty_pages` (`cachestat_hybrid`).
   - `#1270` (`ab11aa40`) replaced per-stop `maybe_coschedule_tracee` with spawn-time tracer+tracee round-robin CPU co-pinning (`SYS_sched_getaffinity(0)` + `COSCHED_RR`) and fixed the 1-CPU spin tail (`allowed_cpu_count <= 1` spin bypass + `SPIN_MAX_LEVEL = 10`), cutting Docker `PtracePlatform` `SYS_getpid` p50 a further **4.53×** (`19.08 → 4.21 µs`; **18.3×** vs pre-#1205) and 1-CPU `taskset -c 0` p99 **14.38×** (`105.42 → 7.33 µs`), recorded verbatim in `crates/rvisor-kernel-platform/BENCHMARKS.md`.
9. *(Done — closed on #953 via kernel #1232 `8173023e`)* **Live stub descriptor handover integration:**
   - `kernel` PR `#1232` wired `SeccompTrapPlatform` live stub handover directly over `RVHO` (`LIVE_STUB_FD_COUNT == 6` matches arm64's single inherited `USER_NOTIF` FD) without requiring a `[contract]` trait in `rvisor-kernel-core`; issue `#953` is closed.
10. *(Done on the Neoverse-V2 CI VM class, #1371 and #1415; not run on Neoverse-V1)* **Batched native confirmation run (requested in `#1244`, updated to `ab11aa40`):**
    - **Goal:** Batch native confirmation of `live_handover` (#1128), post-#1205/#1270 `PtracePlatform` (`runsc_scoreboard` vs `runsc --platform=ptrace` + 256-bit SVE `arm64_cpu_state`), `dirty_pages` (`cachestat_hybrid` on arm64 Linux 7.0, #1075), and `workloads` row 7 (`bash to first prompt (pty)` — `#422` / `3af7024a`) into one ~8–10 minute rented VM run (`#1244`). The whole run is one command, `bash crates/rvisor-kernel-platform/benches/arm64_native_batch.sh`; devex ran it once on the native Arm CI VM class (#1371, recorded in `BENCHMARKS.md`); the `runsc` columns were empty there, and the repeat with a working `runsc` (#1415) is the second record. #1244 is closed.
11. **K1, then K2: arm64 KVM (`src/kvm/arm64.rs`)** *(size: large; numbers hardware-blocked, correctness under emulated EL2 per item 13)*
    - **Goal:** Implement arm64 `KvmPlatform` (K1 host-warden KVM, then evaluate K2) enforcing exact `ARM64_LAYOUT` (Rule H2) so sandboxes can live-migrate between KVM and `SeccompTrapPlatform` arm64 workers.
    - **Blocked on:** see [Hardware this swath still needs](#hardware-this-swath-still-needs) below (arm64 `/dev/kvm` with in-kernel GICv3, and bare-metal arm64 for bare-metal KVM conclusions; #229). Nothing is built; `src/kvm/` has no arm64 module.

### Phase 3 — Vivid arm64 (from the #1362 scrum; proposals until the owner approves)

12. **Review the arch-neutral machine interface authored by `platform-x86` before devices depend on it:** ensure arm64 requirements are first-class — in-kernel GICv3 as a saved and restored object, PSCI, DTB boot, `ONE_REG` system-register capture, MMIO-only exits, and no port I/O, ACPI, or LAPIC assumption.
13. **Arm64 machine core (`src/kvm/arm64/`):** correctness first, under emulated EL2 on the x86-64 fleet (decided on #1373). Done so far: the arm64 `impl MachineArch` on the neutral interface of #1450 (`build` with the vGICv3 created after every vCPU, `set_boot_state`, `irq_line`; `tests/kvm_machine_arm64.rs`), which replaced the first-vCPU proof of #1399; and the arm64 half of #1481: the configuration encoding, `save` and `restore` (per-vCPU registers from `KVM_GET_REG_LIST` behind a class allowlist, vCPU events, MP state, the vGICv3 distributor, redistributors, CPU system registers and line levels; `flush_to_guest_ram` has nothing to write until there is an ITS); and `VmExit::Nisv` for a data abort KVM cannot describe as MMIO, answered with `Arm64::inject_external_data_abort`. Dirty tracking on #1504's neutral code is tested the same way, with the dirty ring's backup bitmap enabled in `build`: on arm64 kernels before an upstream fix of November 2026 the ring alone leaves a tracked slot untracked and loses guest writes on huge-page-backed RAM (#1629; reproduced under emulated EL2 with hugetlbfs-backed guest RAM). `take_dirty` also collects that bitmap (`KVM_GET_DIRTY_LOG` after the ring reset), which is where the kernel records a write to guest RAM made with no vCPU loaded, such as an ITS table save; tested with an in-kernel ITS that the machine itself does not have yet. Every number waits for an arm64 `/dev/kvm` host (see [Hardware this swath still needs](#hardware-this-swath-still-needs)).
14. **Image-build placement (`linux/arm64`):** `linux/arm64` build stages place by architecture match on `arm64_host_info()` (control-owned predicate, no platform change; cross-architecture `RUN` under emulation is not provided by this swath).
15. **Arm64 Vivid machine (`crates/rvisor-vivid/src/arm64/`):** the counterpart of the x86-64 machine of #1678, under emulated EL2 until there is an arm64 KVM host. Done so far: the KVM-free half, which is the guest-physical layout, a device-tree writer, the arm64 `Image` loader, and `write_boot_data` (device tree in guest RAM, boot `pc` and `x0`). Next, in order: the 8250 model and console capture shared with x86-64; an arm64 kernel configuration for `cargo xtask fixtures --vivid`; the machine loop (MMIO exits to devices, PSCI power-off and reset as `SystemEvent`); a boot test through `tests/arm64_el2.sh`.

---

## Hardware this swath still needs

Rented hardware is tracked on #229. As of the #1362 scrum, the fleet has x86-64 KVM hosts and no arm64 KVM host; arm64 KVM remains a separate evidence request.

- **A native Neoverse-V1 VM with a 7.3 kernel, no KVM needed** (4 or more CPUs, no container, `Seccomp: 0`): one `dirty_pages` run there separates kernel from CPU for Open decision 5. Only a 256-bit SVE host can repeat the SVE check at that width. The two CI-class runs (#1371, #1415) filled everything else #1244 asked for: native `live_handover` (Decision 8), native `dirty_pages` (Decision 10), `workloads` row 7, and `PtracePlatform` against `runsc --platform=ptrace` (Decision 15).
- **An arm64 Linux host that exposes `/dev/kvm` with an in-kernel GICv3** (bare metal, or a VM with nested virtualization): K1/K2 arm64 `KvmPlatform` (`src/kvm/arm64.rs`) and the arm64 half of the Vivid machine core. Nothing can be measured without it. Correctness work does not wait for it (#1373): on 2026-12-01, on an x86-64 fleet host, an arm64 Linux 6.12 guest under QEMU TCG with emulated EL2 (`-machine virt,virtualization=on,gic-version=3 -cpu max`) exposed `/dev/kvm` with API 12, a 52-bit IPA limit, `ONE_REG`, PSCI 0.2, irqfd/ioeventfd, the acquire/release dirty ring, the counter offset, and a creatable in-kernel GICv3 (the `kvm_probe` step of `benches/arm64_native_batch.sh`). No vCPU has run guest code there yet. Emulated EL2 is for correctness tests only and never a source of numbers.
- **Bare-metal arm64** (not a VM): the `UFFD_FEATURE_WP_ASYNC` re-protect re-measure behind Decision 11, and any bare-metal KVM conclusion.

---

## Decisions

### Made (each rests on a record in `crates/rvisor-kernel-platform/BENCHMARKS.md`)

1. **Adaptive hand-off spin on arm64 seccomp-trap (`DEFAULT_SPIN_NS = 50_000`)** (#565, native confirmation #1048): eliminates oversubscription collapse while keeping fast-path latency. Native Neoverse-V1 `systrap_wait`: 1-CPU `tight` `108.0 → 10.4 µs`, `fault` `233.7 → 36.3 µs`, `burn` `291.6 → 41.5 µs`, `pack` `235.2 → 38.0 µs`; 4-CPU `burn` `30.5 µs` (vs `150.9 µs` `runsc`), `pack` `26.5 µs` (vs `183.9 µs` fixed / `54.5 µs` `runsc`), `wblock` `2.49 µs` (no regression). Native `systrap_smp`: 4-vCPU separate-spaces ~10× faster (`50.6 → 4.91 µs/trap`, `0.625 Mtraps/s`), 8-vCPU ~5× faster (`60.8 → 12.2 µs/trap`, `0.491–0.527 Mtraps/s`, beating `spin_ns=0` by 1.7–2.0×). Keep 50 µs cap over 5/10/20 µs (`adapt 5us` regresses 4-CPU `idle fault` 2.2× and hits 2 ms `burn` outliers).
2. **One stub thread per vCPU + 64-slot fd cache + 1-byte `pwrite64` MM reply** (#322, #485, #532; native records #526, #1048): native 4 KiB `map` p50 **1.97 µs**, fault round trip **5.45 µs**, warden 4 KiB anon page fault **2.04 µs/4KiB** (matching `runsc` `1.96 µs`). `MapSource::Device` descriptors are passed per map and never cached (#532 `a019e0f1`).
3. **Do not build arm64 syscall-site patching now** (#450, native confirmations #526 & #1048, `docs/designs/k3-patching-arm64.md`): on native Neoverse-V1 (#1048), `SIGSYS` + `rt_sigreturn` is `1,703 ns` of `2,326 ns` `F1`, SVE puts only a 16-byte header-only record in the `SIGSYS` frame, and `SeccompTrapPlatform` is already `1.45–1.65×` faster than `runsc --platform=systrap`.
4. **arm64 guest CPU baseline and PAC keys off** (#453, #454, #518, #537/#607, #944, #1048, `docs/designs/arm64-cpu-baseline.md`): advertise only stateless ISA features (`hwcap::GUEST`/`hwcap2::GUEST`: CRC32 56.5×, SHA-256 7.86× on Neoverse-V1), never SVE/PAC/BTI/MTE/`HWCAP_CPUID`; disable guest PAC address keys in every stub for snapshot portability (zero measurable cost in #537 A/B).
5. **Host vDSO clock reads in `LinuxHost`** (#571 `f354f6dd`, #479, native #1048): `extern "C"` `clock_gettime(2)` with raw-syscall fallback beats raw `SYS_clock_gettime` by **8.5×** on native Neoverse-V1 (`32.0–32.2` vs `268.7–274.4 ns`) and >9.3× in Docker.
6. **Eager `/proc`-free slot 0 + non-blocking `DyingStubs` reap sweep (#578), pipelined slot-0 spawn (#669), and parallel stub boot (#696) for arm64 `fork_cost`; lazy 1-stub pre-warmer discarded (#706):** native Neoverse-V1 (#1048) `new_address_space` is `364.0 µs`, whole platform lifecycle `659.7 µs`, and at 1024 dirty pages `rvisor-warden systrap` (`1,823 µs` wall, `2,700 µs` CPU) matches `runsc` wall time (`1,606–1,842 µs`) at lower CPU (`2,900–3,867 µs`). Both lazy 1-stub pre-warmer prototypes were measured in Docker A/Bs and discarded (#706).
7. **arm64 `SeccompTrapPlatform::run` hot-path cut (#718 `51e7ec9b`, native #1048):** eliminates unconditional 528-byte `FpState` copy, per-run lock round trips, `Regs` stack bounces, and `RwLock<HashMap>` contention (`F1` `2,514 → 2,326 ns`, `runsc_scoreboard` `getpid` `2,487 → 2,323 ns` on Neoverse-V1).
8. **Zero-thread MM-thread `FUTEX_WAIT` timeout + `recvfrom(MSG_PEEK|MSG_DONTWAIT)` transferable lifeline for live stub handover (#1009 `06fa4bd4`, #1128 `12efdd44`, #953; Docker record on `main`; native Neoverse-V2 record from #1371):** zero spawn penalty (`396.9–423.2` vs `388.6–433.1 µs`), identical 20 KiB stub PSS, and `0.389–0.582%` of 1 core per 100 idle sandboxes at `lifeline = 1 s`; live handover cutover is `60.4–145.8 µs` (1 vCPU) / `163.3–177.6 µs` (4 vCPUs), abort+resume `29.7–47.6 µs`. On the native Neoverse-V2 VM (#1371, three runs) the lifeline adds 1.6–5.1% to `new_address_space` within a run while the row itself moves 24% between runs, stub PSS is 20 KiB either way, `lifeline = 1 s` costs `0.12–0.22%` of 1 core per 100 idle sandboxes, and cutover is `60.8–72.5 µs` (1 vCPU) / `112.5–129.1 µs` (4 vCPUs).
9. **`PtracePlatform` clears `NT_ARM_SYSTEM_CALL` unconditionally** before the stop that recovers `x7` (Docker, section "Package R3"), reports host `SIGBUS` as `Exit::Signal` (#937), and restricts `Exit::Fault` on `SIGSEGV` to `SEGV_MAPERR | SEGV_ACCERR` (#987; `SeccompTrapPlatform` parity + `ESR_ELx_CM` read aborts in #1030 `90c1f4d9`).
10. **`LinuxHost::dirty_pages` uses `cachestat_hybrid` for `SharedMemfd` (#1075 `28e326ec`), non-destructive `PAGEMAP_SCAN` for `PrivateAnon`, and `pread64` for `PrivateFile`:** confirmed in both the x86-64 WSL2 record (`390b32dd`: 8.7× on 64 MiB `25%_strided`) and the 3-round arm64 Docker Linux 6.12 record (`c5b2f3b9`: `63.5` vs `1,454.2 µs`, **22.9× faster** on 64 MiB `25%_strided`, `36.6` vs `105.5 µs` **2.88×** on `1%_sparse`, 100% cross-mapping and `MADV_PAGEOUT` swap accuracy). Native arm64 Linux 7.3.4 on Neoverse-V2 (#1371): `173.2–177.7` vs `1,368.9–1,387.5 µs` (**7.7–8.0×**) on 64 MiB `25%_strided` and `87.5–87.6` vs `113.2–113.5 µs` on `1%_sparse`; slower than `seek_data` on the cross-mapping and `MADV_PAGEOUT` cases (3–15% on `25%_strided`, 28–57% or 7.7–13.4 µs on the small `1%_sparse` and `25%_contig` rows), with the same page counts.
11. **No `UFFD_FEATURE_WP_ASYNC` re-arm in arm64 incremental passes** *(reopened, see Open decision 5)*: it rests on a native Neoverse-V1 VM re-protect cost of 16–17 µs/page vs ~0.27 µs on x86-64. The Neoverse-V2 record from #1371 measured 0.35–0.39 µs/page across its four rows.
12. **vDSO page layout & default enablement (#82, #297, #1050, #1051, #1048, #1151):** one 64-byte `vvar` record, guard page between trampoline and `vvar` (Rule H2 offsets in `rvisor-kernel-arch` #1151); on native Neoverse-V1 (#1048), guest `clock_gettime` is **31.60 ns/call** (+0.17 ns over native Linux, 16.0× faster than `runsc`, 90.8× faster than trapping).
13. **Installing a range beats one fault per page on every backend** (native #1048: `1.77` vs `7.01 µs/page` on seccomp-trap; policy handed to kernel in #326).
14. **Arm64 `PtracePlatform` hot-path wave & spawn-time tracer+tracee co-pinning (#1205 `d008222f` + #1270 `ab11aa40`; Docker 3-round interleaved A/Bs at `697cc867` vs `c5b2f3b9` and `d8005435` vs `ab11aa40`):** `#1205` added lazy FPSIMD sync, cached `tpidr_el0` write elision, lock-free adaptive handoff, and tracee-only co-scheduling (`SYS_getpid` p50 `76.96 → 18.75 µs`, 4.10×). `#1270` replaced per-stop `SYS_getcpu`/`SYS_sched_setaffinity` with spawn-time tracer+tracee co-pinning (`SYS_sched_getaffinity(0)` + `COSCHED_RR`) and bypassed handoff spinning when `allowed_cpu_count <= 1` (`SPIN_MAX_LEVEL = 10`), cutting Docker `SYS_getpid` p50 a further **4.53×** (`19.08 → 4.21 µs`; **18.3×** vs pre-#1205), p99 **7.86×** (`43.21 → 5.50 µs`), fault round trip **2.25×** (`23.12 → 10.29 µs`), 4 KiB MM ops **2.35–2.37×** (`15.08–15.96 → 6.38–6.79 µs`), `runsc_scoreboard` `getpid` **4.76×** (`20.03 → 4.21 µs`), and 1-CPU `taskset -c 0` p99 **14.38×** (`105.42 → 7.33 µs`). Native confirmation is Decision 15.
15. **Arm64 `PtracePlatform` is cheaper per trap than `runsc --platform=ptrace` on a native host (#1415, Neoverse-V2 CI-class VM, 12 reserved CPUs, Linux 7.3.4, three runs of one invocation each):** `getpid` `5.65–5.80 µs` against `13.07–13.30 µs` (2.3×) and 16-byte `write` `5.77–5.84 µs` against `12.33–17.45 µs`, in every run; before #1205 and #1270 the order was the other way (#1048: `31.3` against `19.8 µs`). Lazy 4 KiB faults stay `18.6–19.1 µs` on this backend (eager `mmap` `1.15–1.22 µs`). `PtracePlatform` stays the arm64 fallback as it is.

### Open

1. *(Settled by Decision 15.)* **`PtracePlatform` native confirmation vs `runsc --platform=ptrace`:** pre-#1205 `getpid` was `31.3` vs `19.8 µs` in #1048; `#1205` (`d008222f`) + `#1270` (`ab11aa40`) cut Docker `PtracePlatform` `getpid` by **18.3×** (`76.96 → 4.21 µs`). The native Neoverse-V2 run (#1371) measured `PtracePlatform` `getpid` p50 `5.65–5.68 µs` (`SeccompTrapPlatform` `1.53–1.56 µs`) but has no `runsc` number: the comparator's sentry sidecar was missing on that VM. The #1415 run gave both columns on one machine.
2. **KVM on arm64 (K1/K2):** numbers blocked on hardware (the `WP_ASYNC` re-arm cost is Open decision 5); see [Hardware this swath still needs](#hardware-this-swath-still-needs) above (#229).
3. **`USER_NOTIF` under an outer container filter:** outer `SECCOMP_RET_ERRNO` pre-empts the slow path for a narrow set of `x0` values; workers on plain VMs are unaffected.
4. **`workloads` Ubuntu-root setup (~137 ms) & `process churn` (756 ms vs 337 ms `runsc`):** exposed by #1048; kernel/VFS-side (minimal-root `busybox` is 8.18 ms, 3.4× faster than `runsc`; `bash to first prompt (pty)` was skipped in `#1048` before `#422` / `3af7024a` landed on `main`). On the Neoverse-V2 VM (#1371) row 7 is `161.59 / 208.10 / 192.55 ms` under rvisor against `3.88–4.53 ms` native, and `process churn` is `652–732 ms` against `34–38 ms` native; no `runsc` column there. The #1415 record has the column, on a different VM size: per run, rvisor is 3.7 to 5.2 times slower than `runsc` on the four Ubuntu-root rows (`bash -lc true` `118–169` against `28–46 ms`; `bash to first prompt (pty)` `115–177` against `27–42 ms`) and 2.2 to 2.8 times on `process churn`, which runs on the minimal root (`482–622` against `177–237 ms`), while minimal-root start-up is ahead (`busybox sh -c true` `5.5–7.9` against `18–30 ms`). With the kernel swath (#1416, #1483).
5. **`UFFD_FEATURE_WP_ASYNC` re-arm cost on arm64 (Decision 11 reopened):** `scan+rearm` of 41 dirty pages (16 MiB `PrivateAnon`) took `661.6 µs` on the Neoverse-V1 VM with Linux 7.0 and `14.8–15.6 µs` on the Neoverse-V2 VM with Linux 7.3.4 (#1371), 42–45× apart. CPU, kernel and hypervisor all differ between the two, so the cause is not known. One `dirty_pages` run on a Neoverse-V1 VM with a 7.3 kernel would separate kernel from CPU. Until then the incremental passes keep the Decision 11 behaviour.

---

## Traps

- **Trunk Merge Queue on `main` (#734):** queue reviewed, green swath PRs by commenting `/trunk merge` (`gh pr comment <n> --repo motivic-ai/rvisor --body "/trunk merge"`). Do NOT use `gh pr merge` or GitHub `merge-async`. Never use `[skip ci]`.
- **Backticks inside a double-quoted shell string** run as commands. Bodies go through `--body-file` or a quoted heredoc.
- **Everything that can wait gets a `timeout`**: `docker run`, a guest run, `gh pr checks --watch`.
- **Stale fixtures:** `rvisor-kernel-sys` loads prebuilt `target/fixtures/aarch64-linux-musl/*` without checking their age. Rebuild after merging `main`.
- **Every test in `acceptance_systrap_arm64.rs` and `live_stub_handover_arm64.rs` must acquire `fd_shared()`** (or `fd_exclusive()` for process-wide fd counting; #567) so parallel tests never perturb `/proc/self/fd` leak assertions.
- **A constant number of counter ticks is not a time.** Scale by `CNTFRQ_EL0` (#386).
- **THP `always` in the development VM:** `LinuxHost` advises `MADV_NOHUGEPAGE`; native bench rows still benefit from THP, so record THP state.
- **The Docker VM has 7.7 GiB.** Never run concurrent cargo builds in Docker (exit 137 = OOM).
- **The arm64 kernel's signal path truncates `x0`** when low 32 bits are -514 or -516: both backends carry a fix (`NT_ARM_SYSTEM_CALL = -1`; trap tag + `USER_NOTIF`). Do not simplify either away.
- **Stacked seccomp filters take the minimum action:** `TRAP < ERRNO < USER_NOTIF`.
- **Kick signal:** use 64 with `SA_RESTART` and drain with `rt_sigtimedwait`.
- **glibc's `rseq` registration is inherited across `clone`:** spawn stubs from a raw-cloned thread with no TLS.
- **With guest threads running in parallel, no reply the warden waits on may live in memory the guest can write** (#370, #322). A `run()` return does not prove the guest stopped (#417).
- **Review findings that keep coming back:** references formed over shared pages (use raw pointers and volatile access); sealing a memfd ever mapped writable; keying watchers by raw fd numbers; tagged PCs in BPF checks; `options(nomem)` on counter reads; label collisions between `global_asm!` blocks; dropping `Arc` guards before re-acquiring sibling locks.

---

## Asked of others, and owed

### Still open / hardware-gated

- **kernel:** #1416 (Ubuntu-root start-up and `process churn` on the native Neoverse-V2 record).
- **kernel:** #417 — still open (`#1157` `06bd522c` was `Part of #417`, enabling the arm64 systrap spinning-sibling test on `main`).
- **orchestrator:** arm64 `/dev/kvm` and bare-metal arm64 remain unavailable (#229; see [Hardware this swath still needs](#hardware-this-swath-still-needs)).

### Closed recently

- **devex / orchestrator:** #1415 and #1244 (the native batch ran twice on the Arm CI VM class; the second run has a working `runsc`; both are records in `BENCHMARKS.md`). Not done on that class: 256-bit SVE, Neoverse-V1.
- **storage:** #1277 (`rvisor-infra-volume` `InstallSnapshot`/`snapshot_index` persistence race on `Linux (arm64)` fixed in #1292 `2da6751d`).
- **kernel / gpu / platform-x86:** #953 (arm64 #1009/#1128 and x86-64 #1153 live stub descriptor handover wired directly in `rvisor-warden` over `RVHO` by kernel #1232 `8173023e`, closing #953).
- **devex:** #1054 (CI Step 14 OOM fixed in #1071 `c92a8cae`).
- **kernel:** #960 (`cpu_snapshot` capture/restore wired in #1083).
- **control:** #976 (`arm64_host_info()` + `arm64_ami_cpu_caps_mask()` wired into `rvisor-worker` in #1053 `63671c41`).
- **gpu:** #975 (arm64 `PtracePlatform` `SIGBUS -> Exit::Signal` docs cleanup closed in #1146 `a9ad648f`).
- **platform-x86:** #706 (`fork_cost` closed via #1127 `252c8c37`); #1161 (`BackingRegistry::dup_backing_fd` closed via #1168 `8c2b0bb1`).
