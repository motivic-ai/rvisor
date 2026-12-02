# `rvisor-warden-snapshot` Delta, Extent-Tree & Pause Benchmarks (M3 & Issue #100)

## Environment

- **Machine / CPU:** AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 threads, `x86_64`)
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (`--release` optimizations)
- **Commit measured:** `b81f805` (branch `kernel-snapshot-hardening`); the benchmark code in `benches/snapshot_delta_bench.rs` is unchanged since `main` `6c05078`, which was run back to back in the same session as the "before" (see "Before / After").
- **Command:** `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench` (each run is one invocation; the binary does 3 trials per cell and prints medians with `[min..max]`).
- **Runs:** 6 invocations on 2026-11-29 within 50 s, alternating `6c05078`, `b81f805`, three of each, from separately built binaries.
- **Load:** the host is shared and was busy with other agents' `cargo` builds throughout; timing columns move by up to 2-10x between runs. Only the deterministic columns (`DataWrB`, `IndexWrB`, `TotAmp`, `FDFltrd`, `NodesW/Reu`, `BlobReads`, `BytesRead`, `WarmHits`) are settled, and they are byte-identical across all six runs and both commits.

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

Run 1 at `b81f805`:

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |   352.8 us [351.4..497.5] |   2.26 ms [2.20..2.94]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   324.9 us [223.5..411.9] |   1.75 ms [1.24..2.12]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   304.6 us [271.2..366.2] |   2.12 ms [1.64..2.58]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |   392.8 us [360.3..691.6] |   2.28 ms [2.06..3.51]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  2601.6 us [1850.3..2925.4] |  11.62 ms [6.33..13.10]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  1408.8 us [1294.0..3077.6] |   5.34 ms [4.98..12.30]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  2236.2 us [1279.3..2543.9] |   6.22 ms [5.04..9.63]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  1530.2 us [1324.5..2876.9] |   8.97 ms [4.97..10.12]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    1.076 ms | [1.055..1.223] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    1.666 ms | [1.559..1.722] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    2.267 ms | [2.163..4.015] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.115 ms | [1.004..1.249] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    1.209 ms | [1.123..1.664] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    3.715 ms | [3.308..4.050] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    0.883 ms | [0.809..4.976] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    1.927 ms | [1.639..2.811] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    1.844 ms | [1.629..2.210] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.206 ms | [0.956..1.266] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.079 ms | [1.063..1.488] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    3.887 ms | [3.869..4.004] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    1.017 ms | [0.987..1.146] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    1.164 ms | [1.124..1.446] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.977 ms | [0.968..1.019] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    1.897 ms | [1.869..2.091] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    1.825 ms | [1.627..1.878] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    2.716 ms | [2.287..2.892] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.698 ms | [1.607..2.076] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    2.163 ms | [2.129..2.254] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    3.159 ms | [2.844..3.177] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    2.637 ms | [2.397..2.871] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    2.655 ms | [2.514..2.672] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    2.671 ms | [2.599..2.947] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.569 ms | [1.447..1.938] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.609 ms | [1.509..1.622] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    2.469 ms | [2.005..2.481] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    1.616 ms | [1.564..1.707] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.712 ms | [0.679..0.846] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.621 ms | [0.611..0.646] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |     107.3 us |      302.7 us |     413.8 us [346.0..473.5] |    1.62 ms [1.59..1.63] |  20.3%
  16 MiB |     4 MiB |     119.9 us |      380.3 us |     504.0 us [499.7..520.9] |    3.62 ms [3.57..3.82] |  12.2%
  64 MiB |     4 MiB |     106.4 us |     1889.2 us |    2000.0 us [1224.0..2269.6] |   10.19 ms [5.09..10.21] |  16.4%
  64 MiB |    16 MiB |     109.4 us |     2334.1 us |    2447.7 us [1444.9..2812.3] |   17.16 ms [11.48..18.17] |  12.5%
```

<details><summary>Run 2 at <code>b81f805</code></summary>

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |   404.5 us [389.1..555.1] |   2.79 ms [2.38..2.94]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   394.2 us [292.8..411.7] |   2.24 ms [2.13..2.72]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   479.4 us [475.7..486.1] |   2.80 ms [2.78..3.36]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |   538.6 us [277.6..553.2] |   3.01 ms [1.60..3.10]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  2617.5 us [2559.7..2637.3] |  11.18 ms [10.65..11.31]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  2375.2 us [2265.7..2825.2] |   9.14 ms [7.58..12.83]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  3204.7 us [2255.2..3531.8] |  13.41 ms [7.18..14.58]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  4006.1 us [3128.4..4366.1] |  15.84 ms [15.31..16.55]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    0.919 ms | [0.700..1.131] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    7.904 ms | [1.822..10.874] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |   12.161 ms | [8.341..12.483] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    4.125 ms | [0.987..8.482] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    7.223 ms | [3.880..13.125] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |   12.002 ms | [11.692..13.695] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    1.467 ms | [1.244..13.712] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    9.951 ms | [1.552..13.989] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    2.369 ms | [1.650..10.536] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.070 ms | [0.822..6.350] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.081 ms | [0.805..3.788] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    3.488 ms | [2.139..6.312] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    0.885 ms | [0.774..1.926] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.912 ms | [0.815..5.060] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    1.133 ms | [0.726..1.427] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    2.281 ms | [2.098..2.337] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    2.377 ms | [2.300..2.549] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    3.423 ms | [3.386..3.575] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    2.657 ms | [2.582..2.927] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    2.641 ms | [2.599..2.981] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    3.886 ms | [3.840..5.667] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    3.210 ms | [2.846..39.180] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    2.723 ms | [2.511..2.954] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    3.054 ms | [2.561..6.645] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    2.181 ms | [2.099..19.511] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    2.709 ms | [2.677..2.858] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    4.318 ms | [4.270..4.473] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    2.968 ms | [2.695..5.534] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    1.820 ms | [1.186..2.467] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    1.070 ms | [1.021..1.339] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |     136.7 us |      482.1 us |     624.2 us [551.4..783.3] |    2.51 ms [2.42..4.96] |  19.9%
  16 MiB |     4 MiB |     141.2 us |      805.3 us |     951.9 us [690.2..1234.3] |    9.92 ms [9.54..19.72] |   8.8%
  64 MiB |     4 MiB |     144.4 us |     3274.1 us |    3433.4 us [2776.7..3725.0] |   14.60 ms [14.07..18.58] |  19.0%
  64 MiB |    16 MiB |     145.7 us |     3912.9 us |    4065.0 us [2238.5..4336.2] |   27.47 ms [19.63..27.49] |  12.9%
```

</details>

<details><summary>Run 3 at <code>b81f805</code></summary>

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |   242.9 us [240.9..257.0] |   1.64 ms [1.61..1.71]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   255.7 us [245.6..267.9] |   1.61 ms [1.54..1.74]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   288.2 us [278.5..294.5] |   1.93 ms [1.76..1.98]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |   285.4 us [282.2..343.0] |   2.06 ms [1.82..2.12]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  1335.7 us [1255.2..1926.5] |   4.55 ms [4.55..6.57]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  1302.9 us [1280.5..1759.6] |   4.55 ms [4.45..6.37]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  1761.0 us [1260.5..1777.8] |   6.78 ms [4.62..6.79]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  1866.0 us [1817.2..1898.2] |   6.33 ms [5.90..6.50]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    0.645 ms | [0.643..0.840] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    0.628 ms | [0.573..0.775] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    2.600 ms | [2.565..2.868] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    0.750 ms | [0.681..0.814] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    0.970 ms | [0.830..1.002] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    2.808 ms | [2.225..3.265] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    1.023 ms | [0.888..1.335] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    0.851 ms | [0.725..1.130] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    0.823 ms | [0.736..1.028] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    0.476 ms | [0.456..0.585] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    0.465 ms | [0.457..0.517] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    1.389 ms | [1.079..2.111] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    0.456 ms | [0.452..0.722] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.504 ms | [0.476..0.573] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.533 ms | [0.516..0.598] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    1.691 ms | [1.490..1.779] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    1.437 ms | [1.425..1.926] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    1.438 ms | [1.245..1.945] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.696 ms | [1.597..33.401] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    1.833 ms | [1.646..1.885] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    1.614 ms | [1.288..1.735] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    2.429 ms | [2.360..23.542] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    2.317 ms | [2.063..2.646] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    2.206 ms | [2.020..2.743] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.503 ms | [1.501..6.619] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.393 ms | [1.357..1.688] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    2.375 ms | [1.888..2.584] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    1.581 ms | [1.561..8.147] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.599 ms | [0.572..1.181] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.885 ms | [0.561..1.453] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |     108.8 us |      336.5 us |     449.0 us [366.6..559.4] |    1.96 ms [1.63..2.32] |  18.6%
  16 MiB |     4 MiB |     115.3 us |      284.7 us |     403.1 us [369.3..530.9] |    2.45 ms [2.41..3.01] |  14.1%
  64 MiB |     4 MiB |     111.7 us |     2292.2 us |    2405.6 us [2384.5..2600.0] |   11.41 ms [10.96..14.60] |  17.4%
  64 MiB |    16 MiB |     126.4 us |     2595.5 us |    2727.6 us [1710.9..3327.4] |   18.39 ms [13.58..19.17] |  12.9%
```

</details>

<details><summary>Run 1 at <code>6c05078</code></summary>

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |  1094.1 us [798.1..1169.2] |   3.11 ms [2.46..3.64]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   933.4 us [685.7..1093.6] |   3.33 ms [2.45..3.73]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   913.8 us [816.1..1354.7] |   3.00 ms [2.85..4.30]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |  1213.9 us [804.9..1316.2] |   4.20 ms [2.57..4.30]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  5910.3 us [4016.8..6723.5] |  15.58 ms [11.27..17.76]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  6034.7 us [3693.9..6366.9] |  15.81 ms [7.70..16.31]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  4822.6 us [2920.7..5209.2] |  12.76 ms [5.20..15.25]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  5149.2 us [3161.5..5544.8] |  13.12 ms [5.58..15.70]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    0.999 ms | [0.899..1.561] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    0.920 ms | [0.825..1.518] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    2.495 ms | [2.254..4.020] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.590 ms | [1.342..1.643] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    1.211 ms | [1.107..1.974] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    3.577 ms | [2.962..3.599] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    2.165 ms | [1.523..5.279] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    2.785 ms | [2.076..6.267] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    3.105 ms | [2.903..3.292] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.177 ms | [1.023..1.700] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.106 ms | [1.066..3.055] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    2.814 ms | [2.327..3.501] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    0.974 ms | [0.957..1.062] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.785 ms | [0.744..1.055] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.745 ms | [0.727..0.792] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    2.858 ms | [2.682..3.014] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    3.381 ms | [3.268..3.508] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    4.854 ms | [4.116..5.092] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    2.825 ms | [2.810..2.885] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    3.429 ms | [3.331..3.511] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    4.834 ms | [4.706..5.571] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    8.858 ms | [3.878..51.862] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    3.935 ms | [3.214..7.032] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    3.126 ms | [2.466..3.265] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    3.586 ms | [3.096..6.052] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    2.172 ms | [2.058..2.648] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    3.031 ms | [2.821..3.533] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    2.076 ms | [2.071..2.096] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    1.073 ms | [1.008..1.148] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    1.021 ms | [0.988..1.046] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |     126.2 us |      732.0 us |     863.0 us [651.6..1048.8] |    2.32 ms [1.74..2.61] |  27.1%
  16 MiB |     4 MiB |     136.4 us |      848.5 us |     984.5 us [785.1..1060.5] |    4.72 ms [3.64..5.22] |  17.2%
  64 MiB |     4 MiB |     134.1 us |     4495.8 us |    4640.5 us [4217.9..4782.2] |   15.06 ms [12.84..18.51] |  23.6%
  64 MiB |    16 MiB |     131.9 us |     4725.5 us |    4864.5 us [4821.2..6962.6] |   24.44 ms [24.07..26.47] |  16.6%
```

</details>

<details><summary>Run 2 at <code>6c05078</code></summary>

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |   562.5 us [529.2..593.2] |   1.91 ms [1.63..2.02]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   578.7 us [573.7..660.8] |   1.69 ms [1.66..1.72]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   585.8 us [565.2..798.4] |   2.14 ms [2.12..2.41]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |   470.7 us [460.5..490.7] |   1.23 ms [1.18..1.39]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  2592.4 us [2464.2..3099.3] |   4.81 ms [4.60..6.80]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  3602.1 us [3570.3..5033.2] |   7.58 ms [6.02..12.87]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  2656.9 us [2455.6..4042.1] |   5.08 ms [4.62..9.89]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  3482.8 us [3341.4..4034.8] |   8.49 ms [7.27..10.40]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    0.880 ms | [0.772..1.258] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    0.775 ms | [0.665..0.875] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    2.171 ms | [2.168..2.568] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.165 ms | [1.131..1.481] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    0.938 ms | [0.800..1.300] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    1.427 ms | [1.168..2.051] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    0.925 ms | [0.773..1.980] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    0.953 ms | [0.946..1.280] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    1.660 ms | [1.458..2.111] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.022 ms | [0.668..1.076] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    0.839 ms | [0.763..1.039] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    1.478 ms | [1.232..2.002] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    0.641 ms | [0.604..0.817] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.690 ms | [0.682..0.692] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.659 ms | [0.631..0.662] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    2.399 ms | [2.291..2.468] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    2.443 ms | [2.252..2.517] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    3.438 ms | [3.244..3.452] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    2.586 ms | [2.090..3.230] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    1.649 ms | [1.599..1.880] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    1.759 ms | [1.465..2.173] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    2.034 ms | [1.946..4.008] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    3.290 ms | [2.866..3.830] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    3.540 ms | [3.088..3.546] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    2.216 ms | [2.096..2.566] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    2.479 ms | [2.472..2.755] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    1.812 ms | [1.590..3.164] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    2.015 ms | [2.014..2.152] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    1.005 ms | [0.994..1.033] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.991 ms | [0.949..0.992] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |      99.0 us |      473.7 us |     575.9 us [562.0..647.4] |    1.12 ms [1.03..1.43] |  34.0%
  16 MiB |     4 MiB |     109.6 us |      727.2 us |     840.3 us [665.2..926.4] |    4.34 ms [2.51..4.77] |  16.2%
  64 MiB |     4 MiB |     125.1 us |     4052.0 us |    4221.6 us [2825.6..5666.7] |   13.37 ms [9.37..15.66] |  24.0%
  64 MiB |    16 MiB |     121.5 us |     5073.7 us |    5217.3 us [2900.1..5322.2] |   21.21 ms [15.15..22.63] |  19.7%
```

</details>

<details><summary>Run 3 at <code>6c05078</code></summary>

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 1: Delta Write Amplification & False-Dirt Filtering (1 MiB true change + 256 KiB false dirt) ---
Size     | Pattern   | FDFltr |   ChangedB |    DataWrB |  IndexWrB |  TotAmp | FDFltrd | NodesW/Reu | STW Pause (med [spread]) | BgCommit (med [spread])
---------+-----------+--------+------------+------------+-----------+---------+---------+------------+--------------------------+----------------------
  16 MiB | clustered | on     |    1048576 |    1048576 |       259 |  1.000x |   64/64 |     1/0    |   674.8 us [487.3..849.5] |   1.91 ms [1.84..2.73]
  16 MiB | clustered | off    |    1048576 |    1310720 |       259 |  1.250x |    0/64 |     1/0    |   561.5 us [511.1..655.7] |   1.87 ms [1.85..2.97]
  16 MiB | scattered | on     |    1048576 |    1048576 |     18280 |  1.018x |   64/64 |    10/0    |   623.0 us [578.5..625.1] |   2.21 ms [1.93..2.23]
  16 MiB | scattered | off    |    1048576 |    1310720 |     22831 |  1.272x |    0/64 |    12/0    |   500.7 us [471.6..871.0] |   1.64 ms [1.36..2.69]
  64 MiB | clustered | on     |    1048576 |    1048576 |       655 |  1.001x |   64/64 |     1/0    |  3783.1 us [3256.4..3902.9] |   8.24 ms [7.31..9.62]
  64 MiB | clustered | off    |    1048576 |    1310720 |       655 |  1.251x |    0/64 |     1/0    |  3534.1 us [3439.1..3759.1] |   8.05 ms [7.91..8.36]
  64 MiB | scattered | on     |    1048576 |    1048576 |     18676 |  1.018x |   64/64 |    10/0    |  3443.9 us [3336.6..4992.8] |  10.18 ms [6.10..11.87]
  64 MiB | scattered | off    |    1048576 |    1310720 |     23227 |  1.272x |    0/64 |    12/0    |  2402.5 us [2389.1..3035.1] |   4.65 ms [4.59..6.65]

--- Section 2 (MemoryStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    0.740 ms | [0.684..0.966] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    0.754 ms | [0.735..0.841] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    2.056 ms | [1.978..2.345] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    0.721 ms | [0.689..0.809] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    0.797 ms | [0.681..0.971] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    2.020 ms | [1.959..2.348] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    0.927 ms | [0.923..1.104] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    1.004 ms | [0.983..1.108] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    1.254 ms | [1.236..1.465] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    0.678 ms | [0.633..0.750] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    0.688 ms | [0.679..0.756] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    2.126 ms | [2.058..2.351] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    0.741 ms | [0.668..0.922] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.786 ms | [0.709..0.831] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.665 ms | [0.644..0.671] |          1 |    1048576 |      256

--- Section 2 (LocalDirStore): Restore + 256-page (1 MiB) Working-Set Fault Latency (3-trial median) ---
Snapshot               | Preload         |  Restore+WS |     Spread [ms] |  BlobReads |  BytesRead | WarmHits
-----------------------+-----------------+-------------+-----------------+------------+------------+---------
Delta depth=1          | cold-lazy       |    2.021 ms | [1.971..2.103] |        256 |    1048576 |        0
Delta depth=1          | Profile(gap=0)  |    1.641 ms | [1.579..1.758] |        256 |    1048576 |      256
Delta depth=1          | Profile(gap=64K) |    1.749 ms | [1.661..2.597] |         16 |   14811136 |      256
Delta depth=10         | cold-lazy       |    1.771 ms | [1.743..2.023] |        256 |    1048576 |        0
Delta depth=10         | Profile(gap=0)  |    1.663 ms | [1.600..1.769] |        256 |    1048576 |      256
Delta depth=10         | Profile(gap=64K) |    2.242 ms | [2.105..2.641] |         29 |   14065664 |      256
Delta depth=100        | cold-lazy       |    2.170 ms | [2.047..2.767] |        256 |    1048576 |        0
Delta depth=100        | Profile(gap=0)  |    2.003 ms | [1.913..2.094] |        256 |    1048576 |      256
Delta depth=100        | Profile(gap=64K) |    2.107 ms | [2.081..2.286] |        192 |    4718592 |      256
Full (split_fixed)     | cold-lazy       |    1.609 ms | [1.542..1.738] |        256 |    1048576 |        0
Full (split_fixed)     | Profile(gap=0)  |    1.551 ms | [1.543..1.690] |        256 |    1048576 |      256
Full (split_fixed)     | Profile(gap=64K) |    2.210 ms | [2.140..2.734] |         15 |   14868480 |      256
Full (BlobProfile)     | cold-lazy       |    1.711 ms | [1.679..1.947] |        256 |    1048576 |        0
Full (BlobProfile)     | Profile(gap=0)  |    0.846 ms | [0.758..0.856] |          1 |    1048576 |      256
Full (BlobProfile)     | Profile(gap=64K) |    0.816 ms | [0.710..0.847] |          1 |    1048576 |      256

--- Section 3: STW Pause Breakdown (1024-row Table + Guest Memory) vs Async Background Commit ---
Size     | Dirty     |    TableDump |     WP+Freeze | Total STW (med [spread])   | BgCommit (med [spread])  | Pause%
---------+-----------+--------------+---------------+----------------------------+--------------------------+-------
  16 MiB |     1 MiB |     100.2 us |      539.3 us |     642.5 us [554.1..695.8] |    1.10 ms [1.03..1.57] |  36.8%
  16 MiB |     4 MiB |      97.7 us |      510.4 us |     610.3 us [591.0..864.7] |    2.51 ms [2.22..3.87] |  19.6%
  64 MiB |     4 MiB |     116.7 us |     3117.2 us |    3238.3 us [2893.9..3606.6] |    9.47 ms [8.85..10.97] |  25.5%
  64 MiB |    16 MiB |     112.3 us |     3487.3 us |    3604.1 us [3537.0..3773.8] |   17.06 ms [16.95..17.78] |  17.4%
```

</details>

## Before / After (`6c05078` vs `b81f805`, same session)

Medians per invocation, in run order:

| Cell | `6c05078` runs 1 / 2 / 3 | `b81f805` runs 1 / 2 / 3 |
|---|---|---|
| Section 1, 16 MiB clustered, filter on: STW pause | 1094.1 / 562.5 / 674.8 us | 352.8 / 404.5 / 242.9 us |
| Section 1, 64 MiB clustered, filter on: STW pause | 5910.3 / 2592.4 / 3783.1 us | 2601.6 / 2617.5 / 1335.7 us |
| Section 2 MemoryStore, `Delta depth=100` cold-lazy: Restore+WS | 2.165 / 0.925 / 0.927 ms | 0.883 / 1.467 / 1.023 ms |
| Section 3, 16 MiB / 1 MiB dirty: Total STW | 863.0 / 575.9 / 642.5 us | 413.8 / 624.2 / 449.0 us |

What this decides: nothing yet.
- 16 MiB STW pause: every `b81f805` median is below every `6c05078` median, but the per-trial ranges overlap (`6c05078` lowest trial 487.3 us, `b81f805` highest 555.1 us), and the spread of the `6c05078` medians alone (562.5 to 1094.1 us) is wider than the gap between the two commits' middle medians (674.8 vs 352.8 us). It points to the O(resident) capture helping, but on this host it is not settled.
- `Delta depth=100` restore: the two commits overlap completely. The earlier claim (`0.973 ms` to `0.587 ms`) compared numbers from different runs and is withdrawn.
- Re-run on an idle machine to settle either.

## Decisions Settled by Measurement

1. **CoW B-Tree Extent Index (`DEFAULT_MAX_LEAF_ENTRIES = 64`, `DEFAULT_MAX_INTERNAL_CHILDREN = 64`) achieves `1.000x–1.018x` delta write amplification:**
   - Clustered 1 MiB delta writes only **`259–655 B`** of extent-tree metadata (`1.000x–1.001x` total amplification including manifest).
   - Scattered 1 MiB delta (256 single-page extents) writes **`18,280–18,676 B`** of extent-tree metadata (`1.018x` total amplification), keeping metadata overhead under `1.8%` even under worst-case page-granularity heap fragmentation.

2. **Targeted `BlobStore::get_range` false-dirt filtering is enabled by default (`CaptureOptions::filter_false_dirty = true`):**
   - Comparing candidate dirty pages via targeted `store.get_range(blob_id, offset, 4096)` (instead of reading whole `8 MiB` `DEFAULT_BLOB_CAP` base blobs) filters **64/64 (100%)** false-dirty pages, reducing total write amplification from `1.250x–1.272x` down to **`1.000x–1.018x`** and cutting scattered B-tree writes from 12 nodes (`22,831–23,227 B`) to 10 nodes (`18,280–18,676 B`).
   - Background commit with the filter is no slower than without it within this host's noise (16 MiB scattered: `2.12 / 2.80 / 1.93 ms` on vs `2.28 / 3.01 / 2.06 ms` off across runs 1-3 at `b81f805`), while avoiding 20% redundant data uploads.

3. **Single-root CoW extent trees ("written as a delta, read as a whole") with zero eager `collect_all` deliver parent-free restore at depth 1, 10, and 100:**
   - Restoring `Delta depth=1`, `Delta depth=10`, and `Delta depth=100` reads **zero** parent manifests, performs **no** eager full-tree walk during `restore_snapshot`, and issues the exact same `256` data blob reads (`1,048,576 B`) as `Full (split_fixed)`.
   - Read counts and bytes are identical at every depth. The `Restore+WS` timings at `b81f805` (cold-lazy, `MemoryStore`: `0.645–4.125 ms` across depths and runs) are too noisy on this host to say how latency scales with depth.

4. **`DEFAULT_PRELOAD_MAX_GAP_BYTES = 0` for local/in-memory stores, `WAN_PRELOAD_MAX_GAP_BYTES = 64 KiB` opt-in for high-RTT remote stores, paired with `BlobProfile`-ordered `Full` compaction:**
   - When a `Full` snapshot is compacted in `BlobProfile` first-touch order (`Full (BlobProfile)`), `Profile(gap=0)` coalesces all 256 hot working-set pages into **1 single `1,048,576 B` blob read**, cutting `LocalDirStore` restore + working-set latency in all three runs at `b81f805` (`0.712 / 1.820 / 0.599 ms` vs `1.616 / 2.968 / 1.581 ms` cold-lazy, `1.6x–2.6x`). The 256-to-1 read count is the settled part.
   - On non-profile-ordered snapshots (`Delta depth=1/10` or `Full (split_fixed)`) with a 15-page (`60 KiB` stride, `56 KiB` logical gap) working set, `Profile(gap=64K)` cuts read count from `256` to `15–29` (valuable on WAN object stores where RPC latency dominates) at the cost of `14,065,664–14,868,480 B` (`13.4–14.2 MiB`, `~13.4x–14.2x` read amplification), which costs more than it saves on low-latency local stores (`LocalDirStore` `Delta depth=1` gap=64K vs gap=0: `2.716 / 3.423 ms` vs `1.825 / 2.377 ms` in runs 1-2; equal in run 3, `1.438` vs `1.437 ms`, so this timing is not settled). Setting `DEFAULT_PRELOAD_MAX_GAP_BYTES = 0` avoids wasted local I/O while preserving the 1-read fast path on `Full (BlobProfile)`, and exporting `WAN_PRELOAD_MAX_GAP_BYTES = 64 KiB` lets remote-store callers opt in explicitly.

5. **Brief O(resident) STW pause decoupled from asynchronous commit:**
   - Across `16 MiB` and `64 MiB` workloads (`1–16 MiB` dirty), STW pause medians at `b81f805` range from **`0.40 ms` to `4.07 ms`** (`106–146 us` for the 1024-row table dump + `285–3913 us` for address-space write-protection and O(resident) extent-ref freezing).
   - **79.7%–91.2%** of total snapshot time (`1.62–27.47 ms` of SHA-256 hashing, false-dirt comparison, CoW tree serialization, and blob writes) runs asynchronously after `WorldStoppedGuard` is dropped and the sandbox resumes.

## Live task state and clean private file pages (issues 268 and 347), same session

- **What changed:** the live task record now carries the process's signal state, limits and identity (manifest version 2), and the capture freezes every `FileContent` reached through a file mapping, `MAP_PRIVATE` ones included, so a `pwrite` after the stop copies a clean private page up instead of writing the frozen one.
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), `Linux 6.18.58.1-microsoft-standard-WSL2`, shared with other agents' builds (busy throughout).
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile.
- **Command:** `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench`, built once per side with `--no-run` and the two binaries run alternately, three times each, 2026-11-29 20:55:43Z-20:56:28Z.
- **Before:** `d979fd4` with this branch's `benches/snapshot_delta_bench.rs` from `310e5674` (Sections 4 and 5 only use APIs present at `d979fd4`). **After:** `310e5674`, with the root `Cargo.toml` duplicate-`rustix` fix of PR #436 applied locally because `main` did not build without it (it does not touch this crate).
- Sections 1-3 do not exercise the change and are not repeated here. Section 4: one parked task in a one-page address space, 15 trials. Section 5: a `MAP_PRIVATE` file mapping of 16 or 1024 read-faulted pages, a Full snapshot, then one `write_file` over the whole file, 15 trials.

| | before (runs 1 / 2 / 3) | after (runs 1 / 2 / 3) |
|---|---|---|
| Manifest bytes, default signal state | 1282 | 1579 (+297) |
| Manifest bytes, 15 handlers, 3 blocked, 10 pending | 1282 | 3359 (+2077) |
| STW median, default signal state | 23.3 / 13.6 / 26.6 us | 23.6 / 18.4 / 37.6 us |
| STW median, 15 handlers, 3 blocked, 10 pending | 17.7 / 10.0 / 30.6 us | 14.2 / 18.9 / 43.0 us |
| STW median, 4 MiB private file mapping | 74.3 / 66.7 / 80.2 us | 80.3 / 82.7 / 85.7 us |
| First pwrite over 64 KiB after the snapshot | 1.6 / 1.9 / 1.9 us | 8.0 / 7.5 / 9.6 us |
| First pwrite over 4 MiB after the snapshot | 352.3 / 220.5 / 421.5 us | 821.8 / 729.6 / 916.1 us |

**Read:** manifest bytes are deterministic: 297 B per task for the always-present fields (16 rlimits, comm, dumpable, pdeathsig, subreaper, next tid, counts) plus 36 B per non-default disposition and 124 B per pending signal (15 x 36 + 10 x 124 = 1780 = 2077 - 297). With one live task the STW pause does not move measurably: run-to-run spread (10-43 us) is wider than any gap between the sides. With the 4 MiB private file mapping, every "after" pause median (80.3 / 82.7 / 85.7 us) is above every "before" one (74.3 / 66.7 / 80.2 us), about 10 % higher; that fits the stop now freezing the mapped `FileContent`, but three runs on a busy host do not establish it. The main cost of issue 347's fix lands after the snapshot, on the first write to each frozen file page: it is copied up instead of written in place, 2-4x slower for that one write at 4 MiB (~0.2-0.4 ms to ~0.7-0.9 ms medians) and 4-6x at 64 KiB (1.6-1.9 us to 7.5-9.6 us); later writes hit the copy and cost what they did before. Decided: keep both; the record is small and the copy-up is paid once per page per snapshot, as for `MAP_SHARED` file pages already.

Raw output (Sections 4 and 5 of each run):

```text
##### before run 1 20:55:43Z
--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, 15 trials) ---
Task                               | Total STW (med [spread])   | ManifestB
-----------------------------------+----------------------------+----------
default signal state               |    23.3 us [9.5..126.8] |      1282
15 handlers, 3 blocked, 10 pending |    17.7 us [12.3..40.1] |      1282
--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It (15 trials) ---
Mapped   | Total STW (med [spread])   | First pwrite (med [spread]) 
---------+----------------------------+-----------------------------
64 KiB   |     4.9 us [2.3..11.7] |      1.6 us [1.5..3.2]
4096 KiB |    74.3 us [57.7..97.6] |    352.3 us [193.1..6208.2]
##### after run 1 20:55:50Z
--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, 15 trials) ---
Task                               | Total STW (med [spread])   | ManifestB
-----------------------------------+----------------------------+----------
default signal state               |    23.6 us [13.0..43.3] |      1579
15 handlers, 3 blocked, 10 pending |    14.2 us [11.8..90.4] |      3359
--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It (15 trials) ---
Mapped   | Total STW (med [spread])   | First pwrite (med [spread]) 
---------+----------------------------+-----------------------------
64 KiB   |     5.2 us [2.2..18.5] |      8.0 us [4.7..30.1]
4096 KiB |    80.3 us [59.9..113.1] |    821.8 us [478.0..1273.8]
##### before run 2 20:56:01Z
--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, 15 trials) ---
Task                               | Total STW (med [spread])   | ManifestB
-----------------------------------+----------------------------+----------
default signal state               |    13.6 us [8.6..31.7] |      1282
15 handlers, 3 blocked, 10 pending |    10.0 us [5.0..14.9] |      1282
--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It (15 trials) ---
Mapped   | Total STW (med [spread])   | First pwrite (med [spread]) 
---------+----------------------------+-----------------------------
64 KiB   |     3.4 us [2.3..12.5] |      1.9 us [1.6..3.9]
4096 KiB |    66.7 us [56.3..166.1] |    220.5 us [124.5..553.3]
##### after run 2 20:56:08Z
--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, 15 trials) ---
Task                               | Total STW (med [spread])   | ManifestB
-----------------------------------+----------------------------+----------
default signal state               |    18.4 us [12.5..35.6] |      1579
15 handlers, 3 blocked, 10 pending |    18.9 us [13.4..36.1] |      3359
--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It (15 trials) ---
Mapped   | Total STW (med [spread])   | First pwrite (med [spread]) 
---------+----------------------------+-----------------------------
64 KiB   |     4.0 us [2.6..8.2] |      7.5 us [5.7..14.2]
4096 KiB |    82.7 us [70.7..120.2] |    729.6 us [347.3..13318.3]
##### before run 3 20:56:15Z
--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, 15 trials) ---
Task                               | Total STW (med [spread])   | ManifestB
-----------------------------------+----------------------------+----------
default signal state               |    26.6 us [13.6..40.9] |      1282
15 handlers, 3 blocked, 10 pending |    30.6 us [16.6..188.6] |      1282
--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It (15 trials) ---
Mapped   | Total STW (med [spread])   | First pwrite (med [spread]) 
---------+----------------------------+-----------------------------
64 KiB   |     4.8 us [2.2..10.2] |      1.9 us [1.6..3.2]
4096 KiB |    80.2 us [57.7..93.1] |    421.5 us [167.0..12493.6]
##### after run 3 20:56:28Z
--- Section 4: STW Pause & Manifest Size With One Live Task (4 KiB space, 15 trials) ---
Task                               | Total STW (med [spread])   | ManifestB
-----------------------------------+----------------------------+----------
default signal state               |    37.6 us [12.3..126.2] |      1579
15 handlers, 3 blocked, 10 pending |    43.0 us [15.8..66.5] |      3359
--- Section 5: Clean MAP_PRIVATE File Mapping, Then pwrite Over It (15 trials) ---
Mapped   | Total STW (med [spread])   | First pwrite (med [spread]) 
---------+----------------------------+-----------------------------
64 KiB   |     9.5 us [4.1..21.4] |      9.6 us [5.5..31.8]
4096 KiB |    85.7 us [70.6..108.1] |    916.1 us [609.6..101065.4]
```

## S3 + NVMe parameter sweep (Open Decision #4, M3 Decision 3 / M4): local baseline

