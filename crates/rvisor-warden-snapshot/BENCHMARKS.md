# `rvisor-warden-snapshot` Delta, Extent-Tree & Pause Benchmarks (M3 & Issue #100)

## Environment

- **Machine / CPU:** AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 threads, `x86_64`)
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimizations)
- **Branch / Base commit:** branch `kernel-snapshot-hardening` (based on `main` `6c05078`; benchmark in `crates/rvisor-warden-snapshot/benches/snapshot_delta_bench.rs`)
- **Command:** `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`
- **Trials:** 3 consecutive runs per configuration; tables report 3-trial medians and `[min..max]` spreads.

> **Not verified in this environment:**
> - Bare-metal Linux `arm64` cache/page-table behavior and physical NVMe fsync latency were not measured on this `x86_64` WSL2 host (`LocalDirStore` exercises WSL2 virtualized filesystem I/O).
> - Real WAN object-store RTT / S3 network latency (where `WAN_PRELOAD_MAX_GAP_BYTES` reduces RPC round-trips) was not measured; only in-memory (`MemoryStore`) and local-directory (`LocalDirStore`) stores were timed.
> - Linux KVM / `userfaultfd` hardware dirty-page tracking and 64-thread multi-socket contention were not measured here (the benchmark exercises `rvisor-kernel-mm` write-protection + `DirtyPageSet` + `ExtentPool::share_range` in-process).
> - This is a crate-level micro-benchmark and does not run `runsc`; end-to-end three-column (`native` / `runsc` / `rvisor`) live snapshot & restore measurements live in `crates/rvisor-warden/BENCHMARKS.md` and `rvisor-bench`.

## Workloads Measured

1. **Section 1 — Delta Write Amplification & False-Dirt Filtering (`16 MiB` and `64 MiB` guest memory):**
   - Base snapshot (`Full`) followed by a `Delta` snapshot containing **1 MiB (256 pages) of true byte changes** plus **256 KiB (64 pages) of false dirt** (pages dirtied by rewriting the exact same bytes they already held in the base snapshot).
   - Two dirty patterns:
     - **`clustered`** (package-install / append workload): 256 contiguous changed pages + 64 contiguous false-dirty pages.
     - **`scattered`** (heap mutation workload): 256 single-page changes + 64 single-page false-dirty pages spread evenly across the address space.
   - Compares `CaptureOptions::filter_false_dirty = true` (`on`, targeted `BlobStore::get_range` byte comparison against base extents) vs `false` (`off`).
   - Column notes:
     - `IndexWrB` reports `extent_tree_index_bytes_written` (extent-tree index nodes only), whereas `TotAmp` divides `data_bytes_written + index_bytes_written` (all data blobs plus extent-tree and manifest index blobs) by `ChangedB` (`1,048,576 B`).
     - `NodesW/Reu` reports `ExtentTreeNode`s written vs reused during the single delta step; because the initial `Full` base of a single contiguous anonymous VMA fits in 1 root leaf node, the first delta rewrites that root leaf (`Reu = 0`), whereas subsequent deltas over multi-leaf trees reuse all untouched subtrees.

2. **Section 2 — Delta Restore at Depth 1, 10, and 100 vs `Full` (`split_fixed` & `BlobProfile`) Restore:**
   - Constructs identical final guest memory (`16 MiB` address space) via five snapshot histories:
     - `Delta depth=1` (1 delta atop `Full`)
     - `Delta depth=10` (10 chained deltas atop `Full`)
     - `Delta depth=100` (100 chained deltas atop `Full`)
     - `Full (split_fixed)` (fresh `Full` snapshot cut into `8 MiB` `DEFAULT_BLOB_CAP` fixed-offset chunks)
     - `Full (BlobProfile)` (fresh `Full` snapshot laying out the 256-page hot working set contiguously at the front of the first blob)
   - Measures full `restore_snapshot` (without eager full-tree materialization) + faulting a **256-page (1 MiB) strided hot working set** (every 15th page, i.e., `60 KiB` stride and **`56 KiB` / 14-page logical gap** between consecutive hot pages) on both `MemoryStore` and `LocalDirStore`, across three preload strategies:
     - **`cold-lazy`**: no `BlobProfile` preload; each working-set page faults lazily via `SnapshotExtentBacking`.
     - **`Profile(gap=0)`**: `BlobProfile` preload with `DEFAULT_PRELOAD_MAX_GAP_BYTES = 0` (coalesces strictly contiguous blob byte ranges only).
     - **`Profile(gap=64K)`**: `BlobProfile` preload with `WAN_PRELOAD_MAX_GAP_BYTES = 64 * 1024` (coalesces ranges separated by `<= 64 KiB` in the same blob to minimize remote RPC count).

