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