Harness: `benches/snapshot_s3_nvme_sweep.rs`. It sweeps `blob_cap` (Suite 1), restore
`fetch_unit_pages` (Suite 2) and `BlobProfile` preload `max_gap_bytes` (Suite 3) on three
columns: `LocalDirStore` | `MockS3` | `AWS S3`. This section is the **local baseline only**.
The `AWS S3` column was not run (`RVISOR_S3_BUCKET` unset), and the `LocalDirStore` column
ran on a WSL2 virtual disk, not NVMe. Real NVMe and real S3 numbers wait on the rented
hardware offered in #229. **Nothing is decided here.** The observations below are interim.

### How to run

```sh
cargo bench -p rvisor-warden-snapshot --bench snapshot_s3_nvme_sweep
```

| Variable | Effect |
|---|---|
| `RVISOR_BENCH_NVME_DIR` | Parent directory for the `LocalDirStore` column (point it at the NVMe mount). The default is `std::env::temp_dir()`. A fresh unique subdirectory is always created and removed on drop. |
| `RVISOR_BENCH_WORKING_SET_MIB` | Working set `W` in MiB. Default `64`, minimum `4`. `256` and up work; the bench host keeps two copies of guest memory, so memory use is about `2 x W` per `blob_cap` step. |
| `RVISOR_S3_BUCKET` + `AWS_ACCESS_KEY_ID` + `AWS_SECRET_ACCESS_KEY` + `AWS_REGION` (+ optional `AWS_SESSION_TOKEN`) | Turns on the `AWS S3` column (HTTPS, `RustlsHttpTransport`, 10 s connect / 60 s I/O timeouts). If the bucket is unset, the bench prints `AWS S3: empty, not run: RVISOR_S3_BUCKET unset`. If the bucket is set and any required variable is missing, it exits 1 and names the missing variable(s). Objects go under `rvisor-bench/<random 16 hex>/` and are deleted by a `Drop` guard: first a batch delete of the tracked keys, then a retried `purge_prefix` over the run prefix. Errors are reduced to the HTTP status and S3 error code. Bucket, endpoint, keys, tokens and request IDs are never printed. |

What each suite measures (`W` = 64 MiB here): 75 % unique patterned pages, 12.5 % a 2 MiB block repeated, 12.5 % zero pages.

1. **Suite 1, `blob_cap` 2 / 4 / 8 / 16 MiB.** A Full snapshot of `W`, then a Delta after 5 % of
   pages (3.2 MiB, contiguous) are rewritten. Reports stored bytes, dedupe, data blobs,
   Delta write amplification, wall time for each commit, and (S3 columns) the wire-level
   request count for each commit from `S3RequestCounter`.
2. **Suite 2, `fetch_unit_pages` 16 / 64 / 128 / 256 (64 KiB / 256 KiB / 512 KiB / 1 MiB).** A lazy
   `RestoreOptions::resume` of the 8 MiB-`blob_cap` Full, then cold 4 KiB faults through the
   `SnapshotExtentBacking` (`copy_in`). The sequential pass covers 16 MiB. The random pass is
   256 seeded pages over the unique region in one fresh restore per `fetch_unit`. Reports blob
   reads, read amplification, and wall time or per-fault p50 / p95.
3. **Suite 3, `max_gap_bytes` 0 / 64 KiB / 256 KiB.** `WarmPageCache::preload_from_profile_with_gap`
   of 256 single-page profile entries spaced by 16 / 32 / 128 KiB gaps. Reports range GETs
   (`PreloadReport::blob_reads`), the `GetObject` count seen on the wire (S3 columns), bytes
   fetched, and wall time.

Each invocation runs every cell once. The spread below is across 3 back-to-back invocations.

### Environment

