# `rvisor-infra-registry` Garbage Collection Benchmarks (Issue #62 Evaluation)

Reproducible head-to-head evaluation comparing the existing grace-period + versioned-delete / unversioned-reservation collector (`GarbageCollector`) against the two-tier sweep-to-staging-tier collector (`StagingGarbageCollector` + `LocalStagingTier` / `StoreStagingTier` / `StagingBlobStore`).

## Command

```sh
cargo test --release -p rvisor-infra-registry --test gc_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/gc_bench.rs`](tests/gc_bench.rs).  
Implementation: [`src/staging.rs`](src/staging.rs), [`src/gc.rs`](src/gc.rs), [`src/registry.rs`](src/registry.rs), [`src/uploader.rs`](src/uploader.rs).  
Correctness, deterministic interleaving, and concurrent stress tests: [`tests/staging_gc.rs`](tests/staging_gc.rs), [`tests/registry_gc.rs`](tests/registry_gc.rs).

---

## Environment & Provenance

- **Commit:** `270090b` (branch `storage-gc-staging-eval`, merged with `origin/main` `9f2836b`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2`
- **Methodology:** 3 back-to-back runs per configuration in a single invocation (`--test-threads=1`), reporting exact `min / median / max` spread plus deterministic HTTP request counts (`List / Get / Head / Put / Delete`) and wire MiB via a `LatencyCountingTransport` wrapping `rvisor_blob::PlainHttpTransport` against an in-process `rvisor_blob::MockS3Server` (`127.0.0.1:0`) at both `0 ms` and `2 ms` injected RTT per HTTP request.
- **What was not measured on this host:**
  - Real cloud object stores (AWS S3, GCS, Cloudflare R2) with server-side `CopyObject` (`PUT` + `x-amz-copy-source`) and real WAN tail latency (`rvisor-blob`'s `S3Store` does not currently implement `CopyObject`, so `StoreStagingTier` performs client-side `GET` + `PUT` + `DELETE`; server-side `CopyObject` economics are noted analytically below).
  - Multi-node distributed worker contention and remote `ManifestRegistry` HTTP reservation RPC latency (in-process `ManifestRegistry` latency was measured for both in-memory and disk-persisted `fsync` modes).
  - Bare-metal Linux NVMe `fsync` latency (measurements ran on Linux `6.18.58.1` under WSL2 virtualized storage).

---

## Headline Summary (Median of 3 Runs, Release)

### 1. Sweep Cost

| Workload & Store | Current GC (1-cycle) | Staging GC Phase 1 (condemn) | Staging GC Phase 2 (purge) | Staging GC Total (P1+P2) | Ratio (Total / Current) | HTTP Reqs & Wire MiB (Cur vs Stg) |
|---|---:|---:|---:|---:|---:|---|
| LocalDirStore: 1,000 live + 500×64 KiB (ver) | **11.47 ms** | 15.79 ms (rename) | 12.10 ms | 27.91 ms | 2.43× | local FS (0 B copied) |
| LocalDirStore: 1,000 live + 500×64 KiB (unv / copy+del) | **10.46 ms** | 41.23 ms (copy+del) | 10.83 ms | 52.06 ms | 4.98× | local FS (31.25 MiB copied) |
| LocalDirStore: 100 live + 100×1 MiB (ver / rename) | **5.39 ms** | **2.59 ms** (rename) | 5.59 ms | 8.09 ms | 1.50× | local FS (0 B copied) |
| LocalDirStore: 100 live + 100×1 MiB (copy+del) | **5.39 ms** | 27.67 ms (copy+del) | 5.27 ms | 33.02 ms | 6.13× | local FS (100 MiB copied) |
| MockS3 ver, 500×64 KiB, **0 ms RTT** | **120.66 ms** | 406.66 ms | 238.97 ms | 645.63 ms | **5.35×** | 504 req / 0.43 MiB vs **2,511 req / 63.49 MiB** |
| MockS3 ver, 500×64 KiB, **2 ms RTT** | **1,184.99 ms** | 3,591.56 ms | 2,371.13 ms | 5,963.65 ms | **5.03×** | 504 req / 0.43 MiB vs **2,511 req / 63.49 MiB** |
| MockS3 unv, 500×64 KiB, **2 ms RTT** | **3,534.86 ms** | 5,950.92 ms | 4,712.99 ms | 10,659.94 ms | **3.02×** | 1,504 req / 0.36 MiB vs **4,511 req / 63.32 MiB** |
| MockS3 ver, 100×1 MiB, **0 ms RTT** | **31.16 ms** | 205.27 ms | 54.26 ms | 261.07 ms | **8.38×** | 103 req / 0.06 MiB vs **510 req / 200.14 MiB** |
| MockS3 ver, 100×1 MiB, **2 ms RTT** | **247.12 ms** | 864.79 ms | 491.19 ms | 1,360.13 ms | **5.50×** | 103 req / 0.06 MiB vs **510 req / 200.14 MiB** |
| MockS3 unv, 100×1 MiB, **2 ms RTT** | **728.40 ms** | 1,352.18 ms | 956.18 ms | 2,316.47 ms | **3.18×** | 303 req / 0.05 MiB vs **910 req / 200.12 MiB** |

> [!NOTE]
> Even if `S3Store` added server-side S3 `CopyObject` (`PUT` with `x-amz-copy-source`) to avoid client-side download+upload traffic, Phase 1 would still issue `CopyObject` (billed at PUT-tier API pricing, ~$0.005/1,000 reqs on AWS S3) + `DELETE`, followed by Phase 2's `HEAD` + `DELETE` — **4 API calls per condemned blob (with paid PUT-tier copy fees)** vs **1 free `DELETE ?versionId=`** in versioned `GarbageCollector`.

### 2. Fetch Latency (`main` hit, `staging` hit + resurrection, true `404` miss)

| Operation | Direct Store | Staging Tier | Overhead / Notes |
|---|---:|---:|---|
| Local `main` hit GET 64 KiB (1,000 ops) | 5.4 µs/op | 5.3 µs/op (rename) / 5.2 µs/op (store) | **~0% overhead** (within noise) |
| S3 `main` hit GET 64 KiB, 2 ms RTT (1,000 ops) | 2,390.8 µs/op (1,000 reqs) | 2,381.0 µs/op (1,000 reqs) | **0% overhead** |
| Local true `404` GET (1,000 ops) | 1.2 µs/op | 8.4 µs/op | +7.2 µs/op (2 lookups + rename check) |
| S3 true `404` GET, 2 ms RTT (1,000 ops) | 2,349.7 µs/op (1,000 reqs) | **4,703.8 µs/op (2,000 reqs)** | **exact 2.00× latency & reqs** |
| Local `staging` GET 64 KiB (500 ops) | n/a | 32.4 µs/op (rename) vs 72.9 µs/op (copy+del) | atomic rename is **2.25× faster** |
| Local `staging` GET 1 MiB (100 ops) | n/a | 70.5 µs/op (rename) vs 268.4 µs/op (copy+del) | atomic rename is **3.81× faster** |
| Local `staging` **4 KiB `get_range` on 1 MiB** (100 ops) | n/a | **30.3 µs/op** (rename) vs 271.4 µs/op (copy+del) | atomic rename is **8.96× faster** (zero full-blob read!) |
| S3 `staging` hit+resurrect 64 KiB, 2 ms RTT (200 ops) | n/a | **14.18 ms/op** (eager-del, 6 reqs) / **7.32 ms/op** (lazy-del, 3 reqs) | lazy-del is **1.94× faster** (saves `S3Store::delete(None)`'s `HEAD+DEL+DEL.lm`) |
| S3 `staging` hit+resurrect 1 MiB, 2 ms RTT (50 ops) | n/a | **15.68 ms/op** (eager-del, 6 reqs) / **8.83 ms/op** (lazy-del, 3 reqs) | **2× blob bytes** on wire (`GET` + `PUT`) |

### 3. Uploader Existence-Check + Upload Cost (500 dedupe hits + 500 cold uploads × 64 KiB)

| Strategy | LocalDirStore (med) | S3 0 ms RTT (med / reqs) | S3 2 ms RTT (med / reqs) |
|---|---:|---:|---:|
| Current versioned (`head` + `put`) | 33.43 ms | 459.68 ms / 1,500 | 3,635.75 ms / 1,500 |
| Current unversioned (in-mem reg, reserve+release) | 31.05 ms | 440.78 ms / 1,500* | 3,575.17 ms / 1,500* |
| Current unversioned (**disk reg, batch-50 res**) | **126.24 ms** (3.78×) | *+ 40 disk fsyncs & RPCs* | *+ 40 disk fsyncs & RPCs* |
| Current unversioned (**disk reg, per-blob 100 ops**) | **493.51 ms** (~4.9 ms/op!) | *unusable per-blob* | *unusable per-blob* |
| Staging Strategy A (`main` + `staging` check + resurrect) | 35.12 ms | 584.78 ms / **2,000** | **4,817.86 ms** / **2,000** (+32.5%) |
| Staging Strategy B (`main` only, direct `put` on miss) | **32.14 ms** | **463.88 ms** / 1,500 | **3,590.71 ms** / 1,500 (0% overhead) |
| *Staging-hit only (100×64 KiB):* Strategy A vs Strategy B | **2.46 ms** (rename) vs 5.95 ms | 163.55 ms (600 reqs) vs **60.33 ms (200 reqs)** | 1,433.82 ms (600 reqs) vs **486.92 ms (200 reqs)** |

*\*In-process `ManifestRegistry::in_memory` omits remote registry RPC latency and durable `registry.state` `fsync`s.*

**Key uploader takeaway:** For local uploaders that already hold the bytes in RAM, **Strategy B (`upload_direct_on_main_miss`) strictly dominates Strategy A on S3** — paying 0% overhead on cold uploads (1,500 vs 2,000 reqs) AND running **2.94× faster with half the bandwidth** even on 100% staging hits! Strategy A only beats Strategy B on `LocalStagingTier` atomic `rename` (2.46 ms vs 5.95 ms) or when a bandwidth-constrained remote uploader checks existence before sending bytes to a server that resurrects via server-side `CopyObject`.

### 4. Condemned Storage Footprint & Dwell Time (500 dead × 64 KiB = 31.25 MiB, 5-min ticks over 60 min)

| Scenario & Collector Config | `main` MiB·min | `staging` MiB·min | Total MiB·min | First Reclaimed |
|---|---:|---:|---:|---:|
| Aged dead (60 m old): current GC (`F=15m, G=30m`) | **0.0** | **0.0** | **0.0** | **0 m** (1 sweep) |
| Aged dead (60 m old): staging GC (`F=0, C=0, stg_G=10m`) | 0.0 | 468.8 | 468.8 | 15 m (2 sweeps) |
| Aged dead (60 m old): staging GC (`F=15m, C=5m, stg_G=25m`) | 0.0 | 937.5 | 937.5 | 30 m (2 sweeps) |
| Fresh dead (1 m old): current GC (`F=15m, G=30m`) | 937.5 | 0.0 | 937.5 | 30 m |
| Fresh dead (1 m old): current GC (`F=0, G=10m`) | **312.5** | **0.0** | **312.5** | **10 m** |
| Fresh dead (1 m old): staging GC (`F=0, C=0, stg_G=10m`) | 0.0 | 468.8 | 468.8 | 15 m |
| Fresh dead (1 m old): staging GC (`F=0, C=5m, stg_G=10m`) | 156.2 | 468.8 | 625.0 | 20 m |

Because `condemn` resets the blob's staging dwell clock at condemnation time, staging-tier GC always adds a mandatory `staging_grace_ms` dwell window even on aged garbage (retired templates, expired snapshots, overwritten volume blocks) that current GC reclaims immediately on the first sweep.

### 5. Code & Operational Complexity / Failure Surface

| Dimension | Current `GarbageCollector` (Versioned Store) | Current `GarbageCollector` (Unversioned + Reservations) | `StagingGarbageCollector` (`staging.rs`) |
|---|---|---|---|
| Source LOC (total / code) | `gc.rs` (516 / 392) + `uploader.rs` (177 / 124) | + ~269 LOC in `registry.rs` + ~60 LOC in `state.rs` (stripes, `MarkLease`, `released_protection`) | `staging.rs` (1,486 / 1,091 covering both `LocalStagingTier` + `StoreStagingTier` + `StagingBlobStore` + collector) |
| Registry state / locks on upload | None | 64 stripe mutexes, `ReservationEntry` disk persistence (`fsync`), `MarkLease`, `released_protection` | **None** |
| Read-path coupling (`rvisor-worker-pager`) | **None** (direct `BlobStore`) | **None** (direct `BlobStore`) | **Must wrap `BlobStore` with `StagingBlobStore`** |
| Worker / Pager IAM permissions | **Read-only** on blob bucket | **Read-only** on blob bucket | **Needs PUT (and DELETE if eager) on `main` & `staging`** to resurrect blobs, or a resurrection proxy |
| Uploader commit stall bound | `G > F + max_commit + clock_slack` | Reservation TTL > remaining commit time + `clock_slack` | **`staging_grace_ms > F + max_commit + clock_slack`** (same stall bound, moved one tier down!) |
| Extra failure / race surface | Versioned `DELETE ?versionId=` atomic on S3 | Central reservation coordinator required for all unversioned deletes | Phase 2 must check: marked -> resurrect, same-cycle guard, `main` duplicate check, `staging_grace_ms`, final `main.head`, write-before-return resurrect; eager `staging.delete(None)` on unversioned stores adds a resurrect-stall race unless `delete_staging_on_resurrect = false` (lazy cleanup) |

---

## Protocol Notes (Answering Issue #62's Open Design Questions)

1. **Why a simpler registry-only tombstone table does not work:** Recording condemned `BlobId`s only in `ManifestRegistry` is invisible to readers (`rvisor-worker-pager`), which read directly from `BlobStore` / S3 without calling the registry on every fetch. Putting the registry on the hot read path would break the control/data plane split. Moving condemned blobs into a separate `staging` tier makes condemnation observable and reversible at the blob store itself with zero registry RPCs on hot reads.
2. **Simpler variant built and measured (`lazy-del` + Strategy B):** Deferring stale `staging` duplicate cleanup on resurrection to Phase 2 (`StoreStagingTier::with_eager_staging_delete(..., false)`) is both **simpler/safer** (completely eliminates the unversioned resurrect-stall delete race and cross-node reader-vs-resurrect 404 races during `staging_grace_ms`) and **1.94× faster** on S3 resurrections (7.32 ms vs 14.18 ms at 2 ms RTT). Combining that with Strategy B (`upload_direct_on_main_miss`) eliminates the extra `staging` lookup on cold uploads too.
3. **What Phase 2's final delete must check so the race does not reappear one tier down:**
   1. `mark.marked.contains(&id)` -> resurrect back to `main` (never delete a marked blob, and `mark()` reads `Index` blobs through `StagingBlobStore` so staged index blobs are transparently resurrected instead of causing `MarkAborted`).
   2. Skip IDs condemned in Phase 1 of the same sweep.
   3. Skip permanent-delete accounting (remove stale `staging` duplicate only) if Phase 1 observed `id` surviving in `main`.
   4. Enforce `staging_meta.last_written_unix_ms + staging_grace_ms >= mark.mark_start_ms`, with `staging_grace_ms > freshness_window_f_ms + max_commit_time_ms + clock_slack_ms`.
   5. Re-check `main.head(&id)` immediately before final deletion; if `Some(_)`, remove only the stale `staging` duplicate.
   6. Every `resurrect` writes `main.put` (or atomic `rename`) strictly **before** returning to the caller, so even an unversioned `staging.delete` running right after `staging.get` leaves `main` durable.
   - **Remaining assumption:** An uploader that observes a blob in `main` (or puts it to `main` right before Phase 1 condemns it) must still commit its referencing root within `max_commit_time_ms` before `staging_grace_ms` expires.

---

## Decision & Recommendation

Based strictly on the measured numbers above and the Core Engineering Rule (benchmark performance + simplicity):

1. **Keep `GarbageCollector` (grace period + versioned `DELETE ?versionId=`) as the default primary collector for versioned S3 / cloud object stores.**
   - On versioned S3, `GarbageCollector` already requires **zero reservations**, zero stripe locks, zero read-path wrapper, read-only pager IAM permissions, **0 MiB·min** post-sweep dwell on aged dead blobs, **5.0×–8.4× faster sweeps**, **5× fewer HTTP requests**, **148×–3,336× less wire traffic**, and **$0 delete API fees** (vs paid `PUT`/`CopyObject` fees on every condemned blob).
   - Switching versioned S3 to staging-tier would regress sweep latency, S3 API cost, dead-blob dwell footprint, 404 miss latency (2×), and worker IAM least-privilege without removing the uploader commit stall bound.
2. **Retain `StagingGarbageCollector` + `LocalStagingTier` / `StoreStagingTier` behind the shared `BlobCollector` trait as the reservation-free opt-in backend for unversioned stores (especially local POSIX filesystems and upcoming Issue #100 fork-tree benchmarks).**
   - On an **unversioned local POSIX filesystem**, `LocalStagingTier` atomic `rename(2)` makes condemnation zero-copy (2.59 ms for 100 MiB, 8.96× faster than copy+delete on 4 KiB range resurrections) while completely eliminating durable `ManifestRegistry` reservation `fsync` bottlenecks (32.14 ms vs 126.24 ms batch-50 / 493.51 ms per-100-ops).
   - On an **unversioned object store** where centralized reservation RPCs cannot be used, use `StoreStagingTier::with_eager_staging_delete(..., false)` (lazy staging cleanup) + Strategy B (`upload_direct_on_main_miss`), accepting the 3× sweep cost as the explicit price of avoiding central reservation coordination.

---

## Verbatim Raw Output

```text
running 5 tests
test bench_1_sweep_cost ... 
=== 1. SWEEP COST (release, 3 back-to-back runs) ===

--- 1a. LocalDirStore: 1000 live + 500 condemned x 64 KiB ---
collector / phase                      |    wall ms (min / med / max) |  reclaimed
current (grace + versioned)            |   11.28 /   11.47 /   11.48 |        500
current (grace + unversioned)          |   10.34 /   10.46 /   10.47 |        500
staging (Local rename) P1 condemn      |   15.14 /   15.79 /   16.04 |          0
staging (Local rename) P2 purge        |   12.09 /   12.10 /   12.76 |        500
staging (Local rename) TOTAL P1+P2     |   27.90 /   27.91 /   28.13 |        500
staging (Store copy+del) P1 condemn    |   41.17 /   41.23 /   41.23 |          0
staging (Store copy+del) P2 purge      |   10.51 /   10.83 /   12.54 |        500
staging (Store copy+del) TOTAL P1+P2   |   51.68 /   52.06 /   53.77 |        500

--- 1a. LocalDirStore: 100 live + 100 condemned x 1 MiB ---
collector / phase                      |    wall ms (min / med / max) |  reclaimed
current (grace + versioned)            |    5.24 /    5.39 /    5.54 |        100
current (grace + unversioned)          |    5.20 /    5.22 /    5.32 |        100
staging (Local rename) P1 condemn      |    2.50 /    2.59 /    2.60 |          0
staging (Local rename) P2 purge        |    5.45 /    5.59 /    5.81 |        100
staging (Local rename) TOTAL P1+P2     |    8.05 /    8.09 /    8.40 |        100
staging (Store copy+del) P1 condemn    |   27.35 /   27.67 /   35.31 |          0
staging (Store copy+del) P2 purge      |    5.24 /    5.27 /    5.35 |        100
staging (Store copy+del) TOTAL P1+P2   |   32.62 /   33.02 /   40.55 |        100

--- 1b. MockS3Server (1000 live + 500 condemned x 64 KiB, RTT=0 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     |  118.84 /  120.66 /  124.78 |     504 |  3/  1/   0/  0/ 500 |      0.43
staging S3 (ver) P1 condemn          |  405.77 /  406.66 /  408.24 |    1506 |  5/501/   0/500/ 500 |     63.06
staging S3 (ver) P2 purge            |  238.27 /  238.97 /  239.59 |    1005 |  4/  1/ 500/  0/ 500 |      0.43
staging S3 (ver) TOTAL P1+P2         |  644.04 /  645.63 /  647.83 |    2511 |  9/502/ 500/500/1000 |     63.49
current S3 (unv)                     |  345.99 /  349.82 /  360.17 |    1504 |  3/  1/ 500/  0/1000 |      0.36
staging S3 (unv) P1 condemn          |  628.68 /  633.29 /  636.40 |    2506 |  5/501/ 500/500/1000 |     62.96
staging S3 (unv) P2 purge            |  463.34 /  463.73 /  469.05 |    2005 |  4/  1/1000/  0/1000 |      0.36
staging S3 (unv) TOTAL P1+P2         | 1092.41 / 1096.63 / 1105.45 |    4511 |  9/502/1500/500/2000 |     63.32

--- 1b. MockS3Server (1000 live + 500 condemned x 64 KiB, RTT=2 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     | 1184.05 / 1184.99 / 1186.20 |     504 |  3/  1/   0/  0/ 500 |      0.43
staging S3 (ver) P1 condemn          | 3588.74 / 3591.56 / 3618.25 |    1506 |  5/501/   0/500/ 500 |     63.06
staging S3 (ver) P2 purge            | 2355.15 / 2371.13 / 2372.09 |    1005 |  4/  1/ 500/  0/ 500 |      0.43
staging S3 (ver) TOTAL P1+P2         | 5943.88 / 5963.65 / 5989.38 |    2511 |  9/502/ 500/500/1000 |     63.49
current S3 (unv)                     | 3534.62 / 3534.86 / 3535.43 |    1504 |  3/  1/ 500/  0/1000 |      0.36
staging S3 (unv) P1 condemn          | 5942.63 / 5950.92 / 6162.63 |    2506 |  5/501/ 500/500/1000 |     62.96
staging S3 (unv) P2 purge            | 4709.01 / 4712.99 / 4903.29 |    2005 |  4/  1/1000/  0/1000 |      0.36
staging S3 (unv) TOTAL P1+P2         | 10655.61 / 10659.94 / 11065.91 |    4511 |  9/502/1500/500/2000 |     63.32

--- 1b. MockS3Server (100 live + 100 condemned x 1 MiB, RTT=0 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     |   24.07 /   31.16 /   32.33 |     103 |  2/  1/   0/  0/ 100 |      0.06
staging S3 (ver) P1 condemn          |  201.22 /  205.27 /  206.81 |     305 |  4/101/   0/100/ 100 |    200.08
staging S3 (ver) P2 purge            |   49.98 /   54.26 /   55.92 |     205 |  4/  1/ 100/  0/ 100 |      0.06
staging S3 (ver) TOTAL P1+P2         |  251.20 /  261.07 /  261.19 |     510 |  8/102/ 100/100/ 200 |    200.14
current S3 (unv)                     |   70.86 /   75.47 /   77.92 |     303 |  2/  1/ 100/  0/ 200 |      0.05
staging S3 (unv) P1 condemn          |  249.63 /  249.69 /  250.41 |     505 |  4/101/ 100/100/ 200 |    200.07
staging S3 (unv) P2 purge            |   93.34 /   99.85 /  101.80 |     405 |  4/  1/ 200/  0/ 200 |      0.05
staging S3 (unv) TOTAL P1+P2         |  343.03 /  349.49 /  352.21 |     910 |  8/102/ 300/100/ 400 |    200.12

--- 1b. MockS3Server (100 live + 100 condemned x 1 MiB, RTT=2 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     |  242.26 /  247.12 /  247.45 |     103 |  2/  1/   0/  0/ 100 |      0.06
staging S3 (ver) P1 condemn          |  858.05 /  864.79 /  868.94 |     305 |  4/101/   0/100/ 100 |    200.08
staging S3 (ver) P2 purge            |  483.52 /  491.19 /  519.50 |     205 |  4/  1/ 100/  0/ 100 |      0.06
staging S3 (ver) TOTAL P1+P2         | 1341.58 / 1360.13 / 1384.29 |     510 |  8/102/ 100/100/ 200 |    200.14
current S3 (unv)                     |  724.66 /  728.40 /  879.98 |     303 |  2/  1/ 100/  0/ 200 |      0.05
staging S3 (unv) P1 condemn          | 1327.56 / 1352.18 / 1361.73 |     505 |  4/101/ 100/100/ 200 |    200.07
staging S3 (unv) P2 purge            |  954.75 /  956.18 /  964.29 |     405 |  4/  1/ 200/  0/ 200 |      0.05
staging S3 (unv) TOTAL P1+P2         | 2282.31 / 2316.47 / 2317.91 |     910 |  8/102/ 300/100/ 400 |    200.12
ok
test bench_2_fetch_latency ... 
=== 2. FETCH LATENCY (release, 3 back-to-back runs) ===

--- 2a. LocalDirStore: main hit & true 404 miss (1000 ops) ---
operation                                  |   total ms (min / med / max) |    us/op (min/med/max)
main hit GET 64KiB (direct)                |    5.28 /    5.37 /    6.96 |    5.3/   5.4/   7.0
main hit GET 64KiB (LocalStagingTier)      |    5.20 /    5.30 /    5.47 |    5.2/   5.3/   5.5
main hit GET 64KiB (StoreStagingTier)      |    5.16 /    5.22 /    5.54 |    5.2/   5.2/   5.5
true 404 HEAD (direct, 1 lookup)           |    0.97 /    1.00 /    2.88 |    1.0/   1.0/   2.9
true 404 HEAD (staging, 2 lookups)         |    7.37 /    7.45 /    8.55 |    7.4/   7.4/   8.6
true 404 GET (direct, 1 lookup)            |    1.22 /    1.22 /    1.23 |    1.2/   1.2/   1.2
true 404 GET (staging, 2 lookups)          |    8.35 /    8.37 /    8.49 |    8.3/   8.4/   8.5

--- 2b. LocalDirStore: staging hit + resurrection ---
operation                                      |   total ms (min / med / max) |    us/op (min/med/max)
staging GET 64KiB (500 ops) [LocalStagingTier rename] |   14.51 /   16.19 /   17.14 |   29.0/  32.4/  34.3
staging GET 64KiB (500 ops) [StoreStagingTier copy+del] |   36.36 /   36.45 /   37.91 |   72.7/  72.9/  75.8
staging GET 1MiB (100 ops) [LocalStagingTier rename] |    6.98 /    7.05 /    7.84 |   69.8/  70.5/  78.4
staging GET 1MiB (100 ops) [StoreStagingTier copy+del] |   26.46 /   26.84 /   30.39 |  264.6/ 268.4/ 303.9
staging GET_RANGE 4KiB on 1MiB (100 ops) [LocalStagingTier rename] |    3.00 /    3.03 /    3.23 |   30.0/  30.3/  32.3
staging GET_RANGE 4KiB on 1MiB (100 ops) [StoreStagingTier copy+del] |   27.05 /   27.14 /   27.48 |  270.5/ 271.4/ 274.8

--- 2c. MockS3Server Fetch Latency (RTT=0 ms) ---
operation                                    |   total ms (min / med / max) | med us/op |    reqs | wire MiB
S3 main hit GET 64KiB direct (1000)          |  264.58 /  265.14 /  265.52 |     265.1 |    1000 |    62.50
S3 main hit GET 64KiB staging (1000)         |  265.35 /  266.93 /  267.07 |     266.9 |    1000 |    62.50
S3 true 404 GET direct (1000)                |  233.08 /  237.16 /  238.49 |     237.2 |    1000 |     0.10
S3 true 404 GET staging (1000)               |  468.02 /  470.19 /  476.53 |     470.2 |    2000 |     0.20
S3 staging hit+resurrect 64KiB (200) [eager-del] |  290.79 /  294.26 /  300.13 |    1471.3 |    1200 |    25.02
S3 staging hit+resurrect 64KiB (200) [lazy-del] |  159.58 /  163.58 /  163.76 |     817.9 |     600 |    25.02
S3 staging hit+resurrect 1MiB (50) [eager-del] |  135.62 /  137.04 /  138.14 |    2740.7 |     300 |   100.01
S3 staging hit+resurrect 1MiB (50) [lazy-del] |  116.55 /  116.72 /  119.35 |    2334.4 |     150 |   100.01

--- 2c. MockS3Server Fetch Latency (RTT=2 ms) ---
operation                                    |   total ms (min / med / max) | med us/op |    reqs | wire MiB
S3 main hit GET 64KiB direct (1000)          | 2382.29 / 2390.81 / 2420.91 |    2390.8 |    1000 |    62.50
S3 main hit GET 64KiB staging (1000)         | 2377.68 / 2381.05 / 2402.93 |    2381.0 |    1000 |    62.50
S3 true 404 GET direct (1000)                | 2347.16 / 2349.75 / 2351.88 |    2349.7 |    1000 |     0.10
S3 true 404 GET staging (1000)               | 4692.87 / 4703.78 / 4732.07 |    4703.8 |    2000 |     0.20
S3 staging hit+resurrect 64KiB (200) [eager-del] | 2831.70 / 2836.49 / 2875.46 |   14182.4 |    1200 |    25.02
S3 staging hit+resurrect 64KiB (200) [lazy-del] | 1448.79 / 1464.12 / 1623.54 |    7320.6 |     600 |    25.02
S3 staging hit+resurrect 1MiB (50) [eager-del] |  779.85 /  784.12 /  786.25 |   15682.4 |     300 |   100.01
S3 staging hit+resurrect 1MiB (50) [lazy-del] |  440.73 /  441.35 /  445.13 |    8827.0 |     150 |   100.01
ok
test bench_3_uploader_cost ... 
=== 3. UPLOADER COST: 500 dedupe hits + 500 cold uploads x 64 KiB (release, 3 runs) ===

--- 3a. LocalDirStore (500 main hits + 500 cold uploads) ---
uploader strategy                                  |    wall ms (min / med / max)
current versioned (head + put)                     |   29.65 /   33.43 /   33.75
current unversioned (in-mem reg, per-blob res)     |   28.37 /   31.05 /   31.31
current unversioned (disk reg, batch-50 res)       |  124.37 /  126.24 /  133.72
current unversioned (disk reg, per-blob 100 ops)   |  449.31 /  493.51 /  588.26
staging Strategy A (main+staging check, rename)    |   33.70 /   35.12 /   53.09
staging Strategy B (main-only check, direct put)   |   31.65 /   32.14 /   40.53
staging-hit only (100 ops): Strategy A rename      |    2.45 /    2.46 /    2.60
staging-hit only (100 ops): Strategy B re-put      |    5.94 /    5.95 /    8.25

--- 3b. MockS3Server Uploader (500 main hits + 500 cold uploads, RTT=0 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs |  wire MiB
current S3 versioned (head + put)                |  459.21 /  459.68 /  593.73 |   1500 |     31.25
current S3 unversioned (res + head + put)        |  413.41 /  440.78 /  645.54 |   1500 |     31.25
staging S3 Strategy A (main+staging check)       |  576.56 /  584.78 /  800.09 |   2000 |     31.30
staging S3 Strategy B (main-only, direct put)    |  438.81 /  463.88 /  505.53 |   1500 |     31.25
S3 staging-hit (100): Strategy A resurrect       |  158.42 /  163.55 /  181.59 |    600 |     12.50
S3 staging-hit (100): Strategy B direct put      |   56.48 /   60.33 /   61.33 |    200 |      6.25

--- 3b. MockS3Server Uploader (500 main hits + 500 cold uploads, RTT=2 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs |  wire MiB
current S3 versioned (head + put)                | 3583.04 / 3635.75 / 3666.66 |   1500 |     31.25
current S3 unversioned (res + head + put)        | 3567.56 / 3575.17 / 3620.70 |   1500 |     31.25
staging S3 Strategy A (main+staging check)       | 4760.73 / 4817.86 / 4927.03 |   2000 |     31.30
staging S3 Strategy B (main-only, direct put)    | 3560.81 / 3590.71 / 3785.09 |   1500 |     31.25
S3 staging-hit (100): Strategy A resurrect       | 1430.62 / 1433.82 / 1773.26 |    600 |     12.50
S3 staging-hit (100): Strategy B direct put      |  479.50 /  486.92 /  496.24 |    200 |      6.25
ok
test bench_4_footprint_and_dwell ... 
=== 4. CONDEMNED STORAGE FOOTPRINT & DWELL TIME (500 dead x 64 KiB = 31.2 MiB, 5-min GC ticks over 60 min) ===
scenario / collector config                            |   main MiB*m |    stg MiB*m |    tot MiB*m | reclaim @m
Aged (60m): current GC (F=15m, G=30m)                  |          0.0 |          0.0 |          0.0 |         0m
Aged (60m): staging GC (F=0, C=0, stg_G=10m)           |          0.0 |        468.8 |        468.8 |        15m
Aged (60m): staging GC (F=15m, C=5m, stg_G=25m)        |          0.0 |        937.5 |        937.5 |        30m
Fresh (1m): current GC (F=15m, G=30m)                  |        937.5 |          0.0 |        937.5 |        30m
Fresh (1m): current GC (F=0, G=10m)                    |        312.5 |          0.0 |        312.5 |        10m
Fresh (1m): staging GC (F=0, C=0, stg_G=10m)           |          0.0 |        468.8 |        468.8 |        15m
Fresh (1m): staging GC (F=0, C=5m, stg_G=10m)          |        156.2 |        468.8 |        625.0 |        20m
ok
test bench_5_complexity_summary ... 
=== 5. CODE & OPERATIONAL COMPLEXITY ===
source file                        |  total LOC |   code LOC
src/gc.rs (current GC)             |        516 |        392
src/uploader.rs (freshness dedupe) |        177 |        124
src/registry.rs (incl. reservations) |        850 |        599
src/staging.rs (staging tier + GC) |       1486 |       1091
ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 240.39s
```
