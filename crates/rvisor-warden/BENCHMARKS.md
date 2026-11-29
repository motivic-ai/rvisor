# Benchmarks (`rvisor-warden`)

## Platform Dispatch Strategy (`platform_dispatch`)

Compares three strategies for how kernel crates hold and invoke `rvisor_kernel_core::Platform::run`:
1. Generic monomorphized `P: Platform` with associated `Space`/`Vcpu` types.
2. Object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles.
3. Closed 3-variant enum dispatch (`ptrace`, `seccomp-trap`, `kvm`).

- **Command:** `cargo bench -p rvisor-warden --bench platform_dispatch`
- **Commit:** `bcaa39b31ebbdafdc257c36da951c2dd26ac1a87`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**
- **Exit status:** `0`

### Raw Output

```text
Platform dispatch microbenchmark (100000000 iters/trial, 3 trials)
generic_monomorphized: median=0.797 ns/call (min=0.791, max=0.800)
dyn_opaque_handles:    median=1.594 ns/call (min=1.587, max=1.619, delta=+0.797 ns)
enum_dispatch:         median=0.995 ns/call (min=0.987, max=0.995, delta=+0.198 ns)
```

### Decision

Select **object-safe `&dyn Platform` with opaque `SpaceId`/`VcpuId` handles** (agreed with `platform-arm64` and `platform-x86` in Issue #2 / #20 / PR #46):
- Costs **`+0.797 ns/call`** over monomorphized generics (tight spread: `1.587–1.619 ns` vs `0.791–0.800 ns`), negligible compared to guest trap/syscall latencies (`us`-scale).
- Respects Rule H1 (a closed enum in `rvisor-kernel-core` cannot hold backend types defined in `rvisor-kernel-platform`), avoids `<P: Platform>` monomorphization bloat across all kernel crates, lets `rvisor-warden` choose backends at runtime, and cleanly decouples `ptrace` tracer-thread affinity from `Vcpu: Send`.

---

## 3-Column Cold-Start & Live 16 MiB Guest Snapshot / Lazy Pager Restore (`snapshot_runsc_bench`)

Head-to-head comparison of the exact same static x86-64 guest ELF64 binary across native Linux, gVisor `runsc`, and live `rvisor-warden` (`PtracePlatform` and `KvmPlatform`), plus live 16 MiB guest STW `Full`/`Delta` snapshots and lazy / `BlobProfile`-preloaded / `Clone` restores over `PagerClientBlobStore` (`rvisor-ring` shared-memory IPC).

- **Command:** `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1`
- **Commit:** `7896fd3` (measured with zero code diff; before/after `WarmPageCache` batching comparison measured at `0097767` vs `7896fd3` on the same machine in back-to-back invocations)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Comparator:** gVisor `runsc version release-20261123.2` (`--platform=systrap --rootless --ignore-cgroups --network=none do -quiet`)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**, nested `/dev/kvm` enabled
- **Exit status:** `0` (`1 passed; 0 failed`)

### Raw Output (Commit `7896fd3`, 3 Trials)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.59 ms (1.58..1.70) | 35.38 ms (34.66..35.56) | 183.92 ms (183.39..184.02) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 179.49 ms (178.95..185.54) | 24.73 ms (24.32..25.62) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 269.24 ms (264.82..292.33) | 0.97 ms (0.76..1.02) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 301.55 ms (293.59..315.50) | 11.02 ms (10.35..18.56) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 1.62 ms (1.59..1.78) | 0.84 ms (0.67..1.03) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 2.73 ms (2.64..2.83) | 2.27 ms (1.71..2.28) |
| Lazy restore via PagerClient (time to RESUMED) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 5.05 ms (4.20..5.63) | 3.02 ms (2.88..3.91) |
| Lazy restore via PagerClient (full 16 MiB verify) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 505.57 ms (500.26..521.14) | 120.63 ms (117.29..122.84) |
| Warm BlobProfile restore (preload step) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 11.79 ms (11.06..12.69) | 6.11 ms (5.07..6.27) |
| Warm BlobProfile restore (time to RESUMED) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 12.26 ms (11.59..13.12) | 6.42 ms (5.39..6.58) |
| Warm BlobProfile restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 472.90 ms (468.23..494.14) | 90.34 ms (89.57..91.53) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 5.23 ms (4.49..5.28) | 3.19 ms (2.24..3.41) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (unprivileged: runsc create/checkpoint rejects --rootless) | 475.42 ms (470.82..484.47) | 93.03 ms (92.23..94.99) |

ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=65536 B delta_idx=1718 B delta_dirty_pages=16 delta_clean_reused=4082 cold_pages_faulted=4097 cold_blob_reads=66 cold_pager_resolves=67 cold_local_span_hits=1 warm_cache_hits=4097 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4097 cold_blob_reads=66 cold_pager_resolves=67 cold_local_span_hits=1 warm_cache_hits=4097 warm_blob_reads=0
```

### Benchmark-Driven Decisions & Findings

1. **`ExtentPool::with_min_slab_pages(512)` (2 MiB slabs) in `rvisor-warden`:** Without slab pooling, 4 MiB+ demand-zero guests allocated one `memfd` per 4 KiB page and immediately failed with `EMFILE` (`errno 24`) under `ulimit -n = 1024` (and would exceed Linux KVM's memslot limit). 2 MiB slabs reduce a 16 MiB guest from 4,096 `memfd` FDs to 8 FDs with `live_frames_after_teardown == 0`.
2. **Contiguous `WarmPageCache` batching (`0097767` -> `7896fd3`):** Initial measurement at `0097767` showed single-page `WarmPageCache` hits (`alloc_extent(1)`) regressing against 64-page cold fetch-unit batches (`Ptrace` `772.39 ms` vs `507.73 ms`; `KVM` `104.30 ms` vs `115.81 ms`). Coalescing consecutive warm-cached pages up to `fetch_unit_pages` (64 pages = 256 KiB) cut warm 16 MiB restore verify time to **`472.90 ms`** on `Ptrace` (**`1.63x` speedup**) and **`90.34 ms`** on `KVM` (**`1.34x` faster than cold lazy `120.63 ms`**, with **`4,097` warm cache hits and `0` cold demand reads**).
3. **Live KVM snapshot/restore latency:** Sub-millisecond STW pause (`0.97 ms` Full, `0.84 ms` Delta), `11.02 ms` total 16 MiB Full snapshot, `2.27 ms` total 64 KiB Delta snapshot (`4,082` clean pages reused), `3.02 ms` lazy restore to guest `RESUMED`, `3.19 ms` live `Clone` to `RESUMED`, and `24.73 ms` in-process KVM cold start vs `35.38 ms` `runsc` (`systrap`).
4. **Not verified on this host:** Root-privileged `runsc checkpoint` / `runsc restore` (blocked unprivileged because `runsc release-20261123.2` rejects `--rootless` with `create`), bare-metal non-nested KVM (WSL2 KVM is nested), and bare-metal `arm64`.

---

## Guest `clock_gettime(CLOCK_MONOTONIC)` through the vDSO (`vdso_clock`)

Guest-side cost per call of a static musl arm64 guest (`fixtures/vdso_clock.rs`) reading `CLOCK_MONOTONIC`: natively on the container kernel vs under in-process `rvisor-warden` (`RunningSandbox::launch_native`, default arm64 backend `PtracePlatform` at this commit), each through musl's `clock_gettime` (which resolves `__kernel_clock_gettime@LINUX_2.6.39` from `AT_SYSINFO_EHDR`) and as a raw `svc #0`. Timing is the guest's own (`clock_gettime` around the loop), so it is what guest code pays.

- **Command:** `cargo bench -p rvisor-warden --bench vdso_clock` (run twice back to back; each invocation runs 5 interleaved trials)
- **Commit:** `5c20421`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (optimised); fixture built by the bench's loader (`rustc -O`, `aarch64-unknown-linux-musl`, `+crt-static`)
- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB) running Docker Desktop `rvisor-dev:arm64`: `Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB RAM, `CNTFRQ_EL0 = 24 MHz`, default Docker seccomp. Shared VM: another agent's `cargo test` container was running during both invocations.
- **Exit status:** `0` both invocations
- **Not measured:** gVisor `runsc` column (no `runsc` in this VM; arm64 hardware request tracked on issue #14 / #229); `SeccompTrapPlatform` as the warden backend (not the arm64 default at this commit, see PR #269).

### Raw Output

```text
##### invocation 1
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 warden
trial 1: native Linux, musl vDSO             22.97 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall          237.85 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden, musl vDSO            26.34 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden, raw syscall      110940.91 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO             23.04 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall          236.55 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden, musl vDSO            26.47 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden, raw syscall      112026.43 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO             23.03 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall          237.97 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden, musl vDSO            26.48 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden, raw syscall      115371.28 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO             24.36 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall          241.72 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden, musl vDSO            27.31 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden, raw syscall      117676.24 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO             23.07 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall          237.33 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden, musl vDSO            26.51 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden, raw syscall      113642.65 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 23.04 | 22.97 | 24.36 |
| native Linux, raw syscall | 237.85 | 236.55 | 241.72 |
| rvisor-warden, musl vDSO | 26.48 | 26.34 | 27.31 |
| rvisor-warden, raw syscall | 113642.65 | 110940.91 | 117676.24 |
##### invocation 2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 warden
trial 1: native Linux, musl vDSO             22.99 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall          238.12 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden, musl vDSO            26.39 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden, raw syscall      110399.17 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO             23.08 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall          235.50 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden, musl vDSO            26.49 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden, raw syscall      110445.82 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO             23.21 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall          236.68 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden, musl vDSO            26.84 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden, raw syscall      111909.48 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO             22.95 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall          236.68 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden, musl vDSO            26.52 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden, raw syscall      108104.31 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO             24.83 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall          254.88 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden, musl vDSO            26.76 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden, raw syscall       99463.80 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 23.08 | 22.95 | 24.83 |
| native Linux, raw syscall | 236.68 | 235.50 | 254.88 |
| rvisor-warden, musl vDSO | 26.52 | 26.39 | 26.84 |
| rvisor-warden, raw syscall | 110399.17 | 99463.80 | 111909.48 |
```

### Findings

- Under the warden a musl `clock_gettime(CLOCK_MONOTONIC)` costs **26.48 / 26.52 ns** (medians of the two invocations; all 10 trials 26.34–27.31 ns), against **23.04 / 23.08 ns** for the host kernel's own vDSO on the same machine (+3.4 ns, in line with the +3.6 ns that `rvisor-kernel-platform/BENCHMARKS_VDSO.md` measured for the same vDSO outside the warden), and **~110 µs** when the same read traps through `PtracePlatform` (medians 113,642.65 / 110,399.17 ns; spread 99.5–117.7 µs): about **4,200x** less per call. The spread on each vDSO row is far smaller than the gap between rows.
- Run-loop syscall exits stay at **3** (musl start-up and exit) whatever the vDSO call count; the raw-syscall rows add exactly one exit per call. `tests/vdso_arm64.rs` asserts the same thing (0 extra exits for 10,000 calls).
- Decision: guests get the vDSO by default on Linux arm64 (`rvisor-warden/src/vdso.rs`).

## x86-64 Guest `clock_gettime(CLOCK_MONOTONIC)`: vDSO vs Trap on Every Backend, vs `runsc` (`vdso_clock`)

This uses the same bench and fixture as the arm64 section above, extended on x86-64 with one row pair per native backend (`SeccompTrapPlatform`, `PtracePlatform`, `KvmPlatform`) and a `runsc --rootless --network=none --platform=systrap do` row pair on the same binary. All rows come from one invocation.

- **Command:** `cargo bench -p rvisor-warden --bench vdso_clock`, run 5 times back to back (each invocation: 5 interleaved trials per row; vDSO rows 2,000,000 calls, raw-syscall rows 200,000 native / 20,000 sandboxed)
- **Commit:** `e199955f637ec38837bbd27731e30364d9157e1a`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release`)
- **Machine:** AMD Ryzen 9 9950X3D (Zen 5, 16 cores / 32 threads, `x86_64`), Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. KVM is nested under Hyper-V, so KVM trap numbers are not bare-metal. The host was shared (load average 13–17 on 32 threads during the runs).
- **`runsc`:** `release-20261123.2`, `--platform=systrap`, rootless
- **Exit status:** `0` for all 5 invocations