- **Machine / CPU:** AMD Ryzen 9 9950X3D 16-Core Processor (16 cores / 32 threads, `x86_64`), 78 GiB RAM visible to the VM
- **OS / Kernel:** Ubuntu 24.04.3 LTS under WSL2, `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Storage under `LocalDirStore`:** ext4 on a WSL2 virtual disk (`temp_dir()`; `RVISOR_BENCH_NVME_DIR` unset). This is not raw NVMe.
- **`MockS3`:** the in-process `rvisor_blob::MockS3Server` (HTTP/1.1 on `127.0.0.1:0`, unversioned) driven through `S3Store` + `PlainHttpTransport`. It counts requests correctly. Its timings are loopback plus the mock's own handling and say nothing about S3 latency.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (optimized)
- **Commit measured:** `09f6019f` (branch `kernel-s3-nvme-sweep`, on top of `main` `68dd5580`)
- **Command:** `timeout 240 cargo bench -p rvisor-warden-snapshot --bench snapshot_s3_nvme_sweep`, run 3 times back to back on 2026-11-30 between 04:23:25Z and 04:23:36Z with `RVISOR_S3_BUCKET`, `RVISOR_BENCH_NVME_DIR` and `RVISOR_BENCH_WORKING_SET_MIB` unset. All 3 exited 0.
- **Load:** the host is shared with other agents' builds, so timing columns move between runs.

> **Not run / not verified here:** the `AWS S3` column (no bucket); real NVMe (`LocalDirStore` ran on a WSL2 virtual disk); `W` = 256 MiB or more (only the default 64 MiB was run); `arm64`; bare metal. Per AGENTS.md, a cell with no measurement stays empty and is never filled from another host.

### Deterministic columns (identical in all 3 runs)

| blob_cap | Stored | Dedupe | Data blobs | Full S3 requests | Delta write amp | Delta S3 requests |
|---|---|---|---|---|---|---|
| 2 MiB | 50.00 MiB | 1.28x | 25 | 30 PUT | 1.001x | 825 (4 PUT, 821 GET) |
| 4 MiB | 52.00 MiB | 1.23x | 13 | 16 PUT | 1.000x | 824 (3 PUT, 821 GET) |
| 8 MiB | 56.00 MiB | 1.14x | 7 | 9 PUT | 1.000x | 824 (3 PUT, 821 GET) |
| 16 MiB | 56.00 MiB | 1.14x | 4 | 6 PUT | 1.000x | 824 (3 PUT, 821 GET) |

| fetch_unit | Seq 16 MiB blob reads | Seq read amp | Random 256-fault blob reads |
|---|---|---|---|
| 64 KiB / 16p | 256 | 1.00x | 219 |
| 256 KiB / 64p | 64 | 1.00x | 149 |
| 512 KiB / 128p | 32 | 1.00x | 109 |
| 1 MiB / 256p | 16 | 1.00x | 78 |

| Stride gap | max_gap 0 | max_gap 64 KiB | max_gap 256 KiB |
|---|---|---|---|
| 16 KiB | 256 GETs, 1.00 MiB | 5 GETs, 4.92 MiB | 5 GETs, 4.92 MiB |
| 32 KiB | 256 GETs, 1.00 MiB | 9 GETs, 8.72 MiB | 9 GETs, 8.72 MiB |
| 128 KiB | 256 GETs, 1.00 MiB | 256 GETs, 1.00 MiB | 33 GETs, 28.88 MiB |

`PreloadReport::blob_reads` matches the wire `GetObject` count in every cell except the first
preload of a run, which has one more GET (257). That extra GET is the extent-tree index blob.

### Timing spread, min..max over 3 runs (ms unless noted)

| Cell | LocalDirStore | MockS3 | AWS S3 |
|---|---|---|---|
| Full, 2 MiB cap | 95.8..133.1 | 135.3..209.9 | empty: not run |
| Full, 4 MiB cap | 85.3..126.3 | 142.2..208.1 | empty: not run |
| Full, 8 MiB cap | 68.3..101.7 | 148.5..155.0 | empty: not run |
| Full, 16 MiB cap | 61.8..121.8 | 161.7..190.4 | empty: not run |
| Delta 5 %, 2 MiB cap | 6.5..13.6 | 217.0..348.5 | empty: not run |
| Delta 5 %, 4 MiB cap | 6.8..9.1 | 219.1..249.6 | empty: not run |
| Delta 5 %, 8 MiB cap | 8.0..15.2 | 219.0..262.5 | empty: not run |
| Delta 5 %, 16 MiB cap | 7.4..14.6 | 226.5..324.2 | empty: not run |
| Seq 16 MiB, 16p | 5.4..10.0 | 78.4..143.1 | empty: not run |
| Seq 16 MiB, 64p | 3.8..7.0 | 27.9..32.6 | empty: not run |
| Seq 16 MiB, 128p | 3.7..4.9 | 18.8..22.6 | empty: not run |
| Seq 16 MiB, 256p | 3.9..7.9 | 14.8..18.4 | empty: not run |
| Random p50 / p95 (us), 16p | 9.9..20.6 / 12.8..33.0 | 286.0..355.3 / 345.2..507.2 | empty: not run |
| Random p50 / p95 (us), 64p | 23.8..47.5 / 41.6..75.4 | 362.5..399.0 / 478.0..539.3 | empty: not run |
| Random p50 / p95 (us), 128p | 1.3..4.3 / 74.0..190.5 | 2.7..4.2 / 558.5..793.6 | empty: not run |
| Random p50 / p95 (us), 256p | 1.2..1.9 / 153.0..248.9 | 2.1..3.8 / 772.0..1469.3 | empty: not run |
| Preload, 16 KiB stride, gap 0 | 1.05..1.61 | 65.5..84.1 | empty: not run |
| Preload, 16 KiB stride, gap 64 KiB | 0.49..0.89 | 3.59..4.15 | empty: not run |
| Preload, 16 KiB stride, gap 256 KiB | 0.28..0.66 | 3.38..3.63 | empty: not run |
| Preload, 32 KiB stride, gap 0 | 0.96..1.28 | 65.1..71.3 | empty: not run |
| Preload, 32 KiB stride, gap 64 KiB | 0.61..1.04 | 6.36..6.53 | empty: not run |
| Preload, 32 KiB stride, gap 256 KiB | 0.44..0.90 | 5.86..7.13 | empty: not run |
| Preload, 128 KiB stride, gap 0 | 1.02..1.25 | 64.9..71.7 | empty: not run |
| Preload, 128 KiB stride, gap 64 KiB | 0.96..1.16 | 66.7..96.5 | empty: not run |
| Preload, 128 KiB stride, gap 256 KiB | 2.61..4.41 | 20.4..247.6 | empty: not run |

### Interim observations (not decisions)

- **`blob_cap` and dedupe.** Blob dedupe is per whole content-addressed blob. In this
  workload, only a cap no larger than the 2 MiB repeat period dedupes the repeated region
  completely: stored bytes are 50 / 52 / 56 / 56 MiB for caps 2 / 4 / 8 / 16 MiB. The cost is
  more PUTs per Full: 30 / 16 / 9 / 6. Full commit time on both local columns falls or stays
  flat as the cap grows, but adjacent caps have overlapping spreads. Which cap wins depends
  on per-PUT cost on real S3 versus the dedupe the fleet actually sees. That needs #229
  hardware and real images.
- **Delta commit on an object store costs one GET per dirty page.** Every cap shows Delta
  write amplification of 1.000x, but on the S3 columns the Delta issues **821 GETs** for
  819 dirty pages, plus 3-4 PUTs. The GETs come from false-dirty filtering
  (`CaptureOptions::filter_false_dirty`, default on): each candidate dirty page is compared
  against its base backing with a ranged read (`page_matches_backing`, in `capture.rs`).
  MockS3 Delta wall time (217-349 ms for 3.2 MiB) is about 820 x the mock's ~0.3 ms
  per-GET cost, which is consistent with the GETs being issued one at a time. On real S3 the
  Delta would cost about 821 x the per-GET latency, independent of `blob_cap`. This is the
  first thing to measure on #229 hardware. Possible fixes for the kernel lead: batch or
  coalesce the comparison reads by base blob, compare against a page hash kept in the extent
  tree, or turn the filter off for remote stores.
- **`fetch_unit`.** Sequential read amplification is 1.00x at every unit. Blob reads fall
  from 256 to 16 as the unit grows. On MockS3, sequential wall time falls with them
  (78-143 ms at 64 KiB, 15-18 ms at 1 MiB); on LocalDirStore it is flat (4-10 ms). For
  random faults, a bigger unit means fewer blob reads (219 down to 78 for 256 faults over
  48 MiB) and a lower p50, because later faults land in units already fetched. It also
  means a higher p95, since each miss moves more bytes (MockS3 p95: 345-507 us at 64 KiB,
  772-1469 us at 1 MiB). Where the crossover sits depends on real S3 first-byte latency and
  bandwidth, which wait on #229.
- **Gap coalescing.** For 16 KiB and 32 KiB strides, `max_gap_bytes = 64 KiB` already cuts 256
  GETs to 5 or 9, at 4.9x or 8.7x the bytes. 256 KiB gives the same counts for those strides.
  For a 128 KiB stride, only 256 KiB coalesces (33 GETs, 28.9x the bytes). On MockS3,
  coalescing cuts preload time from 65-84 ms to 3.4-4.2 ms for the 16 KiB stride. The
  128 KiB / 256 KiB MockS3 cell spread (20-248 ms) is wider than any gap, so it decides
  nothing.
- **Pending (#229):** run the same command with `RVISOR_BENCH_NVME_DIR` on a real NVMe mount,
  `RVISOR_BENCH_WORKING_SET_MIB=256`, and the AWS variables set, 3 times in one session, and
  add those runs here as new columns from that host.

### Raw output (3 runs, commit `09f6019f`)

```text
##### run 1 04:23:25Z
=== rvisor-warden-snapshot S3 + NVMe Parameter Sweep (Open Decision #4) ===
Working set: 64 MiB (75% unique, 12.5% repeated 2 MiB blocks, 12.5% zero-folded; 5% delta dirty)
LocalDirStore: temp_dir
MockS3: embedded MockS3Server (127.0.0.1 ephemeral port, HTTP/1.1, prefix rvisor-bench/50044d010dbbc56e/)
AWS S3: empty, not run: RVISOR_S3_BUCKET unset

--- Suite 1a: blob_cap storage and dedupe (LocalDirStore; content-addressed, same on every backend) ---
blob_cap |    Logical |     Stored |  Dedupe | DataBlobs | UniqueBlobs | DeltaDirty | DeltaAmp
---------+------------+------------+---------+-----------+-------------+------------+---------
2 MiB    |   64.0 MiB |  50.00 MiB |   1.28x |        25 |          27 |   3.20 MiB |   1.001x
4 MiB    |   64.0 MiB |  52.00 MiB |   1.23x |        13 |          15 |   3.20 MiB |   1.000x
8 MiB    |   64.0 MiB |  56.00 MiB |   1.14x |         7 |           9 |   3.20 MiB |   1.000x
16 MiB   |   64.0 MiB |  56.00 MiB |   1.14x |         4 |           6 |   3.20 MiB |   1.000x

--- Suite 1b: blob_cap Full commit wall time (effective upload MiB/s of stored bytes) ---
blob_cap | LocalDirStore               | MockS3                      | AWS S3                     
---------+-----------------------------+-----------------------------+----------------------------
2 MiB    |   106.77 ms (  468.3 MiB/s) |   135.33 ms (  369.5 MiB/s) | —                          
4 MiB    |   100.99 ms (  514.9 MiB/s) |   144.86 ms (  359.0 MiB/s) | —                          
8 MiB    |    79.66 ms (  703.0 MiB/s) |   148.47 ms (  377.2 MiB/s) | —                          
16 MiB   |    78.32 ms (  715.1 MiB/s) |   161.69 ms (  346.3 MiB/s) | —                          

--- Suite 1c: blob_cap 5% dirty Delta commit wall time ---
blob_cap |    LocalDirStore |           MockS3 |           AWS S3
---------+------------------+------------------+-----------------
2 MiB    |          6.45 ms |        216.99 ms |                —
4 MiB    |          6.81 ms |        219.06 ms |                —
8 MiB    |          8.03 ms |        218.95 ms |                —
16 MiB   |          7.42 ms |        226.49 ms |                —

--- Suite 1d: S3 requests per commit (wire-level S3RequestCounter; no LocalDirStore column) ---
blob_cap | MockS3 Full                    | MockS3 Delta                   | AWS S3 Full                    | AWS S3 Delta                  
---------+--------------------------------+--------------------------------+--------------------------------+-------------------------------
2 MiB    | 30 (PUT 30 GET 0 HEAD 0)       | 825 (PUT 4 GET 821 HEAD 0)     | —                              | —                             
4 MiB    | 16 (PUT 16 GET 0 HEAD 0)       | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             
8 MiB    | 9 (PUT 9 GET 0 HEAD 0)         | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             
16 MiB   | 6 (PUT 6 GET 0 HEAD 0)         | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             

--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    |       256 |   1.00x |          5.39 ms |         78.35 ms |                —
256 KiB / 64p   |        64 |   1.00x |          3.83 ms |         27.90 ms |                —
512 KiB / 128p  |        32 |   1.00x |          3.65 ms |         18.81 ms |                —
1 MiB / 256p    |        16 |   1.00x |          3.91 ms |         14.81 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault (BlobReads from LocalDirStore) ---
fetch_unit      | BlobReads | LocalDirStore        | MockS3               | AWS S3              
----------------+-----------+----------------------+----------------------+---------------------
64 KiB / 16p    |       219 |     9.9 /    12.8 us |   286.0 /   345.2 us | —                   
256 KiB / 64p   |       149 |    23.8 /    41.6 us |   362.5 /   478.0 us | —                   
512 KiB / 128p  |       109 |     1.3 /    74.0 us |     2.7 /   558.5 us | —                   
1 MiB / 256p    |        78 |     1.2 /   153.0 us |     2.1 /   789.6 us | —                   

--- Suite 3: BlobProfile max_gap_bytes coalescing (256 strided 4 KiB pages; RangeGETs/Fetched from LocalDirStore) ---
StrideGap | max_gap  | RangeGETs |    Fetched |  S3 GETs |    LocalDirStore |           MockS3 |           AWS S3
----------+----------+-----------+------------+----------+------------------+------------------+-----------------
16 KiB    | 0        |       256 |   1.00 MiB |      257 |          1.05 ms |         65.54 ms |                —
16 KiB    | 64 KiB   |         5 |   4.92 MiB |        5 |          0.49 ms |          3.59 ms |                —
16 KiB    | 256 KiB  |         5 |   4.92 MiB |        5 |          0.28 ms |          3.38 ms |                —
32 KiB    | 0        |       256 |   1.00 MiB |      256 |          0.96 ms |         65.09 ms |                —
32 KiB    | 64 KiB   |         9 |   8.72 MiB |        9 |          0.65 ms |          6.53 ms |                —
32 KiB    | 256 KiB  |         9 |   8.72 MiB |        9 |          0.44 ms |          6.06 ms |                —
128 KiB   | 0        |       256 |   1.00 MiB |      256 |          1.02 ms |         64.85 ms |                —
128 KiB   | 64 KiB   |       256 |   1.00 MiB |      256 |          0.96 ms |         66.66 ms |                —
128 KiB   | 256 KiB  |        33 |  28.88 MiB |       33 |          2.61 ms |         20.37 ms |                —
EXIT=0
##### run 2 04:23:28Z
=== rvisor-warden-snapshot S3 + NVMe Parameter Sweep (Open Decision #4) ===
Working set: 64 MiB (75% unique, 12.5% repeated 2 MiB blocks, 12.5% zero-folded; 5% delta dirty)
LocalDirStore: temp_dir
MockS3: embedded MockS3Server (127.0.0.1 ephemeral port, HTTP/1.1, prefix rvisor-bench/51cab42e2fe0ad14/)
AWS S3: empty, not run: RVISOR_S3_BUCKET unset

--- Suite 1a: blob_cap storage and dedupe (LocalDirStore; content-addressed, same on every backend) ---
blob_cap |    Logical |     Stored |  Dedupe | DataBlobs | UniqueBlobs | DeltaDirty | DeltaAmp
---------+------------+------------+---------+-----------+-------------+------------+---------
2 MiB    |   64.0 MiB |  50.00 MiB |   1.28x |        25 |          27 |   3.20 MiB |   1.001x
4 MiB    |   64.0 MiB |  52.00 MiB |   1.23x |        13 |          15 |   3.20 MiB |   1.000x
8 MiB    |   64.0 MiB |  56.00 MiB |   1.14x |         7 |           9 |   3.20 MiB |   1.000x
16 MiB   |   64.0 MiB |  56.00 MiB |   1.14x |         4 |           6 |   3.20 MiB |   1.000x

--- Suite 1b: blob_cap Full commit wall time (effective upload MiB/s of stored bytes) ---
blob_cap | LocalDirStore               | MockS3                      | AWS S3                     
---------+-----------------------------+-----------------------------+----------------------------
2 MiB    |    95.83 ms (  521.8 MiB/s) |   142.20 ms (  351.6 MiB/s) | —                          
4 MiB    |    85.25 ms (  610.0 MiB/s) |   142.23 ms (  365.6 MiB/s) | —                          
8 MiB    |    68.26 ms (  820.4 MiB/s) |   155.02 ms (  361.3 MiB/s) | —                          
16 MiB   |    61.78 ms (  906.4 MiB/s) |   190.35 ms (  294.2 MiB/s) | —                          

--- Suite 1c: blob_cap 5% dirty Delta commit wall time ---
blob_cap |    LocalDirStore |           MockS3 |           AWS S3
---------+------------------+------------------+-----------------
2 MiB    |          8.28 ms |        217.75 ms |                —
4 MiB    |          8.74 ms |        220.05 ms |                —
8 MiB    |          8.60 ms |        262.50 ms |                —
16 MiB   |          8.81 ms |        324.22 ms |                —

--- Suite 1d: S3 requests per commit (wire-level S3RequestCounter; no LocalDirStore column) ---
blob_cap | MockS3 Full                    | MockS3 Delta                   | AWS S3 Full                    | AWS S3 Delta                  
---------+--------------------------------+--------------------------------+--------------------------------+-------------------------------
2 MiB    | 30 (PUT 30 GET 0 HEAD 0)       | 825 (PUT 4 GET 821 HEAD 0)     | —                              | —                             
4 MiB    | 16 (PUT 16 GET 0 HEAD 0)       | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             
8 MiB    | 9 (PUT 9 GET 0 HEAD 0)         | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             
16 MiB   | 6 (PUT 6 GET 0 HEAD 0)         | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             

--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    |       256 |   1.00x |          5.53 ms |        143.07 ms |                —
256 KiB / 64p   |        64 |   1.00x |          4.26 ms |         32.51 ms |                —
512 KiB / 128p  |        32 |   1.00x |          4.37 ms |         22.63 ms |                —
1 MiB / 256p    |        16 |   1.00x |          4.39 ms |         18.39 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault (BlobReads from LocalDirStore) ---
fetch_unit      | BlobReads | LocalDirStore        | MockS3               | AWS S3              
----------------+-----------+----------------------+----------------------+---------------------
64 KiB / 16p    |       219 |    12.5 /    15.1 us |   355.3 /   507.2 us | —                   
256 KiB / 64p   |       149 |    32.9 /    47.0 us |   399.0 /   539.3 us | —                   
512 KiB / 128p  |       109 |     1.8 /    88.7 us |     4.2 /   793.6 us | —                   
1 MiB / 256p    |        78 |     1.6 /   167.7 us |     3.8 /  1469.3 us | —                   

--- Suite 3: BlobProfile max_gap_bytes coalescing (256 strided 4 KiB pages; RangeGETs/Fetched from LocalDirStore) ---
StrideGap | max_gap  | RangeGETs |    Fetched |  S3 GETs |    LocalDirStore |           MockS3 |           AWS S3
----------+----------+-----------+------------+----------+------------------+------------------+-----------------
16 KiB    | 0        |       256 |   1.00 MiB |      257 |          1.08 ms |         84.06 ms |                —
16 KiB    | 64 KiB   |         5 |   4.92 MiB |        5 |          0.51 ms |          3.72 ms |                —
16 KiB    | 256 KiB  |         5 |   4.92 MiB |        5 |          0.29 ms |          3.51 ms |                —
32 KiB    | 0        |       256 |   1.00 MiB |      256 |          0.98 ms |         71.31 ms |                —
32 KiB    | 64 KiB   |         9 |   8.72 MiB |        9 |          0.61 ms |          6.37 ms |                —
32 KiB    | 256 KiB  |         9 |   8.72 MiB |        9 |          0.55 ms |          7.13 ms |                —
128 KiB   | 0        |       256 |   1.00 MiB |      256 |          1.05 ms |         71.72 ms |                —
128 KiB   | 64 KiB   |       256 |   1.00 MiB |      256 |          0.99 ms |         96.49 ms |                —
128 KiB   | 256 KiB  |        33 |  28.88 MiB |       33 |          2.78 ms |         38.94 ms |                —
EXIT=0
##### run 3 04:23:32Z
=== rvisor-warden-snapshot S3 + NVMe Parameter Sweep (Open Decision #4) ===
Working set: 64 MiB (75% unique, 12.5% repeated 2 MiB blocks, 12.5% zero-folded; 5% delta dirty)
LocalDirStore: temp_dir
MockS3: embedded MockS3Server (127.0.0.1 ephemeral port, HTTP/1.1, prefix rvisor-bench/87f139ff41b7adae/)
AWS S3: empty, not run: RVISOR_S3_BUCKET unset

--- Suite 1a: blob_cap storage and dedupe (LocalDirStore; content-addressed, same on every backend) ---
blob_cap |    Logical |     Stored |  Dedupe | DataBlobs | UniqueBlobs | DeltaDirty | DeltaAmp
---------+------------+------------+---------+-----------+-------------+------------+---------
2 MiB    |   64.0 MiB |  50.00 MiB |   1.28x |        25 |          27 |   3.20 MiB |   1.001x
4 MiB    |   64.0 MiB |  52.00 MiB |   1.23x |        13 |          15 |   3.20 MiB |   1.000x
8 MiB    |   64.0 MiB |  56.00 MiB |   1.14x |         7 |           9 |   3.20 MiB |   1.000x
16 MiB   |   64.0 MiB |  56.00 MiB |   1.14x |         4 |           6 |   3.20 MiB |   1.000x

--- Suite 1b: blob_cap Full commit wall time (effective upload MiB/s of stored bytes) ---
blob_cap | LocalDirStore               | MockS3                      | AWS S3                     
---------+-----------------------------+-----------------------------+----------------------------
2 MiB    |   133.12 ms (  375.6 MiB/s) |   209.86 ms (  238.3 MiB/s) | —                          
4 MiB    |   126.27 ms (  411.8 MiB/s) |   208.09 ms (  249.9 MiB/s) | —                          
8 MiB    |   101.65 ms (  550.9 MiB/s) |   148.68 ms (  376.7 MiB/s) | —                          
16 MiB   |   121.84 ms (  459.6 MiB/s) |   183.13 ms (  305.8 MiB/s) | —                          

--- Suite 1c: blob_cap 5% dirty Delta commit wall time ---
blob_cap |    LocalDirStore |           MockS3 |           AWS S3
---------+------------------+------------------+-----------------
2 MiB    |         13.62 ms |        348.48 ms |                —
4 MiB    |          9.14 ms |        249.55 ms |                —
8 MiB    |         15.20 ms |        231.16 ms |                —
16 MiB   |         14.56 ms |        233.49 ms |                —

--- Suite 1d: S3 requests per commit (wire-level S3RequestCounter; no LocalDirStore column) ---
blob_cap | MockS3 Full                    | MockS3 Delta                   | AWS S3 Full                    | AWS S3 Delta                  
---------+--------------------------------+--------------------------------+--------------------------------+-------------------------------
2 MiB    | 30 (PUT 30 GET 0 HEAD 0)       | 825 (PUT 4 GET 821 HEAD 0)     | —                              | —                             
4 MiB    | 16 (PUT 16 GET 0 HEAD 0)       | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             
8 MiB    | 9 (PUT 9 GET 0 HEAD 0)         | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             
16 MiB   | 6 (PUT 6 GET 0 HEAD 0)         | 824 (PUT 3 GET 821 HEAD 0)     | —                              | —                             

--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    |       256 |   1.00x |          9.97 ms |         82.89 ms |                —
256 KiB / 64p   |        64 |   1.00x |          6.99 ms |         32.61 ms |                —
512 KiB / 128p  |        32 |   1.00x |          4.87 ms |         21.35 ms |                —
1 MiB / 256p    |        16 |   1.00x |          7.93 ms |         16.83 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault (BlobReads from LocalDirStore) ---
fetch_unit      | BlobReads | LocalDirStore        | MockS3               | AWS S3              
----------------+-----------+----------------------+----------------------+---------------------
64 KiB / 16p    |       219 |    20.6 /    33.0 us |   331.5 /   440.9 us | —                   
256 KiB / 64p   |       149 |    47.5 /    75.4 us |   395.3 /   523.1 us | —                   
512 KiB / 128p  |       109 |     4.3 /   190.5 us |     3.1 /   648.4 us | —                   
1 MiB / 256p    |        78 |     1.9 /   248.9 us |     2.2 /   772.0 us | —                   

--- Suite 3: BlobProfile max_gap_bytes coalescing (256 strided 4 KiB pages; RangeGETs/Fetched from LocalDirStore) ---
StrideGap | max_gap  | RangeGETs |    Fetched |  S3 GETs |    LocalDirStore |           MockS3 |           AWS S3
----------+----------+-----------+------------+----------+------------------+------------------+-----------------
16 KiB    | 0        |       256 |   1.00 MiB |      257 |          1.61 ms |         77.11 ms |                —
16 KiB    | 64 KiB   |         5 |   4.92 MiB |        5 |          0.89 ms |          4.15 ms |                —
16 KiB    | 256 KiB  |         5 |   4.92 MiB |        5 |          0.66 ms |          3.63 ms |                —
32 KiB    | 0        |       256 |   1.00 MiB |      256 |          1.28 ms |         70.44 ms |                —
32 KiB    | 64 KiB   |         9 |   8.72 MiB |        9 |          1.04 ms |          6.36 ms |                —
32 KiB    | 256 KiB  |         9 |   8.72 MiB |        9 |          0.90 ms |          5.86 ms |                —
128 KiB   | 0        |       256 |   1.00 MiB |      256 |          1.25 ms |         67.44 ms |                —
128 KiB   | 64 KiB   |       256 |   1.00 MiB |      256 |          1.16 ms |         67.33 ms |                —
128 KiB   | 256 KiB  |        33 |  28.88 MiB |       33 |          4.41 ms |        247.63 ms |                —
EXIT=0
```
## Full durable checkpoint on a live Python sandbox

**Interim.** The two wardens are release builds of two commits, and the local stack, the image seeding and the swap of the warden binary between runs were done by hand with an uncommitted script. The driver and its summarizer are committed; a one-command run from a clean checkout is not. Under the root benchmark rules this comparison is a claim the change may merge on, not a settled decision.

Measured the source job cgroup on Linux 7.0.0-1014-aws, Ubuntu 24.04.5 LTS x86-64, 64 vCPUs on one Intel Xeon Platinum 8488C, 247 GiB RAM, ext4 local blob storage. Both wardens used Rust 1.100.0 in the release profile; the host Python was 3.12.3. RAM and the Python version were read from the host the day after the run, and other load on the host during the run was not recorded. A dedicated local control plane, worker and Python SDK client ran on the same host. The guest image was `python:3.12-slim@sha256:aa943ce411423c7582288f18707ff66eddcbaeb510502d747a72aeb34f30d159`, seeded in this stack as `ubuntu`. The guest allocated the specified bytes of random data and waited on stdin. Each row used a freshly created sandbox. Each round ran the base binary and then the changed binary, with 0, 32 and 96 MiB on each, for three rounds. All 18 source-termination and restore SHA-256 challenges passed.

What was run, on the worker host with the SDK environment of the local stack loaded:

```sh
# once at each commit (730803d6, then 32a942a8), keeping each binary
cargo build --release -p rvisor-warden
# the stack, started once
rvisor local up --mode real --worker real --shell
for round in 1 2 3; do
  for rev in 730803d6 32a942a8; do
    # by hand: point the stack's rvisor-warden at that commit's release binary
    PYTHONPATH=python/src python3 python/benchmarks/checkpoint_residency.py \
        --image ubuntu --cgroup-root "$WORKER_CGROUP_ROOT" --repeat 1 \
        --label "$rev-r$round" --samples "ab-$rev-samples.jsonl" >> "ab-$rev.jsonl"
  done
done
PYTHONPATH=python/src python3 python/benchmarks/checkpoint_residency.py \
    --summarize ab-730803d6.jsonl ab-32a942a8.jsonl
```

The benchmark reads the source cgroup's kernel `memory.peak` at checkpoint return (`peak_MiB`). In all 18 trials it exceeded the value observed before the call (`peak_before_MiB`). RSS high-water is `VmHWM` of the main warden at return. CPU is the source job cgroup's CPU time during the API call. Wall time includes the local SDK, control plane and worker. Post-checkpoint cgroup memory was sampled 250 ms after return. The guest controls allocation size with `os.urandom`; Python and kernel pages are additional.

Median of three runs per cell, with the range in brackets:

| Guest payload MiB | Warden | Ready MiB | Peak MiB | After 250 ms MiB | RSS HWM MiB | Checkpoint ms | Source CPU ms |
|---:|:---|---:|---:|---:|---:|---:|---:|
| 0 | `730803d6` | 23.7 [23.3..23.8] | 37.7 [37.2..38.0] | 30.0 [29.8..30.1] | 39.5 [39.4..39.6] | 38.3 [35.4..39.7] | 20.7 [20.4..20.8] |
| 0 | `32a942a8` | 23.8 [23.1..23.8] | 31.0 [30.8..31.4] | 30.0 [29.8..30.3] | 31.1 [31.0..31.2] | 31.5 [28.1..34.5] | 15.8 [15.6..18.0] |
| 32 | `730803d6` | 55.8 [55.8..55.8] | 168.5 [168.2..168.5] | 97.3 [97.0..97.3] | 138.5 [138.4..138.7] | 100.3 [91.6..102.8] | 84.3 [83.3..84.6] |
| 32 | `32a942a8` | 56.0 [55.4..56.3] | 106.3 [106.0..106.8] | 96.7 [96.4..97.3] | 72.6 [72.5..72.8] | 66.3 [66.1..81.6] | 49.6 [48.3..51.2] |
| 96 | `730803d6` | 120.3 [120.0..120.5] | 432.5 [432.2..432.7] | 291.0 [290.9..335.0] | 336.2 [335.0..336.3] | 264.1 [261.2..267.0] | 209.5 [209.2..210.4] |
| 96 | `32a942a8` | 120.5 [119.7..120.5] | 240.9 [240.9..241.7] | 230.0 [230.0..230.7] | 141.6 [141.6..141.9] | 169.5 [149.5..189.1] | 103.8 [103.3..111.1] |

At 96 MiB the bounded packer saves 191.6 MiB of source cgroup peak (44%) and 194.6 MiB of main-warden RSS high-water (58%). Median checkpoint latency falls from 264.1 to 169.5 ms, and source CPU falls from 209.5 to 103.8 ms. For peak, RSS high-water, wall time and CPU the three-run ranges of the two binaries do not overlap at any payload size. The previous commit first allocated a separate Vec for each live page and then copied the bytes into a list of all contiguous runs. The bounded packer indexes the frozen pages and flushes a single contiguous chunk at the configured cap, 8 MiB by default. Per-page sorting and lineage metadata still grow with the populated page count.

On all three optimized 96 MiB trials, 250 ms after the checkpoint returned, memory.stat accounted for 111.5 MiB of shared memory and 101.1 MiB of filesystem cache (`after_file_MiB - after_shmem_MiB`). The median anonymous usage was 10.0 MiB. The cgroup also charges kernel memory. Kernel accounting updates are asynchronous, so a sampled breakdown can lag memory.current. This experiment covers one quiescent source, durable full capture and a local filesystem. It does not measure dirtying during capture, delta mode, object storage, gVisor, Modal or arm64.

Decided, as an interim choice: full durable checkpoints use the bounded packer with the 8 MiB default cap. To settle it, the comparison needs a committed harness that starts the stack and runs both packers from one command.

Output of the `--summarize` command above over the 18 JSON lines the driver wrote. Values are rounded to 0.1; MiB uses 2²⁰ bytes.

```text
label guest_MiB verified ready_MiB peak_before_MiB peak_MiB after_MiB after_anon_MiB after_shmem_MiB after_file_MiB warden_HWM_MiB wall_ms cpu_ms
730803d6-r1 0 True 23.7 23.7 37.7 30.0 5.8 15.5 20.6 39.4 39.7 20.4
730803d6-r1 32 True 55.8 55.8 168.5 97.3 7.5 47.5 84.6 138.5 91.6 83.3
730803d6-r1 96 True 120.5 120.5 432.7 335.0 117.3 111.5 212.6 335.0 267.0 209.2
730803d6-r2 0 True 23.3 23.3 37.2 29.8 5.8 15.5 20.6 39.5 38.3 20.8
730803d6-r2 32 True 55.8 55.8 168.2 97.0 7.5 47.5 84.6 138.4 100.3 84.6
730803d6-r2 96 True 120.3 120.3 432.5 291.0 71.0 111.5 212.6 336.3 264.1 209.5
730803d6-r3 0 True 23.8 23.8 38.0 30.1 5.6 15.5 20.6 39.6 35.4 20.7
730803d6-r3 32 True 55.8 55.8 168.5 97.3 7.5 47.5 84.6 138.7 102.8 84.3
730803d6-r3 96 True 120.0 120.0 432.2 290.9 71.0 111.5 212.6 336.2 261.2 210.4
32a942a8-r1 0 True 23.8 23.8 31.4 30.3 5.2 15.5 20.6 31.2 34.5 15.8
32a942a8-r1 32 True 55.4 55.4 106.0 96.4 8.1 47.5 84.6 72.6 81.6 49.6
32a942a8-r1 96 True 120.5 120.8 241.7 230.7 12.7 111.5 212.6 141.9 169.5 103.3
32a942a8-r2 0 True 23.8 23.8 31.0 29.8 5.2 15.5 20.6 31.1 31.5 15.6
32a942a8-r2 32 True 56.3 56.3 106.8 97.3 6.7 47.5 84.6 72.5 66.3 48.3
32a942a8-r2 96 True 120.5 120.5 240.9 230.0 10.0 111.5 212.6 141.6 149.5 103.8
32a942a8-r3 0 True 23.1 23.5 30.8 30.0 6.3 15.6 19.0 31.0 28.1 18.0
32a942a8-r3 32 True 56.0 56.0 106.3 96.7 6.8 47.5 84.6 72.8 66.1 51.2
32a942a8-r3 96 True 119.7 120.0 240.9 230.0 10.0 111.5 212.6 141.6 189.1 111.1

group guest_MiB runs ready_MiB:median[min..max] peak_before_MiB:median[min..max] peak_MiB:median[min..max] after_MiB:median[min..max] after_anon_MiB:median[min..max] after_shmem_MiB:median[min..max] after_file_MiB:median[min..max] warden_HWM_MiB:median[min..max] wall_ms:median[min..max] cpu_ms:median[min..max]
32a942a8 0 3 23.8[23.1..23.8] 23.8[23.5..23.8] 31.0[30.8..31.4] 30.0[29.8..30.3] 5.2[5.2..6.3] 15.5[15.5..15.6] 20.6[19.0..20.6] 31.1[31.0..31.2] 31.5[28.1..34.5] 15.8[15.6..18.0]
730803d6 0 3 23.7[23.3..23.8] 23.7[23.3..23.8] 37.7[37.2..38.0] 30.0[29.8..30.1] 5.8[5.6..5.8] 15.5[15.5..15.5] 20.6[20.6..20.6] 39.5[39.4..39.6] 38.3[35.4..39.7] 20.7[20.4..20.8]
32a942a8 32 3 56.0[55.4..56.3] 56.0[55.4..56.3] 106.3[106.0..106.8] 96.7[96.4..97.3] 6.8[6.7..8.1] 47.5[47.5..47.5] 84.6[84.6..84.6] 72.6[72.5..72.8] 66.3[66.1..81.6] 49.6[48.3..51.2]
730803d6 32 3 55.8[55.8..55.8] 55.8[55.8..55.8] 168.5[168.2..168.5] 97.3[97.0..97.3] 7.5[7.5..7.5] 47.5[47.5..47.5] 84.6[84.6..84.6] 138.5[138.4..138.7] 100.3[91.6..102.8] 84.3[83.3..84.6]
32a942a8 96 3 120.5[119.7..120.5] 120.5[120.0..120.8] 240.9[240.9..241.7] 230.0[230.0..230.7] 10.0[10.0..12.7] 111.5[111.5..111.5] 212.6[212.6..212.6] 141.6[141.6..141.9] 169.5[149.5..189.1] 103.8[103.3..111.1]
730803d6 96 3 120.3[120.0..120.5] 120.3[120.0..120.5] 432.5[432.2..432.7] 291.0[290.9..335.0] 71.0[71.0..117.3] 111.5[111.5..111.5] 212.6[212.6..212.6] 336.2[335.0..336.3] 264.1[261.2..267.0] 209.5[209.2..210.4]
```

## Shared anonymous memory across a restore (#1726), same session

PR #1726 changed the restore of shared anonymous memory (`MAP_SHARED | MAP_ANONYMOUS`) from a lazy file-backed mapping to an eager read into shared anonymous extents, merged as an interim choice. Three costs were named for that change: reading the stored pages moves from first touch to `restore_snapshot`; pages that were not resident at capture become resident on restore; and the first delta snapshot after a restore treats the object as a never-restored one. This section compares `snapshot_delta_bench` Section 6 before and after #1726 in the same session on one host to measure those three costs.

### Commits, command, toolchain, and machine

- **After:** commit `ff57eff2` (branch `gpu/shared-anon-restore-bench`: `main` with #1726, plus the follow-up and the Section 6 benchmark).
- **Before:** commit `1d5c9dfa` (branch `gpu/shared-anon-restore-bench-before-3`: `main` at `9d59fb49`, plus only `crates/rvisor-warden-snapshot/benches/snapshot_delta_bench.rs` from `ff57eff2`). `9d59fb49` is not the parent of #1726's merge (`b6f4c5f9`, parent `de921afe`) but 29 commits before that parent. Within the crates this benchmark links (`rvisor-warden-snapshot`, `rvisor-kernel-mm`, `-frames`, `-task`, `-table`, `-core`, `-arch`, `-abi`, `rvisor-blob`, `rvisor-protocol`) and the root `Cargo.toml`, those 29 commits change only `rvisor-blob`'s cold-boot spec encoding (#1447), which the benchmark does not use: `git diff --stat 9d59fb49 de921afe -- <those paths>`.
- **What differs between the two sides, in those crates:** #1726 itself (`crates/rvisor-warden-snapshot/src/restore.rs`), the `rvisor-blob` change above, and on the after side the follow-up's refusal of a shared anonymous object that no mapping references (seven lines in `restore.rs`). The benchmark file is the same on both sides.
- **Command (in each checkout):**
  `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench -- shared-anon`
  Each checkout built its bench binary once beforehand (`bench` profile, `optimized`), then the two binaries ran back to back for three rounds alternating before, after (`2026-12-02T02:36:27Z` to `2026-12-02T02:45:46Z`). All six runs exited `0`.
- **Toolchain and build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`optimized`).
- **Lock file:** Both checkouts built with a `Cargo.lock` rewritten by `cargo` rather than the committed one because `main`'s `Cargo.lock` is stale (issue #1774).
- **Machine:** AMD EPYC 7R13 Processor (1 socket, 16 cores / 32 threads, `x86_64`, KVM full virtualization), 248 GiB RAM (`260437784 kB` `MemTotal`, no swap), Ubuntu 24.04.5 LTS, `Linux 7.0.0-1017-aws x86_64`, temporary directory (`/tmp`) on `ext4`. Shared host under load during all six runs.

### Load (`uptime`) per run

| Run | Timestamp (UTC) | `uptime` | Exit |
|---|---|---|---|
| Before run 1 | `2026-12-02T02:36:27Z` | `02:36:27 up 6 days,  4:21,  7 users,  load average: 7.55, 14.65, 14.44` | `0` |
| After run 1 | `2026-12-02T02:37:49Z` | `02:37:49 up 6 days,  4:22,  7 users,  load average: 6.09, 12.58, 13.74` | `0` |
| Before run 2 | `2026-12-02T02:40:27Z` | `02:40:27 up 6 days,  4:25,  7 users,  load average: 6.22, 9.90, 12.53` | `0` |
| After run 2 | `2026-12-02T02:41:50Z` | `02:41:50 up 6 days,  4:26,  7 users,  load average: 6.12, 8.95, 11.98` | `0` |
| Before run 3 | `2026-12-02T02:44:23Z` | `02:44:23 up 6 days,  4:28,  7 users,  load average: 5.11, 7.34, 10.89` | `0` |
| After run 3 | `2026-12-02T02:45:46Z` | `02:45:46 up 6 days,  4:30,  7 users,  load average: 4.50, 6.67, 10.37` | `0` |

### Rows, columns, and harness notes

Each invocation runs Section 6 (`Shared anonymous memory across a restore`) and Section 6b (`Delta after restore`) against a `LocalDirStore` in a fresh temporary directory wrapped in `CountingBlobStore`, with `5` trials per cell (`SHARED_ANON_TRIALS = 5`, reporting the median and `[min..max]` across the 5 trials), cold restore (`RestoreOptions::resume(1)` without a `BlobProfile` preload), and `filter_false_dirty = true` on deltas. Mapping sizes are `16 MiB` (`4096` pages), `256 MiB` (`65536` pages), and `1024 MiB` (`262144` pages). In `dense` cases every 4 KiB page holds patterned non-zero bytes; in `sparse` cases 1 page in 100 (`41` pages at `16 MiB`, `656` at `256 MiB`, `2622` at `1024 MiB`) holds patterned non-zero bytes and the remaining pages are zero.

- **`shared-anon` (fork-shaped):** maps `MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED`, pre-allocates one shared-anonymous extent covering the whole mapping (`ExtentPool::alloc_extent(total_pages)` attached via `map_shared_anon_slice`), and writes the chosen pages. This matches a shared anonymous mapping after `fork`, where materialising the shared object covers every untouched gap in one extent.
- **`shared-anon (unforked)` (`16 MiB` and `256 MiB`, sparse only):** maps `MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED` under `MmConfig::default()` (`fault_around_pages = 16`) without pre-allocating an extent, then writes 1 page in 100 via `copy_out`. That creates shared-anonymous objects only for the resident 16-page aligned fault-around ranges, leaving untouched gaps as plain unbacked demand-zero VMAs (`file_object_id: None`).
- **`private-anon` (control):** maps `MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED` (with `fault_around_pages = 1` for sparse) and writes the same pages; #1726 was not meant to change private anonymous restore or delta capture.
- **`shared-anon (live)` (never-restored reference, Section 6b only):** builds a fresh fork-shaped `shared-anon` sandbox and captures a fresh `Full` snapshot on each trial, resets the blob byte counters, and times the first `Delta` snapshot with nothing written in between.
- **`alloc_extent (cal)` (harness calibration row, Section 6 only):** creates a fresh `ExtentPool` per trial, times `ExtentPool::alloc_extent(total_pages)` alone, stops the timer before `release_range`, and reports `total_pages` in `ResFrames`.

Section 6 columns:

- **`Restore [ms]`:** wall time of `restore_snapshot` into a fresh sandbox per trial (or `ExtentPool::alloc_extent` alone for `alloc_extent (cal)`).
- **`RestReadB`:** bytes read from `CountingBlobStore` during `restore_snapshot` (`-` for `alloc_extent (cal)`).
- **`ResFrames`:** resident frames in the restored address space immediately after `restore_snapshot` (`address_space.resident_page_count()`, or `total_pages` for `alloc_extent (cal)`).
- **`Touch [ms]`:** wall time of reading one byte from each originally written page via `copy_in` after restore (`-` for `alloc_extent (cal)`).
- **`Restore+Touch [ms]`:** per-trial sum of `Restore` and `Touch` before taking the median (`-` for `alloc_extent (cal)`).

Section 6b columns:

- **`Workload`:** `nothing written` takes a first delta immediately after a fresh restore (or after a fresh full snapshot for `(live)`); `1% rewritten` rewrites 1 in 100 of the pages that were originally written (`41` pages at `16 MiB dense`, `656` at `256 MiB dense`, `2622` at `1024 MiB dense`; for sparse cases, 1 in 100 of the written pages, not of the mapping: `1` page at `16 MiB`, `7` at `256 MiB`, `27` at `1024 MiB`) on a fresh restore before starting the timed delta capture.
- **`STW Pause [ms]`:** wall time of `capture_delta_phase1` (stop-the-world pause).
- **`Commit [ms]`:** wall time of `commit_capture` (background diff, blob writes, and manifest write).
- **`ReadB` / `WriteB`:** bytes read from and written to `CountingBlobStore` during the timed delta (`capture_delta_phase1` plus `commit_capture`).

Notes checked against the code:

- **Harness allocation and calibration:** In `BenchHost::alloc_region`, every extent allocates both `pages` (`Vec<AtomicPage>`) and `baseline` (`vec![[0u8; PAGE_SIZE]; count]`) — twice the extent size — and eagerly zeroes every 4 KiB page of both buffers. The product's Linux host backend allocates demand-zero memory instead, so eager-restore wall times on this harness include eager allocation and zeroing that the product does not pay in the same way. `alloc_extent (cal)` is a reference for that harness cost and must not be subtracted from `Restore [ms]`. In this run, `alloc_extent (cal)` varies across runs by `12.028 ms` on the after side at `16 MiB` (`13.476 / 1.448 / 1.985 ms`; six-run range `1.448..15.396 ms`, wider than the `8.666 ms` `16 MiB sparse shared-anon` restore gap; cause not established) and by `110.951 ms` on the after side at `1024 MiB` (`1090.154 / 1011.096 / 979.203 ms`, wider than the `62.900 ms` middle-value difference between `1024 MiB sparse shared-anon` restore at `1073.996 ms` and `1024 MiB alloc_extent (cal)` at `1011.096 ms`). Because the calibration row varies by more than the differences it would be used to explain, nothing is drawn from it as a net-cost estimate.
- **Workloads:** Both `nothing written` and `1% rewritten` run as the first delta on a fresh restore per trial, and `(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial; sparse `1% rewritten` rewrites 1 in 100 of the written pages rather than of the full mapping.
- **Dirty bits on restored extents:** In `restore_shared_anon_extent`, populating a shared-anonymous extent via `ExtentPool::copy_to_guest` leaves every restored non-zero page marked software-dirty in `ExtentPool`, and `drain_dirty_with_platform` drains those bits during STW on the first post-restore delta, whereas a `(live)` sandbox's prior full snapshot already drained them. That is the code's behaviour; at `16 MiB` in this run, restored STW is slower than `(live)` even for the sparse object (which has `41` restored non-zero pages, and has higher STW than `16 MiB dense` restored), and the cause of that is not established.

### Deterministic columns

Every deterministic column below — unforked manifest counts, `RestReadB`, `ResFrames`, `ReadB`, and `WriteB` — was identical across all three runs on each side; the unforked manifests and Section 6b `WriteB` were also identical across all six runs.

#### Unforked manifest geometry (identical across all 6 runs)

| Case | Shared-anon objects | Total object bytes | Resident pages | Share of mapping | VMAs |
|---|---:|---:|---:|---:|---|
| `16 MiB sparse shared-anon (unforked)` | 41 | 2686976 | 656 | 16.0% | 82 (41 backed, 41 demand-zero gaps) |
| `256 MiB sparse shared-anon (unforked)` | 656 | 42991616 | 10496 | 16.0% | 1312 (656 backed, 656 demand-zero gaps) |

#### Section 6 deterministic columns (identical across all 3 runs per side)

| Case | Before `RestReadB` | After `RestReadB` | Before `ResFrames` | After `ResFrames` |
|---|---:|---:|---:|---:|
| `16 MiB dense shared-anon` | 262 | 16777638 | 0 | 4096 |
| `16 MiB dense private-anon` | 246 | 246 | 0 | 0 |
| `16 MiB sparse shared-anon` | 262 | 172119 | 0 | 4096 |
| `16 MiB sparse private-anon` | 246 | 246 | 0 | 0 |
| `16 MiB sparse shared-anon (unforked)` | 4061 | 176668 | 0 | 656 |
| `16 MiB alloc_extent (cal)` | - | - | 4096 | 4096 |
| `256 MiB dense shared-anon` | 262 | 268437858 | 0 | 65536 |
| `256 MiB dense private-anon` | 246 | 246 | 0 | 0 |
| `256 MiB sparse shared-anon` | 262 | 2748663 | 0 | 65536 |
| `256 MiB sparse private-anon` | 246 | 246 | 0 | 0 |
| `256 MiB sparse shared-anon (unforked)` | 61871 | 2823220 | 0 | 10496 |
| `256 MiB alloc_extent (cal)` | - | - | 65536 | 65536 |
| `1024 MiB dense shared-anon` | 262 | 1073750724 | 0 | 262144 |
| `1024 MiB dense private-anon` | 246 | 246 | 0 | 0 |
| `1024 MiB sparse shared-anon` | 262 | 10985408 | 0 | 262144 |
| `1024 MiB sparse private-anon` | 246 | 246 | 0 | 0 |
| `1024 MiB alloc_extent (cal)` | - | - | 262144 | 262144 |

#### Section 6b deterministic columns (identical across all 3 runs per side)

| Case | Workload | Before `ReadB` | After `ReadB` | Before `WriteB` | After `WriteB` |
|---|---|---:|---:|---:|---:|
| `16 MiB dense shared-anon` | `nothing written` | 0 | 16777216 | 262 | 262 |
| `16 MiB dense shared-anon` | `1% rewritten` | 10682822 | 16777510 | 171259 | 171259 |
| `16 MiB dense private-anon` | `nothing written` | 0 | 0 | 246 | 246 |
| `16 MiB dense private-anon` | `1% rewritten` | 168390 | 168390 | 171243 | 171243 |
| `16 MiB dense shared-anon (live)` | `nothing written` | 16777216 | 16777216 | 262 | 262 |
| `16 MiB sparse shared-anon` | `nothing written` | 0 | 167936 | 262 | 262 |
| `16 MiB sparse shared-anon` | `1% rewritten` | 10378 | 171144 | 7432 | 7432 |
| `16 MiB sparse private-anon` | `nothing written` | 0 | 0 | 246 | 246 |
| `16 MiB sparse private-anon` | `1% rewritten` | 12298 | 12298 | 7076 | 7076 |
| `16 MiB sparse shared-anon (live)` | `nothing written` | 167936 | 167936 | 262 | 262 |
| `16 MiB sparse shared-anon (unforked)` | `nothing written` | 0 | 167936 | 4061 | 4061 |
| `16 MiB sparse shared-anon (unforked)` | `1% rewritten` | 9640 | 170775 | 10862 | 10862 |
| `256 MiB dense shared-anon` | `nothing written` | 0 | 268435456 | 262 | 262 |
| `256 MiB dense shared-anon` | `1% rewritten` | 169645357 | 268438737 | 2735662 | 2735662 |
| `256 MiB dense private-anon` | `nothing written` | 0 | 0 | 246 | 246 |
| `256 MiB dense private-anon` | `1% rewritten` | 2692397 | 2692397 | 2735646 | 2735646 |
| `256 MiB dense shared-anon (live)` | `nothing written` | 268435456 | 268435456 | 262 | 262 |
| `256 MiB sparse shared-anon` | `nothing written` | 0 | 2686976 | 262 | 262 |
| `256 MiB sparse shared-anon` | `1% rewritten` | 73255 | 2709838 | 50655 | 50655 |
| `256 MiB sparse private-anon` | `nothing written` | 0 | 0 | 246 | 246 |
| `256 MiB sparse private-anon` | `1% rewritten` | 90033 | 90033 | 59293 | 59293 |
| `256 MiB sparse shared-anon (live)` | `nothing written` | 2686976 | 2686976 | 262 | 262 |
| `256 MiB sparse shared-anon (unforked)` | `nothing written` | 0 | 2686976 | 61871 | 61871 |
| `256 MiB sparse shared-anon (unforked)` | `1% rewritten` | 69607 | 2708226 | 110228 | 110228 |
| `1024 MiB dense shared-anon` | `nothing written` | 0 | 1073741824 | 262 | 262 |
| `1024 MiB dense shared-anon` | `1% rewritten` | 677381122 | 1073750596 | 10933715 | 10933715 |
| `1024 MiB dense private-anon` | `nothing written` | 0 | 0 | 246 | 246 |
| `1024 MiB dense private-anon` | `1% rewritten` | 10757122 | 10757122 | 10933699 | 10933699 |
| `1024 MiB dense shared-anon (live)` | `nothing written` | 1073741824 | 1073741824 | 262 | 262 |
| `1024 MiB sparse shared-anon` | `nothing written` | 0 | 10739712 | 262 | 262 |
| `1024 MiB sparse shared-anon` | `1% rewritten` | 278194 | 10823580 | 194588 | 194588 |
| `1024 MiB sparse private-anon` | `nothing written` | 0 | 0 | 246 | 246 |
| `1024 MiB sparse private-anon` | `1% rewritten` | 346539 | 346539 | 227711 | 227711 |
| `1024 MiB sparse shared-anon (live)` | `nothing written` | 10739712 | 10739712 | 262 | 262 |

### Section 6 timings by size

Each cell lists the per-run medians printed by the bench in run order (`1 / 2 / 3`). `Gap` is the absolute difference between the two sides' middle values; `Wider spread` is the larger of the two sides' `max - min` across the three runs.

#### 16 MiB (Section 6: restore and touch)

| Case | Metric | Before runs 1 / 2 / 3 [ms] | After runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---:|---:|
| `16 MiB dense shared-anon` | Restore | 0.053 / 0.055 / 0.063 | 21.086 / 21.130 / 22.102 | 21.075 | 1.016 |
| `16 MiB dense shared-anon` | Touch | 4.445 / 4.707 / 4.867 | 0.369 / 0.364 / 0.375 | 4.338 | 0.422 |
| `16 MiB dense shared-anon` | Restore+Touch | 4.496 / 4.764 / 4.930 | 21.460 / 21.494 / 22.478 | 16.730 | 1.018 |
| `16 MiB dense private-anon` | Restore | 0.055 / 0.061 / 0.054 | 0.052 / 0.051 / 0.054 | 0.003 | 0.007 |
| `16 MiB dense private-anon` | Touch | 4.703 / 4.821 / 4.592 | 4.360 / 4.052 / 4.212 | 0.491 | 0.308 |
| `16 MiB dense private-anon` | Restore+Touch | 4.758 / 4.875 / 4.647 | 4.412 / 4.102 / 4.269 | 0.489 | 0.310 |
| `16 MiB sparse shared-anon` | Restore | 0.045 / 0.047 / 0.048 | 15.120 / 8.403 / 8.713 | 8.666 | 6.717 |
| `16 MiB sparse shared-anon` | Touch | 0.187 / 0.212 / 0.213 | 0.005 / 0.004 / 0.004 | 0.208 | 0.026 |
| `16 MiB sparse shared-anon` | Restore+Touch | 0.232 / 0.261 / 0.261 | 15.125 / 8.407 / 8.717 | 8.456 | 6.718 |
| `16 MiB sparse private-anon` | Restore | 0.041 / 0.044 / 0.044 | 0.043 / 0.043 / 0.047 | 0.001 | 0.004 |
| `16 MiB sparse private-anon` | Touch | 0.177 / 0.198 / 0.174 | 0.163 / 0.164 / 0.172 | 0.013 | 0.024 |
| `16 MiB sparse private-anon` | Restore+Touch | 0.218 / 0.248 / 0.217 | 0.206 / 0.208 / 0.222 | 0.010 | 0.031 |
| `16 MiB sparse shared-anon (unforked)` | Restore | 0.102 / 0.108 / 0.112 | 0.367 / 0.382 / 0.393 | 0.274 | 0.026 |
| `16 MiB sparse shared-anon (unforked)` | Touch | 0.197 / 0.209 / 0.228 | 0.006 / 0.006 / 0.006 | 0.203 | 0.031 |
| `16 MiB sparse shared-anon (unforked)` | Restore+Touch | 0.307 / 0.329 / 0.351 | 0.373 / 0.387 / 0.399 | 0.058 | 0.044 |
| `16 MiB alloc_extent (cal)` | Restore | 14.739 / 15.396 / 14.822 | 13.476 / 1.448 / 1.985 | 12.837 | 12.028 |

#### 256 MiB (Section 6: restore and touch)

| Case | Metric | Before runs 1 / 2 / 3 [ms] | After runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---:|---:|
| `256 MiB dense shared-anon` | Restore | 0.092 / 0.093 / 0.095 | 301.615 / 295.534 / 297.194 | 297.101 | 6.081 |
| `256 MiB dense shared-anon` | Touch | 181.519 / 204.425 / 225.735 | 5.789 / 5.862 / 5.847 | 198.578 | 44.216 |
| `256 MiB dense shared-anon` | Restore+Touch | 181.611 / 204.518 / 225.830 | 307.386 / 301.375 / 303.177 | 98.659 | 44.219 |
| `256 MiB dense private-anon` | Restore | 0.085 / 0.084 / 0.085 | 0.090 / 0.082 / 0.087 | 0.002 | 0.008 |
| `256 MiB dense private-anon` | Touch | 160.844 / 165.114 / 166.231 | 85.040 / 85.591 / 84.045 | 80.074 | 5.387 |
| `256 MiB dense private-anon` | Restore+Touch | 160.929 / 165.195 / 166.331 | 85.143 / 85.668 / 84.130 | 80.052 | 5.402 |
| `256 MiB sparse shared-anon` | Restore | 0.043 / 0.053 / 0.053 | 268.693 / 261.794 / 267.586 | 267.533 | 6.899 |
| `256 MiB sparse shared-anon` | Touch | 6.544 / 7.221 / 7.359 | 0.062 / 0.060 / 0.062 | 7.159 | 0.815 |
| `256 MiB sparse shared-anon` | Restore+Touch | 6.587 / 7.275 / 7.411 | 268.756 / 261.854 / 267.648 | 260.373 | 6.902 |
| `256 MiB sparse private-anon` | Restore | 0.046 / 0.046 / 0.054 | 0.050 / 0.044 / 0.051 | 0.004 | 0.008 |
| `256 MiB sparse private-anon` | Touch | 6.280 / 6.674 / 6.921 | 6.934 / 6.475 / 6.963 | 0.260 | 0.641 |
| `256 MiB sparse private-anon` | Restore+Touch | 6.326 / 6.720 / 6.975 | 6.985 / 6.520 / 7.014 | 0.265 | 0.649 |
| `256 MiB sparse shared-anon (unforked)` | Restore | 0.899 / 0.911 / 0.917 | 14.467 / 13.561 / 14.343 | 13.432 | 0.906 |
| `256 MiB sparse shared-anon (unforked)` | Touch | 6.719 / 7.132 / 7.090 | 0.190 / 0.174 / 0.196 | 6.900 | 0.413 |
| `256 MiB sparse shared-anon (unforked)` | Restore+Touch | 7.622 / 8.043 / 8.017 | 14.659 / 13.736 / 14.538 | 6.521 | 0.923 |
| `256 MiB alloc_extent (cal)` | Restore | 237.463 / 246.426 / 239.829 | 246.296 / 243.163 / 245.859 | 6.030 | 8.963 |

#### 1024 MiB (Section 6: restore and touch)

| Case | Metric | Before runs 1 / 2 / 3 [ms] | After runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---:|---:|
| `1024 MiB dense shared-anon` | Restore | 0.100 / 0.114 / 0.099 | 1253.125 / 1201.126 / 1198.408 | 1201.026 | 54.717 |
| `1024 MiB dense shared-anon` | Touch | 449.671 / 479.182 / 452.570 | 23.769 / 23.415 / 23.606 | 428.964 | 29.511 |
| `1024 MiB dense shared-anon` | Restore+Touch | 449.759 / 479.308 / 452.669 | 1277.076 / 1224.696 / 1222.131 | 772.027 | 54.945 |
| `1024 MiB dense private-anon` | Restore | 0.096 / 0.088 / 0.089 | 0.103 / 0.088 / 0.086 | 0.001 | 0.017 |
| `1024 MiB dense private-anon` | Touch | 448.264 / 458.220 / 450.522 | 464.100 / 438.014 / 334.696 | 12.508 | 129.404 |
| `1024 MiB dense private-anon` | Restore+Touch | 448.357 / 458.308 / 450.607 | 464.192 / 438.102 / 334.783 | 12.505 | 129.409 |
| `1024 MiB sparse shared-anon` | Restore | 0.054 / 0.050 / 0.058 | 1091.656 / 1073.996 / 1049.273 | 1073.942 | 42.383 |
| `1024 MiB sparse shared-anon` | Touch | 28.320 / 28.130 / 29.616 | 0.242 / 0.241 / 0.255 | 28.078 | 1.486 |
| `1024 MiB sparse shared-anon` | Restore+Touch | 28.369 / 28.179 / 29.674 | 1091.911 / 1074.250 / 1049.516 | 1045.881 | 42.395 |
| `1024 MiB sparse private-anon` | Restore | 0.047 / 0.050 / 0.057 | 0.056 / 0.049 / 0.054 | 0.004 | 0.010 |
| `1024 MiB sparse private-anon` | Touch | 26.768 / 26.465 / 29.041 | 29.405 / 27.802 / 29.356 | 2.588 | 2.576 |
| `1024 MiB sparse private-anon` | Restore+Touch | 26.815 / 26.512 / 29.104 | 29.457 / 27.851 / 29.409 | 2.594 | 2.592 |
| `1024 MiB alloc_extent (cal)` | Restore | 1003.381 / 986.627 / 1016.949 | 1090.154 / 1011.096 / 979.203 | 7.715 | 110.951 |

### Section 6b timings by size

#### 16 MiB (Section 6b: first delta after restore)

| Case | Workload | Metric | Before runs 1 / 2 / 3 [ms] | After runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---|---:|---:|
| `16 MiB dense shared-anon` | `nothing written` | STW Pause | 0.009 / 0.010 / 0.011 | 5.430 / 5.441 / 5.587 | 5.431 | 0.157 |
| `16 MiB dense shared-anon` | `nothing written` | Commit | 0.120 / 0.123 / 0.121 | 8.094 / 8.053 / 8.334 | 7.973 | 0.281 |
| `16 MiB dense shared-anon` | `1% rewritten` | STW Pause | 0.140 / 0.142 / 0.140 | 5.159 / 5.160 / 5.309 | 5.020 | 0.150 |
| `16 MiB dense shared-anon` | `1% rewritten` | Commit | 6.731 / 6.864 / 6.923 | 8.712 / 8.612 / 9.043 | 1.848 | 0.431 |
| `16 MiB dense private-anon` | `nothing written` | STW Pause | 0.007 / 0.009 / 0.007 | 0.007 / 0.006 / 0.007 | 0.000 | 0.002 |
| `16 MiB dense private-anon` | `nothing written` | Commit | 0.113 / 0.132 / 0.117 | 0.112 / 0.114 / 0.114 | 0.003 | 0.019 |
| `16 MiB dense private-anon` | `1% rewritten` | STW Pause | 0.146 / 0.150 / 0.143 | 0.149 / 0.145 / 0.148 | 0.002 | 0.007 |
| `16 MiB dense private-anon` | `1% rewritten` | Commit | 0.762 / 0.782 / 0.773 | 0.743 / 0.737 / 0.751 | 0.030 | 0.020 |
| `16 MiB dense shared-anon (live)` | `nothing written` | STW Pause | 2.515 / 2.493 / 2.690 | 2.501 / 2.446 / 2.508 | 0.014 | 0.197 |
| `16 MiB dense shared-anon (live)` | `nothing written` | Commit | 8.266 / 8.246 / 8.398 | 8.200 / 8.122 / 8.131 | 0.135 | 0.152 |
| `16 MiB sparse shared-anon` | `nothing written` | STW Pause | 0.006 / 0.006 / 0.006 | 8.841 / 8.520 / 8.719 | 8.713 | 0.321 |
| `16 MiB sparse shared-anon` | `nothing written` | Commit | 0.079 / 0.089 / 0.088 | 2.091 / 2.179 / 2.115 | 2.027 | 0.088 |
| `16 MiB sparse shared-anon` | `1% rewritten` | STW Pause | 0.007 / 0.007 / 0.007 | 8.712 / 8.414 / 8.742 | 8.705 | 0.328 |
| `16 MiB sparse shared-anon` | `1% rewritten` | Commit | 0.366 / 0.398 / 0.355 | 2.292 / 2.351 / 2.373 | 1.985 | 0.081 |
| `16 MiB sparse private-anon` | `nothing written` | STW Pause | 0.005 / 0.005 / 0.005 | 0.005 / 0.005 / 0.005 | 0.000 | 0.000 |
| `16 MiB sparse private-anon` | `nothing written` | Commit | 0.085 / 0.086 / 0.081 | 0.073 / 0.086 / 0.086 | 0.001 | 0.013 |
| `16 MiB sparse private-anon` | `1% rewritten` | STW Pause | 0.005 / 0.006 / 0.006 | 0.005 / 0.005 / 0.005 | 0.001 | 0.001 |
| `16 MiB sparse private-anon` | `1% rewritten` | Commit | 0.276 / 0.288 / 0.295 | 0.292 / 0.292 / 0.318 | 0.004 | 0.026 |
| `16 MiB sparse shared-anon (live)` | `nothing written` | STW Pause | 1.793 / 2.225 / 2.150 | 1.835 / 2.112 / 2.217 | 0.038 | 0.432 |
| `16 MiB sparse shared-anon (live)` | `nothing written` | Commit | 2.326 / 2.656 / 2.413 | 2.305 / 2.394 / 2.329 | 0.084 | 0.330 |
| `16 MiB sparse shared-anon (unforked)` | `nothing written` | STW Pause | 0.071 / 0.074 / 0.071 | 0.184 / 0.188 / 0.187 | 0.116 | 0.004 |
| `16 MiB sparse shared-anon (unforked)` | `nothing written` | Commit | 0.098 / 0.100 / 0.101 | 0.368 / 0.377 / 0.390 | 0.277 | 0.022 |
| `16 MiB sparse shared-anon (unforked)` | `1% rewritten` | STW Pause | 0.075 / 0.074 / 0.073 | 0.185 / 0.185 / 0.189 | 0.111 | 0.004 |
| `16 MiB sparse shared-anon (unforked)` | `1% rewritten` | Commit | 0.373 / 0.416 / 0.408 | 0.648 / 0.633 / 0.642 | 0.234 | 0.043 |

#### 256 MiB (Section 6b: first delta after restore)

| Case | Workload | Metric | Before runs 1 / 2 / 3 [ms] | After runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---|---:|---:|
| `256 MiB dense shared-anon` | `nothing written` | STW Pause | 0.012 / 0.013 / 0.012 | 152.230 / 153.266 / 154.758 | 153.254 | 2.528 |
| `256 MiB dense shared-anon` | `nothing written` | Commit | 0.164 / 0.157 / 0.166 | 166.166 / 162.041 / 165.719 | 165.555 | 4.125 |
| `256 MiB dense shared-anon` | `1% rewritten` | STW Pause | 2.770 / 2.767 / 2.872 | 152.751 / 152.998 / 152.436 | 149.981 | 0.562 |
| `256 MiB dense shared-anon` | `1% rewritten` | Commit | 116.401 / 118.278 / 132.031 | 171.495 / 167.119 / 169.124 | 50.846 | 15.630 |
| `256 MiB dense private-anon` | `nothing written` | STW Pause | 0.011 / 0.011 / 0.012 | 0.011 / 0.011 / 0.011 | 0.000 | 0.001 |
| `256 MiB dense private-anon` | `nothing written` | Commit | 0.160 / 0.161 / 0.160 | 0.147 / 0.169 / 0.137 | 0.013 | 0.032 |
| `256 MiB dense private-anon` | `1% rewritten` | STW Pause | 2.836 / 2.806 / 2.895 | 3.761 / 2.837 / 2.856 | 0.020 | 0.924 |
| `256 MiB dense private-anon` | `1% rewritten` | Commit | 9.232 / 9.594 / 10.060 | 10.049 / 6.786 / 6.905 | 2.689 | 3.263 |
| `256 MiB dense shared-anon (live)` | `nothing written` | STW Pause | 146.858 / 146.841 / 148.538 | 162.814 / 148.389 / 148.556 | 1.698 | 14.425 |
| `256 MiB dense shared-anon (live)` | `nothing written` | Commit | 162.450 / 164.756 / 164.765 | 177.917 / 169.035 / 165.631 | 4.279 | 12.286 |
| `256 MiB sparse shared-anon` | `nothing written` | STW Pause | 0.006 / 0.008 / 0.006 | 155.723 / 147.904 / 152.586 | 152.580 | 7.819 |
| `256 MiB sparse shared-anon` | `nothing written` | Commit | 0.097 / 0.127 / 0.092 | 72.294 / 68.981 / 72.762 | 72.197 | 3.781 |
| `256 MiB sparse shared-anon` | `1% rewritten` | STW Pause | 0.009 / 0.009 / 0.009 | 152.780 / 146.415 / 150.449 | 150.440 | 6.365 |
| `256 MiB sparse shared-anon` | `1% rewritten` | Commit | 1.020 / 1.037 / 1.066 | 72.455 / 68.818 / 71.727 | 70.690 | 3.637 |
| `256 MiB sparse private-anon` | `nothing written` | STW Pause | 0.005 / 0.005 / 0.007 | 0.006 / 0.005 / 0.006 | 0.001 | 0.002 |
| `256 MiB sparse private-anon` | `nothing written` | Commit | 0.080 / 0.087 / 0.102 | 0.088 / 0.111 / 0.098 | 0.011 | 0.023 |
| `256 MiB sparse private-anon` | `1% rewritten` | STW Pause | 0.008 / 0.008 / 0.008 | 0.008 / 0.007 / 0.008 | 0.000 | 0.001 |
| `256 MiB sparse private-anon` | `1% rewritten` | Commit | 1.075 / 1.122 / 1.149 | 1.163 / 1.095 / 1.169 | 0.041 | 0.074 |
| `256 MiB sparse shared-anon (live)` | `nothing written` | STW Pause | 145.313 / 150.193 / 147.682 | 148.568 / 146.355 / 147.996 | 0.314 | 4.880 |
| `256 MiB sparse shared-anon (live)` | `nothing written` | Commit | 69.086 / 75.474 / 71.814 | 71.239 / 71.564 / 78.485 | 0.250 | 7.246 |
| `256 MiB sparse shared-anon (unforked)` | `nothing written` | STW Pause | 1.310 / 1.345 / 1.348 | 7.073 / 6.735 / 7.100 | 5.728 | 0.365 |
| `256 MiB sparse shared-anon (unforked)` | `nothing written` | Commit | 0.242 / 0.257 / 0.252 | 11.761 / 11.101 / 11.823 | 11.509 | 0.722 |
| `256 MiB sparse shared-anon (unforked)` | `1% rewritten` | STW Pause | 1.352 / 1.370 / 1.406 | 6.953 / 6.726 / 7.240 | 5.583 | 0.514 |
| `256 MiB sparse shared-anon (unforked)` | `1% rewritten` | Commit | 1.181 / 1.202 / 1.229 | 12.361 / 11.876 / 12.457 | 11.159 | 0.581 |

#### 1024 MiB (Section 6b: first delta after restore)

| Case | Workload | Metric | Before runs 1 / 2 / 3 [ms] | After runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---|---:|---:|
| `1024 MiB dense shared-anon` | `nothing written` | STW Pause | 0.013 / 0.014 / 0.012 | 609.341 / 577.362 / 596.444 | 596.431 | 31.979 |
| `1024 MiB dense shared-anon` | `nothing written` | Commit | 0.181 / 0.157 / 0.166 | 667.843 / 635.178 / 651.171 | 651.005 | 32.665 |
| `1024 MiB dense shared-anon` | `1% rewritten` | STW Pause | 11.934 / 12.012 / 12.039 | 611.260 / 576.835 / 590.862 | 578.850 | 34.425 |
| `1024 MiB dense shared-anon` | `1% rewritten` | Commit | 462.584 / 472.206 / 460.691 | 682.811 / 661.003 / 671.424 | 208.840 | 21.808 |
| `1024 MiB dense private-anon` | `nothing written` | STW Pause | 0.011 / 0.012 / 0.011 | 0.011 / 0.011 / 0.011 | 0.000 | 0.001 |
| `1024 MiB dense private-anon` | `nothing written` | Commit | 0.204 / 0.156 / 0.166 | 0.138 / 0.169 / 0.174 | 0.003 | 0.048 |
| `1024 MiB dense private-anon` | `1% rewritten` | STW Pause | 12.399 / 12.452 / 12.327 | 12.355 / 12.024 / 11.921 | 0.375 | 0.434 |
| `1024 MiB dense private-anon` | `1% rewritten` | Commit | 29.383 / 28.116 / 27.946 | 35.127 / 31.479 / 27.573 | 3.363 | 7.554 |
| `1024 MiB dense shared-anon (live)` | `nothing written` | STW Pause | 584.531 / 571.930 / 581.491 | 580.169 / 574.872 / 572.460 | 6.619 | 12.601 |
| `1024 MiB dense shared-anon (live)` | `nothing written` | Commit | 669.675 / 651.839 / 678.031 | 672.410 / 650.498 / 656.872 | 12.803 | 26.192 |
| `1024 MiB sparse shared-anon` | `nothing written` | STW Pause | 0.007 / 0.007 / 0.012 | 587.578 / 580.924 / 562.578 | 580.917 | 25.000 |
| `1024 MiB sparse shared-anon` | `nothing written` | Commit | 0.092 / 0.111 / 0.118 | 279.498 / 270.603 / 264.381 | 270.492 | 15.117 |
| `1024 MiB sparse shared-anon` | `1% rewritten` | STW Pause | 0.015 / 0.015 / 0.015 | 588.846 / 577.039 / 565.955 | 577.024 | 22.891 |
| `1024 MiB sparse shared-anon` | `1% rewritten` | Commit | 3.436 / 3.522 / 3.656 | 286.738 / 274.893 / 269.396 | 271.371 | 17.342 |
| `1024 MiB sparse private-anon` | `nothing written` | STW Pause | 0.006 / 0.006 / 0.011 | 0.010 / 0.005 / 0.006 | 0.000 | 0.005 |
| `1024 MiB sparse private-anon` | `nothing written` | Commit | 0.093 / 0.094 / 0.121 | 0.115 / 0.092 / 0.099 | 0.005 | 0.028 |
| `1024 MiB sparse private-anon` | `1% rewritten` | STW Pause | 0.013 / 0.013 / 0.014 | 0.014 / 0.013 / 0.013 | 0.000 | 0.001 |
| `1024 MiB sparse private-anon` | `1% rewritten` | Commit | 3.536 / 3.547 / 3.660 | 3.659 / 3.643 / 3.713 | 0.112 | 0.124 |
| `1024 MiB sparse shared-anon (live)` | `nothing written` | STW Pause | 582.104 / 576.331 / 586.709 | 582.837 / 580.657 / 585.886 | 0.733 | 10.378 |
| `1024 MiB sparse shared-anon (live)` | `nothing written` | Commit | 279.427 / 282.962 / 294.007 | 295.340 / 311.886 / 288.825 | 12.378 | 23.061 |

### After side: restored (`nothing written`) vs never-restored `(live)` reference

| Case | Metric | Restored runs 1 / 2 / 3 [ms] | Live runs 1 / 2 / 3 [ms] | Gap [ms] | Wider spread [ms] |
|---|---|---|---|---:|---:|
| `16 MiB dense shared-anon` | STW Pause | 5.430 / 5.441 / 5.587 | 2.501 / 2.446 / 2.508 | 2.940 | 0.157 |
| `16 MiB dense shared-anon` | Commit | 8.094 / 8.053 / 8.334 | 8.200 / 8.122 / 8.131 | 0.037 | 0.281 |
| `16 MiB sparse shared-anon` | STW Pause | 8.841 / 8.520 / 8.719 | 1.835 / 2.112 / 2.217 | 6.607 | 0.382 |
| `16 MiB sparse shared-anon` | Commit | 2.091 / 2.179 / 2.115 | 2.305 / 2.394 / 2.329 | 0.214 | 0.089 |
| `256 MiB dense shared-anon` | STW Pause | 152.230 / 153.266 / 154.758 | 162.814 / 148.389 / 148.556 | 4.710 | 14.425 |
| `256 MiB dense shared-anon` | Commit | 166.166 / 162.041 / 165.719 | 177.917 / 169.035 / 165.631 | 3.316 | 12.286 |
| `256 MiB sparse shared-anon` | STW Pause | 155.723 / 147.904 / 152.586 | 148.568 / 146.355 / 147.996 | 4.590 | 7.819 |
| `256 MiB sparse shared-anon` | Commit | 72.294 / 68.981 / 72.762 | 71.239 / 71.564 / 78.485 | 0.730 | 7.246 |
| `1024 MiB dense shared-anon` | STW Pause | 609.341 / 577.362 / 596.444 | 580.169 / 574.872 / 572.460 | 21.572 | 31.979 |
| `1024 MiB dense shared-anon` | Commit | 667.843 / 635.178 / 651.171 | 672.410 / 650.498 / 656.872 | 5.701 | 32.665 |
| `1024 MiB sparse shared-anon` | STW Pause | 587.578 / 580.924 / 562.578 | 582.837 / 580.657 / 585.886 | 1.913 | 25.000 |
| `1024 MiB sparse shared-anon` | Commit | 279.498 / 270.603 / 264.381 | 295.340 / 311.886 / 288.825 | 24.737 | 23.061 |

### Reading per cost

#### Cost 1: Read moves from first touch to `restore_snapshot`

- **Deterministic:** Before #1726, `RestReadB` read only the manifest on every shared-anon row (`262` B for fork-shaped cases; `4061` B and `61871` B for the `16 MiB` and `256 MiB` unforked sparse manifests). After #1726, `RestReadB` reads the stored non-zero page payloads during `restore_snapshot`: `16777638` B (`16 MiB dense`), `268437858` B (`256 MiB dense`), `1073750724` B (`1024 MiB dense`), `172119` B (`16 MiB sparse`), `2748663` B (`256 MiB sparse`), `10985408` B (`1024 MiB sparse`), `176668` B (`16 MiB sparse unforked`), and `2823220` B (`256 MiB sparse unforked`). Every `private-anon` control row stayed at `246` B on both sides.
- **Timings:** On this harness, every `shared-anon` row (fork-shaped and unforked, dense and sparse) has higher `Restore` and lower `Touch` after #1726, with gaps wider than the three-run spread on every shared-anon cell. However, the `Restore` and `Restore+Touch` wall times of fork-shaped `shared-anon` are dominated by `BenchHost::alloc_region`'s eager allocation and zeroing of `2x` the extent size: `alloc_extent (cal)` alone is `237.463..246.426 ms` at `256 MiB` (where `Restore` is `261.794..301.615 ms`; before vs after on `256 MiB alloc_extent (cal)`: gap `6.030 ms` < wider spread `8.963 ms`, nothing decided) and `979.203..1090.154 ms` at `1024 MiB` (where `1024 MiB sparse` `Restore` is `1049.273..1091.656 ms` and `1024 MiB dense` `Restore` is `1198.408..1253.125 ms`; before vs after on `1024 MiB alloc_extent (cal)`: gap `7.715 ms` < wider spread `110.951 ms`, nothing decided). At `16 MiB`, `alloc_extent (cal)` shifted across runs from `14.739 / 15.396 / 14.822 ms` before to `13.476 / 1.448 / 1.985 ms` after (`gap 12.837 ms`, wider spread `12.028 ms`, six-run spread `13.948 ms`; identical calibration code, cause not established). Because `alloc_extent (cal)` is as large as the measured restores at `256 MiB` and `1024 MiB` and varies by more than the `16 MiB sparse` restore gap and the `1024 MiB sparse` restore-minus-calibration difference, the net wall-time cost of the eager read is not resolved by this harness.

#### Cost 2: Pages not resident at capture become resident on restore

- **Deterministic:** Before #1726, `ResFrames` immediately after `restore_snapshot` was `0` on every restored row. After #1726:
  - Fork-shaped `shared-anon` has `ResFrames` equal to the full mapping size even for sparse mappings where only 1% of pages were written: `4096` at `16 MiB` (`41` written pages), `65536` at `256 MiB` (`656` written pages), and `262144` at `1024 MiB` (`2622` written pages).
  - Unforked sparse `shared-anon (unforked)` has `ResFrames` equal to the resident 16-page fault-around objects recorded in the manifest (`656` pages at `16 MiB`, `10496` pages at `256 MiB`, `16.0%` of the mapping in both cases); the `41` (`16 MiB`) and `656` (`256 MiB`) demand-zero gap VMAs remain unbacked (`0` frames). Within each 16-page backed object, the 15 zero pages alongside the 1 written page were already part of that object at capture and become resident together with it on restore.
  - All `private-anon` control rows stayed at `0` resident frames on both sides.

#### Cost 3: First delta after restore

- **Deterministic:** Before #1726, `nothing written` read `0` B on every restored `shared-anon` row. After #1726, `nothing written` reads the exact same byte count as the never-restored `(live)` reference at every size and density: `16777216` B (`16 MiB dense`), `167936` B (`16 MiB sparse` and `16 MiB sparse unforked`), `268435456` B (`256 MiB dense`), `2686976` B (`256 MiB sparse` and `256 MiB sparse unforked`), `1073741824` B (`1024 MiB dense`), and `10739712` B (`1024 MiB sparse`). `WriteB` is identical before and after #1726 on every row (all 34 Section 6b rows), so no extra bytes are written to storage.
- **Timings (before vs after):** Every restored `shared-anon` row in Section 6b — fork-shaped and unforked, dense and sparse, `nothing written` and `1% rewritten` — has higher `STW Pause` and higher `Commit` after #1726, with gaps wider than the three-run spread in every cell (for example, `nothing written` `STW Pause` rises from `0.006..0.014 ms` to `5.430..8.841 ms` at `16 MiB`, `147.904..155.723 ms` at `256 MiB`, and `562.578..609.341 ms` at `1024 MiB` for fork-shaped `shared-anon`; unforked sparse `nothing written` `STW Pause` rises from `0.071..0.074 ms` to `0.184..0.188 ms` at `16 MiB` and from `1.310..1.348 ms` to `6.735..7.100 ms` at `256 MiB`).
- **Timings (after side: restored `nothing written` vs `(live)` reference):**
  - `16 MiB dense`: `STW Pause` is higher on restored (`5.430 / 5.441 / 5.587 ms`) than on `(live)` (`2.501 / 2.446 / 2.508 ms`; gap `2.940 ms` > wider spread `0.157 ms`). `Commit`: gap `0.037 ms` < wider spread `0.281 ms` — nothing decided.
  - `16 MiB sparse`: `STW Pause` is higher on restored (`8.841 / 8.520 / 8.719 ms`) than on `(live)` (`1.835 / 2.112 / 2.217 ms`; gap `6.607 ms` > wider spread `0.382 ms`), and higher than `16 MiB dense` restored despite only `41` non-zero pages; the cause is not established. `Commit` is lower on restored (`2.091 / 2.179 / 2.115 ms`) than on `(live)` (`2.305 / 2.394 / 2.329 ms`; gap `0.214 ms` > wider spread `0.089 ms`; cause not established).
  - `256 MiB dense`: `STW Pause` (gap `4.710 ms` < wider spread `14.425 ms`) and `Commit` (gap `3.316 ms` < wider spread `12.286 ms`) — nothing decided.
  - `256 MiB sparse`: `STW Pause` (gap `4.590 ms` < wider spread `7.819 ms`) and `Commit` (gap `0.730 ms` < wider spread `7.246 ms`) — nothing decided.
  - `1024 MiB dense`: `STW Pause` (gap `21.572 ms` < wider spread `31.979 ms`) and `Commit` (gap `5.701 ms` < wider spread `32.665 ms`) — nothing decided.
  - `1024 MiB sparse`: `STW Pause` (gap `1.913 ms` < wider spread `25.000 ms`) — nothing decided. `Commit` is lower on restored (`279.498 / 270.603 / 264.381 ms`) than on `(live)` (`295.340 / 311.886 / 288.825 ms`; gap `24.737 ms` > wider spread `23.061 ms`; cause not established).

#### Controls and unexpected cells

Every `(live)` before-vs-after timing cell (all 12 cells across `16`, `256`, and `1024 MiB`) and all `private-anon` `Restore` cells have wider spread greater than gap — nothing decided. In Section 6b, 23 of the 24 `private-anon` before-vs-after timing cells have wider spread greater than or equal to gap — nothing decided. A few control cells on unchanged code paths did separate beyond the three-run spread: `256 MiB dense private-anon` `Touch` (`160.844 / 165.114 / 166.231 ms` before vs `85.040 / 85.591 / 84.045 ms` after; gap `80.074 ms` > wider spread `5.387 ms`) and `Restore+Touch` (gap `80.052 ms` > `5.402 ms`); `16 MiB dense private-anon` `Touch` (gap `0.491 ms` > `0.308 ms`), `Restore+Touch` (gap `0.489 ms` > `0.310 ms`), and `1% rewritten` `Commit` (gap `0.030 ms` > `0.020 ms`); `1024 MiB sparse private-anon` `Touch` (gap `2.588 ms` > `2.576 ms`, with overlapping ranges `26.465..29.041` vs `27.802..29.405 ms`) and `Restore+Touch` (gap `2.594 ms` > `2.592 ms`, overlapping ranges); and `16 MiB alloc_extent (cal)` noted above. The calibration row runs the same benchmark code on the same `ExtentPool` on both sides (`rvisor-kernel-frames` and `rvisor-kernel-core` are identical in the two commits). The private anonymous rows go through `restore.rs`, which #1726 changed; whether that change reaches the private anonymous path was not examined. The cause of these shifts is not established, and they show that a before-vs-after gap of this size can appear in this harness on a row that was not the subject of the change.

### What this decides

- **First delta after restore vs first delta after full capture of a never-restored `(live)` object:** Deterministically, `ReadB` and `WriteB` are identical between restored `shared-anon` (`nothing written`) and `(live)` at all three sizes and both densities (`16 MiB`, `256 MiB`, `1024 MiB`). In timings on the after side, nothing is decided between restored and `(live)` at `256 MiB` (all 4 cells: dense and sparse, `STW Pause` and `Commit`), at `1024 MiB dense` (`STW Pause` and `Commit`), at `1024 MiB sparse` `STW Pause`, or at `16 MiB dense` `Commit`. Four cells separate: `16 MiB dense` `STW Pause` and `16 MiB sparse` `STW Pause` are higher on restored than on `(live)` (`5.441` vs `2.501 ms` and `8.719` vs `2.112 ms` middle values), while `16 MiB sparse` `Commit` (`2.115` vs `2.329 ms`) and `1024 MiB sparse` `Commit` (`270.603` vs `295.340 ms`) are slightly lower on restored. In the code, `restore_shared_anon_extent` leaves restored non-zero pages software-dirty in `ExtentPool` until drained during STW on the first post-restore delta, whereas `(live)`'s prior full snapshot already drained them; that code difference is known, but it does not by itself explain why `16 MiB sparse` (only `41` non-zero pages) has higher STW than `16 MiB dense`, and the cause of the `16 MiB` STW gap and the two lower sparse `Commit` cells is not established.
- **Whether pages not resident at capture become resident on restore:** For fork-shaped `shared-anon`, yes — every page of the mapping becomes resident on restore (`4096`, `65536`, and `262144` frames for `16`, `256`, and `1024 MiB`, even when only 1% of pages were written). For unforked sparse `shared-anon (unforked)`, no for the unbacked gaps — only the resident 16-page fault-around objects present in the manifest become resident (`656` pages at `16 MiB` and `10496` at `256 MiB`, `16.0%` of the mapping), while the `41` (`16 MiB`) and `656` (`256 MiB`) demand-zero gap VMAs stay unbacked with `0` frames.
- **Wall-time cost of the eager read on real host memory:** Not measured here. Because `BenchHost::alloc_region` eagerly allocates and zeroes twice the extent size and dominates the fork-shaped restore times on this harness, settling the wall-time cost of the eager read requires measuring the end-to-end restore of a sandbox holding such a mapping on the Linux host backend.

### Raw output (all six runs)

<details>
<summary>Before (`1d5c9dfa`) — run 1 (`2026-12-02T02:36:27Z`)</summary>

```text
##### before run 1 2026-12-02T02:36:27Z
 02:36:27 up 6 days,  4:21,  7 users,  load average: 7.55, 14.65, 14.44
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/snapshot_delta_bench.rs (target/release/build/rvisor-warden-snapshot/e89e16bff6f0013b/out/snapshot_delta_bench-e89e16bff6f0013b)
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |    0.053 [   0.048..   0.098] |         262 |         0 |    4.445 [   4.184..  17.689] |    4.496 [   4.236..  17.786]
  16 MiB dense  private-anon           |    0.055 [   0.052..   0.089] |         246 |         0 |    4.703 [   4.347..   9.711] |    4.758 [   4.399..   9.767]
  16 MiB sparse shared-anon            |    0.045 [   0.042..   0.080] |         262 |         0 |    0.187 [   0.182..   0.486] |    0.232 [   0.225..   0.566]
  16 MiB sparse private-anon           |    0.041 [   0.041..   0.045] |         246 |         0 |    0.177 [   0.159..   0.416] |    0.218 [   0.201..   0.461]
  16 MiB sparse shared-anon (unforked) |    0.102 [   0.100..   0.129] |        4061 |         0 |    0.197 [   0.191..   0.467] |    0.307 [   0.291..   0.596]
  16 MiB alloc_extent (cal)            |   14.739 [   8.298..  15.190] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |    0.092 [   0.089..   0.128] |         262 |         0 |  181.519 [ 171.312.. 294.970] |  181.611 [ 171.404.. 295.098]
 256 MiB dense  private-anon           |    0.085 [   0.082..   0.100] |         246 |         0 |  160.844 [ 159.414.. 184.466] |  160.929 [ 159.496.. 184.561]
 256 MiB sparse shared-anon            |    0.043 [   0.043..   0.109] |         262 |         0 |    6.544 [   6.360..   8.248] |    6.587 [   6.404..   8.357]
 256 MiB sparse private-anon           |    0.046 [   0.043..   0.070] |         246 |         0 |    6.280 [   6.121..   7.450] |    6.326 [   6.165..   7.520]
 256 MiB sparse shared-anon (unforked) |    0.899 [   0.877..   1.000] |       61871 |         0 |    6.719 [   6.537..   8.411] |    7.622 [   7.414..   9.410]
 256 MiB alloc_extent (cal)            |  237.463 [ 234.574.. 246.774] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |    0.100 [   0.088..   0.142] |         262 |         0 |  449.671 [ 442.893..1096.959] |  449.759 [ 442.997..1097.102]
1024 MiB dense  private-anon           |    0.096 [   0.085..   0.101] |         246 |         0 |  448.264 [ 344.807.. 454.383] |  448.357 [ 344.908.. 454.468]
1024 MiB sparse shared-anon            |    0.054 [   0.047..   0.132] |         262 |         0 |   28.320 [  27.868..  34.496] |   28.369 [  27.922..  34.629]
1024 MiB sparse private-anon           |    0.047 [   0.046..   0.070] |         246 |         0 |   26.768 [  26.530..  30.822] |   26.815 [  26.576..  30.892]
1024 MiB alloc_extent (cal)            | 1003.381 [ 992.200..1008.245] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    0.009 [   0.009..   0.018] |    0.120 [   0.111..   0.155] |           0 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    0.140 [   0.137..   0.158] |    6.731 [   6.641..   6.836] |    10682822 |      171259
  16 MiB dense  private-anon           | nothing written |    0.007 [   0.007..   0.012] |    0.113 [   0.112..   0.134] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.146 [   0.141..   0.147] |    0.762 [   0.757..   0.777] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    2.515 [   2.480..   2.525] |    8.266 [   8.137..   8.332] |    16777216 |         262
  16 MiB sparse shared-anon            | nothing written |    0.006 [   0.006..   0.009] |    0.079 [   0.069..   0.087] |           0 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    0.007 [   0.007..   0.007] |    0.366 [   0.350..   0.419] |       10378 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.006] |    0.085 [   0.083..   0.107] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.006] |    0.276 [   0.268..   0.286] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    1.793 [   1.734..   2.066] |    2.326 [   2.277..   4.200] |      167936 |         262
  16 MiB sparse shared-anon (unforked) | nothing written |    0.071 [   0.070..   0.091] |    0.098 [   0.096..   0.099] |           0 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.075 [   0.073..   0.096] |    0.373 [   0.366..   0.515] |        9640 |       10862
 256 MiB dense  shared-anon            | nothing written |    0.012 [   0.012..   0.013] |    0.164 [   0.146..   0.188] |           0 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |    2.770 [   2.701..   2.792] |  116.401 [ 115.341.. 117.207] |   169645357 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.011 [   0.010..   0.011] |    0.160 [   0.145..   0.171] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.836 [   2.769..   2.853] |    9.232 [   9.164..  11.582] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  146.858 [ 146.609.. 147.552] |  162.450 [ 162.013.. 165.270] |   268435456 |         262
 256 MiB sparse shared-anon            | nothing written |    0.006 [   0.006..   0.011] |    0.097 [   0.081..   0.121] |           0 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |    0.009 [   0.008..   0.009] |    1.020 [   0.999..   1.082] |       73255 |       50655
 256 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.025] |    0.080 [   0.077..   0.086] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.008 [   0.007..   0.008] |    1.075 [   1.034..   1.132] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  145.313 [ 144.514.. 146.560] |   69.086 [  67.257..  71.629] |     2686976 |         262
 256 MiB sparse shared-anon (unforked) | nothing written |    1.310 [   1.310..   1.337] |    0.242 [   0.238..   0.285] |           0 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    1.352 [   1.348..   1.379] |    1.181 [   1.173..   1.267] |       69607 |      110228
1024 MiB dense  shared-anon            | nothing written |    0.013 [   0.013..   0.013] |    0.181 [   0.153..   0.203] |           0 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |   11.934 [  11.687..  12.329] |  462.584 [ 460.832.. 467.394] |   677381122 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.011 [   0.011..   0.013] |    0.204 [   0.145..   2.374] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.399 [  12.125..  12.672] |   29.383 [  27.762..  40.214] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  584.531 [ 573.349.. 600.069] |  669.675 [ 658.447.. 682.152] |  1073741824 |         262
1024 MiB sparse shared-anon            | nothing written |    0.007 [   0.007..   0.013] |    0.092 [   0.090..   0.137] |           0 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |    0.015 [   0.015..   0.015] |    3.436 [   3.402..   3.514] |      278194 |      194588
1024 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.010] |    0.093 [   0.090..   0.098] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.013 [   0.013..   0.014] |    3.536 [   3.496..   3.714] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  582.104 [ 570.802.. 584.744] |  279.427 [ 273.934.. 294.569] |    10739712 |         262
EXIT=0
```

</details>

<details>
<summary>After (`ff57eff2`) — run 1 (`2026-12-02T02:37:49Z`)</summary>

```text
##### after run 1 2026-12-02T02:37:49Z
 02:37:49 up 6 days,  4:22,  7 users,  load average: 6.09, 12.58, 13.74
    Finished `bench` profile [optimized] target(s) in 0.06s
     Running benches/snapshot_delta_bench.rs (target/release/build/rvisor-warden-snapshot/e89e16bff6f0013b/out/snapshot_delta_bench-e89e16bff6f0013b)
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   21.086 [  21.044..  21.914] |    16777638 |      4096 |    0.369 [   0.357..   0.375] |   21.460 [  21.401..  22.283]
  16 MiB dense  private-anon           |    0.052 [   0.051..   0.086] |         246 |         0 |    4.360 [   4.121..   9.350] |    4.412 [   4.172..   9.410]
  16 MiB sparse shared-anon            |   15.120 [  15.065..  15.595] |      172119 |      4096 |    0.005 [   0.004..   0.005] |   15.125 [  15.070..  15.599]
  16 MiB sparse private-anon           |    0.043 [   0.042..   0.063] |         246 |         0 |    0.163 [   0.158..   0.436] |    0.206 [   0.201..   0.500]
  16 MiB sparse shared-anon (unforked) |    0.367 [   0.363..   0.808] |      176668 |       656 |    0.006 [   0.005..   0.006] |    0.373 [   0.368..   0.814]
  16 MiB alloc_extent (cal)            |   13.476 [   7.881..  14.133] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  301.615 [ 300.913.. 339.757] |   268437858 |     65536 |    5.789 [   5.771..   8.332] |  307.386 [ 306.702.. 348.089]
 256 MiB dense  private-anon           |    0.090 [   0.080..   0.103] |         246 |         0 |   85.040 [  81.753..  87.741] |   85.143 [  81.833..  87.833]
 256 MiB sparse shared-anon            |  268.693 [ 264.572.. 285.775] |     2748663 |     65536 |    0.062 [   0.062..   0.063] |  268.756 [ 264.634.. 285.836]
 256 MiB sparse private-anon           |    0.050 [   0.045..   0.077] |         246 |         0 |    6.934 [   6.646..   7.847] |    6.985 [   6.690..   7.924]
 256 MiB sparse shared-anon (unforked) |   14.467 [  13.952..  15.138] |     2823220 |     10496 |    0.190 [   0.181..   0.201] |   14.659 [  14.135..  15.320]
 256 MiB alloc_extent (cal)            |  246.296 [ 242.715.. 250.674] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            | 1253.125 [1242.129..1261.842] |  1073750724 |    262144 |   23.769 [  23.492..  23.951] | 1277.076 [1265.621..1285.655]
1024 MiB dense  private-anon           |    0.103 [   0.090..   0.115] |         246 |         0 |  464.100 [ 452.203..1051.237] |  464.192 [ 452.307..1051.350]
1024 MiB sparse shared-anon            | 1091.656 [1067.384..1105.262] |    10985408 |    262144 |    0.242 [   0.240..   0.256] | 1091.911 [1067.626..1105.503]
1024 MiB sparse private-anon           |    0.056 [   0.052..   0.096] |         246 |         0 |   29.405 [  29.109..  35.948] |   29.457 [  29.162..  36.003]
1024 MiB alloc_extent (cal)            | 1090.154 [1016.756..1106.037] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    5.430 [   5.397..   5.544] |    8.094 [   7.981..   8.215] |    16777216 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    5.159 [   5.041..   5.220] |    8.712 [   8.683..   8.743] |    16777510 |      171259
  16 MiB dense  private-anon           | nothing written |    0.007 [   0.006..   0.011] |    0.112 [   0.106..   0.114] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.149 [   0.142..   0.159] |    0.743 [   0.681..   0.776] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    2.501 [   2.386..   2.706] |    8.200 [   7.894..   8.401] |    16777216 |         262
  16 MiB sparse shared-anon            | nothing written |    8.841 [   8.578..   9.460] |    2.091 [   2.039..   2.304] |      167936 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    8.712 [   8.579..   8.734] |    2.292 [   2.206..   2.327] |      171144 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.006] |    0.073 [   0.068..   0.087] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.006] |    0.292 [   0.282..   0.311] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    1.835 [   1.767..   1.916] |    2.305 [   2.166..   2.385] |      167936 |         262
  16 MiB sparse shared-anon (unforked) | nothing written |    0.184 [   0.184..   0.202] |    0.368 [   0.351..   0.399] |      167936 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.185 [   0.182..   0.201] |    0.648 [   0.616..   0.654] |      170775 |       10862
 256 MiB dense  shared-anon            | nothing written |  152.230 [ 150.854.. 154.270] |  166.166 [ 162.184.. 182.840] |   268435456 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |  152.751 [ 149.679.. 188.151] |  171.495 [ 167.827.. 179.978] |   268438737 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.011 [   0.011..   0.013] |    0.147 [   0.137..   1.404] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    3.761 [   2.928..   4.470] |   10.049 [   6.744..  18.579] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  162.814 [ 151.537.. 185.811] |  177.917 [ 169.017.. 191.428] |   268435456 |         262
 256 MiB sparse shared-anon            | nothing written |  155.723 [ 151.599.. 160.257] |   72.294 [  68.790..  74.096] |     2686976 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |  152.780 [ 147.698.. 156.822] |   72.455 [  71.630..  77.241] |     2709838 |       50655
 256 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.008] |    0.088 [   0.083..   0.093] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.008 [   0.008..   0.009] |    1.163 [   1.106..   2.873] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  148.568 [ 146.940.. 148.998] |   71.239 [  70.307..  80.356] |     2686976 |         262
 256 MiB sparse shared-anon (unforked) | nothing written |    7.073 [   6.744..   7.305] |   11.761 [  11.493..  12.399] |     2686976 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    6.953 [   6.922..   7.040] |   12.361 [  12.295..  12.641] |     2708226 |      110228
1024 MiB dense  shared-anon            | nothing written |  609.341 [ 599.406.. 621.424] |  667.843 [ 661.243.. 672.570] |  1073741824 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |  611.260 [ 593.865.. 621.616] |  682.811 [ 680.619.. 693.202] |  1073750596 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.011 [   0.010..   0.013] |    0.138 [   0.125..   1.972] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.355 [  12.065..  12.654] |   35.127 [  27.870..  45.563] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  580.169 [ 576.676.. 589.174] |  672.410 [ 667.172.. 691.797] |  1073741824 |         262
1024 MiB sparse shared-anon            | nothing written |  587.578 [ 575.012.. 596.956] |  279.498 [ 270.060.. 280.879] |    10739712 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |  588.846 [ 570.687.. 591.683] |  286.738 [ 270.867.. 297.596] |    10823580 |      194588
1024 MiB sparse private-anon           | nothing written |    0.010 [   0.009..   0.011] |    0.115 [   0.112..   0.126] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.014 [   0.014..   0.015] |    3.659 [   3.518..   3.710] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  582.837 [ 573.478.. 598.928] |  295.340 [ 288.446.. 320.900] |    10739712 |         262
EXIT=0
```

</details>

<details>
<summary>Before (`1d5c9dfa`) — run 2 (`2026-12-02T02:40:27Z`)</summary>

```text
##### before run 2 2026-12-02T02:40:27Z
 02:40:27 up 6 days,  4:25,  7 users,  load average: 6.22, 9.90, 12.53
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/snapshot_delta_bench.rs (target/release/build/rvisor-warden-snapshot/e89e16bff6f0013b/out/snapshot_delta_bench-e89e16bff6f0013b)
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |    0.055 [   0.050..   0.086] |         262 |         0 |    4.707 [   4.518..  17.889] |    4.764 [   4.573..  17.975]
  16 MiB dense  private-anon           |    0.061 [   0.054..   0.083] |         246 |         0 |    4.821 [   4.572..  10.631] |    4.875 [   4.629..  10.709]
  16 MiB sparse shared-anon            |    0.047 [   0.045..   0.092] |         262 |         0 |    0.212 [   0.195..   0.513] |    0.261 [   0.242..   0.605]
  16 MiB sparse private-anon           |    0.044 [   0.042..   0.053] |         246 |         0 |    0.198 [   0.175..   0.434] |    0.248 [   0.217..   0.487]
  16 MiB sparse shared-anon (unforked) |    0.108 [   0.102..   0.133] |        4061 |         0 |    0.209 [   0.197..   0.504] |    0.329 [   0.301..   0.637]
  16 MiB alloc_extent (cal)            |   15.396 [   8.777..  15.860] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |    0.093 [   0.089..   2.093] |         262 |         0 |  204.425 [ 174.834.. 300.416] |  204.518 [ 174.925.. 302.509]
 256 MiB dense  private-anon           |    0.084 [   0.081..   2.126] |         246 |         0 |  165.114 [ 163.821.. 188.531] |  165.195 [ 163.907.. 190.657]
 256 MiB sparse shared-anon            |    0.053 [   0.048..   0.111] |         262 |         0 |    7.221 [   6.940..   9.223] |    7.275 [   6.987..   9.334]
 256 MiB sparse private-anon           |    0.046 [   0.044..   0.093] |         246 |         0 |    6.674 [   6.608..   9.612] |    6.720 [   6.652..   9.705]
 256 MiB sparse shared-anon (unforked) |    0.911 [   0.894..   1.001] |       61871 |         0 |    7.132 [   6.862..   8.213] |    8.043 [   7.756..   9.213]
 256 MiB alloc_extent (cal)            |  246.426 [ 237.270.. 249.931] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |    0.114 [   0.089..   0.125] |         262 |         0 |  479.182 [ 470.635..1125.446] |  479.308 [ 470.733..1125.560]
1024 MiB dense  private-anon           |    0.088 [   0.088..   0.109] |         246 |         0 |  458.220 [ 453.605.. 467.275] |  458.308 [ 453.693.. 467.384]
1024 MiB sparse shared-anon            |    0.050 [   0.046..   0.126] |         262 |         0 |   28.130 [  27.467..  33.533] |   28.179 [  27.514..  33.659]
1024 MiB sparse private-anon           |    0.050 [   0.047..   0.078] |         246 |         0 |   26.465 [  26.300..  30.400] |   26.512 [  26.347..  30.478]
1024 MiB alloc_extent (cal)            |  986.627 [ 973.036.. 994.193] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    0.010 [   0.009..   0.018] |    0.123 [   0.099..   0.140] |           0 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    0.142 [   0.136..   0.156] |    6.864 [   6.685..   8.610] |    10682822 |      171259
  16 MiB dense  private-anon           | nothing written |    0.009 [   0.008..   0.012] |    0.132 [   0.098..   0.151] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.150 [   0.143..   0.153] |    0.782 [   0.760..   0.804] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    2.493 [   2.470..   2.513] |    8.246 [   8.179..   8.441] |    16777216 |         262
  16 MiB sparse shared-anon            | nothing written |    0.006 [   0.006..   0.011] |    0.089 [   0.083..   0.102] |           0 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    0.007 [   0.007..   0.007] |    0.398 [   0.374..   0.405] |       10378 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.006] |    0.086 [   0.073..   0.117] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.006 [   0.005..   0.006] |    0.288 [   0.284..   0.296] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    2.225 [   2.050..   2.413] |    2.656 [   2.501..   2.679] |      167936 |         262
  16 MiB sparse shared-anon (unforked) | nothing written |    0.074 [   0.072..   0.090] |    0.100 [   0.084..   0.122] |           0 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.074 [   0.074..   0.075] |    0.416 [   0.371..   0.427] |        9640 |       10862
 256 MiB dense  shared-anon            | nothing written |    0.013 [   0.013..   0.013] |    0.157 [   0.139..   0.180] |           0 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |    2.767 [   2.714..   2.813] |  118.278 [ 116.847.. 120.777] |   169645357 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.011 [   0.011..   0.012] |    0.161 [   0.141..   0.212] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.806 [   2.793..   2.938] |    9.594 [   9.369..  11.369] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  146.841 [ 144.042.. 148.646] |  164.756 [ 161.364.. 169.212] |   268435456 |         262
 256 MiB sparse shared-anon            | nothing written |    0.008 [   0.006..   0.012] |    0.127 [   0.085..   0.168] |           0 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |    0.009 [   0.008..   0.010] |    1.037 [   1.011..   1.122] |       73255 |       50655
 256 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.010] |    0.087 [   0.080..   0.117] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.008 [   0.007..   0.009] |    1.122 [   1.048..   1.155] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  150.193 [ 146.122.. 157.671] |   75.474 [  68.547..  88.365] |     2686976 |         262
 256 MiB sparse shared-anon (unforked) | nothing written |    1.345 [   1.325..   1.451] |    0.257 [   0.248..   0.284] |           0 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    1.370 [   1.350..   1.390] |    1.202 [   1.195..   1.316] |       69607 |      110228
1024 MiB dense  shared-anon            | nothing written |    0.014 [   0.013..   0.015] |    0.157 [   0.125..   0.172] |           0 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |   12.012 [  11.828..  12.808] |  472.206 [ 470.607.. 475.447] |   677381122 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.012 [   0.011..   0.012] |    0.156 [   0.122..   0.199] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.452 [  12.277..  12.824] |   28.116 [  27.234..  46.466] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  571.930 [ 567.768.. 584.739] |  651.839 [ 644.914.. 689.335] |  1073741824 |         262
1024 MiB sparse shared-anon            | nothing written |    0.007 [   0.006..   0.012] |    0.111 [   0.092..   0.607] |           0 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |    0.015 [   0.015..   0.015] |    3.522 [   3.453..   4.091] |      278194 |      194588
1024 MiB sparse private-anon           | nothing written |    0.006 [   0.006..   0.010] |    0.094 [   0.084..   0.103] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.013 [   0.013..   0.014] |    3.547 [   3.505..   3.621] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  576.331 [ 569.499.. 589.615] |  282.962 [ 277.778.. 286.649] |    10739712 |         262
EXIT=0
```

</details>

<details>
<summary>After (`ff57eff2`) — run 2 (`2026-12-02T02:41:50Z`)</summary>

```text
##### after run 2 2026-12-02T02:41:50Z
 02:41:50 up 6 days,  4:26,  7 users,  load average: 6.12, 8.95, 11.98
    Finished `bench` profile [optimized] target(s) in 0.08s
     Running benches/snapshot_delta_bench.rs (target/release/build/rvisor-warden-snapshot/e89e16bff6f0013b/out/snapshot_delta_bench-e89e16bff6f0013b)
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   21.130 [  21.060..  21.439] |    16777638 |      4096 |    0.364 [   0.353..   0.369] |   21.494 [  21.429..  21.808]
  16 MiB dense  private-anon           |    0.051 [   0.046..   0.088] |         246 |         0 |    4.052 [   4.045..   4.483] |    4.102 [   4.092..   4.571]
  16 MiB sparse shared-anon            |    8.403 [   8.334..   8.885] |      172119 |      4096 |    0.004 [   0.004..   0.006] |    8.407 [   8.338..   8.889]
  16 MiB sparse private-anon           |    0.043 [   0.042..   0.062] |         246 |         0 |    0.164 [   0.158..   0.432] |    0.208 [   0.202..   0.494]
  16 MiB sparse shared-anon (unforked) |    0.382 [   0.364..   0.796] |      176668 |       656 |    0.006 [   0.005..   0.007] |    0.387 [   0.370..   0.803]
  16 MiB alloc_extent (cal)            |    1.448 [   1.258..   8.220] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  295.534 [ 294.326.. 297.695] |   268437858 |     65536 |    5.862 [   5.840..   5.915] |  301.375 [ 300.177.. 303.610]
 256 MiB dense  private-anon           |    0.082 [   0.077..   0.097] |         246 |         0 |   85.591 [  81.795..  89.496] |   85.668 [  81.892..  89.588]
 256 MiB sparse shared-anon            |  261.794 [ 261.092.. 285.552] |     2748663 |     65536 |    0.060 [   0.060..   0.063] |  261.854 [ 261.152.. 285.614]
 256 MiB sparse private-anon           |    0.044 [   0.043..   0.074] |         246 |         0 |    6.475 [   6.379..   7.690] |    6.520 [   6.422..   7.763]
 256 MiB sparse shared-anon (unforked) |   13.561 [  13.505..  15.255] |     2823220 |     10496 |    0.174 [   0.172..   0.196] |   13.736 [  13.677..  15.430]
 256 MiB alloc_extent (cal)            |  243.163 [ 240.729.. 247.063] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            | 1201.126 [1192.035..1212.559] |  1073750724 |    262144 |   23.415 [  23.196..  23.571] | 1224.696 [1215.284..1235.975]
1024 MiB dense  private-anon           |    0.088 [   0.084..   0.128] |         246 |         0 |  438.014 [ 434.142..1013.607] |  438.102 [ 434.229..1013.735]
1024 MiB sparse shared-anon            | 1073.996 [1064.174..1079.625] |    10985408 |    262144 |    0.241 [   0.239..   0.254] | 1074.250 [1064.413..1079.865]
1024 MiB sparse private-anon           |    0.049 [   0.046..   0.097] |         246 |         0 |   27.802 [  27.205..  54.989] |   27.851 [  27.251..  55.086]
1024 MiB alloc_extent (cal)            | 1011.096 [ 996.941..1034.902] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    5.441 [   5.376..   5.501] |    8.053 [   7.918..   8.137] |    16777216 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    5.160 [   5.144..   5.177] |    8.612 [   8.497..   8.647] |    16777510 |      171259
  16 MiB dense  private-anon           | nothing written |    0.006 [   0.006..   0.011] |    0.114 [   0.106..   0.920] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.145 [   0.142..   0.153] |    0.737 [   0.734..   1.467] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    2.446 [   2.257..   2.485] |    8.122 [   7.958..  10.666] |    16777216 |         262
  16 MiB sparse shared-anon            | nothing written |    8.520 [   8.471..   8.603] |    2.179 [   2.136..   2.254] |      167936 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    8.414 [   8.321..   8.416] |    2.351 [   2.320..   2.374] |      171144 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.004..   0.006] |    0.086 [   0.069..   0.092] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.006] |    0.292 [   0.286..   0.311] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    2.112 [   2.047..   2.161] |    2.394 [   2.364..   7.205] |      167936 |         262
  16 MiB sparse shared-anon (unforked) | nothing written |    0.188 [   0.185..   0.256] |    0.377 [   0.361..   0.399] |      167936 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.185 [   0.184..   0.209] |    0.633 [   0.622..   0.775] |      170775 |       10862
 256 MiB dense  shared-anon            | nothing written |  153.266 [ 150.860.. 154.727] |  162.041 [ 160.731.. 165.825] |   268435456 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |  152.998 [ 150.544.. 155.905] |  167.119 [ 165.616.. 172.722] |   268438737 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.011 [   0.010..   0.011] |    0.169 [   0.158..   5.375] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.837 [   2.813..   2.897] |    6.786 [   6.411..  13.449] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  148.389 [ 146.847.. 148.924] |  169.035 [ 163.334.. 173.396] |   268435456 |         262
 256 MiB sparse shared-anon            | nothing written |  147.904 [ 145.649.. 148.157] |   68.981 [  67.057..  69.737] |     2686976 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |  146.415 [ 143.493.. 147.778] |   68.818 [  68.365..  72.583] |     2709838 |       50655
 256 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.008] |    0.111 [   0.080..   0.112] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.007 [   0.007..   0.010] |    1.095 [   1.024..   1.177] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  146.355 [ 145.086.. 148.104] |   71.564 [  68.609..  74.803] |     2686976 |         262
 256 MiB sparse shared-anon (unforked) | nothing written |    6.735 [   6.684..   6.807] |   11.101 [  11.059..  11.365] |     2686976 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    6.726 [   6.664..   6.738] |   11.876 [  11.862..  11.987] |     2708226 |      110228
1024 MiB dense  shared-anon            | nothing written |  577.362 [ 574.242.. 580.970] |  635.178 [ 633.656.. 645.553] |  1073741824 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |  576.835 [ 572.179.. 582.071] |  661.003 [ 655.739.. 664.157] |  1073750596 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.011 [   0.010..   0.012] |    0.169 [   0.146..   0.672] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.024 [  11.955..  12.148] |   31.479 [  26.975..  36.272] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  574.872 [ 571.833.. 580.100] |  650.498 [ 645.975.. 652.781] |  1073741824 |         262
1024 MiB sparse shared-anon            | nothing written |  580.924 [ 574.639.. 584.553] |  270.603 [ 269.989.. 280.362] |    10739712 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |  577.039 [ 569.915.. 585.551] |  274.893 [ 265.211.. 295.438] |    10823580 |      194588
1024 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.010] |    0.092 [   0.090..   0.154] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.013 [   0.013..   0.014] |    3.643 [   3.495..   3.842] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  580.657 [ 573.767.. 590.514] |  311.886 [ 291.659.. 315.135] |    10739712 |         262
EXIT=0
```

</details>

<details>
<summary>Before (`1d5c9dfa`) — run 3 (`2026-12-02T02:44:23Z`)</summary>

```text
##### before run 3 2026-12-02T02:44:23Z
 02:44:23 up 6 days,  4:28,  7 users,  load average: 5.11, 7.34, 10.89
    Finished `bench` profile [optimized] target(s) in 0.07s
     Running benches/snapshot_delta_bench.rs (target/release/build/rvisor-warden-snapshot/e89e16bff6f0013b/out/snapshot_delta_bench-e89e16bff6f0013b)
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |    0.063 [   0.060..   0.087] |         262 |         0 |    4.867 [   4.530..  17.915] |    4.930 [   4.596..  18.001]
  16 MiB dense  private-anon           |    0.054 [   0.053..   0.085] |         246 |         0 |    4.592 [   4.253..   7.074] |    4.647 [   4.307..   7.135]
  16 MiB sparse shared-anon            |    0.048 [   0.045..   0.087] |         262 |         0 |    0.213 [   0.202..   0.558] |    0.261 [   0.247..   0.645]
  16 MiB sparse private-anon           |    0.044 [   0.043..   0.047] |         246 |         0 |    0.174 [   0.169..   0.443] |    0.217 [   0.213..   0.490]
  16 MiB sparse shared-anon (unforked) |    0.112 [   0.106..   0.149] |        4061 |         0 |    0.228 [   0.204..   0.493] |    0.351 [   0.311..   0.642]
  16 MiB alloc_extent (cal)            |   14.822 [   8.329..  15.466] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |    0.095 [   0.089..   0.118] |         262 |         0 |  225.735 [ 206.092.. 299.768] |  225.830 [ 206.203.. 299.886]
 256 MiB dense  private-anon           |    0.085 [   0.082..   0.104] |         246 |         0 |  166.231 [  85.021.. 182.839] |  166.331 [  85.126.. 182.924]
 256 MiB sparse shared-anon            |    0.053 [   0.047..   0.118] |         262 |         0 |    7.359 [   7.087..   9.551] |    7.411 [   7.135..   9.668]
 256 MiB sparse private-anon           |    0.054 [   0.049..   0.091] |         246 |         0 |    6.921 [   6.910..   9.291] |    6.975 [   6.960..   9.383]
 256 MiB sparse shared-anon (unforked) |    0.917 [   0.899..   1.043] |       61871 |         0 |    7.090 [   6.943..   8.742] |    8.017 [   7.842..   9.786]
 256 MiB alloc_extent (cal)            |  239.829 [ 238.646.. 242.164] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |    0.099 [   0.090..   0.116] |         262 |         0 |  452.570 [ 447.005..1075.815] |  452.669 [ 447.094..1075.931]
1024 MiB dense  private-anon           |    0.089 [   0.083..   0.122] |         246 |         0 |  450.522 [ 439.350.. 475.603] |  450.607 [ 439.440.. 475.719]
1024 MiB sparse shared-anon            |    0.058 [   0.048..   0.120] |         262 |         0 |   29.616 [  28.820..  37.300] |   29.674 [  28.868..  37.420]
1024 MiB sparse private-anon           |    0.057 [   0.049..   0.096] |         246 |         0 |   29.041 [  28.641..  32.981] |   29.104 [  28.696..  33.077]
1024 MiB alloc_extent (cal)            | 1016.949 [ 967.959..1036.451] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    0.011 [   0.010..   0.011] |    0.121 [   0.115..   0.134] |           0 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    0.140 [   0.139..   0.149] |    6.923 [   6.787..   6.975] |    10682822 |      171259
  16 MiB dense  private-anon           | nothing written |    0.007 [   0.007..   0.010] |    0.117 [   0.111..   0.143] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.143 [   0.141..   0.160] |    0.773 [   0.739..   0.776] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    2.690 [   2.599..   2.825] |    8.398 [   8.330..   8.560] |    16777216 |         262
  16 MiB sparse shared-anon            | nothing written |    0.006 [   0.006..   0.009] |    0.088 [   0.083..   0.104] |           0 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    0.007 [   0.007..   0.008] |    0.355 [   0.344..   0.364] |       10378 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.005] |    0.081 [   0.069..   0.084] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.006 [   0.005..   0.006] |    0.295 [   0.284..   0.311] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    2.150 [   2.141..   2.323] |    2.413 [   2.379..   2.428] |      167936 |         262
  16 MiB sparse shared-anon (unforked) | nothing written |    0.071 [   0.070..   0.102] |    0.101 [   0.081..   0.103] |           0 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.073 [   0.072..   0.093] |    0.408 [   0.369..   0.419] |        9640 |       10862
 256 MiB dense  shared-anon            | nothing written |    0.012 [   0.011..   0.016] |    0.166 [   0.162..   0.209] |           0 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |    2.872 [   2.777..   3.883] |  132.031 [ 118.866.. 140.632] |   169645357 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.012 [   0.011..   0.014] |    0.160 [   0.137..   0.180] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.895 [   2.785..   3.100] |   10.060 [   7.015..  11.598] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  148.538 [ 147.811.. 150.140] |  164.765 [ 163.686.. 169.597] |   268435456 |         262
 256 MiB sparse shared-anon            | nothing written |    0.006 [   0.006..   0.011] |    0.092 [   0.086..   0.133] |           0 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |    0.009 [   0.008..   0.009] |    1.066 [   1.034..   1.142] |       73255 |       50655
 256 MiB sparse private-anon           | nothing written |    0.007 [   0.005..   0.011] |    0.102 [   0.083..   0.132] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.008 [   0.007..   0.009] |    1.149 [   1.083..   1.212] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  147.682 [ 145.989.. 150.616] |   71.814 [  68.410..  75.173] |     2686976 |         262
 256 MiB sparse shared-anon (unforked) | nothing written |    1.348 [   1.333..   1.390] |    0.252 [   0.242..   0.280] |           0 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    1.406 [   1.398..   1.449] |    1.229 [   1.190..   1.321] |       69607 |      110228
1024 MiB dense  shared-anon            | nothing written |    0.012 [   0.012..   0.013] |    0.166 [   0.154..   0.210] |           0 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |   12.039 [  11.940..  12.224] |  460.691 [ 459.995.. 466.297] |   677381122 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.011 [   0.011..   0.012] |    0.166 [   0.144..   0.184] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.327 [  11.974..  12.852] |   27.946 [  27.688..  37.583] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  581.491 [ 568.024.. 587.422] |  678.031 [ 665.643.. 685.519] |  1073741824 |         262
1024 MiB sparse shared-anon            | nothing written |    0.012 [   0.007..   0.013] |    0.118 [   0.092..   0.129] |           0 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |    0.015 [   0.014..   0.016] |    3.656 [   3.573..   3.737] |      278194 |      194588
1024 MiB sparse private-anon           | nothing written |    0.011 [   0.006..   0.012] |    0.121 [   0.094..   0.133] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.014 [   0.014..   0.016] |    3.660 [   3.585..   3.805] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  586.709 [ 584.089.. 597.189] |  294.007 [ 284.996.. 299.833] |    10739712 |         262
EXIT=0
```

</details>

<details>
<summary>After (`ff57eff2`) — run 3 (`2026-12-02T02:45:46Z`)</summary>

```text
##### after run 3 2026-12-02T02:45:46Z
 02:45:46 up 6 days,  4:30,  7 users,  load average: 4.50, 6.67, 10.37
    Finished `bench` profile [optimized] target(s) in 0.05s
     Running benches/snapshot_delta_bench.rs (target/release/build/rvisor-warden-snapshot/e89e16bff6f0013b/out/snapshot_delta_bench-e89e16bff6f0013b)
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   22.102 [  21.490..  23.001] |    16777638 |      4096 |    0.375 [   0.366..   0.379] |   22.478 [  21.857..  23.380]
  16 MiB dense  private-anon           |    0.054 [   0.053..   0.089] |         246 |         0 |    4.212 [   4.173..   4.917] |    4.269 [   4.226..   5.006]
  16 MiB sparse shared-anon            |    8.713 [   8.623..  12.142] |      172119 |      4096 |    0.004 [   0.004..   0.005] |    8.717 [   8.627..  12.147]
  16 MiB sparse private-anon           |    0.047 [   0.044..   0.063] |         246 |         0 |    0.172 [   0.166..   0.477] |    0.222 [   0.209..   0.540]
  16 MiB sparse shared-anon (unforked) |    0.393 [   0.368..   0.874] |      176668 |       656 |    0.006 [   0.005..   0.007] |    0.399 [   0.374..   0.882]
  16 MiB alloc_extent (cal)            |    1.985 [   1.632..   8.999] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  297.194 [ 295.128.. 310.064] |   268437858 |     65536 |    5.847 [   5.805..   5.983] |  303.177 [ 300.934.. 315.876]
 256 MiB dense  private-anon           |    0.087 [   0.083..   0.093] |         246 |         0 |   84.045 [  82.246..  88.461] |   84.130 [  82.334..  88.554]
 256 MiB sparse shared-anon            |  267.586 [ 262.569.. 268.527] |     2748663 |     65536 |    0.062 [   0.061..   0.063] |  267.648 [ 262.632.. 268.589]
 256 MiB sparse private-anon           |    0.051 [   0.048..   0.094] |         246 |         0 |    6.963 [   6.901..   8.699] |    7.014 [   6.950..   8.793]
 256 MiB sparse shared-anon (unforked) |   14.343 [  14.309..  23.933] |     2823220 |     10496 |    0.196 [   0.195..   0.225] |   14.538 [  14.504..  24.157]
 256 MiB alloc_extent (cal)            |  245.859 [ 233.079.. 250.557] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            | 1198.408 [1189.675..1211.273] |  1073750724 |    262144 |   23.606 [  23.187..  23.723] | 1222.131 [1213.281..1234.460]
1024 MiB dense  private-anon           |    0.086 [   0.085..   0.135] |         246 |         0 |  334.696 [ 329.975.. 344.393] |  334.783 [ 330.060.. 344.479]
1024 MiB sparse shared-anon            | 1049.273 [1036.897..1067.277] |    10985408 |    262144 |    0.255 [   0.239..   0.261] | 1049.516 [1037.136..1067.538]
1024 MiB sparse private-anon           |    0.054 [   0.051..   0.095] |         246 |         0 |   29.356 [  28.691..  41.699] |   29.409 [  28.743..  41.795]
1024 MiB alloc_extent (cal)            |  979.203 [ 967.502.. 992.529] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    5.587 [   5.572..   5.624] |    8.334 [   8.195..   8.497] |    16777216 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    5.309 [   5.228..   5.436] |    9.043 [   8.837..  11.120] |    16777510 |      171259
  16 MiB dense  private-anon           | nothing written |    0.007 [   0.006..   0.010] |    0.114 [   0.111..   0.167] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.148 [   0.142..   0.165] |    0.751 [   0.746..   0.791] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    2.508 [   2.376..   2.577] |    8.131 [   8.065..   9.158] |    16777216 |         262
  16 MiB sparse shared-anon            | nothing written |    8.719 [   8.701..   8.738] |    2.115 [   2.098..   2.222] |      167936 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    8.742 [   8.670..   8.822] |    2.373 [   2.355..   2.434] |      171144 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.005..   0.006] |    0.086 [   0.071..   0.092] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.006] |    0.318 [   0.292..   0.374] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    2.217 [   2.107..   2.359] |    2.329 [   2.231..   2.454] |      167936 |         262
  16 MiB sparse shared-anon (unforked) | nothing written |    0.187 [   0.186..   0.220] |    0.390 [   0.368..   0.501] |      167936 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.189 [   0.185..   0.279] |    0.642 [   0.630..   0.702] |      170775 |       10862
 256 MiB dense  shared-anon            | nothing written |  154.758 [ 153.917.. 155.312] |  165.719 [ 162.677.. 170.209] |   268435456 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |  152.436 [ 152.024.. 155.644] |  169.124 [ 168.144.. 172.855] |   268438737 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.011 [   0.010..   0.011] |    0.137 [   0.118..   0.174] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.856 [   2.845..   2.860] |    6.905 [   6.629..  10.759] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  148.556 [ 147.240.. 149.414] |  165.631 [ 163.024.. 172.179] |   268435456 |         262
 256 MiB sparse shared-anon            | nothing written |  152.586 [ 148.956.. 153.307] |   72.762 [  70.328..  74.651] |     2686976 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |  150.449 [ 149.119.. 151.468] |   71.727 [  71.548..  74.001] |     2709838 |       50655
 256 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.010] |    0.098 [   0.082..   0.118] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.008 [   0.007..   0.008] |    1.169 [   1.087..   1.187] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  147.996 [ 145.912.. 150.127] |   78.485 [  70.940..  82.925] |     2686976 |         262
 256 MiB sparse shared-anon (unforked) | nothing written |    7.100 [   6.920..   7.266] |   11.823 [  11.436..  12.362] |     2686976 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    7.240 [   6.812..   7.684] |   12.457 [  12.243..  19.183] |     2708226 |      110228
1024 MiB dense  shared-anon            | nothing written |  596.444 [ 593.196.. 600.262] |  651.171 [ 646.370.. 658.233] |  1073741824 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |  590.862 [ 582.303.. 605.444] |  671.424 [ 666.620.. 693.828] |  1073750596 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.011 [   0.010..   0.011] |    0.174 [   0.153..   0.216] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   11.921 [  11.891..  12.000] |   27.573 [  27.014..  38.071] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  572.460 [ 569.393.. 574.394] |  656.872 [ 650.567.. 663.160] |  1073741824 |         262
1024 MiB sparse shared-anon            | nothing written |  562.578 [ 559.817.. 568.668] |  264.381 [ 259.329.. 265.418] |    10739712 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |  565.955 [ 559.035.. 568.102] |  269.396 [ 262.764.. 272.450] |    10823580 |      194588
1024 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.025] |    0.099 [   0.097..   0.154] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.013 [   0.013..   0.016] |    3.713 [   3.656..   6.089] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  585.886 [ 580.474.. 587.672] |  288.825 [ 279.906.. 298.962] |    10739712 |         262
EXIT=0
```

</details>

### What was not run

- End-to-end restore of a sandbox holding a shared anonymous mapping on the Linux host backend (demand-zero host memory rather than `BenchHost::alloc_region`).
- `1024 MiB` unforked sparse (`snapshot_delta_bench` runs unforked sparse only at `16 MiB` and `256 MiB`).
- Warm-cache restores (`BlobProfile` preload), multi-step delta chains beyond the first delta after restore, and `filter_false_dirty = false`.
- An unloaded or dedicated bare-metal Linux host (all six runs ran on a shared KVM guest under load `4.50`–`14.65`), `arm64` Linux, or any comparator (`runsc` / native Linux).



## Bulk fetch size and sparse page-in on a full snapshot

Three consecutive optimized runs at `3127044c` on a shared Intel Xeon 6975P-C,
x86-64 Linux 7.0.0-1017-aws, Ubuntu 24.04.5, rustc 1.100.0. Run
`cargo bench -p rvisor-warden-snapshot --bench snapshot_s3_nvme_sweep` with
`RVISOR_BENCH_NVME_DIR` pointing at the local SSD and the default 64 MiB working set.
Each restore starts with a fresh guest address space. The local filesystem page
cache can be warm. MockS3 runs on loopback. This harness uses a stand-in
platform. AWS S3, the worker pager, a real guest, and GPU restore were outside
these runs.

A 16 MiB sequential scan took 64, 4, and 2 blob range reads at 256 KiB, 4 MiB,
and 8 MiB respectively, always fetching exactly the bytes touched. The 4 MiB
and 8 MiB MockS3 times overlap across runs. On local SSD the 256 KiB row was
the fastest of those three in each run.

The scattered workload made 256 reads of 4 KiB across 48 MiB, touching 248
distinct pages (992 KiB). The maximum 8 MiB page-in batch fetched 179.25 times
the distinct touched bytes and its local p95 was 2.55–2.72 ms. With a 256 KiB
batch the same requests cost 37.85 times the touched bytes and 84–95 µs at p95.
These counters measure bytes returned to Warden by the blob store. A fault
starts a forward read in its extent, so a later miss can read overlapping data.
A shared, blob-aligned fetch into the worker cache could have different costs.
Use the dense results for bulk batching and measure that cache behavior
independently of guest population before choosing a fault policy.

Raw output for the fetch-size sweep follows, in run order.

```text
--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    |       256 |   1.00x |          6.58 ms |         63.40 ms |                —
256 KiB / 64p   |        64 |   1.00x |          5.76 ms |         23.48 ms |                —
512 KiB / 128p  |        32 |   1.00x |          4.74 ms |         20.44 ms |                —
1 MiB / 256p    |        16 |   1.00x |          5.29 ms |         18.29 ms |                —
4 MiB / 1024p   |         4 |   1.00x |          6.58 ms |         15.87 ms |                —
8 MiB / 2048p   |         2 |   1.00x |          7.57 ms |         25.06 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp | LocalDirStore        | MockS3               | AWS S3
----------------+-----------+---------+----------------------+----------------------+---------------------
64 KiB / 16p    |       219 |  14.10x |    20.2 /    23.8 us |   214.1 /   303.5 us | —
256 KiB / 64p   |       149 |  37.85x |    55.2 /    83.9 us |   325.8 /   545.6 us | —
512 KiB / 128p  |       109 |  54.77x |     5.0 /   172.9 us |     5.9 /   847.2 us | —
1 MiB / 256p    |        78 |  75.44x |     4.9 /   352.5 us |     5.3 /  1518.0 us | —
4 MiB / 1024p   |        40 | 125.04x |     4.5 /  1431.1 us |     4.7 /  3725.8 us | —
8 MiB / 2048p   |        28 | 179.25x |     4.5 /  2550.2 us |     4.6 /  4864.5 us | —
```

```text
--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    |       256 |   1.00x |          6.57 ms |         64.02 ms |                —
256 KiB / 64p   |        64 |   1.00x |          5.51 ms |         21.42 ms |                —
512 KiB / 128p  |        32 |   1.00x |          5.98 ms |         18.24 ms |                —
1 MiB / 256p    |        16 |   1.00x |          6.02 ms |         17.00 ms |                —
4 MiB / 1024p   |         4 |   1.00x |          6.46 ms |         15.90 ms |                —
8 MiB / 2048p   |         2 |   1.00x |          7.36 ms |         15.80 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp | LocalDirStore        | MockS3               | AWS S3
----------------+-----------+---------+----------------------+----------------------+---------------------
64 KiB / 16p    |       219 |  14.10x |    21.6 /    25.5 us |   164.7 /   247.4 us | —
256 KiB / 64p   |       149 |  37.85x |    55.8 /    93.4 us |   294.8 /   586.5 us | —
512 KiB / 128p  |       109 |  54.77x |     5.1 /   178.1 us |     5.8 /   550.5 us | —
1 MiB / 256p    |        78 |  75.44x |     4.7 /   360.7 us |     5.2 /  1223.8 us | —
4 MiB / 1024p   |        40 | 125.04x |     4.4 /  1535.8 us |     4.8 /  3444.2 us | —
8 MiB / 2048p   |        28 | 179.25x |     4.5 /  2605.7 us |     4.6 /  5063.4 us | —
```

```text
--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    |       256 |   1.00x |          6.72 ms |         46.94 ms |                —
256 KiB / 64p   |        64 |   1.00x |          6.11 ms |         23.72 ms |                —
512 KiB / 128p  |        32 |   1.00x |          5.19 ms |         16.65 ms |                —
1 MiB / 256p    |        16 |   1.00x |          5.77 ms |         15.53 ms |                —
4 MiB / 1024p   |         4 |   1.00x |          6.65 ms |         15.26 ms |                —
8 MiB / 2048p   |         2 |   1.00x |          7.87 ms |         14.09 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---
fetch_unit      | BlobReads | ReadAmp | LocalDirStore        | MockS3               | AWS S3
----------------+-----------+---------+----------------------+----------------------+---------------------
64 KiB / 16p    |       219 |  14.10x |    21.5 /    26.3 us |   161.8 /   186.9 us | —
256 KiB / 64p   |       149 |  37.85x |    66.2 /    95.1 us |   281.4 /   546.0 us | —
512 KiB / 128p  |       109 |  54.77x |     5.2 /   180.3 us |     5.5 /   525.7 us | —
1 MiB / 256p    |        78 |  75.44x |     4.9 /   367.0 us |     5.1 /  1198.6 us | —
4 MiB / 1024p   |        40 | 125.04x |     4.5 /  1511.1 us |     4.6 /  3464.8 us | —
8 MiB / 2048p   |        28 | 179.25x |     4.6 /  2721.3 us |     4.5 /  5164.7 us | —
```


## Shared anonymous memory: no copy of unchanged pages inside the stop (#1744)

Before this change capture copied every page of every shared anonymous mapping (`MAP_SHARED | MAP_ANONYMOUS`) into heap buffers inside the stop, on every snapshot, and a delta read all of them again to compare. The change: a `Stop` or `Move` snapshot, which keeps the world stopped through commit, pins the extents and copies nothing; a live delta copies only the pages that the dirty set and the lineage cannot prove unchanged; restore records the extent of each restored page and leaves it clean. This section compares `snapshot_delta_bench` Sections 6 and 6b before and after, in one session on one host.

### Commits, command, toolchain, and machine

- **After:** commit `652dfb82` (branch `kernel/shared-anon-stw`: the change merged with `main` at `565ec744`). The tree that was built was checked file by file against that commit.
- **Before:** commit `ce6a92e0` (branch `kernel/shared-anon-stw-bench-base`: `main` at `565ec744`, plus only `crates/rvisor-warden-snapshot/benches/snapshot_delta_bench.rs` from `652dfb82` without the line `stop_opts.world_stays_stopped_through_commit = true;`, an option that does not exist before the change).
- **What differs between the two sides:** the change itself (`crates/rvisor-warden-snapshot/src/capture.rs`, `src/restore.rs`, `crates/rvisor-kernel-frames/src/pool.rs`, one line of `crates/rvisor-warden/src/snapshot.rs` that the benchmark does not link) and that one line of the benchmark. Everything else, including `Cargo.lock` (the committed one on both sides), is the same.
- **Command (in each checkout):**
  `cargo bench -p rvisor-warden-snapshot --bench snapshot_delta_bench -- shared-anon`
  Each checkout built its bench binary once beforehand, then the two binaries ran back to back for three rounds alternating before, after. All six runs exited `0`.
- **Toolchain and build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`optimized`).
- **Machine:** Intel Xeon 6975P-C (1 socket, 96 cores / 192 threads, `x86_64`, KVM full virtualization), 371 GiB RAM (`389779200 kB` `MemTotal`, no swap), Ubuntu 24.04.5 LTS, `Linux 7.0.0-1017-aws x86_64`, temporary directory (`/tmp`) on `ext4`. Shared host under load from other builds and tests during all six runs.

### Load (`/proc/loadavg`, 1, 5 and 15 minutes) per run

| Run | Finished (UTC) | Load before | Load after | Exit |
|---|---|---|---|---|
| Before run 1 | `2026-12-02T06:38:27Z` | `8.67 11.96 11.25` | `6.89 11.12 11.19` | `0` |
| After run 1 | `2026-12-02T06:40:37Z` | `6.89 11.12 11.19` | `10.11 12.15 11.64` | `0` |
| Before run 2 | `2026-12-02T06:43:22Z` | `10.11 12.15 11.64` | `4.61 8.90 10.48` | `0` |
| After run 2 | `2026-12-02T06:45:31Z` | `4.61 8.90 10.48` | `10.36 9.23 10.36` | `0` |
| Before run 3 | `2026-12-02T06:48:28Z` | `10.36 9.23 10.36` | `8.05 9.45 10.33` | `0` |
| After run 3 | `2026-12-02T06:50:42Z` | `8.05 9.45 10.33` | `6.72 8.38 9.82` | `0` |

### Rows and columns

The cases and columns are those of "Shared anonymous memory across a restore (#1726)" above, with these additions in Section 6b:

- **`shared-anon (live)`** now also has a `1% rewritten` workload: a fresh sandbox, a full snapshot, 1 % of the pages rewritten, then the timed live delta.
- **`shared-anon (stop)`**, workload `full (stop)`: a fresh fork-shaped sandbox and one full snapshot taken the way `Stop` takes it (`prepare_snapshot_stopped`, the world kept stopped through `commit_to_store`). `STW Pause` is the capture phase and `Commit` the commit phase; the guest is stopped for both, so their sum is the stop a `Stop` or `Move` costs.

In the summary tables below each cell is the median of the three runs' medians with the lowest and highest of the three in brackets, and a row is called `faster` or `slower` only when the gap between the two medians is wider than the wider of the two spreads; otherwise `undecided`. Byte counts were identical in all three runs of a side.

### Section 6b: delta and stop snapshots, before and after

| case | workload | stop, ms: before | after | | commit, ms: before | after | | bytes read: before | after | bytes written: before | after |
|---|---|---:|---:|---|---:|---:|---|---:|---:|---:|---:|
| 16 MiB dense  shared-anon | nothing written | 3.198 (3.177 .. 3.211) | 0.130 (0.127 .. 0.131) | faster | 3.416 (3.400 .. 3.437) | 0.280 (0.265 .. 0.300) | faster | 16777216 | 0 | 262 | 262 |
| 16 MiB dense  shared-anon | 1% rewritten | 3.176 (3.164 .. 3.199) | 0.178 (0.177 .. 0.179) | faster | 3.731 (3.728 .. 3.750) | 0.637 (0.609 .. 0.645) | faster | 16777510 | 168230 | 171259 | 171259 |
| 16 MiB dense  shared-anon (live) | nothing written | 1.761 (1.756 .. 1.769) | 0.082 (0.081 .. 0.092) | faster | 3.430 (3.384 .. 5.873) | 0.241 (0.240 .. 0.242) | faster | 16777216 | 0 | 262 | 262 |
| 16 MiB dense  shared-anon (live) | 1% rewritten | 1.746 (1.745 .. 1.750) | 0.138 (0.136 .. 0.149) | faster | 5.840 (3.800 .. 7.304) | 0.625 (0.622 .. 0.641) | faster | 16777510 | 168230 | 171259 | 171259 |
| 16 MiB dense  shared-anon (stop) | full (stop) | 4.407 (4.380 .. 4.415) | 0.239 (0.235 .. 0.241) | faster | 12.836 (12.550 .. 17.027) | 10.540 (10.535 .. 15.134) | undecided | 0 | 0 | 16777638 | 16777638 |
| 16 MiB sparse shared-anon | nothing written | 4.138 (4.089 .. 4.141) | 0.079 (0.078 .. 0.081) | faster | 1.500 (1.467 .. 1.526) | 0.277 (0.258 .. 0.297) | faster | 167936 | 0 | 262 | 262 |
| 16 MiB sparse shared-anon | 1% rewritten | 4.113 (4.111 .. 4.149) | 0.083 (0.081 .. 0.109) | faster | 1.609 (1.594 .. 1.627) | 0.381 (0.379 .. 0.392) | faster | 171144 | 7304 | 7432 | 7432 |
| 16 MiB sparse shared-anon (live) | nothing written | 1.750 (1.744 .. 1.801) | 0.085 (0.083 .. 0.087) | faster | 1.625 (1.623 .. 3.652) | 0.244 (0.229 .. 0.257) | undecided | 167936 | 0 | 262 | 262 |
| 16 MiB sparse shared-anon (live) | 1% rewritten | 1.726 (1.715 .. 1.792) | 0.090 (0.090 .. 0.093) | faster | 1.774 (1.757 .. 3.061) | 0.370 (0.366 .. 0.373) | faster | 171144 | 7304 | 7432 | 7432 |
| 16 MiB sparse shared-anon (stop) | full (stop) | 4.143 (4.111 .. 4.174) | 0.013 (0.012 .. 0.014) | faster | 3.598 (3.168 .. 5.938) | 3.430 (3.414 .. 3.477) | undecided | 0 | 0 | 172119 | 172119 |
| 16 MiB sparse shared-anon (unforked) | nothing written | 0.266 (0.245 .. 0.272) | 0.061 (0.060 .. 0.063) | faster | 0.375 (0.369 .. 1.661) | 0.121 (0.119 .. 2.272) | undecided | 167936 | 0 | 4061 | 4061 |
| 16 MiB sparse shared-anon (unforked) | 1% rewritten | 0.252 (0.245 .. 0.256) | 0.062 (0.058 .. 0.064) | faster | 1.516 (0.489 .. 2.453) | 0.218 (0.201 .. 0.224) | undecided | 170775 | 6935 | 10862 | 10862 |
| 256 MiB dense  shared-anon | nothing written | 113.784 (113.331 .. 116.917) | 3.564 (3.125 .. 3.623) | faster | 100.242 (97.383 .. 100.354) | 5.353 (4.991 .. 5.405) | faster | 268435456 | 0 | 262 | 262 |
| 256 MiB dense  shared-anon | 1% rewritten | 113.331 (111.237 .. 114.782) | 5.675 (5.277 .. 5.797) | faster | 104.754 (100.435 .. 105.170) | 9.552 (9.393 .. 9.892) | faster | 268438737 | 2690257 | 2735662 | 2735662 |
| 256 MiB dense  shared-anon (live) | nothing written | 104.384 (100.268 .. 109.552) | 4.677 (4.405 .. 5.699) | faster | 95.868 (93.989 .. 190.985) | 5.108 (4.952 .. 5.251) | undecided | 268435456 | 0 | 262 | 262 |
| 256 MiB dense  shared-anon (live) | 1% rewritten | 103.597 (102.759 .. 107.364) | 7.552 (6.583 .. 8.218) | faster | 101.643 (99.096 .. 104.581) | 14.389 (14.354 .. 15.166) | faster | 268438737 | 2690257 | 2735662 | 2735662 |
| 256 MiB dense  shared-anon (stop) | full (stop) | 109.615 (104.832 .. 111.344) | 4.057 (4.027 .. 4.067) | faster | 234.177 (215.233 .. 257.239) | 246.592 (242.744 .. 313.878) | undecided | 0 | 0 | 268437858 | 268437858 |
| 256 MiB sparse shared-anon | nothing written | 105.767 (102.252 .. 111.229) | 2.915 (2.599 .. 3.027) | faster | 53.254 (51.720 .. 55.871) | 5.396 (4.958 .. 5.758) | faster | 2686976 | 0 | 262 | 262 |
| 256 MiB sparse shared-anon | 1% rewritten | 107.522 (99.286 .. 109.824) | 2.988 (2.936 .. 3.001) | faster | 53.366 (49.364 .. 56.057) | 5.572 (5.423 .. 5.764) | faster | 2709838 | 51534 | 50655 | 50655 |
| 256 MiB sparse shared-anon (live) | nothing written | 103.031 (96.514 .. 103.625) | 2.627 (2.548 .. 2.872) | faster | 51.452 (47.588 .. 58.693) | 4.333 (4.278 .. 4.783) | faster | 2686976 | 0 | 262 | 262 |
| 256 MiB sparse shared-anon (live) | 1% rewritten | 102.318 (96.721 .. 102.410) | 2.715 (2.689 .. 3.103) | faster | 51.549 (48.202 .. 51.716) | 4.578 (4.560 .. 5.265) | faster | 2709838 | 51534 | 50655 | 50655 |
| 256 MiB sparse shared-anon (stop) | full (stop) | 103.244 (98.361 .. 106.481) | 0.058 (0.056 .. 0.074) | faster | 81.191 (76.345 .. 252.126) | 91.791 (87.312 .. 105.321) | undecided | 0 | 0 | 2748663 | 2748663 |
| 256 MiB sparse shared-anon (unforked) | nothing written | 5.198 (4.909 .. 6.331) | 0.842 (0.830 .. 0.846) | faster | 7.153 (6.841 .. 7.558) | 0.872 (0.860 .. 0.929) | faster | 2686976 | 0 | 61871 | 61871 |
| 256 MiB sparse shared-anon (unforked) | 1% rewritten | 5.510 (4.906 .. 6.112) | 0.859 (0.857 .. 0.874) | faster | 7.595 (7.207 .. 7.859) | 1.309 (1.306 .. 1.349) | faster | 2708226 | 49922 | 110228 | 110228 |
| 1024 MiB dense  shared-anon | nothing written | 431.079 (430.418 .. 444.965) | 26.082 (26.010 .. 26.269) | faster | 414.204 (407.990 .. 425.096) | 26.500 (21.336 .. 26.512) | faster | 1073741824 | 0 | 262 | 262 |
| 1024 MiB dense  shared-anon | 1% rewritten | 434.162 (431.169 .. 444.929) | 47.756 (47.752 .. 48.076) | faster | 428.708 (421.783 .. 437.568) | 45.011 (39.319 .. 45.756) | faster | 1073750596 | 10748484 | 10933715 | 10933715 |
| 1024 MiB dense  shared-anon (live) | nothing written | 396.688 (383.929 .. 421.981) | 27.626 (27.349 .. 27.773) | faster | 403.014 (392.569 .. 429.595) | 24.951 (24.613 .. 25.648) | faster | 1073741824 | 0 | 262 | 262 |
| 1024 MiB dense  shared-anon (live) | 1% rewritten | 399.102 (385.632 .. 421.425) | 51.141 (50.491 .. 51.550) | faster | 425.682 (409.038 .. 442.253) | 46.160 (45.821 .. 48.634) | faster | 1073750596 | 10748484 | 10933715 | 10933715 |
| 1024 MiB dense  shared-anon (stop) | full (stop) | 422.857 (408.555 .. 443.446) | 17.313 (17.295 .. 17.367) | faster | 909.359 (886.084 .. 957.129) | 1012.960 (942.519 .. 1025.212) | slower | 0 | 0 | 1073750724 | 1073750724 |
| 1024 MiB sparse shared-anon | nothing written | 408.663 (404.080 .. 432.103) | 19.938 (19.916 .. 20.223) | faster | 229.693 (228.712 .. 248.028) | 26.328 (26.000 .. 26.787) | faster | 10739712 | 0 | 262 | 262 |
| 1024 MiB sparse shared-anon | 1% rewritten | 408.129 (403.845 .. 426.224) | 21.064 (20.343 .. 21.280) | faster | 230.953 (229.936 .. 252.984) | 27.994 (27.598 .. 28.652) | faster | 10823580 | 194460 | 194588 | 194588 |
| 1024 MiB sparse shared-anon (live) | nothing written | 410.229 (400.744 .. 415.758) | 27.099 (18.736 .. 27.367) | faster | 231.766 (230.267 .. 251.788) | 25.478 (24.713 .. 26.494) | faster | 10739712 | 0 | 262 | 262 |
| 1024 MiB sparse shared-anon (live) | 1% rewritten | 410.196 (398.379 .. 413.799) | 28.665 (20.379 .. 29.245) | faster | 233.953 (230.884 .. 253.009) | 27.292 (26.942 .. 28.974) | faster | 10823580 | 194460 | 194588 | 194588 |
| 1024 MiB sparse shared-anon (stop) | full (stop) | 415.136 (411.546 .. 426.012) | 0.202 (0.200 .. 0.204) | faster | 372.830 (356.608 .. 383.095) | 402.923 (378.814 .. 424.153) | undecided | 0 | 0 | 10985408 | 10985408 |

### Stop snapshots: capture plus commit, ms

Per run, the sum of the two medians of each `(stop)` row; then the median and range of the three sums.

| case | before | after | |
|---|---:|---:|---|
| 16 MiB dense  shared-anon (stop) | 17.243 (16.965 .. 21.407) | 10.776 (10.775 .. 15.373) | faster |
| 16 MiB sparse shared-anon (stop) | 7.741 (7.342 .. 10.049) | 3.444 (3.427 .. 3.489) | faster |
| 256 MiB dense  shared-anon (stop) | 345.521 (320.065 .. 366.854) | 250.659 (246.771 .. 317.935) | faster |
| 256 MiB sparse shared-anon (stop) | 187.672 (174.706 .. 355.370) | 91.849 (87.368 .. 105.395) | undecided |
| 1024 MiB dense  shared-anon (stop) | 1352.805 (1294.639 .. 1379.986) | 1030.327 (959.832 .. 1042.507) | faster |
| 1024 MiB sparse shared-anon (stop) | 794.641 (771.744 .. 798.842) | 403.127 (379.014 .. 424.355) | faster |

### Section 6: restore, before and after

| case | restore, ms: before | after | | bytes read: before | after |
|---|---:|---:|---|---:|---:|
| 16 MiB dense  shared-anon | 12.353 (12.344 .. 12.403) | 12.085 (12.048 .. 12.233) | faster | 16777638 | 16777638 |
| 16 MiB sparse shared-anon | 7.979 (7.933 .. 8.287) | 7.797 (1.562 .. 7.949) | undecided | 172119 | 172119 |
| 16 MiB sparse shared-anon (unforked) | 0.431 (0.421 .. 0.441) | 0.415 (0.392 .. 0.431) | undecided | 176668 | 176668 |
| 256 MiB dense  shared-anon | 240.143 (236.007 .. 247.708) | 233.350 (230.275 .. 237.162) | undecided | 268437858 | 268437858 |
| 256 MiB sparse shared-anon | 174.640 (169.727 .. 175.310) | 170.955 (169.712 .. 176.576) | undecided | 2748663 | 2748663 |
| 256 MiB sparse shared-anon (unforked) | 9.552 (8.627 .. 10.513) | 7.807 (7.788 .. 8.661) | undecided | 2823220 | 2823220 |
| 1024 MiB dense  shared-anon | 955.527 (942.832 .. 992.980) | 972.932 (946.088 .. 1361.629) | undecided | 1073750724 | 1073750724 |
| 1024 MiB sparse shared-anon | 696.430 (695.303 .. 739.725) | 696.277 (693.039 .. 701.648) | undecided | 10985408 | 10985408 |

### What was decided

- **Time inside the stop for a live snapshot** (`STW Pause`, the restored and `(live)` rows): faster on every row, by the size of the unchanged shared memory. At 1024 MiB dense with nothing written a live delta's stop went from about 400 ms to about 27 ms; with 1 % rewritten to about 51 ms. Settled.
- **Bytes read by a delta:** a delta with nothing written reads 0 bytes where it read the whole object, and with 1 % rewritten reads about 1 % of it. Bytes written are unchanged on every row. Settled; these counts do not vary between runs.
- **Commit time of a delta:** faster on every row where the gap exceeds the spread, undecided on the rows marked so, none slower.
- **`Stop` and `Move`:** the capture phase no longer scales with shared memory (1024 MiB dense: about 423 ms to about 17 ms). The commit phase of the same snapshot is slower on the 1024 MiB dense row (about 909 ms to about 1013 ms) and undecided on the other `(stop)` rows: commit now reads the pinned extent page by page where it read one heap copy. The guest is stopped for both phases; the table of sums above says where the total is decided. The pin is kept; the per-page read in commit is the next thing to look at for `Stop`.
- **Restore:** see the table; where a row is marked `faster` or `slower` the gap exceeded the spread in this session, and nothing in the change is expected to move restore time except the clear of the dirty bits.

The benchmark's printed "Dirty-bit note" in the raw output below describes the behaviour before the change; the commit that adds this record replaces that printed note and changes no measured code.

### Raw output

The six runs in the order they ran. Each block is the benchmark's own output; the wrapper's load and exit lines are in the table above.

#### Before run 1

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   12.403 [  12.205..  15.914] |    16777638 |      4096 |    0.379 [   0.366..   0.396] |   12.798 [  12.582..  16.294]
  16 MiB dense  private-anon           |    0.051 [   0.050..   1.058] |         246 |         0 |    3.481 [   3.414..   8.862] |    3.532 [   3.465..   9.920]
  16 MiB sparse shared-anon            |    8.287 [   8.000..   9.834] |      172119 |      4096 |    0.005 [   0.004..   0.006] |    8.292 [   8.005..   9.841]
  16 MiB sparse private-anon           |    0.032 [   0.027..   0.055] |         246 |         0 |    0.105 [   0.102..   0.246] |    0.137 [   0.129..   0.300]
  16 MiB sparse shared-anon (unforked) |    0.421 [   0.401..   0.627] |      176668 |       656 |    0.006 [   0.006..   0.007] |    0.427 [   0.407..   0.633]
  16 MiB alloc_extent (cal)            |    7.329 [   4.681..   7.943] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  247.708 [ 244.583.. 251.032] |   268437858 |     65536 |    8.517 [   7.826..   9.688] |  255.808 [ 252.409.. 259.706]
 256 MiB dense  private-anon           |    0.100 [   0.090..   0.158] |         246 |         0 |  105.006 [ 104.422.. 112.316] |  105.106 [ 104.581.. 112.444]
 256 MiB sparse shared-anon            |  175.310 [ 174.695.. 176.283] |     2748663 |     65536 |    0.185 [   0.178..   0.209] |  175.502 [ 174.872.. 176.467]
 256 MiB sparse private-anon           |    0.042 [   0.039..   0.097] |         246 |         0 |    3.259 [   3.194..   3.964] |    3.304 [   3.234..   4.061]
 256 MiB sparse shared-anon (unforked) |   10.513 [   9.067..  12.313] |     2823220 |     10496 |    0.200 [   0.164..   0.228] |   10.676 [   9.285..  12.513]
 256 MiB alloc_extent (cal)            |  110.702 [ 110.330.. 117.877] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |  992.980 [ 981.477.. 998.555] |  1073750724 |    262144 |   33.387 [  32.968..  33.505] | 1026.139 [1014.864..1032.060]
1024 MiB dense  private-anon           |    0.109 [   0.101..   0.114] |         246 |         0 |  458.889 [ 454.096.. 476.404] |  458.990 [ 454.210.. 476.513]
1024 MiB sparse shared-anon            |  739.725 [ 717.973.. 747.736] |    10985408 |    262144 |    0.718 [   0.674..   0.760] |  740.466 [ 718.647.. 748.496]
1024 MiB sparse private-anon           |    0.053 [   0.050..   0.116] |         246 |         0 |   15.402 [  13.679..  18.443] |   15.455 [  13.729..  18.558]
1024 MiB alloc_extent (cal)            |  714.280 [ 713.676.. 718.836] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    3.198 [   3.152..   3.607] |    3.416 [   3.378..   3.742] |    16777216 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    3.164 [   3.163..   3.233] |    3.731 [   3.726..   3.792] |    16777510 |      171259
  16 MiB dense  private-anon           | nothing written |    0.008 [   0.008..   0.009] |    0.071 [   0.070..   0.080] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.160 [   0.153..   0.179] |    0.448 [   0.410..   0.470] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    1.756 [   1.746..   2.411] |    3.430 [   3.351..   6.146] |    16777216 |         262
  16 MiB dense  shared-anon (live)     | 1% rewritten    |    1.746 [   1.743..   1.768] |    3.800 [   3.708..   8.395] |    16777510 |      171259
  16 MiB dense  shared-anon (stop)     | full (stop)     |    4.407 [   4.366..   4.423] |   12.836 [  12.169..  18.601] |           0 |    16777638
  16 MiB sparse shared-anon            | nothing written |    4.138 [   4.134..   6.373] |    1.526 [   1.494..   2.202] |      167936 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    4.149 [   4.104..   5.499] |    1.627 [   1.586..   1.866] |      171144 |        7432
  16 MiB sparse private-anon           | nothing written |    0.007 [   0.005..   0.010] |    0.044 [   0.039..   0.057] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.006 [   0.005..   0.007] |    0.127 [   0.117..   0.150] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    1.750 [   1.716..   1.957] |    1.623 [   1.592..   4.706] |      167936 |         262
  16 MiB sparse shared-anon (live)     | 1% rewritten    |    1.726 [   1.704..   1.739] |    1.774 [   1.746..   4.580] |      171144 |        7432
  16 MiB sparse shared-anon (stop)     | full (stop)     |    4.174 [   4.150..   4.214] |    3.168 [   3.076..   5.442] |           0 |      172119
  16 MiB sparse shared-anon (unforked) | nothing written |    0.245 [   0.244..   0.274] |    0.375 [   0.373..   2.518] |      167936 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.245 [   0.243..   0.280] |    0.489 [   0.475..   0.504] |      170775 |       10862
 256 MiB dense  shared-anon            | nothing written |  113.331 [ 112.718.. 114.578] |  100.242 [  99.970.. 104.125] |   268435456 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |  113.331 [ 111.584.. 114.840] |  105.170 [ 104.597.. 107.446] |   268438737 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.010 [   0.010..   0.016] |    0.101 [   0.091..   0.116] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.847 [   2.779..   2.941] |    5.422 [   5.200..   5.665] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  109.552 [ 101.770.. 166.033] |  190.985 [  94.454.. 272.875] |   268435456 |         262
 256 MiB dense  shared-anon (live)     | 1% rewritten    |  103.597 [  99.575.. 179.933] |  104.581 [ 101.148.. 176.937] |   268438737 |     2735662
 256 MiB dense  shared-anon (stop)     | full (stop)     |  111.344 [ 108.696.. 159.105] |  234.177 [ 221.784.. 418.867] |           0 |   268437858
 256 MiB sparse shared-anon            | nothing written |  111.229 [ 110.159.. 111.984] |   55.871 [  54.395..  56.469] |     2686976 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |  109.824 [ 107.069.. 111.897] |   53.366 [  50.735..  56.056] |     2709838 |       50655
 256 MiB sparse private-anon           | nothing written |    0.009 [   0.009..   0.013] |    0.069 [   0.067..   0.081] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.009 [   0.009..   0.010] |    0.506 [   0.493..   0.524] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  103.031 [  99.908.. 104.634] |   51.452 [  47.852..  55.141] |     2686976 |         262
 256 MiB sparse shared-anon (live)     | 1% rewritten    |  102.410 [ 101.926.. 108.621] |   51.716 [  49.918..  56.559] |     2709838 |       50655
 256 MiB sparse shared-anon (stop)     | full (stop)     |  106.481 [ 105.756.. 109.474] |   81.191 [  79.658..  83.950] |           0 |     2748663
 256 MiB sparse shared-anon (unforked) | nothing written |    6.331 [   5.552..   7.541] |    7.558 [   7.418..   7.791] |     2686976 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    6.112 [   5.670..   7.141] |    7.859 [   7.745..   8.089] |     2708226 |      110228
1024 MiB dense  shared-anon            | nothing written |  444.965 [ 443.616.. 450.198] |  425.096 [ 421.588.. 426.668] |  1073741824 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |  444.929 [ 441.672.. 445.980] |  437.568 [ 436.197.. 439.352] |  1073750596 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.012 [   0.012..   0.014] |    0.100 [   0.097..   0.102] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.058 [  11.968..  12.236] |   20.764 [  20.652..  22.461] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  421.981 [ 419.515.. 430.117] |  429.595 [ 410.714.. 431.729] |  1073741824 |         262
1024 MiB dense  shared-anon (live)     | 1% rewritten    |  421.425 [ 419.342.. 437.651] |  442.253 [ 441.266.. 446.891] |  1073750596 |    10933715
1024 MiB dense  shared-anon (stop)     | full (stop)     |  443.446 [ 442.831.. 456.826] |  909.359 [ 892.073.. 959.532] |           0 |  1073750724
1024 MiB sparse shared-anon            | nothing written |  432.103 [ 428.394.. 437.860] |  248.028 [ 244.134.. 249.829] |    10739712 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |  426.224 [ 425.612.. 438.455] |  252.984 [ 245.280.. 261.587] |    10823580 |      194588
1024 MiB sparse private-anon           | nothing written |    0.009 [   0.008..   0.014] |    0.082 [   0.080..   0.106] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.017 [   0.016..   0.018] |    1.679 [   1.636..   1.700] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  415.758 [ 409.551.. 424.232] |  251.788 [ 246.757.. 269.597] |    10739712 |         262
1024 MiB sparse shared-anon (live)     | 1% rewritten    |  413.799 [ 409.137.. 426.158] |  253.009 [ 247.157.. 268.096] |    10823580 |      194588
1024 MiB sparse shared-anon (stop)     | full (stop)     |  426.012 [ 424.134.. 431.370] |  372.830 [ 359.629.. 417.458] |           0 |    10985408
```

#### After run 1

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   12.048 [   7.474..  15.817] |    16777638 |      4096 |    0.373 [   0.371..   0.495] |   12.419 [   7.847..  16.312]
  16 MiB dense  private-anon           |    0.048 [   0.046..   0.059] |         246 |         0 |    3.369 [   3.288..   3.397] |    3.416 [   3.335..   3.456]
  16 MiB sparse shared-anon            |    7.797 [   4.877..   8.307] |      172119 |      4096 |    0.005 [   0.004..   0.006] |    7.802 [   4.882..   8.313]
  16 MiB sparse private-anon           |    0.033 [   0.027..   0.053] |         246 |         0 |    0.111 [   0.102..   0.198] |    0.144 [   0.129..   0.251]
  16 MiB sparse shared-anon (unforked) |    0.415 [   0.411..   0.655] |      176668 |       656 |    0.006 [   0.006..   0.007] |    0.421 [   0.417..   0.662]
  16 MiB alloc_extent (cal)            |    5.025 [   4.590..   7.848] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  237.162 [ 235.498.. 238.414] |   268437858 |     65536 |    8.393 [   8.010..   9.073] |  245.996 [ 243.509.. 247.373]
 256 MiB dense  private-anon           |    0.094 [   0.086..   0.119] |         246 |         0 |   99.497 [  99.384..  99.801] |   99.611 [  99.476..  99.896]
 256 MiB sparse shared-anon            |  170.955 [ 170.526.. 171.857] |     2748663 |     65536 |    0.140 [   0.138..   0.149] |  171.094 [ 170.675.. 172.005]
 256 MiB sparse private-anon           |    0.042 [   0.039..   0.092] |         246 |         0 |    3.194 [   3.090..   3.830] |    3.236 [   3.130..   3.921]
 256 MiB sparse shared-anon (unforked) |    8.661 [   7.995..  12.296] |     2823220 |     10496 |    0.154 [   0.145..   0.215] |    8.813 [   8.160..  12.511]
 256 MiB alloc_extent (cal)            |  169.134 [ 166.929.. 184.348] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |  972.932 [ 947.887.. 982.646] |  1073750724 |    262144 |   32.777 [  32.695..  35.858] | 1005.703 [ 980.664..1017.885]
1024 MiB dense  private-anon           |    0.098 [   0.093..   0.121] |         246 |         0 |  465.489 [ 406.961.. 468.237] |  465.582 [ 407.082.. 468.335]
1024 MiB sparse shared-anon            |  696.277 [ 690.435.. 708.067] |    10985408 |    262144 |    0.680 [   0.622..   0.718] |  696.995 [ 691.061.. 708.750]
1024 MiB sparse private-anon           |    0.051 [   0.049..   0.100] |         246 |         0 |   13.662 [  12.583..  15.903] |   13.713 [  12.632..  16.003]
1024 MiB alloc_extent (cal)            |  675.212 [ 668.039.. 683.909] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    0.131 [   0.112..   0.152] |    0.265 [   0.246..   0.272] |           0 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    0.178 [   0.152..   0.179] |    0.637 [   0.616..   0.650] |      168230 |      171259
  16 MiB dense  private-anon           | nothing written |    0.009 [   0.008..   0.009] |    0.063 [   0.060..   0.082] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.160 [   0.158..   0.180] |    0.421 [   0.401..   0.473] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    0.082 [   0.080..   0.114] |    0.241 [   0.229..   0.291] |           0 |         262
  16 MiB dense  shared-anon (live)     | 1% rewritten    |    0.138 [   0.134..   0.148] |    0.625 [   0.602..   4.117] |      168230 |      171259
  16 MiB dense  shared-anon (stop)     | full (stop)     |    0.235 [   0.233..   0.255] |   10.540 [  10.260..  16.505] |           0 |    16777638
  16 MiB sparse shared-anon            | nothing written |    0.079 [   0.077..   0.080] |    0.258 [   0.256..   0.289] |           0 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    0.083 [   0.081..   0.086] |    0.379 [   0.373..   0.413] |        7304 |        7432
  16 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.009] |    0.041 [   0.029..   0.049] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.008] |    0.109 [   0.102..   0.131] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    0.083 [   0.083..   0.085] |    0.229 [   0.223..   0.242] |           0 |         262
  16 MiB sparse shared-anon (live)     | 1% rewritten    |    0.090 [   0.087..   0.095] |    0.373 [   0.345..   0.407] |        7304 |        7432
  16 MiB sparse shared-anon (stop)     | full (stop)     |    0.013 [   0.012..   0.013] |    3.414 [   3.303..   3.617] |           0 |      172119
  16 MiB sparse shared-anon (unforked) | nothing written |    0.061 [   0.059..   0.078] |    0.121 [   0.107..   0.130] |           0 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.062 [   0.061..   0.063] |    0.201 [   0.197..   0.204] |        6935 |       10862
 256 MiB dense  shared-anon            | nothing written |    3.623 [   3.578..   5.468] |    5.405 [   5.007..   5.754] |           0 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |    5.797 [   5.560..   9.193] |    9.892 [   9.568..  10.390] |     2690257 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.010 [   0.008..   0.017] |    0.095 [   0.074..   2.415] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.736 [   2.718..   2.767] |    6.615 [   5.080..   7.699] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |    5.699 [   2.961..   6.318] |    5.108 [   4.672..   8.431] |           0 |         262
 256 MiB dense  shared-anon (live)     | 1% rewritten    |    8.218 [   6.780..   9.589] |   15.166 [  10.201..  17.415] |     2690257 |     2735662
 256 MiB dense  shared-anon (stop)     | full (stop)     |    4.067 [   4.019..   4.142] |  246.592 [ 214.325.. 330.259] |           0 |   268437858
 256 MiB sparse shared-anon            | nothing written |    2.915 [   2.442..   3.511] |    5.396 [   4.875..   5.743] |           0 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |    2.988 [   2.667..   3.381] |    5.572 [   4.869..   7.612] |       51534 |       50655
 256 MiB sparse private-anon           | nothing written |    0.009 [   0.008..   0.010] |    0.060 [   0.058..   0.068] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.009 [   0.009..   0.011] |    0.497 [   0.465..   0.518] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |    2.627 [   2.548..   2.899] |    4.333 [   3.974..   4.389] |           0 |         262
 256 MiB sparse shared-anon (live)     | 1% rewritten    |    2.689 [   2.679..   4.353] |    4.578 [   4.264..   5.051] |       51534 |       50655
 256 MiB sparse shared-anon (stop)     | full (stop)     |    0.058 [   0.056..   0.061] |   91.791 [  86.181..  94.946] |           0 |     2748663
 256 MiB sparse shared-anon (unforked) | nothing written |    0.842 [   0.817..   1.088] |    0.929 [   0.862..   1.023] |           0 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.874 [   0.845..   0.934] |    1.349 [   1.326..   1.374] |       49922 |      110228
1024 MiB dense  shared-anon            | nothing written |   26.082 [  25.594..  31.333] |   26.500 [  26.075..  30.266] |           0 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |   48.076 [  47.108..  50.695] |   45.756 [  44.759..  48.841] |    10748484 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.008 [   0.008..   0.015] |    0.087 [   0.075..   0.111] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   11.935 [  11.881..  12.085] |   19.223 [  19.014..  19.563] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |   27.626 [  27.498..  28.149] |   24.951 [  24.475..  28.247] |           0 |         262
1024 MiB dense  shared-anon (live)     | 1% rewritten    |   51.141 [  50.258..  51.980] |   48.634 [  45.408.. 177.845] |    10748484 |    10933715
1024 MiB dense  shared-anon (stop)     | full (stop)     |   17.367 [  17.246..  17.892] | 1012.960 [ 933.744..1296.404] |           0 |  1073750724
1024 MiB sparse shared-anon            | nothing written |   19.916 [  18.959..  20.828] |   26.000 [  24.846..  26.238] |           0 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |   20.343 [  19.822..  21.129] |   27.598 [  27.477..  27.993] |      194460 |      194588
1024 MiB sparse private-anon           | nothing written |    0.009 [   0.008..   0.010] |    0.066 [   0.062..   0.077] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.017 [   0.016..   0.017] |    1.637 [   1.580..   1.658] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |   27.367 [  27.178..  27.537] |   24.713 [  21.075..  25.223] |           0 |         262
1024 MiB sparse shared-anon (live)     | 1% rewritten    |   29.245 [  28.985..  29.386] |   27.292 [  26.743..  35.145] |      194460 |      194588
1024 MiB sparse shared-anon (stop)     | full (stop)     |    0.200 [   0.190..   0.219] |  378.814 [ 370.843.. 388.321] |           0 |    10985408
```

#### Before run 2

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   12.344 [  12.252..  18.564] |    16777638 |      4096 |    0.371 [   0.366..   0.416] |   12.737 [  12.622..  18.980]
  16 MiB dense  private-anon           |    0.050 [   0.050..   0.063] |         246 |         0 |    3.430 [   3.363..   5.907] |    3.480 [   3.413..   5.968]
  16 MiB sparse shared-anon            |    7.979 [   7.945..  10.577] |      172119 |      4096 |    0.005 [   0.004..   0.006] |    7.984 [   7.950..  10.583]
  16 MiB sparse private-anon           |    0.035 [   0.029..   0.050] |         246 |         0 |    0.110 [   0.105..   0.209] |    0.143 [   0.134..   0.259]
  16 MiB sparse shared-anon (unforked) |    0.441 [   0.409..   4.806] |      176668 |       656 |    0.006 [   0.006..   0.007] |    0.447 [   0.415..   4.813]
  16 MiB alloc_extent (cal)            |    7.634 [   4.614..   8.269] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  236.007 [ 233.914.. 251.263] |   268437858 |     65536 |    8.037 [   7.932..   9.272] |  245.279 [ 241.846.. 259.236]
 256 MiB dense  private-anon           |    0.088 [   0.086..   0.112] |         246 |         0 |   97.876 [  97.703..  98.878] |   97.965 [  97.788..  98.991]
 256 MiB sparse shared-anon            |  169.727 [ 168.722.. 176.130] |     2748663 |     65536 |    0.140 [   0.132..   0.199] |  169.864 [ 168.854.. 176.329]
 256 MiB sparse private-anon           |    0.043 [   0.035..   0.090] |         246 |         0 |    3.098 [   3.092..   3.821] |    3.155 [   3.133..   3.911]
 256 MiB sparse shared-anon (unforked) |    8.627 [   8.340..  11.897] |     2823220 |     10496 |    0.148 [   0.142..   0.166] |    8.772 [   8.485..  12.062]
 256 MiB alloc_extent (cal)            |  162.690 [ 161.189.. 174.598] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |  942.832 [ 935.420.. 969.231] |  1073750724 |    262144 |   32.470 [  32.222..  32.585] |  975.244 [ 967.901..1001.817]
1024 MiB dense  private-anon           |    0.099 [   0.092..   0.115] |         246 |         0 |  462.343 [ 407.284.. 464.200] |  462.442 [ 407.399.. 464.291]
1024 MiB sparse shared-anon            |  696.430 [ 692.679.. 702.575] |    10985408 |    262144 |    0.736 [   0.597..   0.748] |  697.060 [ 693.415.. 703.312]
1024 MiB sparse private-anon           |    0.055 [   0.051..   0.123] |         246 |         0 |   13.372 [  12.719..  16.147] |   13.427 [  12.770..  16.270]
1024 MiB alloc_extent (cal)            |  659.320 [ 658.009.. 669.163] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    3.211 [   3.178..   3.601] |    3.437 [   3.384..   3.876] |    16777216 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    3.199 [   3.175..   3.257] |    3.750 [   3.733..   5.980] |    16777510 |      171259
  16 MiB dense  private-anon           | nothing written |    0.008 [   0.008..   0.010] |    1.132 [   0.066..   2.281] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.155 [   0.154..   0.179] |    1.992 [   0.903..   2.583] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    1.769 [   1.740..   2.186] |    5.873 [   3.407..   7.636] |    16777216 |         262
  16 MiB dense  shared-anon (live)     | 1% rewritten    |    1.745 [   1.739..   1.774] |    7.304 [   3.708..   8.797] |    16777510 |      171259
  16 MiB dense  shared-anon (stop)     | full (stop)     |    4.380 [   4.330..   4.490] |   17.027 [  12.689..  21.815] |           0 |    16777638
  16 MiB sparse shared-anon            | nothing written |    4.089 [   4.075..   4.094] |    1.500 [   1.461..   1.512] |      167936 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    4.111 [   4.092..   4.135] |    1.594 [   1.578..   1.607] |      171144 |        7432
  16 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.028] |    0.039 [   0.037..   0.056] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.006] |    0.113 [   0.104..   0.153] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    1.744 [   1.709..   1.773] |    3.652 [   1.567..   5.613] |      167936 |         262
  16 MiB sparse shared-anon (live)     | 1% rewritten    |    1.715 [   1.708..   1.758] |    3.061 [   1.686..   8.619] |      171144 |        7432
  16 MiB sparse shared-anon (stop)     | full (stop)     |    4.111 [   4.082..   4.121] |    5.938 [   3.026..   9.448] |           0 |      172119
  16 MiB sparse shared-anon (unforked) | nothing written |    0.272 [   0.246..   0.281] |    0.369 [   0.342..   1.686] |      167936 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.256 [   0.245..   0.271] |    2.453 [   0.455..   2.587] |      170775 |       10862
 256 MiB dense  shared-anon            | nothing written |  113.784 [ 113.286.. 115.495] |   97.383 [  96.459..  98.354] |   268435456 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |  111.237 [ 110.145.. 114.512] |  100.435 [  99.828.. 102.251] |   268438737 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.009 [   0.008..   0.013] |    0.086 [   0.075..   0.105] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.733 [   2.693..   2.779] |    4.860 [   4.796..   5.075] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  100.268 [  98.793.. 104.125] |   93.989 [  92.686..  96.438] |   268435456 |         262
 256 MiB dense  shared-anon (live)     | 1% rewritten    |  107.364 [  98.574.. 113.359] |   99.096 [  95.961.. 102.044] |   268438737 |     2735662
 256 MiB dense  shared-anon (stop)     | full (stop)     |  104.832 [ 103.811.. 112.446] |  215.233 [ 210.417.. 251.588] |           0 |   268437858
 256 MiB sparse shared-anon            | nothing written |  102.252 [ 101.614.. 104.365] |   51.720 [  51.079..  52.682] |     2686976 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |   99.286 [  99.185.. 100.382] |   49.364 [  48.290..  49.477] |     2709838 |       50655
 256 MiB sparse private-anon           | nothing written |    0.008 [   0.008..   0.011] |    0.058 [   0.057..   0.068] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.009 [   0.009..   0.010] |    0.493 [   0.455..   0.527] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |   96.514 [  96.173..  97.689] |   47.588 [  47.498..  48.175] |     2686976 |         262
 256 MiB sparse shared-anon (live)     | 1% rewritten    |   96.721 [  96.009..  97.213] |   48.202 [  47.535..  49.726] |     2709838 |       50655
 256 MiB sparse shared-anon (stop)     | full (stop)     |   98.361 [  96.980.. 100.314] |   76.345 [  73.691..  78.087] |           0 |     2748663
 256 MiB sparse shared-anon (unforked) | nothing written |    4.909 [   4.640..   7.232] |    6.841 [   6.773..   7.554] |     2686976 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    4.906 [   4.802..   5.761] |    7.207 [   7.115..   7.382] |     2708226 |      110228
1024 MiB dense  shared-anon            | nothing written |  430.418 [ 428.493.. 438.099] |  407.990 [ 405.703.. 422.833] |  1073741824 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |  431.169 [ 427.071.. 452.165] |  421.783 [ 420.347.. 438.185] |  1073750596 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.012 [   0.011..   0.015] |    0.088 [   0.082..   0.104] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   11.825 [  11.755..  11.828] |   19.509 [  19.333..  19.802] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  383.929 [ 382.290.. 394.066] |  392.569 [ 389.108.. 417.444] |  1073741824 |         262
1024 MiB dense  shared-anon (live)     | 1% rewritten    |  385.632 [ 383.107.. 397.712] |  409.038 [ 408.455.. 415.337] |  1073750596 |    10933715
1024 MiB dense  shared-anon (stop)     | full (stop)     |  408.555 [ 403.983.. 415.480] |  886.084 [ 880.560.. 916.777] |           0 |  1073750724
1024 MiB sparse shared-anon            | nothing written |  404.080 [ 400.504.. 409.476] |  229.693 [ 226.873.. 231.379] |    10739712 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |  403.845 [ 401.025.. 421.068] |  229.936 [ 228.845.. 236.060] |    10823580 |      194588
1024 MiB sparse private-anon           | nothing written |    0.008 [   0.008..   0.013] |    0.078 [   0.071..   0.109] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.017 [   0.016..   0.017] |    1.608 [   1.572..   1.656] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  410.229 [ 407.065.. 422.346] |  231.766 [ 230.863.. 238.869] |    10739712 |         262
1024 MiB sparse shared-anon (live)     | 1% rewritten    |  410.196 [ 409.776.. 412.277] |  233.953 [ 232.467.. 241.952] |    10823580 |      194588
1024 MiB sparse shared-anon (stop)     | full (stop)     |  415.136 [ 414.366.. 415.454] |  356.608 [ 353.275.. 423.055] |           0 |    10985408
```

#### After run 2

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   12.085 [   7.474..  15.360] |    16777638 |      4096 |    0.405 [   0.384..   0.491] |   12.472 [   7.878..  15.851]
  16 MiB dense  private-anon           |    0.044 [   0.043..   0.829] |         246 |         0 |    3.450 [   3.344..   5.850] |    3.494 [   3.388..   6.679]
  16 MiB sparse shared-anon            |    7.949 [   4.924..   8.578] |      172119 |      4096 |    0.005 [   0.005..   0.005] |    7.953 [   4.928..   8.583]
  16 MiB sparse private-anon           |    0.029 [   0.027..   0.048] |         246 |         0 |    0.106 [   0.102..   0.234] |    0.135 [   0.130..   0.282]
  16 MiB sparse shared-anon (unforked) |    0.431 [   0.398..   0.712] |      176668 |       656 |    0.006 [   0.006..   0.007] |    0.438 [   0.403..   0.718]
  16 MiB alloc_extent (cal)            |    6.784 [   4.632..   9.862] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  233.350 [ 231.466.. 237.841] |   268437858 |     65536 |    7.901 [   7.853..   8.147] |  241.283 [ 239.319.. 245.988]
 256 MiB dense  private-anon           |    0.083 [   0.082..   0.118] |         246 |         0 |   97.591 [  96.654.. 107.143] |   97.673 [  96.737.. 107.260]
 256 MiB sparse shared-anon            |  176.576 [ 176.403.. 183.237] |     2748663 |     65536 |    0.148 [   0.134..   0.189] |  176.726 [ 176.537.. 183.421]
 256 MiB sparse private-anon           |    0.040 [   0.034..   0.086] |         246 |         0 |    3.201 [   3.097..  21.427] |    3.241 [   3.137..  21.513]
 256 MiB sparse shared-anon (unforked) |    7.807 [   7.777..  11.798] |     2823220 |     10496 |    0.145 [   0.144..   0.184] |    7.960 [   7.921..  11.983]
 256 MiB alloc_extent (cal)            |  165.434 [ 164.660.. 180.260] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |  946.088 [ 943.968.. 957.920] |  1073750724 |    262144 |   32.575 [  32.395..  32.650] |  978.678 [ 976.423.. 990.315]
1024 MiB dense  private-anon           |    0.100 [   0.097..   0.122] |         246 |         0 |  467.674 [ 402.155.. 471.591] |  467.772 [ 402.255.. 471.688]
1024 MiB sparse shared-anon            |  701.648 [ 696.207.. 711.269] |    10985408 |    262144 |    0.661 [   0.620..   0.704] |  702.268 [ 696.843.. 711.930]
1024 MiB sparse private-anon           |    0.047 [   0.046..   0.113] |         246 |         0 |   14.634 [  12.672..  17.319] |   14.681 [  12.718..  17.432]
1024 MiB alloc_extent (cal)            |  657.297 [ 653.169.. 667.700] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    0.127 [   0.109..   1.319] |    0.280 [   0.250..   0.280] |           0 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    0.177 [   0.152..   0.189] |    0.609 [   0.583..   0.615] |      168230 |      171259
  16 MiB dense  private-anon           | nothing written |    0.006 [   0.006..   0.006] |    0.060 [   0.058..   0.082] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.155 [   0.150..   0.157] |    0.430 [   0.407..   2.497] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    0.081 [   0.079..   0.083] |    0.240 [   0.226..   0.268] |           0 |         262
  16 MiB dense  shared-anon (live)     | 1% rewritten    |    0.136 [   0.134..   0.143] |    0.622 [   0.617..   0.715] |      168230 |      171259
  16 MiB dense  shared-anon (stop)     | full (stop)     |    0.241 [   0.232..   0.255] |   10.535 [  10.351..  14.278] |           0 |    16777638
  16 MiB sparse shared-anon            | nothing written |    0.081 [   0.079..   0.086] |    0.277 [   0.253..   4.658] |           0 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    0.081 [   0.081..   0.089] |    0.381 [   0.363..   0.404] |        7304 |        7432
  16 MiB sparse private-anon           | nothing written |    0.005 [   0.004..   0.007] |    0.048 [   0.029..   0.065] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.004 [   0.004..   0.005] |    0.111 [   0.097..   0.131] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    0.085 [   0.082..   0.111] |    0.257 [   0.237..   0.273] |           0 |         262
  16 MiB sparse shared-anon (live)     | 1% rewritten    |    0.090 [   0.082..   0.091] |    0.366 [   0.342..   2.656] |        7304 |        7432
  16 MiB sparse shared-anon (stop)     | full (stop)     |    0.012 [   0.011..   0.012] |    3.477 [   3.398..  13.083] |           0 |      172119
  16 MiB sparse shared-anon (unforked) | nothing written |    0.060 [   0.059..   0.062] |    2.272 [   0.108..   3.346] |           0 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.058 [   0.057..   0.062] |    0.224 [   0.204..   0.236] |        6935 |       10862
 256 MiB dense  shared-anon            | nothing written |    3.564 [   3.534..   3.723] |    5.353 [   4.941..   5.656] |           0 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |    5.675 [   5.586..   5.883] |    9.552 [   9.223..  10.010] |     2690257 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.009 [   0.009..   0.014] |    0.089 [   0.081..   0.099] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.739 [   2.726..   2.769] |    4.887 [   4.857..   8.230] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |    4.405 [   4.368..   5.883] |    5.251 [   4.588..  19.100] |           0 |         262
 256 MiB dense  shared-anon (live)     | 1% rewritten    |    7.552 [   6.546..   9.225] |   14.389 [   9.748..  19.380] |     2690257 |     2735662
 256 MiB dense  shared-anon (stop)     | full (stop)     |    4.027 [   4.023..   4.060] |  242.744 [ 223.135.. 274.346] |           0 |   268437858
 256 MiB sparse shared-anon            | nothing written |    3.027 [   2.799..   3.402] |    4.958 [   4.789..   5.908] |           0 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |    3.001 [   2.809..   3.562] |    5.764 [   5.694..   8.005] |       51534 |       50655
 256 MiB sparse private-anon           | nothing written |    0.006 [   0.006..   0.009] |    0.071 [   0.056..   0.076] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.008 [   0.007..   0.008] |    0.500 [   0.482..   0.531] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |    2.872 [   2.642..   6.159] |    4.783 [   4.255..   6.060] |           0 |         262
 256 MiB sparse shared-anon (live)     | 1% rewritten    |    3.103 [   3.005..   6.341] |    5.265 [   4.922..   6.601] |       51534 |       50655
 256 MiB sparse shared-anon (stop)     | full (stop)     |    0.074 [   0.059..   0.081] |  105.321 [  93.237.. 128.729] |           0 |     2748663
 256 MiB sparse shared-anon (unforked) | nothing written |    0.830 [   0.799..   0.976] |    0.860 [   0.846..   1.027] |           0 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.859 [   0.849..   0.891] |    1.309 [   1.285..   1.347] |       49922 |      110228
1024 MiB dense  shared-anon            | nothing written |   26.269 [  26.134..  26.415] |   26.512 [  26.402..  26.937] |           0 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |   47.756 [  46.495..  48.087] |   45.011 [  44.863..  49.055] |    10748484 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.013 [   0.012..   0.014] |    0.095 [   0.087..   0.117] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   11.919 [  11.917..  12.024] |   19.445 [  19.159..  24.164] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |   27.349 [  26.805..  27.669] |   25.648 [  24.077..  26.788] |           0 |         262
1024 MiB dense  shared-anon (live)     | 1% rewritten    |   50.491 [  49.807..  71.129] |   45.821 [  44.842..  55.597] |    10748484 |    10933715
1024 MiB dense  shared-anon (stop)     | full (stop)     |   17.313 [  17.159..  17.334] |  942.519 [ 860.726..1646.857] |           0 |  1073750724
1024 MiB sparse shared-anon            | nothing written |   19.938 [  18.869..  22.242] |   26.328 [  24.312..  27.778] |           0 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |   21.280 [  20.771..  25.678] |   27.994 [  27.849..  29.363] |      194460 |      194588
1024 MiB sparse private-anon           | nothing written |    0.007 [   0.006..   0.014] |    0.075 [   0.066..   0.095] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.015 [   0.014..   0.017] |    1.629 [   1.572..   1.686] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |   27.099 [  26.558..  27.666] |   25.478 [  24.573..  27.386] |           0 |         262
1024 MiB sparse shared-anon (live)     | 1% rewritten    |   28.665 [  28.418..  29.122] |   26.942 [  26.671..  27.857] |      194460 |      194588
1024 MiB sparse shared-anon (stop)     | full (stop)     |    0.204 [   0.201..   0.220] |  402.923 [ 388.708.. 416.053] |           0 |    10985408
```

#### Before run 3

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   12.353 [  12.225..  15.727] |    16777638 |      4096 |    0.369 [   0.367..   0.397] |   12.722 [  12.592..  16.124]
  16 MiB dense  private-anon           |    0.052 [   0.049..   1.012] |         246 |         0 |    3.611 [   3.490..   8.446] |    3.663 [   3.539..   9.458]
  16 MiB sparse shared-anon            |    7.933 [   7.917..   8.178] |      172119 |      4096 |    0.005 [   0.005..   0.005] |    7.938 [   7.922..   8.183]
  16 MiB sparse private-anon           |    0.029 [   0.027..   0.052] |         246 |         0 |    0.108 [   0.103..   0.222] |    0.137 [   0.130..   0.274]
  16 MiB sparse shared-anon (unforked) |    0.431 [   0.407..   0.674] |      176668 |       656 |    0.006 [   0.006..   0.007] |    0.437 [   0.413..   0.681]
  16 MiB alloc_extent (cal)            |    7.254 [   4.649..   7.694] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  240.143 [ 238.323.. 245.649] |   268437858 |     65536 |    7.994 [   7.969..   8.076] |  248.219 [ 246.291.. 253.643]
 256 MiB dense  private-anon           |    0.089 [   0.087..   3.387] |         246 |         0 |  100.555 [  98.931.. 128.368] |  100.644 [  99.023.. 131.755]
 256 MiB sparse shared-anon            |  174.640 [ 171.430.. 190.635] |     2748663 |     65536 |    0.168 [   0.147..   0.301] |  174.808 [ 171.577.. 190.936]
 256 MiB sparse private-anon           |    0.049 [   0.046..   0.117] |         246 |         0 |    3.336 [   3.250..   4.267] |    3.388 [   3.297..   4.384]
 256 MiB sparse shared-anon (unforked) |    9.552 [   9.374..  12.553] |     2823220 |     10496 |    0.156 [   0.150..   0.195] |    9.702 [   9.530..  12.748]
 256 MiB alloc_extent (cal)            |  170.539 [ 168.588.. 185.063] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            |  955.527 [ 953.033.. 960.957] |  1073750724 |    262144 |   32.633 [  32.279..  37.789] |  989.840 [ 987.558.. 993.339]
1024 MiB dense  private-anon           |    0.110 [   0.096..   0.113] |         246 |         0 |  443.011 [ 406.350.. 471.403] |  443.123 [ 406.446.. 471.516]
1024 MiB sparse shared-anon            |  695.303 [ 688.505.. 829.097] |    10985408 |    262144 |    0.717 [   0.644..   0.804] |  696.107 [ 689.149.. 829.843]
1024 MiB sparse private-anon           |    0.051 [   0.050..   0.108] |         246 |         0 |   13.965 [  12.498..  16.458] |   14.017 [  12.549..  16.567]
1024 MiB alloc_extent (cal)            |  668.233 [ 662.083.. 689.130] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    3.177 [   3.161..   3.603] |    3.400 [   3.386..   3.696] |    16777216 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    3.176 [   3.158..   3.243] |    3.728 [   3.688..   3.830] |    16777510 |      171259
  16 MiB dense  private-anon           | nothing written |    0.010 [   0.008..   0.029] |    0.073 [   0.064..   0.075] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.158 [   0.154..   0.180] |    0.446 [   0.418..   1.870] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    1.761 [   1.737..   2.021] |    3.384 [   3.379..   8.774] |    16777216 |         262
  16 MiB dense  shared-anon (live)     | 1% rewritten    |    1.750 [   1.734..   1.791] |    5.840 [   3.696..   8.294] |    16777510 |      171259
  16 MiB dense  shared-anon (stop)     | full (stop)     |    4.415 [   4.365..   4.489] |   12.550 [  12.303..  30.811] |           0 |    16777638
  16 MiB sparse shared-anon            | nothing written |    4.141 [   4.127..   4.168] |    1.467 [   1.453..   1.482] |      167936 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    4.113 [   4.097..   4.122] |    1.609 [   1.596..   1.632] |      171144 |        7432
  16 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.010] |    0.044 [   0.039..   0.057] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.007] |    0.116 [   0.106..   0.160] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    1.801 [   1.750..   1.803] |    1.625 [   1.592..   3.827] |      167936 |         262
  16 MiB sparse shared-anon (live)     | 1% rewritten    |    1.792 [   1.775..   1.803] |    1.757 [   1.710..   4.838] |      171144 |        7432
  16 MiB sparse shared-anon (stop)     | full (stop)     |    4.143 [   4.127..   4.217] |    3.598 [   3.521..   6.357] |           0 |      172119
  16 MiB sparse shared-anon (unforked) | nothing written |    0.266 [   0.246..   0.296] |    1.661 [   0.373..   1.724] |      167936 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.252 [   0.244..   0.272] |    1.516 [   0.466..   1.880] |      170775 |       10862
 256 MiB dense  shared-anon            | nothing written |  116.917 [ 115.464.. 124.963] |  100.354 [  98.625.. 105.896] |   268435456 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |  114.782 [ 112.933.. 118.092] |  104.754 [ 102.452.. 111.645] |   268438737 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.009 [   0.008..   0.014] |    0.094 [   0.082..   0.109] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.732 [   2.727..   2.799] |    5.099 [   4.925..   8.771] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |  104.384 [ 100.244.. 110.258] |   95.868 [  95.125.. 124.649] |   268435456 |         262
 256 MiB dense  shared-anon (live)     | 1% rewritten    |  102.759 [ 102.047.. 106.218] |  101.643 [  99.621.. 110.266] |   268438737 |     2735662
 256 MiB dense  shared-anon (stop)     | full (stop)     |  109.615 [ 108.155.. 114.471] |  257.239 [ 226.355.. 272.248] |           0 |   268437858
 256 MiB sparse shared-anon            | nothing written |  105.767 [ 101.796.. 141.962] |   53.254 [  51.490..  81.525] |     2686976 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |  107.522 [ 101.145.. 117.666] |   56.057 [  51.492..  66.419] |     2709838 |       50655
 256 MiB sparse private-anon           | nothing written |    0.009 [   0.008..   0.012] |    0.066 [   0.063..   0.090] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.011 [   0.009..   0.012] |    0.525 [   0.494..   0.548] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |  103.625 [ 101.500.. 104.749] |   58.693 [  51.939..  77.550] |     2686976 |         262
 256 MiB sparse shared-anon (live)     | 1% rewritten    |  102.318 [ 101.153.. 108.412] |   51.549 [  49.702..  84.431] |     2709838 |       50655
 256 MiB sparse shared-anon (stop)     | full (stop)     |  103.244 [  99.736.. 106.570] |  252.126 [ 185.392.. 284.659] |           0 |     2748663
 256 MiB sparse shared-anon (unforked) | nothing written |    5.198 [   5.043..   7.736] |    7.153 [   7.049..   7.929] |     2686976 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    5.510 [   5.350..   6.502] |    7.595 [   7.435..   7.892] |     2708226 |      110228
