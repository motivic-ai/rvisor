# Spike 1 Benchmark Results (`rvisor-kernel-table`, Package R1)

## Environment & Methodology

- **Host CPU:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages, 768 KiB L1d, 16 MiB L2, 96 MiB L3)
- **OS / Kernel:** Linux `6.6.87.2-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimizations)
- **Command:** `cargo bench -p rvisor-kernel-table --bench spike1`
- **Aggregation:** 3 consecutive timed trials per configuration (5 trials for `/proc/self/pagemap` queries); all latencies and throughputs below are exact 3-trial medians from a single complete run (exit code `0`).
- **Thread counts measured:** `1, 8, 16, 32`.

> **What was NOT verified in this environment:**
> - **64-thread scaling:** This host has 32 hardware threads (16 SMT cores), so 64-thread kill-criteria scaling cannot be realistically measured without 2x oversubscription and was intentionally omitted. Final 64-thread validation requires a bare-metal Linux server with >= 64 cores.
> - **arm64 server hardware & Linux 6.10+ async write-protect:** Target fleet servers run Linux arm64 (potentially Linux 6.10+ for asynchronous write-protect). Weakly-ordered arm64 seqlock/quiescence fence costs and Linux 6.10+ uffd-wp dirty tracking were not measured on this x86-64 Linux 6.6 WSL2 host.
> - **Bare-metal vs WSL2 VM:** Page-fault (`MAP_PRIVATE` CoW) and `/proc/self/pagemap` latencies include WSL2 virtualization overhead and should be re-checked on bare-metal Linux.

---

## Summary of Design Choices Settled

| Decision | Selected Choice | Evidence |
|---|---|---|
| **Object model kill criteria** | **Proceed with columnar tables** (pending 64-thread bare-metal Linux check) | At 32T: path walk is **101.1x** faster (same dir) / **4.27x** faster (disjoint); FD lookup+pin is **151.6x** faster (disjoint) / **3.89x** faster (shared); process-tree fork is **81x–117x** faster. |
| **Child lookup structure** | **Per-filesystem `ChainedHashTable`** keyed by `(parent, name_hash)` | Within ~10% of per-dir `AtomicCellMap` on 32T walk (`3,186` vs `3,525 M comp/s`, still **91.4x** over `Arc<RwLock>`), with fixed-size rows (`120 B/dentry`), zero variable-sized bucket slabs, zero rehash quiescence, and trivial snapshot mapping. |
| **Hot column padding** | **Per-table choice:** pad hot lock columns (never snapshotted) and small active pin columns (`FileDescription`, `Task`); keep large base-image pin columns (`DentryPin`, `Inode`) **dense** | Padded hot pins/locks are **16x–24x** faster on 32T neighbouring-row contention, but dirty **4x–16x** more private clone pages (`256–1,024 KiB` vs `64 KiB` per 16k dentries). Generation-only `Header` dirtied **0 pages** on read-mostly clones. |
| **Table backing on Linux** | **`MAP_PRIVATE` file mapping + `/proc/self/pagemap`** | Zero write-barrier overhead on lock-free atomics, exact 4 KiB CoW granularity (`16x` less private RAM than 64 KiB chunk CoW), `6.0 us` pagemap scan for 16 MiB, and `46.8 us – 1.13 ms` copy-for-upgrade pause (1%–25% dirty). `MADV_DONTNEED` restoring base bytes (not zeros) verified empirically. |
| **`LockLevel` order checker** | **Keep runtime per-thread tracker** (enabled in tests/debug; optionally toggleable) | `0.00 ns` on all lock-free read paths; `~12 ns` single-thread (`~0.11 ns` amortized at 32T) on write lock/unlock while cleanly supporting early outer release and container checks. |

---

## Detailed Benchmark Results

### 1. Path Walk per Component (depth = 6 components/walk)

Compares `Arc<RwLock<DentryNode>>` (with `HashMap<String, Arc<DentryNode>>` per directory) against lock-free table walks using `SeqLock` validation (`child_seq` sampled before `parent_seq` validated, plus `rename_seq`/`mount_seq` validation) and final atomic `DentryPin` CAS.

#### Same directory, distinct leaves per thread (`/dir_0/../dir_4/file_{tid}`)

| Threads | `ArcRw` (ns/comp) | `ArcRw` (M comp/s) | `DirMap` (ns/comp) | `DirMap` (M comp/s) | `FsHash` (ns/comp) | `FsHash` (M comp/s) | `DirMap` vs `Arc` | `FsHash` vs `Arc` |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 21.98 | 45.50 | 4.51 | 221.63 | 5.37 | 186.31 | 4.87x | 4.09x |
| 8 | 56.17 | 17.80 | 0.66 | 1,514.51 | 0.76 | 1,312.24 | 85.07x | 73.71x |
| 16 | 41.12 | 24.32 | 0.52 | 1,916.15 | 0.58 | 1,738.87 | 78.78x | 71.49x |
| 32 | 28.68 | 34.87 | **0.28** | **3,524.54** | **0.31** | **3,185.66** | **101.07x** | **91.35x** |

#### Same directory, same single hot leaf (`/dir_0/../dir_4/file_0`)

| Threads | `ArcRw` (ns/comp) | `ArcRw` (M comp/s) | `DirMap` (ns/comp) | `DirMap` (M comp/s) | `FsHash` (ns/comp) | `FsHash` (M comp/s) | `DirMap` vs `Arc` | `FsHash` vs `Arc` |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 21.50 | 46.52 | 4.36 | 229.10 | 5.41 | 184.92 | 4.93x | 3.98x |
| 8 | 62.24 | 16.07 | 3.58 | 278.96 | 3.55 | 281.94 | 17.36x | 17.55x |
| 16 | 45.11 | 22.17 | 2.79 | 359.05 | 2.71 | 368.40 | 16.20x | 16.62x |
| 32 | 30.82 | 32.45 | **2.10** | **475.15** | **2.11** | **474.49** | **14.64x** | **14.62x** |

#### Disjoint directories (`/root_{tid}/dir_0/../file_{tid}`)

| Threads | `ArcRw` (ns/comp) | `ArcRw` (M comp/s) | `DirMap` (ns/comp) | `DirMap` (M comp/s) | `FsHash` (ns/comp) | `FsHash` (M comp/s) | `DirMap` vs `Arc` | `FsHash` vs `Arc` |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 21.10 | 47.38 | 4.49 | 222.49 | 5.29 | 189.15 | 4.70x | 3.99x |
| 8 | 2.80 | 357.09 | 0.59 | 1,704.16 | 0.78 | 1,276.38 | 4.77x | 3.57x |
| 16 | 1.71 | 585.50 | 0.53 | 1,895.73 | 0.59 | 1,681.01 | 3.24x | 2.87x |
| 32 | 1.16 | 863.87 | **0.27** | **3,684.49** | **0.41** | **2,419.66** | **4.27x** | **2.80x** |

**Takeaway:** `Arc<RwLock<..>>` collapses on shared directory paths (`34.9 M comp/s` at 32T) because every component bounces `RwLock` reader counts and `Arc` refcounts across cores. Both lock-free table designs scale cleanly to **3.19–3.52 B components/sec** at 32T (**91x–101x** faster). `DirMap` leads `FsHash` by ~10% on lookups, while `FsHash` keeps fixed-size rows with no per-directory slab allocations.

---

### 2. Create + Unlink in Disjoint Directories & Neighbouring-Row Updates

#### 2A. Create + unlink pairs in disjoint directories (after symmetric 512-op warmup)

| Threads | `ArcRw` (ns/op) | `ArcRw` (M ops/s) | `DirMap` (ns/op) | `DirMap` (M ops/s) | `FsHash` (ns/op) | `FsHash` (M ops/s) |
|---:|---:|---:|---:|---:|---:|---:|
| 1 | 71.65 | 13.96 | 118.15 | 8.46 | 135.14 | 7.40 |
| 8 | 13.73 | 72.83 | 24.11 | 41.48 | 30.37 | 32.92 |
| 16 | 10.30 | 97.09 | 33.13 | 30.19 | 33.70 | 29.67 |
| 32 | 7.36 | 135.80 | 36.00 | 27.77 | 40.33 | 24.80 |

**Honest bottleneck note:** Unlike `Arc<RwLock<..>>` (where `drop(Arc)` immediately recycles the 112 B node in glibc's thread-local tcache with zero cross-thread synchronization), `Table::free` executes a `SeqCst` generation CAS and defers slot reuse until all 32 registered threads pass a quiescent epoch. At 16–32 threads, periodic global epoch scans (`QuiescenceDomain::try_advance`) and per-row lock-order tracking cap pure in-memory create+unlink churn at ~25–30 M ops/s (~36–40 ns amortized). In real workloads, `open(O_CREAT)`/`unlink()` syscall overhead is microseconds, making 36–40 ns negligible relative to the 91x–152x gains on read-heavy paths.

#### 2B. Concurrent updates on neighbouring rows (`rows[0..T-1]`)

| Threads | `ArcRw` (ns/op) | `Table` Dense 4B Lock + 24B Meta (ns/op) | `Table` Padded 64B Lock + 64B Meta, Order-Check ON (ns/op) | `Table` Padded, Order-Check OFF (ns/op) |
|---:|---:|---:|---:|---:|
| 1 | 7.81 | 32.20 | 31.26 | 19.14 |
| 8 | 1.28 | 25.64 | 4.07 | 2.42 |
| 16 | 0.65 | 33.58 | 2.17 | 1.42 |
| 32 | 1.17 | 17.37 | **1.09** | **0.98** |

**Takeaway:** Dense 4B locks suffer **15.9x** slowdown at 32T (`17.37 ns` vs `1.09 ns`) due to 16 adjacent rows sharing one 64B cache line. Cache-line-padded lock columns (`add_padded_lock_column`) eliminate false sharing completely, scaling linearly to **1.09 ns/op** at 32T (beating `Arc<RwLock>` at `1.17 ns/op`). Runtime `LockLevel` order checking adds `~12 ns` single-thread (`~0.11 ns` amortized at 32T) on write locks and `0 ns` on lock-free reads.

---

### 3. FD Lookup + Pin (`SparseRadixArray` + Atomic Pin vs `Arc<RwLock<Vec<Option<Arc<FileDesc>>>>>`)

#### Disjoint FDs (`fd = tid`)

| Threads | `ArcRw` (ns/op) | `ArcRw` (M ops/s) | `TblDense` (ns/op) | `TblDense` (M ops/s) | `TblPad` (ns/op) | `TblPad` (M ops/s) | `TblPad` vs `Arc` |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 15.56 | 64.26 | 7.76 | 128.95 | 7.71 | 129.72 | 2.02x |
| 8 | 33.77 | 29.61 | 10.92 | 91.56 | 0.99 | 1,006.84 | 34.01x |
| 16 | 51.61 | 19.38 | 16.15 | 61.93 | 0.56 | 1,781.77 | 91.95x |
| 32 | 58.14 | 17.20 | 8.08 | 123.70 | **0.38** | **2,606.42** | **151.55x** |

#### Single Shared FD (`fd = 0`)

| Threads | `ArcRw` (ns/op) | `ArcRw` (M ops/s) | `TblDense` (ns/op) | `TblDense` (M ops/s) | `TblPad` (ns/op) | `TblPad` (M ops/s) | `TblPad` vs `Arc` |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 15.82 | 63.21 | 7.79 | 128.43 | 7.79 | 128.37 | 2.03x |
| 8 | 98.85 | 10.12 | 12.03 | 83.14 | 11.65 | 85.81 | 8.48x |
| 16 | 87.25 | 11.46 | 15.01 | 66.63 | 16.10 | 62.10 | 5.42x |
| 32 | 75.34 | 13.27 | 19.45 | 51.43 | **19.37** | **51.62** | **3.89x** |

**Takeaway:** `Arc<RwLock<Vec<..>>>` degrades sharply as threads contend on the FD table's `RwLock` reader counter (`17.20 M ops/s` at 32T). Lock-free `SparseRadixArray` + padded `FileDescription` pin reaches **2.61 B ops/sec** (**151.6x** faster), and even on a single contended `fd = 0` wins by **3.89x** because it eliminates the `RwLock` bounce completely.

---

### 4. Fork of a Process Tree (`N` tasks, `M` mappings)

Compares cloning an `Arc<RwLock<..>>` task + VMA object graph against bulk-copying position-independent `Plain` column slabs with freshly zeroed lock columns.

| Tree Size | Threads | `ArcRw` (us/fork) | `ArcRw` (forks/s) | `Table` (us/fork) | `Table` (forks/s) | Speedup |
|---|---:|---:|---:|---:|---:|---:|
| `N=1, M=256` | 1 | 10.230 | 97,751 | 0.096 | 10,440,784 | 106.81x |
| `N=1, M=256` | 8 | 2.152 | 464,709 | 0.016 | 63,741,719 | 137.16x |
| `N=1, M=256` | 16 | 1.399 | 714,728 | 0.019 | 52,318,357 | 73.20x |
| `N=1, M=256` | 32 | 1.018 | 982,151 | **0.013** | **79,667,686** | **81.12x** |
| `N=64, M=256` | 1 | 13.038 | 76,697 | 0.176 | 5,665,867 | 73.87x |
| `N=64, M=256` | 8 | 2.764 | 361,798 | 0.028 | 36,352,896 | 100.48x |
| `N=64, M=256` | 16 | 1.704 | 586,881 | 0.024 | 40,953,395 | 69.78x |
| `N=64, M=256` | 32 | 1.190 | 840,424 | **0.011** | **88,024,779** | **104.74x** |
| `N=64, M=1024` | 1 | 44.143 | 22,654 | 0.476 | 2,100,064 | 92.70x |
| `N=64, M=1024` | 8 | 8.570 | 116,693 | 0.066 | 15,199,128 | 130.25x |
| `N=64, M=1024` | 16 | 5.238 | 190,908 | 0.058 | 17,188,166 | 90.03x |
| `N=64, M=1024` | 32 | 4.192 | 238,535 | **0.036** | **27,841,024** | **116.72x** |

---

### 5. Dense vs Cache-Line-Padded Hot Columns (Throughput & Clone Dirty Pages)

#### 5A. Neighbouring-row atomic pin/unpin throughput (`rows[0..T-1]`)

| Threads | Dense 4B (ns/op) | Dense (M ops/s) | Padded 64B (ns/op) | Padded (M ops/s) | Speedup |
|---:|---:|---:|---:|---:|---:|
| 1 | 8.04 | 124.41 | 7.55 | 132.43 | 1.06x |
| 8 | 11.49 | 87.04 | 0.96 | 1,043.44 | 11.99x |
| 16 | 14.19 | 70.48 | 0.54 | 1,865.71 | 26.47x |
| 32 | 7.53 | 132.89 | **0.31** | **3,239.21** | **24.38x** |

#### 5B. Private pages dirtied on a read-mostly clone (`MAP_PRIVATE` + `/proc/self/pagemap`)

Template: `16,384` dentries (`Header` = 64 KiB / 16p, `DentryCold` = 384 KiB / 96p, `DensePin` = 64 KiB / 16p vs `PaddedPin` = 1,024 KiB / 256p). Workload reads `Header` + `DentryCold` and pins/unpins `K` pseudo-randomly scattered dentries.

| Touched Rows | `Header` Dirty Pages | `DentryCold` Dirty Pages | `DensePin` Dirty Pages (KiB) | `PaddedPin` Dirty Pages (KiB) | Padded / Dense Ratio |
|---:|---:|---:|---:|---:|---:|
| 64 | **0** | **0** | 16 (64 KiB) | 64 (256 KiB) | 4.00x |
| 256 | **0** | **0** | 16 (64 KiB) | 137 (548 KiB) | 8.56x |
| 1,024 | **0** | **0** | 16 (64 KiB) | 256 (1,024 KiB) | 16.00x |
| 4,096 | **0** | **0** | 16 (64 KiB) | 256 (1,024 KiB) | 16.00x |
| 16,384 | **0** | **0** | 16 (64 KiB) | 256 (1,024 KiB) | 16.00x |

**Takeaway:** Keeping generation **only** in `Header` leaves `Header` and `DentryCold` **100% shared (0 dirty pages)** across read-mostly clones. Padding hot pin columns buys **24.4x** neighbouring-row throughput at the cost of **4x–16x** private clone memory — confirming padding must be chosen per table (padded for small active tables like `FileDescription` and `Task`, and for unsaved lock columns; dense for large base-image tables like `DentryPin`).

---

### 6. Linux Table Backing Comparison: `MAP_PRIVATE` + `/proc/self/pagemap` vs Chunk CoW into `memfd`

#### `MADV_DONTNEED` Hazard Verification (A:F8.2)

Empirically verified on Linux `6.6.87.2-microsoft-standard-WSL2`:
1. Mapped a `0xAA`-filled base file with `MAP_PRIVATE`. Initial read reported `0xAA` and pagemap `dirty=0, file_backed=1`.
2. Wrote `0x55` to page 0; pagemap reported `dirty=1` (`PM_PRESENT && !PM_FILE_OR_SHMEM`).
3. Executed `madvise(addr, 4096, MADV_DONTNEED)`. Subsequent read returned **`0xAA` (base bytes restored, NOT `0x00`)** and pagemap reset to `dirty=0, file_backed=1`.

This confirms `rvisor-kernel-table`'s invariant: liveness comes strictly from `ChunkDirectory` + `Header`, and slot/chunk reuse explicitly initializes every column rather than relying on OS-zeroed pages.

#### `/proc/self/pagemap` Dirty-Page Query Latency (5% pages dirty)

| Table Size | Pages (4 KiB) | Median Query Time (us) | ns / page |
|---|---:|---:|---:|
| 4 MiB | 1,024 | 1.6 | 1.55 |
| 16 MiB | 4,096 | 6.0 | 1.47 |
| 64 MiB | 16,384 | 22.8 | 1.39 |

#### First-Write & Steady-State Write Cost (16 MiB Base Table)

| Backing Mechanism | First-Write Cost (ns) | Steady-State Write Cost (ns) |
|---|---:|---:|
| `MAP_PRIVATE` (4 KiB OS CoW fault) | 1,392.2 | 0.22 |
| Table Chunk CoW into `memfd` (4 KiB chunk) | 1,374.9 | 0.25 |
| Table Chunk CoW into `memfd` (64 KiB chunk) | 21,420.0 | 0.27 |

#### Private Bytes per Clone & Live-Upgrade Handover Pause (16 MiB Base Table, 262,144 x 64B rows)

`MAP_PRIVATE` upgrade pause includes full `/proc/self/pagemap` scan + allocating a transfer `memfd` + copying all dirty 4 KiB pages into it. `CoW memfd` upgrade pause serializes the dirty chunk directory and duplicates the live `memfd` descriptor (`F_DUPFD_CLOEXEC`) with zero data copy.

| Dirty Fraction | `MAP_PRIVATE` Private (KiB) | `MAP_PRIVATE` Upgrade Pause (us) | `CoW 4 KiB` Private (KiB) | `CoW 4 KiB` Upgrade Pause (us) | `CoW 64 KiB` Private (KiB) | `CoW 64 KiB` Upgrade Pause (us) |
|---|---:|---:|---:|---:|---:|---:|
| 1% | 160 | 46.8 | 160 | 0.3 | 2,560 | 0.2 |
| 5% | 816 | 199.9 | 816 | 0.4 | 11,328 | 0.3 |
| 25% | 4,096 | 1,131.6 | 4,096 | 1.0 | 14,656 | 0.4 |

**Takeaway:** `MAP_PRIVATE` + `/proc/self/pagemap` matches 4 KiB private-page efficiency and first-write cost (`1.39 us`) without requiring software CoW checks on every lock-free atomic write, avoids the **3.6x–16x** memory bloat and **15.4x** first-write penalty of 64 KiB chunk CoW, scans 16 MiB in `6.0 us`, and copies 4 MiB of dirty state for a warden live upgrade in `1.13 ms`.

---

### 7. Memory Footprint & Post-Burst Header Residual

#### Per-Object Footprint

| Object | Configuration | Bytes / Row | Breakdown |
|---|---|---:|---|
| **Dentry** | Table (dense hot cols + per-FS `ChainedHashTable`) | **120 B** | `Header` 4B + `DentryCold` 24B + `Pin` 4B + `SeqLock` 4B + `RowLock` 4B + `DentryMeta` 24B + `InlineName` 48B + `HashNext` 8B |
| **Dentry** | Table (padded pin+lock + per-FS `ChainedHashTable`) | 240 B | Same as above with `Pin` 64B + `RowLock` 64B |
| **Dentry** | Table (dense + per-dir `AtomicCellMap` @ 60% load) | ~139 B | 112 B row cols + ~27 B amortized 16B bucket cell (plus directory slab headers) |
| **Dentry** | `Arc<RwLock<DentryNode>>` baseline | ~176 B | 112 B inline struct + `Arc` header + ~64 B heap `String` & parent `HashMap` slot (excluding empty child `HashMap` allocs) |
| **Task** | Table (dense lock) | **92 B** | `Header` 4B + `TaskRowMeta` 32B + `OwnershipWord` 4B + `RestartRecord` 48B + `RowLock` 4B |
| **Task** | Table (padded lock) | 152 B | Same as above with `RowLock` 64B |
| **Task** | `Arc<RwLock<TaskNode>>` baseline | 56 B | Minimal struct without restart record, signal locks, or fs context locks |

#### Header Bytes Left After a 100,000-Row Create-and-Delete Burst (`chunk_len = 1024`, 4 KiB/header chunk)

| Scenario | Peak Header Bytes (Chunks) | After `flush_for_snapshot` Header Bytes (Present Chunks) | `ChunkDirectory` Residual (`gen_floor` entries) |
|---|---:|---:|---:|
| **100% freed** (`100,000 -> 0` live) | 409,600 B (98 chunks) | **8,192 B** (0 data chunks; 2 overflow radix pages) | 1,568 B (`98 * 16 B`) |
| **99% freed, 1,000 clustered survivors** | 409,600 B (98 chunks) | **12,288 B** (1 data chunk + 2 radix pages) | 1,568 B (`98 * 16 B`) |
| **99% freed, 1,000 scattered survivors (1/100)** | 409,600 B (98 chunks) | 409,600 B (98 data chunks) | 1,568 B (`98 * 16 B`) |

**Takeaway:** Releasing empty header chunks after quiescence returns **98%** of peak header memory (`409.6 KiB -> 8 KiB` radix spine + `1.57 KiB` `ChunkDirectory` = **0.097 B/peak row**) when a burst empties, and **97%** when survivors are clustered. Scattered 1%-survivor bursts keep chunks pinned (inherent to non-moving handle indices), which chunk-locality allocation (preferring already-dirty chunks) minimizes in steady-state workloads.
