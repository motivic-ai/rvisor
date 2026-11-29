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

## RVIM rootfs `pread` through `ExtentFs` (`rootfs_extentfs_seam`)

Measures the M2 rootfs read path (`rvisor_warden::rootfs::RvimExtentImageSource` under `ExtentFs`) on a 16 MiB file ingested into a `LocalDirStore`:
- `adapter read_blob_range 64 KiB`: one ExtentFs read-ahead window (16 pages) fetched straight through the adapter (`BlobStore::get_range` + copy).
- `extentfs cold`: first `pread` after a fresh mount (page-in from the store); `extentfs warm`: the same `pread` again (page cache hit); `host file`: `pread` of the same bytes from the host file (host page cache, warm).
- 16 iterations per row, a fresh `SandboxFs` with `RootSource::Image` per iteration, offsets stepping by 2 MiB. Page cache host is `StandaloneFileContentHost` over an `ExtentPool` with 512-page slabs (the warden's slab size); the warden itself uses `MmManager` as the content host, which this does not measure.

- **Command:** `cargo test --release -p rvisor-warden --test rootfs_extentfs_seam -- --ignored --nocapture bench`
- **Commit:** `bdb6756`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `test --release`
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), Linux `6.18.58.1-microsoft-standard-WSL2`, shared with other builds (spread reported)
- **Exit status:** `0` (3 trials)

### Raw Output (median, min, max in microseconds)

Table columns: `| read | extentfs cold (us) | extentfs warm (us) | host file (us) |` (header lines elided).

```text
--- trial 1
adapter read_blob_range 64 KiB (us): 5.2 (min 4.9, max 14.2)
| 4 KiB | 96.2 (min 77.7, max 180.7) | 0.6 (min 0.5, max 2.7) | 2.6 (min 1.5, max 4.8) |
| 1024 KiB | 908.5 (min 742.5, max 1147.8) | 46.6 (min 39.3, max 65.2) | 42.6 (min 39.8, max 109.2) |
--- trial 2
adapter read_blob_range 64 KiB (us): 5.9 (min 5.7, max 20.2)
| 4 KiB | 83.7 (min 65.9, max 167.1) | 0.6 (min 0.5, max 1.5) | 2.3 (min 1.2, max 4.3) |
| 1024 KiB | 922.2 (min 808.4, max 1725.7) | 59.2 (min 41.8, max 140.5) | 42.7 (min 36.5, max 48.8) |
--- trial 3
adapter read_blob_range 64 KiB (us): 6.4 (min 6.0, max 19.7)
| 4 KiB | 111.7 (min 68.8, max 360.1) | 0.6 (min 0.5, max 1.9) | 2.6 (min 1.1, max 5.7) |
| 1024 KiB | 996.0 (min 840.2, max 1505.3) | 55.8 (min 45.0, max 76.2) | 43.4 (min 38.4, max 61.0) |
```

### Findings

- Warm reads track the host page cache (1 MiB: 47-59 us vs ~43 us host; 4 KiB: 0.6 us vs 2.3-2.6 us host, since the host column pays a syscall).
- The adapter's share of a cold page-in is 5-6 us per 64 KiB window (open + fstat + pread + one copy in `LocalDirStore`). A cold 4 KiB read costs 84-112 us and a cold 1 MiB (16 windows) 0.91-1.0 ms, so over 90% of cold cost sits in the ExtentFs page-in / content-host path, not in the image adapter. That path (and its `MmManager` counterpart) is where cold-read work should go; nothing in the adapter is worth changing for it.
- Spread is wide (shared host with other builds running); the ordering above held in all 3 trials.
- Each page-in also allocates a fresh `Vec` in `BlobStore::get_range` and copies it into ExtentFs's scratch buffer; a `get_range_into(&id, off, &mut [u8])` with a default impl would drop one allocation and one copy for every store (follow-up, not worth it at this share of the cost).
- Not measured: `PagerClientBlobStore` (pager IPC + fetch-unit cache), the `MmManager` content host, arm64.