1024 MiB dense  shared-anon            | nothing written |  431.079 [ 420.358.. 445.027] |  414.204 [ 409.259.. 435.685] |  1073741824 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |  434.162 [ 420.217.. 442.032] |  428.708 [ 424.348.. 438.785] |  1073750596 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.013 [   0.012..   0.014] |    0.099 [   0.085..   4.265] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   11.854 [  11.799..  11.925] |   19.946 [  19.898..  20.186] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |  396.688 [ 394.076.. 401.919] |  403.014 [ 391.632.. 531.424] |  1073741824 |         262
1024 MiB dense  shared-anon (live)     | 1% rewritten    |  399.102 [ 394.297.. 456.693] |  425.682 [ 419.235..1587.281] |  1073750596 |    10933715
1024 MiB dense  shared-anon (stop)     | full (stop)     |  422.857 [ 419.454.. 433.471] |  957.129 [ 931.468..1066.521] |           0 |  1073750724
1024 MiB sparse shared-anon            | nothing written |  408.663 [ 404.441.. 416.133] |  228.712 [ 225.429.. 443.400] |    10739712 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |  408.129 [ 403.086.. 410.874] |  230.953 [ 227.427.. 613.467] |    10823580 |      194588
1024 MiB sparse private-anon           | nothing written |    0.008 [   0.008..   0.013] |    0.068 [   0.065..   0.083] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.017 [   0.014..   0.017] |    1.620 [   1.603..   1.660] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |  400.744 [ 393.134.. 415.053] |  230.267 [ 225.401.. 748.025] |    10739712 |         262
1024 MiB sparse shared-anon (live)     | 1% rewritten    |  398.379 [ 390.093.. 407.347] |  230.884 [ 226.727.. 233.147] |    10823580 |      194588
1024 MiB sparse shared-anon (stop)     | full (stop)     |  411.546 [ 406.229.. 420.582] |  383.095 [ 375.746.. 525.653] |           0 |    10985408
```

#### After run 3

```text
=== rvisor-warden-snapshot Issue #100 & M3 Benchmark (3 trials, medians & [min..max] spread) ===

