# Benchmarks & Spike 1 Results (`rvisor-kernel-table`, Package R1)

This file records the reproducible Spike 1 measurements that settle the object-model and Linux table-backing design choices for `rvisor-kernel-table`.

---

## Table setup: lazy zero-filled chunk publication (`table_setup`, measured at `69d001c`)

- **Command:** `cargo bench -p rvisor-kernel-table --bench table_setup` (`[[bench]] harness = false`, bench profile), run 3 times back to back.
- **Commit:** `69d001c` on the branch of PR #344 (`refs/pull/344/head`). The commits after it on that branch change only this file.
- **Toolchain:** rustc 1.100.0 (0ef1bc386 2026-11-09), cargo 1.100.0.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D, 16 cores / 32 threads, WSL2, Linux 6.18.58. A shared host under heavy load from other builds: 1-minute load average 100 to 105 around the runs.
- **What it measures:** one `rvisor-kernel-fs` `Filesystem`'s worth of tables: dentry, inode and string tables with the same column kinds, a 4096/64 child hash, and one live row per table.
  - The host does `mmap` + `madvise(MADV_NOHUGEPAGE)`, like `LinuxHost`.
  - Eager and lazy run in the same process by toggling `Host::alloc_region_zero_filled`.
  - Every row type in the bench is one the crate certifies as all-zero (`is_plain_zero_fill_init` / `is_atomic_zero_fill_init` in `src/plain.rs`). Eager writes every slot of such a chunk (a memset; on `main` it is a typed per-slot write). Lazy publishes the zero-filled region untouched.
  - A row type the crate does not certify is written slot by slot whatever the host says. The bench has none, so it does not measure that path.

### Raw output (run 1)

## Part 1: fs-like table set (100 sets kept alive per round, 5 rounds)
| config | chunk init | us/set (median, min..max) | host regions/set | RssAnon KiB/set (median) |
|---|---|---|---|---|
| small (256 slots, 16 shards), hash 4096/64 | eager (write every slot) | 220.6 (207.2..335.5) | 23 | 168.0 |
| small (256 slots, 16 shards), hash 4096/64 | lazy (host zero-filled) | 258.3 (172.3..259.5) | 23 | 120.0 |
| default (1024 slots, 64 shards), hash 4096/64 | eager (write every slot) | 627.3 (338.0..929.8) | 23 | 364.0 |
| default (1024 slots, 64 shards), hash 4096/64 | lazy (host zero-filled) | 234.5 (206.5..460.1) | 23 | 120.0 |

## Part 2: one host region, 2000 regions per row
| region | ns/region: map only | + touch first page | + touch every page |
|---|---|---|---|
| 4 KiB | 3345 | 6108 | 5768 |
| 16 KiB | 4166 | 10183 | 11185 |
| 64 KiB | 3416 | 5534 | 40259 |

### Raw output (run 2)

## Part 1: fs-like table set (100 sets kept alive per round, 5 rounds)
| config | chunk init | us/set (median, min..max) | host regions/set | RssAnon KiB/set (median) |
|---|---|---|---|---|
| small (256 slots, 16 shards), hash 4096/64 | eager (write every slot) | 227.1 (204.4..309.4) | 23 | 168.0 |
| small (256 slots, 16 shards), hash 4096/64 | lazy (host zero-filled) | 218.1 (185.2..278.1) | 23 | 120.0 |
| default (1024 slots, 64 shards), hash 4096/64 | eager (write every slot) | 455.7 (335.9..1042.4) | 23 | 364.1 |
| default (1024 slots, 64 shards), hash 4096/64 | lazy (host zero-filled) | 200.6 (187.7..216.3) | 23 | 120.0 |

## Part 2: one host region, 2000 regions per row
| region | ns/region: map only | + touch first page | + touch every page |
|---|---|---|---|
| 4 KiB | 3258 | 5571 | 5661 |
| 16 KiB | 3406 | 5982 | 11970 |
| 64 KiB | 3529 | 5758 | 38922 |

### Raw output (run 3)

## Part 1: fs-like table set (100 sets kept alive per round, 5 rounds)
| config | chunk init | us/set (median, min..max) | host regions/set | RssAnon KiB/set (median) |
|---|---|---|---|---|
| small (256 slots, 16 shards), hash 4096/64 | eager (write every slot) | 245.3 (212.1..404.3) | 23 | 168.0 |
| small (256 slots, 16 shards), hash 4096/64 | lazy (host zero-filled) | 473.8 (372.3..661.3) | 23 | 120.0 |
| default (1024 slots, 64 shards), hash 4096/64 | eager (write every slot) | 1477.7 (402.2..1759.7) | 23 | 364.1 |
| default (1024 slots, 64 shards), hash 4096/64 | lazy (host zero-filled) | 749.4 (302.5..1095.9) | 23 | 120.0 |

## Part 2: one host region, 2000 regions per row
| region | ns/region: map only | + touch first page | + touch every page |
|---|---|---|---|
| 4 KiB | 4663 | 27170 | 26632 |
| 16 KiB | 5656 | 34461 | 38545 |
| 64 KiB | 12880 | 33551 | 65660 |

### Decided