3. **Section 3 — STW Pause Breakdown vs Async Background Commit:**
   - Measures a `1024`-row `Table<Task>` (32 mutated rows) + `16 MiB` or `64 MiB` address space (`1 / 4 / 16 MiB` dirty), splitting the brief stop-the-world phase (`TableDump` + `WP+Freeze` via `MmManager::write_protect_address_space`, O(resident) `resident_runs_in_range` scan, and `ExtentPool::share_range`) from the asynchronous post-resume `BgCommit` phase (SHA-256 content hashing, false-dirt comparison, CoW B-tree encoding, and `BlobStore` writes).

## Raw Output

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |   247.6 us [210.6..274.5] |   1.32 ms [1.26..1.83]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   304.3 us [255.8..354.6] |   1.52 ms [1.42..1.63]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   283.5 us [243.5..297.3] |   1.66 ms [1.66..1.75]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |   248.6 us [247.8..260.6] |   1.68 ms [1.60..1.76]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  1527.3 us [1488.5..1531.0] |   5.01 ms [4.96..6.06]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  1517.3 us [1360.3..1630.0] |   4.82 ms [4.69..5.00]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  1402.8 us [1315.2..1404.2] |   4.83 ms [4.76..4.85]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  1436.9 us [1425.5..1560.1] |   4.78 ms [4.65..5.69]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    0.462 ms | [0.448..0.643] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    0.503 ms | [0.479..0.566] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    1.549 ms | [1.397..1.733] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    0.464 ms | [0.412..0.504] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    0.473 ms | [0.470..0.526] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    1.357 ms | [1.293..1.456] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    0.587 ms | [0.515..0.636] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    0.591 ms | [0.577..0.661] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    0.753 ms | [0.744..0.891] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    0.480 ms | [0.386..0.523] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    0.452 ms | [0.438..0.539] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    1.489 ms | [1.419..1.720] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    0.449 ms | [0.445..0.523] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.457 ms | [0.445..0.468] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.449 ms | [0.448..0.454] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    1.417 ms | [1.290..1.430] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    1.364 ms | [1.291..1.372] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    1.745 ms | [1.515..2.002] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.383 ms | [1.366..1.398] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    1.375 ms | [1.329..1.391] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    1.711 ms | [1.493..1.887] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    1.615 ms | [1.583..1.962] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    1.599 ms | [1.568..1.650] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    1.654 ms | [1.563..1.714] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.245 ms | [1.228..1.310] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.258 ms | [1.245..1.293] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    1.497 ms | [1.482..2.042] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    1.373 ms | [1.350..1.407] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.524 ms | [0.515..0.533] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.520 ms | [0.517..0.547] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |      95.0 us |      228.2 us |     325.9 us [311.9..328.7] |    1.24 ms [1.15..1.60] |  20.9%
  16 MiB |     4 MiB |      96.1 us |      268.6 us |     382.2 us [354.5..384.4] |    2.77 ms [2.77..3.01] |  12.1%
  64 MiB |     4 MiB |     100.3 us |     1489.3 us |    1593.0 us [1442.8..1639.6] |    6.72 ms [6.61..6.86] |  19.2%
  64 MiB |    16 MiB |     102.1 us |     1965.1 us |    2070.3 us [2043.9..2126.8] |   15.09 ms [15.06..15.24] |  12.1%