--- Section 6: Shared anonymous memory across a restore (LocalDirStore, 5 trials, cold) ---
Shape: `shared-anon` builds one full-mapping extent (post-`fork` shape: fork materialises every gap); `shared-anon (unforked)` faults 1-in-100 pages via mmap+copy_out (single process: objects only for resident ranges).
Case                                   | Restore [ms]                  |   RestReadB | ResFrames | Touch [ms]                    | Restore+Touch [ms]           
---------------------------------------+-------------------------------+-------------+-----------+-------------------------------+------------------------------
  16 MiB dense  shared-anon            |   12.233 [   7.294..  15.736] |    16777638 |      4096 |    0.397 [   0.370..   0.479] |   12.605 [   7.691..  16.215]
  16 MiB dense  private-anon           |    0.049 [   0.047..   0.075] |         246 |         0 |    3.399 [   3.342..   3.466] |    3.458 [   3.389..   3.532]
  16 MiB sparse shared-anon            |    1.562 [   1.536..   5.781] |      172119 |      4096 |    0.005 [   0.005..   0.005] |    1.567 [   1.541..   5.787]
  16 MiB sparse private-anon           |    0.031 [   0.027..   0.073] |         246 |         0 |    0.101 [   0.098..   0.212] |    0.132 [   0.125..   0.285]
  16 MiB sparse shared-anon (unforked) |    0.392 [   0.382..   0.584] |      176668 |       656 |    0.007 [   0.006..   0.007] |    0.399 [   0.389..   0.591]
  16 MiB alloc_extent (cal)            |    1.177 [   1.159..   1.235] |           - |      4096 | -                             | -                            
 256 MiB dense  shared-anon            |  230.275 [ 230.058.. 233.456] |   268437858 |     65536 |    9.333 [   9.218..   9.394] |  239.669 [ 239.414.. 242.789]
 256 MiB dense  private-anon           |    0.087 [   0.085..   0.116] |         246 |         0 |   99.010 [  98.097.. 104.128] |   99.100 [  98.182.. 104.243]
 256 MiB sparse shared-anon            |  169.712 [ 168.767.. 182.686] |     2748663 |     65536 |    0.132 [   0.124..   0.158] |  169.862 [ 168.898.. 182.810]
 256 MiB sparse private-anon           |    0.043 [   0.040..   0.081] |         246 |         0 |    3.100 [   3.021..  15.443] |    3.142 [   3.061..  15.485]
 256 MiB sparse shared-anon (unforked) |    7.788 [   7.634..  16.161] |     2823220 |     10496 |    0.147 [   0.145..   0.160] |    7.934 [   7.791..  16.321]
 256 MiB alloc_extent (cal)            |  164.887 [ 162.574.. 174.143] |           - |     65536 | -                             | -                            
