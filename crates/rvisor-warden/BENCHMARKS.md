# Benchmarks (`rvisor-warden`)

## Sandbox VFS Start-Up Cost (`vfs_startup`)

Measures creating and tearing down a fresh sandbox VFS (`SandboxFs::build` with standard mounts `/`, `/dev`, `/dev/pts`, `/dev/shm`, `/proc`, `/sys`, `/sys/fs/cgroup`, `/tmp`, `/run/rvisor`, plus console FDs 0/1/2) on real `LinuxHost` (`mmap` + `madvise(MADV_NOHUGEPAGE)` + `alloc_region_zero_filled() == true`), comparing:
- **BEFORE (`15a0f1fe`):** One `Host::alloc_region` per table header and per column (200 regions/sandbox), `alloc_draft` zero-writes every column even on never-used slots of fresh zero-filled chunks, and `ChainedHashTable::new` eagerly writes `AtomicHandle::invalid()` across all bucket pages.
- **AFTER (`98e087ba`):**
  1. `Table::allocate_chunk` packs the header chunk and all currently registered column chunks into **one** page-aligned `Host::alloc_region` slab (`ChunkBacking::Shared`), preserving 4 KiB per-column page isolation, CoW granularity, and the `RVTB0001` snapshot format (`query_region_dirty_pages` passes each column's `page_offset` to `Host::dirty_pages`).
  2. `Table::alloc_draft` skips redundant zero-writes on never-used (`cur_even == 0`) slots of fresh zero-filled direct chunks for zero-fill-certified columns (`abort_draft_slot` re-zeros on draft abort).
  3. `ChainedHashTable::new` and `AtomicCellMap::alloc_block` skip eager zero-writes when `Host::alloc_region_zero_filled()` is `true`.

- **Command:** `cargo bench -p rvisor-warden --bench vfs_startup` (`[[bench]] harness = false`, `bench` profile), compiled at `15a0f1fe` (BEFORE) and `98e087ba` (AFTER) and executed in 3 interleaved back-to-back pairs (`BEFORE 1`, `AFTER 1`, `BEFORE 2`, `AFTER 2`, `BEFORE 3`, `AFTER 3`) in one session.
- **Commits:** BEFORE `15a0f1fe`, AFTER `98e087ba`.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations).
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**.
- **Host load:** 1-minute load average `15.97` at start, `17.73` at end (32 hardware threads).
- **Exit status:** `0` across all 6 runs (`leaked=0` in every run).
- **Not verified here:** Bare-metal Linux and native `arm64` timings (WSL2 virtualizes `mmap`/`munmap` and page faults).

### Headline A/B Summary (3 interleaved runs × 5 rounds × 20 live sandboxes)

| Metric | BEFORE (`15a0f1fe`) — 3-run medians (all-rounds min..max) | AFTER (`98e087ba`) — 3-run medians (all-rounds min..max) | Delta |
|---|---|---|---|
| `Host::alloc_region` calls / sandbox | `200` (exact, `leaked=0`) | `43` (exact, `leaked=0`) | **4.65× fewer** (`-78.5%`) |
| `SandboxFs::build` (us/sandbox) | `1515.7` / `1653.3` / `1647.8` (`1457.1..1775.8`) | `959.9` / `1042.0` / `973.5` (`800.0..1276.6`) | **1.58×–1.69× faster** (`-556` to `-674 us`, zero overlap) |
| `SandboxFs::drop` (us/sandbox) | `1193.6` / `1236.9` / `1507.9` (`931.6..1925.6`) | `542.4` / `642.1` / `554.2` (`390.5..731.2`) | **1.93×–2.72× faster** (`-595` to `-954 us`, zero overlap) |
| `build + drop` (us/sandbox) | `2709.3` / `2939.0` / `3211.5` (`2447.5..3536.0`) | `1510.7` / `1741.1` / `1552.0` (`1291.0..1845.1`) | **1.69×–2.07× faster** (`-1.20` to `-1.66 ms`, zero overlap) |
| `smaps_rollup` `Pss` (KiB/sandbox) | `900.0` / `900.0` / `900.0` | `744.1` / `744.0` / `744.0` | **-156 KiB/sandbox (-17.3%)** |
| `smaps_rollup` `Pss_Anon` / `RssAnon` | `900.0` / `900.0` / `900.0` | `744.0` / `744.0` / `744.0` | **-156 KiB/sandbox (-17.3%)** |
| Allocated virtual bytes / sandbox | `1532 KiB` (`1.50 MiB`) | `1532 KiB` (`1.50 MiB`) | unchanged |

### Raw Output (3 interleaved BEFORE / AFTER runs)

```text
================ BEFORE (15a0f1fe) RUN 1 ================
## Part 1: Full SandboxFs::build + drop (20 live sandboxes/round, 5 rounds)
| metric | median | min..max |
|---|---|---|
| build time (us/sandbox) | 1515.7 | 1463.3..1700.1 |
| drop time (us/sandbox) | 1193.6 | 931.6..1331.9 |
| build + drop (us/sandbox) | 2709.3 | 2447.5..3032.0 |
| Host::alloc_region calls / sandbox | 200 | exact (leaked=0) |
| allocated virtual bytes / sandbox | 1532 KiB (1.50 MiB) | exact |
| smaps_rollup Pss (KiB/sandbox) | 900.0 | 900.0..1347.2 |
| smaps_rollup Pss_Anon (KiB/sandbox) | 900.0 | 900.0..1347.2 |
| status RssAnon (KiB/sandbox) | 900.0 | 900.0..1347.2 |

## Part 2: Per-component Host::alloc_region breakdown (1 sandbox)
| step | alloc_region calls | virtual KiB |
|---|---|---|
| TaskTables::new + stdin wait queue | 6 | 60 |
| Vfs::with_content_host (core tables + IPC) | 1 | 4 |
| / (TmpFs root + mount_root + fs_ctx + 6 mountpoints) | 29 | 236 |
| /dev (DevFs + shm dir + mount_at) | 20 | 132 |
| /dev/pts (DevPtsFs + mount_at) | 20 | 132 |
| /dev/shm (mount_tmpfs) | 20 | 160 |
| /proc (mount_procfs + sys/net dirs) | 20 | 132 |
| /sys (mount_sysfs) | 20 | 132 |
| /sys/fs/cgroup (mount_cgroupfs) | 20 | 132 |
| /tmp (mount_tmpfs) | 20 | 160 |
| /run/rvisor (GuestFs + mount_at) | 20 | 132 |
| console FDs 0/1/2 (create_anon_fd x3) | 4 | 120 |
| **TOTAL** | **200** | **1532** |

================ AFTER (98e087ba) RUN 1 ================
## Part 1: Full SandboxFs::build + drop (20 live sandboxes/round, 5 rounds)
| metric | median | min..max |
|---|---|---|
| build time (us/sandbox) | 959.9 | 800.0..1180.0 |
| drop time (us/sandbox) | 542.4 | 390.5..665.1 |
| build + drop (us/sandbox) | 1510.7 | 1291.0..1845.1 |
| Host::alloc_region calls / sandbox | 43 | exact (leaked=0) |
| allocated virtual bytes / sandbox | 1532 KiB (1.50 MiB) | exact |
| smaps_rollup Pss (KiB/sandbox) | 744.1 | 744.0..1185.2 |
| smaps_rollup Pss_Anon (KiB/sandbox) | 744.0 | 744.0..1185.2 |
| status RssAnon (KiB/sandbox) | 744.0 | 744.0..1185.2 |

## Part 2: Per-component Host::alloc_region breakdown (1 sandbox)
| step | alloc_region calls | virtual KiB |
|---|---|---|
| TaskTables::new + stdin wait queue | 2 | 60 |
| Vfs::with_content_host (core tables + IPC) | 1 | 4 |
| / (TmpFs root + mount_root + fs_ctx + 6 mountpoints) | 6 | 236 |
| /dev (DevFs + shm dir + mount_at) | 4 | 132 |
| /dev/pts (DevPtsFs + mount_at) | 4 | 132 |
| /dev/shm (mount_tmpfs) | 4 | 160 |
| /proc (mount_procfs + sys/net dirs) | 4 | 132 |
| /sys (mount_sysfs) | 4 | 132 |
| /sys/fs/cgroup (mount_cgroupfs) | 4 | 132 |
| /tmp (mount_tmpfs) | 4 | 160 |
| /run/rvisor (GuestFs + mount_at) | 4 | 132 |
| console FDs 0/1/2 (create_anon_fd x3) | 2 | 120 |
| **TOTAL** | **43** | **1532** |

================ BEFORE (15a0f1fe) RUN 2 ================
| build time (us/sandbox) | 1653.3 | 1457.5..1775.8 |
| drop time (us/sandbox) | 1236.9 | 1225.9..1317.3 |
| build + drop (us/sandbox) | 2939.0 | 2694.5..3073.9 |
| Host::alloc_region calls / sandbox | 200 | exact (leaked=0) |
| smaps_rollup Pss (KiB/sandbox) | 900.0 | 899.9..1347.3 |
| smaps_rollup Pss_Anon / RssAnon | 900.0 | 900.0..1347.2 |

================ AFTER (98e087ba) RUN 2 ================
| build time (us/sandbox) | 1042.0 | 1015.5..1276.6 |
| drop time (us/sandbox) | 642.1 | 563.6..731.2 |
| build + drop (us/sandbox) | 1741.1 | 1591.9..1840.1 |
| Host::alloc_region calls / sandbox | 43 | exact (leaked=0) |
| smaps_rollup Pss (KiB/sandbox) | 744.0 | 744.0..1185.2 |
| smaps_rollup Pss_Anon / RssAnon | 744.0 | 744.0..1185.2 |

================ BEFORE (15a0f1fe) RUN 3 ================
| build time (us/sandbox) | 1647.8 | 1457.1..1769.9 |
| drop time (us/sandbox) | 1507.9 | 973.0..1925.6 |
| build + drop (us/sandbox) | 3211.5 | 2620.8..3536.0 |
| Host::alloc_region calls / sandbox | 200 | exact (leaked=0) |
| smaps_rollup Pss (KiB/sandbox) | 900.0 | 900.0..1347.2 |
| smaps_rollup Pss_Anon / RssAnon | 900.0 | 900.0..1347.2 |

================ AFTER (98e087ba) RUN 3 ================
| build time (us/sandbox) | 973.5 | 833.9..1074.0 |
| drop time (us/sandbox) | 554.2 | 480.4..624.5 |
| build + drop (us/sandbox) | 1552.0 | 1356.7..1698.5 |
| Host::alloc_region calls / sandbox | 43 | exact (leaked=0) |
| smaps_rollup Pss (KiB/sandbox) | 744.0 | 743.9..1185.3 |
| smaps_rollup Pss_Anon / RssAnon | 744.0 | 744.0..1185.2 |
```

### Decision

**Adopted (settled for region count, start-up/teardown latency, and resident memory):**
- Packing a `Table`'s chunk headers + columns into one page-aligned `Host::alloc_region` slab (`ChunkBacking::Shared`), skipping redundant zero-writes on never-used slots of fresh zero-filled direct chunks, and skipping eager bucket zero-writes in `ChainedHashTable`/`AtomicCellMap` on zero-filled hosts cuts per-sandbox `Host::alloc_region` calls by **4.65×** (`200 -> 43`), `SandboxFs::build` latency by **~0.6 ms** (`1.52–1.65 ms -> 0.96–1.04 ms`), `SandboxFs::drop` latency by **~0.6–0.95 ms** (`1.19–1.51 ms -> 0.54–0.64 ms`), and steady-state `Pss`/`RssAnon` by **156 KiB/sandbox** (`900 -> 744 KiB`) with **zero overlap** across all 15 rounds of 3 interleaved runs and **zero change** to the `RVTB0001` snapshot format.

---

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

Head-to-head comparison of the exact same static x86-64 guest ELF64 binaries across native Linux, gVisor `runsc`, and live `rvisor-warden` (`PtracePlatform` and `KvmPlatform`), including:
- 4 MiB cold start-up across native Linux, `runsc --platform=systrap --rootless do`, and `rvisor-warden` (`Ptrace` CLI/in-process and `KVM` in-process).
- Real unprivileged 16 MiB `runsc` OCI `checkpoint` / `restore` (`--background=true --detach`, `--background=false --detach`, and foreground exit-0 verification) inside a single Linux user+mount namespace (`unshare -Urm`) running the **exact same 16 MiB guest ELF64 binary** as `rvisor-warden`.
- Live 16 MiB `rvisor-warden` STW `Full` / `Delta` (64 KiB dirty) snapshots and cold lazy / `BlobProfile`-preloaded / `RestoreMode::Clone` restores over `PagerClientBlobStore` (`rvisor-ring` shared-memory IPC).

- **Command:** `cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1`, run 3 times back to back (`timeout 1800` around each)
- **Commit:** `12bd780` (all 3 runs, zero code diff)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Comparator:** gVisor `runsc version release-20261123.2`, `--platform=systrap --ignore-cgroups --network=none` (`--rootless do -quiet` for cold start; OCI `create`/`start`/`checkpoint`/`restore` inside one unprivileged `unshare -Urm` session for 16 MiB checkpoint/restore). `runsc --platform=kvm` was not measured.
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**, nested `/dev/kvm` enabled
- **Host load:** shared with other builds; 1-minute load average 34.0 to 42.5 on 32 hardware threads during the runs (oversubscribed). Expect wide spreads.
- **Exit status:** `0` for each of the 3 runs (`1 passed; 0 failed; 1 filtered out`); `ps` afterwards showed no `runsc` process referring to the benchmark's temp root dirs.