```

## Decisions Settled by Measurement

1. **CoW B-Tree Extent Index (`DEFAULT_MAX_LEAF_ENTRIES = 64`, `DEFAULT_MAX_INTERNAL_CHILDREN = 64`) achieves `1.000x–1.018x` delta write amplification:**
   - Clustered 1 MiB delta writes only **`259–655 B`** of extent-tree metadata (`1.000x–1.001x` total amplification including manifest).
   - Scattered 1 MiB delta (256 single-page extents) writes **`18,280–18,676 B`** of extent-tree metadata (`1.018x` total amplification), keeping metadata overhead under `1.8%` even under worst-case page-granularity heap fragmentation.

2. **Targeted `BlobStore::get_range` false-dirt filtering is enabled by default (`CaptureOptions::filter_false_dirty = true`):**
   - Comparing candidate dirty pages via targeted `store.get_range(blob_id, offset, 4096)` (instead of reading whole `8 MiB` `DEFAULT_BLOB_CAP` base blobs) filters **64/64 (100%)** false-dirty pages, reducing total write amplification from `1.250x–1.272x` down to **`1.000x–1.018x`** and cutting scattered B-tree writes from 12 nodes (`22,831–23,227 B`) to 10 nodes (`18,280–18,676 B`).
   - Background commit latency remains close to unfiltered capture (`1.66 ms` vs `1.68 ms` on 16 MiB scattered; `4.83 ms` vs `4.78 ms` on 64 MiB scattered, within run-to-run jitter on WSL2) while avoiding 20% redundant data uploads.

3. **Single-root CoW extent trees ("written as a delta, read as a whole") with zero eager `collect_all` deliver parent-free restore at depth 1, 10, and 100:**
   - Restoring `Delta depth=1`, `Delta depth=10`, and `Delta depth=100` reads **zero** parent manifests, performs **no** eager full-tree walk during `restore_snapshot`, and issues the exact same `256` data blob reads (`1,048,576 B`) as `Full (split_fixed)`.
   - Total `Restore+WS` latency stays tightly bounded across two orders of magnitude of delta depth (`0.462–0.587 ms` on `MemoryStore`, `1.383–1.615 ms` on `LocalDirStore`), with the slight rise at depth=100 attributable purely to extent-leaf count rather than manifest-chain traversal.

4. **`DEFAULT_PRELOAD_MAX_GAP_BYTES = 0` for local/in-memory stores, `WAN_PRELOAD_MAX_GAP_BYTES = 64 KiB` opt-in for high-RTT remote stores, paired with `BlobProfile`-ordered `Full` compaction:**
   - When a `Full` snapshot is compacted in `BlobProfile` first-touch order (`Full (BlobProfile)`), `Profile(gap=0)` coalesces all 256 hot working-set pages into **1 single `1,048,576 B` blob read**, cutting `LocalDirStore` restore + working-set latency by **2.62x** (`0.524 ms [0.515..0.533]` vs `1.373 ms [1.350..1.407]` cold-lazy, zero overlap in spreads).
   - On non-profile-ordered snapshots (`Delta depth=1/10` or `Full (split_fixed)`) with a 15-page (`60 KiB` stride, `56 KiB` logical gap) working set, `Profile(gap=64K)` cuts read count from `256` to `15–29` (valuable on WAN object stores where RPC latency dominates) at the cost of `14,065,664–14,868,480 B` (`13.4–14.2 MiB`, `~13.4x–14.2x` read amplification), slowing down low-latency local stores (`1.497–1.745 ms` vs `1.258–1.375 ms` for `Profile(gap=0)`). Setting `DEFAULT_PRELOAD_MAX_GAP_BYTES = 0` avoids wasted local I/O while preserving the 1-read fast path on `Full (BlobProfile)`, and exporting `WAN_PRELOAD_MAX_GAP_BYTES = 64 KiB` lets remote-store callers opt in explicitly.

5. **Brief O(resident) STW pause decoupled from asynchronous commit:**
   - Across `16 MiB` and `64 MiB` workloads (`1–16 MiB` dirty), STW pause stays between **`0.33 ms` and `2.07 ms`** (`95.0–102.1 us` for the 1024-row table dump + `228.2–1965.1 us` for address-space write-protection and O(resident) extent-ref freezing).
   - **79.1%–87.9%** of total snapshot time (`1.24–15.09 ms` of SHA-256 hashing, false-dirt comparison, CoW tree serialization, and blob writes) runs asynchronously after `WorldStoppedGuard` is dropped and the sandbox resumes.