1024 MiB dense  shared-anon            | 1361.629 [ 940.531..1864.683] |  1073750724 |    262144 |   32.345 [  32.163..  32.713] | 1394.342 [ 972.694..1897.028]
1024 MiB dense  private-anon           |    0.104 [   0.101..   0.124] |         246 |         0 |  481.727 [ 470.158.. 833.751] |  481.827 [ 470.280.. 833.874]
1024 MiB sparse shared-anon            |  693.039 [ 689.186.. 708.332] |    10985408 |    262144 |    0.629 [   0.613..   0.647] |  693.668 [ 689.833.. 708.979]
1024 MiB sparse private-anon           |    0.053 [   0.051..   1.821] |         246 |         0 |   14.297 [  12.867..  30.411] |   14.348 [  12.918..  32.233]
1024 MiB alloc_extent (cal)            |  651.421 [ 649.451.. 656.271] |           - |    262144 | -                             | -                            
Calibration note: `alloc_extent (cal)` times ExtentPool::alloc_extent alone (timer stopped before release_range; fresh pool per trial). BenchHost::alloc_region allocates both `pages` and `baseline` (2x extent size) via __rust_alloc and eagerly zeroes every 4 KiB page of both buffers. This row shows the order of the harness's allocation cost inside a full-mapping `shared-anon` Restore; it is not a term to subtract: it varies between runs, has been seen above a Restore of the same size at 1024 MiB, and at 16 MiB has been seen both near a Restore and far below one.
Unforked manifest ( 16 MiB sparse): 41 shared-anon objects, total 2686976 B (656 pages, 16.0% of 16 MiB); 82 VMAs (41 backed, 41 demand-zero gaps)
Unforked manifest (256 MiB sparse): 656 shared-anon objects, total 42991616 B (10496 pages, 16.0% of 256 MiB); 1312 VMAs (656 backed, 656 demand-zero gaps)