### Summary (median of the 5 per-invocation medians; range of those medians)

| Case | ns/call | Range |
|---|---:|---:|
| native Linux, musl vDSO | 17.71 | 17.16–18.98 |
| native Linux, raw syscall | 149.85 | 148.13–156.35 |
| rvisor-warden `SeccompTrap`, musl vDSO | 21.27 | 20.60–21.35 |
| rvisor-warden `SeccompTrap`, raw syscall | 2,074.83 | 1,876.58–2,423.87 |
| rvisor-warden `Ptrace`, musl vDSO | 21.15 | 20.46–21.83 |
| rvisor-warden `Ptrace`, raw syscall | 25,584.89 | 23,200.24–27,299.06 |
| rvisor-warden `Kvm`, musl vDSO | 21.27 | 20.54–21.84 |
| rvisor-warden `Kvm`, raw syscall | 9,503.75 | 8,829.68–10,295.87 |
| `runsc` systrap, musl vDSO | 509.55 | 508.84–509.77 |
| `runsc` systrap, raw syscall | 3,149.25 | 2,778.93–3,696.30 |

### Raw Output

```text
=== invocation 1
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     17.62 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  149.00 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            20.95 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2725.09 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             21.83 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        26850.01 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                22.42 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall           11147.39 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   507.68 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                2968.81 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     17.61 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  151.15 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            21.18 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        1875.19 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.17 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        25736.83 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                21.10 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall           10295.87 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   509.23 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                3162.56 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     17.71 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  151.44 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            21.35 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        1930.77 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             21.14 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        27373.37 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                21.18 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall            8139.65 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   509.26 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                3112.97 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     18.02 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  156.12 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            22.13 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        2707.24 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             22.22 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        27299.06 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.84 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall           12525.78 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   510.66 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                4887.88 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     18.54 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  155.84 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.78 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        2423.87 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             22.23 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        28530.21 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                22.04 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9452.58 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   509.23 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                3149.25 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.71 | 17.61 | 18.54 |
| native Linux, raw syscall | 151.44 | 149.00 | 156.12 |
| rvisor-warden systrap, musl vDSO | 21.35 | 20.95 | 22.13 |
| rvisor-warden systrap, raw syscall | 2423.87 | 1875.19 | 2725.09 |
| rvisor-warden ptrace, musl vDSO | 21.83 | 21.14 | 22.23 |
| rvisor-warden ptrace, raw syscall | 27299.06 | 25736.83 | 28530.21 |
| rvisor-warden kvm, musl vDSO | 21.84 | 21.10 | 22.42 |
| rvisor-warden kvm, raw syscall | 10295.87 | 8139.65 | 12525.78 |
| runsc systrap, musl vDSO | 509.23 | 507.68 | 510.66 |
| runsc systrap, raw syscall | 3149.25 | 2968.81 | 4887.88 |
=== invocation 2
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     21.64 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  167.41 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            23.03 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2689.30 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             22.85 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        25557.30 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                21.09 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            9080.67 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   514.39 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                5083.23 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     19.47 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  164.08 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            21.96 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        2491.25 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.80 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        27820.89 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                22.90 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall           10470.86 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   510.18 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                3588.73 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     18.98 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  156.35 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            21.35 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        1866.49 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             21.34 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        24020.69 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                22.14 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall           10559.77 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   509.06 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                2874.75 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     17.66 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  150.83 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            20.59 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1928.00 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             21.13 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        23782.12 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.11 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            9173.90 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   509.66 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                2803.58 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     17.35 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  145.82 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            20.95 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        1852.79 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             20.70 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        25995.00 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                21.27 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9505.24 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   508.90 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                2886.02 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 18.98 | 17.35 | 21.64 |
| native Linux, raw syscall | 156.35 | 145.82 | 167.41 |
| rvisor-warden systrap, musl vDSO | 21.35 | 20.59 | 23.03 |
| rvisor-warden systrap, raw syscall | 1928.00 | 1852.79 | 2689.30 |
| rvisor-warden ptrace, musl vDSO | 21.34 | 20.70 | 22.85 |
| rvisor-warden ptrace, raw syscall | 25557.30 | 23782.12 | 27820.89 |
| rvisor-warden kvm, musl vDSO | 21.27 | 21.09 | 22.90 |
| rvisor-warden kvm, raw syscall | 9505.24 | 9080.67 | 10559.77 |
| runsc systrap, musl vDSO | 509.66 | 508.90 | 514.39 |
| runsc systrap, raw syscall | 2886.02 | 2803.58 | 5083.23 |
=== invocation 3
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     17.56 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  148.93 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            21.05 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2204.77 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             21.07 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        27136.05 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                21.70 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            9763.33 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   509.21 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                3227.92 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     18.12 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  151.50 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            22.29 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        1891.13 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.62 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        26532.19 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                20.93 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall            9503.75 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   509.55 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                3171.29 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     17.66 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  149.46 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            21.27 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        2481.84 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             21.15 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        24501.08 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                22.09 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall           11905.86 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   509.79 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                2876.99 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     17.97 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  147.81 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            21.35 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1914.59 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             21.83 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        26504.95 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.22 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            9227.89 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   509.65 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                3384.81 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     17.76 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  148.35 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.26 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        2315.84 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             21.00 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        26384.14 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                21.25 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9246.18 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   507.52 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                3125.46 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.76 | 17.56 | 18.12 |
| native Linux, raw syscall | 148.93 | 147.81 | 151.50 |
| rvisor-warden systrap, musl vDSO | 21.27 | 21.05 | 22.29 |
| rvisor-warden systrap, raw syscall | 2204.77 | 1891.13 | 2481.84 |
| rvisor-warden ptrace, musl vDSO | 21.15 | 21.00 | 21.83 |
| rvisor-warden ptrace, raw syscall | 26504.95 | 24501.08 | 27136.05 |
| rvisor-warden kvm, musl vDSO | 21.25 | 20.93 | 22.09 |
| rvisor-warden kvm, raw syscall | 9503.75 | 9227.89 | 11905.86 |
| runsc systrap, musl vDSO | 509.55 | 507.52 | 509.79 |
| runsc systrap, raw syscall | 3171.29 | 2876.99 | 3384.81 |
=== invocation 4
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     18.51 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  183.50 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            23.24 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2735.08 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             22.61 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        29951.80 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                21.74 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            9225.85 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   508.92 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                2778.93 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     17.43 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  148.13 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            20.60 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        1854.57 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             20.84 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        23270.58 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                20.72 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall            8963.00 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   508.27 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                2730.54 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     16.68 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  141.31 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            20.17 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        1770.13 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             20.13 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        21353.10 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                19.76 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall            8829.68 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   508.78 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                2568.92 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     16.56 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  148.08 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            19.87 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1876.58 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             19.84 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        21737.44 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                19.91 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            8725.52 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   508.84 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                2838.17 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     17.16 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  148.38 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.37 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        2133.40 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             20.46 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        23200.24 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                20.54 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            8809.87 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   509.22 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                2884.07 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.16 | 16.56 | 18.51 |
| native Linux, raw syscall | 148.13 | 141.31 | 183.50 |
| rvisor-warden systrap, musl vDSO | 20.60 | 19.87 | 23.24 |
| rvisor-warden systrap, raw syscall | 1876.58 | 1770.13 | 2735.08 |
| rvisor-warden ptrace, musl vDSO | 20.46 | 19.84 | 22.61 |
| rvisor-warden ptrace, raw syscall | 23200.24 | 21353.10 | 29951.80 |
| rvisor-warden kvm, musl vDSO | 20.54 | 19.76 | 21.74 |
| rvisor-warden kvm, raw syscall | 8829.68 | 8725.52 | 9225.85 |
| runsc systrap, musl vDSO | 508.84 | 508.27 | 509.22 |
| runsc systrap, raw syscall | 2778.93 | 2568.92 | 2884.07 |
=== invocation 5
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     17.12 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  145.32 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden systrap, musl vDSO            20.50 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden systrap, raw syscall        2074.83 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden ptrace, musl vDSO             20.55 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden ptrace, raw syscall        23127.25 ns/call  (run-loop syscall exits: 20004)
trial 1: rvisor-warden kvm, musl vDSO                20.65 ns/call  (run-loop syscall exits: 4)
trial 1: rvisor-warden kvm, raw syscall            8788.90 ns/call  (run-loop syscall exits: 20004)
trial 1: runsc systrap, musl vDSO                   509.77 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                3414.54 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     17.63 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  149.46 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden systrap, musl vDSO            20.90 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden systrap, raw syscall        2016.51 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden ptrace, musl vDSO             21.14 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden ptrace, raw syscall        27975.27 ns/call  (run-loop syscall exits: 20004)
trial 2: rvisor-warden kvm, musl vDSO                21.05 ns/call  (run-loop syscall exits: 4)
trial 2: rvisor-warden kvm, raw syscall            9232.64 ns/call  (run-loop syscall exits: 20004)
trial 2: runsc systrap, musl vDSO                   510.83 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                9769.38 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     19.75 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  190.48 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden systrap, musl vDSO            23.73 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden systrap, raw syscall        3203.03 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden ptrace, musl vDSO             22.93 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden ptrace, raw syscall        26007.59 ns/call  (run-loop syscall exits: 20004)
trial 3: rvisor-warden kvm, musl vDSO                21.29 ns/call  (run-loop syscall exits: 4)
trial 3: rvisor-warden kvm, raw syscall           11386.00 ns/call  (run-loop syscall exits: 20004)
trial 3: runsc systrap, musl vDSO                   508.80 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                3036.19 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     17.65 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  149.85 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden systrap, musl vDSO            20.99 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden systrap, raw syscall        1914.68 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden ptrace, musl vDSO             21.05 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden ptrace, raw syscall        24753.07 ns/call  (run-loop syscall exits: 20004)
trial 4: rvisor-warden kvm, musl vDSO                21.51 ns/call  (run-loop syscall exits: 4)
trial 4: rvisor-warden kvm, raw syscall            9102.18 ns/call  (run-loop syscall exits: 20004)
trial 4: runsc systrap, musl vDSO                   512.75 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                7998.51 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     18.70 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  170.31 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden systrap, musl vDSO            21.84 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden systrap, raw syscall        3099.98 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden ptrace, musl vDSO             21.59 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden ptrace, raw syscall        25584.89 ns/call  (run-loop syscall exits: 20004)
trial 5: rvisor-warden kvm, musl vDSO                21.31 ns/call  (run-loop syscall exits: 4)
trial 5: rvisor-warden kvm, raw syscall            9684.98 ns/call  (run-loop syscall exits: 20004)
trial 5: runsc systrap, musl vDSO                   509.57 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                3696.30 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 17.65 | 17.12 | 19.75 |
| native Linux, raw syscall | 149.85 | 145.32 | 190.48 |
| rvisor-warden systrap, musl vDSO | 20.99 | 20.50 | 23.73 |
| rvisor-warden systrap, raw syscall | 2074.83 | 1914.68 | 3203.03 |
| rvisor-warden ptrace, musl vDSO | 21.14 | 20.55 | 22.93 |
| rvisor-warden ptrace, raw syscall | 25584.89 | 23127.25 | 27975.27 |
| rvisor-warden kvm, musl vDSO | 21.29 | 20.65 | 21.51 |
| rvisor-warden kvm, raw syscall | 9232.64 | 8788.90 | 11386.00 |
| runsc systrap, musl vDSO | 509.77 | 508.80 | 512.75 |
| runsc systrap, raw syscall | 3696.30 | 3036.19 | 9769.38 |
```

### Findings

- The x86-64 guest vDSO is on by default on all three backends. `clock_gettime` costs 21.2–21.3 ns per call under rvisor, about 3.5 ns more than native (17.7 ns), with spreads well under 1 ns. That is about 98× (`SeccompTrap`), 450× (`Kvm`) and 1,200× (`Ptrace`) less than a trapped call on the same backend, and about 24× less than `runsc --platform=systrap` on this host (509.6 ns).
- Every sandboxed vDSO trial made 4 run-loop syscall exits in total (musl startup, the result `write`, and `exit_group`) for 2,000,000 `clock_gettime` calls. This matches `tests/vdso_x86_64.rs`, which asserts that 100,000 calls add no exits on each backend.
- Why `runsc`'s own vDSO costs about 0.5 µs per call here was not investigated (it may fall back to a slower clock source on this WSL2/Hyper-V machine). This is not a claim about `runsc` in general.
