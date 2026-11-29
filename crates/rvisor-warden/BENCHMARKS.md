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

## Spawn-to-Ready through `rvisor-worker`: cold boot vs clone from a manifest (`manifest_spawn`, M3 S6)

An in-process `rvisor-worker` drives real `rvisor-warden` processes (default `SeccompTrapPlatform`). The test plays the control plane. It cold-boots one `spinloop` template, takes a live `Fork` snapshot of it through `SnapshotRequest`, and then alternates per spawn between a cold boot (`SpawnSource::ColdBoot`) and a clone (`SpawnSource::Manifest`, `SpawnMode::Clone`). Each spawn is timed from writing its `SpawnBatch` to reading its `SpawnReadyEvent(Ready)`; the sandbox is then terminated and its exit acked outside the timed window. Each trial is 100 spawns per kind, 3 trials in one invocation. p99 is nearest-rank.

- **Command:** `cargo test --release -p rvisor-warden --test manifest_spawn -- --ignored --nocapture`
- **Commit:** `304b718` (the run used a worktree identical to it, which was committed straight after the run with no edits)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. The host was shared: load average was about 40–45 from sibling agents' builds, and the root volume was intermittently full.
- **Exit status:** `0`

### Raw Output

```text
spawn-to-Ready through rvisor-worker, spinloop guest, 100 spawns per kind per trial
trial 1: cold_boot p50=69.48 ms p99=133.55 ms | clone p50=59.92 ms p99=608.66 ms
trial 2: cold_boot p50=82.59 ms p99=140.36 ms | clone p50=70.61 ms p99=123.49 ms
trial 3: cold_boot p50=62.04 ms p99=377.25 ms | clone p50=54.75 ms p99=1095.83 ms
```

Three more invocations at `304b718` did not finish. The host volume hit ENOSPC, the worker's journal writes failed, and the worker closed its connection. Their completed trials agree with the run above (cold boot p50 60.6–79.5 ms, clone p50 55.6–69.9 ms) and are not counted.

### Decision

Nothing is decided. Clone p50 is 55–71 ms and cold boot p50 is 62–83 ms; the spread between trials is wider than the gap, and p99 is dominated by host load. Both paths share the same fixed cost: spawning a warden process, the worker's connect backoff, and host init. The restore step does not stand out at this size. The comparison against `runsc` restore belongs in the e2e bench in `rvisor-bench`, on a quiet host.