--- Section 6b: Delta after restore (LocalDirStore, 5 trials, filter_false_dirty=on) ---
Workload note: `nothing written` and `1% rewritten` each run as the first delta on a fresh restore per trial (`(live)` runs as the first delta after a fresh full snapshot on a fresh sandbox per trial); for sparse cases `1% rewritten` rewrites 1 in 100 of the pages that were written, not of the mapping.
Dirty-bit note: when restore populates a shared-anon extent via ExtentPool::copy_to_guest, every restored non-zero page remains marked software-dirty in ExtentPool and is drained during STW on the first post-restore delta, whereas a never-restored `(live)` sandbox's prior full snapshot already drained those bits. At 16 MiB the restored rows have been slower than `(live)` even for the sparse object, which has few dirty pages; the cause of that is not established.
Case                                   | Workload        | STW Pause [ms]                | Commit [ms]                   |       ReadB |      WriteB
---------------------------------------+-----------------+-------------------------------+-------------------------------+-------------+------------
  16 MiB dense  shared-anon            | nothing written |    0.130 [   0.130..   0.157] |    0.300 [   0.276..   0.310] |           0 |         262
  16 MiB dense  shared-anon            | 1% rewritten    |    0.179 [   0.156..   0.206] |    0.645 [   0.619..   0.677] |      168230 |      171259
  16 MiB dense  private-anon           | nothing written |    0.008 [   0.008..   0.010] |    0.077 [   0.073..   0.088] |           0 |         246
  16 MiB dense  private-anon           | 1% rewritten    |    0.156 [   0.153..   0.160] |    0.439 [   0.435..   0.458] |      168390 |      171243
  16 MiB dense  shared-anon (live)     | nothing written |    0.092 [   0.089..   0.120] |    0.242 [   0.235..   0.278] |           0 |         262
  16 MiB dense  shared-anon (live)     | 1% rewritten    |    0.149 [   0.142..   0.168] |    0.641 [   0.612..   0.678] |      168230 |      171259
  16 MiB dense  shared-anon (stop)     | full (stop)     |    0.239 [   0.234..   0.263] |   15.134 [  13.008..  18.029] |           0 |    16777638
  16 MiB sparse shared-anon            | nothing written |    0.078 [   0.076..   0.103] |    0.297 [   0.271..   0.589] |           0 |         262
  16 MiB sparse shared-anon            | 1% rewritten    |    0.109 [   0.080..   0.121] |    0.392 [   0.360..   1.573] |        7304 |        7432
  16 MiB sparse private-anon           | nothing written |    0.006 [   0.005..   0.008] |    0.042 [   0.041..   0.062] |           0 |         246
  16 MiB sparse private-anon           | 1% rewritten    |    0.005 [   0.005..   0.007] |    0.120 [   0.109..   0.145] |       12298 |        7076
  16 MiB sparse shared-anon (live)     | nothing written |    0.087 [   0.083..   0.088] |    0.244 [   0.232..   0.281] |           0 |         262
  16 MiB sparse shared-anon (live)     | 1% rewritten    |    0.093 [   0.091..   0.096] |    0.370 [   0.343..   0.426] |        7304 |        7432
  16 MiB sparse shared-anon (stop)     | full (stop)     |    0.014 [   0.013..   0.014] |    3.430 [   3.380..   4.570] |           0 |      172119
  16 MiB sparse shared-anon (unforked) | nothing written |    0.063 [   0.062..   0.092] |    0.119 [   0.118..   0.144] |           0 |        4061
  16 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.064 [   0.060..   0.095] |    0.218 [   0.208..   0.252] |        6935 |       10862
 256 MiB dense  shared-anon            | nothing written |    3.125 [   3.101..   3.676] |    4.991 [   4.621..   5.358] |           0 |         262
 256 MiB dense  shared-anon            | 1% rewritten    |    5.277 [   5.118..   6.029] |    9.393 [   9.112..  10.547] |     2690257 |     2735662
 256 MiB dense  private-anon           | nothing written |    0.009 [   0.008..   0.014] |    0.110 [   0.086..   2.267] |           0 |         246
 256 MiB dense  private-anon           | 1% rewritten    |    2.757 [   2.735..   2.782] |    6.777 [   4.969..   7.472] |     2692397 |     2735646
 256 MiB dense  shared-anon (live)     | nothing written |    4.677 [   3.812..   5.677] |    4.952 [   4.578..   6.624] |           0 |         262
 256 MiB dense  shared-anon (live)     | 1% rewritten    |    6.583 [   6.400..   6.783] |   14.354 [  10.714..  15.523] |     2690257 |     2735662
 256 MiB dense  shared-anon (stop)     | full (stop)     |    4.057 [   4.027..   4.079] |  313.878 [ 305.913.. 361.406] |           0 |   268437858
 256 MiB sparse shared-anon            | nothing written |    2.599 [   2.412..   2.748] |    5.758 [   4.922..  10.119] |           0 |         262
 256 MiB sparse shared-anon            | 1% rewritten    |    2.936 [   2.640..   2.991] |    5.423 [   5.302..   9.394] |       51534 |       50655
 256 MiB sparse private-anon           | nothing written |    0.008 [   0.008..   0.010] |    0.072 [   0.070..   0.078] |           0 |         246
 256 MiB sparse private-anon           | 1% rewritten    |    0.009 [   0.009..   0.011] |    0.514 [   0.478..   0.546] |       90033 |       59293
 256 MiB sparse shared-anon (live)     | nothing written |    2.548 [   2.486..   2.610] |    4.278 [   4.083..   5.636] |           0 |         262
 256 MiB sparse shared-anon (live)     | 1% rewritten    |    2.715 [   2.655..   2.759] |    4.560 [   4.416..   4.608] |       51534 |       50655
 256 MiB sparse shared-anon (stop)     | full (stop)     |    0.056 [   0.056..   0.057] |   87.312 [  86.673..  87.510] |           0 |     2748663
 256 MiB sparse shared-anon (unforked) | nothing written |    0.846 [   0.828..   0.927] |    0.872 [   0.864..   0.933] |           0 |       61871
 256 MiB sparse shared-anon (unforked) | 1% rewritten    |    0.857 [   0.835..   0.883] |    1.306 [   1.284..   1.375] |       49922 |      110228