Measurement notes:
- Every `runsc` command in the checkpoint/restore session runs as `timeout -k 2 <t> runsc ...` from the session shell, so the `runsc` cells include one extra `timeout(1)` exec. The rvisor cells are measured in-process and do not.
- `rvisor-warden --run` now defaults to `SeccompTrapPlatform` on x86-64 (#217); the bench pins `RVISOR_PLATFORM=ptrace` so the subprocess cell stays in the `rvisor (Ptrace)` column.

### Raw Output (Commit `12bd780`, Run 1 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 2.71 ms (2.58..3.14) | 73.52 ms (73.15..136.51) | 115.82 ms (99.21..155.22) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 82.21 ms (80.17..276.04) | 63.11 ms (44.39..65.51) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 92.12 ms (85.11..103.74) | 1.87 ms (1.85..2.04) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 41.23 ms (36.86..447.17) | 133.35 ms (129.11..161.49) | 46.85 ms (32.20..60.86) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 2.29 ms (1.62..3.34) | 1.21 ms (1.21..1.28) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 6.00 ms (4.08..11.44) | 3.70 ms (3.08..6.16) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 131.65 ms (65.46..324.80) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 93.78 ms (61.45..300.68) | 13.64 ms (8.79..28.33) | 10.14 ms (6.24..14.54) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 96.94 ms (65.55..303.07) | 346.39 ms (327.76..1225.63) | 395.23 ms (273.57..482.73) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 70.91 ms (58.09..1075.60) | 28.10 ms (19.16..32.53) | 18.43 ms (14.05..19.14) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 68.37 ms (57.71..314.62) | 36.38 ms (20.01..36.82) | 18.97 ms (14.58..19.14) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 71.56 ms (59.76..318.84) | 327.93 ms (251.32..630.39) | 189.62 ms (166.64..215.76) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 31.37 ms (16.78..159.94) | 9.68 ms (5.84..16.58) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 265.17 ms (239.21..481.56) | 207.49 ms (147.57..218.14) |

runsc_details:  ckpt_total=16840505 B (checkpoint.img=46541 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=165.55 ms (74.58..1701.10)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Raw Output (Commit `12bd780`, Run 2 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 2.99 ms (2.86..3.08) | 64.51 ms (64.21..88.63) | 108.16 ms (99.40..201.97) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 130.89 ms (123.97..143.48) | 42.86 ms (42.10..43.41) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 154.28 ms (92.43..251.17) | 1.44 ms (1.43..4.10) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 23.18 ms (22.19..37.88) | 210.00 ms (129.21..330.53) | 24.57 ms (16.66..34.47) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.73 ms (1.57..1.74) | 1.19 ms (1.18..1.21) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 3.93 ms (3.86..3.93) | 3.10 ms (2.98..3.35) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 50.23 ms (45.56..53.51) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 51.48 ms (45.50..52.89) | 10.13 ms (7.84..10.28) | 8.24 ms (6.93..8.26) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 53.25 ms (47.53..55.52) | 609.34 ms (262.35..1146.97) | 223.67 ms (210.35..227.15) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 46.00 ms (42.19..57.24) | 22.18 ms (19.79..32.95) | 8.57 ms (8.15..11.78) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 45.11 ms (42.10..55.26) | 22.97 ms (20.63..33.42) | 9.04 ms (8.46..12.46) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 46.87 ms (44.61..57.20) | 543.75 ms (286.75..692.56) | 153.76 ms (129.91..176.96) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 14.88 ms (8.84..39.08) | 5.23 ms (4.57..5.48) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 362.66 ms (242.38..693.42) | 170.46 ms (168.42..180.98) |

runsc_details:  ckpt_total=16840436 B (checkpoint.img=46472 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=55.84 ms (54.89..71.77)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Raw Output (Commit `12bd780`, Run 3 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.91 ms (1.83..1.91) | 46.65 ms (44.60..49.48) | 268.95 ms (256.63..279.93) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 267.06 ms (254.43..270.31) | 29.09 ms (27.87..34.72) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 382.42 ms (133.25..418.17) | 1.18 ms (1.13..1.25) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 53.06 ms (52.10..71.73) | 447.19 ms (175.06..472.95) | 14.45 ms (13.47..22.65) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 2.51 ms (1.51..2.56) | 0.90 ms (0.88..0.99) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 3.72 ms (3.66..4.34) | 2.60 ms (2.28..3.04) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 113.44 ms (108.61..159.28) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 118.06 ms (101.91..155.70) | 10.09 ms (5.41..10.26) | 5.36 ms (3.98..6.05) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 118.06 ms (105.63..159.74) | 799.50 ms (692.27..803.09) | 148.02 ms (131.45..249.37) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 121.05 ms (114.30..137.71) | 15.60 ms (14.04..16.41) | 6.44 ms (5.47..15.75) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 114.48 ms (110.80..131.50) | 16.33 ms (14.98..17.23) | 6.89 ms (5.91..19.53) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 123.80 ms (120.97..137.03) | 668.16 ms (449.08..694.29) | 112.52 ms (105.69..207.64) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 11.30 ms (9.54..39.97) | 3.19 ms (3.09..7.17) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 558.21 ms (271.29..719.98) | 116.62 ms (115.67..216.40) |

runsc_details:  ckpt_total=16840507 B (checkpoint.img=46543 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=134.97 ms (96.01..148.38)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Spread Across the 3 Runs (medians per run, `12bd780`)

| Metric | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|
| Full 16 MiB STW pause | — (synchronous; see total) | 92.12 / 154.28 / 382.42 ms | 1.87 / 1.44 / 1.18 ms |
| Full 16 MiB total | 41.23 / 23.18 / 53.06 ms | 133.35 / 210.00 / 447.19 ms | 46.85 / 24.57 / 14.45 ms |
| Delta 64 KiB STW pause | — (no delta) | 2.29 / 1.73 / 2.51 ms | 1.21 / 1.19 / 0.90 ms |
| Lazy/bg restore, time to RESUMED | 93.78 / 51.48 / 118.06 ms | 13.64 / 10.13 / 10.09 ms | 10.14 / 8.24 / 5.36 ms |
| Warm/eager restore, time to RESUMED | 68.37 / 45.11 / 114.48 ms | 36.38 / 22.97 / 16.33 ms | 18.97 / 9.04 / 6.89 ms |
| Lazy/bg restore, full 16 MiB verify | 96.94 / 53.25 / 118.06 ms | 346.39 / 609.34 / 799.50 ms | 395.23 / 223.67 / 148.02 ms |
| Warm/eager restore, full 16 MiB verify | 71.56 / 46.87 / 123.80 ms | 327.93 / 543.75 / 668.16 ms | 189.62 / 153.76 / 112.52 ms |

### Earlier Run (Commit `a3c0cf7`, quieter host, 1 run of 3 trials)

Kept as the source for finding 2 below; at this commit `rvisor-warden --run` still defaulted to `PtracePlatform`. Not comparable with the `12bd780` runs above (different day and host load).

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.71 ms (1.71..1.78) | 36.33 ms (35.64..37.21) | 189.67 ms (189.13..191.14) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 188.62 ms (184.36..193.45) | 27.02 ms (25.89..27.56) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 265.69 ms (257.08..298.27) | 0.89 ms (0.76..1.00) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 15.55 ms (14.97..16.81) | 288.88 ms (275.59..336.09) | 10.50 ms (10.33..16.83) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.66 ms (1.60..1.82) | 0.80 ms (0.74..0.81) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 2.66 ms (2.64..2.77) | 1.90 ms (1.83..2.06) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 36.23 ms (33.65..38.23) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 35.96 ms (33.21..36.65) | 5.66 ms (4.52..6.21) | 4.51 ms (4.36..4.70) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 37.82 ms (35.46..38.27) | 502.61 ms (487.60..530.62) | 117.47 ms (115.71..122.08) |
| Warm/eager restore (preload / `--background=false --detach` cmd) | — (native Linux has no built-in snapshot) | 35.66 ms (33.60..36.03) | 12.04 ms (10.59..12.85) | 5.93 ms (5.70..6.15) |
| Warm/eager restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 35.33 ms (32.86..35.49) | 12.87 ms (11.14..13.37) | 6.39 ms (6.28..6.51) |
| Warm/eager restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 37.12 ms (34.96..37.26) | 473.67 ms (464.16..474.41) | 90.84 ms (88.77..91.03) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 5.18 ms (4.57..5.78) | 3.30 ms (3.26..3.69) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 468.11 ms (458.37..489.27) | 95.64 ms (92.08..100.74) |

runsc_details:  ckpt_total=16840437 B (checkpoint.img=46473 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=40.16 ms (38.62..40.60)
ptrace_details: full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
kvm_details:    full_data=16789504 B full_idx=1652 B delta_data=69632 B delta_idx=1685 B delta_dirty_pages=17 delta_clean_reused=4082 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_cache_hits=4098 warm_blob_reads=0
```

### Benchmark-Driven Decisions & Findings

1. **`ExtentPool::with_min_slab_pages(512)` (2 MiB slabs) in `rvisor-warden`:** Without slab pooling, 4 MiB+ demand-zero guests allocated one `memfd` per 4 KiB page and immediately failed with `EMFILE` (`errno 24`) under `ulimit -n = 1024` (and would exceed Linux KVM's memslot limit). 2 MiB slabs reduce a 16 MiB guest from 4,096 `memfd` FDs to 8 FDs with `live_frames_after_teardown == 0`.
2. **Contiguous `WarmPageCache` batching:** `0097767` and `7896fd3` are pre-squash commits of PR #187 (squash-merged to `main` as `9a8a390`); both were measured on this machine in back-to-back runs. At `0097767`, single-page `WarmPageCache` hits (`alloc_extent(1)`) regressed against 64-page cold fetch-unit batches (`Ptrace` warm `772.39 ms` vs cold `507.73 ms`; `KVM` warm `104.30 ms` vs cold `115.81 ms`). `7896fd3` coalesces consecutive warm-cached pages up to `fetch_unit_pages` (64 pages = 256 KiB). The `a3c0cf7` run above, which contains that change, measured warm 16 MiB verify at **`473.67 ms`** on `Ptrace` and **`90.84 ms`** on `KVM` (vs cold lazy `117.47 ms`), with `4,098` warm cache hits and `0` cold demand reads. In all 3 `12bd780` runs warm verify stays below cold lazy verify on `KVM` (`189.62` vs `395.23`, `153.76` vs `223.67`, `112.52` vs `148.02` ms).
3. **Head-to-head `rvisor (KVM)` vs `runsc (systrap)` 16 MiB snapshot & restore (`12bd780`, 3 runs):** Only gaps that hold in every run, with non-overlapping ranges, count as decided here.
   - **Decided: STW pause.** `rvisor (KVM)` Full STW pause medians are `1.18` to `1.87 ms` (all 9 trials at most `4.10 ms`). `runsc checkpoint` is synchronous, so the guest is stopped for the whole command: medians `23.18` to `53.06 ms` (min `22.19 ms`).
   - **Decided: incremental delta.** `rvisor (KVM)` captures the `17` dirty pages (`69,632 B` data + `1,685 B` index, reusing `4,082` clean pages) at `0.90` to `1.21 ms` STW median. `runsc` has no incremental checkpoint and rewrites the full image every time (`16,840,436` to `16,840,507 B`).
   - **Decided: time to `RESUMED`.** `rvisor (KVM)` cold lazy restore medians `5.36` to `10.14 ms` (max `14.54 ms`) vs `runsc --background=true` medians `51.48` to `118.06 ms` (min `45.50 ms`); warm `BlobProfile` restore `6.89` to `18.97 ms` vs `runsc --background=false` `45.11` to `114.48 ms`.
   - **Not decided: Full snapshot total.** `rvisor (KVM)` `14.45` to `46.85 ms` vs `runsc` `23.18` to `53.06 ms`; the spread is wider than the gap.
   - **Mostly `runsc`: full 16 MiB verify after restore.** Lazy/bg: `runsc` median is lower in all 3 runs (`53.25` to `118.06 ms` vs `rvisor (KVM)` `148.02` to `395.23 ms`). Warm/eager: `runsc` is lower in runs 1 and 2 (`71.56` vs `189.62`, `46.87` vs `153.76 ms`) but not in run 3 (`123.80` vs `112.52 ms`), so that row is not decided. Once resumed, `runsc` finishes touching and verifying all 4,096 pages within a few ms (verify median minus RESUMED median: `0` to `9.3 ms`), because `restore` loads `pages.img` into the sentry's memory file up front, so guest touches after resume are ordinary host page-table faults on already populated memory. `rvisor (KVM)` restores lazily: each first touch of a page exits the guest (EPT violation, a VMEXIT handled by the warden in userspace), which resolves it from the pager in 64-page fetch units and maps it. Preloaded `WarmPageCache` pages are still mapped on first touch rather than during preload, so eager mapping of preloaded pages into guest memory is the next optimization for full-working-set restore.
   - **`runsc` background vs eager restore on 16 MiB:** within noise of each other in every run, as expected with `pages.img` warm in the host page cache right after `checkpoint`.
4. **Methodology note on `CLOCK_REALTIME` wait loop:** gVisor `runsc` pauses `CLOCK_MONOTONIC` across `checkpoint`/`restore`, so a single `nanosleep(500ms)` would sleep the remaining duration after restore even after waiting on the host. The shared 16 MiB guest therefore computes a `CLOCK_REALTIME` deadline *before* printing `P1` and then waits on it in 250 us `nanosleep` steps, so a checkpoint taken right after `P1` cannot shift the deadline, and both runtimes run the **exact same ELF binary** and resume immediately (`<= 0.25 ms` residual) once the host has waited past it.
5. **Not verified on this host:** `runsc --platform=kvm` (only `systrap` was measured), cold-storage / remote-S3-backed restore for either runtime (both read from the host page cache here), bare-metal non-nested KVM (WSL2 KVM is nested), bare-metal `arm64`, and any run on an idle host.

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

---

## No-GPU start-up with and without the GPU wiring (`gpu_startup`)

The question: what does linking `rvisor-warden-gpu` into the warden cost a sandbox without GPUs? Two cases are measured. `rvisor-warden --version` covers exec, dynamic loading and relocation, with no sandbox. `rvisor-warden --run <probe> -- none` is the smallest sandbox without GPUs: the default `SeccompTrapPlatform`, and a probe (`tests/guests/gpu_probe.rs`) that prints `start`, lists `/dev` and exits.

Two binaries are compared:
- **with-gpu-code:** the binary `cargo bench` builds;
- **baseline:** the same tree with this change reverted.

They alternate run by run within each round. Each run is timed bare, from spawn to exit, and then repeated under `perf stat -e instructions:u,page-faults:u,task-clock:u`. `perf_event_paranoid` is 2, so only user-space instructions are counted; page faults and task clock are counted in task context. perf follows children, so a sandbox run includes the platform's stub processes.

- **Command:** `PERF=<perf> RVISOR_WARDEN_BASELINE=<baseline binary> cargo bench -p rvisor-warden --bench gpu_startup -- 300 100 3`, run twice back to back. The arguments are 300 `--version` runs and 100 sandbox runs per binary per round, 3 rounds.
- **Baseline binary:** `cargo build --release -p rvisor-warden` of `main` at `f7ea4cb`, which is this branch's merge base, so the branch minus its own diff.
- **Commit:** `0db346f` (the bench and the with-gpu-code binary).
- **Toolchain and build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`; the `bench` profile (inherits `release`, no workspace overrides), `--release` for the baseline.
- **perf:** `linux-tools-generic` 6.8.0-151 (`perf` 6.8 on kernel 6.18).
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, Ubuntu 24.04 under WSL2, Linux 6.18, a shared host. The 1-minute load average was 34 at the start and 28 at the end.
- **Exit status:** `0` for both invocations.

### Where the bytes are

The binary grows by `+779,152` B (`9,028,224` to `9,807,376`). Section deltas, from `readelf -S`:

| Section | Delta | Loaded? |
|---|---|---|
| `.text` | `+307,136` B | yes |
| `.symtab` + `.strtab` | `+181,139` B | no |
| `.data.rel.ro` | `+91,344` B | yes |
| `.rela.dyn` | `+81,408` B | yes |
| `.rodata` | `+60,544` B | yes |

Both binaries are `BIND_NOW` PIEs. `R_X86_64_RELATIVE` relocations go from `8,832` to `12,220` (`+3,388`). `ld.so` applies them at every exec, before `main`, writing into the extra `.data.rel.ro`. No Rust code runs at load time: `.init_array` is the same 16 B in both.

### Raw Output

```text
# invocation 1, load average: 33.89, 30.77, 43.62
with-gpu-code: target/release/rvisor-warden (9807376 bytes)
baseline: target/gpu-bench/rvisor-warden-baseline (9028224 bytes)
perf: /usr/lib/linux-tools/6.8.0-151-generic/perf stat -e instructions:u,page-faults:u,task-clock:u
== --version: 300 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=1288.2 p10=1011.8 p90=1680.4 min=919.5 max=3769.7
round 1 with-gpu-code instructions: median=486597.0 p10=486223.0 p90=487002.0 min=483986.0 max=487550.0
round 1 with-gpu-code page_faults: median=142.0 p10=141.0 p90=143.0 min=140.0 max=145.0
round 1 with-gpu-code task_clock_ms: median=0.9 p10=0.7 p90=1.2 min=0.6 max=2.2
round 1 baseline wall_us: median=1075.5 p10=904.1 p90=1454.1 min=817.7 max=6252.6
round 1 baseline instructions: median=439994.0 p10=439660.0 p90=440425.0 min=437712.0 max=440886.0
round 1 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=119.0
round 1 baseline task_clock_ms: median=0.8 p10=0.6 p90=1.1 min=0.5 max=2.3
round 2 with-gpu-code wall_us: median=1553.9 p10=1139.7 p90=1873.9 min=977.0 max=10562.0
round 2 with-gpu-code instructions: median=486615.0 p10=486215.0 p90=487003.0 min=483897.0 max=487469.0
round 2 with-gpu-code page_faults: median=142.0 p10=141.0 p90=143.0 min=140.0 max=145.0
round 2 with-gpu-code task_clock_ms: median=1.1 p10=0.7 p90=1.4 min=0.6 max=2.1
round 2 baseline wall_us: median=1329.2 p10=1010.6 p90=1666.0 min=898.9 max=8419.7
round 2 baseline instructions: median=440032.0 p10=439611.0 p90=440477.0 min=437057.0 max=441057.0
round 2 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=119.0
round 2 baseline task_clock_ms: median=0.9 p10=0.6 p90=1.2 min=0.5 max=1.6
round 3 with-gpu-code wall_us: median=1544.0 p10=1115.9 p90=2029.7 min=929.5 max=5034.3
round 3 with-gpu-code instructions: median=486637.0 p10=486224.0 p90=487023.0 min=483910.0 max=487600.0
round 3 with-gpu-code page_faults: median=142.0 p10=141.0 p90=143.0 min=140.0 max=146.0
round 3 with-gpu-code task_clock_ms: median=1.1 p10=0.7 p90=1.4 min=0.6 max=2.1
round 3 baseline wall_us: median=1349.1 p10=1002.4 p90=1669.7 min=854.4 max=5226.9
round 3 baseline instructions: median=440005.0 p10=439652.0 p90=440442.0 min=439379.0 max=440934.0
round 3 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=120.0
round 3 baseline task_clock_ms: median=0.9 p10=0.7 p90=1.2 min=0.5 max=1.8
== --run none: 100 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=15022.1 p10=12771.7 p90=20036.2 min=11501.5 max=27364.8
round 1 with-gpu-code instructions: median=4154679.0 p10=4018656.0 p90=4255346.0 min=3910335.0 max=4758510.0
round 1 with-gpu-code page_faults: median=2111.0 p10=2108.0 p90=2115.0 min=2106.0 max=2155.0
round 1 with-gpu-code task_clock_ms: median=18.2 p10=15.4 p90=23.8 min=14.1 max=31.0
round 1 baseline wall_us: median=13986.9 p10=11743.0 p90=18480.3 min=10959.0 max=22506.3
round 1 baseline instructions: median=4098767.0 p10=3940928.0 p90=4168565.0 min=3846676.0 max=4297535.0
round 1 baseline page_faults: median=2059.0 p10=2054.0 p90=2067.0 min=2042.0 max=2087.0
round 1 baseline task_clock_ms: median=17.8 p10=15.0 p90=22.5 min=13.5 max=29.4
round 2 with-gpu-code wall_us: median=13864.2 p10=12164.9 p90=17005.0 min=10747.5 max=24248.1
round 2 with-gpu-code instructions: median=4126324.0 p10=3977222.0 p90=4219774.0 min=3896780.0 max=4607526.0
round 2 with-gpu-code page_faults: median=2112.0 p10=2107.0 p90=2115.0 min=2095.0 max=2153.0
round 2 with-gpu-code task_clock_ms: median=17.2 p10=14.3 p90=21.1 min=13.5 max=27.1
round 2 baseline wall_us: median=13257.8 p10=11289.1 p90=15517.2 min=10819.2 max=20447.1
round 2 baseline instructions: median=4013470.0 p10=3897011.0 p90=4143462.0 min=3841350.0 max=4193488.0
round 2 baseline page_faults: median=2059.0 p10=2054.0 p90=2066.0 min=2049.0 max=2083.0
round 2 baseline task_clock_ms: median=16.5 p10=13.9 p90=19.7 min=13.2 max=23.7
round 3 with-gpu-code wall_us: median=12992.2 p10=11725.6 p90=17297.4 min=10429.9 max=28153.5
round 3 with-gpu-code instructions: median=4085534.0 p10=3933553.0 p90=4213747.0 min=3876000.0 max=4561527.0
round 3 with-gpu-code page_faults: median=2111.0 p10=2108.0 p90=2115.0 min=2097.0 max=2153.0
round 3 with-gpu-code task_clock_ms: median=15.7 p10=13.8 p90=20.9 min=12.1 max=25.1
round 3 baseline wall_us: median=12010.8 p10=10866.2 p90=16338.4 min=10031.2 max=33846.4
round 3 baseline instructions: median=3993999.0 p10=3871351.0 p90=4139205.0 min=3821004.0 max=4500832.0
round 3 baseline page_faults: median=2060.0 p10=2055.0 p90=2066.0 min=2041.0 max=2100.0
round 3 baseline task_clock_ms: median=15.3 p10=13.4 p90=20.5 min=11.6 max=24.6
# invocation 2, load average: 30.34, 30.36, 42.88
with-gpu-code: target/release/rvisor-warden (9807376 bytes)
baseline: target/gpu-bench/rvisor-warden-baseline (9028224 bytes)
perf: /usr/lib/linux-tools/6.8.0-151-generic/perf stat -e instructions:u,page-faults:u,task-clock:u
== --version: 300 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=1081.5 p10=964.7 p90=1286.8 min=900.1 max=2505.7
round 1 with-gpu-code instructions: median=486615.0 p10=486234.0 p90=487014.0 min=485951.0 max=487464.0
round 1 with-gpu-code page_faults: median=142.0 p10=141.0 p90=143.0 min=140.0 max=145.0
round 1 with-gpu-code task_clock_ms: median=0.7 p10=0.6 p90=0.9 min=0.6 max=1.6
round 1 baseline wall_us: median=935.8 p10=851.7 p90=1121.4 min=781.3 max=1802.7
round 1 baseline instructions: median=440037.0 p10=439617.0 p90=440429.0 min=439281.0 max=440932.0
round 1 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=119.0
round 1 baseline task_clock_ms: median=0.6 p10=0.6 p90=0.8 min=0.5 max=1.1
round 2 with-gpu-code wall_us: median=1025.9 p10=924.9 p90=1166.3 min=866.7 max=1545.5
round 2 with-gpu-code instructions: median=486623.0 p10=486229.0 p90=487067.0 min=483731.0 max=487564.0
round 2 with-gpu-code page_faults: median=142.0 p10=141.0 p90=143.0 min=140.0 max=145.0
round 2 with-gpu-code task_clock_ms: median=0.7 p10=0.6 p90=0.8 min=0.6 max=1.6
round 2 baseline wall_us: median=891.1 p10=804.0 p90=1034.5 min=763.7 max=2256.2
round 2 baseline instructions: median=440024.0 p10=439639.0 p90=440423.0 min=439326.0 max=440872.0
round 2 baseline page_faults: median=115.0 p10=114.0 p90=117.0 min=112.0 max=119.0
round 2 baseline task_clock_ms: median=0.6 p10=0.5 p90=0.7 min=0.5 max=1.1
round 3 with-gpu-code wall_us: median=1172.3 p10=987.7 p90=1654.6 min=894.1 max=6999.3
round 3 with-gpu-code instructions: median=486618.0 p10=486194.0 p90=487100.0 min=484407.0 max=487518.0
round 3 with-gpu-code page_faults: median=142.0 p10=141.0 p90=143.0 min=140.0 max=145.0
round 3 with-gpu-code task_clock_ms: median=0.8 p10=0.7 p90=1.2 min=0.6 max=1.6
round 3 baseline wall_us: median=1006.7 p10=869.3 p90=1437.5 min=811.4 max=11687.3
round 3 baseline instructions: median=440010.0 p10=439658.0 p90=440456.0 min=439348.0 max=440905.0
round 3 baseline page_faults: median=115.0 p10=114.0 p90=116.0 min=112.0 max=119.0
round 3 baseline task_clock_ms: median=0.7 p10=0.6 p90=1.0 min=0.5 max=1.4
== --run none: 100 runs per binary per round, alternating
round 1 with-gpu-code wall_us: median=13492.6 p10=11643.0 p90=24216.9 min=11036.2 max=39386.2
round 1 with-gpu-code instructions: median=4130965.0 p10=3980309.0 p90=4352804.0 min=3866747.0 max=4720394.0
round 1 with-gpu-code page_faults: median=2111.0 p10=2105.0 p90=2116.0 min=2091.0 max=2140.0
round 1 with-gpu-code task_clock_ms: median=16.4 p10=14.0 p90=23.8 min=12.9 max=28.8
round 1 baseline wall_us: median=12772.0 p10=11142.5 p90=25389.9 min=10326.2 max=31071.8
round 1 baseline instructions: median=4037974.0 p10=3890768.0 p90=4343857.0 min=3840897.0 max=4847863.0
round 1 baseline page_faults: median=2060.0 p10=2054.0 p90=2078.0 min=2038.0 max=2098.0
round 1 baseline task_clock_ms: median=16.2 p10=13.3 p90=23.4 min=12.3 max=28.9
round 2 with-gpu-code wall_us: median=19507.8 p10=13600.1 p90=47543.2 min=11462.2 max=103991.5
round 2 with-gpu-code instructions: median=4268186.0 p10=4076853.0 p90=4666642.0 min=3929578.0 max=5007129.0
round 2 with-gpu-code page_faults: median=2109.0 p10=2092.0 p90=2123.0 min=2090.0 max=2154.0
round 2 with-gpu-code task_clock_ms: median=22.8 p10=16.1 p90=28.0 min=13.3 max=32.4
round 2 baseline wall_us: median=18289.9 p10=12745.7 p90=44999.6 min=10794.9 max=87447.1
round 2 baseline instructions: median=4202190.0 p10=3999771.0 p90=4751783.0 min=3796703.0 max=5347906.0
round 2 baseline page_faults: median=2058.0 p10=2044.0 p90=2080.0 min=2036.0 max=2123.0
round 2 baseline task_clock_ms: median=22.7 p10=16.4 p90=27.9 min=13.5 max=32.4
round 3 with-gpu-code wall_us: median=17226.5 p10=14546.9 p90=21742.6 min=12966.7 max=62470.4
round 3 with-gpu-code instructions: median=4184852.0 p10=4110240.0 p90=4341061.0 min=3992486.0 max=5195685.0
round 3 with-gpu-code page_faults: median=2111.0 p10=2106.0 p90=2116.0 min=2093.0 max=2153.0
round 3 with-gpu-code task_clock_ms: median=21.3 p10=17.5 p90=24.2 min=15.9 max=32.6
round 3 baseline wall_us: median=16243.8 p10=12882.5 p90=20080.4 min=12313.3 max=47428.9
round 3 baseline instructions: median=4139511.0 p10=3990386.0 p90=4407847.0 min=3900871.0 max=5037252.0
round 3 baseline page_faults: median=2059.0 p10=2052.0 p90=2070.0 min=2041.0 max=2123.0
round 3 baseline task_clock_ms: median=19.9 p10=16.9 p90=23.6 min=13.8 max=31.2
# end, load average: 27.69, 29.49, 41.91
```

### Decision

**The no-GPU start does pay for the GPU code. The load-time cost is resolved; its wall-time size on a sandbox start is not pinned down.**

`--version` (exec plus load and relocation):
- **Instructions:** `+46.6k` user instructions per exec (`440.0k` to `486.6k`, `+10.6 %`). In every round, the p10 to p90 range of one binary lies entirely outside the other's.
- **Page faults:** `+27` minor page faults per exec (`115` to `142`, no overlap).
- **Wall time:** the median is `+135` to `+225 µs` (`+14` to `+20 %`) in each of the 6 rounds. The minimum is `+75` to `+119 µs` higher in each round. The direction holds in every round, and the gap is wider than the run-to-run noise of the minima.

`--run none` (the smallest no-GPU sandbox, `~12` to `20 ms`):
- **Page faults:** `+51` per start (`2,059` to `2,111`, no overlap). That is more than the `+27` of a bare exec. The sandbox's stub processes appear to take part of it; this was not investigated.
- **Instructions:** the median is `+45k` to `+113k` per round, but the per-round ranges overlap.
- **Wall time:** the median is `+0.6` to `+1.2 ms` higher in each of the 6 rounds. But round medians move by `6 ms` from one round to the next, and p10 to p90 spans `4` to `34 ms`. So the sign is consistent, but this host cannot pin the size.

The earlier record at `8670215` measured wall time only, at load average 101 to 124. It said the extra data was "never touched" and that the spread spanned `15` to `41 ms`. Both were wrong: the extra data is relocated at every exec, and the smallest p10 to p90 range in that output was `11.9 ms`.

Ways out for the kernel lead to weigh. None of them is built here.
- **A cargo feature on `rvisor-warden`** (`gpu`, pulling in `rvisor-warden-gpu` and gating the hook in `fs_mount.rs` and the CLI arms). A warden built without it pays nothing. GPU hosts would run a warden built with it.
- **A non-PIE warden** (`-C relocation-model=static` with static linking, or `-no-pie`). This removes every `R_X86_64_RELATIVE` relocation of the whole binary, the `8,832` that exist today and the `3,388` added here. It is a build-wide change, and it gives up ASLR of the warden image.
- **Lazy binding does not help.** These are relative relocations, which `ld.so` always applies eagerly. `BIND_NOW` only governs symbol (PLT) relocations.

To be re-run on a quiet host or bare metal, to put a number on the sandbox-start wall time.

---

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
- Superseded for guest reads by the next section: the guest-level numbers put far more of the cold cost in fresh `ExtentPool` frames, and reads of unmodified files now skip them.

## Guest reads from an `RVIM` root: page-in path vs direct reads (`bench_guest_image_read_path`)

`fixtures/read_bench.rs` (musl-static) runs as the guest with the image as `/` and times, inside the guest, a first
and a second sequential pass over a 4 MiB file in 64 KiB `read`s (`image_seq1_us`, `image_seq2_us`, whole pass), then
2,000 random 4 KiB `pread`s over it (`image_rand4k_us`, per call), 2,000 `pread`s of page 0 (`image_page0_us`), the
same over a copy written to `/tmp` (`tmp_*`, a tmpfs in rvisor: same syscall and copy-out cost, no ExtentFs), 4 KiB
reads of `/dev/zero` and `getppid` (per-syscall cost). Columns, interleaved within each run: `native` and
`runsc` (`release-20261123.2`, `runsc --rootless --network=none --overlay2=none do -force-overlay=false`,
`--platform=systrap`) read the host file the image was ingested from; `systrap` and `ptrace` are `RunningSandbox`
over `RootSource::Image` in the test process; `warden-cli` is `rvisor-warden --platform systrap --image <id>
--blob-dir <dir>`. Each invocation does 5 runs; cells are median (min..max) over them. `warden_syscalls` and
`warden_faults` are the run loop's counts (identical on every side: the change adds no exits). The same
invocation also runs `bench_rootfs_pread_cold_warm_vs_host` (section above).

- **Command (one side):** `cargo test --release -p rvisor-warden --test rootfs_extentfs_seam -- --ignored --nocapture --test-threads=1 bench_` (`RVISOR_WARDEN_BIN` selects the `warden-cli` binary; default: the one built with the test).
- **Sides and commits:** `before` = `e46ca9c7` (the benchmark alone); `fdcache` = `5c9cb6e9` (`LocalDirStore` open-file cache + `get_range_into`); `direct` = `3eeab03e` (plus ExtentFs direct reads of unmodified base files, opted in by the `RVIM` adapter over a `LocalDirStore`). The test binary and `rvisor-warden` of each side were built at that commit and run from copies. Those commits sat on the pre-merge `storage-rootfs-seam` branch (`6331db2`); on `main` the same changes are `b3f18eec`, `585974a8` and `3f53400a`, over a base that also has #372 and #354, which is why the re-run below exists.
- **Order:** six passes, one invocation per side per pass, order rotated (`before fdcache direct`, `fdcache direct before`, `direct before fdcache`, twice); so 6 invocations x 5 runs per side, all in one session.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `test --release`.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), Linux `6.18.58.1-microsoft-standard-WSL2`, shared with other agents' builds and tests; 1-minute load average 29.6 to 40.9 during the session (per pass below).
- **Exit status:** `0` for all 18 invocations.

### Summary: range of the 6 per-invocation medians per side (microseconds)

| metric | side | runsc | rvisor systrap | rvisor ptrace | rvisor warden-cli |
|---|---|---|---|---|---|
| `image_seq1_us` (first 4 MiB pass) | before | 1,870..6,182 | 7,447..9,986 | 7,166..8,967 | 7,567..9,837 |
| | fdcache | 2,551..5,576 | 5,866..10,483 | 7,038..8,530 | 6,069..9,869 |
| | direct | 2,402..6,078 | **967..1,701** | 3,435..4,077 | 1,006..7,836 |
| `image_seq2_us` (second pass) | before | 1,063..4,407 | 818..1,404 | 3,101..3,982 | 894..1,330 |
| | fdcache | 1,294..5,832 | 889..8,090 | 2,274..3,874 | 893..1,654 |
| | direct | 1,558..3,923 | 727..1,415 | 2,955..3,742 | 718..7,676 |
| `image_rand4k_us` | before | 5.8..14.3 | 2.4..4.2 | 32.1..37.1 | 2.6..4.1 |
| | fdcache | 6.3..21.3 | 3.3..9.8 | 17.2..35.3 | 3.1..4.0 |
| | direct | 8.2..30.2 | 3.3..5.5 | 22.9..37.8 | 3.2..8.3 |
| `image_page0_us` | before | 6.2..9.7 | 2.4..4.0 | 32.0..35.0 | 2.3..3.9 |
| | direct | 6.4..26.2 | 3.9..5.5 | 17.7..37.5 | 3.0..4.9 |
| `getppid_us` | all sides | 0.5..12.8 | 1.9..2.9 | 13.8..32.5 | 2.0..2.9 |

Native over the same sides: `image_seq1_us` 418..613, `image_seq2_us` 351..572, `image_rand4k_us` 0.4..0.7.
`bench_rootfs_pread_cold_warm_vs_host` (ExtentFs over `StandaloneFileContentHost`, no guest), per-invocation medians:
adapter `read_blob_range` 64 KiB before 5.1..7.1 us, fdcache 1.0..3.7 us, direct 1.5..3.1 us; first `pread` of 1 MiB
after mount before 873..1,258 us, fdcache 711..1,125 us, direct 83..135 us; repeated 4 KiB `pread` before 0.6..1.2 us,
direct 1.3..1.5 us. With direct reads both of that bench's `extentfs` columns measure direct reads.

### Where the time went (diagnostic, uncommitted timers)

Before the change, with `Instant` timers summed in `ExtentFileBacking::page_in`, `ExtentFileStore::pread` and
`sys/read.rs` (not committed; the decision rests on the committed numbers above, these only explain them):

- Re-reads were page-cache hits in every run: 138 page-ins per sandbox (64 for the payload, 73 for the guest binary
  read by `prepare_boot`, 1 small), the same count whatever the second pass and the `pread`s did. A warm 64 KiB `read`
  spent 0.3-1.7 us allocating the syscall buffer, 1.6-6.5 us in `Vfs::read` and 2-11 us in `copy_out` (means over 64 reads). The slow warm
  runs (a second pass of 5-9 ms instead of about 1 ms, `pread`s at 13-64 us in some runs) did not show in those
  in-warden times or in the fault count (5 per run), so they are time outside the warden's handlers on a loaded
  host, not cache misses.
- A first read cost 58-85 us per 64 KiB read-ahead window inside `page_in` (means per sandbox): copying the window into the freshly
  allocated `ExtentPool` frames 44-61 us (repeating the same copy into the now-resident frames: 2.7 us, so nearly all of
  it is first-touch faults on new `memfd` pages), the blob read 12-21 us (open, fstat, a fresh `Vec`, pread, close),
  frame allocation about 1 us, the scratch buffer about 1 us. A plain C probe on the same host put first touch of 16
  fresh shared-`memfd` pages at 40-115 us through the mapping (22-42 us when written with `pwrite` on the fd, 23-30 us
  of minor faults even when the pages were allocated beforehand, and no gain from `MADV_POPULATE_WRITE` or
  `MAP_POPULATE`), so that cost is the host's, not the copy loop's.
- `runsc` reads the host file into the application buffer without filling a sandbox page cache, so its first and
  second passes cost the same; rvisor filled a second, per-sandbox copy of every page it read.

### Decision

- Keep `LocalDirStore`'s open-file cache and `get_range_into`: the adapter's 64 KiB fetch drops from 5.1..7.1 us to
  1.0..3.7 us. On its own it does not move the guest's first pass outside the spread in this session (an earlier
  same-day session showed 3.7..5.6 ms against 6.7..7.9 ms; not recorded here because its binaries were not built at the
  committed revisions).
- Take the direct reads: over a `LocalDirStore`, guest `read`/`pread` of an unmodified image file read the blob file
  straight into the caller's buffer, and no sandbox frames are filled. The first 4 MiB pass drops from 7.4..10.0 ms to
  1.0..1.7 ms on systrap, against 1.9..6.2 ms for `runsc` (ranges do not overlap with `before`); the second pass is
  unchanged within the spread (0.7..1.4 ms, `runsc` 1.1..4.4 ms); random 4 KiB `pread`s stay below `runsc` (3.3..5.5 us
  against 5.8..30.2 us). The cost: a repeated 4 KiB `pread` of a page the guest already read is about 0.5-1.5 us more
  than a page-cache hit (one host `pread` instead of a copy from the pool), seen in both the guest (`image_page0_us`
  2.4..4.0 to 3.9..5.5) and the standalone bench (0.6..1.2 to 1.3..1.5).
- `mmap` of image files still pages into `ExtentPool` frames at the cost above (about 60 us per 64 KiB window on this
  host); that, and the per-sandbox page cache for stores whose ranges are not local (`PagerClientBlobStore`), are what
  is left.
- Not measured: arm64, KVM, a `PagerClientBlobStore` root (direct reads stay off there), images whose blobs are not in
  the host page cache, and memory per sandbox (direct reads should lower it by the pages read; not measured).

<details><summary>Raw output: per invocation, the two benches' tables (per-run lines elided)</summary>

```text
--- before (pass 1, load average 35.70 30.33 44.04)
adapter read_blob_range 64 KiB (us): 6.3 (min 6.1, max 18.2)
| 4 KiB | 134.0 (min 100.8, max 199.8) | 1.0 (min 0.7, max 2.6) | 4.5 (min 2.3, max 5.9) |
| 1024 KiB | 1257.9 (min 1034.0, max 1777.5) | 89.9 (min 57.1, max 161.5) | 67.4 (min 49.6, max 89.7) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.2) | 3.2 (2.8..5.4) | 2.1 (2.0..3.4) | 29.9 (25.4..31.8) | 2.8 (2.5..2.9) |
| getppid_us | 0.1 (0.1..0.2) | 0.7 (0.5..1.4) | 1.9 (1.7..2.9) | 27.8 (13.6..28.9) | 2.3 (2.1..2.8) |
| image_page0_us | 0.4 (0.4..0.5) | 6.2 (5.0..21.3) | 2.4 (2.2..3.1) | 32.0 (31.1..33.9) | 2.9 (2.2..3.2) |
| image_rand4k_us | 0.4 (0.4..0.4) | 5.8 (5.5..21.2) | 2.4 (2.3..3.6) | 32.4 (30.9..35.2) | 3.0 (2.6..4.9) |
| image_seq1_us | 418.3 (401.6..466.5) | 3043.5 (2591.1..5111.8) | 8166.1 (7281.7..9714.5) | 8124.4 (6802.5..8823.7) | 7566.9 (6664.9..8650.0) |
| image_seq2_us | 358.8 (344.1..372.8) | 1063.1 (903.2..11782.7) | 817.7 (747.9..1434.2) | 3308.8 (3237.5..3686.1) | 894.2 (761.0..1463.8) |
| tmp_page0_us | 0.4 (0.4..0.4) | 5.5 (4.8..11.8) | 2.3 (2.1..3.7) | 31.8 (29.6..34.0) | 2.9 (2.8..3.2) |
| tmp_rand4k_us | 0.4 (0.4..0.4) | 5.6 (5.4..51.4) | 2.9 (2.2..4.1) | 32.1 (28.4..33.5) | 2.8 (2.7..3.7) |
| tmp_seq1_us | 389.4 (334.4..420.0) | 1745.5 (796.0..3983.1) | 815.1 (602.2..1156.8) | 3320.7 (3151.5..3615.3) | 1082.4 (714.3..1386.8) |
| tmp_seq2_us | 360.8 (321.3..485.5) | 1380.8 (723.4..2797.4) | 1099.4 (552.2..1339.9) | 3295.7 (3021.4..3465.6) | 977.9 (695.8..1147.6) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- fdcache (pass 1, load average 34.52 30.17 43.91)
adapter read_blob_range 64 KiB (us): 2.5 (min 1.5, max 16.3)
| 4 KiB | 100.1 (min 79.4, max 174.0) | 1.3 (min 0.6, max 2.5) | 4.0 (min 1.8, max 5.9) |
| 1024 KiB | 1058.7 (min 789.9, max 1157.8) | 70.0 (min 47.2, max 91.5) | 51.0 (min 42.0, max 66.5) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.4) | 6.3 (5.1..17.8) | 3.7 (3.4..5.9) | 22.4 (14.4..31.5) | 3.1 (2.5..3.5) |
| getppid_us | 0.1 (0.1..0.1) | 1.5 (1.0..13.7) | 2.9 (2.4..4.6) | 16.6 (13.4..31.1) | 2.5 (1.7..2.8) |
| image_page0_us | 0.5 (0.4..0.5) | 11.8 (9.2..19.8) | 3.8 (3.6..4.9) | 15.9 (15.0..35.1) | 3.1 (2.5..5.6) |
| image_rand4k_us | 0.5 (0.4..0.7) | 21.3 (9.0..33.3) | 5.0 (4.0..12.0) | 17.2 (14.8..26.7) | 4.0 (2.6..63.4) |
| image_seq1_us | 545.6 (432.3..565.9) | 3648.9 (2640.4..5209.2) | 9337.1 (8206.1..10648.9) | 7037.8 (6091.9..7380.9) | 9868.8 (5779.9..12250.0) |
| image_seq2_us | 416.3 (334.7..461.5) | 3488.5 (1555.4..8883.1) | 1555.5 (807.0..8474.6) | 2273.5 (1841.8..3913.3) | 1653.5 (771.6..8017.1) |
| tmp_page0_us | 0.5 (0.4..0.6) | 12.3 (8.3..23.0) | 3.8 (3.5..7.4) | 17.9 (15.2..30.0) | 3.3 (2.5..3.7) |
| tmp_rand4k_us | 0.6 (0.4..0.8) | 21.0 (9.4..40.6) | 4.8 (3.3..32.6) | 28.3 (14.8..34.6) | 3.7 (2.7..3.9) |
| tmp_seq1_us | 427.3 (359.3..502.4) | 2860.3 (2369.3..3910.1) | 1259.9 (991.8..8100.8) | 3615.2 (1422.6..3797.8) | 918.4 (601.7..1332.5) |
| tmp_seq2_us | 413.4 (317.9..484.1) | 3120.6 (2228.3..41487.9) | 1125.5 (872.9..7709.3) | 3401.3 (1516.3..3578.2) | 902.7 (612.1..1312.9) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- direct (pass 1, load average 37.60 30.88 44.07)
adapter read_blob_range 64 KiB (us): 1.5 (min 1.4, max 13.7)
| 4 KiB | 11.1 (min 6.4, max 15.7) | 1.5 (min 1.2, max 3.5) | 2.9 (min 1.6, max 8.0) |
| 1024 KiB | 112.2 (min 70.9, max 135.6) | 42.5 (min 31.9, max 67.9) | 56.0 (min 41.1, max 79.3) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.3 (0.2..0.3) | 16.7 (4.5..21.7) | 3.5 (2.8..3.9) | 15.0 (14.0..29.8) | 3.4 (2.3..5.8) |
| getppid_us | 0.1 (0.1..0.2) | 12.8 (0.6..20.0) | 2.4 (2.1..2.9) | 14.5 (13.0..28.1) | 2.9 (2.0..43.0) |
| image_page0_us | 0.5 (0.5..2.5) | 26.2 (9.1..30.9) | 5.5 (3.9..10.6) | 17.7 (15.0..33.7) | 4.9 (3.1..119.4) |
| image_rand4k_us | 0.7 (0.6..0.8) | 30.2 (19.2..43.6) | 5.5 (4.7..22.1) | 22.9 (15.2..35.2) | 8.3 (3.6..122.7) |
| image_seq1_us | 574.0 (485.3..597.6) | 3332.3 (1751.8..12857.1) | 1701.0 (1235.8..2071.8) | 3435.1 (1885.8..4505.6) | 7836.1 (1696.8..8155.4) |
| image_seq2_us | 572.4 (408.6..763.0) | 2784.1 (2628.7..35888.0) | 1414.6 (857.7..10752.5) | 2954.8 (1773.9..3572.8) | 7675.6 (1148.0..13461.0) |
| tmp_page0_us | 0.5 (0.5..0.5) | 22.4 (9.3..28.0) | 3.8 (3.3..5.5) | 17.8 (14.3..31.8) | 3.8 (3.1..13.1) |
| tmp_rand4k_us | 0.6 (0.6..0.7) | 24.0 (7.1..26.9) | 4.4 (3.2..113.7) | 21.1 (14.3..32.0) | 5.6 (3.3..113.0) |
| tmp_seq1_us | 562.8 (458.4..631.5) | 2231.3 (2024.5..2747.3) | 1526.7 (914.9..7644.6) | 1756.5 (1461.7..3250.3) | 1111.6 (622.2..8135.9) |
| tmp_seq2_us | 501.0 (425.4..652.8) | 2045.3 (2021.3..7372.0) | 1417.7 (735.4..8073.2) | 1664.7 (1420.4..3187.2) | 3078.6 (550.7..7811.9) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- fdcache (pass 2, load average 40.92 31.68 44.26)
adapter read_blob_range 64 KiB (us): 3.7 (min 2.2, max 11.9)
| 4 KiB | 79.5 (min 61.6, max 160.7) | 0.8 (min 0.5, max 3.1) | 2.8 (min 1.3, max 5.2) |
| 1024 KiB | 914.2 (min 729.5, max 1178.7) | 53.9 (min 44.2, max 83.4) | 43.8 (min 34.5, max 52.6) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.3 (0.2..0.3) | 9.6 (4.7..35.5) | 3.7 (3.0..5.9) | 21.8 (14.1..32.2) | 3.1 (2.8..4.0) |
| getppid_us | 0.1 (0.1..0.1) | 1.1 (1.0..7.1) | 2.6 (2.4..3.0) | 15.3 (13.3..29.1) | 2.3 (2.1..3.7) |
| image_page0_us | 0.5 (0.4..0.5) | 12.1 (6.3..24.7) | 3.4 (3.2..5.6) | 32.4 (14.2..37.5) | 3.4 (2.6..3.6) |
| image_rand4k_us | 0.5 (0.4..0.6) | 20.8 (6.5..44.0) | 9.8 (3.7..81.1) | 24.4 (15.0..37.6) | 4.0 (2.4..54.8) |
| image_seq1_us | 489.5 (433.3..592.0) | 4951.6 (3009.7..9416.2) | 9677.6 (7245.9..11114.5) | 7037.5 (5953.0..7980.7) | 9561.6 (4479.7..12345.2) |
| image_seq2_us | 397.9 (369.9..427.5) | 3464.2 (1025.7..7786.8) | 8090.4 (1496.1..8323.6) | 2299.9 (1475.6..3888.4) | 1326.2 (640.8..12988.1) |
| tmp_page0_us | 0.5 (0.4..0.6) | 16.3 (8.4..26.9) | 3.6 (3.3..10.9) | 19.2 (14.6..36.3) | 3.1 (2.9..3.6) |
| tmp_rand4k_us | 0.6 (0.5..1.0) | 9.9 (6.2..24.1) | 4.1 (3.5..4.7) | 28.6 (15.2..34.5) | 3.4 (3.2..5.1) |
| tmp_seq1_us | 457.4 (402.0..811.8) | 5133.2 (2033.4..6694.4) | 1179.8 (759.5..1391.7) | 2790.8 (1497.2..3544.9) | 950.9 (676.9..1609.0) |
| tmp_seq2_us | 433.3 (397.0..816.2) | 6154.2 (999.9..8473.0) | 1113.3 (786.1..1545.0) | 3509.4 (1446.9..4209.9) | 775.9 (597.6..1332.4) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- direct (pass 2, load average 39.48 31.54 44.14)
adapter read_blob_range 64 KiB (us): 1.7 (min 1.4, max 12.8)
| 4 KiB | 9.9 (min 7.9, max 14.4) | 1.3 (min 1.1, max 2.0) | 2.7 (min 1.2, max 5.3) |
| 1024 KiB | 82.5 (min 53.1, max 120.3) | 28.6 (min 23.8, max 52.5) | 44.0 (min 38.6, max 60.3) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 4.8 (4.5..17.8) | 3.0 (2.3..3.5) | 22.8 (14.1..32.0) | 2.9 (2.7..2.9) |
| getppid_us | 0.1 (0.1..0.2) | 1.5 (0.5..11.4) | 2.2 (1.8..3.3) | 26.2 (24.5..29.3) | 2.4 (2.2..2.6) |
| image_page0_us | 0.4 (0.4..0.6) | 7.9 (6.6..22.7) | 4.0 (3.7..4.3) | 32.9 (21.4..36.4) | 3.7 (3.2..4.3) |
| image_rand4k_us | 0.5 (0.4..0.6) | 8.2 (7.5..27.4) | 4.1 (3.5..42.2) | 36.0 (18.9..37.4) | 4.3 (4.0..4.5) |
| image_seq1_us | 584.1 (439.5..674.2) | 4322.1 (2482.9..10202.8) | 1277.9 (986.5..8015.0) | 3743.0 (3094.8..3878.3) | 1607.5 (1177.2..2211.1) |
| image_seq2_us | 433.3 (409.7..531.3) | 1557.8 (709.2..5495.2) | 1115.0 (661.7..7746.6) | 3414.5 (1674.7..3970.6) | 1430.4 (965.7..1663.4) |
| tmp_page0_us | 0.5 (0.4..0.5) | 8.1 (6.8..23.3) | 3.0 (2.4..3.9) | 32.8 (14.8..33.8) | 3.2 (2.9..3.9) |
| tmp_rand4k_us | 0.5 (0.4..0.9) | 9.7 (5.9..21.6) | 3.4 (3.1..4.7) | 33.5 (17.3..35.2) | 3.1 (2.9..4.9) |
| tmp_seq1_us | 492.1 (346.6..631.2) | 2009.0 (1030.8..2618.7) | 1030.4 (841.5..1369.7) | 3330.8 (1275.0..3716.9) | 739.6 (738.7..1534.2) |
| tmp_seq2_us | 448.0 (346.1..7349.5) | 969.1 (564.8..5753.9) | 1079.8 (809.6..1421.2) | 3323.0 (1777.8..3834.9) | 683.9 (654.3..1481.7) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- before (pass 2, load average 37.84 31.33 44.01)
adapter read_blob_range 64 KiB (us): 7.1 (min 6.8, max 12.5)
| 4 KiB | 108.4 (min 80.6, max 138.6) | 0.9 (min 0.6, max 1.5) | 2.9 (min 1.6, max 5.6) |
| 1024 KiB | 1140.9 (min 808.3, max 1581.5) | 57.7 (min 43.9, max 112.8) | 49.8 (min 41.0, max 92.0) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 8.3 (3.2..43.1) | 2.9 (2.5..3.4) | 16.3 (15.0..31.5) | 3.2 (2.6..3.7) |
| getppid_us | 0.1 (0.1..0.1) | 1.7 (0.5..10.4) | 2.3 (2.1..3.1) | 13.8 (12.9..31.4) | 2.4 (2.2..2.6) |
| image_page0_us | 0.5 (0.4..0.5) | 9.7 (8.1..19.8) | 3.5 (2.6..4.4) | 32.5 (20.3..35.0) | 3.7 (3.1..68.2) |
| image_rand4k_us | 0.6 (0.4..0.7) | 14.3 (7.1..23.0) | 4.2 (2.6..4.3) | 32.1 (18.9..36.1) | 3.8 (3.1..96.0) |
| image_seq1_us | 524.6 (428.8..587.3) | 1869.7 (1808.4..10284.7) | 9533.3 (7029.9..10372.2) | 7555.7 (7098.4..8656.3) | 9837.2 (8012.0..10169.7) |
| image_seq2_us | 426.8 (316.6..562.0) | 2486.4 (1672.8..4675.1) | 1403.8 (894.7..1732.1) | 3101.4 (1730.6..3917.2) | 1329.9 (889.3..8444.4) |
| tmp_page0_us | 0.4 (0.4..0.5) | 18.3 (6.9..28.9) | 2.9 (2.6..3.8) | 28.0 (16.8..31.6) | 3.4 (2.8..30.2) |
| tmp_rand4k_us | 0.4 (0.4..0.7) | 18.1 (5.4..29.3) | 3.8 (2.5..4.1) | 32.1 (16.7..36.6) | 3.9 (2.9..90.5) |
| tmp_seq1_us | 437.4 (388.9..513.4) | 2864.2 (1919.2..5927.3) | 857.7 (731.8..1536.5) | 3332.1 (1763.4..3793.9) | 1139.9 (859.1..7989.7) |
| tmp_seq2_us | 397.9 (335.5..560.9) | 2629.0 (977.6..5649.7) | 733.3 (708.6..1271.3) | 3383.3 (2144.7..4067.1) | 1252.9 (783.3..7745.4) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- direct (pass 3, load average 36.17 31.09 43.86)
adapter read_blob_range 64 KiB (us): 1.5 (min 1.4, max 13.8)
| 4 KiB | 11.1 (min 7.0, max 14.6) | 1.5 (min 1.5, max 2.0) | 3.2 (min 1.8, max 5.7) |
| 1024 KiB | 97.0 (min 75.1, max 198.6) | 38.3 (min 32.6, max 85.5) | 51.1 (min 36.9, max 63.0) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 5.1 (4.3..8.0) | 2.9 (2.1..3.4) | 27.9 (13.5..32.4) | 2.6 (2.1..3.1) |
| getppid_us | 0.1 (0.1..0.1) | 1.4 (0.5..2.5) | 2.1 (1.7..3.2) | 20.8 (12.5..30.0) | 2.0 (1.8..2.3) |
| image_page0_us | 0.5 (0.4..0.5) | 7.8 (6.1..13.5) | 4.3 (4.0..5.2) | 32.7 (20.9..36.6) | 3.6 (3.5..4.8) |
| image_rand4k_us | 0.6 (0.5..0.6) | 16.2 (8.2..58.0) | 4.5 (4.0..5.1) | 33.5 (28.3..35.1) | 4.2 (3.8..4.9) |
| image_seq1_us | 495.1 (483.9..565.9) | 2401.9 (1221.2..3203.8) | 1593.1 (935.4..1735.9) | 3900.2 (3491.5..4873.8) | 1309.8 (883.4..1696.2) |
| image_seq2_us | 436.5 (432.3..479.3) | 2672.2 (1369.2..5411.3) | 1291.7 (871.9..1406.1) | 3488.4 (2686.3..3748.7) | 1127.3 (810.5..1570.3) |
| tmp_page0_us | 0.5 (0.4..0.5) | 10.3 (5.5..12.5) | 3.3 (2.1..4.4) | 28.2 (16.5..34.8) | 2.4 (2.2..6.2) |
| tmp_rand4k_us | 0.6 (0.5..0.7) | 10.9 (8.5..12.1) | 3.5 (2.6..4.4) | 31.7 (29.3..36.1) | 2.6 (2.4..3.9) |
| tmp_seq1_us | 507.4 (480.8..604.6) | 3215.3 (1757.5..3478.9) | 1278.1 (846.4..1642.5) | 3782.1 (1573.4..4469.6) | 844.7 (664.9..1170.6) |
| tmp_seq2_us | 471.6 (423.2..516.3) | 2904.9 (1684.0..7357.0) | 1024.9 (751.6..1165.6) | 3250.4 (1424.7..4003.8) | 725.2 (664.7..1361.4) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- before (pass 3, load average 35.36 31.01 43.77)
adapter read_blob_range 64 KiB (us): 6.5 (min 5.1, max 14.4)
| 4 KiB | 91.7 (min 71.8, max 164.6) | 0.7 (min 0.5, max 1.2) | 2.3 (min 1.1, max 5.2) |
| 1024 KiB | 890.3 (min 803.4, max 1208.1) | 54.3 (min 42.4, max 78.3) | 41.5 (min 37.7, max 57.7) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.2) | 4.4 (3.4..6.0) | 2.7 (2.6..2.7) | 31.6 (31.0..32.5) | 2.2 (2.1..3.1) |
| getppid_us | 0.1 (0.1..0.1) | 0.5 (0.5..1.3) | 2.2 (2.0..2.2) | 28.4 (28.2..28.8) | 2.0 (1.7..2.6) |
| image_page0_us | 0.4 (0.4..0.4) | 6.4 (5.8..9.5) | 3.0 (2.7..3.3) | 32.4 (31.2..32.9) | 2.3 (2.2..2.5) |
| image_rand4k_us | 0.4 (0.4..0.5) | 9.3 (6.0..12.4) | 3.2 (2.6..3.4) | 32.6 (31.7..34.8) | 2.6 (2.4..3.0) |
| image_seq1_us | 454.3 (405.0..473.7) | 1967.7 (1702.1..5365.5) | 8777.7 (7685.2..9459.7) | 7904.3 (7673.3..8350.1) | 8042.7 (6805.3..9173.4) |
| image_seq2_us | 350.5 (332.0..393.0) | 2338.8 (665.0..4123.6) | 918.3 (670.7..1255.0) | 3495.3 (3455.3..3841.1) | 895.1 (732.5..1122.9) |
| tmp_page0_us | 0.4 (0.4..0.5) | 7.7 (4.8..8.9) | 2.8 (2.7..3.0) | 32.1 (31.0..33.8) | 2.2 (2.1..3.0) |
| tmp_rand4k_us | 0.5 (0.4..0.5) | 7.4 (6.7..9.8) | 3.1 (2.6..3.4) | 32.4 (31.0..32.7) | 2.7 (2.1..3.6) |
| tmp_seq1_us | 372.5 (336.6..427.4) | 2174.2 (969.8..7423.8) | 1130.7 (718.1..1475.5) | 3565.9 (3082.3..3704.6) | 957.9 (641.0..1097.7) |
| tmp_seq2_us | 361.4 (322.5..403.3) | 2562.4 (562.3..7227.2) | 1095.3 (619.3..1215.9) | 3470.3 (3177.7..3789.9) | 865.6 (625.7..1078.2) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- fdcache (pass 3, load average 33.89 30.77 43.62)
adapter read_blob_range 64 KiB (us): 1.8 (min 1.0, max 16.5)
| 4 KiB | 72.5 (min 58.1, max 145.5) | 0.7 (min 0.5, max 1.7) | 2.4 (min 1.1, max 4.8) |
| 1024 KiB | 873.2 (min 692.5, max 1245.9) | 55.4 (min 42.4, max 75.0) | 40.6 (min 34.1, max 52.0) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.2) | 4.3 (3.7..5.5) | 2.5 (2.2..3.3) | 34.1 (31.7..35.8) | 2.6 (2.1..3.2) |
| getppid_us | 0.1 (0.1..0.1) | 1.6 (0.5..1.9) | 2.6 (1.9..2.8) | 31.8 (30.2..35.2) | 2.3 (1.7..2.6) |
| image_page0_us | 0.4 (0.4..0.5) | 8.2 (7.6..11.9) | 2.9 (2.6..4.1) | 34.2 (32.9..36.3) | 3.0 (2.4..3.6) |
| image_rand4k_us | 0.4 (0.4..0.5) | 7.9 (6.8..11.9) | 3.3 (2.5..3.4) | 34.7 (20.3..36.8) | 3.1 (2.4..4.0) |
| image_seq1_us | 452.2 (426.6..584.0) | 2551.3 (2141.1..7250.9) | 8919.5 (4626.7..9443.9) | 7211.0 (4608.9..9545.8) | 6069.3 (5748.4..7731.6) |
| image_seq2_us | 398.5 (371.2..459.9) | 1661.7 (1390.5..5597.2) | 889.3 (695.0..1206.8) | 3659.2 (1827.8..4782.5) | 1028.5 (770.8..1447.3) |
| tmp_page0_us | 0.4 (0.4..0.5) | 9.0 (5.9..16.4) | 2.7 (2.1..3.6) | 35.3 (32.0..38.9) | 2.7 (2.2..3.4) |
| tmp_rand4k_us | 0.4 (0.4..0.5) | 10.2 (6.8..14.3) | 2.9 (2.1..3.6) | 33.8 (32.4..37.0) | 3.1 (2.5..3.4) |
| tmp_seq1_us | 396.8 (372.4..515.9) | 1840.0 (1046.1..2257.9) | 785.4 (661.2..1203.9) | 3602.7 (3319.3..4823.0) | 1112.8 (661.3..1421.7) |
| tmp_seq2_us | 394.1 (328.6..488.6) | 2357.2 (826.5..6803.0) | 683.9 (596.0..1190.8) | 3563.8 (3231.2..4123.4) | 1016.9 (718.8..1263.6) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- before (pass 4, load average 33.25 30.69 43.53)
adapter read_blob_range 64 KiB (us): 6.6 (min 5.4, max 14.9)
| 4 KiB | 106.3 (min 89.7, max 161.4) | 0.9 (min 0.5, max 2.6) | 3.0 (min 2.0, max 4.5) |
| 1024 KiB | 1158.9 (min 918.2, max 1422.5) | 65.6 (min 48.2, max 218.5) | 47.4 (min 39.7, max 81.9) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.3 (0.2..0.3) | 5.4 (4.7..9.8) | 3.4 (3.3..3.8) | 35.5 (18.8..40.3) | 3.1 (2.7..3.9) |
| getppid_us | 0.1 (0.1..0.2) | 1.1 (0.7..2.4) | 2.7 (2.2..3.0) | 31.9 (19.0..34.5) | 2.5 (2.1..2.8) |
| image_page0_us | 0.5 (0.4..0.5) | 9.5 (7.7..23.9) | 4.0 (3.5..4.8) | 34.9 (20.6..38.8) | 3.9 (3.4..4.8) |
| image_rand4k_us | 0.5 (0.4..0.6) | 13.6 (8.9..22.1) | 3.8 (3.4..4.6) | 37.1 (29.1..39.5) | 4.1 (3.5..4.6) |
| image_seq1_us | 613.0 (447.4..6009.0) | 6182.2 (5602.1..8171.5) | 9986.3 (8042.9..18643.9) | 8967.4 (8087.1..10238.2) | 9806.6 (9249.5..11189.9) |
| image_seq2_us | 409.1 (323.4..495.9) | 3338.2 (2370.4..4083.0) | 1262.4 (1181.4..8083.2) | 3981.5 (1985.7..4835.2) | 1283.2 (975.9..1343.0) |
| tmp_page0_us | 0.5 (0.4..0.5) | 11.2 (8.4..25.1) | 3.8 (3.4..5.1) | 34.3 (19.6..37.9) | 3.5 (3.1..3.9) |
| tmp_rand4k_us | 0.6 (0.4..0.6) | 12.4 (10.0..35.8) | 4.1 (3.6..14.9) | 28.8 (18.1..37.6) | 3.8 (3.5..4.9) |
| tmp_seq1_us | 504.0 (358.4..525.7) | 4557.1 (1534.6..6356.9) | 1405.5 (1177.2..1677.6) | 4174.9 (3255.9..4716.6) | 1308.2 (762.7..1549.0) |
| tmp_seq2_us | 439.9 (348.3..491.9) | 3906.7 (3015.7..6489.0) | 1416.7 (1181.9..1746.9) | 4133.3 (3446.2..4643.0) | 1315.4 (707.7..1774.7) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- fdcache (pass 4, load average 34.12 30.92 43.53)
adapter read_blob_range 64 KiB (us): 1.5 (min 1.3, max 12.1)
| 4 KiB | 96.0 (min 69.5, max 236.7) | 1.2 (min 0.5, max 5.6) | 4.2 (min 1.4, max 11.5) |
| 1024 KiB | 1090.0 (min 803.2, max 1340.9) | 65.9 (min 51.1, max 99.5) | 49.7 (min 35.3, max 58.5) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 5.2 (4.3..11.4) | 3.0 (2.3..3.6) | 28.7 (14.3..35.0) | 3.1 (3.0..3.4) |
| getppid_us | 0.1 (0.1..0.1) | 0.6 (0.5..6.3) | 2.4 (2.2..2.9) | 32.5 (13.6..32.8) | 2.7 (2.4..2.9) |
| image_page0_us | 0.5 (0.4..0.5) | 10.9 (7.5..20.9) | 3.7 (3.0..3.9) | 36.2 (13.9..37.5) | 3.0 (2.4..4.3) |
| image_rand4k_us | 0.5 (0.4..0.6) | 10.1 (7.8..28.1) | 4.0 (2.6..4.5) | 35.3 (14.3..37.4) | 3.8 (2.6..12.1) |
| image_seq1_us | 533.7 (497.3..619.7) | 5576.3 (3308.1..8078.9) | 9383.6 (7423.4..9833.2) | 8203.2 (6453.9..8423.0) | 8540.2 (6217.4..10395.6) |
| image_seq2_us | 449.4 (361.3..515.3) | 5831.7 (2897.1..7025.8) | 1301.9 (930.7..1641.7) | 3874.1 (1700.8..4216.5) | 893.0 (821.2..7689.9) |
| tmp_page0_us | 0.5 (0.4..0.5) | 13.6 (7.4..18.1) | 3.0 (2.4..3.9) | 32.1 (13.6..37.6) | 3.1 (2.8..3.8) |
| tmp_rand4k_us | 0.5 (0.5..0.6) | 11.5 (10.6..27.4) | 3.8 (2.9..4.7) | 36.8 (14.4..38.8) | 3.5 (2.6..4.1) |
| tmp_seq1_us | 472.7 (378.2..701.7) | 3200.1 (839.1..4818.3) | 902.7 (782.8..1365.5) | 3600.1 (1347.3..4095.5) | 967.0 (667.9..1514.9) |
| tmp_seq2_us | 440.3 (359.8..480.0) | 3583.0 (996.2..7611.2) | 794.3 (673.0..1358.7) | 3570.7 (1368.6..4019.1) | 953.7 (687.8..1640.5) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- direct (pass 4, load average 34.11 30.97 43.48)
adapter read_blob_range 64 KiB (us): 1.9 (min 1.4, max 22.9)
| 4 KiB | 12.3 (min 9.5, max 16.2) | 1.4 (min 1.3, max 2.6) | 3.5 (min 1.4, max 4.9) |
| 1024 KiB | 134.8 (min 73.6, max 344.6) | 40.1 (min 33.0, max 101.9) | 59.1 (min 46.3, max 212.3) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 6.6 (5.1..44.5) | 3.0 (2.3..3.7) | 35.1 (15.6..36.0) | 3.5 (2.4..4.1) |
| getppid_us | 0.1 (0.1..0.1) | 0.6 (0.6..0.9) | 2.4 (1.9..2.9) | 31.9 (15.5..34.0) | 2.9 (1.9..11.1) |
| image_page0_us | 0.5 (0.4..0.6) | 11.0 (5.2..22.5) | 4.2 (3.6..4.6) | 37.5 (16.5..38.2) | 4.2 (3.3..4.8) |
| image_rand4k_us | 0.6 (0.4..0.8) | 11.0 (8.9..22.6) | 4.7 (3.6..6.9) | 37.8 (17.3..38.3) | 4.3 (3.2..5.4) |
| image_seq1_us | 573.0 (429.1..666.1) | 6078.1 (1739.7..8516.0) | 1543.6 (1022.9..1554.9) | 4076.8 (2051.9..4145.9) | 1782.3 (1527.5..4290.8) |
| image_seq2_us | 475.7 (401.3..509.5) | 3922.9 (1620.9..5566.5) | 1150.2 (688.5..1530.1) | 3742.3 (1870.6..4420.7) | 1188.5 (745.8..2317.4) |
| tmp_page0_us | 0.5 (0.4..0.5) | 12.1 (9.5..95.1) | 3.1 (2.3..28.7) | 35.5 (15.5..36.5) | 3.6 (3.2..4.4) |
| tmp_rand4k_us | 0.5 (0.5..0.6) | 10.6 (9.5..59.6) | 2.9 (2.4..4.7) | 35.1 (15.9..38.0) | 4.0 (3.2..4.8) |
| tmp_seq1_us | 473.3 (433.0..583.9) | 5567.1 (4778.4..8437.2) | 777.2 (692.2..8160.0) | 3996.6 (1773.3..7652.9) | 1255.5 (919.1..1589.6) |
| tmp_seq2_us | 468.7 (419.8..637.5) | 4756.9 (1930.2..7518.6) | 729.3 (679.4..1931.9) | 3671.6 (1609.8..4113.2) | 1350.9 (808.0..1683.6) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- fdcache (pass 5, load average 33.30 30.85 43.37)
adapter read_blob_range 64 KiB (us): 1.1 (min 1.0, max 12.3)
| 4 KiB | 99.6 (min 67.5, max 132.9) | 1.2 (min 0.6, max 1.9) | 4.1 (min 1.6, max 16.0) |
| 1024 KiB | 1124.9 (min 862.4, max 1560.8) | 65.8 (min 52.3, max 93.1) | 53.9 (min 44.0, max 74.5) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.3 (0.2..0.3) | 14.7 (4.3..24.7) | 3.3 (2.7..4.3) | 16.6 (15.5..37.2) | 3.0 (2.5..3.6) |
| getppid_us | 0.1 (0.1..0.2) | 1.3 (0.6..12.6) | 2.7 (1.8..3.1) | 29.5 (14.1..30.7) | 2.7 (1.9..3.0) |
| image_page0_us | 0.5 (0.4..0.5) | 14.4 (8.0..32.8) | 3.9 (3.2..5.1) | 29.0 (14.9..36.4) | 3.5 (2.7..4.0) |
| image_rand4k_us | 0.5 (0.4..0.7) | 19.4 (7.3..30.6) | 4.5 (3.3..16.2) | 27.7 (19.5..33.0) | 3.7 (2.4..3.9) |
| image_seq1_us | 506.1 (437.9..771.2) | 4702.6 (1702.3..5302.5) | 10483.1 (5649.9..12211.9) | 8530.0 (6967.4..9137.6) | 9032.6 (4911.8..12279.4) |
| image_seq2_us | 401.1 (337.4..526.0) | 2899.1 (2178.9..7303.3) | 1327.3 (976.4..7981.0) | 3719.7 (3024.5..4402.0) | 1485.5 (880.4..2465.6) |
| tmp_page0_us | 0.5 (0.4..0.5) | 20.3 (7.5..71.3) | 3.5 (3.1..4.4) | 16.6 (16.0..33.8) | 3.3 (2.5..3.9) |
| tmp_rand4k_us | 0.6 (0.5..0.7) | 24.6 (7.0..36.8) | 3.9 (3.2..4.2) | 32.2 (15.7..37.6) | 3.7 (3.2..4.3) |
| tmp_seq1_us | 433.3 (362.7..500.4) | 3307.1 (2115.9..5919.2) | 1164.8 (937.3..2536.9) | 3343.3 (1838.2..4208.8) | 1187.1 (788.7..1523.1) |
| tmp_seq2_us | 445.0 (344.3..517.7) | 3094.3 (1698.0..6447.0) | 1117.5 (936.2..1557.7) | 3152.8 (1466.0..4827.1) | 1310.1 (709.9..1497.7) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- direct (pass 5, load average 34.15 31.07 43.38)
adapter read_blob_range 64 KiB (us): 1.7 (min 1.5, max 13.6)
| 4 KiB | 9.9 (min 6.9, max 13.2) | 1.3 (min 1.1, max 2.3) | 2.7 (min 1.4, max 14.6) |
| 1024 KiB | 84.7 (min 51.6, max 141.8) | 31.7 (min 25.1, max 63.5) | 50.1 (min 41.6, max 67.6) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 4.6 (4.3..5.8) | 2.7 (2.4..2.9) | 33.8 (32.4..35.9) | 2.6 (2.1..3.2) |
| getppid_us | 0.1 (0.1..0.2) | 1.0 (0.8..1.5) | 2.2 (1.9..2.7) | 30.5 (29.4..33.0) | 2.5 (1.9..2.6) |
| image_page0_us | 0.4 (0.4..0.4) | 8.1 (7.0..70.0) | 3.9 (3.6..4.2) | 35.1 (30.4..35.8) | 3.5 (3.1..4.3) |
| image_rand4k_us | 0.5 (0.4..0.6) | 8.3 (6.0..24.1) | 4.2 (3.2..5.0) | 35.8 (35.4..43.6) | 4.0 (3.1..5.3) |
| image_seq1_us | 469.5 (436.4..520.8) | 5348.2 (1544.4..5620.0) | 1474.3 (928.3..1588.5) | 3713.7 (3522.6..3893.7) | 1525.0 (973.7..2044.0) |
| image_seq2_us | 353.4 (326.7..455.8) | 2334.9 (1132.4..3347.7) | 1312.0 (660.4..1385.4) | 3506.7 (3388.4..5171.4) | 1213.3 (650.9..1468.7) |
| tmp_page0_us | 0.4 (0.4..0.5) | 8.2 (6.8..10.7) | 2.8 (2.5..3.3) | 33.2 (32.5..34.9) | 2.4 (2.2..3.5) |
| tmp_rand4k_us | 0.4 (0.4..0.5) | 7.5 (7.2..72.9) | 3.0 (2.4..3.6) | 32.6 (22.4..35.8) | 2.5 (2.3..3.7) |
| tmp_seq1_us | 375.1 (338.4..620.7) | 1406.8 (1214.1..7333.9) | 1091.4 (659.3..1344.4) | 3299.7 (1388.4..3542.5) | 736.6 (708.4..1166.1) |
| tmp_seq2_us | 365.7 (346.3..409.1) | 2746.4 (676.6..7003.8) | 1085.3 (698.5..1202.3) | 3179.4 (1222.2..4017.3) | 643.6 (578.7..1189.5) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- before (pass 5, load average 32.38 30.75 43.21)
adapter read_blob_range 64 KiB (us): 5.1 (min 4.9, max 12.8)
| 4 KiB | 83.7 (min 76.3, max 144.4) | 0.6 (min 0.5, max 1.0) | 2.1 (min 1.2, max 4.2) |
| 1024 KiB | 872.9 (min 769.2, max 1210.5) | 48.1 (min 41.3, max 75.1) | 43.9 (min 37.5, max 54.7) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 4.9 (4.5..5.5) | 2.8 (2.8..3.5) | 34.5 (32.5..36.2) | 2.8 (2.8..2.9) |
| getppid_us | 0.1 (0.1..0.1) | 0.9 (0.5..1.4) | 2.5 (2.2..2.7) | 32.1 (29.1..33.9) | 2.2 (2.1..2.4) |
| image_page0_us | 0.4 (0.4..0.4) | 9.5 (6.6..12.3) | 3.4 (2.9..3.8) | 35.0 (32.8..37.0) | 3.2 (2.3..3.5) |
| image_rand4k_us | 0.4 (0.4..0.5) | 9.3 (6.0..11.8) | 3.5 (3.2..4.1) | 36.2 (34.9..37.9) | 3.5 (2.4..3.7) |
| image_seq1_us | 473.5 (406.7..498.8) | 5031.3 (3421.7..6016.0) | 9440.6 (9362.7..9908.3) | 7813.4 (7725.4..9524.3) | 8541.7 (7995.1..10488.2) |
| image_seq2_us | 357.8 (305.9..393.8) | 4407.4 (1892.1..5857.2) | 1344.9 (1112.9..1401.7) | 3786.8 (3009.5..4067.9) | 1277.1 (723.9..1347.2) |
| tmp_page0_us | 0.4 (0.4..0.5) | 11.6 (7.6..13.2) | 3.1 (2.8..4.0) | 34.1 (31.0..36.7) | 3.0 (2.2..3.5) |
| tmp_rand4k_us | 0.5 (0.4..0.7) | 10.4 (7.1..12.5) | 3.3 (3.1..3.9) | 34.2 (32.2..37.5) | 3.1 (2.2..3.4) |
| tmp_seq1_us | 369.2 (338.0..471.5) | 4767.0 (2816.8..6839.2) | 948.3 (864.3..1226.6) | 3777.1 (3289.1..4635.4) | 1120.2 (601.7..1151.3) |
| tmp_seq2_us | 350.1 (330.0..511.6) | 3881.3 (758.2..5426.3) | 1063.8 (803.5..1242.1) | 3603.2 (2998.1..4505.5) | 917.1 (739.6..1198.2) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- direct (pass 6, load average 32.38 30.75 43.21)
adapter read_blob_range 64 KiB (us): 3.1 (min 1.9, max 19.8)
| 4 KiB | 8.8 (min 6.6, max 30.6) | 1.3 (min 1.1, max 2.5) | 2.5 (min 1.3, max 4.7) |
| 1024 KiB | 85.1 (min 51.1, max 116.2) | 30.0 (min 24.3, max 40.2) | 45.8 (min 40.1, max 58.5) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 3.5 (3.3..4.9) | 2.4 (2.0..2.7) | 31.1 (18.6..33.3) | 2.6 (2.1..2.7) |
| getppid_us | 0.1 (0.1..0.1) | 0.9 (0.6..1.6) | 2.1 (1.7..2.2) | 28.8 (25.0..29.9) | 2.1 (1.7..2.2) |
| image_page0_us | 0.4 (0.4..0.6) | 6.4 (5.7..17.9) | 3.9 (2.8..4.2) | 34.5 (33.3..36.0) | 3.0 (2.8..4.0) |
| image_rand4k_us | 0.5 (0.4..0.6) | 10.4 (5.2..12.2) | 3.3 (2.9..4.3) | 35.6 (32.1..37.1) | 3.2 (2.8..3.9) |
| image_seq1_us | 485.6 (406.2..622.4) | 4139.3 (2416.8..5836.8) | 967.1 (911.6..1492.5) | 3676.5 (3331.0..4186.4) | 1006.0 (893.1..1406.4) |
| image_seq2_us | 372.9 (337.8..520.5) | 2227.1 (1772.9..4896.6) | 726.8 (645.1..1259.0) | 3438.7 (3244.7..3711.7) | 718.3 (659.4..1113.1) |
| tmp_page0_us | 0.4 (0.3..0.5) | 7.4 (5.4..8.3) | 2.6 (2.4..2.8) | 33.0 (31.1..34.6) | 2.3 (2.1..2.8) |
| tmp_rand4k_us | 0.5 (0.4..0.6) | 7.4 (5.2..8.5) | 2.8 (2.7..2.9) | 32.9 (30.2..34.5) | 2.5 (2.2..3.1) |
| tmp_seq1_us | 442.8 (373.2..550.0) | 2324.0 (1013.2..6972.3) | 1069.7 (787.1..1193.1) | 3350.7 (3017.4..3894.2) | 829.1 (642.8..1125.5) |
| tmp_seq2_us | 402.7 (335.7..500.8) | 1215.2 (589.3..4821.7) | 1050.8 (797.5..1117.2) | 3289.8 (2792.7..4195.1) | 677.2 (604.7..1085.7) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- before (pass 6, load average 31.47 30.59 43.09)
adapter read_blob_range 64 KiB (us): 5.1 (min 4.9, max 19.5)
| 4 KiB | 142.0 (min 91.1, max 201.1) | 1.2 (min 0.6, max 1.9) | 4.8 (min 2.0, max 7.5) |
| 1024 KiB | 936.1 (min 750.5, max 1454.5) | 52.6 (min 43.2, max 78.9) | 43.5 (min 35.9, max 53.1) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 3.8 (3.2..6.1) | 2.6 (2.0..3.0) | 32.2 (30.5..32.9) | 2.7 (2.5..3.5) |
| getppid_us | 0.1 (0.1..0.1) | 0.6 (0.5..1.2) | 2.0 (1.7..2.4) | 29.9 (27.4..32.0) | 2.2 (1.8..2.8) |
| image_page0_us | 0.4 (0.4..0.5) | 8.5 (5.1..8.6) | 2.8 (2.3..4.1) | 32.3 (30.4..35.6) | 2.9 (2.5..3.1) |
| image_rand4k_us | 0.5 (0.4..0.6) | 8.2 (5.4..11.2) | 3.1 (2.8..4.5) | 32.8 (31.1..37.4) | 2.9 (2.5..3.5) |
| image_seq1_us | 452.9 (416.8..592.8) | 2768.7 (1543.1..8274.3) | 7446.9 (6789.5..9839.7) | 7166.2 (6651.6..8578.6) | 8148.3 (7691.0..9676.9) |
| image_seq2_us | 385.3 (373.3..491.0) | 2039.3 (1202.8..6626.5) | 1165.7 (740.7..1526.1) | 3723.1 (3090.2..4479.6) | 1029.3 (833.0..1187.2) |
| tmp_page0_us | 0.5 (0.4..0.6) | 7.8 (6.2..10.1) | 3.0 (2.1..3.3) | 32.1 (28.9..33.2) | 2.8 (2.2..3.6) |
| tmp_rand4k_us | 0.5 (0.4..0.6) | 6.2 (5.0..16.0) | 3.2 (2.1..3.5) | 31.6 (31.2..33.3) | 3.2 (2.1..4.0) |
| tmp_seq1_us | 395.7 (344.4..507.1) | 2644.7 (1153.1..4913.8) | 1016.4 (908.1..1531.6) | 3291.9 (2950.6..3516.5) | 1129.4 (651.2..1414.8) |
| tmp_seq2_us | 400.0 (360.0..489.3) | 2109.5 (582.9..2775.0) | 1017.0 (954.0..1404.6) | 3219.7 (2951.4..3487.4) | 1008.7 (653.4..1319.7) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
--- fdcache (pass 6, load average 29.59 30.22 42.90)
adapter read_blob_range 64 KiB (us): 1.0 (min 1.0, max 13.3)
| 4 KiB | 68.1 (min 62.1, max 183.1) | 0.6 (min 0.5, max 1.3) | 2.1 (min 1.4, max 4.0) |
| 1024 KiB | 711.4 (min 648.9, max 1090.1) | 48.9 (min 40.6, max 69.8) | 37.4 (min 34.2, max 40.9) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 3.9 (3.3..5.8) | 2.8 (2.0..3.0) | 30.0 (22.8..34.3) | 2.5 (2.3..3.0) |
| getppid_us | 0.1 (0.1..0.2) | 1.3 (0.5..1.6) | 2.3 (1.8..2.7) | 31.3 (18.4..32.9) | 2.2 (1.7..3.0) |
| image_page0_us | 0.4 (0.4..0.5) | 5.9 (4.6..7.7) | 3.0 (2.3..3.8) | 32.9 (30.7..35.3) | 3.0 (2.8..12.8) |
| image_rand4k_us | 0.5 (0.4..0.8) | 6.3 (4.3..8.0) | 3.3 (2.5..3.8) | 31.6 (28.5..33.5) | 3.3 (2.9..5.9) |
| image_seq1_us | 474.3 (399.8..565.0) | 4814.0 (1867.3..6190.2) | 5866.1 (3959.1..8526.1) | 7050.2 (6164.0..7260.2) | 7556.2 (4777.0..11135.0) |
| image_seq2_us | 375.8 (360.9..519.3) | 1294.2 (626.3..3345.2) | 1176.8 (762.7..1488.6) | 3218.6 (3055.3..3657.5) | 1097.9 (792.2..6490.0) |
| tmp_page0_us | 0.4 (0.3..0.5) | 5.8 (4.6..9.2) | 2.4 (2.1..3.2) | 31.6 (21.4..33.9) | 2.9 (2.5..3.6) |
| tmp_rand4k_us | 0.4 (0.4..0.6) | 6.2 (5.1..10.7) | 3.1 (2.1..3.2) | 33.7 (29.7..35.0) | 3.2 (2.7..13.9) |
| tmp_seq1_us | 387.3 (341.1..564.1) | 2241.0 (1589.9..4790.9) | 677.6 (639.2..1261.2) | 3076.5 (2692.4..3599.3) | 1027.8 (761.5..1437.4) |
| tmp_seq2_us | 348.7 (329.8..525.5) | 1694.4 (583.0..4659.7) | 707.3 (585.6..1071.0) | 3126.6 (2809.0..3402.0) | 950.6 (666.7..1299.9) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
```

</details>

### Re-run on `main` after #273 merged (direction check, not the measurement)

Same command, two interleaved pairs (`before`, `direct`, then `direct`, `before`), binaries built at `b3f18eec`
(`before`) and at the code of `3f53400a` (`direct`; built from the commit that first added this record, which
changes only this file) on top of `main` at `71412487`.
The 1-minute load average was 43.6 to 48.5 (5-minute 58-60), heavier than the six-pass session, and the first `direct`
invocation ran during a contention burst (`getppid` 3.7 us against 1.1-1.2 us in the other three). The direction holds:
first 4 MiB pass on systrap `before` 13,569 and 11,500 us against `direct` 4,213 and 3,224 us (warden CLI 13,272 and
14,529 against 6,284 and 1,848; ptrace 8,258 and 9,210 against 2,531 and 3,938); adapter 64 KiB fetch 9.8 and 6.5 us
against 1.6 and 1.6 us; first 1 MiB `pread` through ExtentFs 1,414 and 1,354 us against 117 and 125 us. Warm and per-call
numbers are inside the contention noise in this re-run (they moved the same way for `/tmp`, which the change does not
touch) and decide nothing.

<details><summary>Raw output of the re-run (per-run lines elided)</summary>

```text
=== before 22:48:22 loadavg 44.58 59.78 51.77 42/1285 485424
adapter read_blob_range 64 KiB (us): 9.8 (min 6.6, max 94.2)
| 4 KiB | 131.6 (min 107.7, max 862.4) | 1.2 (min 0.7, max 2.7) | 4.4 (min 2.4, max 7.0) |
| 1024 KiB | 1414.1 (min 1148.0, max 3889.1) | 118.5 (min 67.0, max 264.2) | 92.9 (min 59.8, max 152.7) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 9.6 (5.9..222.5) | 3.9 (3.4..9.9) | 35.3 (16.2..55.8) | 4.3 (2.7..133.9) |
| getppid_us | 0.1 (0.1..4.2) | 1.6 (1.1..142.3) | 1.2 (0.5..2.8) | 32.6 (14.7..39.4) | 0.9 (0.8..1.1) |
| image_page0_us | 0.6 (0.4..7.4) | 19.4 (11.9..566.7) | 4.1 (3.5..181.0) | 27.4 (18.7..43.7) | 4.1 (3.8..90.8) |
| image_rand4k_us | 0.8 (0.5..1.7) | 19.9 (12.4..482.7) | 5.6 (4.1..168.4) | 34.1 (25.1..39.9) | 6.8 (4.9..160.7) |
| image_seq1_us | 563.5 (527.2..677.3) | 7384.5 (1954.8..50964.3) | 13569.0 (9879.7..19663.7) | 8258.0 (7162.0..10060.8) | 13271.7 (11251.9..39256.7) |
| image_seq2_us | 502.6 (415.5..608.0) | 6522.1 (2284.7..21956.4) | 1795.7 (856.3..11576.7) | 3865.7 (1873.0..4864.4) | 2180.1 (1183.4..15792.0) |
| tmp_page0_us | 0.4 (0.4..0.5) | 28.7 (15.4..72.7) | 5.8 (3.3..16.6) | 26.6 (19.0..39.6) | 5.3 (3.8..90.8) |
| tmp_rand4k_us | 0.6 (0.5..6.0) | 18.4 (15.2..494.1) | 6.1 (4.4..85.1) | 34.0 (19.0..39.6) | 5.3 (3.8..118.3) |
| tmp_seq1_us | 577.8 (449.5..611.3) | 8883.6 (5787.0..44653.6) | 1707.2 (670.8..15925.1) | 5158.1 (1950.0..12484.3) | 1749.6 (1321.7..8427.1) |
| tmp_seq2_us | 527.4 (389.3..627.3) | 3849.8 (2973.3..33349.5) | 1563.8 (702.4..17455.4) | 2277.8 (1573.9..4299.9) | 1436.0 (990.6..9662.5) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
=== direct 22:48:35 loadavg 48.50 60.16 51.98 21/1131 492828
adapter read_blob_range 64 KiB (us): 1.6 (min 1.4, max 15.1)
| 4 KiB | 11.9 (min 8.3, max 60.1) | 1.5 (min 1.2, max 10.4) | 3.4 (min 2.6, max 5.4) |
| 1024 KiB | 116.9 (min 76.2, max 188.8) | 41.0 (min 32.4, max 70.0) | 62.8 (min 53.4, max 172.1) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.3 (0.3..0.8) | 24.5 (18.0..27.1) | 8.9 (5.0..213.9) | 18.2 (15.0..26.5) | 6.3 (3.3..139.0) |
| getppid_us | 0.1 (0.1..0.2) | 15.3 (2.5..33.4) | 3.7 (1.8..153.8) | 15.4 (12.9..20.6) | 2.7 (1.2..19.2) |
| image_page0_us | 0.5 (0.4..1.1) | 29.6 (14.7..41.2) | 57.4 (9.7..124.2) | 20.1 (17.7..25.6) | 10.2 (5.9..41.4) |
| image_rand4k_us | 0.6 (0.5..0.6) | 31.0 (29.4..42.1) | 52.3 (13.7..178.9) | 23.2 (19.8..27.9) | 19.2 (6.2..78.9) |
| image_seq1_us | 673.0 (622.1..1044.6) | 3731.0 (1940.0..5442.3) | 4213.2 (2287.2..8972.1) | 2530.8 (1928.3..5813.7) | 6284.0 (3529.8..14811.1) |
| image_seq2_us | 533.3 (436.5..640.4) | 3482.3 (1700.6..5925.2) | 2858.9 (1269.0..12267.4) | 2205.4 (1745.0..2790.6) | 3024.1 (960.5..8774.1) |
| tmp_page0_us | 0.6 (0.4..1.0) | 29.8 (26.3..57.8) | 22.2 (5.3..235.5) | 18.3 (14.8..27.5) | 7.5 (4.2..122.0) |
| tmp_rand4k_us | 0.7 (0.7..3.0) | 33.9 (24.4..37.6) | 63.6 (8.2..178.5) | 20.2 (19.3..28.9) | 9.1 (5.1..53.6) |
| tmp_seq1_us | 592.4 (487.6..1200.6) | 3143.6 (1888.1..4019.2) | 7722.1 (2511.6..8524.8) | 2326.1 (1710.8..8163.6) | 1904.4 (1017.4..9305.0) |
| tmp_seq2_us | 578.5 (428.9..693.4) | 2199.2 (2014.6..3361.4) | 7807.4 (971.0..10462.1) | 4370.9 (1812.2..5580.5) | 1652.0 (1161.9..2242.1) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
=== direct 22:48:56 loadavg 44.45 58.53 51.63 55/1205 500981
adapter read_blob_range 64 KiB (us): 1.6 (min 1.5, max 14.7)
| 4 KiB | 12.7 (min 9.5, max 18.1) | 1.4 (min 1.2, max 1.8) | 3.5 (min 2.0, max 6.5) |
| 1024 KiB | 124.8 (min 74.4, max 322.9) | 40.3 (min 33.1, max 110.2) | 74.5 (min 49.4, max 195.9) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.2 (0.2..0.3) | 6.9 (4.5..23.9) | 4.1 (2.8..5.6) | 33.2 (15.8..34.1) | 3.6 (3.4..4.4) |
| getppid_us | 0.1 (0.1..0.2) | 1.0 (0.6..4.1) | 1.1 (0.5..2.2) | 29.9 (17.6..32.9) | 1.1 (0.6..1.7) |
| image_page0_us | 0.5 (0.4..0.5) | 11.0 (8.7..23.5) | 5.9 (3.6..37.9) | 37.0 (36.1..41.3) | 5.6 (3.7..5.9) |
| image_rand4k_us | 0.5 (0.5..0.7) | 12.9 (9.5..40.5) | 5.3 (4.5..110.5) | 38.2 (27.7..40.8) | 5.4 (4.2..6.4) |
| image_seq1_us | 612.3 (485.7..938.2) | 3158.6 (2320.8..5767.8) | 3224.1 (1078.5..9150.8) | 3938.1 (3811.1..5241.4) | 1847.5 (1309.5..4244.1) |
| image_seq2_us | 450.4 (331.6..526.2) | 3887.2 (1191.8..6872.1) | 957.7 (765.8..10975.7) | 3566.0 (2026.5..3877.9) | 1019.2 (804.6..1794.5) |
| tmp_page0_us | 0.5 (0.4..0.5) | 13.5 (11.7..19.6) | 3.7 (3.5..6.1) | 35.3 (18.1..36.0) | 3.7 (3.5..4.6) |
| tmp_rand4k_us | 0.6 (0.4..0.9) | 15.3 (10.5..20.2) | 5.3 (2.9..5.6) | 34.3 (17.8..36.5) | 4.0 (3.5..6.6) |
| tmp_seq1_us | 458.5 (428.9..662.6) | 6154.3 (1702.3..7802.9) | 1256.3 (834.6..1766.0) | 3532.2 (3452.1..3892.2) | 1000.2 (829.7..1582.7) |
| tmp_seq2_us | 428.7 (393.0..564.2) | 4718.1 (2670.9..7844.1) | 911.5 (757.3..1678.2) | 3769.8 (3288.1..4619.2) | 1035.6 (683.0..1488.6) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
=== before 22:49:01 loadavg 43.64 57.90 51.50 19/1155 503453
adapter read_blob_range 64 KiB (us): 6.5 (min 6.2, max 101.9)
| 4 KiB | 130.4 (min 105.5, max 167.7) | 1.2 (min 0.5, max 2.8) | 3.6 (min 2.8, max 5.9) |
| 1024 KiB | 1353.6 (min 1116.0, max 4224.4) | 97.3 (min 64.8, max 202.5) | 74.4 (min 57.9, max 80.8) |
| metric | native | runsc | systrap | ptrace | warden-cli |
| devzero_read4k_us | 0.3 (0.2..0.4) | 19.8 (6.6..44.3) | 5.0 (3.0..14.9) | 27.4 (17.7..37.1) | 5.2 (3.2..16.0) |
| getppid_us | 0.2 (0.1..0.4) | 8.6 (0.7..15.9) | 1.1 (0.5..1.4) | 23.3 (17.5..31.8) | 0.9 (0.6..3.7) |
| image_page0_us | 0.5 (0.4..2.6) | 23.5 (10.3..24.9) | 4.8 (2.7..30.2) | 21.7 (15.9..38.0) | 3.7 (3.1..7.7) |
| image_rand4k_us | 0.6 (0.5..0.9) | 28.1 (16.8..58.3) | 4.5 (3.1..41.1) | 20.4 (16.6..38.2) | 7.0 (3.8..121.9) |
| image_seq1_us | 609.9 (534.8..682.8) | 7399.5 (4152.4..11180.0) | 11500.0 (9418.3..25793.4) | 9209.8 (8228.9..12252.0) | 14528.9 (9041.3..15119.4) |
| image_seq2_us | 463.1 (433.0..923.6) | 4294.4 (1797.9..7150.5) | 1420.7 (960.4..12931.7) | 2221.6 (1812.2..3799.3) | 1735.3 (1227.5..8574.1) |
| tmp_page0_us | 0.5 (0.4..3.4) | 26.4 (13.1..45.5) | 3.7 (3.1..8.7) | 27.2 (18.7..37.4) | 6.0 (3.6..9.0) |
| tmp_rand4k_us | 0.8 (0.6..2.9) | 28.3 (11.0..57.2) | 4.6 (3.0..6.3) | 27.3 (16.7..36.7) | 4.0 (3.7..59.6) |
| tmp_seq1_us | 593.0 (476.2..694.9) | 6367.6 (1025.1..10016.2) | 1875.2 (647.9..10711.9) | 1882.8 (1786.4..4239.5) | 2527.9 (1013.9..12409.3) |
| tmp_seq2_us | 509.2 (466.7..625.0) | 4339.4 (1931.9..7172.4) | 1297.5 (849.2..9974.2) | 2038.4 (1841.0..3750.0) | 1207.2 (805.1..9362.2) |
| warden_faults | - | - | 5.0 (5.0..5.0) | 5.0 (5.0..5.0) | - |
| warden_syscalls | - | - | 12443.0 (12443.0..12443.0) | 12443.0 (12443.0..12443.0) | - |
```

</details>

---

## Pre-started Warden Pool vs Fresh Spawn (M3 Decision 2)

Head-to-head comparison of **fresh `rvisor-warden` process spawn** vs **pre-started idle `rvisor-warden` pool** (process already spawned, `--control-socket` listening, `Hello`/`HelloAck` negotiated, `QueryStatus -> Idle` verified) over the real `--control-socket` wire v2 protocol (`rvisor-warden-control` / `rvisor-protocol`), interleaved in the same invocation across 20 trials per mode (after 2 discarded warm-up trials per mode) for both:
- **Scenario A — Cold boot (`StartColdBoot -> Ready -> Exited`):** minimal static x86-64 ELF64 guest that writes 1 byte (`"!"`) to stdout and calls `exit_group(0)`. Fresh trials also break out `(a)` process spawn + socket bind (`100 us` connect poll), `(b)` wire `Hello`/`HelloAck` handshake, and `(c)` `StartColdBoot -> Ready`.
- **Scenario B — Clone restore (`StartFromManifest(Clone) -> Ready -> Exited`):** live `Fork` (`FS_AND_MEMORY`) snapshot of a 4 MiB (1,024 touched anonymous pages, `4,208,500 B` = `4.01 MiB` committed) static x86-64 guest stored in a local `LocalDirStore` (`--blob-dir`). After restore, the guest exits its `CLOCK_REALTIME` wait loop immediately, verifies page 0's canary, and calls `exit_group(0)`.
- **Scenario C — Idle pool memory cost:** `/proc/<pid>/smaps_rollup` (`Rss`, `Pss`, `Pss_Anon`, `Private_Dirty`) sampled across 10 simultaneously alive idle pre-started `rvisor-warden` processes.

- **Command:** `cargo build --release --bin rvisor-warden && timeout 240 cargo bench -p rvisor-warden --bench warden_spawn_vs_pool` (run 3 times back-to-back)
- **Commit:** `a51b8051f27ee8ccb32c9feff48ada0243ee5ed3` (`a51b8051`, all 3 runs, zero code diff)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`rvisor-warden`) + `bench` profile (`opt-level = 3`)
- **Platform backend:** `auto` default on x86-64 (`SeccompTrapPlatform`)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL2, **Linux `6.18.58.1-microsoft-standard-WSL2`**
- **Host load:** 1-minute load average `4.15 -> 3.52` (Run 1), `3.52 -> 3.23` (Run 2), `3.23 -> 2.97` (Run 3) on 32 hardware threads
- **Exit status:** `0` for all 3 runs

### Raw Output (Commit `a51b8051`, Run 1 of 3)

```text
=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===
binary=rvisor-warden  platform=auto (default)  trials=20  warmup=2  connect_poll=100us

=== Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.325 | 3.962 | 5.701 | 5.827 |
|   (a) spawn + socket bind | 0.795 | 0.742 | 1.033 | 1.102 |
|   (b) wire Hello handshake | 0.248 | 0.177 | 1.233 | 1.243 |
|   (c) Start -> Ready | 3.216 | 2.948 | 3.676 | 3.689 |
| Pooled (idle): Start -> Ready | 3.264 | 2.877 | 3.609 | 3.652 |
| Fresh: total request -> Exited | 7.532 | 6.952 | 8.692 | 8.839 |
| Pooled (idle): Start -> Exited | 6.388 | 5.675 | 6.909 | 7.361 |
Delta (Fresh - Pooled) at p50: Ready = +1.061 ms (+24.5%), Exited = +1.144 ms (+15.2%)

Scenario B template snapshot committed: bytes_written=4208500 (4.01 MiB)

=== Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.110 | 3.957 | 5.277 | 5.472 |
|   (a) spawn + socket bind | 0.773 | 0.699 | 1.012 | 1.031 |
|   (b) wire Hello handshake | 0.281 | 0.166 | 1.221 | 1.266 |
|   (c) Start -> Ready | 3.042 | 2.919 | 3.356 | 3.370 |
| Pooled (idle): Start -> Ready | 3.123 | 2.923 | 3.412 | 4.906 |
| Fresh: total request -> Exited | 8.003 | 7.536 | 9.463 | 10.913 |
| Pooled (idle): Start -> Exited | 7.023 | 6.475 | 7.793 | 9.173 |
Delta (Fresh - Pooled) at p50: Ready = +0.987 ms (+24.0%), Exited = +0.981 ms (+12.3%)

=== Scenario C: Idle Pool Memory (10 simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ===
| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |
|---|---:|---:|---:|
| Rss | 3540.0 | 3408..3604 | 34.43 (non-additive) |
| Pss | 508.5 | 479..555 | 4.99 |
| Pss_Anon | 304.0 | 300..304 | 2.96 |
| Private_Dirty | 304.0 | 300..304 | 2.96 |
```

### Raw Output (Commit `a51b8051`, Run 2 of 3)

```text
=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===
binary=rvisor-warden  platform=auto (default)  trials=20  warmup=2  connect_poll=100us

=== Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.483 | 3.934 | 5.638 | 5.663 |
|   (a) spawn + socket bind | 0.908 | 0.741 | 1.049 | 1.145 |
|   (b) wire Hello handshake | 0.222 | 0.136 | 1.251 | 1.285 |
|   (c) Start -> Ready | 3.235 | 3.009 | 3.464 | 3.540 |
| Pooled (idle): Start -> Ready | 3.260 | 3.014 | 3.570 | 3.914 |
| Fresh: total request -> Exited | 7.687 | 6.884 | 8.955 | 9.425 |
| Pooled (idle): Start -> Exited | 6.450 | 6.020 | 7.207 | 7.245 |
Delta (Fresh - Pooled) at p50: Ready = +1.222 ms (+27.3%), Exited = +1.237 ms (+16.1%)

Scenario B template snapshot committed: bytes_written=4208500 (4.01 MiB)

=== Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.400 | 3.975 | 5.453 | 5.888 |
|   (a) spawn + socket bind | 0.979 | 0.748 | 1.051 | 1.095 |
|   (b) wire Hello handshake | 0.254 | 0.147 | 1.228 | 1.239 |
|   (c) Start -> Ready | 3.096 | 2.944 | 3.554 | 3.582 |
| Pooled (idle): Start -> Ready | 3.184 | 2.864 | 3.402 | 3.792 |
| Fresh: total request -> Exited | 8.369 | 7.455 | 8.907 | 9.413 |
| Pooled (idle): Start -> Exited | 6.800 | 6.351 | 7.389 | 7.614 |
Delta (Fresh - Pooled) at p50: Ready = +1.215 ms (+27.6%), Exited = +1.570 ms (+18.8%)

=== Scenario C: Idle Pool Memory (10 simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ===
| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |
|---|---:|---:|---:|
| Rss | 3540.0 | 3536..3604 | 34.74 (non-additive) |
| Pss | 515.0 | 495..532 | 5.03 |
| Pss_Anon | 304.0 | 300..304 | 2.96 |
| Private_Dirty | 304.0 | 300..304 | 2.96 |
```

### Raw Output (Commit `a51b8051`, Run 3 of 3)

```text
=== rvisor-warden Pre-started Idle Pool vs Fresh Spawn Benchmark ===
binary=rvisor-warden  platform=auto (default)  trials=20  warmup=2  connect_poll=100us

=== Scenario A: Cold Boot (StartColdBoot -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.451 | 4.025 | 5.861 | 6.023 |
|   (a) spawn + socket bind | 0.815 | 0.753 | 1.060 | 1.149 |
|   (b) wire Hello handshake | 0.258 | 0.156 | 1.211 | 1.506 |
|   (c) Start -> Ready | 3.244 | 2.967 | 3.563 | 5.051 |
| Pooled (idle): Start -> Ready | 3.199 | 2.998 | 3.617 | 3.749 |
| Fresh: total request -> Exited | 7.712 | 7.103 | 9.180 | 11.325 |
| Pooled (idle): Start -> Exited | 6.499 | 5.979 | 7.214 | 40.497 |
Delta (Fresh - Pooled) at p50: Ready = +1.252 ms (+28.1%), Exited = +1.213 ms (+15.7%)

Scenario B template snapshot committed: bytes_written=4208500 (4.01 MiB)

=== Scenario B: Clone Restore (4 MiB Snapshot, StartFromManifest(Clone) -> Ready -> Exited) (20 interleaved trials/mode) ===
| Mode / Phase | p50 (ms) | min (ms) | p95 (ms) | max (ms) |
|---|---:|---:|---:|---:|
| Fresh: total request -> Ready | 4.373 | 3.900 | 5.471 | 5.560 |
|   (a) spawn + socket bind | 0.918 | 0.744 | 1.230 | 1.369 |
|   (b) wire Hello handshake | 0.263 | 0.148 | 1.214 | 1.236 |
|   (c) Start -> Ready | 3.144 | 2.907 | 3.367 | 3.424 |
| Pooled (idle): Start -> Ready | 3.034 | 2.893 | 3.278 | 3.567 |
| Fresh: total request -> Exited | 8.099 | 7.333 | 9.305 | 11.894 |
| Pooled (idle): Start -> Exited | 6.692 | 6.370 | 7.129 | 8.709 |
Delta (Fresh - Pooled) at p50: Ready = +1.339 ms (+30.6%), Exited = +1.406 ms (+17.4%)

=== Scenario C: Idle Pool Memory (10 simultaneous idle rvisor-warden processes, /proc/<pid>/smaps_rollup) ===
| Metric | p50 (KiB) | min..max (KiB) | 10-warden total (MiB) |
|---|---:|---:|---:|
| Rss | 3582.0 | 3540..3604 | 34.90 (non-additive) |
| Pss | 516.5 | 496..557 | 5.04 |
| Pss_Anon | 304.0 | 300..304 | 2.96 |
| Private_Dirty | 304.0 | 300..304 | 2.96 |
```

### Run-to-Run Spread Across the 3 Runs (`a51b8051`)

| Metric | Run 1 | Run 2 | Run 3 | Spread (max - min) |
|---|---:|---:|---:|---:|
| Cold boot Fresh `request -> Ready` p50 | 4.325 ms | 4.483 ms | 4.451 ms | 0.158 ms |
| Cold boot Pooled `Start -> Ready` p50 | 3.264 ms | 3.260 ms | 3.199 ms | 0.065 ms |
| **Cold boot Delta (`Fresh - Pooled`) p50** | **+1.061 ms (+24.5%)** | **+1.222 ms (+27.3%)** | **+1.252 ms (+28.1%)** | **0.191 ms** |
| Cold boot Fresh `request -> Ready` p95 | 5.701 ms | 5.638 ms | 5.861 ms | 0.223 ms |
| Cold boot Pooled `Start -> Ready` p95 | 3.609 ms | 3.570 ms | 3.617 ms | 0.047 ms |
| Clone (4 MiB) Fresh `request -> Ready` p50 | 4.110 ms | 4.400 ms | 4.373 ms | 0.290 ms |
| Clone (4 MiB) Pooled `Start -> Ready` p50 | 3.123 ms | 3.184 ms | 3.034 ms | 0.150 ms |
| **Clone (4 MiB) Delta (`Fresh - Pooled`) p50** | **+0.987 ms (+24.0%)** | **+1.215 ms (+27.6%)** | **+1.339 ms (+30.6%)** | **0.352 ms** |
| Clone (4 MiB) Fresh `request -> Ready` p95 | 5.277 ms | 5.453 ms | 5.471 ms | 0.194 ms |
| Clone (4 MiB) Pooled `Start -> Ready` p95 | 3.412 ms | 3.402 ms | 3.278 ms | 0.134 ms |
| Idle warden `Pss` p50 (10-warden total) | 508.5 KiB (4.99 MiB) | 515.0 KiB (5.03 MiB) | 516.5 KiB (5.04 MiB) | 8.0 KiB (0.05 MiB) |
| Idle warden `Private_Dirty` p50 (10-warden total) | 304.0 KiB (2.96 MiB) | 304.0 KiB (2.96 MiB) | 304.0 KiB (2.96 MiB) | 0.0 KiB |

### Decision (M3 Decision 2)

The gap is well outside run-to-run spread in all 3 runs (`+0.99 to +1.34 ms` p50 gap vs `0.07–0.29 ms` spread; `~2.0–2.1 ms` p95 gap with zero range overlap):

1. **Adopt a small per-worker pre-started idle `rvisor-warden` pool (4–16 idle wardens per worker, replenished asynchronously after dispatch) for sub-5 ms clone / function-burst workloads:**
   - Pre-starting eliminates process spawn + socket bind (`0.77–0.98 ms` p50) and the `Hello`/`HelloAck` wire handshake (`0.22–0.28 ms` p50, `1.21–1.25 ms` p95), cutting `StartFromManifest(Clone) -> Ready` by **`0.99–1.34 ms` (`24–31%`) at p50** (`4.11–4.40 ms -> 3.03–3.18 ms`) and **`~2.0 ms` (`~37–38%`) at p95** (`5.28–5.47 ms -> 3.28–3.41 ms`), with identical `1.06–1.25 ms` (`25–28%`) p50 savings on cold boot.
   - Idle RAM cost is tiny: **`~512 KiB` PSS (`304 KiB` `Private_Dirty`) per idle warden** because text and libc pages are shared across the pool. A pool of **8–16 idle wardens** costs only **`~4–8 MiB` PSS (`~2.4–4.9 MiB` private dirty)** per worker (`<0.02%` of host RAM), and even 64 idle wardens costs `~32 MiB` PSS.
   - Zero extra warden-side protocol complexity is needed: `rvisor-warden` already binds `--control-socket`, negotiates `Hello`/`HelloAck`, and waits in `WardenStatus::Idle` until `StartColdBoot` or `StartFromManifest` arrives.
2. **Keep fresh spawn as the automatic fallback when the pool is drained (or disabled on memory-constrained nodes / multi-tens-of-ms cold-boot workloads):**
   - Fresh spawn is already `4.1–4.5 ms` p50 to `Ready` when connect polling is tight (`100 us`); if the worker's fresh-spawn fallback uses coarse connect backoff (e.g., 5–15 ms), tightening that backoff recovers most of the avoidable fresh-spawn tail.
3. **Not measured on this host:** bare-metal Linux (non-WSL2), `arm64`, `KvmPlatform` / `PtracePlatform` (`auto` used `SeccompTrapPlatform`), or concurrent burst-clone contention across 32+ parallel spawns.

---

## Post-Restore Warm Bulk-Mapping vs Demand Faulting (`snapshot_runsc_bench`)

Head-to-head A/B comparison in the exact same binary and trial loop between:
- **Warm demand-faulting (`RestoreOptions::bulk_map_preloaded = false`):** preloads `BlobProfile` hot pages into `WarmPageCache` in coalesced reads, then maps pages on first guest fault via `SnapshotExtentBacking::page_in` (64-page fetch-unit batches, 1-page `Platform::map` per fault).
- **Warm bulk-mapping (`RestoreOptions::bulk_map_preloaded = true`):** preloads `BlobProfile` hot pages, copies contiguous runs directly into `ExtentPool` / `FileContent` (evicting the `WarmPageCache` staging buffers for anonymous/private VMAs immediately), and installs guest page tables via `MmManager::prefault_file_range` (read-only CoW-safe `Prot`, one `Platform::map` per contiguous run) before resuming the guest.

Measured alongside cold lazy restore (`preload_profile = None`) and real unprivileged gVisor `runsc` OCI checkpoint/restore on the exact same 16 MiB (4,096-page) static x86-64 ELF64 guest binary.

- **Command:** `timeout 300 cargo test --release -p rvisor-warden --test snapshot_runsc_bench -- --ignored --nocapture --test-threads=1` (3 back-to-back invocations, 3 trials per invocation)
- **Commit:** `3e81daef` (all 3 runs, zero code diff)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Comparator:** gVisor `runsc version release-20261123.2`, `--platform=systrap --ignore-cgroups --network=none` inside `unshare -Urm` (`runsc --platform=kvm` was not measured)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL2, **Linux `6.18.58.1-microsoft-standard-WSL2`**, nested `/dev/kvm` enabled
- **Host load:** 1-minute load average `5.80` -> `4.82` -> `3.98` -> `3.86` on 32 hardware threads across the 3 runs
- **Exit status:** `0` for all 3 runs (`1 passed; 0 failed; 1 filtered out`)

### Raw Output (Commit `3e81daef`, Run 1 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.80 ms (1.74..1.86) | 42.44 ms (41.65..45.59) | 10.80 ms (9.68..11.97) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 7.74 ms (7.59..7.86) | 16.00 ms (15.68..16.55) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 1.41 ms (1.38..1.48) | 0.14 ms (0.14..0.16) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 16.48 ms (15.06..16.57) | 22.42 ms (19.92..65.61) | 10.97 ms (10.69..21.53) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 0.17 ms (0.15..0.17) | 0.03 ms (0.03..0.03) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.20 ms (1.04..1.26) | 0.96 ms (0.94..0.99) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 35.70 ms (34.07..36.87) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 34.65 ms (33.31..36.01) | 6.19 ms (5.19..8.15) | 5.47 ms (5.22..5.75) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 36.79 ms (35.41..37.75) | 531.90 ms (513.18..532.12) | 122.71 ms (117.22..127.34) |
| Warm demand-fault restore (preload / `--background=false` cmd) | — (native Linux has no built-in snapshot) | 33.25 ms (32.14..34.51) | 13.86 ms (12.82..15.54) | 6.61 ms (6.59..6.81) |
| Warm demand-fault restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 33.50 ms (31.22..33.64) | 14.79 ms (13.48..16.24) | 7.20 ms (6.99..7.39) |
| Warm demand-fault restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 35.07 ms (33.14..35.38) | 505.52 ms (486.09..513.69) | 92.63 ms (92.08..92.72) |
| Warm bulk-map restore (preload+map / `--background=false` cmd) | — (native Linux has no built-in snapshot) | 33.25 ms (32.14..34.51) | 23.70 ms (21.40..24.33) | 16.16 ms (15.40..18.73) |
| Warm bulk-map restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 33.50 ms (31.22..33.64) | 24.14 ms (21.83..25.03) | 16.47 ms (16.07..19.28) |
| Warm bulk-map restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 35.07 ms (33.14..35.38) | 30.11 ms (27.56..31.56) | 48.36 ms (47.09..52.74) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 5.59 ms (5.23..6.96) | 4.40 ms (4.15..4.62) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 483.07 ms (480.57..499.91) | 98.85 ms (95.02..99.91) |

runsc_details:  ckpt_total=16840513 B (checkpoint.img=46549 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=40.43 ms (40.31..41.50)
discard_zero_pages=true
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
ptrace_details: full_data=16789504 B full_idx=1974 B delta_data=69632 B delta_idx=2007 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_demand_page_in=66 warm_demand_pages_faulted=4098 warm_demand_cache_hits=4098 warm_demand_blob_reads=0 warm_demand_rss_delta_kib=452 warm_bulk_pages_mapped=4098 warm_bulk_page_in=0 warm_bulk_pages_faulted=0 warm_bulk_cache_hits=0 warm_bulk_blob_reads=0 warm_bulk_rss_delta_kib=16848
kvm_details:    full_data=16789504 B full_idx=1974 B delta_data=69632 B delta_idx=2007 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_demand_page_in=66 warm_demand_pages_faulted=4098 warm_demand_cache_hits=4098 warm_demand_blob_reads=0 warm_demand_rss_delta_kib=1116 warm_bulk_pages_mapped=4098 warm_bulk_page_in=0 warm_bulk_pages_faulted=0 warm_bulk_cache_hits=0 warm_bulk_blob_reads=0 warm_bulk_rss_delta_kib=17528
```

### Raw Output (Commit `3e81daef`, Run 2 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.70 ms (1.68..1.74) | 39.73 ms (39.30..39.93) | 9.12 ms (9.01..9.17) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 7.34 ms (7.08..7.60) | 14.69 ms (14.18..15.03) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 1.39 ms (1.29..1.51) | 0.15 ms (0.15..0.16) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 17.70 ms (16.35..25.15) | 22.19 ms (20.16..38.50) | 13.47 ms (10.64..16.83) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 0.17 ms (0.16..0.18) | 0.03 ms (0.03..0.04) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.18 ms (1.07..1.32) | 1.07 ms (0.95..1.17) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 37.50 ms (37.14..38.37) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 38.32 ms (36.62..38.42) | 6.45 ms (4.79..7.07) | 5.31 ms (5.20..5.57) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 40.07 ms (38.73..40.14) | 499.93 ms (497.85..507.83) | 123.52 ms (115.37..126.39) |
| Warm demand-fault restore (preload / `--background=false` cmd) | — (native Linux has no built-in snapshot) | 35.84 ms (34.94..38.57) | 12.25 ms (12.23..13.40) | 7.27 ms (6.86..7.56) |
| Warm demand-fault restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 35.94 ms (35.22..38.49) | 12.94 ms (12.86..14.04) | 7.68 ms (7.22..7.96) |
| Warm demand-fault restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 38.44 ms (36.78..40.73) | 478.38 ms (474.43..479.80) | 92.70 ms (91.63..99.39) |
| Warm bulk-map restore (preload+map / `--background=false` cmd) | — (native Linux has no built-in snapshot) | 35.84 ms (34.94..38.57) | 22.39 ms (21.41..22.76) | 15.93 ms (15.27..17.49) |
| Warm bulk-map restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 35.94 ms (35.22..38.49) | 22.89 ms (21.89..23.15) | 16.26 ms (15.61..17.83) |
| Warm bulk-map restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 38.44 ms (36.78..40.73) | 29.57 ms (28.10..29.74) | 47.64 ms (46.61..50.55) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 5.23 ms (4.80..5.74) | 4.37 ms (4.09..4.54) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 478.57 ms (468.76..482.55) | 95.12 ms (94.41..101.40) |

runsc_details:  ckpt_total=16840435 B (checkpoint.img=46471 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=43.04 ms (40.94..46.03)
discard_zero_pages=true
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
ptrace_details: full_data=16789504 B full_idx=1974 B delta_data=69632 B delta_idx=2007 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_demand_page_in=66 warm_demand_pages_faulted=4098 warm_demand_cache_hits=4098 warm_demand_blob_reads=0 warm_demand_rss_delta_kib=496 warm_bulk_pages_mapped=4098 warm_bulk_page_in=0 warm_bulk_pages_faulted=0 warm_bulk_cache_hits=0 warm_bulk_blob_reads=0 warm_bulk_rss_delta_kib=16884
kvm_details:    full_data=16789504 B full_idx=1974 B delta_data=69632 B delta_idx=2007 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_demand_page_in=66 warm_demand_pages_faulted=4098 warm_demand_cache_hits=4098 warm_demand_blob_reads=0 warm_demand_rss_delta_kib=1116 warm_bulk_pages_mapped=4098 warm_bulk_page_in=0 warm_bulk_pages_faulted=0 warm_bulk_cache_hits=0 warm_bulk_blob_reads=0 warm_bulk_rss_delta_kib=17528
```

### Raw Output (Commit `3e81daef`, Run 3 of 3)

```text
=== rvisor-warden 3-Column Cold-Start & Live 16 MiB Snapshot/Restore Scoreboard ===
trials=3  coldstart_working_set=4 MiB  snapshot_working_set=16 MiB (4096 pages)  delta_dirty=64 KiB (16 pages)
runsc_version=runsc version release-20261123.2  runsc_platform=systrap  runsc_ckpt_mode=unshare -Urm (OCI create/start/checkpoint/restore)  kvm_available=true

| Metric (3 trials: median (min..max)) | native Linux | runsc (systrap) | rvisor (Ptrace) | rvisor (KVM) |
|---|---|---|---|---|
| Cold start + 4 MiB init (subprocess) | 1.82 ms (1.70..1.86) | 42.60 ms (41.93..43.27) | 9.93 ms (9.87..10.01) | — |
| Cold start + 4 MiB init (in-process warden) | — | — | 7.62 ms (7.58..8.58) | 15.41 ms (15.12..16.02) |
| Live 16 MiB Full snapshot STW pause | — (native Linux has no built-in snapshot) | — (runsc checkpoint is synchronous STW; see total) | 1.42 ms (1.34..1.62) | 0.16 ms (0.15..0.17) |
| Live 16 MiB Full snapshot total (STW+commit) | — (native Linux has no built-in snapshot) | 24.50 ms (19.05..24.97) | 25.37 ms (22.21..39.02) | 13.90 ms (12.85..21.09) |
| Live 16 MiB Delta (64 KiB dirty) STW pause | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 0.17 ms (0.17..0.18) | 0.03 ms (0.03..0.03) |
| Live 16 MiB Delta (64 KiB dirty) total | — (native Linux has no built-in snapshot) | — (runsc has no incremental delta checkpoint) | 1.35 ms (1.16..1.60) | 1.17 ms (1.03..1.20) |
| Lazy/bg restore (`--background=true --detach` cmd return) | — (native Linux has no built-in snapshot) | 40.52 ms (38.58..42.06) | — | — |
| Lazy/bg restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 39.50 ms (37.83..41.22) | 6.12 ms (5.46..9.38) | 5.53 ms (5.36..8.35) |
| Lazy/bg restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 41.34 ms (39.57..44.07) | 566.72 ms (546.43..597.73) | 129.02 ms (128.35..140.95) |
| Warm demand-fault restore (preload / `--background=false` cmd) | — (native Linux has no built-in snapshot) | 39.44 ms (34.69..39.81) | 15.31 ms (13.71..26.98) | 7.81 ms (7.05..8.21) |
| Warm demand-fault restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 38.80 ms (33.85..39.21) | 16.01 ms (14.40..29.43) | 8.23 ms (7.46..9.18) |
| Warm demand-fault restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 41.00 ms (36.28..41.38) | 510.78 ms (375.23..542.69) | 97.19 ms (89.16..104.41) |
| Warm bulk-map restore (preload+map / `--background=false` cmd) | — (native Linux has no built-in snapshot) | 39.44 ms (34.69..39.81) | 23.15 ms (22.28..23.16) | 17.80 ms (16.43..23.15) |
| Warm bulk-map restore (time to RESUMED) | — (native Linux has no built-in snapshot) | 38.80 ms (33.85..39.21) | 23.61 ms (22.83..23.62) | 18.73 ms (16.76..23.69) |
| Warm bulk-map restore (full 16 MiB verify) | — (native Linux has no built-in snapshot) | 41.00 ms (36.28..41.38) | 29.95 ms (29.50..30.63) | 59.47 ms (49.55..65.86) |
| RestoreMode::Clone via PagerClient (to RESUMED) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 6.48 ms (6.31..6.60) | 4.55 ms (4.32..5.16) |
| RestoreMode::Clone via PagerClient (16 MiB verify) | — (native Linux has no built-in snapshot) | — (runsc restore has no Clone epoch/RNG reseed) | 505.41 ms (503.98..520.56) | 102.34 ms (92.64..106.60) |

runsc_details:  ckpt_total=16840430 B (checkpoint.img=46466 B, pages.img=16793600 B, pages_meta.img=364 B) fg_restore_exit0=49.17 ms (41.64..49.23)
discard_zero_pages=true
ptrace_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
kvm_capture (last trial): full_dirty_pages_scanned=4114 delta_dirty_pages_scanned=17 memfd_committed_kib before_full=16400 after_full=16400 after_delta=16404
ptrace_details: full_data=16789504 B full_idx=1974 B delta_data=69632 B delta_idx=2007 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_demand_page_in=66 warm_demand_pages_faulted=4098 warm_demand_cache_hits=4098 warm_demand_blob_reads=0 warm_demand_rss_delta_kib=476 warm_bulk_pages_mapped=4098 warm_bulk_page_in=0 warm_bulk_pages_faulted=0 warm_bulk_cache_hits=0 warm_bulk_blob_reads=0 warm_bulk_rss_delta_kib=16972
kvm_details:    full_data=16789504 B full_idx=1974 B delta_data=69632 B delta_idx=2007 B delta_dirty_pages=17 delta_clean_reused=4097 cold_pages_faulted=4098 cold_blob_reads=67 cold_pager_resolves=67 cold_local_span_hits=2 warm_demand_page_in=66 warm_demand_pages_faulted=4098 warm_demand_cache_hits=4098 warm_demand_blob_reads=0 warm_demand_rss_delta_kib=1116 warm_bulk_pages_mapped=4098 warm_bulk_page_in=0 warm_bulk_pages_faulted=0 warm_bulk_cache_hits=0 warm_bulk_blob_reads=0 warm_bulk_rss_delta_kib=17528
```

### Spread Across the 3 Runs & Decision (`3e81daef`)

| Metric (per-run medians across 3 runs) | `runsc (systrap)` | `rvisor (Ptrace)` demand | `rvisor (Ptrace)` bulk-map | `rvisor (KVM)` demand | `rvisor (KVM)` bulk-map |
|---|---|---|---|---|---|
| Time to `RESUMED` | `33.50 / 35.94 / 38.80 ms` | `14.79 / 12.94 / 16.01 ms` | `24.14 / 22.89 / 23.61 ms` | `7.20 / 7.68 / 8.23 ms` | `16.47 / 16.26 / 18.73 ms` |
| Full 16 MiB verify | `35.07 / 38.44 / 41.00 ms` | `505.52 / 478.38 / 510.78 ms` | **`30.11 / 29.57 / 29.95 ms`** | `92.63 / 92.70 / 97.19 ms` | **`48.36 / 47.64 / 59.47 ms`** |
| `page_in_calls` / `pages_faulted` | — | `66 / 4098` | **`0 / 0`** (`4098` bulk-mapped) | `66 / 4098` | **`0 / 0`** (`4098` bulk-mapped) |
| RSS delta at restore return | — | `452 / 496 / 476 KiB` | `16848 / 16884 / 16972 KiB` | `1116 / 1116 / 1116 KiB` | `17528 / 17528 / 17528 KiB` |

**Decision (settles Open Decision #2 in `docs/roadmap/kernel.md`):** Enable **warm bulk-mapping by default (`RestoreOptions::bulk_map_preloaded = true`)** whenever a `BlobProfile` is supplied.
- **Full 16 MiB verify (decided, non-overlapping in every run):**
  - `rvisor (Ptrace)`: `478.38–510.78 ms` -> **`29.57–30.11 ms`** (**`16.2×–17.1×` faster**), beating `runsc (systrap)` (`35.07–41.00 ms`) in all 3 runs (`max 31.56 ms` vs `runsc min 33.14 ms`)!
  - `rvisor (KVM)`: `92.63–97.19 ms` -> **`47.64–59.47 ms`** (**`1.63×–1.95×` faster**), cutting userspace fault exits and `page_in_calls` from `66` (`4,098` faulted pages) to **`0`**.
- **Time to `RESUMED` trade-off:** Bulk-mapping adds `+7.6` to `+10.5 ms` upfront (`12.94–16.01 -> 22.89–24.14 ms` on `Ptrace`; `7.20–8.23 -> 16.26–18.73 ms` on `KVM`), while still reaching `RESUMED` **`1.4×–2.2×` faster** than `runsc` (`33.50–38.80 ms`). Cold lazy restore (`preload_profile: None`) is completely untouched (`5.31–5.53 ms` to `RESUMED` on `KVM`), and callers that want `WarmPageCache` preloading without eager PTE installation can set `RestoreOptions::bulk_map_preloaded = false`.
- **Memory/RSS:** Bulk-mapping commits the preloaded 16 MiB into `ExtentPool` upfront (`+16.4–17.1 MiB` RSS at restore return) and immediately evicts the `WarmPageCache` staging buffers for bulk-mapped anonymous/private VMAs so steady-state memory is not doubled.
- **Caveats / not verified on this host:** Nested AMD-V `/dev/kvm` under WSL2 (the remaining `~31–41 ms` after `RESUMED` on `KVM` vs `~6–7 ms` on `Ptrace` reflects nested-EPT first-touch faults in WSL2, not bare-metal KVM), `x86_64` only (`arm64` not measured here), and `runsc --platform=kvm` was not measured.

---

## CPU-time accounting on the syscall path (`cputime_accounting`)

The run loop wraps every `Platform::run` in `TaskTables::in_user_mode`, which splits a task's CPU time into user and system time. Part 1 times that wrapper around a stand-in `run` (no guest) with user time read from the host clock, from the ticker's coarse clock, and with accounting switched off (`set_user_time_accounting(false)`, a process-wide switch only this benchmark uses), all in the same process. Part 2 runs a guest making 100 000 `getppid` calls through the warden (`fixtures/syscall_loop.rs`, timed by the guest's own `CLOCK_MONOTONIC`), with accounting on and off in alternating rounds of the same process, on `SeccompTrap` and `Kvm`.

- **Command:** `cargo bench -p rvisor-warden --bench cputime_accounting` (needs the `x86_64-unknown-linux-musl` target and `rust-lld` to build the guest)
- **Commit:** `d450aa22` (run from the working tree that was committed as `d450aa22`; no code changed in between). The host-clock-only run below is from the content of `7c3e645d`.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Linux `6.18.58.1-microsoft-standard-WSL2`, nested KVM. The host was shared with other builds: load average 132 (1 min) when the run ended.
- **Exit status:** `0`

### Raw Output (`d450aa22`)

```text
rvisor-warden CPU-time accounting cost
Host OS/arch: linux / x86_64

Part 1: run-loop wrapper, 20000000 iterations x 7 trials, ns per iteration
case                                         |   median [     min ..      max]
bare run                                     |     2.10 [    1.55 ..     3.49]
in_user_mode(run), on, host clock            |  1013.03 [  833.87 ..  1486.03]
in_user_mode(run), on, coarse clock          |    13.56 [    3.60 ..    26.81]
in_user_mode(run), accounting off            |     6.23 [    1.69 ..    19.45]
host().monotonic_nanos()                     |   567.98 [  344.55 ..   822.96]
on - off: host clock 1006.79 ns, coarse clock 7.33 ns; off - bare: 4.14 ns

Part 2: guest getppid through the warden (SeccompTrap), 100000 calls x 7 rounds per setting, ns per syscall
case                                         |   median [     min ..      max]
accounting on                                | 17243.40 [ 3381.65 .. 90590.04]
accounting off                               |  6914.06 [ 4418.68 .. 55318.12]
on - off medians: 10329.34 ns; spread (max - min): on 87208.39 ns, off 50899.44 ns

Part 2: guest getppid through the warden (Kvm), 100000 calls x 7 rounds per setting, ns per syscall
case                                         |   median [     min ..      max]
accounting on                                | 23184.57 [14839.26 .. 43513.29]
accounting off                               | 25588.97 [15725.04 .. 51668.60]
on - off medians: -2404.40 ns; spread (max - min): on 28674.03 ns, off 35943.56 ns
```

### Raw Output (content of `7c3e645d`: host clock only, 300 000 calls x 9 rounds)

```text
Part 1: run-loop wrapper, 20000000 iterations x 7 trials, ns per iteration
case                                         |   median [     min ..      max]
bare run                                     |     2.84 [    1.33 ..     9.34]
in_user_mode(run), accounting on             |  1032.19 [  867.38 ..  1412.54]
in_user_mode(run), accounting off            |     3.11 [    1.91 ..    14.13]
host().monotonic_nanos()                     |   654.95 [  276.80 ..  1558.73]
accounting on - off: 1029.08 ns, off - bare: 0.27 ns

Part 2: guest getppid through the warden (SeccompTrap), 300000 calls x 9 rounds per setting, ns per syscall
accounting on                                | 22581.11 [ 2715.94 .. 223672.52]
accounting off                               |  7472.00 [ 1975.18 .. 95452.30]

Part 2: guest getppid through the warden (Kvm), 300000 calls x 9 rounds per setting, ns per syscall
accounting on                                | 15958.72 [14037.21 .. 20962.58]
accounting off                               | 15919.92 [13379.27 .. 25266.30]
```

### Decision

- With user time read from the host clock, the wrapper costs about 1 µs per round trip (1007 and 1029 ns in two runs), far above its spread: `LinuxHost::monotonic_nanos` is a raw `clock_gettime` syscall, not the vDSO (a separate ad-hoc measurement on the same host, not committed, gave about 27 ns for `Instant::now` and 180-310 ns for the raw syscall; that is for the platform swath to act on). That is comparable to the whole systrap syscall round trip on an idle host.
- Decided: user time comes from a coarse clock that the kernel ticker advances every 10 ms (`USER_HZ`, as gVisor does); the wrapper costs 7 ns over accounting off, inside the spread of those rows. Total CPU time still reads the host clock, but only when a task blocks, wakes or parks. Each run is charged the ticks that fell inside it (Linux tick accounting), so user time is right on average and resolves to the tick.
- Part 2 decides nothing on this host: the guest-level spread (28-87 µs) is wider than any gap. It is kept so the guest-level effect can be checked on a quiet host.

---

## Shell Start-up: `bash` in the Stock Ubuntu Root, native | runsc | rvisor (`shell_runsc_bench`, issue 356)

**Measured on a local scratch merge of two unmerged pull requests** (#430 `kernel-ubuntu-userland`, #422 `kernel-console-tty`) onto `main`: `main` alone cannot run stock dynamic `bash` (no `PT_INTERP` boot) and has no `--tty`. On `main` the bench still runs: the rvisor non-interactive cells fail with `dynamically linked ELF (PT_INTERP) passed to the static loader` and the interactive rvisor cells print `SKIP` (the flag is probed through `rvisor-warden --help`). Re-run once both are merged.

The bench lives in this crate beside `snapshot_runsc_bench`; the end-to-end scoreboard in `rvisor-bench` is its eventual home, and devex can lift it there (issue 353).

The same root, `cargo xtask fixtures --ubuntu` (Canonical `ubuntu-base-24.04.5`, 84 MB unpacked), used read-only by all three columns:
- **native:** `unshare -Urm sh -c 'unset PWD; <bind the root onto itself, remount it read-only, rbind host /dev and /proc into it>; exec chroot' <root> /bin/bash ...`. Every native cell includes `unshare`, one `sh`, **four** `mount` execs and `chroot`; the native-only row "wrapper to `/bin/true`" times exactly that with `/bin/true` in place of `bash`, and it is most of each native start-up cell.
- **runsc:** `runsc --platform=systrap --rootless --ignore-cgroups --network=none do -quiet -root <root> -cwd / /bin/bash ...`. That includes the rootless user-namespace re-exec, a gofer, the sandbox (sentry and its systrap stubs), an empty network namespace, a memory overlay over the root (`do` forces `--overlay2=all:memory`), and spec and state files in a temp directory (`do` ignores the global `--root` and uses `$TMPDIR/runsc-do*`, so `TMPDIR` is the bench's temp dir). It skips cgroups and any containerd or shim layer.
- **rvisor:** `rvisor-warden --platform systrap [--tty] --rootfs <root> --run /bin/bash -- ...`. `--rootfs` copies the whole host directory into the sandbox's memory at start; this is a known cost being worked on (the image root is storage's path). Two rvisor-only rows split out its time: the same warden with `--rootfs` of the Ubuntu root and with an empty directory, each run to the exec failure of a missing path (host and sandbox init with and without the copy, no guest code). A third splits out its memory: the warden's PSS at the prompt of the same `bash -i` in a root holding only `bash`, `libtinfo`, `libc` and the dynamic loader copied from the image (no rc files, so the marker goes in through `PS1`).

How each row is taken:
- Every column gets the same environment (`PATH`, `HOME=/root`, `TERM=vt100`, empty `HISTFILE`, `TMPDIR=<bench temp dir>`, `debian_chroot=<marker>`) and nothing else (the native wrapper unsets the `PWD` its `sh` would export). The image's rc files set `PS1` themselves, so the marker goes in through `debian_chroot`, which they put at the front of the prompt: the prompt is detected as the first `(<marker>)` on the terminal, with the rc files run unmodified.
- Non-interactive rows: spawn to exit, stdin `/dev/null`, output to files, exit 0 required.
- Interactive rows: `setsid -w -c <command> -i` with stdin, stdout and stderr on a host pty this test opens (rvisor: the warden's stderr goes to a file and the guest's to its own pty), so `bash` has a controlling terminal and job control in all three. The prompt time is spawn to the arrival of the read that completes the marker, stamped by a thread blocked in `read`. Then `exit\r` is written and the exit row is that write to the reap of the spawned process.
- Process exit is found by polling `try_wait` every 100 µs, so the spawn-to-exit and `exit` rows carry up to about 0.1 ms plus sleep overshoot under load. That matters only for native `exit` (under 1 ms).
- One discarded warm-up iteration runs every column first, then each of the `N = 20` iterations runs every column once, the column order rotated by one per iteration. Every sample is a fresh process, and the host page cache is warm for all three.
- PSS and round trips come from one more interactive session per column after the cold runs: at the prompt, PSS is summed from `smaps_rollup` over the spawned process and all its descendants (`pss_detail` breaks it down by name: for runsc the `runsc` CLI, its `exe` re-exec and gofer, the `gvisor_sentry` processes and `runsc-fd-parkin`; for rvisor the warden and its stub). PSS counts mapped pages only; the memfd figure is listed beside it and is not additive. Then 50 times `echo rt<i>""z\r` is written and the time to the `rt<i>z\r\n` output line is taken (the echoed input does not match), waiting for the next prompt each time.
- After the table, the bench prints the copy row's median as a share of each rvisor start-up median. Those are medians of separate samples, so a share can exceed 100 %.

- **Command:** `cargo test --release -p rvisor-warden --test shell_runsc_bench -- --ignored --nocapture --test-threads=1`, run 3 times back to back (`timeout 1800` around each). `RVISOR_SHELL_BENCH_N` changes the number of cold runs.
- **Commits:** harness `e65b23b` on `kernel-shell-bench`. The runs used a scratch tree: `main` `eeb5283` merged with `kernel-ubuntu-userland` `040032d` (#430, merge `3492ebf`), then with `kernel-console-tty` `8e22553` (#422, merge `828502e`), then the bench file from `kernel-shell-bench` added (`be66257`). Two conflicts were resolved by hand: the `rustix` comment in the root `Cargo.toml` (took `main`'s, which already has `termios` and `pty`), and the `std::sync` import at the top of `rvisor-kernel-sys/src/process.rs` (both sides' names). The scratch branch is local and not pushed.
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Comparator:** `runsc version release-20261123.2`, `--platform=systrap` (`kvm` not measured: `/dev/kvm` here is nested)
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 under WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`, nested virtualisation. Shared with other agents' builds.
- **Host load:** 1-minute load average 31.5 to 53.4 on 32 threads across the three runs (printed at the start and end of each run).
- **Exit status:** `0` for each of the 3 runs (`1 passed; 0 failed; 1 filtered out`), every cell filled, no failures.

### Raw Output (Run 1 of 3)

```text
=== bash in the stock Ubuntu root: native | runsc | rvisor ===
cold_runs=20 (after 1 discarded warm-up) round_trips=50 loadavg_start=53.38 51.85 47.99 loadavg_end=41.84 49.25 47.25 cpus=32
runsc=runsc version release-20261123.2 runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=none do (overlay all:memory) rvisor_flags=--platform systrap --rootfs

| Row: median (min / p90 / max) | native | runsc (systrap) | rvisor (systrap) |
|---|---|---|---|
| `bash -c true`, spawn to exit | 8.5 ms (6.6 / 16.0 / 28.5) | 63.8 ms (51.4 / 85.6 / 91.8) | 168.8 ms (142.0 / 320.9 / 348.8) |
| `bash -lc true`, spawn to exit | 10.7 ms (8.3 / 22.4 / 33.2) | 102.1 ms (83.9 / 135.8 / 183.8) | 212.8 ms (172.7 / 494.5 / 563.9) |
| `bash -i` on a pty, spawn to first prompt bytes | 10.9 ms (8.8 / 29.4 / 42.8) | 95.6 ms (77.8 / 127.1 / 172.5) | 193.6 ms (160.8 / 479.6 / 545.0) |
| `bash -i`, `exit` sent to process exit | 0.8 ms (0.6 / 1.2 / 7.3) | 10.4 ms (6.3 / 18.5 / 26.4) | 14.0 ms (7.0 / 38.0 / 48.9) |
| PSS at the prompt, whole process tree (one sample) | 4.0 MiB | 56.8 MiB | 93.4 MiB |
| `echo` round trip at the prompt (50 in one session) | 0.15 ms (0.12 / 0.18 / 0.21) | 2.37 ms (1.70 / 2.82 / 3.69) | 0.52 ms (0.40 / 0.63 / 1.18) |
| native wrapper to `/bin/true` (inside every native cell) | 8.9 ms (6.6 / 19.3 / 25.2) | — (native only) | — (native only) |
| warden `--rootfs <ubuntu>` to exec failure (host init + root copy) | — (rvisor only) | — (rvisor only) | 172.5 ms (132.3 / 237.0 / 255.5) |
| warden `--rootfs <empty dir>` to exec failure (host init) | — (rvisor only) | — (rvisor only) | 6.8 ms (6.0 / 9.9 / 20.4) |
| PSS at the prompt, root of `bash` and its libraries only | — (rvisor only) | — (rvisor only) | 14.2 MiB |

pss_detail Native (MiB): bash x1 4.0, memfd allocated, held by fds, not additive 0.0
pss_detail Runsc (MiB): exe x2 12.4, gvisor_sentry x8 39.7, runsc x1 4.7, runsc-fd-parkin x1 0.0, memfd allocated, held by fds, not additive 0.9
pss_detail Rvisor (MiB): rvisor-warden x2 93.4, memfd allocated, held by fds, not additive 4.6; bash-only root: rvisor-warden x2 14.2, memfd allocated, held by fds, not additive 4.3
rvisor copy row median / `bash -c true`, spawn to exit median: 102 %
rvisor copy row median / `bash -lc true`, spawn to exit median: 81 %
rvisor copy row median / `bash -i` on a pty, spawn to first prompt bytes median: 89 %
```

### Raw Output (Run 2 of 3)

```text
=== bash in the stock Ubuntu root: native | runsc | rvisor ===
cold_runs=20 (after 1 discarded warm-up) round_trips=50 loadavg_start=41.84 49.25 47.25 loadavg_end=37.10 47.51 46.72 cpus=32
runsc=runsc version release-20261123.2 runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=none do (overlay all:memory) rvisor_flags=--platform systrap --rootfs

| Row: median (min / p90 / max) | native | runsc (systrap) | rvisor (systrap) |
|---|---|---|---|
| `bash -c true`, spawn to exit | 8.0 ms (6.3 / 10.7 / 12.0) | 68.3 ms (51.4 / 118.2 / 252.9) | 217.1 ms (147.2 / 315.3 / 379.2) |
| `bash -lc true`, spawn to exit | 10.2 ms (7.9 / 12.4 / 13.0) | 113.6 ms (85.7 / 143.4 / 243.2) | 220.6 ms (188.4 / 348.6 / 433.1) |
| `bash -i` on a pty, spawn to first prompt bytes | 10.5 ms (8.4 / 14.1 / 14.5) | 116.6 ms (86.7 / 134.2 / 176.6) | 205.3 ms (171.9 / 294.2 / 565.4) |
| `bash -i`, `exit` sent to process exit | 0.8 ms (0.6 / 1.0 / 1.3) | 13.6 ms (7.1 / 24.1 / 26.9) | 15.1 ms (7.3 / 23.7 / 47.8) |
| PSS at the prompt, whole process tree (one sample) | 3.9 MiB | 43.0 MiB | 93.5 MiB |
| `echo` round trip at the prompt (50 in one session) | 0.16 ms (0.13 / 0.22 / 0.26) | 3.02 ms (1.12 / 3.63 / 4.23) | 0.51 ms (0.38 / 0.64 / 1.13) |
| native wrapper to `/bin/true` (inside every native cell) | 7.8 ms (6.5 / 10.5 / 12.5) | — (native only) | — (native only) |
| warden `--rootfs <ubuntu>` to exec failure (host init + root copy) | — (rvisor only) | — (rvisor only) | 177.4 ms (141.9 / 216.3 / 247.5) |
| warden `--rootfs <empty dir>` to exec failure (host init) | — (rvisor only) | — (rvisor only) | 7.4 ms (6.2 / 12.2 / 15.9) |
| PSS at the prompt, root of `bash` and its libraries only | — (rvisor only) | — (rvisor only) | 14.1 MiB |

pss_detail Native (MiB): bash x1 3.9, memfd allocated, held by fds, not additive 0.0
pss_detail Runsc (MiB): exe x2 10.8, gvisor_sentry x8 28.1, runsc x1 4.1, runsc-fd-parkin x1 0.0, memfd allocated, held by fds, not additive 0.9
pss_detail Rvisor (MiB): rvisor-warden x2 93.5, memfd allocated, held by fds, not additive 4.6; bash-only root: rvisor-warden x2 14.1, memfd allocated, held by fds, not additive 4.3
rvisor copy row median / `bash -c true`, spawn to exit median: 82 %
rvisor copy row median / `bash -lc true`, spawn to exit median: 80 %
rvisor copy row median / `bash -i` on a pty, spawn to first prompt bytes median: 86 %
```

### Raw Output (Run 3 of 3)

```text
=== bash in the stock Ubuntu root: native | runsc | rvisor ===
cold_runs=20 (after 1 discarded warm-up) round_trips=50 loadavg_start=37.10 47.51 46.72 loadavg_end=31.45 45.04 45.92 cpus=32
runsc=runsc version release-20261123.2 runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=none do (overlay all:memory) rvisor_flags=--platform systrap --rootfs

| Row: median (min / p90 / max) | native | runsc (systrap) | rvisor (systrap) |
|---|---|---|---|
| `bash -c true`, spawn to exit | 8.1 ms (6.5 / 10.9 / 12.0) | 66.2 ms (49.8 / 104.7 / 119.0) | 190.7 ms (140.1 / 245.6 / 299.1) |
| `bash -lc true`, spawn to exit | 10.0 ms (7.9 / 12.3 / 13.2) | 111.2 ms (80.6 / 156.2 / 609.8) | 227.3 ms (163.2 / 284.8 / 299.3) |
| `bash -i` on a pty, spawn to first prompt bytes | 10.2 ms (8.1 / 14.5 / 16.1) | 110.8 ms (77.1 / 121.9 / 184.1) | 210.7 ms (165.9 / 416.8 / 626.5) |
| `bash -i`, `exit` sent to process exit | 0.9 ms (0.6 / 1.3 / 6.4) | 10.6 ms (6.2 / 37.9 / 194.2) | 15.3 ms (6.7 / 24.7 / 50.4) |
| PSS at the prompt, whole process tree (one sample) | 4.0 MiB | 57.3 MiB | 93.4 MiB |
| `echo` round trip at the prompt (50 in one session) | 0.16 ms (0.07 / 0.29 / 2.55) | 1.96 ms (1.26 / 4.99 / 9.74) | 0.58 ms (0.34 / 6.34 / 20.37) |
| native wrapper to `/bin/true` (inside every native cell) | 8.2 ms (6.5 / 10.8 / 14.2) | — (native only) | — (native only) |
| warden `--rootfs <ubuntu>` to exec failure (host init + root copy) | — (rvisor only) | — (rvisor only) | 174.2 ms (131.8 / 212.5 / 222.3) |
| warden `--rootfs <empty dir>` to exec failure (host init) | — (rvisor only) | — (rvisor only) | 7.5 ms (6.0 / 10.6 / 208.9) |
| PSS at the prompt, root of `bash` and its libraries only | — (rvisor only) | — (rvisor only) | 14.1 MiB |

pss_detail Native (MiB): bash x1 4.0, memfd allocated, held by fds, not additive 0.0
pss_detail Runsc (MiB): exe x2 12.6, gvisor_sentry x8 39.9, runsc x1 4.8, runsc-fd-parkin x1 0.0, memfd allocated, held by fds, not additive 0.9
pss_detail Rvisor (MiB): rvisor-warden x2 93.4, memfd allocated, held by fds, not additive 4.6; bash-only root: rvisor-warden x2 14.1, memfd allocated, held by fds, not additive 4.3
rvisor copy row median / `bash -c true`, spawn to exit median: 91 %
rvisor copy row median / `bash -lc true`, spawn to exit median: 77 %
rvisor copy row median / `bash -i` on a pty, spawn to first prompt bytes median: 83 %
```

### Spread Across the 3 Runs (medians per run)

| Row | native | runsc (systrap) | rvisor (systrap) |
|---|---|---|---|
| `bash -c true` | 8.5 / 8.0 / 8.1 ms | 63.8 / 68.3 / 66.2 ms | 168.8 / 217.1 / 190.7 ms |
| `bash -lc true` | 10.7 / 10.2 / 10.0 ms | 102.1 / 113.6 / 111.2 ms | 212.8 / 220.6 / 227.3 ms |
| `bash -i` to prompt | 10.9 / 10.5 / 10.2 ms | 95.6 / 116.6 / 110.8 ms | 193.6 / 205.3 / 210.7 ms |
| `exit` to process exit | 0.8 / 0.8 / 0.9 ms | 10.4 / 13.6 / 10.6 ms | 14.0 / 15.1 / 15.3 ms |
| PSS at the prompt (one sample) | 4.0 / 3.9 / 4.0 MiB | 56.8 / 43.0 / 57.3 MiB | 93.4 / 93.5 / 93.4 MiB |
| `echo` round trip | 0.15 / 0.16 / 0.16 ms | 2.37 / 3.02 / 1.96 ms | 0.52 / 0.51 / 0.58 ms |
| native wrapper to `/bin/true` | 8.9 / 7.8 / 8.2 ms | — | — |
| warden init + root copy | — | — | 172.5 / 177.4 / 174.2 ms |
| warden init, empty root | — | — | 6.8 / 7.4 / 7.5 ms |
| PSS at the prompt, `bash`-only root | — | — | 14.2 / 14.1 / 14.1 MiB |
| copy row as a share of `bash -c` / `bash -lc` / to prompt | — | — | 102 / 81 / 89 %; 82 / 80 / 86 %; 91 / 77 / 83 % (runs 1; 2; 3) |

### What It Decides and What It Does Not

Only gaps that hold in every run, with the per-run medians of one column all on one side of the other's, count here; where the spread of those medians is wider than the gap, nothing is decided. Individual samples overlap in several rows (the host was loaded).

1. **rvisor reaches the prompt and runs every scenario** on the scratch merge: `bash -c`, `bash -lc` (with `/etc/profile`, `/etc/profile.d` and `locale-check`), `bash -i` with job control on a pty, `exit`, and 50 commands in one session, 20 cold runs each, no failure.
2. **Decided: rvisor's start-up is slower than runsc's** in every run and every start-up row. The ratio is not settled: here rvisor took 1.8 to 3.2 times as long as runsc (per-run medians: `bash -c` 2.6 to 3.2, `bash -lc` 1.9 to 2.1, to the prompt 1.8 to 2.0) at load 31 to 53. The superseded record below measured 2.1 to 3.6 at load 36 to 55, and a reviewer's run at load 65 to 68 measured 3.2 to 4.7. The ratio grows with host load and is not settled until it is taken on a quiet host.
3. **The `--rootfs` copy is most of rvisor's start-up time.** The warden's init with the Ubuntu root copied takes 172 to 177 ms (median per run) and with an empty root 7 to 8 ms. As a share of the start-up medians, the copy row is 82 to 102 % of `bash -c`, 77 to 81 % of `bash -lc` and 83 to 89 % of the time to the prompt. These are separate samples, not a split of one run, so what is left (guest boot of `bash` itself) is not measured here and is not derived. The image root (`RootSource::Image`, storage's path) mounts an `ExtentFs` instead of copying the tree at start; the next number to take is this bench on it.
4. **Decided: the root copy is most of rvisor's memory at the prompt.** The warden's PSS is 93.4 to 93.5 MiB with the Ubuntu root and 14.1 to 14.2 MiB with a root of `bash` and its libraries only, at the same prompt of the same binary. The Ubuntu-root number also includes the rc files having run, so the 79 MiB difference is the root copy plus whatever those scripts leave mapped. runsc is 43.0 to 57.3 MiB, native 3.9 to 4.0 MiB. **Decided: with the Ubuntu root, rvisor's PSS is higher than runsc's.** With the `bash`-only root it is below runsc's, but runsc was not run on that root, so that is not a comparison.
5. **Decided: rvisor's terminal round trip is lower than runsc's**: `echo` median 0.51 to 0.58 ms against 1.96 to 3.02 ms in every run (native 0.15 to 0.16 ms). This is one session per run; per-sample ranges overlap (rvisor's maximum is 20.37 ms in run 3).
6. **Not decided: `exit` to process exit.** rvisor's median is above runsc's in all 3 runs (14.0 to 15.3 ms against 10.4 to 13.6 ms), but the gap (1.5 to 4.7 ms) is not wider than runsc's spread of medians (3.2 ms), and in the superseded record the order flipped in one run.
7. **Native is mostly the harness**: the wrapper to `/bin/true` takes 7.8 to 8.9 ms against 8.0 to 8.5 ms for `bash -c true`. The native column shows what the namespace and mount set-up costs, not what `bash` costs; runsc and rvisor are compared with each other, not with that.
8. **Not verified here:** an idle host, bare metal (WSL2 here, nested virtualisation), `runsc --platform=kvm`, rvisor's other platforms, the image root instead of `--rootfs` (#273 and #430 were not on `main` when this ran), a cold host page cache, `main` once #430 and #422 are merged (this record is a scratch merge), and arm64.

### Superseded: First Record (harness `0e6bc11`, scratch `b059332` on `main` `3b9de55`)

Superseded by the runs above. It had a different harness: no warm-up iteration, the native guest saw an extra `PWD`, `runsc do` state went to `/tmp`, and there were no wrapper or `bash`-only rows. Its raw output is in this file's history at `1c5a7df`. Medians per run, at load 36.0 to 54.8:

| Row | native | runsc (systrap) | rvisor (systrap) |
|---|---|---|---|
| `bash -c true` | 9.7 / 11.7 / 7.4 ms | 83.6 / 73.1 / 53.4 ms | 291.9 / 224.5 / 155.1 ms |
| `bash -lc true` | 12.8 / 13.3 / 8.8 ms | 144.0 / 117.8 / 88.6 ms | 503.1 / 252.4 / 184.4 ms |
| `bash -i` to prompt | 13.0 / 15.9 / 9.0 ms | 144.6 / 105.9 / 83.7 ms | 523.9 / 330.0 / 176.6 ms |
| `exit` to process exit | 0.9 / 0.9 / 0.6 ms | 22.4 / 13.0 / 7.5 ms | 26.3 / 21.2 / 7.1 ms |
| PSS at the prompt | 4.0 / 3.9 / 3.9 MiB | 57.3 / 56.5 / 35.3 MiB | 93.4 / 93.4 / 93.5 MiB |
| `echo` round trip | 0.09 / 0.14 / 0.16 ms | 2.10 / 2.17 / 2.11 ms | 0.81 / 0.50 / 0.66 ms |
| warden init + root copy | — | — | 230.4 / 215.3 / 146.7 ms |
| warden init, empty root | — | — | 10.3 / 8.6 / 6.3 ms |

---

## Signal round trip with live vector registers (`signal_cost`, issue 384, PR 466)

`fixtures/xsave_signals.rs bench 10000` sends 10,000 `tgkill(SIGUSR1)` to itself from an inline site, with the widest vector registers live (`zmm0-31`, `k0-7` and MXCSR on this host). Each signal goes to an empty handler and returns through `rt_sigreturn`. The guest reports the mean nanoseconds per round trip from `CLOCK_MONOTONIC`. Each run measures, in this order:
- native;
- this tree's warden in process (systrap, ptrace);
- `before`: a release `rvisor-warden` built at `4b76af24` (the tip of PR 350's branch, i.e. main + syscall-site patching, without this change);
- `after`: a release `rvisor-warden` built at `959f2cfa` (this change on top of `4b76af24`).

- **Command:** `cargo build --release --bin rvisor-warden` at each of the two commits (copy each binary aside), then `cargo bench -p rvisor-warden --bench signal_cost -- --signals 10000 --runs <R> --warden before=<4b76af24 binary> --warden after=<959f2cfa binary>`
- **Commit of the bench:** `959f2cfa` (`a3ee3d7b` plus a merge of PR 350's branch)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`; `bench` profile in process, `release` for both `--warden` binaries
- **Machine:** AMD Ryzen 9 9950X3D (Zen 5, 16C/32T, AVX-512F/BW, no PKU), 80 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared with seven other leads' builds: load average was 49–72 during run A, 72–118 during run B and 125–168 during run C.

### Raw output, run A (7 runs, load 49–72)

```
run 0: native 2366 | in-process systrap 14682 | in-process ptrace 53281 | before systrap 5178 | before ptrace 51821 | after systrap 65877 | after ptrace 49209
run 1: native 2050 | in-process systrap 5695 | in-process ptrace 47056 | before systrap 4844 | before ptrace 37758 | after systrap 6608 | after ptrace 42809
run 2: native 2055 | in-process systrap 13955 | in-process ptrace 61379 | before systrap 4851 | before ptrace 72026 | after systrap 5664 | after ptrace 71033
run 3: native 1680 | in-process systrap 6098 | in-process ptrace 77010 | before systrap 4996 | before ptrace 69831 | after systrap 6740 | after ptrace 80484
run 4: native 1644 | in-process systrap 4721 | in-process ptrace 78372 | before systrap 11425 | before ptrace 68782 | after systrap 4124 | after ptrace 81303
run 5: native 1527 | in-process systrap 4178 | in-process ptrace 71025 | before systrap 4255 | before ptrace 62229 | after systrap 7740 | after ptrace 84375
run 6: native 1833 | in-process systrap 5415 | in-process ptrace 61207 | before systrap 5937 | before ptrace 38000 | after systrap 9954 | after ptrace 46977
signal round trip, ns per signal (10000 signals, 7 runs): median (min-max)
                after ptrace:      71033 (42809-84375)
               after systrap:       6740 (4124-65877)
               before ptrace:      62229 (37758-72026)
              before systrap:       4996 (4255-11425)
           in-process ptrace:      61379 (47056-78372)
          in-process systrap:       5695 (4178-14682)
                      native:       1833 (1527-2366)
```

### Raw output, run B (15 runs, load 72–118)

```
run 0: native 3024 | in-process systrap 10385 | in-process ptrace 51540 | before systrap 61693 | before ptrace 38611 | after systrap 9670 | after ptrace 48367
run 1: native 2211 | in-process systrap 17279 | in-process ptrace 45072 | before systrap 5038 | before ptrace 55764 | after systrap 5021 | after ptrace 78846
run 2: native 1920 | in-process systrap 6960 | in-process ptrace 74204 | before systrap 4788 | before ptrace 65596 | after systrap 7443 | after ptrace 76737
run 3: native 2092 | in-process systrap 5929 | in-process ptrace 64449 | before systrap 5746 | before ptrace 54050 | after systrap 5979 | after ptrace 82648
run 4: native 1965 | in-process systrap 6272 | in-process ptrace 78458 | before systrap 4587 | before ptrace 51583 | after systrap 168303 | after ptrace 48885
run 5: native 5837 | in-process systrap 329304 | in-process ptrace 53144 | before systrap 138153 | before ptrace 34142 | after systrap 74647 | after ptrace 56279
run 6: native 5674 | in-process systrap 264050 | in-process ptrace 90852 | before systrap 140678 | before ptrace 38375 | after systrap 82091 | after ptrace 45687
run 7: native 2342 | in-process systrap 544890 | in-process ptrace 69843 | before systrap 15674 | before ptrace 47904 | after systrap 214350 | after ptrace 51448
run 8: native 2060 | in-process systrap 5814 | in-process ptrace 69508 | before systrap 18316 | before ptrace 42220 | after systrap 13448 | after ptrace 50784
run 9: native 2561 | in-process systrap 17509 | in-process ptrace 59936 | before systrap 5221 | before ptrace 54004 | after systrap 8070 | after ptrace 55571
run 10: native 4500 | in-process systrap 7467 | in-process ptrace 51573 | before systrap 68439 | before ptrace 38179 | after systrap 50548 | after ptrace 54255
run 11: native 2304 | in-process systrap 125941 | in-process ptrace 47700 | before systrap 5254 | before ptrace 33045 | after systrap 115892 | after ptrace 48413
run 12: native 2685 | in-process systrap 77036 | in-process ptrace 107067 | before systrap 461855 | before ptrace 52793 | after systrap 218209 | after ptrace 71028
run 13: native 12293 | in-process systrap 219489 | in-process ptrace 103493 | before systrap 550719 | before ptrace 63136 | after systrap 738763 | after ptrace 111309
run 14: native 4984 | in-process systrap 506830 | in-process ptrace 103178 | before systrap 1600127 | before ptrace 58096 | after systrap 212791 | after ptrace 50008
signal round trip, ns per signal (10000 signals, 15 runs): median (min-max)
                after ptrace:      54255 (45687-111309)
               after systrap:      74647 (5021-738763)
               before ptrace:      51583 (33045-65596)
              before systrap:      18316 (4587-1600127)
           in-process ptrace:      69508 (45072-107067)
          in-process systrap:      17509 (5814-544890)
                      native:       2561 (1920-12293)
```

### Raw output, run C (11 runs, load 125–168)

```
run 0: native 4531 | in-process systrap 59663 | in-process ptrace 41760 | before systrap 272984 | before ptrace 33325 | after systrap 50430 | after ptrace 42296
run 1: native 2678 | in-process systrap 79810 | in-process ptrace 47234 | before systrap 43500 | before ptrace 40557 | after systrap 87974 | after ptrace 43638
run 2: native 2376 | in-process systrap 162478 | in-process ptrace 43558 | before systrap 10065 | before ptrace 34992 | after systrap 47864 | after ptrace 47005
run 3: native 2812 | in-process systrap 348847 | in-process ptrace 48896 | before systrap 171315 | before ptrace 35604 | after systrap 122703 | after ptrace 54585
run 4: native 2439 | in-process systrap 118608 | in-process ptrace 42370 | before systrap 107721 | before ptrace 35799 | after systrap 173163 | after ptrace 48646
run 5: native 2865 | in-process systrap 89671 | in-process ptrace 48706 | before systrap 144951 | before ptrace 115513 | after systrap 1452221 | after ptrace 54311
run 6: native 33079 | in-process systrap 1817508 | in-process ptrace 57354 | before systrap 11608 | before ptrace 33846 | after systrap 21456 | after ptrace 48238
run 7: native 2369 | in-process systrap 80354 | in-process ptrace 61716 | before systrap 2073631 | before ptrace 76558 | after systrap 209150 | after ptrace 46560
run 8: native 2697 | in-process systrap 569680 | in-process ptrace 60242 | before systrap 149432 | before ptrace 50298 | after systrap 597947 | after ptrace 52997
run 9: native 5700 | in-process systrap 249914 | in-process ptrace 79824 | before systrap 259257 | before ptrace 41940 | after systrap 141509 | after ptrace 48483
run 10: native 3614 | in-process systrap 10729 | in-process ptrace 45287 | before systrap 85655 | before ptrace 36171 | after systrap 92520 | after ptrace 55108
signal round trip, ns per signal (10000 signals, 11 runs): median (min-max)
                after ptrace:      48483 (42296-55108)
               after systrap:     122703 (21456-1452221)
               before ptrace:      36171 (33325-115513)
              before systrap:     144951 (10065-2073631)
           in-process ptrace:      48706 (41760-79824)
          in-process systrap:     118608 (10729-1817508)
                      native:       2812 (2369-33079)
```

### Decision

- **systrap:** nothing is decided. In the quietest run (A) the medians are 5.0 µs before and 6.7 µs after, and the minima are 4.3 and 4.1 µs. One wake that falls back from spin to `futex` turns a run into hundreds of µs, so the spread in every run is wider than the gap. By construction the change adds no RPC and no syscall: FP state still moves only at delivery, handler entry and `rt_sigreturn`, as before. Each of those now copies the host image (2432 bytes here) instead of 512 bytes. This needs a quiet host to settle.
- **ptrace:** the change costs about 10 µs per round trip (roughly 15–25 %). In run C every `after` run (42–55 µs) sits above the `before` median (36 µs) and above 8 of the 11 `before` runs. Runs A and B show the same direction, with more overlap. Probable cause, not measured: `NT_X86_XSTATE` `PTRACE_SETREGSET` stages the caller's buffer in a kernel allocation (`vmalloc` in Linux's `xstateregs_set`, recalled from the kernel source, not checked or traced here), whereas the old `NT_PRFPREG` path did not. There are two such sets per signal. This is accepted: without them the guest's vector state is wrong, and ptrace is not the default backend.
## Network attach: start-up, memory and idle timer wakeups (`live_net_guest`)

`rvisor-warden --run` (systrap) on a static guest that prints `ready` and sleeps 1.2 s. Each run measures three things:
- the time from `spawn` to the `ready` line;
- `VmRSS` 100 ms after it;
- the voluntary context switches of the `warden-net-timers` thread over the next second.

The bench alternates run by run between this build and a baseline warden named by `RVISOR_WARDEN_BASELINE_BIN`, 20 runs each, in one invocation.

- **Command:** `RVISOR_WARDEN_BASELINE_BIN=<baseline> cargo test --release -p rvisor-warden --test live_net_guest -- --ignored --nocapture bench`
- **Commit:** `9c180af` (identical code content after rebase onto `#265` `d9315bf` as `3215ca77`; later commit on this branch adds `[min-max]` printing for idle wakeups and the busy-path measurement below). There are two baselines, each built from a clean checkout with `cargo build --release -p rvisor-warden`:
  - `main` `31392da`, a warden with no networking at all;
  - #265 at `cfaba17`, networking with the 5 ms timer tick.
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. Shared host, 1-minute load average 13–18 at the end of the runs.

### Raw output

Annotation: baseline = `main` `31392da` (no networking):

```text
this build: start to ready p50 10.59 ms [9.44-17.10], VmRSS p50 15372 KiB [15288-15408], net timer wakeups per idle second 0 (n=20)
baseline: start to ready p50 9.13 ms [8.24-19.73], VmRSS p50 13928 KiB [13764-14020], net timer wakeups per idle second none (no timer thread) (n=20)
```

Annotation: baseline = `#265` `cfaba17` (5 ms timer tick):

```text
this build: start to ready p50 10.63 ms [9.72-15.23], VmRSS p50 15356 KiB [15248-15412], net timer wakeups per idle second 0 (n=20)
baseline: start to ready p50 9.83 ms [9.01-17.68], VmRSS p50 15536 KiB [15464-15704], net timer wakeups per idle second 196 (n=20)
```

### Busy-path timer-thread wakeups (`bench_busy_send_ack_timer_wakeups`)

After review Finding 3 (waking the timer thread on every socket op while a long timer was armed), `NetSubsystem::park_timers` now publishes `timers_parked_until` and `maybe_wake_tx` wakes only when a strictly earlier deadline is armed (`earliest_timer_armed < parked_until`). Measured in one invocation (5 interleaved trials of 5,000 send-100B + ACK rounds, deadline-driven timer thread vs fixed 5 ms tick thread):

- **Command:** `cargo test --release -p rvisor-kernel-net --test timer_deadlines bench_busy_send_ack_timer_wakeups -- --ignored --nocapture`
- **Commit:** review-fix commit on `net-warden-timers` (code identical to the commit containing this record).
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18 (shared host).

```text
trial 1: deadline-driven=10.87 ms (timer_switches=3) | 5ms-tick=10.67 ms (timer_switches=5)
trial 2: deadline-driven=10.70 ms (timer_switches=2) | 5ms-tick=10.65 ms (timer_switches=5)
trial 3: deadline-driven=11.32 ms (timer_switches=2) | 5ms-tick=11.07 ms (timer_switches=5)
trial 4: deadline-driven=11.13 ms (timer_switches=2) | 5ms-tick=10.88 ms (timer_switches=5)
trial 5: deadline-driven=11.31 ms (timer_switches=2) | 5ms-tick=11.19 ms (timer_switches=5)
```

### Decision

- **Idle wakeups.** The deadline-driven timer thread wakes **0** times per idle second (p50 over 20 runs; that run printed p50 only before `[min-max]` output was added), against **196** with the 5 ms tick. `an_idle_sandbox_has_no_network_timer_wakeups` keeps this as a test (at most 1 wakeup in 1 s).
- **Busy-path wakeups.** Over 5,000 active send+ACK rounds, the deadline-driven thread makes **2–3** voluntary context switches against **5** for the 5 ms tick; elapsed times overlap (`10.70–11.32 ms` vs `10.65–11.19 ms`), confirming no per-op wake storm.
- **Memory.** The network attach (`NetSubsystem`, `/proc/net`, the timer thread) adds about **1.4 MiB** of `VmRSS` to an idle sandbox: p50 15,372 KiB `[15,288–15,408]` against 13,928 KiB `[13,764–14,020]` with no networking (series spreads 120 KiB and 256 KiB; ranges disjoint by 1,268 KiB). Against the 5 ms build (`15,464–15,704`, spread 240 KiB), this build (`15,248–15,412`, spread 164 KiB) is 180 KiB lower with non-overlapping ranges.
- **Start-up.** Start to ready p50 is 10.59 ms with networking and 9.13 ms without, but the ranges overlap (`[9.44–17.10]` against `[8.24–19.73]`). Start-up cost is **not decided** at this resolution; a quiet host is needed to settle it.

## Create to Ready through `rvisor-worker` with and without the NIC attach (`worker_net`, M6 demo 5)

Two in-process `rvisor-worker`s, one started with `--net` and one without, drive real `rvisor-warden` processes on the default `SeccompTrapPlatform`. The test plays the control plane for both. Spawns alternate between the two workers: one without a NIC, then one with. Each spawn is timed from writing its `SpawnBatch` to reading its `SpawnReadyEvent(Ready)`; the guest then exits 0 and its exit is read outside the timed window. With `--net` the timed path also covers the worker's attach (connect to the warden's NIC socket, send the shared-memory NIC, `register_sandbox`) and the warden's receipt of the NIC and start of its pump. Each trial is 100 spawns per worker, and an invocation is 3 trials. With `RVISOR_STAGE_TRACE` set, the worker's `nic_attach` -> `nic_attached` stage is reported per job.

- **Command:** `RVISOR_STAGE_TRACE=<fresh file> cargo test --release -p rvisor-warden --test worker_net -- --ignored --nocapture bench`
- **Commit:** `f9e0c76`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18. The host was shared, with a load average of 107–122 from other agents' builds and tests during both invocations.
- **Exit status:** `0` for both invocations, which ran back to back.

### Raw Output

```text
run 1
trial 0 no NIC: create->Ready p50 89.32 ms p90 187.76 ms p99 1865.98 ms (n=100)
trial 0 NIC   : create->Ready p50 83.56 ms p90 155.63 ms p99 1178.11 ms (n=100)
trial 1 no NIC: create->Ready p50 60.21 ms p90 118.47 ms p99 249.52 ms (n=100)
trial 1 NIC   : create->Ready p50 60.56 ms p90 110.74 ms p99 266.91 ms (n=100)
trial 2 no NIC: create->Ready p50 60.72 ms p90 87.32 ms p99 921.15 ms (n=100)
trial 2 NIC   : create->Ready p50 63.87 ms p90 104.26 ms p99 269.57 ms (n=100)
worker NIC attach stage (connect, send NIC, register): p50 127 us p90 170 us p99 5120 us (n=300)
run 2
trial 0 no NIC: create->Ready p50 63.79 ms p90 94.53 ms p99 1744.44 ms (n=100)
trial 0 NIC   : create->Ready p50 71.53 ms p90 103.02 ms p99 2875.46 ms (n=100)
trial 1 no NIC: create->Ready p50 57.72 ms p90 77.07 ms p99 151.08 ms (n=100)
trial 1 NIC   : create->Ready p50 59.79 ms p90 88.68 ms p99 111.29 ms (n=100)
trial 2 no NIC: create->Ready p50 54.97 ms p90 74.85 ms p99 246.10 ms (n=100)
trial 2 NIC   : create->Ready p50 52.50 ms p90 80.56 ms p99 180.46 ms (n=100)
worker NIC attach stage (connect, send NIC, register): p50 119 us p90 158 us p99 5335 us (n=300)
```

### Decision

The end-to-end comparison decides nothing. Create-to-Ready p50 is 55–89 ms without the NIC and 52–84 ms with it. Within a trial the gap is -6 to +8 ms either way, and the trial-to-trial spread (up to 34 ms) is wider than any gap. p99 is set by host load.

The worker's own share of network setup, measured inside the same runs, is 119–127 us p50 and 158–170 us p90: about 0.2% of a 60 ms create. Its p99 of about 5 ms is scheduling delay on the loaded host. This run does not separate the warden's side (receiving the NIC, starting the pump thread); it sits inside the end-to-end numbers above. M6 demo 5 ("network setup adds nothing measurable to create time") holds at this resolution. A quiet host is needed to bound it tighter.

---

## Guest `clock_gettime(CLOCK_MONOTONIC)` through the vDSO (`vdso_clock`)

Guest-side cost per call of a static musl arm64 guest (`fixtures/vdso_clock.rs`) reading `CLOCK_MONOTONIC`: natively on the container kernel vs under in-process `rvisor-warden` (`RunningSandbox::launch_native`, default arm64 backend `SeccompTrapPlatform` with adaptive hand-off spin after #297 and #565), each through musl's `clock_gettime` (which resolves `__kernel_clock_gettime@LINUX_2.6.39` from `AT_SYSINFO_EHDR`) and as a raw `svc #0`. Timing is the guest's own (`clock_gettime` around the loop), so it is what guest code pays.

- **Command:** `cargo bench -p rvisor-warden --bench vdso_clock` (3 back-to-back invocations; each invocation runs 5 interleaved trials)
- **Commit:** `3f9ceef4` (post-#297 `a6ec20b5` and post-#565 `3f9ceef4`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimised); fixture built via `cargo xtask fixtures --arch arm64` (`aarch64-unknown-linux-musl`)
- **Machine:** Apple M3 Pro (arm64, 11 cores, 18 GiB) running Docker Desktop `rvisor-dev:arm64`: `Linux 6.12.54-linuxkit aarch64`, 11 vCPUs, 7.7 GiB RAM, 4 KiB pages, `CNTFRQ_EL0 = 24 MHz`, THP `[always]`, default Docker seccomp. Shared development host.
- **Exit status:** `0` across all 3 invocations
- **Not measured:** gVisor `runsc` column (`runsc` is not installed in `rvisor-dev:arm64`; native Arm Neoverse-V1 `vdso_clock` + 3-column scoreboards requested in #1048).

### Summary (3 back-to-back runs at `3f9ceef4`, per-run medians)

| case | run 1 median (ns/call) | run 2 median (ns/call) | run 3 median (ns/call) | all-trial min..max (ns/call) | run-loop syscall exits |
|---|---:|---:|---:|---:|---:|
| native Linux, musl vDSO | 16.43 | 16.15 | 16.10 | 15.88..17.39 | 0 |
| native Linux, raw syscall | 168.89 | 164.24 | 165.87 | 163.65..170.31 | 0 |
| rvisor-warden default (`SeccompTrapPlatform`), musl vDSO | 20.23 | 19.84 | 19.92 | 19.61..21.01 | 3 |
| rvisor-warden default (`SeccompTrapPlatform`), raw syscall | 1070.61 | 1042.11 | 1041.65 | 1009.99..2670.12 | 20003 |

### Raw Output

```text
##### invocation 1
runsc: not on PATH, its rows are skipped
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     15.95 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  163.90 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden default, musl vDSO            19.61 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden default, raw syscall        1021.40 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO                     15.98 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  168.89 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden default, musl vDSO            20.27 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden default, raw syscall        1080.38 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO                     16.47 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  168.05 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden default, musl vDSO            20.23 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden default, raw syscall        1070.61 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO                     16.43 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  169.28 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden default, musl vDSO            21.01 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden default, raw syscall        2670.12 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO                     17.39 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  170.31 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden default, musl vDSO            19.98 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden default, raw syscall        1045.37 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 16.43 | 15.95 | 17.39 |
| native Linux, raw syscall | 168.89 | 163.90 | 170.31 |
| rvisor-warden default, musl vDSO | 20.23 | 19.61 | 21.01 |
| rvisor-warden default, raw syscall | 1070.61 | 1021.40 | 2670.12 |
##### invocation 2
runsc: not on PATH, its rows are skipped
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     16.37 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  167.97 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden default, musl vDSO            19.86 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden default, raw syscall        1042.11 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO                     16.15 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  164.67 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden default, musl vDSO            19.74 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden default, raw syscall        1009.99 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO                     15.88 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  163.65 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden default, musl vDSO            19.77 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden default, raw syscall        1028.76 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO                     15.94 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  164.24 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden default, musl vDSO            19.84 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden default, raw syscall        1303.79 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO                     16.15 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  164.16 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden default, musl vDSO            19.90 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden default, raw syscall        1064.43 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 16.15 | 15.88 | 16.37 |
| native Linux, raw syscall | 164.24 | 163.65 | 167.97 |
| rvisor-warden default, musl vDSO | 19.84 | 19.74 | 19.90 |
| rvisor-warden default, raw syscall | 1042.11 | 1009.99 | 1303.79 |
##### invocation 3
runsc: not on PATH, its rows are skipped
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     15.96 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  164.15 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden default, musl vDSO            19.66 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden default, raw syscall        1041.51 ns/call  (run-loop syscall exits: 20003)
trial 2: native Linux, musl vDSO                     16.17 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  166.87 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden default, musl vDSO            20.11 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden default, raw syscall        1052.39 ns/call  (run-loop syscall exits: 20003)
trial 3: native Linux, musl vDSO                     16.15 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  166.62 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden default, musl vDSO            19.93 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden default, raw syscall        1037.07 ns/call  (run-loop syscall exits: 20003)
trial 4: native Linux, musl vDSO                     16.07 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  165.73 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden default, musl vDSO            19.92 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden default, raw syscall        1046.89 ns/call  (run-loop syscall exits: 20003)
trial 5: native Linux, musl vDSO                     16.10 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  165.87 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden default, musl vDSO            19.88 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden default, raw syscall        1041.65 ns/call  (run-loop syscall exits: 20003)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 16.10 | 15.96 | 16.17 |
| native Linux, raw syscall | 165.87 | 164.15 | 166.87 |
| rvisor-warden default, musl vDSO | 19.92 | 19.66 | 20.11 |
| rvisor-warden default, raw syscall | 1041.65 | 1037.07 | 1052.39 |
```

### Findings

- Under the default arm64 `SeccompTrapPlatform` warden (`3f9ceef4`, post-#297 and post-#565), a guest musl `clock_gettime(CLOCK_MONOTONIC)` through the vDSO costs **19.84–20.23 ns/call** (per-run medians; all 15 trials 19.61–21.01 ns), within **+3.7–3.8 ns** of the host kernel's own vDSO (**16.10–16.43 ns/call**), and **~52–53×** faster than trapping the same `svc #0` through `SeccompTrapPlatform` (**1,041.65–1,070.61 ns/call** medians; all 15 trials 1,009.99–2,670.12 ns). The spread on each row is far smaller than the gap between rows.
- Run-loop syscall exits stay at **3** (musl start-up and exit) whatever the vDSO call count; the raw-syscall rows add exactly one exit per call (`20003`). `tests/vdso_arm64.rs` asserts the same thing (0 extra exits for 10,000 calls).
- Decision stands: guests get the vDSO by default on Linux arm64 (`rvisor-warden/src/vdso.rs`).

### Native Arm Neoverse-V1 3-column confirmation (`native | runsc | rvisor`, issue #1048)

Run by the orchestrator on request (issue #1048) at the same commit `3f9ceef4ccd4a332a8e4d3514122cd37e0f4d50f` on a bare AWS `c7g.xlarge` VM (4 vCPU Arm Neoverse-V1 r1p1, 8 GiB RAM, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws aarch64`, `CNTFRQ_EL0 = 1050 MHz`, `Seccomp: 0`, `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `runsc release-20261123.2 --platform=systrap`, `bench` profile). Exit status `0` across all 3 invocations.

| case | run 1 median (ns/call) | run 2 median (ns/call) | run 3 median (ns/call) | all-trial min..max (ns/call) | run-loop syscall exits |
|---|---:|---:|---:|---:|---:|
| native Linux, musl vDSO | 31.44 | 31.41 | 31.43 | 31.27..33.42 | 0 |
| native Linux, raw syscall | 270.22 | 269.07 | 280.66 | 268.38..285.24 | 0 |
| **rvisor-warden default (`SeccompTrapPlatform`), musl vDSO** | **31.60** | **31.60** | **31.61** | **31.60..31.64** | **3** |
| rvisor-warden default (`SeccompTrapPlatform`), raw syscall | 2825.32 | 2870.15 | 2899.76 | 2766.44..2919.10 | 20003 |
| runsc systrap, musl vDSO | 506.36 | 506.63 | 506.47 | 505.97..506.90 | 0 |
| runsc systrap, raw syscall | 4217.85 | 4103.89 | 4079.77 | 3943.99..4760.18 | 0 |

- On native Neoverse-V1, rvisor's arm64 guest vDSO costs **31.60–31.61 ns/call** (all 15 trials `31.60–31.64 ns`), within **+0.17 ns (+0.5%)** of native Linux (`31.41–31.44 ns/call`), **~90–91× faster** than trapping the same `svc #0` (`2,825–2,900 ns/call`), and **16.0× faster** than `runsc --platform=systrap`'s vDSO (`506.36–506.63 ns/call`).

<details><summary>Raw output: native Neoverse-V1 <code>vdso_clock</code> (3 runs, verbatim)</summary>

```text
=== 4. vdso_clock (3 runs) ===
--- vdso_clock run 1 ---
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     31.33 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  278.37 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden default, musl vDSO            31.61 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden default, raw syscall        2824.14 ns/call  (run-loop syscall exits: 20003)
trial 1: runsc systrap, musl vDSO                   506.52 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                4693.08 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     31.44 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  282.84 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden default, raw syscall        2825.32 ns/call  (run-loop syscall exits: 20003)
trial 2: runsc systrap, musl vDSO                   506.21 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                4175.12 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     31.47 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  269.22 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden default, raw syscall        2824.33 ns/call  (run-loop syscall exits: 20003)
trial 3: runsc systrap, musl vDSO                   506.36 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                4217.85 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     31.41 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  270.22 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden default, musl vDSO            31.64 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden default, raw syscall        2883.89 ns/call  (run-loop syscall exits: 20003)
trial 4: runsc systrap, musl vDSO                   506.27 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                4375.98 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     31.45 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  268.38 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden default, raw syscall        2899.25 ns/call  (run-loop syscall exits: 20003)
trial 5: runsc systrap, musl vDSO                   506.50 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                4204.75 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 31.44 | 31.33 | 31.47 |
| native Linux, raw syscall | 270.22 | 268.38 | 282.84 |
| rvisor-warden default, musl vDSO | 31.60 | 31.60 | 31.64 |
| rvisor-warden default, raw syscall | 2825.32 | 2824.14 | 2899.25 |
| runsc systrap, musl vDSO | 506.36 | 506.21 | 506.52 |
| runsc systrap, raw syscall | 4217.85 | 4175.12 | 4693.08 |
step=vdso_clock-1 exit=0
--- vdso_clock run 2 ---
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     31.27 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  268.39 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden default, raw syscall        2899.50 ns/call  (run-loop syscall exits: 20003)
trial 1: runsc systrap, musl vDSO                   506.90 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                4077.20 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     31.41 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  277.35 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden default, raw syscall        2766.44 ns/call  (run-loop syscall exits: 20003)
trial 2: runsc systrap, musl vDSO                   506.39 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                4760.18 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     31.49 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  268.50 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden default, raw syscall        2830.83 ns/call  (run-loop syscall exits: 20003)
trial 3: runsc systrap, musl vDSO                   506.39 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                4103.89 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     33.42 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  282.59 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden default, raw syscall        2870.15 ns/call  (run-loop syscall exits: 20003)
trial 4: runsc systrap, musl vDSO                   506.85 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                4057.42 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     31.36 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  269.07 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden default, musl vDSO            31.61 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden default, raw syscall        2911.63 ns/call  (run-loop syscall exits: 20003)
trial 5: runsc systrap, musl vDSO                   506.63 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                4118.88 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 31.41 | 31.27 | 33.42 |
| native Linux, raw syscall | 269.07 | 268.39 | 282.59 |
| rvisor-warden default, musl vDSO | 31.60 | 31.60 | 31.61 |
| rvisor-warden default, raw syscall | 2870.15 | 2766.44 | 2911.63 |
| runsc systrap, musl vDSO | 506.63 | 506.39 | 506.90 |
| runsc systrap, raw syscall | 4103.89 | 4057.42 | 4760.18 |
step=vdso_clock-2 exit=0
--- vdso_clock run 3 ---
runsc version release-20261123.2
vdso_clock: 5 trials; vDSO 2000000 calls, syscall 200000 native / 20000 sandboxed
trial 1: native Linux, musl vDSO                     31.41 ns/call  (run-loop syscall exits: 0)
trial 1: native Linux, raw syscall                  268.44 ns/call  (run-loop syscall exits: 0)
trial 1: rvisor-warden default, musl vDSO            31.61 ns/call  (run-loop syscall exits: 3)
trial 1: rvisor-warden default, raw syscall        2899.76 ns/call  (run-loop syscall exits: 20003)
trial 1: runsc systrap, musl vDSO                   506.49 ns/call  (run-loop syscall exits: 0)
trial 1: runsc systrap, raw syscall                4023.17 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, musl vDSO                     31.43 ns/call  (run-loop syscall exits: 0)
trial 2: native Linux, raw syscall                  280.84 ns/call  (run-loop syscall exits: 0)
trial 2: rvisor-warden default, musl vDSO            31.61 ns/call  (run-loop syscall exits: 3)
trial 2: rvisor-warden default, raw syscall        2894.28 ns/call  (run-loop syscall exits: 20003)
trial 2: runsc systrap, musl vDSO                   506.47 ns/call  (run-loop syscall exits: 0)
trial 2: runsc systrap, raw syscall                4079.77 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, musl vDSO                     31.43 ns/call  (run-loop syscall exits: 0)
trial 3: native Linux, raw syscall                  271.86 ns/call  (run-loop syscall exits: 0)
trial 3: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 3: rvisor-warden default, raw syscall        2917.50 ns/call  (run-loop syscall exits: 20003)
trial 3: runsc systrap, musl vDSO                   505.97 ns/call  (run-loop syscall exits: 0)
trial 3: runsc systrap, raw syscall                3943.99 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, musl vDSO                     31.50 ns/call  (run-loop syscall exits: 0)
trial 4: native Linux, raw syscall                  285.24 ns/call  (run-loop syscall exits: 0)
trial 4: rvisor-warden default, musl vDSO            31.62 ns/call  (run-loop syscall exits: 3)
trial 4: rvisor-warden default, raw syscall        2919.10 ns/call  (run-loop syscall exits: 20003)
trial 4: runsc systrap, musl vDSO                   506.45 ns/call  (run-loop syscall exits: 0)
trial 4: runsc systrap, raw syscall                4246.36 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, musl vDSO                     31.38 ns/call  (run-loop syscall exits: 0)
trial 5: native Linux, raw syscall                  280.66 ns/call  (run-loop syscall exits: 0)
trial 5: rvisor-warden default, musl vDSO            31.60 ns/call  (run-loop syscall exits: 3)
trial 5: rvisor-warden default, raw syscall        2857.62 ns/call  (run-loop syscall exits: 20003)
trial 5: runsc systrap, musl vDSO                   506.62 ns/call  (run-loop syscall exits: 0)
trial 5: runsc systrap, raw syscall                4195.71 ns/call  (run-loop syscall exits: 0)

| case | median ns/call | min | max |
|---|---|---|---|
| native Linux, musl vDSO | 31.43 | 31.38 | 31.50 |
| native Linux, raw syscall | 280.66 | 268.44 | 285.24 |
| rvisor-warden default, musl vDSO | 31.61 | 31.60 | 31.62 |
| rvisor-warden default, raw syscall | 2899.76 | 2857.62 | 2919.10 |
| runsc systrap, musl vDSO | 506.47 | 505.97 | 506.62 |
| runsc systrap, raw syscall | 4079.77 | 3943.99 | 4246.36 |
step=vdso_clock-3 exit=0
```

</details>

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

---

## 3-Column M6 Demo 1: Stock Ubuntu 24.04 `apt-get` + TLS 1.3 HTTPS (`m6_demo1_ubuntu_apt`)

Head-to-head wall-clock comparison of stock Ubuntu 24.04 `apt-get update`, package installation, and TLS 1.3 HTTPS fetches across three columns on the same host in back-to-back runs:
1. **native Linux:** unprivileged `unshare -Urmpf --mount-proc` + `chroot` on a fresh copy of `ubuntu-rootfs` (with `/dev/{null,zero,full,random,urandom,tty}` and `/proc` bind-mounted, copy prepared outside the timed window).
2. **gVisor `runsc`:** `runsc --platform=systrap --rootless --ignore-cgroups --network=host run` on a fresh copy of `ubuntu-rootfs` (copy + OCI `config.json` prepared outside the timed window).
3. **`rvisor`:** `rvisor-worker --net --egress-uplink host` + `rvisor-warden` (`SeccompTrapPlatform`) with full userspace TCP/IP stack (`rvisor-kernel-net`), shared-memory NIC, virtual `Switch` + DNS proxy (`100.64.0.53` -> `SystemUpstreamResolver`), and `HostSocketUplink` (image ingested once outside the timed window; each trial times `SpawnBatch` -> `Ready` -> `ExitReport` on a fresh sandbox).

Two workloads are measured (3 trials each, alternating all three columns per trial):
- **Workload B (Hermetic local-mirror HTTP + TLS 1.3 HTTPS):** `apt-get update` + `apt-get install -y hello-rvisor` over local HTTP, verify `/usr/bin/hello-rvisor`, then `apt-get update` + `apt-get install -y hello-rvisor-tls` over local TLS 1.3-only HTTPS (`rustls`), verify `/usr/bin/hello-rvisor-tls`.
- **Workload A (Real public internet):** `apt-get update` against real `archive.ubuntu.com` / `security.ubuntu.com` (with default `HostSocketUplink` SSRF guardrails active and no `--egress-uplink-allow` overrides), `apt-get install -y --no-install-recommends curl ca-certificates`, and `curl -fsSI https://example.com` (verifying `HTTP/1.1 200` or `HTTP/2 200`).

Both workloads pass identical `apt-get` options across all three columns: `-o APT::Sandbox::User=root`, `-o Acquire::Languages=none`, `-o Dir::Cache::pkgcache=""`, `-o Dir::Cache::srcpkgcache=""` (avoids `msync(2)`, currently `ENOSYS` in `rvisor-kernel-sys`), plus `-o APT::Cache-Start=100000000` (avoids `DynamicMMap` `mremap(2)` growth beyond 24 MiB on full Ubuntu indexes) and `-o Acquire::GzipIndexes=true` on Workload A.

- **Commands:**
  - Workload B: `cargo test --release -p rvisor-warden --test m6_demo1_ubuntu_apt bench_m6_demo1_hermetic_3col -- --ignored --nocapture`
  - Workload A: `cargo test --release -p rvisor-warden --test m6_demo1_ubuntu_apt bench_m6_demo1_real_internet_3col -- --ignored --nocapture`
- **Commit:** `fbdb0507` (branch `net-step2-m6-demo1`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`opt-level = 3`)
- **Comparator:** gVisor `runsc version release-20261123.2`, `--platform=systrap --rootless --ignore-cgroups --network=host`
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages), 78 GiB RAM, Ubuntu 24.04 under WSL2, **Linux `6.18.58.1-microsoft-standard-WSL2`**. Shared host; 1-minute load average `5.23` at start and `9.85` at end.
- **Exit status:** `0` for both commands.

### Raw Output

```text
=== M6 Demo 1 Workload B (Hermetic HTTP + TLS 1.3 HTTPS apt-get) ===
trials=3  runsc_version=runsc version release-20261123.2  runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=host  rvisor_platform=systrap
trial 1: native=687.7 ms | runsc=1656.7 ms | rvisor=1092.2 ms
trial 2: native=615.7 ms | runsc=1601.3 ms | rvisor=1014.9 ms
trial 3: native=608.2 ms | runsc=1607.3 ms | rvisor=1075.4 ms
| Workload B: Hermetic HTTP + TLS 1.3 apt-get (3 trials) | 615.7 ms (608.2..687.7) | 1607.3 ms (1601.3..1656.7) | 1075.4 ms (1014.9..1092.2) |

=== M6 Demo 1 Workload A (Real-Internet apt-get update + install curl ca-certificates + HTTPS example.com) ===
trials=3  runsc_version=runsc version release-20261123.2  runsc_flags=--platform=systrap --rootless --ignore-cgroups --network=host  rvisor_platform=systrap
trial 1: native=5967.5 ms | runsc=16274.5 ms | rvisor=17134.0 ms
trial 2: native=5137.7 ms | runsc=16222.3 ms | rvisor=13114.4 ms
trial 3: native=34346.5 ms | runsc=31197.9 ms | rvisor=16244.2 ms
| Workload A: Real-Internet apt-get + curl HTTPS (3 trials) | 5967.5 ms (5137.7..34346.5) | 16274.5 ms (16222.3..31197.9) | 16244.2 ms (13114.4..17134.0) |
```

### Summary (3 trials: median (min..max))

| Workload | native Linux (`unshare` + `chroot`) | gVisor `runsc` (`systrap`, `--network=host`) | `rvisor` (`systrap`, userspace net + `HostSocketUplink`) |
|---|---|---|---|
| Workload B: Hermetic HTTP + TLS 1.3 `apt-get` | `615.7 ms (608.2..687.7)` | `1607.3 ms (1601.3..1656.7)` | `1075.4 ms (1014.9..1092.2)` |
| Workload A: Real-Internet `apt-get` + `curl` HTTPS | `5967.5 ms (5137.7..34346.5)` | `16274.5 ms (16222.3..31197.9)` | `16244.2 ms (13114.4..17134.0)` |

### Findings & What Was Not Measured

1. **Decided (Workload B — hermetic):** `rvisor` (`1075.4 ms`, range `1014.9..1092.2 ms`) is **1.49× faster** (`-531.9 ms`, `-33.1%`) than `runsc` (`1607.3 ms`, range `1601.3..1656.7 ms`) with disjoint ranges across all 3 trials, even though `rvisor` routes all traffic through its userspace TCP/IP stack, shared-memory NIC, virtual switch, and `HostSocketUplink` while `runsc` uses `--network=host`.
2. **Not decided on speed (Workload A — real internet):** `rvisor` (`16244.2 ms`, range `13114.4..17134.0 ms`) and `runsc` (`16274.5 ms`, range `16222.3..31197.9 ms`) have overlapping ranges dominated by external Ubuntu mirror / CDN latency (trial 3 spiked on upstream fetches for both native Linux and `runsc`). The workload confirms end-to-end real-internet DNS resolution, HTTP package downloads, `dpkg` + `ca-certificates` installation, and TLS 1.3 HTTPS (`https://example.com`) through `rvisor-worker --net --egress-uplink host` with default SSRF guardrails active.
3. **Real-internet blockers found and fixed during bring-up:**
   - `WorkerNet::start` previously wired `NoUpstream` even when `--egress-uplink host` was enabled; added `SystemUpstreamResolver` (forwarding wire DNS queries to `/etc/resolv.conf` nameservers over UDP/53) in `rvisor-worker-switch` and wired it for `EgressUplinkMode::Host`.
   - Added `IP_RECVERR` (`IPPROTO_IP`, 11) and `IPV6_RECVERR` (`IPPROTO_IPV6`, 25) in `rvisor-kernel-net/src/sockopt/` (glibc 2.39 aborts UDP DNS if `setsockopt(IP_RECVERR)` returns `ENOPROTOOPT`).
   - `sendmmsg(2)` in `rvisor-kernel-sys/src/sys/sendmmsg.rs` (x86_64 `307`, arm64 `269`, landed on `main` via `#1090`; glibc 2.39 uses `sendmmsg` for parallel `A` + `AAAA` DNS queries without falling back to `sendto`, with regression coverage added in `socket_syscalls.rs`).
   - Added `ExtentFsBacking::usage()` in `rvisor-kernel-fs/src/extentfs.rs` (reporting 256 MiB / 65,536 inodes free, matching unlimited `TmpFs`, so `statfs` does not report 0 free blocks to `apt-get`).
4. **Not measured on this host:** `runsc --network=sandbox` (requires privileged/netns setup; only `--network=host` was measured), `runsc --platform=kvm`, `rvisor --platform=kvm`, bare-metal Linux, `arm64`, and an idle host.

---

## Process creation: fork + execve + exit + wait4 by backend (`process_churn`, issues 1416 and 1483)

Measures guest process creation (`fork` + `execve` + `exit` + `wait4`) by running the static musl BusyBox loop `i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done` for `N ∈ {0, 200, 800}` in a minimal BusyBox root across four columns in the same invocation: native Linux (`unshare -Ur --root=<root>`) and `rvisor-warden --rootfs <root> --run /bin/sh` on `systrap`, `ptrace`, and `kvm`. Each `(column, N)` runs 1 warm-up followed by 5 timed runs (interleaved across columns per run, fresh process per run). The per-iteration slope is `(median(800) - median(0)) / 800` in microseconds; `N = 0` is also reported separately as start-up time.

- **Command:** `cargo xtask fixtures --arch x86_64`, then `cargo bench -p rvisor-warden --bench process_churn` run three times back to back
- **Commit:** base commit `0ddf0b1fba16fcb4b2f4ed5c43843d7a56f674ce` (the `process_churn` bench target itself was not yet committed at `0ddf0b1fba16fcb4b2f4ed5c43843d7a56f674ce`; no product code under `src/` differed from that commit)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`optimized`, `rvisor-warden v1` built alongside the bench target)
- **Machine:** Intel(R) Xeon(R) 6975P-C (192 logical CPUs, `x86_64`, 64-byte cache lines, 4 KiB pages), 371 GiB RAM, Amazon EC2 `c8i.48xlarge` virtual machine (`hypervisor` CPU flag, nested `/dev/kvm` enabled), Linux `7.0.0-1017-aws`
- **Host load:** shared machine; 1-minute load average `7.77` before run 1 and `3.41` after run 3
- **Exit status:** `0` for all three runs
- **Not verified here:** `arm64`, bare-metal Linux (non-nested KVM), and an unshared/idle host.

### Three-Run Slope Summary (`(median(800) - median(0)) / 800`, us/iter)

| Column | Run 1 (us/iter) | Run 2 (us/iter) | Run 3 (us/iter) | Median (us/iter) | Min..Max (us/iter) | Spread (max - min) |
|---|---:|---:|---:|---:|---:|---:|
| `native` | `300.8` | `276.9` | `272.7` | `276.9` | `272.7..300.8` | `28.1` |
| `systrap` | `3473.7` | `3724.7` | `3310.1` | `3473.7` | `3310.1..3724.7` | `414.6` |
| `ptrace` | `3462.6` | `3500.1` | `3470.4` | `3470.4` | `3462.6..3500.1` | `37.5` |
| `kvm` | `4373.6` | `4511.7` | `4355.2` | `4373.6` | `4355.2..4511.7` | `156.5` |

### Raw Output (Run 1 of 3)

```text
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=7.77 after=6.53
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.41 (1.30..1.44) | 8.70 (7.92..9.05) | 7.49 (7.21..7.62) | 36.14 (34.05..39.93) |
| Wall time (N=200), ms | 62.76 (57.87..67.96) | 682.56 (634.73..702.69) | 711.58 (684.82..1121.90) | 904.89 (889.81..919.27) |
| Wall time (N=800), ms | 242.01 (219.19..243.43) | 2787.63 (2544.22..3059.26) | 2777.61 (2710.54..3051.26) | 3535.00 (3468.17..3661.95) |
| Slope (0..800), us/iter | 300.8 | 3473.7 | 3462.6 | 4373.6 |
| Slope ratio vs native | 1.00x | 11.55x | 11.51x | 14.54x |
```

### Raw Output (Run 2 of 3)

```text
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=6.53 after=4.20
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.37 (1.22..1.52) | 8.67 (8.19..10.04) | 7.54 (6.79..8.11) | 32.72 (26.13..35.23) |
| Wall time (N=200), ms | 59.34 (58.71..63.92) | 743.84 (690.77..755.58) | 693.28 (685.98..703.96) | 900.17 (889.63..936.86) |
| Wall time (N=800), ms | 222.86 (214.83..228.88) | 2988.44 (2809.32..3195.78) | 2807.60 (2697.62..2840.48) | 3642.09 (3366.70..3675.05) |
| Slope (0..800), us/iter | 276.9 | 3724.7 | 3500.1 | 4511.7 |
| Slope ratio vs native | 1.00x | 13.45x | 12.64x | 16.30x |
```

### Raw Output (Run 3 of 3)

```text
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=4.20 after=3.41
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.32 (1.11..1.48) | 8.23 (7.16..10.16) | 7.90 (7.45..8.08) | 32.39 (27.93..35.57) |
| Wall time (N=200), ms | 57.45 (56.39..67.56) | 658.50 (632.65..947.12) | 686.69 (679.07..712.27) | 925.06 (873.54..935.70) |
| Wall time (N=800), ms | 219.49 (211.04..242.03) | 2656.33 (2456.91..2846.45) | 2784.22 (2765.55..3112.21) | 3516.55 (3482.67..3682.88) |
| Slope (0..800), us/iter | 272.7 | 3310.1 | 3470.4 | 4355.2 |
| Slope ratio vs native | 1.00x | 12.14x | 12.73x | 15.97x |
```

### What was decided

Nothing. This section records the committed baseline against which subsequent changes for issues #1416 and #1483 will be measured. The measurement host is a shared Amazon EC2 virtual machine (`c8i.48xlarge`) with nested virtualisation, so the `kvm` column is not a bare-metal number and run-to-run spread on all columns is as measured above.

---

## Task Thread Pool Comparison (`process_churn`, issue #1416)

Compares the two `WardenSpawner` modes on `process_churn` (`N ∈ {0, 200, 800}`, 1 warm-up + 5 timed runs per `(column, N)` per invocation) selected via `--pool <off|default>` (`RVISOR_TASK_POOL`):
- `off`: baseline behaviour — no parking, a fresh host thread and vCPU per guest task, both destroyed on exit.
- `default`: park up to `MAX_IDLE_TASK_THREADS` (`8`) finished worker threads (dropping `Arc<Kernel>` and `RegisteredThread` before parking) across every backend; each task still gets a fresh vCPU that is destroyed before the thread parks.

- **Command:** `cargo xtask fixtures --arch x86_64`, then 3 interleaved rounds (`off`, `default` × 3) in one session:
  ```text
  for round in 1 2 3; do
    for mode in off default; do
      cargo bench -p rvisor-warden --bench process_churn -- --pool "$mode"
    done
  done
  ```
- **Commit:** `525ca1e8a72135187a815a8c1cb1f55a2f49dd4d` (measured on this tree before it was committed; the branch was cut from `2290cb97dde8b12a1d4e20eb22a792655249232f`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`optimized`, `rvisor-warden v1` built alongside the bench target)
- **Machine:** Intel(R) Xeon(R) 6975P-C (192 logical CPUs, `x86_64`, 64-byte cache lines, 4 KiB pages), 371 GiB RAM, virtual machine with nested `/dev/kvm`, Linux `7.0.0-1017-aws`
- **Host load (1m / 5m / 15m):** shared machine; Round 1 before `2.41 2.14 3.26` / after `2.88 2.27 3.14`; Round 2 before `2.88 2.27 3.14` / after `1.60 2.10 2.96`; Round 3 before `1.60 2.10 2.96` / after `1.46 1.97 2.80`
- **Exit status:** `0` across all 6 invocations
- **Not verified here:** `arm64`, bare-metal Linux (non-nested KVM), and an unshared/idle host.

### Three-Round Interleaved Slope Summary (`(median(800) - median(0)) / 800`, us/iter)

| Column | Variant | R1 (us/iter) | R2 (us/iter) | R3 (us/iter) | Median (us/iter) | Min..Max (us/iter) | Spread | Delta vs `off` (median) |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| `native` | `off` | `276.3` | `272.6` | `280.8` | `276.3` | `272.6..280.8` | `8.2` | — |
| `native` | `default` | `291.9` | `276.2` | `279.6` | `279.6` | `276.2..291.9` | `15.7` | `+3.3` (`+1.2%`, overlaps; control) |
| `systrap` | `off` | `3501.6` | `3596.9` | `3453.1` | `3501.6` | `3453.1..3596.9` | `143.8` | — |
| `systrap` | `default` | `3308.9` | `3259.5` | `3412.7` | `3308.9` | `3259.5..3412.7` | `153.2` | `-192.7` (`-5.5%`, no overlap between rounds) |
| `ptrace` | `off` | `3606.3` | `3608.3` | `3613.4` | `3608.3` | `3606.3..3613.4` | `7.1` | — |
| `ptrace` | `default` | `3411.6` | `3544.4` | `3685.4` | `3544.4` | `3411.6..3685.4` | `273.8` | `-63.9` (`-1.8%`, overlaps; undecided) |
| `kvm` | `off` | `4206.1` | `4296.5` | `4236.4` | `4236.4` | `4206.1..4296.5` | `90.4` | — |
| `kvm` | `default` | `4033.5` | `3953.9` | `3978.5` | `3978.5` | `3953.9..4033.5` | `79.6` | `-257.9` (`-6.1%`, no overlap between rounds) |

### Raw Output (Rounds 1–3, Interleaved `off` / `default`)

```text
=== ROUND 1 LOADAVG_BEFORE: 2.41 2.14 3.26 2/2903 2973696 ===
=== ROUND 1 MODE off ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      off
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=3.15 after=1.90
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.48 (1.41..1.90) | 9.15 (7.79..10.60) | 7.52 (7.10..8.15) | 31.76 (25.50..33.48) |
| Wall time (N=200), ms | 58.53 (56.39..60.07) | 708.59 (696.97..774.57) | 718.69 (713.22..722.15) | 885.48 (877.37..933.17) |
| Wall time (N=800), ms | 222.48 (217.89..244.39) | 2810.46 (2565.13..3117.32) | 2892.55 (2883.52..2922.21) | 3396.65 (3332.89..3616.00) |
| Slope (0..800), us/iter | 276.3 | 3501.6 | 3606.3 | 4206.1 |
| Slope ratio vs native | 1.00x | 12.68x | 13.05x | 15.23x |

=== ROUND 1 MODE default ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=1.90 after=2.88
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.41 (1.26..1.81) | 9.13 (8.15..9.85) | 7.77 (7.41..8.55) | 32.20 (29.10..37.28) |
| Wall time (N=200), ms | 66.83 (60.61..70.99) | 657.11 (653.50..716.02) | 700.45 (651.19..743.61) | 798.63 (782.69..844.20) |
| Wall time (N=800), ms | 234.97 (223.35..245.29) | 2656.28 (2612.50..2702.07) | 2737.08 (2638.59..2970.56) | 3258.99 (3207.46..3350.36) |
| Slope (0..800), us/iter | 291.9 | 3308.9 | 3411.6 | 4033.5 |
| Slope ratio vs native | 1.00x | 11.33x | 11.69x | 13.82x |
=== ROUND 1 LOADAVG_AFTER: 2.88 2.27 3.14 4/3034 3106537 ===

=== ROUND 2 LOADAVG_BEFORE: 2.88 2.27 3.14 6/3034 3106538 ===
=== ROUND 2 MODE off ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      off
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=2.88 after=2.37
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.43 (1.13..1.50) | 9.04 (8.37..11.81) | 8.10 (7.25..8.75) | 31.00 (27.44..39.46) |
| Wall time (N=200), ms | 59.35 (56.04..62.86) | 711.20 (678.09..755.89) | 723.32 (701.75..730.10) | 911.98 (880.01..928.16) |
| Wall time (N=800), ms | 219.55 (214.84..226.76) | 2886.52 (2811.31..3024.51) | 2894.74 (2743.97..2929.14) | 3468.18 (3352.53..3503.25) |
| Slope (0..800), us/iter | 272.6 | 3596.9 | 3608.3 | 4296.5 |
| Slope ratio vs native | 1.00x | 13.19x | 13.23x | 15.76x |

=== ROUND 2 MODE default ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=2.37 after=1.60
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.40 (1.29..1.86) | 8.21 (7.87..8.82) | 7.78 (6.96..8.25) | 29.73 (27.84..35.46) |
| Wall time (N=200), ms | 57.48 (55.75..60.43) | 687.68 (586.77..777.49) | 695.54 (660.85..746.71) | 845.64 (789.80..851.48) |
| Wall time (N=800), ms | 222.34 (215.45..244.02) | 2615.84 (2574.77..2787.47) | 2843.30 (2817.18..3062.36) | 3192.83 (3086.83..3207.23) |
| Slope (0..800), us/iter | 276.2 | 3259.5 | 3544.4 | 3953.9 |
| Slope ratio vs native | 1.00x | 11.80x | 12.83x | 14.32x |
=== ROUND 2 LOADAVG_AFTER: 1.60 2.10 2.96 2/2919 3237781 ===

=== ROUND 3 LOADAVG_BEFORE: 1.60 2.10 2.96 4/2919 3237782 ===
=== ROUND 3 MODE off ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      off
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=1.60 after=1.78
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.41 (1.31..1.66) | 8.62 (7.98..9.89) | 7.46 (7.37..7.69) | 32.59 (26.84..35.98) |
| Wall time (N=200), ms | 59.13 (56.92..61.72) | 729.55 (621.39..751.72) | 715.97 (666.23..746.64) | 889.81 (877.64..933.69) |
| Wall time (N=800), ms | 226.03 (221.45..245.55) | 2771.07 (2653.91..2857.83) | 2898.19 (2882.58..3041.64) | 3421.68 (3326.36..3475.37) |
| Slope (0..800), us/iter | 280.8 | 3453.1 | 3613.4 | 4236.4 |
| Slope ratio vs native | 1.00x | 12.30x | 12.87x | 15.09x |

=== ROUND 3 MODE default ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=1.78 after=1.46
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.46 (1.30..1.53) | 9.09 (7.66..10.05) | 7.80 (7.31..8.29) | 28.99 (27.25..32.98) |
| Wall time (N=200), ms | 65.52 (58.46..70.84) | 666.81 (657.27..671.22) | 741.87 (641.61..743.82) | 793.77 (789.05..857.02) |
| Wall time (N=800), ms | 225.12 (220.42..250.24) | 2739.26 (2634.46..3127.57) | 2956.16 (2612.99..3020.54) | 3211.82 (3161.11..3217.10) |
| Slope (0..800), us/iter | 279.6 | 3412.7 | 3685.4 | 3978.5 |
| Slope ratio vs native | 1.00x | 12.21x | 13.18x | 14.23x |
=== ROUND 3 LOADAVG_AFTER: 1.46 1.97 2.80 2/2912 3368092 ===
```

### What was decided

**Adopted: bounded task-thread pool (`MAX_IDLE_TASK_THREADS = 8`) enabled by default on every backend, with per-task vCPU create/destroy.**

- **`kvm` (nested x86-64):** No overlap between rounds (`3953.9..4033.5` vs `4206.1..4296.5 us/iter`), with a median reduction of `-257.9 us/iter` (`-6.1%`) and a `172.6 us/iter` min-to-max separation that exceeds both spreads (`79.6` and `90.4 us/iter`).
- **`systrap` (x86-64):** No overlap between rounds (`3259.5..3412.7` vs `3453.1..3596.9 us/iter`), with a median reduction of `-192.7 us/iter` (`-5.5%`); the min-to-max separation (`40.4 us/iter`) is smaller than either spread (`153.2` and `143.8 us/iter`).
- **`ptrace` (x86-64):** Ranges overlap (`3411.6..3685.4` vs `3606.3..3613.4 us/iter`, median `-63.9 us/iter`, `default` spread `273.8 us/iter`), so `ptrace` is undecided on this shared host.
- **vCPU reuse deferred:** Keeping the vCPU as well measured about 0.74 ms less per iteration on nested KVM in an earlier version of this pull request and was removed because of the defect in #1693.
- **Pool bound (`MAX_IDLE_TASK_THREADS = 8`):** Serial process creation needs 1 parked thread for 100% reuse; capping at 8 covers typical short shell pipelines and small thread bursts while keeping idle overhead bounded to 8 host threads, 0 live vCPUs, and 0 `QuiescenceDomain` slots.

---

## Task Pool vCPU Reuse Comparison (`process_churn`, issues #1693 and #1830)

Compares the two pooled `WardenSpawner` modes on `process_churn` (`N ∈ {0, 200, 800}`, 1 warm-up + 5 timed runs per `(column, N)` per invocation), both in one invocation via `--pool threads,default` (`RVISOR_TASK_POOL`):
- `threads`: park up to `MAX_IDLE_TASK_THREADS` (`8`) finished worker threads; the vCPU is destroyed before parking and each task gets a fresh one (what `default` did before this change).
- `default`: the parked thread also keeps its vCPU, reset with `Platform::reset_vcpu`, for the next task. On a backend that returns `Unsupported` (x86-64 `ptrace`, the only one today) the pool stops asking after the first park and behaves as `threads`.

- **Command:** `cargo xtask fixtures --arch x86_64`, then three back-to-back invocations of:
  ```text
  cargo bench -p rvisor-warden --bench process_churn -- --pool threads,default
  ```
- **Commit:** `82bfef7b4785e22bfb155eba209c20c6262f7a9a`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`optimized`, `rvisor-warden v1` built alongside the bench target)
- **Machine:** Intel(R) Xeon(R) 6975P-C (192 logical CPUs, `x86_64`, 64-byte cache lines, 4 KiB pages), 371 GiB RAM, virtual machine with nested `/dev/kvm`, Linux `7.0.0-1017-aws`
- **Host load (1m / 5m / 15m):** shared machine, other builds and tests running; Run 1 before `12.77 11.80 10.44` / after `4.75 9.01 9.59`; Run 2 before `4.75 9.01 9.59` / after `4.23 7.47 8.95`; Run 3 before `4.23 7.47 8.95` / after `8.66 7.77 8.84`
- **Exit status:** `0` for all 3 invocations
- **Not verified here:** `arm64`, bare-metal Linux (non-nested KVM), and an unshared/idle host.

### Three-Run Slope Summary (`(median(800) - median(0)) / 800`, us/iter)

| Column | Variant | R1 (us/iter) | R2 (us/iter) | R3 (us/iter) | Median (us/iter) | Min..Max (us/iter) | Spread | Delta vs `threads` (median) | Per-run delta (`default - threads`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `native` | `—` | `299.6` | `295.3` | `305.6` | `299.6` | `295.3..305.6` | `10.3` | — | — |
| `systrap` | `threads` | `2483.3` | `2546.7` | `2707.1` | `2546.7` | `2483.3..2707.1` | `223.8` | — | — |
| `systrap` | `default` | `2454.0` | `2563.4` | `2628.6` | `2563.4` | `2454.0..2628.6` | `174.6` | `+16.7` (`+0.7%`) | `-29.3`, `+16.7`, `-78.5` |
| `ptrace` | `threads` | `3670.8` | `3662.1` | `3846.0` | `3670.8` | `3662.1..3846.0` | `183.9` | — | — |
| `ptrace` | `default` | `3667.9` | `3676.5` | `3803.1` | `3676.5` | `3667.9..3803.1` | `135.2` | `+5.7` (`+0.2%`) | `-2.9`, `+14.4`, `-42.9` |
| `kvm` | `threads` | `4006.2` | `4197.4` | `4115.9` | `4115.9` | `4006.2..4197.4` | `191.2` | — | — |
| `kvm` | `default` | `3334.7` | `3379.8` | `3340.1` | `3340.1` | `3334.7..3379.8` | `45.1` | `-775.8` (`-18.8%`) | `-671.5`, `-817.6`, `-775.8` |

### What was decided

- **`kvm`: reuse is faster, and stays on by default.** The slope falls from `4006.2..4197.4` to `3334.7..3379.8` us/iter. The ranges do not overlap: the slowest `default` run is `626.4` us/iter below the fastest `threads` run, against a wider spread of `191.2` us/iter. Per run the saving is `671.5`, `817.6` and `775.8` us per `fork` + `execve` + `exit` + `wait4`. The backend-level benchmark (`vcpu_reuse` in `crates/rvisor-kernel-platform/BENCHMARKS.md`) measured `630.96..641.02` us saved per vCPU on the same kind of host; the warden-level saving is at or above that in every run.
- **`systrap`: nothing decided on cost.** `2483.3..2707.1` against `2454.0..2628.6` us/iter; the ranges overlap and the per-run difference changes sign. Consistent with `vcpu_reuse`, where a systrap vCPU costs about 2 us either way. Reuse stays on there because one rule for every backend is simpler and nothing shows a cost.
- **`ptrace`: nothing decided, as expected.** `reset_vcpu` returns `Unsupported`, so after the first park the two modes run the same code. `3662.1..3846.0` against `3667.9..3803.1` us/iter.
- **`RVISOR_TASK_POOL` stays** with `off`, `threads` and `default`, as the switch this benchmark compares with.

### Raw Output (Runs 1–3)

```text
=== RUN 1 LOADAVG_BEFORE: 12.77 11.80 10.44 4/8325 3158391 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      threads,default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=12.77 after=4.75
backends:       native, systrap/threads, systrap/default, ptrace/threads, ptrace/default, kvm/threads, kvm/default

| Metric | native | systrap/threads | systrap/default | ptrace/threads | ptrace/default | kvm/threads | kvm/default |
|---|---:|---:|---:|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.23 (1.12..1.36) | 9.44 (7.52..10.14) | 7.66 (7.17..8.11) | 7.64 (7.39..7.71) | 7.12 (6.98..7.36) | 34.78 (30.99..37.32) | 34.46 (26.46..35.81) |
| Wall time (N=200), ms | 64.78 (61.63..65.24) | 506.21 (499.90..539.40) | 488.05 (483.00..530.94) | 730.71 (710.09..750.08) | 725.55 (712.82..752.37) | 823.27 (819.95..835.16) | 691.96 (688.69..739.36) |
| Wall time (N=800), ms | 240.95 (239.19..245.05) | 1996.05 (1947.40..2030.46) | 1970.90 (1937.17..2139.59) | 2944.29 (2923.40..2965.80) | 2941.43 (2896.49..2981.92) | 3239.72 (3217.10..3368.23) | 2702.21 (2666.75..2722.63) |
| Slope (0..800), us/iter | 299.6 | 2483.3 | 2454.0 | 3670.8 | 3667.9 | 4006.2 | 3334.7 |
| Slope ratio vs native | 1.00x | 8.29x | 8.19x | 12.25x | 12.24x | 13.37x | 11.13x |
=== RUN 1 EXIT=0 LOADAVG_AFTER: 4.75 9.01 9.59 3/8324 3298641 ===
=== RUN 2 LOADAVG_BEFORE: 4.75 9.01 9.59 4/8324 3298642 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      threads,default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=4.75 after=4.23
backends:       native, systrap/threads, systrap/default, ptrace/threads, ptrace/default, kvm/threads, kvm/default

| Metric | native | systrap/threads | systrap/default | ptrace/threads | ptrace/default | kvm/threads | kvm/default |
|---|---:|---:|---:|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.48 (1.07..2.03) | 8.30 (7.35..10.24) | 7.71 (7.10..9.39) | 8.30 (7.36..10.26) | 7.35 (6.91..9.53) | 33.70 (30.18..37.86) | 31.98 (27.33..42.45) |
| Wall time (N=200), ms | 63.52 (60.13..64.69) | 495.52 (484.50..535.37) | 524.95 (492.72..536.56) | 721.79 (694.63..776.31) | 715.94 (701.00..731.83) | 838.08 (822.24..865.86) | 707.02 (692.90..733.09) |
| Wall time (N=800), ms | 237.71 (229.41..270.20) | 2045.67 (1979.90..2293.57) | 2058.44 (2009.81..2208.96) | 2937.98 (2784.08..3042.55) | 2948.52 (2936.62..3110.37) | 3391.59 (3249.42..3405.96) | 2735.80 (2666.42..2753.62) |
| Slope (0..800), us/iter | 295.3 | 2546.7 | 2563.4 | 3662.1 | 3676.5 | 4197.4 | 3379.8 |
| Slope ratio vs native | 1.00x | 8.62x | 8.68x | 12.40x | 12.45x | 14.21x | 11.45x |
=== RUN 2 EXIT=0 LOADAVG_AFTER: 4.23 7.47 8.95 3/8300 3444800 ===
=== RUN 3 LOADAVG_BEFORE: 4.23 7.47 8.95 4/8300 3444801 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      threads,default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         7.0.0-1017-aws
cpu:            Intel(R) Xeon(R) 6975P-C
logical_cpus:   192
virtualization: yes (hypervisor flag; Amazon EC2 c8i.48xlarge)
loadavg_1m:     before=4.14 after=8.66
backends:       native, systrap/threads, systrap/default, ptrace/threads, ptrace/default, kvm/threads, kvm/default

| Metric | native | systrap/threads | systrap/default | ptrace/threads | ptrace/default | kvm/threads | kvm/default |
|---|---:|---:|---:|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.51 (1.29..1.79) | 8.95 (8.86..9.39) | 8.24 (8.09..13.05) | 7.73 (7.18..13.75) | 7.42 (7.27..8.27) | 37.99 (31.40..58.21) | 37.32 (32.52..47.33) |
| Wall time (N=200), ms | 66.39 (62.70..71.87) | 517.04 (510.87..584.99) | 538.95 (510.42..564.60) | 742.08 (717.23..795.14) | 781.42 (690.48..813.11) | 854.99 (834.69..881.05) | 709.44 (703.58..730.28) |
| Wall time (N=800), ms | 246.01 (239.01..267.72) | 2174.65 (2042.24..2447.18) | 2111.12 (2025.03..2432.15) | 3084.53 (2756.95..3188.21) | 3049.88 (2928.83..3098.62) | 3330.69 (3232.14..3465.77) | 2709.42 (2687.51..2812.45) |
| Slope (0..800), us/iter | 305.6 | 2707.1 | 2628.6 | 3846.0 | 3803.1 | 4115.9 | 3340.1 |
| Slope ratio vs native | 1.00x | 8.86x | 8.60x | 12.58x | 12.44x | 13.47x | 10.93x |
=== RUN 3 EXIT=0 LOADAVG_AFTER: 8.66 7.77 8.84 5/8420 3600250 ===
```

---

## Fork + Execve Page-Fault Reduction (`process_churn`, issue #1416 item 2)

Compares `origin/main` (`base`, `25f1cf31`) against eager prefaulting on `fork` + `execve` (`final`):
- **Execve (`ElfImage::Content`, Opt A):** On in-process page-table backends (`PlatformCaps::native_dirty_tracking == true`, i.e. KVM), `load_elf64` calls `MmManager::prefault_file_range` on each `PT_LOAD` segment after `mmap_file` / BSS `zero_user` / `mprotect`, mapping already-resident `FileContent` extents directly (read-only for `MAP_PRIVATE` writable segments to preserve CoW, and skipping already-backed CoW BSS tail pages).
- **Fork (`MmManager::fork_cow_with_hints`, Opt C):** On `native_dirty_tracking == true`, `clone_inner` passes `ForkHints { ip, sp, prefault_child: true }` to eagerly duplicate the single active stack page (`sp - 8`, avoiding CoW write faults in both parent and child) and install bounded child mappings (`<= 64` runs / `<= 512` anonymous pages, or only `sp_page` for larger processes; `<= 1024` resident file pages prioritizing `ip`).
- **Stub-process backends (`systrap`, `ptrace`, `native_dirty_tracking == false`):** Both optimizations are gated off so stub backends stay on their baseline lazy-fault path (see exploratory 3-way comparison below showing why eager prefaulting regressed `ptrace`).

- **Command:** `cargo xtask fixtures --arch x86_64`, `cargo build --release -p rvisor-warden --bin rvisor-warden` (built at `base` and `final`), `cargo build --release -p rvisor-warden --bench process_churn`, then 3 interleaved rounds of `RVISOR_WARDEN_BIN=<warden> <process_churn_bin>` (`N ∈ {0, 200, 800}`, 1 warm-up + 5 timed runs per `(column, N)`).
- **Commits:** `base` `25f1cf31347126d5f118cce5329b1a6d7bcff72f`, `final` (this commit on top of `25f1cf31347126d5f118cce5329b1a6d7bcff72f`).
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` / `bench` profile (optimised).
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 logical CPUs, `x86_64`, 64-byte cache lines, 4 KiB pages), Ubuntu 24.04 under WSL2, **Linux `6.18.58.1-microsoft-standard-WSL2`**, nested `/dev/kvm` enabled.
- **Host load (1m / 5m / 15m):** shared machine; R1 `base` `15.00 -> 9.23`, R1 `final` `9.23 -> 5.89`, R2 `base` `5.89 -> 7.12`, R2 `final` `7.12 -> 9.74`, R3 `base` `9.74 -> 12.84`, R3 `final` `12.84 -> 12.73`.
- **Exit status:** `0` across all 6 runs.
- **Not verified here:** `arm64`, bare-metal Linux (non-nested KVM), and an unshared/idle host.

### Three-Round Interleaved Slope Summary (`(median(800) - median(0)) / 800`, us/iter)

| Column | Variant | R1 (us/iter) | R2 (us/iter) | R3 (us/iter) | Median (us/iter) | Min..Max (us/iter) | Spread | Delta vs `base` (median) | Per-round delta (`final - base`) |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| `native` | `base` | `263.3` | `267.2` | `278.7` | `267.2` | `263.3..278.7` | `15.4` | — | — |
| `native` | `final` | `256.7` | `259.2` | `265.7` | `259.2` | `256.7..265.7` | `9.0` | `-8.0` (`-3.0%`) | `-6.6`, `-8.0`, `-13.0` |
| `systrap` | `base` | `2469.3` | `2626.7` | `3195.1` | `2626.7` | `2469.3..3195.1` | `725.8` | — | — |
| `systrap` | `final` | `2402.2` | `2539.8` | `2756.8` | `2539.8` | `2402.2..2756.8` | `354.6` | `-86.9` (`-3.3%`, overlaps) | `-67.1`, `-86.9`, `-438.3` |
| `ptrace` | `base` | `2921.4` | `3344.8` | `3211.3` | `3211.3` | `2921.4..3344.8` | `423.4` | — | — |
| `ptrace` | `final` | `2892.6` | `3091.1` | `3067.8` | `3067.8` | `2892.6..3091.1` | `198.5` | `-143.5` (`-4.5%`, overlaps) | `-28.8`, `-253.7`, `-143.5` |
| `kvm` | `base` | `653.9` | `706.0` | `667.8` | `667.8` | `653.9..706.0` | `52.1` | — | — |
| `kvm` | `final` | `487.7` | `513.8` | `524.0` | `513.8` | `487.7..524.0` | `36.3` | **`-154.0` (`-23.1%`)** | `-166.2`, `-192.2`, `-143.8` |

### Exploratory 3-Way Comparison (Why Stub Backends Are Gated Off)

In a prior 3-round interleaved run on the same machine (`loadavg_1m` `3.6..12.5`), we compared `base` (`25f1cf31`) vs `opt-a` (execve `prefault_file_range` on KVM + `prefault_file_window(entry_point)` on stub backends) vs `opt-ac` (`opt-a` + `ForkHints` eager stack copy & `prefault_file_window(ip)` on stub backends):

| Column | `base` median (min..max) | `opt-a` median (min..max) | `opt-ac` median (min..max) | Finding |
|---|---:|---:|---:|---|
| `kvm` | `631.6` (`626.0..632.2`) | `590.9` (`580.0..594.8`, `-6.4%`) | **`514.4` (`507.1..522.8`, `-18.6%`)** | Both Opt A and Opt C win with zero overlap on KVM. |
| `ptrace` | `2874.3` (`2808.7..2917.5`) | `3040.4` (`3013.0..3126.0`, **`+5.8%`**) | `3075.6` (`3025.5..3075.9`, **`+7.0%`**) | Both variants **regressed `ptrace`** with zero overlap due to extra remote `mmap` injections. |
| `systrap` | `2441.2` (`2322.3..2460.6`) | `2454.0` (`2413.4..2541.3`, `+0.5%`) | `2469.9` (`2457.2..2551.2`, `+1.2%`) | Overlapping / slightly slower on `systrap`. |

### What Was Decided

**Adopted: Opt A (`ElfImage::Content` `prefault_file_range`) + Opt C (`ForkHints` eager 1-page stack CoW copy + bounded child prefaulting), gated strictly on `PlatformCaps::native_dirty_tracking == true` (in-process page-table backends such as KVM).**
- **`kvm` (nested x86-64):** Clear non-overlapping win: slope drops from `653.9..706.0` (median `667.8 us/iter`, `2.40x..2.64x` native) to **`487.7..524.0` (median `513.8 us/iter`, `1.90x..1.98x` native)** — a `-154.0 us/iter` (`-23.1%`) median reduction with a `129.9 us/iter` min-to-max separation that is `2.5x` wider than the wider spread (`52.1 us/iter`).
- **`systrap` and `ptrace`:** Eager prefaulting is gated off (`native_dirty_tracking == false`) so stub backends execute the exact baseline lazy-fault path with zero regression and zero extra remote `mmap` RPCs.

### Raw Output (`base` vs `final`, Rounds 1–3)

```text
=== ROUND 1 VARIANT base LOADAVG_BEFORE: 15.00 12.95 11.32 2/624 2154287 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         6.18.58.1-microsoft-standard-WSL2
cpu:            AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:   32
virtualization: yes (hypervisor flag; WSL2)
loadavg_1m:     before=15.00 after=9.23
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 0.90 (0.86..1.26) | 22.60 (22.51..23.20) | 22.51 (22.23..22.90) | 65.01 (57.60..76.60) |
| Wall time (N=200), ms | 53.36 (52.06..53.84) | 510.03 (502.12..520.70) | 601.20 (596.35..613.09) | 197.14 (191.39..204.42) |
| Wall time (N=800), ms | 211.52 (208.52..221.10) | 1998.05 (1963.31..2022.46) | 2359.63 (2323.42..2368.38) | 588.11 (573.64..597.45) |
| Slope (0..800), us/iter | 263.3 | 2469.3 | 2921.4 | 653.9 |
| Slope ratio vs native | 1.00x | 9.38x | 11.10x | 2.48x |
=== ROUND 1 VARIANT base EXIT=0 LOADAVG_AFTER: 9.23 11.73 10.97 2/596 2211062 ===
=== ROUND 1 VARIANT final LOADAVG_BEFORE: 9.23 11.73 10.97 2/596 2211063 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         6.18.58.1-microsoft-standard-WSL2
cpu:            AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:   32
virtualization: yes (hypervisor flag; WSL2)
loadavg_1m:     before=9.23 after=5.89
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.01 (0.82..1.24) | 22.78 (22.39..24.10) | 22.35 (21.91..23.88) | 73.48 (64.45..77.62) |
| Wall time (N=200), ms | 53.49 (52.05..55.56) | 491.63 (486.28..516.16) | 593.90 (588.35..612.51) | 155.65 (152.39..169.31) |
| Wall time (N=800), ms | 206.39 (204.31..210.64) | 1944.52 (1942.14..3107.22) | 2336.45 (2299.40..2406.29) | 463.65 (456.79..496.06) |
| Slope (0..800), us/iter | 256.7 | 2402.2 | 2892.6 | 487.7 |
| Slope ratio vs native | 1.00x | 9.36x | 11.27x | 1.90x |
=== ROUND 1 VARIANT final EXIT=0 LOADAVG_AFTER: 5.89 10.58 10.62 4/639 2272998 ===
=== ROUND 2 VARIANT base LOADAVG_BEFORE: 5.89 10.58 10.62 4/639 2272999 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         6.18.58.1-microsoft-standard-WSL2
cpu:            AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:   32
virtualization: yes (hypervisor flag; WSL2)
loadavg_1m:     before=5.89 after=7.12
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.02 (0.85..1.13) | 23.27 (22.92..24.62) | 23.43 (22.69..29.77) | 72.93 (59.76..79.42) |
| Wall time (N=200), ms | 53.70 (52.39..57.25) | 529.60 (510.25..976.36) | 687.46 (605.31..893.95) | 205.56 (190.76..219.19) |
| Wall time (N=800), ms | 214.75 (207.32..219.26) | 2124.65 (1933.47..2846.68) | 2699.27 (2425.40..3637.03) | 637.70 (585.54..1152.04) |
| Slope (0..800), us/iter | 267.2 | 2626.7 | 3344.8 | 706.0 |
| Slope ratio vs native | 1.00x | 9.83x | 12.52x | 2.64x |
=== ROUND 2 VARIANT base EXIT=0 LOADAVG_AFTER: 7.12 10.21 10.49 34/707 2336112 ===
=== ROUND 2 VARIANT final LOADAVG_BEFORE: 7.12 10.21 10.49 36/707 2336113 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         6.18.58.1-microsoft-standard-WSL2
cpu:            AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:   32
virtualization: yes (hypervisor flag; WSL2)
loadavg_1m:     before=7.12 after=9.74
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 0.90 (0.87..1.04) | 22.41 (22.23..23.32) | 22.55 (22.02..23.29) | 74.46 (69.27..92.62) |
| Wall time (N=200), ms | 52.75 (51.90..55.85) | 508.82 (486.40..555.71) | 623.78 (592.74..665.38) | 183.05 (176.71..196.90) |
| Wall time (N=800), ms | 208.26 (205.27..223.05) | 2054.27 (1934.63..2368.13) | 2495.44 (2354.22..3094.25) | 485.48 (473.61..494.46) |
| Slope (0..800), us/iter | 259.2 | 2539.8 | 3091.1 | 513.8 |
| Slope ratio vs native | 1.00x | 9.80x | 11.93x | 1.98x |
=== ROUND 2 VARIANT final EXIT=0 LOADAVG_AFTER: 9.74 10.76 10.68 1/658 2399688 ===
=== ROUND 3 VARIANT base LOADAVG_BEFORE: 9.74 10.76 10.68 1/658 2399689 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         6.18.58.1-microsoft-standard-WSL2
cpu:            AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:   32
virtualization: yes (hypervisor flag; WSL2)
loadavg_1m:     before=9.74 after=12.84
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.01 (0.95..1.12) | 22.89 (22.80..24.57) | 23.29 (22.51..24.14) | 63.52 (56.92..72.22) |
| Wall time (N=200), ms | 55.00 (53.11..69.38) | 598.94 (495.72..917.08) | 671.18 (622.04..811.21) | 202.17 (191.16..210.82) |
| Wall time (N=800), ms | 223.94 (212.13..269.30) | 2578.98 (2029.64..3809.12) | 2592.34 (2466.53..2891.06) | 597.78 (589.81..635.65) |
| Slope (0..800), us/iter | 278.7 | 3195.1 | 3211.3 | 667.8 |
| Slope ratio vs native | 1.00x | 11.47x | 11.52x | 2.40x |
=== ROUND 3 VARIANT base EXIT=0 LOADAVG_AFTER: 12.84 11.31 10.86 3/692 2463243 ===
=== ROUND 3 VARIANT final LOADAVG_BEFORE: 12.84 11.31 10.86 4/692 2463244 ===
=== process_churn: BusyBox fork + execve + exit + wait4 ===
workload:       /bin/sh -c 'i=0; while [ $i -lt N ]; do /bin/true; i=$((i+1)); done'
iters:          0, 200, 800  (warmup=1, runs=5)
warden_version: rvisor-warden v1
task_pool:      default
build_profile:  bench/release (optimised)
arch:           x86_64
kernel:         6.18.58.1-microsoft-standard-WSL2
cpu:            AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:   32
virtualization: yes (hypervisor flag; WSL2)
loadavg_1m:     before=12.84 after=12.73
backends:       native, systrap, ptrace, kvm

| Metric | native | systrap | ptrace | kvm |
|---|---:|---:|---:|---:|
| Start-up (N=0), ms | 1.01 (0.90..1.06) | 22.70 (22.40..23.51) | 23.12 (22.69..23.18) | 64.38 (56.55..75.83) |
| Wall time (N=200), ms | 54.12 (52.04..67.72) | 519.82 (499.54..640.91) | 608.85 (592.63..832.97) | 182.01 (150.60..206.88) |
| Wall time (N=800), ms | 213.59 (209.02..250.30) | 2228.16 (2022.33..6965.98) | 2477.38 (2391.80..3407.79) | 483.57 (467.02..570.69) |
| Slope (0..800), us/iter | 265.7 | 2756.8 | 3067.8 | 524.0 |
| Slope ratio vs native | 1.00x | 10.37x | 11.55x | 1.97x |
=== ROUND 3 VARIANT final EXIT=0 LOADAVG_AFTER: 12.73 11.35 10.89 3/626 2526312 ===
```

## `slab_growth` — Growing `ExtentPool` slabs (Issue #1935 Option 2)

- **Command:** `cargo bench -p rvisor-warden --bench slab_growth`
- **Base commit:** `276f3a4dd` (with `ExtentPool::with_slab_pages_range` and `crates/rvisor-warden/benches/slab_growth.rs`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (optimised)
- **Machine:** Linux `6.18.58.1-microsoft-standard-WSL2`, `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (32 logical CPUs, 78 GiB shared RAM, `/dev/kvm` enabled, `RLIMIT_NOFILE soft=10240 hard=1048576`)
- **Scope note:** 4 GiB (`2048 x 2 MiB` extents, `1,048,576` 4 KiB pages) was physically touched in 3 interleaved rounds per platform (`KvmPlatform`, `SeccompTrapPlatform`, `PtracePlatform`). 64 GiB was measured as a sparse `ExtentPool` reservation (`32,768 x 2 MiB` extents, 0 physical pages touched); 64 GiB physical page touch was **not** run on this shared 78 GiB host.

### Decision

Set `WARDEN_EXTENT_MAX_SLAB_PAGES = 262_144` (**1 GiB**) in `crates/rvisor-warden/src/runtime.rs` (`ExtentPool::with_slab_pages_range(512, 262_144)` on both cold boot and snapshot restore):

1. **Zero sparse RSS penalty:** Touching 1 page in a 1 GiB `memfd` consumes `+4 KiB` `VmRSS` / `RssShmem` (identical to 64 MiB and 256 MiB), and bounding `BackingRegion::drain_dirty_into` by `used_end` keeps single-page `drain_dirty` constant at `0.20 us`.
2. **157x fewer `memfd`s & KVM memslots at 4 GiB:** `13` vs `2,048` at fixed 2 MiB (`23` at 256 MiB, `69` at 64 MiB), cutting `KvmPlatform` 4 GiB `alloc+map` from `172.1 ms` to `1.7 ms` (**101x faster**).
3. **Eliminates `SeccompTrapPlatform` 64-slot FD-cache thrashing:** `grow-64MiB` (`69` memfds) still exceeds the 64-slot cache (`45.7 ms`), whereas `grow-256MiB` (`23` memfds, `5.9 ms`) and `grow-1GiB` (`13` memfds, `5.2 ms`, **12.4x faster** than fixed 2 MiB) stay completely cache-resident; `1 GiB` keeps the sandbox inside the 64-slot FD cache up to ~55 GiB.
4. **Fits `ulimit -n = 1024` at 64 GiB:** `73` `memfd`s at 64 GiB sparse reservation with `0 KiB` RSS delta (vs `263` at 256 MiB and `1,029` at 64 MiB which exceeds default `ulimit -n = 1024`).

### Raw output

```text
=== slab_growth benchmark (Issue #1935 Option 2) ===
arch:          x86_64
kernel:        6.18.58.1-microsoft-standard-WSL2
cpu:           AMD Ryzen 9 9950X3D 16-Core Processor
logical_cpus:  32
rlimit_nofile: soft=10240 hard=1048576
workload_4g:   2048 x 2048 KiB extents (4 GiB touched, 3 interleaved rounds)

--- Part 1: Sparse 1-page allocation RSS & dirty-drain overhead ---
| Slab size    |     Slab MiB |     VmRSS dKiB |  RssShmem dKiB | drain_dirty us |
|---|---:|---:|---:|---:|
| fixed-2MiB   |            2 |             68 |              4 |           0.77 |
| grow-64MiB   |           64 |              4 |              4 |           0.20 |
| grow-256MiB  |          256 |              4 |              4 |           0.20 |
| grow-1GiB    |         1024 |              4 |              4 |           0.20 |

--- Part 2 (KvmPlatform): 4 GiB touched anonymous memory (3 interleaved rounds) ---
| Config       |  memfds | memslots |           alloc+map ms |          touch 4GiB ms |         drain_dirty ms |            teardown ms |
|---|---:|---:|---:|---:|---:|---:|
| fixed-2MiB   |    2048 |     2048 |   172.1 (165.5..188.0) | 2355.2 (2220.6..3245.5) |      39.7 (39.4..69.3) |   213.5 (183.1..217.6) |
| grow-64MiB   |      69 |       69 |         6.2 (5.9..6.8) | 2339.9 (2169.7..3114.8) |      37.0 (36.5..58.0) |   203.4 (183.7..249.6) |
| grow-256MiB  |      23 |       23 |         2.6 (2.4..3.0) | 2307.5 (2228.0..2617.1) |      37.3 (36.3..50.0) |   198.8 (188.1..203.1) |
| grow-1GiB    |      13 |       13 |         1.7 (1.6..1.8) | 2190.8 (2159.0..2207.5) |      39.3 (35.7..39.3) |   197.5 (196.8..199.4) |

--- Part 2 (SeccompTrapPlatform): 4 GiB touched anonymous memory (3 interleaved rounds) ---
| Config       |  memfds | memslots |           alloc+map ms |          touch 4GiB ms |         drain_dirty ms |            teardown ms |
|---|---:|---:|---:|---:|---:|---:|
| fixed-2MiB   |    2048 |      n/a |      64.7 (51.3..66.7) | 2179.1 (2138.8..2248.5) |      44.6 (44.0..45.0) |   870.5 (815.0..898.1) |
| grow-64MiB   |      69 |      n/a |      45.7 (37.2..46.0) | 2256.7 (2210.0..2447.5) |      42.5 (41.6..42.7) |   748.7 (729.3..787.8) |
| grow-256MiB  |      23 |      n/a |         5.9 (5.4..6.2) | 2111.7 (2111.0..2611.1) |      43.5 (42.2..58.4) |   785.0 (757.8..891.1) |
| grow-1GiB    |      13 |      n/a |         5.2 (5.1..5.3) | 2204.9 (2108.7..2252.7) |      45.5 (42.3..45.7) |   790.2 (779.0..866.3) |

--- Part 2 (PtracePlatform): 4 GiB touched anonymous memory (3 interleaved rounds) ---
| Config       |  memfds | memslots |           alloc+map ms |          touch 4GiB ms |         drain_dirty ms |            teardown ms |
|---|---:|---:|---:|---:|---:|---:|
| fixed-2MiB   |    2048 |      n/a |   165.7 (162.1..178.0) | 2136.8 (2081.5..2269.9) |      44.4 (43.4..44.7) |   754.7 (735.2..755.9) |
| grow-64MiB   |      69 |      n/a |   135.6 (134.5..151.1) | 2088.4 (2077.4..2176.2) |      41.4 (40.0..41.6) |   720.6 (717.4..721.5) |
| grow-256MiB  |      23 |      n/a |   135.3 (132.8..140.7) | 2082.3 (2055.0..2138.9) |      42.0 (41.9..42.5) |   736.8 (729.8..741.8) |
| grow-1GiB    |      13 |      n/a |   133.5 (132.7..137.3) | 2127.1 (2083.1..2140.7) |      44.0 (43.8..44.2) |   744.4 (744.0..757.2) |

--- Part 3: 64 GiB sparse ExtentPool reservation (0 pages touched) ---
| Config       |     memfds |     VmRSS dKiB |  RssShmem dKiB |     alloc ms |
|---|---:|---:|---:|---:|
| grow-64MiB   |       1029 |              0 |              0 |        10.21 |
| grow-256MiB  |        263 |              0 |              0 |         4.52 |
| grow-1GiB    |         73 |              0 |              0 |         3.47 |
```