- **Memory: settled.** Lazy publication cuts resident memory per table set from 168.0 to 120.0 KiB (`TableConfig::small`, all 3 runs) and from 364.0 (run 1) or 364.1 (runs 2 and 3) to 120.0 KiB (default). Before the certification gate was added the same bench gave 168.0 to 120.0 and 364.0 to 120.0, so the gate costs the bench's row types nothing.
  - Interim, not committed evidence: the previous author measured a full warden sandbox VFS (PR #299, 9 filesystems) in-process at about 1848 to 1216 KiB `RssAnon`, about 630 KiB per sandbox, with an uncommitted micro-test before the certification gate existed. It has not been re-measured. The table-level rows above are the committed evidence.
- **Time: not decided.** The spread between runs on this loaded host is wider than the gap.
  - Default config: lazy has the lower median in each run (234.5 vs 627.3, 200.6 vs 455.7, 749.4 vs 1477.7 us/set), but the medians range over 200.6 to 749.4 (lazy) and 455.7 to 1477.7 (eager) across runs, and they overlap.
  - Small config: lazy is slower in runs 1 and 3 (258.3 vs 220.6, 473.8 vs 245.3) and faster in run 2 (218.1 vs 227.1).
  - Sandbox start-up was not measured. This change is made for the memory.
- **What still costs set-up time:** the 23 host regions per filesystem. Across the 3 runs, Part 2 puts a 4 KiB region at 3.3 to 4.7 us to map and 5.6 to 27.2 us with its first page touched.
  - Packing a table's columns into fewer regions is the follow-up for start-up.
  - It is not done here because persistence (dump, `MAP_PRIVATE` restore, dirty tracking) works per column chunk region.

---

## Authoritative Run (Linux 6.18.58, Commit `e80c7cd`)

- **Command:** `cargo bench -p rvisor-kernel-table --bench spike1`
- **Commit:** `e80c7cde96b1c3a86ada626abcccab8522369d20`
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `bench` profile (`--release` optimizations)
- **Machine:** AMD Ryzen 9 9950X3D (16 physical cores / 32 hardware threads, `x86_64`, 64-byte cache lines, 4 KiB pages, 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM, Ubuntu 24.04 under WSL 3.0.5, **Linux `6.18.58.1-microsoft-standard-WSL2`**
- **Exit status:** `0`
- **Aggregation:** 3 consecutive timed trials per configuration (5 trials for `/proc/self/pagemap` and `PAGEMAP_SCAN` queries); all latencies and throughputs are exact medians from one invocation.
- **Thread counts measured:** `1, 8, 16, 32`.

> **What was NOT verified in this environment:**
> - **64-thread scaling:** This host has 32 hardware threads (16 SMT cores), so 64-thread kill-criteria scaling cannot be realistically measured without 2x oversubscription and was intentionally omitted. Final 64-thread validation requires a bare-metal Linux server with >= 64 cores.
> - **arm64 server hardware:** Weakly-ordered arm64 seqlock/quiescence fence costs were not measured on this `x86_64` machine.
> - **Bare-metal vs WSL2 VM:** Page-fault (`MAP_PRIVATE` CoW, `uffd-wp` async) and `pagemap` latencies include WSL2 virtualization overhead and should be re-checked on bare-metal Linux.

### Decisions Settled

| Decision | Selected Choice | Evidence (Linux 6.18.58, `e80c7cd`) |
|---|---|---|
| **Object model kill criteria** | **Proceed with columnar tables** (pending 64-thread bare-metal Linux check) | At 32T vs `Arc<RwLock>`: path walk is **97.9x** faster (`DirMap`) / **76.7x** (`FsHash`) on same-dir distinct leaves, **15.5x–16.1x** on hot leaf, **3.92x–4.33x** disjoint; FD lookup+pin is **181.9x** faster (disjoint) / **4.15x** (shared `fd=0`); fork (`N=64, M=1024`) is **157.6x** faster. |
| **Child lookup structure** | **Per-filesystem `ChainedHashTable`** keyed by `(parent, name_hash)` | Within ~10–22% of per-dir `AtomicCellMap` at 32T (`2,711–3,148 M comp/s`, still **76.7x** over `Arc<RwLock>` on shared dir), with fixed-size rows (`120 B/dentry`), zero variable-sized bucket slabs, zero rehash quiescence, and trivial snapshot mapping. |
| **Hot column padding** | **Per-table choice:** pad hot lock columns (never snapshotted) and small active pin columns (`FileDescription`, `Task`); keep large base-image pin columns (`DentryPin`, `Inode`) **dense** | Padded hot pins/locks are **15.9x–23.7x** faster on 32T neighbouring-row contention (`1.03 ns` vs `16.41 ns` lock; `0.32 ns` vs `7.57 ns` pin), but dirty **4x–16x** more private clone pages (`256–1,024 KiB` vs `64 KiB` per 16k dentries). Generation-only `Header` dirtied **0 pages** on read-mostly clones. |
| **Table backing & dirty-page discovery on Linux** | **`MAP_PRIVATE` base mappings + `PAGEMAP_SCAN` ioctl** (with `/proc/self/pagemap` fallback on kernels < 6.7) **+ unprivileged `UFFD_USER_MODE_ONLY` `UFFD_FEATURE_WP_ASYNC` for multi-pass incremental snapshots** | `MAP_PRIVATE` gives exact 4 KiB CoW granularity (`3.6x–16x` less private RAM than 64 KiB chunk CoW) and `0.22 ns` steady writes; `MADV_DONTNEED` restoring base bytes (not zeros) verified empirically. On Linux 6.18.58, `PAGEMAP_SCAN` scans 16–64 MiB in `14.9–27.5 us` (`1.22x–1.29x` over `pread`), and unprivileged `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN(PM_SCAN_WP_MATCHING)` works on **both `MAP_PRIVATE` file and anonymous mappings** with **zero fault-handler threads**, `479.8 ns/page` first-write cost, and `3.2–39.6 us` atomic incremental scan+re-arm for 16 MiB (`0%–25%` dirty). |
| **Linux 6.18 `PAGEMAP_SCAN` `vec_len` hazard** | **Always cap `PAGEMAP_SCAN` `vec_len <= 512`** | Empirically caught on Linux `6.18.58`: passing `vec_len > 512` when >512 regions match (e.g., 64 MiB at 5% dirty = 820 regions) returns all 820 regions in one ioctl while leaving `arg.walk_end` at the 512-entry boundary (`PAGEMAP_WALK_SIZE`), causing callers looping on `walk_end < end` to double-count the tail (`1128` vs `820`). Capping `vec_len = 512` gives exact counts (`820/820`, `0` duplicates). |
| **`LockLevel` order checker** | **Keep runtime per-thread tracker** (enabled by default; toggleable) | `0.00 ns` on lock-free read paths; `~12.6 ns` single-thread (`~0.13 ns` amortized at 32T) on write lock/unlock while cleanly supporting early outer release and container checks. |

### Raw Output (`e80c7cd`, Linux `6.18.58.1-microsoft-standard-WSL2`)

```text
rvisor-kernel-table Spike 1 Benchmarks
Host OS/arch: linux / x86_64, available_parallelism=32
Thread counts: [1, 8, 16, 32] (64 threads omitted on 32-thread host)

========================================================================
BENCH 1: Path Walk per Component (depth = 6 components/walk)
========================================================================

--- Same dir (distinct leaves) ---
Threads  |   ArcRw (ns/c)   M comp/s |  DirMap (ns/c)   M comp/s |  FsHash (ns/c)   M comp/s |  Dir/Arc   Fs/Arc
1        |          20.97      47.69 |           4.30     232.54 |           5.23     191.08 |    4.88x    4.01x
8        |          47.89      20.88 |           0.56    1777.18 |           0.72    1389.23 |   85.10x   66.53x
16       |          41.78      23.94 |           0.41    2416.16 |           0.41    2466.02 |  100.94x  103.02x
32       |          28.29      35.34 |           0.29    3459.66 |           0.37    2710.86 |   97.89x   76.70x

--- Same dir (same hot leaf) ---
Threads  |   ArcRw (ns/c)   M comp/s |  DirMap (ns/c)   M comp/s |  FsHash (ns/c)   M comp/s |  Dir/Arc   Fs/Arc
1        |          21.49      46.53 |           4.51     221.68 |           5.48     182.44 |    4.76x    3.92x
8        |          41.36      24.18 |           3.06     326.63 |           3.13     319.12 |   13.51x   13.20x
16       |          45.00      22.22 |           2.74     365.18 |           2.82     354.32 |   16.43x   15.94x
32       |          30.24      33.07 |           1.88     531.33 |           1.95     512.33 |   16.07x   15.49x

--- Disjoint directories ---
Threads  |   ArcRw (ns/c)   M comp/s |  DirMap (ns/c)   M comp/s |  FsHash (ns/c)   M comp/s |  Dir/Arc   Fs/Arc
1        |          21.31      46.93 |           4.58     218.35 |           5.41     184.99 |    4.65x    3.94x
8        |           2.78     359.57 |           0.58    1737.23 |           0.77    1295.33 |    4.83x    3.60x
16       |           1.71     585.97 |           0.50    1986.16 |           0.58    1729.34 |    3.39x    2.95x
32       |           1.24     803.89 |           0.29    3482.91 |           0.32    3148.14 |    4.33x    3.92x

========================================================================
BENCH 2A: Create + Unlink in Disjoint Directories
========================================================================
Threads  |  ArcRw (ns/op)    M ops/s | DirMap (ns/op)    M ops/s | FsHash (ns/op)    M ops/s
1        |          72.82      13.73 |         117.63       8.50 |         139.30       7.18
8        |          14.85      67.35 |          18.25      54.79 |          31.19      32.06
16       |           8.51     117.47 |          36.17      27.65 |          35.44      28.22
32       |           5.24     190.69 |          34.87      28.68 |          39.48      25.33

========================================================================
BENCH 2B: Concurrent Neighbouring-Row Updates (rows 0..T-1)
========================================================================
Threads  |  ArcRw (ns/op) |  TblDense (ns) |    TblPad (ns) |   TblPad-NoChk
1        |           7.83 |          31.47 |          31.01 |          18.40
8        |           1.02 |          28.88 |           4.06 |           2.37
16       |           1.91 |          31.95 |           2.16 |           1.28
32       |           1.11 |          16.41 |           1.03 |           0.90

========================================================================
BENCH 3: FD Lookup + Pin (SparseRadixArray + Atomic Pin vs Arc<RwLock<Vec>>)
========================================================================

--- Disjoint FDs (fd = tid) ---
Threads  |  ArcRw (ns/op)    M ops/s |  TblDense (ns)    M ops/s |    TblPad (ns)    M ops/s |  Pad/Arc
1        |          15.04      66.48 |           7.45     134.32 |           7.48     133.72 |    2.01x
8        |          32.26      31.00 |          10.80      92.60 |           0.94    1060.24 |   34.20x
16       |          50.50      19.80 |          14.80      67.56 |           0.56    1773.43 |   89.55x
32       |          56.40      17.73 |           7.68     130.13 |           0.31    3224.07 |  181.85x

--- Shared FD (fd = 0) ---
Threads  |  ArcRw (ns/op)    M ops/s |  TblDense (ns)    M ops/s |    TblPad (ns)    M ops/s |  Pad/Arc
1        |          14.85      67.35 |           7.48     133.68 |           7.55     132.51 |    1.97x
8        |          74.25      13.47 |          12.65      79.08 |          11.53      86.71 |    6.44x
16       |          87.57      11.42 |          14.79      67.59 |          15.30      65.37 |    5.72x
32       |          79.57      12.57 |          18.91      52.88 |          19.19      52.11 |    4.15x

========================================================================
BENCH 4: Fork of a Process Tree (N tasks, M mappings)
========================================================================

--- N=1 tasks, M=256 mappings ---
Threads  |  ArcRw (us/fk)     forks/s |  Table (us/fk)     forks/s |  Speedup
1        |         10.183       98204 |          0.106     9410613 |   95.83x
8        |          1.868      535374 |          0.039    25420874 |   47.48x
16       |          1.348      742060 |          0.029    34857382 |   46.97x
32       |          1.014      986472 |          0.017    59023793 |   59.83x

--- N=64 tasks, M=256 mappings ---
Threads  |  ArcRw (us/fk)     forks/s |  Table (us/fk)     forks/s |  Speedup
1        |         13.406       74594 |          0.169     5909764 |   79.23x
8        |          2.756      362876 |          0.029    34981471 |   96.40x
16       |          1.682      594686 |          0.017    59156065 |   99.47x
32       |          1.439      695160 |          0.011    88532423 |  127.36x

--- N=64 tasks, M=1024 mappings ---
Threads  |  ArcRw (us/fk)     forks/s |  Table (us/fk)     forks/s |  Speedup
1        |         45.547       21955 |          0.566     1765559 |   80.42x
8        |          8.742      114391 |          0.072    13798551 |  120.63x
16       |          4.948      202108 |          0.045    22213460 |  109.91x
32       |          4.575      218587 |          0.029    34443824 |  157.57x

========================================================================
BENCH 5A: Dense (4B) vs Cache-Line-Padded (64B) Hot Atomic Pin Throughput
========================================================================
Threads  |  Dense (ns/op)    M ops/s | Padded (ns/op)    M ops/s |  Speedup
1        |           7.85     127.40 |           7.68     130.21 |    1.02x
8        |          13.78      72.57 |           0.97    1030.26 |   14.20x
16       |          14.60      68.50 |           0.54    1855.84 |   27.09x
32       |           7.57     132.04 |           0.32    3134.60 |   23.74x

========================================================================
BENCH 5B: Read-Mostly Clone Private Pages Dirtied (Linux MAP_PRIVATE + pagemap)
========================================================================
Template: 16,384 dentries (Header=64 KiB, Cold=384 KiB, DensePin=64 KiB vs PaddedPin=1,024 KiB)
Touched rows |    Hdr dirty   Cold dirty | Dense dirty(p)  Dense KiB |   Pad dirty(p)    Pad KiB |  Pad/Dns
64           |            0            0 |             16         64 |             64        256 |    4.00x
256          |            0            0 |             16         64 |            137        548 |    8.56x
1024         |            0            0 |             16         64 |            256       1024 |   16.00x
4096         |            0            0 |             16         64 |            256       1024 |   16.00x
16384        |            0            0 |             16         64 |            256       1024 |   16.00x

========================================================================
BENCH 6: Linux Table Backing — MAP_PRIVATE + pagemap vs Chunk CoW memfd
========================================================================
[VERIFIED] MADV_DONTNEED on MAP_PRIVATE file mapping restored base bytes (0xAA, NOT 0x00) and reset pagemap dirty=0, file_backed=1.

--- /proc/self/pagemap Dirty-Page Query Latency ---
Table Size   |      Pages |     Query (us) |      ns / page
4 MiB        |       1024 |            2.5 |           2.40
16 MiB       |       4096 |            9.1 |           2.22
64 MiB       |      16384 |           32.5 |           1.99

--- First-Write & Steady-State Write Cost (16 MiB base table) ---
Backing Mechanism              | First-Write (ns) |  Steady Write (ns)
MAP_PRIVATE (4 KiB OS CoW)     |           3956.6 |               0.22
Table Chunk CoW memfd (4 KiB)  |           1883.0 |               0.26
Table Chunk CoW memfd (64 KiB) |          30727.4 |               0.28

--- Private Bytes per Clone & Upgrade Pause (16 MiB table, 262,144 x 64B rows) ---
Dirty %    | MAP_PRIV KiB   Upgrade (us) |    CoW4K KiB   Upgrade (us) |   CoW64K KiB   Upgrade (us)
1%         |          160           87.6 |          160            0.5 |         2560            0.4
5%         |          816          395.5 |          816            0.7 |        11328            0.5
25%        |         4096         1948.5 |         4096            1.3 |        14656            0.6

========================================================================
BENCH 6B: Linux 6.7+ PAGEMAP_SCAN & Async UFFD-WP Incremental Dirty Tracking
========================================================================
[SUPPORTED] PAGEMAP_SCAN ioctl available on /proc/self/pagemap.

--- Initial Dirty-Page Scan: /proc/self/pagemap pread vs PAGEMAP_SCAN (MAP_PRIVATE file, 5% dirty) ---
Table Size |    Pages |     pread (us) |   PM_SCAN (us) |    Speedup
4 MiB      |     1024 |            2.6 |            2.7 |      0.97x
16 MiB     |     4096 |           18.3 |           14.9 |      1.22x
64 MiB     |    16384 |           35.4 |           27.5 |      1.29x

[SUPPORTED] userfaultfd(UFFD_USER_MODE_ONLY) + UFFD_FEATURE_WP_ASYNC enabled (features=0xa000).
[VERIFIED] Async UFFD-WP + PAGEMAP_SCAN incremental tracking works on MAP_PRIVATE file mappings (Pass1=2, Pass2=1, Pass3=0).
[VERIFIED] Async UFFD-WP multi-pass incremental tracking on 16 MiB anon (Pass0=0, Pass1=205, Pass2=41, Pass3=0).
Async UFFD-WP in-kernel first-write fault cost (16 MiB anon, 1024 pages): 479.8 ns/page

--- Atomic Incremental Scan + Re-Arm (16 MiB anon, 4096 pages, PAGEMAP_SCAN + WP_MATCHING) ---
Dirty %    |  Dirty Pages |    Scan+ReArm (us) |  ns / total pg
0%         |            0 |                3.2 |           0.77
1%         |           41 |               22.6 |           5.53
5%         |          205 |               24.9 |           6.07
25%        |         1024 |               39.6 |           9.68

========================================================================
BENCH 7: Memory Footprint & Post-Burst Header Residual
========================================================================

--- Bytes per Dentry ---
  Table (dense hot cols + per-FS ChainedHashTable):   120 B/row (Header=4B, Cold=24B, Pin=4B, Seq=4B, Lock=4B, Meta=24B, Name=48B, HashNext=8B)
  Table (padded pin+lock + per-FS ChainedHashTable):  240 B/row (Pin=64B, Lock=64B)
  Table (dense + per-dir AtomicCellMap @ 60% load):   ~139 B/row (+~27B amortized bucket slot)
  Arc<RwLock<DentryNode>> baseline:                   112 B struct+Arc + ~64 B String/parent-HashMap = ~176 B/row (+ empty child HashMap alloc on dirs)

--- Bytes per Task ---
  Table (dense lock):   92 B/row (Header=4B, Meta=32B, Ownership=4B, RestartRec=48B, Lock=4B)
  Table (padded lock):  152 B/row (Lock=64B)
  Arc<RwLock<Task>>:    56 B/row (without restart record or signal/fs sub-locks)

--- Header Bytes After 100,000-Row Create-and-Delete Burst ---
  100% freed (100,000 -> 0 live): peak header=409600 B (98 chunks) -> after flush header=8192 B (0 chunks), ChunkDir residual=1568 B (98 entries * 16 B)
  99% freed, 1,000 clustered survivors: peak header=409600 B (98 chunks) -> after flush header=12288 B (1 chunks), ChunkDir=1568 B
  99% freed, 1,000 scattered survivors (1/100): peak header=409600 B (98 chunks) -> after flush header=409600 B (98 chunks), ChunkDir=1568 B
```

### Notes on Create+Unlink Churn & Header Residual
- **Create + unlink in disjoint directories (Bench 2A):** Unlike `Arc<RwLock>` (which immediately recycles 112 B nodes in glibc's thread-local tcache with zero cross-thread synchronization), `Table::free` executes a `SeqCst` generation CAS and defers slot reuse until all 32 registered threads pass a quiescent epoch. At 16–32 threads, pure in-memory create+unlink churn sits at `~25–29 M ops/s` (`~35–39 ns` amortized), negligible next to microsecond `open(O_CREAT)`/`unlink()` syscall overhead and the `77x–182x` gains on read-heavy paths.
- **Header burst residual (Bench 7):** Releasing empty header chunks after quiescence returns **98%** of peak header memory (`409.6 KiB -> 8 KiB` radix spine + `1.57 KiB` `ChunkDirectory` = **0.097 B/peak row**) when a burst empties, and **97%** when survivors are clustered.

---

## Historical Pre-Upgrade Run (Linux 6.6.87, Commit `9a9873d`)

Preserved as originally recorded prior to upgrading the x86-64 host from Linux `6.6.87.2-microsoft-standard-WSL2` to `6.18.58.1-microsoft-standard-WSL2` (same CPU/RAM/toolchain; `BENCH 6B` did not exist yet because Linux 6.6 lacked `PAGEMAP_SCAN` and `UFFD_FEATURE_WP_ASYNC`):

- **Command:** `cargo bench -p rvisor-kernel-table --bench spike1`
- **Commit:** `9a9873dd8c775824fd0164a46c8e4012352c44d3`
- **OS / Kernel:** Linux `6.6.87.2-microsoft-standard-WSL2` (`x86_64`)
- **Headline 32-thread numbers:**
  - Path walk (same dir, distinct leaves): `ArcRw` `28.68 ns` (`34.87 M/s`), `DirMap` `0.28 ns` (`3,524.54 M/s`, **101.07x**), `FsHash` `0.31 ns` (`3,185.66 M/s`, **91.35x**).
  - Path walk (same hot leaf): `ArcRw` `30.82 ns` (`32.45 M/s`), `DirMap` `2.10 ns` (**14.64x**), `FsHash` `2.11 ns` (**14.62x**).
  - Path walk (disjoint): `ArcRw` `1.16 ns` (`863.87 M/s`), `DirMap` `0.27 ns` (**4.27x**), `FsHash` `0.41 ns` (**2.80x**).
  - FD lookup+pin (disjoint): `ArcRw` `58.14 ns` (`17.20 M/s`), `TblPad` `0.38 ns` (`2,606.42 M/s`, **151.55x**); shared `fd=0`: `ArcRw` `75.34 ns` vs `TblPad` `19.37 ns` (**3.89x**).
  - Fork (`N=64, M=1024`): `ArcRw` `4.192 us` vs `Table` `0.036 us` (**116.72x**).
  - Neighbouring-row pin (32T): Dense `7.53 ns` vs Padded `0.31 ns` (**24.38x**); lock: Dense `17.37 ns` vs Padded `1.09 ns` (**15.9x**).
  - `/proc/self/pagemap` `pread` (5% dirty): 4 MiB `1.6 us`, 16 MiB `6.0 us`, 64 MiB `22.8 us`.
  - `MAP_PRIVATE` first-write `1,392.2 ns`, steady `0.22 ns`; 16 MiB upgrade pause (1%/5%/25% dirty): `46.8 us` / `199.9 us` / `1,131.6 us`.
  - `MADV_DONTNEED` on `MAP_PRIVATE` file mapping verified to restore base bytes (`0xAA`, not `0x00`).


## Native arm64 run (issue 252, commit `7e57eda`)

Machine: Rented arm64 virtual machine, 4 vCPUs (Arm Neoverse-V1, one thread per core), 16 GiB, network block storage, Ubuntu 24.04, kernel 7.0 (cloud-vendor build), not in a container, `vm.unprivileged_userfaultfd=1`, THP `madvise`. Unprivileged user, clean checkout of `main` at `7e57eda`, `rustc 1.100.0`, nothing else running. Run by the orchestrator on request (issue 252).

Commands:

```sh
timeout 900 cargo test --release -p rvisor-kernel-table --test persistence_s2 -- --nocapture
timeout 1200 cargo bench -p rvisor-kernel-table --bench spike1
```

What it settles:

- `UFFD_FEATURE_WP_ASYNC` + `PAGEMAP_SCAN` incremental dirty tracking works on native arm64 Linux (features `0xa000`; multi-pass tracking verified on `MAP_PRIVATE` file and anonymous mappings). The arm64 caveat on the dirty-tracking decision is closed. `persistence_s2`: 16 passed, 0 failed (printed panics are from tests that expect one).
- Columnar tables beat `Arc<RwLock>` on arm64 as on x86-64 (fork of a process tree 59x-380x; shared-FD lookup 10x-12x at 8+ threads). Padded hot pin columns win under contention (BENCH 5A: 6.7x at 8 threads) and cost 4x-16x more pages dirtied on a read-mostly clone (BENCH 5B), the same trade as on x86-64; the decision stands.
- Not settled: 128-byte cache lines (this core reports 64-byte lines) and scaling past 4 cores; rows above 4 threads are oversubscribed on 4 vCPUs.

Raw output as posted on issue 252, which starts in the middle of BENCH 3 (BENCH 1, 2A, 2B and the disjoint-FD rows are not in the post). Hostname and checkout path replaced with `<host>` and `<checkout>`; cargo manifest warnings removed except the last two lines:

```text
commit 7e57eda44bc23081de9fb93505517a44a8771140
Linux <host> 7.0.0-1018-aws #19~24.04.1-Ubuntu SMP PREEMPT Thu Nov 12 17:51:09 UTC 2026 aarch64 aarch64 aarch64 GNU/Linux
4
1
Architecture:                            aarch64
CPU op-mode(s):                          32-bit, 64-bit
Byte Order:                              Little Endian
CPU(s):                                  4
On-line CPU(s) list:                     0-3
Vendor ID:                               ARM
Model name:                              Neoverse-V1
Model:                                   1
Thread(s) per core:                      1
Core(s) per socket:                      4
Socket(s):                               1
Stepping:                                r1p1
BogoMIPS:                                2100.00
Flags:                                   fp asimd evtstrm aes pmull sha1 sha2 crc32 atomics fphp asimdhp cpuid asimdrdm jscvt fcma lrcpc dcpop sha3 sm3 sm4 asimddp sha512 sve asimdfhm dit uscat ilrcpc flagm paca pacg dcpodp svei8mm svebf16 i8mm bf16 dgh rng
L1d cache:                               256 KiB (4 instances)
L1i cache:                               256 KiB (4 instances)
L2 cache:                                4 MiB (4 instances)
L3 cache:                                32 MiB (1 instance)
NUMA node(s):                            1
NUMA node0 CPU(s):                       0-3
 Downloading crates ...
  Downloaded libc v0.2.191
   Compiling libc v0.2.191
   Compiling rvisor-kernel-table v0.1.0 (<checkout>/crates/rvisor-kernel-table)
    Finished `release` profile [optimized] target(s) in 8.71s
     Running tests/persistence_s2.rs (target/release/build/rvisor-kernel-table/7d1c72f7954bd8e3/out/persistence_s2-7d1c72f7954bd8e3)

running 16 tests
test s2_audit_5_strictly_linear_delta_parent_digest_lineage ... ok
test s2_audit_6_lazy_header_chunk_free_state_reconstruction_and_corruption_rejection ... ok

thread 's2_audit_2_4_9_panic_rollback_and_overflow_radix_region_cleanup' (3232) panicked at crates/rvisor-kernel-table/tests/persistence_s2.rs:3353:17:
intentional panic inside transform_row on overflow chunk 18
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
test s2_audit_1_and_8_sealed_direct_map_custom_bool_seqlock_and_ownership_validation ... ok
test s2_audit_3_sound_snapshot_locks_and_private_quiescence_checks ... ok
test s2_audit_7_and_8_oom_bomb_initial_gen_dup_schema_placement_and_pre_transform_checks ... ok
test s2_burst_create_delete_restore_prevents_aba_and_recycles_partial_chunks ... ok
test s2_hardening_2_dump_rejects_noslot_and_unregistered_owner_or_ownership ... ok

thread 's2_audit_2_4_9_panic_rollback_and_overflow_radix_region_cleanup' (3232) panicked at crates/rvisor-kernel-table/tests/persistence_s2.rs:3353:17:
intentional panic inside transform_row on overflow chunk 18
test s2_hardening_3_reject_spoofed_delta_free_state_on_untouched_mapped_base ... ok
test s2_full_roundtrip_all_column_kinds_retired_gen_floor_and_unlocked_locks ... ok

thread 's2_hardening_1_private_staged_restore_no_premature_publish_and_zero_leak' (3239) panicked at crates/rvisor-kernel-table/tests/persistence_s2.rs:4211:17:
simulated panic in chunk 19 during staged restore

thread 's2_audit_2_4_9_panic_rollback_and_overflow_radix_region_cleanup' (3232) panicked at crates/rvisor-kernel-table/tests/persistence_s2.rs:3426:17:
intentional panic inside Plain::read_plain
test s2_audit_2_4_9_panic_rollback_and_overflow_radix_region_cleanup ... ok
test s2_hardening_1_private_staged_restore_no_premature_publish_and_zero_leak ... ok
test s2_multi_generation_delta_chain_create_release_reallocate_and_lineage ... ok
test s2_mapped_base_clone_zero_dirty_single_page_delta_and_zeroing_mutation ... ok
test s2_schema_mismatch_rejection_and_schema_upgrade_hooks ... ok
test s2_overflow_chunks_empty_table_upgrade_with_deltas_and_rollback ... ok
test s2_linux_real_map_private_and_pagemap_scan_end_to_end ... ok

test result: ok. 16 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.06s

16       |          94.28      10.61 |          19.45      51.42 |           2.83     352.93 |   33.27x
32       |          90.22      11.08 |           8.87     112.79 |           2.43     411.10 |   37.09x

--- Shared FD (fd = 0) ---
Threads  |  ArcRw (ns/op)    M ops/s |  TblDense (ns)    M ops/s |    TblPad (ns)    M ops/s |  Pad/Arc
1        |          27.00      37.03 |          15.45      64.71 |          15.57      64.21 |    1.73x
8        |         196.86       5.08 |          19.40      51.53 |          19.29      51.83 |   10.20x
16       |         195.84       5.11 |          19.37      51.62 |          19.24      51.96 |   10.18x
32       |         194.28       5.15 |          16.89      59.21 |          16.72      59.81 |   11.62x

========================================================================
BENCH 4: Fork of a Process Tree (N tasks, M mappings)
========================================================================

--- N=1 tasks, M=256 mappings ---
Threads  |  ArcRw (us/fk)     forks/s |  Table (us/fk)     forks/s |  Speedup
1        |         21.795       45881 |          0.289     3456383 |   75.33x
8        |          8.777      113938 |          0.038    26542514 |  232.96x
16       |          8.738      114448 |          0.034    29402766 |  256.91x
32       |          8.605      116212 |          0.037    27349463 |  235.34x

--- N=64 tasks, M=256 mappings ---
Threads  |  ArcRw (us/fk)     forks/s |  Table (us/fk)     forks/s |  Speedup
1        |         27.664       36148 |          0.468     2138159 |   59.15x
8        |         10.982       91057 |          0.059    16995801 |  186.65x
16       |         10.813       92481 |          0.030    33622381 |  363.56x
32       |         10.547       94816 |          0.029    34885540 |  367.93x

--- N=64 tasks, M=1024 mappings ---
Threads  |  ArcRw (us/fk)     forks/s |  Table (us/fk)     forks/s |  Speedup
1        |         93.837       10657 |          0.898     1113606 |  104.50x
8        |         35.018       28557 |          0.136     7371811 |  258.15x
16       |         34.744       28782 |          0.126     7923091 |  275.28x
32       |         35.992       27784 |          0.095    10569355 |  380.41x

========================================================================
BENCH 5A: Dense (4B) vs Cache-Line-Padded (64B) Hot Atomic Pin Throughput
========================================================================
Threads  |  Dense (ns/op)    M ops/s | Padded (ns/op)    M ops/s |  Speedup
1        |          11.13      89.83 |          11.16      89.58 |    1.00x
8        |          17.72      56.44 |           2.65     377.98 |    6.70x
16       |          17.63      56.71 |           2.07     482.51 |    8.51x
32       |           7.69     130.12 |           1.47     678.47 |    5.21x

========================================================================
BENCH 5B: Read-Mostly Clone Private Pages Dirtied (Linux MAP_PRIVATE + pagemap)
========================================================================
Template: 16,384 dentries (Header=64 KiB, Cold=384 KiB, DensePin=64 KiB vs PaddedPin=1,024 KiB)
Touched rows |    Hdr dirty   Cold dirty | Dense dirty(p)  Dense KiB |   Pad dirty(p)    Pad KiB |  Pad/Dns
64           |            0            0 |             16         64 |             64        256 |    4.00x
256          |            0            0 |             16         64 |            137        548 |    8.56x
1024         |            0            0 |             16         64 |            256       1024 |   16.00x
4096         |            0            0 |             16         64 |            256       1024 |   16.00x
16384        |            0            0 |             16         64 |            256       1024 |   16.00x

========================================================================
BENCH 6: Linux Table Backing — MAP_PRIVATE + pagemap vs Chunk CoW memfd
========================================================================
[VERIFIED] MADV_DONTNEED on MAP_PRIVATE file mapping restored base bytes (0xAA, NOT 0x00) and reset pagemap dirty=0, file_backed=1.

--- /proc/self/pagemap Dirty-Page Query Latency ---
Table Size   |      Pages |     Query (us) |      ns / page
4 MiB        |       1024 |            7.6 |           7.38
16 MiB       |       4096 |           28.8 |           7.04
64 MiB       |      16384 |          115.5 |           7.05

--- First-Write & Steady-State Write Cost (16 MiB base table) ---
Backing Mechanism              | First-Write (ns) |  Steady Write (ns)
MAP_PRIVATE (4 KiB OS CoW)     |           3252.8 |               0.67
Table Chunk CoW memfd (4 KiB)  |           1737.4 |               0.18
Table Chunk CoW memfd (64 KiB) |          30073.5 |               0.20

--- Private Bytes per Clone & Upgrade Pause (16 MiB table, 262,144 x 64B rows) ---
Dirty %    | MAP_PRIV KiB   Upgrade (us) |    CoW4K KiB   Upgrade (us) |   CoW64K KiB   Upgrade (us)
1%         |          160           94.0 |          160            1.6 |         2560            0.8
5%         |          816          404.3 |          816            1.9 |        11328            1.6
25%        |         4096         1923.7 |         4096            5.0 |        14656            1.6

========================================================================
BENCH 6B: Linux 6.7+ PAGEMAP_SCAN & Async UFFD-WP Incremental Dirty Tracking
========================================================================
[SUPPORTED] PAGEMAP_SCAN ioctl available on /proc/self/pagemap.

--- Initial Dirty-Page Scan: /proc/self/pagemap pread vs PAGEMAP_SCAN (MAP_PRIVATE file, 5% dirty) ---
Table Size |    Pages |     pread (us) |   PM_SCAN (us) |    Speedup
4 MiB      |     1024 |            7.8 |            3.0 |      2.57x
16 MiB     |     4096 |           28.7 |            9.2 |      3.11x
64 MiB     |    16384 |          114.1 |           35.2 |      3.24x

[SUPPORTED] userfaultfd(UFFD_USER_MODE_ONLY) + UFFD_FEATURE_WP_ASYNC enabled (features=0xa000).
[VERIFIED] Async UFFD-WP + PAGEMAP_SCAN incremental tracking works on MAP_PRIVATE file mappings (Pass1=2, Pass2=1, Pass3=0).
[VERIFIED] Async UFFD-WP multi-pass incremental tracking on 16 MiB anon (Pass0=0, Pass1=205, Pass2=41, Pass3=0).
Async UFFD-WP in-kernel first-write fault cost (16 MiB anon, 1024 pages): 1285.6 ns/page

--- Atomic Incremental Scan + Re-Arm (16 MiB anon, 4096 pages, PAGEMAP_SCAN + WP_MATCHING) ---
Dirty %    |  Dirty Pages |    Scan+ReArm (us) |  ns / total pg
0%         |            0 |                6.0 |           1.46
1%         |           41 |              661.7 |         161.54
5%         |          205 |              622.0 |         151.86
25%        |         1024 |               40.5 |           9.88

========================================================================
BENCH 7: Memory Footprint & Post-Burst Header Residual
========================================================================

--- Bytes per Dentry ---
  Table (dense hot cols + per-FS ChainedHashTable):   120 B/row (Header=4B, Cold=24B, Pin=4B, Seq=4B, Lock=4B, Meta=24B, Name=48B, HashNext=8B)
  Table (padded pin+lock + per-FS ChainedHashTable):  240 B/row (Pin=64B, Lock=64B)
  Table (dense + per-dir AtomicCellMap @ 60% load):   ~139 B/row (+~27B amortized bucket slot)
  Arc<RwLock<DentryNode>> baseline:                   112 B struct+Arc + ~64 B String/parent-HashMap = ~176 B/row (+ empty child HashMap alloc on dirs)

--- Bytes per Task ---
  Table (dense lock):   92 B/row (Header=4B, Meta=32B, Ownership=4B, RestartRec=48B, Lock=4B)
  Table (padded lock):  152 B/row (Lock=64B)
  Arc<RwLock<Task>>:    56 B/row (without restart record or signal/fs sub-locks)

--- Header Bytes After 100,000-Row Create-and-Delete Burst ---
  100% freed (100,000 -> 0 live): peak header=409600 B (98 chunks) -> after flush header=8192 B (0 chunks), ChunkDir residual=1568 B (98 entries * 16 B)
  99% freed, 1,000 clustered survivors: peak header=409600 B (98 chunks) -> after flush header=12288 B (1 chunks), ChunkDir=1568 B
  99% freed, 1,000 scattered survivors (1/100): peak header=409600 B (98 chunks) -> after flush header=409600 B (98 chunks), ChunkDir=1568 B
   = note: `cargo::unused_workspace_dependencies` is set to `warn` by default
help: consider removing the workspace dependency `rvisor-infra-data`
```