1024 MiB dense  shared-anon            | nothing written |   26.010 [  25.510..  26.128] |   21.336 [  21.013..  26.425] |           0 |         262
1024 MiB dense  shared-anon            | 1% rewritten    |   47.752 [  44.153..  48.395] |   39.319 [  38.880.. 133.230] |    10748484 |    10933715
1024 MiB dense  private-anon           | nothing written |    0.012 [   0.009..   0.015] |    0.117 [   0.107..   0.137] |           0 |         246
1024 MiB dense  private-anon           | 1% rewritten    |   12.039 [  12.009..  13.176] |   19.999 [  19.669..  21.309] |    10757122 |    10933699
1024 MiB dense  shared-anon (live)     | nothing written |   27.773 [  27.296..  28.643] |   24.613 [  23.201..  27.387] |           0 |         262
1024 MiB dense  shared-anon (live)     | 1% rewritten    |   51.550 [  50.965..  51.999] |   46.160 [  45.025..  54.039] |    10748484 |    10933715
1024 MiB dense  shared-anon (stop)     | full (stop)     |   17.295 [  17.160..  17.437] | 1025.212 [ 962.372..1237.885] |           0 |  1073750724
1024 MiB sparse shared-anon            | nothing written |   20.223 [  19.910..  20.387] |   26.787 [  26.044..  27.668] |           0 |         262
1024 MiB sparse shared-anon            | 1% rewritten    |   21.064 [  20.574..  22.885] |   28.652 [  28.196..  31.265] |      194460 |      194588
1024 MiB sparse private-anon           | nothing written |    0.009 [   0.009..   0.011] |    0.094 [   0.088..   1.426] |           0 |         246
1024 MiB sparse private-anon           | 1% rewritten    |    0.017 [   0.016..   0.019] |    2.851 [   1.668..   3.719] |      346539 |      227711
1024 MiB sparse shared-anon (live)     | nothing written |   18.736 [  17.996..  19.583] |   26.494 [  26.261..  27.038] |           0 |         262
1024 MiB sparse shared-anon (live)     | 1% rewritten    |   20.379 [  19.668..  21.648] |   28.974 [  28.695..  32.540] |      194460 |      194588
1024 MiB sparse shared-anon (stop)     | full (stop)     |    0.202 [   0.192..   0.224] |  424.153 [ 383.940.. 661.010] |           0 |    10985408
```


## Fetch from the fault or from the blob unit (#1980)

Three consecutive optimized runs at `acd504b6` on a shared Intel Xeon 6975P-C virtual
machine (192 vCPUs), x86-64 Linux 7.0.0-1017-aws, Ubuntu 24.04.5, rustc 1.100.0,
Cargo's `bench` profile. Each run is

```sh
cargo bench -p rvisor-warden-snapshot --bench snapshot_s3_nvme_sweep
```

with `RVISOR_BENCH_NVME_DIR` pointing at a fresh directory on the host's ext4 root
volume and the default 64 MiB working set. The one-minute load average at the start
of the runs was 12.8, 7.4 and 4.6; the load was other users of the host. The harness
is the one of the section above: a stand-in platform, a fresh guest address space per
restore, a local page cache that can be warm, MockS3 on loopback. The AWS S3 column is
empty because the runs were given no AWS credentials.

One invocation measures both ways of choosing what a fault on a lazily restored page
reads, at six unit sizes:

- **fault** (`RestoreOptions::blob_aligned_fetch = false`, the behaviour before this
  change): the read starts at the faulting page and runs forward for up to
  `fetch_unit_pages`, clamped to the extent.
- **blob unit** (`true`): the read is the `fetch_unit_pages` unit of the blob that
  holds the page, counted from byte zero of the blob and clamped to the extent, so it
  can start before the faulting page.

`BlobReads` and `ReadAmp` are the same in all three runs. `ReadAmp` is bytes returned
by the blob store over bytes the pass touched. Times are the lowest and highest of
the three runs.

**Ascending, 16 MiB (Suite 2a).** Both shapes make the same reads and fetch each byte
once at every unit size (256, 64, 32, 16, 4, 2 reads at
64 KiB through 8 MiB). Local times differ by under 1.6 ms between the shapes. MockS3
times overlap except at 64 KiB, where the blob-unit row took 62.58–69.28 ms and the
fault row 48.51–58.19 ms for the same 256 reads and the same bytes. The blob-unit rows
run after the fault rows in one process; the cause was not looked for, and nothing is
decided from the ascending times.

**Descending, 16 MiB, last page first (Suite 2c).**

| unit | reads, fault | ReadAmp, fault | local, fault (ms) | MockS3, fault (ms) | reads, blob unit | ReadAmp, blob unit | local, blob unit (ms) | MockS3, blob unit (ms) |
|---|---|---|---|---|---|---|---|---|
| 64 KiB | 4096 | 15.94x | 157.34–202.24 | 781.99–860.45 | 256 | 1.00x | 6.61–6.85 | 57.93–69.53 |
| 256 KiB | 4096 | 63.02x | 715.07–787.92 | 1507.61–1548.57 | 64 | 1.00x | 6.05–6.29 | 28.73–32.82 |
| 512 KiB | 4096 | 124.03x | 1247.94–1273.06 | 3094.97–3361.78 | 32 | 1.00x | 5.45–155.65 | 24.40–30.48 |
| 1 MiB | 4096 | 240.06x | 2847.67–2957.22 | 5432.19–6063.02 | 16 | 1.00x | 6.37–8.54 | 19.01–22.30 |
| 4 MiB | 4096 | 768.25x | 9486.62–10106.37 | 14307.47–14654.31 | 4 | 1.00x | 7.74–8.63 | 18.35–21.52 |
| 8 MiB | 4096 | 1024.50x | 8905.87–10169.10 | 13522.36–14307.45 | 2 | 1.00x | 7.34–8.33 | 18.02–21.39 |

Read from the fault, every one of the 4096 faults reads a full unit forward and all
but the first page of it is already present, so the bytes fetched grow with the unit.
Read by blob unit, a descending pass makes the reads of an ascending one. The 155.65 ms
in the 512 KiB blob-unit row is one run; the other two are 7.23 ms and 5.45 ms.

**Scattered, 256 reads of 4 KiB across 48 MiB, 248 distinct pages (Suite 2b).**

| unit | reads, fault | ReadAmp, fault | local p95, fault (µs) | local total, fault (ms) | MockS3 total, fault (ms) | reads, blob unit | ReadAmp, blob unit | local p95, blob unit (µs) | local total, blob unit (ms) | MockS3 total, blob unit (ms) |
|---|---|---|---|---|---|---|---|---|---|---|
| 64 KiB | 219 | 14.10x | 24.2–25.5 | 4.72–4.86 | 41.94–49.84 | 215 | 13.87x | 24.4–25.3 | 4.49–4.89 | 40.10–55.79 |
| 256 KiB | 149 | 37.85x | 84.3–86.5 | 10.90–11.03 | 50.87–67.38 | 136 | 35.10x | 87.7–91.9 | 9.59–10.13 | 44.21–52.28 |
| 512 KiB | 109 | 54.77x | 169.0–180.8 | 15.37–16.16 | 60.21–72.41 | 88 | 45.42x | 172.9–178.8 | 12.56–13.28 | 47.81–53.61 |
| 1 MiB | 78 | 75.44x | 355.1–365.8 | 22.59–23.38 | 77.32–81.60 | 48 | 49.55x | 321.2–353.2 | 14.37–15.13 | 46.18–49.22 |
| 4 MiB | 40 | 125.04x | 1441.2–1504.2 | 62.24–66.81 | 104.88–121.01 | 12 | 49.55x | 8.0–20.8 | 16.18–16.90 | 42.10–48.21 |
| 8 MiB | 28 | 179.25x | 2311.2–2512.7 | 87.40–103.81 | 120.53–138.88 | 6 | 49.55x | 5.1–5.3 | 16.28–17.98 | 35.69–39.58 |

The scattered pass reads each unit of the blob at most once, so fewer reads and fewer
bytes at every unit size, and the bytes stop growing at 49.55 times the touched bytes,
which is every blob the pass touches read once. Read from the fault, two faults in one
unit read overlapping ranges and the bytes keep growing with the unit. At 256 KiB the
difference is small: 136 reads against 149, 35.10x against 37.85x, 9.59–10.13 ms
against 10.90–11.03 ms on the local store, with p95 a few microseconds higher. From
1 MiB up the local and MockS3 totals of the blob-unit rows are below the fault rows in
every run. The p95 of the 4 MiB and 8 MiB blob-unit rows is small because fewer than
one fault in twenty reads anything; the total column carries those reads.

### What this decides

`RestoreOptions::resume` reads by blob unit. A descending or out-of-order walk no
longer fetches a byte more than once, an ascending walk is unchanged in reads and
bytes, and no row here fetches more bytes by blob unit than from the fault. The unit
size stays where it was; this record does not choose it.

### What was not run

- The snapshot is a full capture, where every extent starts at byte zero of its blob,
  so a unit counted from the blob and one counted from the extent are the same ranges
  here. Counting from the blob is held by a test on a delta capture
  (`blob_aligned_fetch_never_reads_across_a_unit_boundary_of_the_blob`), not by a
  number in this record.
- Two faults in one unit at the same time: each reads the unit. The harness faults
  from one thread.
- A fill unit larger than the page-in unit, shared between faults or between
  sandboxes (the worker pager), and warm against per-file cold runs.
- Which order a real guest or the GPU helper touches pages in, a real guest, AWS S3,
  arm64.

### Raw output (three runs, Suite 2)

##### run 1

```text
--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    | fault      |       256 |   1.00x |          6.67 ms |         48.51 ms |                —
256 KiB / 64p   | fault      |        64 |   1.00x |          5.77 ms |         21.67 ms |                —
512 KiB / 128p  | fault      |        32 |   1.00x |          4.80 ms |         19.14 ms |                —
1 MiB / 256p    | fault      |        16 |   1.00x |          5.19 ms |         18.95 ms |                —
4 MiB / 1024p   | fault      |         4 |   1.00x |          6.43 ms |         16.55 ms |                —
8 MiB / 2048p   | fault      |         2 |   1.00x |          7.41 ms |         15.70 ms |                —
64 KiB / 16p    | blob unit  |       256 |   1.00x |          6.34 ms |         63.40 ms |                —
256 KiB / 64p   | blob unit  |        64 |   1.00x |          4.55 ms |         22.52 ms |                —
512 KiB / 128p  | blob unit  |        32 |   1.00x |          4.54 ms |         18.61 ms |                —
1 MiB / 256p    | blob unit  |        16 |   1.00x |          5.17 ms |         17.27 ms |                —
4 MiB / 1024p   | blob unit  |         4 |   1.00x |          6.33 ms |         17.17 ms |                —
8 MiB / 2048p   | blob unit  |         2 |   1.00x |          5.99 ms |         14.57 ms |                —

--- Suite 2c: fetch_unit descending 16.0 MiB cold fault, last page first (BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    | fault      |      4096 |  15.94x |        157.34 ms |        803.00 ms |                —
256 KiB / 64p   | fault      |      4096 |  63.02x |        715.07 ms |       1511.65 ms |                —
512 KiB / 128p  | fault      |      4096 | 124.03x |       1272.68 ms |       3144.96 ms |                —
1 MiB / 256p    | fault      |      4096 | 240.06x |       2849.56 ms |       5432.19 ms |                —
4 MiB / 1024p   | fault      |      4096 | 768.25x |      10106.37 ms |      14307.47 ms |                —
8 MiB / 2048p   | fault      |      4096 | 1024.50x |       8905.87 ms |      13522.36 ms |                —
64 KiB / 16p    | blob unit  |       256 |   1.00x |          6.85 ms |         58.51 ms |                —
256 KiB / 64p   | blob unit  |        64 |   1.00x |          6.29 ms |         28.73 ms |                —
512 KiB / 128p  | blob unit  |        32 |   1.00x |        155.65 ms |         30.48 ms |                —
1 MiB / 256p    | blob unit  |        16 |   1.00x |          7.59 ms |         19.02 ms |                —
4 MiB / 1024p   | blob unit  |         4 |   1.00x |          7.96 ms |         20.66 ms |                —
8 MiB / 2048p   | blob unit  |         2 |   1.00x |          8.33 ms |         21.39 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault, total for the pass (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp | LocalDirStore                 | MockS3                        | AWS S3                       
----------------+------------+-----------+---------+-------------------------------+-------------------------------+------------------------------
64 KiB / 16p    | fault      |       219 |  14.10x |   21.1 /   24.5 us,   4.86 ms |  178.3 /  223.2 us,  41.94 ms | —                            
256 KiB / 64p   | fault      |       149 |  37.85x |   56.0 /   85.8 us,  11.03 ms |  305.4 /  413.9 us,  50.87 ms | —                            
512 KiB / 128p  | fault      |       109 |  54.77x |    5.1 /  170.6 us,  15.41 ms |    5.9 /  674.1 us,  63.81 ms | —                            
1 MiB / 256p    | fault      |        78 |  75.44x |    4.6 /  357.5 us,  23.02 ms |    5.3 / 1154.8 us,  77.32 ms | —                            
4 MiB / 1024p   | fault      |        40 | 125.04x |    4.4 / 1504.2 us,  66.81 ms |    4.8 / 3686.5 us, 121.01 ms | —                            
8 MiB / 2048p   | fault      |        28 | 179.25x |    4.5 / 2311.2 us,  89.47 ms |    4.7 / 5189.1 us, 134.15 ms | —                            
64 KiB / 16p    | blob unit  |       215 |  13.87x |   20.7 /   24.4 us,   4.83 ms |  178.1 /  224.4 us,  41.01 ms | —                            
256 KiB / 64p   | blob unit  |       136 |  35.10x |   46.0 /   88.6 us,   9.61 ms |  311.0 /  356.5 us,  47.19 ms | —                            
512 KiB / 128p  | blob unit  |        88 |  45.42x |    4.5 /  172.9 us,  12.93 ms |    5.1 /  596.0 us,  51.00 ms | —                            
1 MiB / 256p    | blob unit  |        48 |  49.55x |    4.3 /  353.2 us,  15.13 ms |    4.7 / 1040.8 us,  49.22 ms | —                            
4 MiB / 1024p   | blob unit  |        12 |  49.55x |    3.9 /    8.0 us,  16.58 ms |    4.2 /    6.5 us,  48.21 ms | —                            
8 MiB / 2048p   | blob unit  |         6 |  49.55x |    3.9 /    5.3 us,  17.03 ms |    4.1 /    6.0 us,  39.58 ms | —                            
```

##### run 2

```text
--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    | fault      |       256 |   1.00x |          6.53 ms |         58.19 ms |                —
256 KiB / 64p   | fault      |        64 |   1.00x |          5.39 ms |         23.37 ms |                —
512 KiB / 128p  | fault      |        32 |   1.00x |          4.63 ms |         21.47 ms |                —
1 MiB / 256p    | fault      |        16 |   1.00x |          5.56 ms |         16.89 ms |                —
4 MiB / 1024p   | fault      |         4 |   1.00x |          6.61 ms |         15.43 ms |                —
8 MiB / 2048p   | fault      |         2 |   1.00x |          7.53 ms |         14.17 ms |                —
64 KiB / 16p    | blob unit  |       256 |   1.00x |          6.43 ms |         62.58 ms |                —
256 KiB / 64p   | blob unit  |        64 |   1.00x |          5.13 ms |         22.27 ms |                —
512 KiB / 128p  | blob unit  |        32 |   1.00x |          4.25 ms |         18.35 ms |                —
1 MiB / 256p    | blob unit  |        16 |   1.00x |          5.01 ms |         17.01 ms |                —
4 MiB / 1024p   | blob unit  |         4 |   1.00x |          6.35 ms |         15.33 ms |                —
8 MiB / 2048p   | blob unit  |         2 |   1.00x |          6.41 ms |         12.81 ms |                —

--- Suite 2c: fetch_unit descending 16.0 MiB cold fault, last page first (BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    | fault      |      4096 |  15.94x |        202.24 ms |        781.99 ms |                —
256 KiB / 64p   | fault      |      4096 |  63.02x |        787.92 ms |       1548.57 ms |                —
512 KiB / 128p  | fault      |      4096 | 124.03x |       1247.94 ms |       3094.97 ms |                —
1 MiB / 256p    | fault      |      4096 | 240.06x |       2957.22 ms |       5501.29 ms |                —
4 MiB / 1024p   | fault      |      4096 | 768.25x |       9486.62 ms |      14654.31 ms |                —
8 MiB / 2048p   | fault      |      4096 | 1024.50x |      10000.29 ms |      14307.45 ms |                —
64 KiB / 16p    | blob unit  |       256 |   1.00x |          6.80 ms |         57.93 ms |                —
256 KiB / 64p   | blob unit  |        64 |   1.00x |          6.24 ms |         29.51 ms |                —
512 KiB / 128p  | blob unit  |        32 |   1.00x |          7.23 ms |         24.40 ms |                —
1 MiB / 256p    | blob unit  |        16 |   1.00x |          8.54 ms |         19.01 ms |                —
4 MiB / 1024p   | blob unit  |         4 |   1.00x |          8.63 ms |         21.52 ms |                —
8 MiB / 2048p   | blob unit  |         2 |   1.00x |          7.34 ms |         18.02 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault, total for the pass (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp | LocalDirStore                 | MockS3                        | AWS S3                       
----------------+------------+-----------+---------+-------------------------------+-------------------------------+------------------------------
64 KiB / 16p    | fault      |       219 |  14.10x |   20.3 /   25.5 us,   4.72 ms |  180.7 /  368.5 us,  48.13 ms | —                            
256 KiB / 64p   | fault      |       149 |  37.85x |   54.3 /   86.5 us,  10.90 ms |  304.8 /  488.8 us,  55.96 ms | —                            
512 KiB / 128p  | fault      |       109 |  54.77x |    5.1 /  180.8 us,  16.16 ms |    5.5 /  618.4 us,  60.21 ms | —                            
1 MiB / 256p    | fault      |        78 |  75.44x |    4.9 /  365.8 us,  23.38 ms |    5.0 / 1223.4 us,  81.60 ms | —                            
4 MiB / 1024p   | fault      |        40 | 125.04x |    4.5 / 1471.3 us,  62.24 ms |    4.6 / 3342.0 us, 104.88 ms | —                            
8 MiB / 2048p   | fault      |        28 | 179.25x |    4.6 / 2512.7 us, 103.81 ms |    4.5 / 4795.7 us, 120.53 ms | —                            
64 KiB / 16p    | blob unit  |       215 |  13.87x |   21.1 /   25.3 us,   4.89 ms |  177.5 /  213.5 us,  40.10 ms | —                            
256 KiB / 64p   | blob unit  |       136 |  35.10x |   48.4 /   91.9 us,  10.13 ms |  292.1 /  354.7 us,  44.21 ms | —                            
512 KiB / 128p  | blob unit  |        88 |  45.42x |    4.5 /  178.8 us,  13.28 ms |    4.8 /  563.7 us,  47.81 ms | —                            
1 MiB / 256p    | blob unit  |        48 |  49.55x |    4.2 /  331.0 us,  15.02 ms |    4.5 /  989.4 us,  47.28 ms | —                            
4 MiB / 1024p   | blob unit  |        12 |  49.55x |    4.0 /   11.4 us,  16.90 ms |    4.1 /    6.0 us,  42.10 ms | —                            
8 MiB / 2048p   | blob unit  |         6 |  49.55x |    3.9 /    5.1 us,  17.98 ms |    3.9 /    5.6 us,  37.43 ms | —                            
```

##### run 3

```text
--- Suite 2a: fetch_unit sequential 16.0 MiB cold fault (8 MiB blob_cap Full; BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    | fault      |       256 |   1.00x |          6.51 ms |         56.81 ms |                —
256 KiB / 64p   | fault      |        64 |   1.00x |          5.58 ms |         27.70 ms |                —
512 KiB / 128p  | fault      |        32 |   1.00x |          5.00 ms |         24.57 ms |                —
1 MiB / 256p    | fault      |        16 |   1.00x |          5.29 ms |         19.44 ms |                —
4 MiB / 1024p   | fault      |         4 |   1.00x |          6.54 ms |         17.61 ms |                —
8 MiB / 2048p   | fault      |         2 |   1.00x |          7.47 ms |         16.11 ms |                —
64 KiB / 16p    | blob unit  |       256 |   1.00x |          5.95 ms |         69.28 ms |                —
256 KiB / 64p   | blob unit  |        64 |   1.00x |          5.34 ms |         22.76 ms |                —
512 KiB / 128p  | blob unit  |        32 |   1.00x |          4.24 ms |         18.78 ms |                —
1 MiB / 256p    | blob unit  |        16 |   1.00x |          4.78 ms |         20.72 ms |                —
4 MiB / 1024p   | blob unit  |         4 |   1.00x |          5.88 ms |         14.51 ms |                —
8 MiB / 2048p   | blob unit  |         2 |   1.00x |          6.00 ms |         13.76 ms |                —

--- Suite 2c: fetch_unit descending 16.0 MiB cold fault, last page first (BlobReads/ReadAmp from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp |    LocalDirStore |           MockS3 |           AWS S3
----------------+------------+-----------+---------+------------------+------------------+-----------------
64 KiB / 16p    | fault      |      4096 |  15.94x |        175.83 ms |        860.45 ms |                —
256 KiB / 64p   | fault      |      4096 |  63.02x |        751.78 ms |       1507.61 ms |                —
512 KiB / 128p  | fault      |      4096 | 124.03x |       1273.06 ms |       3361.78 ms |                —
1 MiB / 256p    | fault      |      4096 | 240.06x |       2847.67 ms |       6063.02 ms |                —
4 MiB / 1024p   | fault      |      4096 | 768.25x |       9527.69 ms |      14440.01 ms |                —
8 MiB / 2048p   | fault      |      4096 | 1024.50x |      10169.10 ms |      13751.66 ms |                —
64 KiB / 16p    | blob unit  |       256 |   1.00x |          6.61 ms |         69.53 ms |                —
256 KiB / 64p   | blob unit  |        64 |   1.00x |          6.05 ms |         32.82 ms |                —
512 KiB / 128p  | blob unit  |        32 |   1.00x |          5.45 ms |         24.55 ms |                —
1 MiB / 256p    | blob unit  |        16 |   1.00x |          6.37 ms |         22.30 ms |                —
4 MiB / 1024p   | blob unit  |         4 |   1.00x |          7.74 ms |         18.35 ms |                —
8 MiB / 2048p   | blob unit  |         2 |   1.00x |          7.55 ms |         18.66 ms |                —

--- Suite 2b: fetch_unit random 256-page cold fault p50 / p95 per 4 KiB fault, total for the pass (BlobReads and fetched / distinct touched bytes from LocalDirStore) ---
fetch_unit      | read from  | BlobReads | ReadAmp | LocalDirStore                 | MockS3                        | AWS S3                       
----------------+------------+-----------+---------+-------------------------------+-------------------------------+------------------------------
64 KiB / 16p    | fault      |       219 |  14.10x |   21.0 /   24.2 us,   4.77 ms |  180.2 /  432.4 us,  49.84 ms | —                            
256 KiB / 64p   | fault      |       149 |  37.85x |   55.4 /   84.3 us,  10.94 ms |  320.1 /  640.1 us,  67.38 ms | —                            
512 KiB / 128p  | fault      |       109 |  54.77x |    4.8 /  169.0 us,  15.37 ms |    5.6 /  817.9 us,  72.41 ms | —                            
1 MiB / 256p    | fault      |        78 |  75.44x |    4.7 /  355.1 us,  22.59 ms |    5.2 / 1242.3 us,  81.48 ms | —                            
4 MiB / 1024p   | fault      |        40 | 125.04x |    4.4 / 1441.2 us,  66.18 ms |    4.6 / 3481.3 us, 113.85 ms | —                            
8 MiB / 2048p   | fault      |        28 | 179.25x |    4.4 / 2408.5 us,  87.40 ms |    4.5 / 5167.7 us, 138.88 ms | —                            
64 KiB / 16p    | blob unit  |       215 |  13.87x |   19.9 /   24.5 us,   4.49 ms |  183.1 /  465.4 us,  55.79 ms | —                            
256 KiB / 64p   | blob unit  |       136 |  35.10x |   49.1 /   87.7 us,   9.59 ms |  301.8 /  588.3 us,  52.28 ms | —                            
512 KiB / 128p  | blob unit  |        88 |  45.42x |    4.5 /  173.9 us,  12.56 ms |    4.9 /  769.1 us,  53.61 ms | —                            
1 MiB / 256p    | blob unit  |        48 |  49.55x |    4.2 /  321.2 us,  14.37 ms |    4.4 /  978.2 us,  46.18 ms | —                            
4 MiB / 1024p   | blob unit  |        12 |  49.55x |    3.9 /   20.8 us,  16.18 ms |    3.9 /    9.1 us,  43.37 ms | —                            
8 MiB / 2048p   | blob unit  |         6 |  49.55x |    3.9 /    5.1 us,  16.28 ms |    3.8 /    5.3 us,  35.69 ms | —                            
```
