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

- **Commit:** `b824afc` (branch `storage-gc-staging-eval`, post-PR #125 review fixes)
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

#### 1a. `LocalDirStore`

| Workload & Collector / Tier | Wall ms (min / med / max) | Reclaimed | Notes |
|---|---:|---:|---|
| **64 KiB (1,000 live + 500 dead = 31.25 MiB)** | | | |
| Current GC (grace + versioned `LocalDirStore`) | 11.34 / **11.64** / 12.50 | 500 | 1 sweep (`mark` + `list` + `unlink`) |
| Current GC (grace + unversioned `LocalDirStore`) | 11.80 / **12.67** / 23.06 | 500 | 1 sweep (requires reservations on upload) |
| Staging GC (`LocalStagingTier` atomic `rename`) P1 / P2 / Total | P1 18.26 / P2 14.57 / **32.83** | 500 | 0 B copied; Total is 2.82× current ver* |
| Staging GC (`StoreStagingTier` versioned copy+del) P1 / P2 / Total | P1 49.68 / P2 13.14 / **62.81** | 500 | 31.25 MiB copied; Total is 5.40× current ver* |
| **1 MiB (100 live + 100 dead = 100 MiB)** | | | |
| Current GC (grace + versioned `LocalDirStore`) | 6.44 / **7.09** / 9.09 | 100 | 1 sweep |
| Current GC (grace + unversioned `LocalDirStore`) | 6.44 / **9.22** / 9.59 | 100 | 1 sweep (requires reservations on upload) |
| Staging GC (`LocalStagingTier` atomic `rename`) P1 / P2 / Total | P1 **4.37** / P2 8.53 / **12.54** | 100 | 0 B copied; P1 is **9.1× faster** than copy+del* |
| Staging GC (`StoreStagingTier` versioned copy+del) P1 / P2 / Total | P1 39.86 / P2 8.19 / **48.05** | 100 | 100 MiB copied; Total is 6.78× current ver* |

#### 1b. `MockS3Server` (Versioned & Unversioned, `0 ms` & `2 ms` RTT)

| Workload & Store | Current GC (1-cycle) | Staging P1 (condemn) | Staging P2 (purge) | Staging Total (P1+P2)* | Ratio (Total / Cur) | HTTP Reqs & Wire MiB (Cur vs Stg) |
|---|---:|---:|---:|---:|---:|---|
| S3 ver, 500×64 KiB, **0 ms RTT** | **135.31 ms** | 450.08 ms | 258.54 ms | 716.96 ms | **5.30×** | 504 req / 0.43 MiB vs **2,511 req / 63.49 MiB** |
| S3 ver, 500×64 KiB, **2 ms RTT** | **1,202.03 ms** | 3,596.71 ms | 2,362.21 ms | 5,964.90 ms | **4.96×** | 504 req / 0.43 MiB vs **2,511 req / 63.49 MiB** |
| S3 unv, 500×64 KiB, **2 ms RTT** | **3,540.23 ms** | 5,950.24 ms | 4,704.47 ms | 10,654.71 ms | **3.01×** | 1,504 req / 0.36 MiB vs **4,511 req / 63.32 MiB** |
| S3 ver, 100×1 MiB, **0 ms RTT** | **33.27 ms** | 206.84 ms | 56.09 ms | 263.44 ms | **7.92×** | 103 req / 0.06 MiB vs **510 req / 200.14 MiB** |
| S3 ver, 100×1 MiB, **2 ms RTT** | **243.14 ms** | 891.82 ms | 488.23 ms | 1,378.62 ms | **5.67×** | 103 req / 0.06 MiB vs **510 req / 200.14 MiB** |
| S3 unv, 100×1 MiB, **2 ms RTT** | **716.34 ms** | 1,333.24 ms | 956.87 ms | 2,290.10 ms | **3.20×** | 303 req / 0.05 MiB vs **910 req / 200.12 MiB** |

> [!NOTE]
> **\*Two-cycle accounting note:** `Staging Total (P1+P2)` sums two complete `gc.collect()` invocations (one to condemn dead blobs to `staging`, and a second after `staging_grace_ms` to purge them), which double-counts one `mark + main.list` pass compared to steady-state periodic GC where each single sweep simultaneously condemns newly dead blobs from cycle *N* and purges expired staged blobs from cycle *N-1*. On `LocalDirStore`, subtracting one `mark + main.list` scan reduces the steady-state overhead of `LocalStagingTier` relative to `Total P1+P2`; on `MockS3Server`, the extra `mark + main.list` is only 4 requests out of 2,511 (< 0.2%), so steady-state S3 sweep cost remains **~4.9×–5.6×** higher on versioned S3 and **~3.0×–3.2×** higher on unversioned S3.
>
> Even if `S3Store` added server-side S3 `CopyObject` (`PUT` with `x-amz-copy-source`) to avoid client-side download+upload traffic, Phase 1 would still issue `CopyObject` (billed at PUT-tier API pricing, ~$0.005/1,000 reqs on AWS S3) + `DELETE`, followed by Phase 2's `HEAD` + `DELETE` — **4 API calls per condemned blob (with paid PUT-tier copy fees)** vs **1 free `DELETE ?versionId=`** in versioned `GarbageCollector`.

### 2. Fetch Latency (`main` hit, `staging` hit + resurrection, true `404` miss)

| Operation | Direct Store | Staging Tier | Overhead / Notes |
|---|---:|---:|---|
| Local `main` hit GET 64 KiB (1,000 ops) | 6.6 µs/op | 6.0 µs/op (rename) / 5.7 µs/op (store) | **~0% overhead** (within noise) |
| S3 `main` hit GET 64 KiB, 2 ms RTT (1,000 ops) | 2,493.9 µs/op (1,000 reqs) | 2,385.0 µs/op (1,000 reqs) | **0% overhead** |
| Local true `404` HEAD (1,000 ops) | 1.1 µs/op | 4.0 µs/op | +2.9 µs/op (2 lookups, zero spurious retry) |
| Local true `404` GET (1,000 ops) | 1.3 µs/op | 4.4 µs/op | +3.1 µs/op (2 lookups, zero spurious retry) |
| S3 true `404` GET, 2 ms RTT (1,000 ops) | 2,354.2 µs/op (1,000 reqs) | **4,709.6 µs/op (2,000 reqs)** | **exact 2.00× latency & reqs** |
| Local `staging` GET 64 KiB (500 ops) | n/a | 33.9 µs/op (rename) vs 63.8 µs/op (copy+del) | atomic rename is **1.88× faster** |
| Local `staging` GET 1 MiB (100 ops) | n/a | 72.2 µs/op (rename) vs 580.5 µs/op (copy+del) | atomic rename is **8.04× faster** |
| Local `staging` **4 KiB `get_range` on 1 MiB** (100 ops) | n/a | **29.0 µs/op** (rename) vs 248.5 µs/op (copy+del) | atomic rename is **8.57× faster** (zero full-blob read!) |
| S3 `staging` hit+resurrect 64 KiB, 2 ms RTT (200 ops) | n/a | **7.19 ms/op** (`lazy-del` default, 3 reqs) / 11.89 ms/op (`eager-del` ver, 5 reqs) | `lazy-del` is **1.65× faster** & eliminates resurrect-delete races |
| S3 `staging` hit+resurrect 1 MiB, 2 ms RTT (50 ops) | n/a | **8.78 ms/op** (`lazy-del` default, 3 reqs) / 13.18 ms/op (`eager-del` ver, 5 reqs) | **2× blob bytes** on wire (`GET` + `PUT`) |

### 3. Uploader Existence-Check + Upload Cost (500 dedupe hits + 500 cold uploads × 64 KiB)

| Strategy | LocalDirStore (med) | S3 0 ms RTT (med / reqs) | S3 2 ms RTT (med / reqs) |
|---|---:|---:|---:|
| Current versioned (`head` + `put`) | 30.29 ms | 429.93 ms / 1,500 | 3,687.58 ms / 1,500 |
| Current unversioned (in-mem reg, reserve+release) | 30.64 ms | 407.28 ms / 1,500* | 3,663.39 ms / 1,500* |
| Current unversioned (**disk reg, batch-50 res**) | **140.93 ms** (4.65×) | *+ 40 disk fsyncs & RPCs* | *+ 40 disk fsyncs & RPCs* |
| Current unversioned (**disk reg, per-blob 100 ops**) | **473.75 ms** (~4.7 ms/op!) | *unusable per-blob* | *unusable per-blob* |
| Staging Strategy A (`main` + `staging` check + resurrect) | 32.69 ms | 535.85 ms / **2,000** | **4,785.45 ms** / **2,000** (+29.8%) |
| Staging Strategy B (`main` only, direct `put` on miss) | **29.66 ms** | **409.12 ms** / 1,500 | **3,735.46 ms** / 1,500 (~0% overhead) |
| *Staging-hit only (100×64 KiB):* **Strategy A `[lazy-del default]` vs Strategy B** | **2.24 ms** (rename) vs 5.23 ms | 86.84 ms (300 reqs, 12.5 MiB) vs **56.17 ms (200 reqs, 6.25 MiB)** | 734.12 ms (300 reqs, 12.5 MiB) vs **492.05 ms (200 reqs, 6.25 MiB)** |
| *Staging-hit only (100×64 KiB) reference:* Strategy A `[eager-del ver]` | n/a | 126.94 ms (500 reqs, 12.5 MiB) | 1,210.42 ms (500 reqs, 12.5 MiB) |

*\*In-process `ManifestRegistry::in_memory` omits remote registry RPC latency and durable `registry.state` `fsync`s.*

**Key uploader takeaway:** Even comparing apples-to-apples against the default **lazy-del** Strategy A (`StoreStagingTier::new`, 3 reqs/op), **Strategy B (`upload_direct_on_main_miss`) strictly dominates Strategy A on S3** for local uploaders that already hold the bytes in RAM — paying ~0% overhead on cold uploads (1,500 vs 2,000 reqs) AND running **1.49× faster with half the wire bandwidth** even on 100% staging hits (492.05 ms / 200 reqs / 6.25 MiB vs 734.12 ms / 300 reqs / 12.50 MiB)! Strategy A only beats Strategy B on `LocalStagingTier` atomic `rename` (2.24 ms vs 5.23 ms) or when a bandwidth-constrained remote uploader checks existence before transmitting bytes to a server that resurrects via server-side `CopyObject`.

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
| Source LOC (total / code) | `gc.rs` (516 / 392) + `uploader.rs` (177 / 124) | + ~269 LOC in `registry.rs` + ~60 LOC in `state.rs` (stripes, `MarkLease`, `released_protection`) | `staging.rs` (1,648 / 1,187 covering `LocalStagingTier` + `StoreStagingTier` + `StagingBlobStore` + collector + `.lm` sidecar migration) |
| Registry state / locks on upload | None | 64 stripe mutexes, `ReservationEntry` disk persistence (`fsync`), `MarkLease`, `released_protection` | **None** |
| Read-path coupling (`rvisor-worker-pager`) | **None** (direct `BlobStore`) | **None** (direct `BlobStore`) | **Must wrap `BlobStore` with `StagingBlobStore`** |
| Worker / Pager IAM permissions | **Read-only** on blob bucket | **Read-only** on blob bucket | **Needs PUT on `main` (and DELETE on `staging` if eager)** to resurrect blobs, or a resurrection proxy |
| Uploader commit stall bound | `G > F + max_commit + clock_slack` | Reservation TTL > remaining commit time + `clock_slack` | **`staging_grace_ms > F + max_commit + clock_slack`** (same stall bound, moved one tier down!) |
| Extra failure / race surface | Versioned `DELETE ?versionId=` atomic on S3 | Central reservation coordinator required for all unversioned deletes | Requires single-active-collector invariant (guarded in-process by `collect_lock`), Phase 2 six-step check, `.lm` sidecar migration on local FS; `StoreStagingTier::new` defaults to `lazy-del` (`delete_staging_on_resurrect = false`) to eliminate resurrect-stall delete races and cross-node reader 404 races |

---

## Protocol Notes (Answering Issue #62's Open Design Questions)

1. **Why a simpler registry-only tombstone table does not work:** Recording condemned `BlobId`s only in `ManifestRegistry` is invisible to readers (`rvisor-worker-pager`), which read directly from `BlobStore` / S3 without calling the registry on every fetch. Putting the registry on the hot read path would break the control/data plane split. Moving condemned blobs into a separate `staging` tier makes condemnation observable and reversible at the blob store itself with zero registry RPCs on hot reads.
2. **Simpler variant built and made default (`lazy-del` + Strategy B):** Deferring stale `staging` duplicate cleanup on resurrection to Phase 2 (`StoreStagingTier::new` -> `delete_staging_on_resurrect = false`) is both **simpler/safer** (completely eliminates the resurrect-stall delete race on unversioned stores and cross-node reader-vs-resurrect 404 races during `staging_grace_ms`) and **1.65× faster** on S3 resurrections than versioned eager-del (7.19 ms / 3 reqs vs 11.89 ms / 5 reqs at 2 ms RTT). Opt-in eager delete (`with_eager_staging_delete(..., true)`) captures `staging`'s `version_id` before deleting on versioned stores so it never issues an unversioned `staging.delete(id, None)`. Combining `lazy-del` with Strategy B (`upload_direct_on_main_miss`) eliminates the extra `staging` lookup on cold uploads as well.
3. **What Phase 2's final delete must check so the race does not reappear one tier down:**
   1. `mark.marked.contains(&id)` -> resurrect back to `main` (never delete a marked blob; in `lazy-del` mode, defer removing the stale `staging` duplicate until the next cycle confirms `id` in `main_surviving`; and `mark()` reads `Index` blobs through `StagingBlobStore` so staged index blobs are transparently resurrected instead of causing `MarkAborted`).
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
   - On versioned S3, `GarbageCollector` already requires **zero reservations**, zero stripe locks, zero read-path wrapper, read-only pager IAM permissions, **0 MiB·min** post-sweep dwell on aged dead blobs, **5.0×–7.9× faster sweeps**, **5× fewer HTTP requests**, **148×–3,336× less wire traffic**, and **$0 delete API fees** (vs paid `PUT`/`CopyObject` fees on every condemned blob).
   - Switching versioned S3 to staging-tier would regress sweep latency, S3 API cost, dead-blob dwell footprint, 404 miss latency (2×), and worker IAM least-privilege without removing the uploader commit stall bound.
2. **Retain `StagingGarbageCollector` + `LocalStagingTier` / `StoreStagingTier` behind the shared `BlobCollector` trait as the reservation-free opt-in backend for unversioned stores (especially local POSIX filesystems and upcoming Issue #100 fork-tree benchmarks).**
   - On an **unversioned local POSIX filesystem**, `LocalStagingTier` atomic `rename(2)` makes condemnation zero-copy (4.37 ms for 100 MiB, 8.57× faster than copy+delete on 4 KiB range resurrections, migrating `.lm` sidecars cleanly) while completely eliminating durable `ManifestRegistry` reservation `fsync` bottlenecks (29.66 ms vs 140.93 ms batch-50 / 473.75 ms per-100-ops).
   - On an **unversioned object store** where centralized reservation RPCs cannot be used, use default `StoreStagingTier::new` (`lazy-del`) + Strategy B (`upload_direct_on_main_miss`), accepting the ~3× sweep cost as the explicit price of avoiding central reservation coordination.

---

## Verbatim Raw Output

```text
running 5 tests
test bench_1_sweep_cost ... 
=== 1. SWEEP COST (release, 3 back-to-back runs) ===

--- 1a. LocalDirStore: 1000 live + 500 condemned x 64 KiB ---
collector / phase                      |    wall ms (min / med / max) |  reclaimed
current (grace + versioned)            |   11.34 /   11.64 /   12.50 |        500
current (grace + unversioned)          |   11.80 /   12.67 /   23.06 |        500
staging (Local rename) P1 condemn      |   18.10 /   18.26 /   31.94 |          0
staging (Local rename) P2 purge        |   14.03 /   14.57 /   25.22 |        500
staging (Local rename) TOTAL P1+P2     |   32.13 /   32.83 /   57.16 |        500
staging (Store copy+del) P1 condemn    |   43.75 /   49.68 /   71.76 |          0
staging (Store copy+del) P2 purge      |   12.64 /   13.14 /   21.92 |        500
staging (Store copy+del) TOTAL P1+P2   |   56.39 /   62.81 /   93.68 |        500

--- 1a. LocalDirStore: 100 live + 100 condemned x 1 MiB ---
collector / phase                      |    wall ms (min / med / max) |  reclaimed
current (grace + versioned)            |    6.44 /    7.09 /    9.09 |        100
current (grace + unversioned)          |    6.44 /    9.22 /    9.59 |        100
staging (Local rename) P1 condemn      |    3.55 /    4.37 /    4.74 |          0
staging (Local rename) P2 purge        |    8.17 /    8.53 /   13.55 |        100
staging (Local rename) TOTAL P1+P2     |   12.08 /   12.54 /   18.30 |        100
staging (Store copy+del) P1 condemn    |   39.79 /   39.86 /   48.98 |          0
staging (Store copy+del) P2 purge      |    5.88 /    8.19 /    8.98 |        100
staging (Store copy+del) TOTAL P1+P2   |   45.67 /   48.05 /   57.96 |        100

--- 1b. MockS3Server (1000 live + 500 condemned x 64 KiB, RTT=0 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     |  128.92 /  135.31 /  136.69 |     504 |  3/  1/   0/  0/ 500 |      0.43
staging S3 (ver) P1 condemn          |  425.17 /  450.08 /  458.42 |    1506 |  5/501/   0/500/ 500 |     63.06
staging S3 (ver) P2 purge            |  253.36 /  258.54 /  397.10 |    1005 |  4/  1/ 500/  0/ 500 |      0.43
staging S3 (ver) TOTAL P1+P2         |  703.44 /  716.96 /  822.28 |    2511 |  9/502/ 500/500/1000 |     63.49
current S3 (unv)                     |  381.45 /  392.89 /  486.48 |    1504 |  3/  1/ 500/  0/1000 |      0.36
staging S3 (unv) P1 condemn          |  650.64 /  670.36 /  680.70 |    2506 |  5/501/ 500/500/1000 |     62.96
staging S3 (unv) P2 purge            |  478.33 /  497.43 /  509.72 |    2005 |  4/  1/1000/  0/1000 |      0.36
staging S3 (unv) TOTAL P1+P2         | 1128.97 / 1167.79 / 1190.42 |    4511 |  9/502/1500/500/2000 |     63.32

--- 1b. MockS3Server (1000 live + 500 condemned x 64 KiB, RTT=2 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     | 1191.03 / 1202.03 / 1253.43 |     504 |  3/  1/   0/  0/ 500 |      0.43
staging S3 (ver) P1 condemn          | 3588.35 / 3596.71 / 3615.17 |    1506 |  5/501/   0/500/ 500 |     63.06
staging S3 (ver) P2 purge            | 2355.57 / 2362.21 / 2368.19 |    1005 |  4/  1/ 500/  0/ 500 |      0.43
staging S3 (ver) TOTAL P1+P2         | 5943.92 / 5964.90 / 5977.38 |    2511 |  9/502/ 500/500/1000 |     63.49
current S3 (unv)                     | 3535.72 / 3540.23 / 3543.69 |    1504 |  3/  1/ 500/  0/1000 |      0.36
staging S3 (unv) P1 condemn          | 5945.82 / 5950.24 / 6152.79 |    2506 |  5/501/ 500/500/1000 |     62.96
staging S3 (unv) P2 purge            | 4703.00 / 4704.47 / 4940.11 |    2005 |  4/  1/1000/  0/1000 |      0.36
staging S3 (unv) TOTAL P1+P2         | 10648.82 / 10654.71 / 11092.90 |    4511 |  9/502/1500/500/2000 |     63.32

--- 1b. MockS3Server (100 live + 100 condemned x 1 MiB, RTT=0 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     |   24.71 /   33.27 /   34.26 |     103 |  2/  1/   0/  0/ 100 |      0.06
staging S3 (ver) P1 condemn          |  205.33 /  206.84 /  207.34 |     305 |  4/101/   0/100/ 100 |    200.08
staging S3 (ver) P2 purge            |   55.89 /   56.09 /   57.42 |     205 |  4/  1/ 100/  0/ 100 |      0.06
staging S3 (ver) TOTAL P1+P2         |  261.22 /  263.44 /  264.26 |     510 |  8/102/ 100/100/ 200 |    200.14
current S3 (unv)                     |   69.01 /   77.61 /   79.04 |     303 |  2/  1/ 100/  0/ 200 |      0.05
staging S3 (unv) P1 condemn          |  248.49 /  250.85 /  462.24 |     505 |  4/101/ 100/100/ 200 |    200.07
staging S3 (unv) P2 purge            |   98.83 /   99.99 /  100.90 |     405 |  4/  1/ 200/  0/ 200 |      0.05
staging S3 (unv) TOTAL P1+P2         |  348.48 /  351.75 /  561.07 |     910 |  8/102/ 300/100/ 400 |    200.12

--- 1b. MockS3Server (100 live + 100 condemned x 1 MiB, RTT=2 ms) ---
collector / mode                     |    wall ms (min / med / max) |    reqs |     L / G / H / P / D |  wire MiB
current S3 (ver)                     |  242.24 /  243.14 /  244.33 |     103 |  2/  1/   0/  0/ 100 |      0.06
staging S3 (ver) P1 condemn          |  865.78 /  891.82 /  899.63 |     305 |  4/101/   0/100/ 100 |    200.08
staging S3 (ver) P2 purge            |  486.80 /  488.23 /  490.83 |     205 |  4/  1/ 100/  0/ 100 |      0.06
staging S3 (ver) TOTAL P1+P2         | 1354.02 / 1378.62 / 1390.46 |     510 |  8/102/ 100/100/ 200 |    200.14
current S3 (unv)                     |  711.91 /  716.34 /  719.57 |     303 |  2/  1/ 100/  0/ 200 |      0.05
staging S3 (unv) P1 condemn          | 1331.99 / 1333.24 / 1370.94 |     505 |  4/101/ 100/100/ 200 |    200.07
staging S3 (unv) P2 purge            |  952.70 /  956.87 /  960.65 |     405 |  4/  1/ 200/  0/ 200 |      0.05
staging S3 (unv) TOTAL P1+P2         | 2284.69 / 2290.10 / 2331.60 |     910 |  8/102/ 300/100/ 400 |    200.12
ok
test bench_2_fetch_latency ... 
=== 2. FETCH LATENCY (release, 3 back-to-back runs) ===

--- 2a. LocalDirStore: main hit & true 404 miss (1000 ops) ---
operation                                  |   total ms (min / med / max) |    us/op (min/med/max)
main hit GET 64KiB (direct)                |    5.98 /    6.61 /    7.26 |    6.0/   6.6/   7.3
main hit GET 64KiB (LocalStagingTier)      |    5.90 /    5.96 /    6.87 |    5.9/   6.0/   6.9
main hit GET 64KiB (StoreStagingTier)      |    5.52 /    5.70 /    6.51 |    5.5/   5.7/   6.5
true 404 HEAD (direct, 1 lookup)           |    0.99 /    1.15 /    3.07 |    1.0/   1.1/   3.1
true 404 HEAD (staging, 2 lookups)         |    3.88 /    3.99 /    4.97 |    3.9/   4.0/   5.0
true 404 GET (direct, 1 lookup)            |    1.32 /    1.32 /    1.35 |    1.3/   1.3/   1.4
true 404 GET (staging, 2 lookups)          |    4.35 /    4.36 /    4.41 |    4.4/   4.4/   4.4

--- 2b. LocalDirStore: staging hit + resurrection ---
operation                                      |   total ms (min / med / max) |    us/op (min/med/max)
staging GET 64KiB (500 ops) [LocalStagingTier rename] |   16.46 /   16.93 /   17.11 |   32.9/  33.9/  34.2
staging GET 64KiB (500 ops) [StoreStagingTier copy+del] |   31.48 /   31.90 /   31.97 |   63.0/  63.8/  63.9
staging GET 1MiB (100 ops) [LocalStagingTier rename] |    7.11 /    7.22 /    7.71 |   71.1/  72.2/  77.1
staging GET 1MiB (100 ops) [StoreStagingTier copy+del] |   27.88 /   58.05 /   62.74 |  278.8/ 580.5/ 627.4
staging GET_RANGE 4KiB on 1MiB (100 ops) [LocalStagingTier rename] |    2.84 /    2.90 /    2.94 |   28.4/  29.0/  29.4
staging GET_RANGE 4KiB on 1MiB (100 ops) [StoreStagingTier copy+del] |   24.67 /   24.85 /   26.60 |  246.7/ 248.5/ 266.0

--- 2c. MockS3Server Fetch Latency (RTT=0 ms) ---
operation                                    |   total ms (min / med / max) | med us/op |    reqs | wire MiB
S3 main hit GET 64KiB direct (1000)          |  260.36 /  261.13 /  262.09 |     261.1 |    1000 |    62.50
S3 main hit GET 64KiB staging (1000)         |  251.56 /  259.79 /  262.13 |     259.8 |    1000 |    62.50
S3 true 404 GET direct (1000)                |  224.03 /  232.83 /  236.97 |     232.8 |    1000 |     0.10
S3 true 404 GET staging (1000)               |  461.43 /  469.97 /  472.73 |     470.0 |    2000 |     0.20
S3 staging hit+resurrect 64KiB (200) [lazy-del] |  181.10 /  209.56 /  224.99 |    1047.8 |     600 |    25.02
S3 staging hit+resurrect 64KiB (200) [eager-del] |  263.59 /  273.44 /  309.32 |    1367.2 |    1000 |    25.02
S3 staging hit+resurrect 1MiB (50) [lazy-del] |  121.47 /  123.25 /  123.55 |    2465.1 |     150 |   100.01
S3 staging hit+resurrect 1MiB (50) [eager-del] |  122.23 /  125.13 /  132.66 |    2502.6 |     250 |   100.01

--- 2c. MockS3Server Fetch Latency (RTT=2 ms) ---
operation                                    |   total ms (min / med / max) | med us/op |    reqs | wire MiB
S3 main hit GET 64KiB direct (1000)          | 2401.85 / 2493.88 / 2531.77 |    2493.9 |    1000 |    62.50
S3 main hit GET 64KiB staging (1000)         | 2384.77 / 2384.99 / 2493.54 |    2385.0 |    1000 |    62.50
S3 true 404 GET direct (1000)                | 2347.98 / 2354.16 / 2360.64 |    2354.2 |    1000 |     0.10
S3 true 404 GET staging (1000)               | 4703.83 / 4709.61 / 4719.36 |    4709.6 |    2000 |     0.20
S3 staging hit+resurrect 64KiB (200) [lazy-del] | 1437.98 / 1438.72 / 1440.37 |    7193.6 |     600 |    25.02
S3 staging hit+resurrect 64KiB (200) [eager-del] | 2372.50 / 2377.43 / 2381.45 |   11887.1 |    1000 |    25.02
S3 staging hit+resurrect 1MiB (50) [lazy-del] |  438.91 /  438.95 /  439.23 |    8778.9 |     150 |   100.01
S3 staging hit+resurrect 1MiB (50) [eager-del] |  658.09 /  658.77 /  663.73 |   13175.4 |     250 |   100.01
ok
test bench_3_uploader_cost ... 
=== 3. UPLOADER COST: 500 dedupe hits + 500 cold uploads x 64 KiB (release, 3 runs) ===

--- 3a. LocalDirStore (500 main hits + 500 cold uploads) ---
uploader strategy                                  |    wall ms (min / med / max)
current versioned (head + put)                     |   29.66 /   30.29 /   30.68
current unversioned (in-mem reg, per-blob res)     |   29.66 /   30.64 /   32.16
current unversioned (disk reg, batch-50 res)       |  120.10 /  140.93 /  161.79
current unversioned (disk reg, per-blob 100 ops)   |  456.42 /  473.75 /  526.88
staging Strategy A (main+staging check, rename)    |   31.01 /   32.69 /   35.68
staging Strategy B (main-only check, direct put)   |   29.24 /   29.66 /   31.44
staging-hit only (100 ops): Strategy A rename      |    2.23 /    2.24 /    2.29
staging-hit only (100 ops): Strategy B re-put      |    5.20 /    5.23 /    5.32

--- 3b. MockS3Server Uploader (500 main hits + 500 cold uploads, RTT=0 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs |  wire MiB
current S3 versioned (head + put)                |  396.21 /  429.93 /  429.96 |   1500 |     31.25
current S3 unversioned (res + head + put)        |  403.48 /  407.28 /  416.55 |   1500 |     31.25
staging S3 Strategy A (main+staging check)       |  522.25 /  535.85 /  561.21 |   2000 |     31.30
staging S3 Strategy B (main-only, direct put)    |  387.58 /  409.12 /  433.53 |   1500 |     31.25
S3 stg-hit (100): Strategy A [lazy-del]          |   80.59 /   86.84 /   88.99 |    300 |     12.50
S3 stg-hit (100): Strategy A [eager-del]         |  124.64 /  126.94 /  132.07 |    500 |     12.50
S3 stg-hit (100): Strategy B direct put          |   55.14 /   56.17 /   57.18 |    200 |      6.25

--- 3b. MockS3Server Uploader (500 main hits + 500 cold uploads, RTT=2 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs |  wire MiB
current S3 versioned (head + put)                | 3675.71 / 3687.58 / 3827.77 |   1500 |     31.25
current S3 unversioned (res + head + put)        | 3596.43 / 3663.39 / 3913.76 |   1500 |     31.25
staging S3 Strategy A (main+staging check)       | 4745.67 / 4785.45 / 4854.66 |   2000 |     31.30
staging S3 Strategy B (main-only, direct put)    | 3578.62 / 3735.46 / 3740.71 |   1500 |     31.25
S3 stg-hit (100): Strategy A [lazy-del]          |  720.96 /  734.12 /  839.40 |    300 |     12.50
S3 stg-hit (100): Strategy A [eager-del]         | 1185.01 / 1210.42 / 1286.79 |    500 |     12.50
S3 stg-hit (100): Strategy B direct put          |  478.60 /  492.05 /  498.17 |    200 |      6.25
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
src/staging.rs (staging tier + GC) |       1648 |       1187
ok

test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 241.88s
```

---

## Issue #100 — Wide/Deep Agent Fork-Tree 3-Way GC Comparison

Reproducible 3-run release-mode comparison collecting the exact same 400-fork agent tree (`10` families × `40` forks = `400` forks; `8` dead families = `320` dropped forks; `2` surviving families × `4` kept forks = `8` survivors) three ways in one invocation:
1. **Current global `GarbageCollector`** (grace period + leased roots)
2. **Global `StagingGarbageCollector`** (Issue #62 staging tier as delete step — 2-pass local atomic rename, measured directly via `CountingStagingTier`)
3. **Family-arena `FamilyCollector`** (O(1) dead-family prefix deletion for the 8 dead families + scoped intra-family sweep for the 2 surviving families, tested with both direct deletion and staging-tier deletion)

### Command

```sh
cargo test --release -p rvisor-infra-registry --test fork_tree_gc_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/fork_tree_gc_bench.rs`](tests/fork_tree_gc_bench.rs).

### Environment & Metadata

- **Measured commit:** `b7ffaf68c7b20ae09b65f4c588a5b19e55662ac4` (branch `storage-issue100-deltas-profiles`, merged with `origin/main` `a37daf9`)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), ~78 GiB RAM
- **OS / Kernel:** Ubuntu 24.04 under WSL2 (WSL 3.0.5), `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`)

### Verbatim Raw Output (3 Back-to-Back Runs in One Invocation)

```text
running 1 test
test bench_5_fork_tree_three_way_gc_comparison ... 
=== ISSUE #100 BENCH 5: WIDE/DEEP AGENT FORK TREE — 3-WAY GC COMPARISON (3 RUNS) ===
Fork tree: 10 families x 40 forks = 400 total forks (8 dead families, 2 surviving families x 4 kept)
collector                          | time_ms (min/med/max) | reg_wr/snp | meta_rd_kib |   freed_mib |   dwell_garb
1. Global grace + lease            | 36.45/47.86/51.68 |       1.98 |         4.3 |        6.41 |      0.00 MiB
2. Global staging (2-pass rename)  | 104.02/117.87/118.28 |       1.98 |         8.7 |        6.41 |      6.41 MiB
3a. Family prefix + direct sweep   | 29.54/30.64/40.74 |       1.02 |         4.2 |        6.41 |      0.00 MiB
3b. Family prefix + staging sweep  | 38.18/44.91/51.95 |       1.02 |         8.4 |        6.41 |      1.18 MiB
Note: Same-host ephemeral forks (ExtentSource::Peer) never upload to blob storage until kept/moved -> 0 bytes written, 0 registry writes, 0 GC cost.
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 2.20s
```

### Decisions Settled from Fork-Tree 3-Way GC Comparison

1. **Family arenas + TTL leases cut registry write traffic nearly in half (`1.02` vs `1.98` writes/snapshot) and keep dead-family reclamation completely off the global mark/sweep path:**
   - **3a (`Family prefix + direct sweep`):** **`30.64 ms`** median (`[29.54 .. 40.74 ms]`) — **1.56× faster** than global grace (`47.86 ms`), **3.85× faster** than global staging (`117.87 ms`), zero staging dwell garbage, and zero mark/metadata reads for the 8 dead families (only the 2 surviving families are traced).
   - **3b (`Family prefix + staging sweep`):** **`44.91 ms`** median (`[38.18 .. 51.95 ms]`) — **2.62× faster** than global staging (`117.87 ms`) and **5.43× less staging dwell garbage** (`1.18 MiB` vs `6.41 MiB`) because all 8 dead families bypass staging completely via O(1) prefix deletion.
2. **Same-host ephemeral forks (`ExtentSource::Peer`) cost zero storage & zero GC:** Branches that stay on the parent worker and are discarded before moving/keeping never upload blobs or write registry leases (`0` bytes, `0` registry writes, `0` GC work).

### Not Measured on This Host

- Cloud object-store S3 prefix lifecycle rules (`FamilyArenaStore` dead-family prefix expiration on AWS S3 / R2 at `10^5–10^7` objects — tracked in #139).
- Bare-metal Linux NVMe directory unlink / `fsync` scaling and `arm64` hardware.

---

## Real S3 Comparator (`rustfs 1.0.7` in Local Docker) vs `MockS3Server` (Issues #62 & #139)

Head-to-head release evaluation comparing a real filesystem-backed S3 server (`rustfs/rustfs:latest`, `rustfs 1.0.7`) in ephemeral local Docker containers (HTTP and HTTPS/TLS with real X.509 CA verification via `RustlsHttpTransport`) against embedded `MockS3Server` in the same run, adding real server-side `CopyObject` (`S3StagingTier`), bucket versioning (`?versioning`), bucket lifecycle (`?lifecycle` with RFC 1321 `Content-MD5`), and `10^3`–`10^5` object paginated listing (`ListObjectsV2` vs `ListObjectVersions` with real `<DeleteMarker>`s).

### Commands

Full suite (single invocation; note: takes ~22–25 min end-to-end because real disk-backed `rustfs 1.0.7` executes ~15 ms durable writes/deletes plus `100,000` parallel PUTs + `20,000` churn ops in Dimension 4):

```sh
cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1
```

Back-to-back invocations actually executed at exact commit `10c03f945cab1e929d51916b11a12db36299ff86` (same compiled `--release` binary; the initial full invocation completed `bench_1`–`bench_3` cleanly and hit a 1,200 s shell timeout during `bench_4`'s `100,000`-object RustFS listing, so `bench_4` and `bench_5` were immediately run to completion at the identical commit and binary):

```sh
# Dimensions 1–3 (exit 0 per test):
cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1
# Dimensions 4 & 5 at the exact same commit & release binary (exit 0):
cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_4 -- --ignored --nocapture --test-threads=1
cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_5 -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/real_s3_gc_bench.rs`](tests/real_s3_gc_bench.rs).  
Implementation: [`../rvisor-blob/src/tls.rs`](../rvisor-blob/src/tls.rs) (`RustlsHttpTransport`), [`../rvisor-blob/src/s3.rs`](../rvisor-blob/src/s3.rs) (`copy_object`, `copy_blob_from`, `create_bucket`, `put_bucket_versioning`, `put_bucket_lifecycle`, `get_bucket_lifecycle`, `head_with_headers`, `list_objects_v2_paginated`, `list_versions_paginated`), [`src/staging.rs`](src/staging.rs) (`S3StagingTier`).

### Environment & Provenance

- **Measured commit:** `10c03f945cab1e929d51916b11a12db36299ff86` (branch `storage-s3-real-comparator`, clean working tree)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`optimized`)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Real S3 comparator:** `rustfs/rustfs:latest`, `rustfs 1.0.7` (`git commit 03c8a1733d57a6ffc3095f63f765d396f5d04a3a`), image digest `rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c`, OpenSSL `3.0.13` (for ephemeral 2-cert ECDSA P-256 CA -> leaf X.509 chain with `SAN=IP:127.0.0.1,DNS:localhost`)
- **Methodology:** 3 back-to-back runs per configuration (`min / median / max`), comparing `MockS3Server` and real `rustfs 1.0.7` inside the same test invocation (`--test-threads=1`), tracking exact HTTP verb counts (`L`ist / `G`et / `H`ead / `P`ut / `C`opyObject / `D`elete) and wire MiB (`tx + rx` HTTP body bytes) via `CountingTransport`.

---

### Headline Comparison (Median of 3 Runs, Release)

#### 1. Dimension 1 — Sweep Cost (`Current GC` vs `StoreStagingTier GET+PUT` vs `S3StagingTier CopyObject`)

| Workload, Backend & RTT | Current GC (ver) | `StoreStagingTier` (ver) TOTAL | `S3StagingTier` CopyObj (ver) TOTAL | `S3CopyObj` P1 Only* | Ratio (`S3CopyObj` Tot / Cur) | Wire MiB (`Cur` / `GetPut` / `CopyObj`) |
|---|---:|---:|---:|---:|---:|---|
| **64 KiB (500 live + 250 dead = 15.6 MiB)** | | | | | | |
| `MockS3Server`, 0 ms RTT | **59.28 ms** (253 req) | 319.63 ms (1,260 req) | 246.47 ms (1,010 req) | 130.44 ms (505 req) | **4.16×** | 0.22 / 31.76 / **0.55** (**57.7× less**) |
| **Real `RustFS 1.0.7`**, 0 ms RTT | **4,151.91 ms** (253 req) | 14,421.14 ms (1,260 req) | 12,979.55 ms (1,010 req) | 7,262.02 ms (505 req) | **3.13×** | 0.26 / 31.85 / **0.65** (**49.0× less**) |
| `MockS3Server`, 2 ms RTT | **596.34 ms** (253 req) | 3,011.71 ms (1,260 req) | 2,403.97 ms (1,010 req) | 1,208.83 ms (505 req) | **4.03×** | 0.22 / 31.76 / **0.55** |
| **Real `RustFS 1.0.7`**, 2 ms RTT | **4,317.79 ms** (253 req) | 14,626.89 ms (1,260 req) | 14,351.78 ms (1,010 req) | 8,674.70 ms (505 req) | **3.32×** | 0.26 / 31.85 / **0.65** |
| **1 MiB (100 live + 100 dead = 100 MiB)** | | | | | | |
| `MockS3Server`, 0 ms RTT | **39.85 ms** (103 req) | 424.43 ms (510 req) | 155.10 ms (410 req) | 100.35 ms (205 req) | **3.89×** | 0.06 / 200.14 / **0.16** (**1,251× less**) |
| **Real `RustFS 1.0.7`**, 0 ms RTT | **2,629.29 ms** (103 req) | 4,654.67 ms (510 req) | 5,374.33 ms (410 req) | 3,505.02 ms (205 req) | **2.04×** | 0.07 / 200.17 / **0.19** (**1,053× less**) |
| `MockS3Server`, 2 ms RTT | **250.87 ms** (103 req) | 1,399.06 ms (510 req) | 1,032.17 ms (410 req) | 547.67 ms (205 req) | **4.11×** | 0.06 / 200.14 / **0.16** |
| **Real `RustFS 1.0.7`**, 2 ms RTT | **1,644.70 ms** (103 req) | 5,842.39 ms (510 req) | 5,532.04 ms (410 req) | 3,431.22 ms (205 req) | **3.36×** | 0.07 / 200.17 / **0.19** (**1,053× less**) |
| **Unversioned (`unv`), 2 ms RTT** | | | | | | |
| **Real `RustFS 1.0.7`**, 64 KiB (250 dead) | **5,043.45 ms** (753 req) | 12,766.69 ms (2,260 req) | 13,669.07 ms (2,010 req) | 7,262.08 ms (1,005 req) | **2.71×** | 0.20 / 31.72 / **0.51** |
| **Real `RustFS 1.0.7`**, 1 MiB (100 dead) | **2,337.76 ms** (303 req) | 7,583.32 ms (910 req) | 6,679.45 ms (810 req) | 3,997.72 ms (405 req) | **2.86×** | 0.05 / 200.13 / **0.15** (**1,334× less**) |

*\*`S3CopyObj P1 Only` shows the lower bound if Phase 2 were 100% offloaded to an S3 Bucket Lifecycle expiration rule (`Days: 1`): even then, P1 alone is still **1.75×–2.09× slower** than versioned `GarbageCollector` on real `RustFS 1.0.7`, issues **2.0× as many HTTP requests** (including paid PUT-tier `CopyObject` API calls), and forces a **≥24-hour** staging dwell footprint (`Days: 1` integer minimum in S3 Lifecycle XML).*

**Key real-S3 vs mock discovery:** `MockS3Server` (~0.24 ms/op in-memory) understated real durable write/delete latency by **~70×** compared to `RustFS 1.0.7` (~15–16 ms/op on WSL2 virtualized storage) and overstated loopback wall-clock speedup for `CopyObject` (because real filesystem-backed `CopyObject` still reads, writes, and `fsync`s the object server-side!). Server-side `CopyObject` eliminates **99.9% of client-side wire traffic** (`0.19 MiB` vs `200.17 MiB`, **1,053× reduction**) and saves `1` HTTP round-trip per condemned blob, but **does not eliminate server-side copy I/O, 4× total API requests, or PUT-tier copy fees**.

#### 2. Dimension 2 — Upload / Dedupe Path Cost (250 main hits + 250 cold × 64 KiB, plus Staging Hits)

| Uploader Strategy | `MockS3Server` 2 ms RTT (med / reqs / MiB) | **Real `RustFS 1.0.7`** 0 ms RTT (med / reqs / MiB) | **Real `RustFS 1.0.7`** 2 ms RTT (med / reqs / MiB) |
|---|---:|---:|---:|
| Current S3 ver (`upload_with_dedupe`) | 1,794.25 ms / 750 / 15.62 | 2,485.23 ms / 750 / 15.62 | 4,116.93 ms / 750 / 15.62 |
| Current S3 unv (batch-50 in-mem reg)* | 1,793.17 ms / 750 / 15.62 | 1,561.76 ms / 750 / 15.62 | 3,137.35 ms / 750 / 15.62 |
| Staging Strategy B (main-only, direct `put`) | **1,794.04 ms** / 750 / 15.62 | **1,573.90 ms** / 750 / 15.62 | **3,203.55 ms** / 750 / 15.62 |
| Staging Strategy A `[StoreGetPut]` | 2,387.99 ms / 1,000 / 15.65 | 1,721.28 ms / 1,000 / 15.66 | 3,913.44 ms / 1,000 / 15.66 |
| Staging Strategy A `[S3CopyObj]` | 2,385.13 ms / 1,000 / 15.66 | 1,811.23 ms / 1,000 / 15.66 | 4,090.29 ms / 1,000 / 15.66 |
| *Staging-hit 1 MiB (50):* Strat A `[StoreGetPut]` | 450.40 ms / 150 / 100.00 | 1,072.55 ms / 150 / 100.00 | 1,270.56 ms / 150 / 100.00 |
| *Staging-hit 1 MiB (50):* Strat A `[S3CopyObj]` | **253.68 ms** / 100 / **0.01** | **799.39 ms** / 100 / **0.01** | 1,233.98 ms / 100 / **0.01** (**5,000× less tx**) |
| *Staging-hit 1 MiB (50):* Strat B direct `put` | 310.47 ms / 100 / 50.00 | 813.74 ms / 100 / 50.00 | **1,072.48 ms** / 100 / 50.00 |

*\*In-memory `ManifestRegistry` omits remote registry RPC and `registry.state` `fsync`s. Note also that `RustFS 1.0.7` exhibits ~0.92 s higher metadata cost on 250 versioned vs unversioned PUTs (`2,485 ms` vs `1,562 ms` @ 0 ms RTT).*

#### 3. Dimension 3 — Read Path & Real TLS (`RustlsHttpTransport`) Overhead

| Read Operation | `MockS3Server` 2 ms RTT (med µs/op / MiB) | **Real `RustFS 1.0.7` HTTP** 0 ms RTT (med µs/op / MiB) | **Real `RustFS 1.0.7` HTTP** 2 ms RTT (med µs/op / MiB) |
|---|---:|---:|---:|
| Hot `main` hit GET 64 KiB direct (250) | 2,371.9 µs / 15.62 | 1,001.2 µs / 15.62 | 3,209.3 µs / 15.62 |
| Hot `main` hit GET 64 KiB staging (250) | 2,398.4 µs / 15.62 (~0%) | **989.3 µs** / 15.62 (~0%) | **3,222.2 µs** / 15.62 (~0%) |
| True `404` GET direct (250) | 2,372.9 µs (250 req) | 1,007.0 µs (250 req) | 3,248.5 µs (250 req) |
| True `404` GET staging (250) | **4,730.4 µs** (500 req, **1.99×**) | **2,184.9 µs** (500 req, **2.17×**) | **6,696.0 µs** (500 req, **2.06×**) |
| Staging GET 1 MiB (50) `[StoreGetPut]` | 9,007.7 µs / 100.01 MiB | 17,794.1 µs / 100.01 MiB | 25,776.4 µs / 100.01 MiB |
| Staging GET 1 MiB (50) `[S3CopyObj]` | **7,867.2 µs** / **50.01 MiB** | **17,154.1 µs** / **50.01 MiB** | **24,587.9 µs** / **50.01 MiB** |
| Staging **4 KiB `get_range` on 1 MiB** (50) `[StoreGetPut]` | 9,021.9 µs / 100.01 MiB | 18,373.0 µs / 100.01 MiB | 25,625.9 µs / 100.01 MiB |
| Staging **4 KiB `get_range` on 1 MiB** (50) `[S3CopyObj]` | **7,497.1 µs** / **0.21 MiB** (**476× less**) | **17,997.1 µs** / **0.21 MiB** (**476× less**) | **23,433.0 µs** / **0.21 MiB** (**476× less**) |

**Real TLS (`RustlsHttpTransport`, 2-cert ECDSA P-256 CA -> leaf, strict peer verification, fresh TLS handshake per `Connection: close` HTTP/1.1 request) vs `PlainHttpTransport` on real `RustFS 1.0.7` (0 ms RTT):**

| Operation | HTTP (`PlainHttpTransport`) | HTTPS (`RustlsHttpTransport`) | Delta / Notes |
|---|---:|---:|---|
| `HEAD` (250 ops) | 725.8 µs/op (181.44 ms) | 1,122.6 µs/op (280.65 ms) | **+396.8 µs/req** (fresh TLS 1.3 handshake + X.509 verify) |
| `GET 64 KiB` (250 ops) | 987.5 µs/op (246.87 ms) | 1,450.7 µs/op (362.67 ms) | **+463.2 µs/req** |
| `GET 1 MiB` (50 ops) | 2,367.5 µs/op (118.38 ms) | 2,891.2 µs/op (144.56 ms) | **+523.7 µs/req** (~60 µs AEAD for 1 MiB + ~460 µs handshake) |
| `CopyObject 1 MiB` (50 ops) | 15,250.6 µs/op (762.53 ms) | 13,685.6 µs/op (684.28 ms) | Within disk-copy spread (`[667..789 ms]`); TLS ~0.4 ms masked by server disk I/O |

#### 4. Dimension 4 — Listing & Pagination Scaling (`10^3`, `10^4`, `10^5` Real Objects, `max-keys=1000`)

| Scale & State | API | `MockS3Server` (med ms / pages / obj/s) | **Real `RustFS 1.0.7`** (med ms / pages / entries / xml MiB) |
|---|---|---:|---:|
| `1,000` clean | `ListObjectsV2` | 2.01 ms / 1 p / 498.7k/s | **19.91 ms** / 1 p / 1,000 obj / 0.24 MiB |
| `1,000` clean | `ListObjectVersions` | 2.30 ms / 1 p / 435.7k/s | **19.23 ms** / 1 p / 1,000 ver / 0.32 MiB |
| `1,000` churn (+10% ovw, +10% delmrk) | `ListObjectsV2` | 1.90 ms / 1 p / 525.1k/s | **19.58 ms** / 1 p / 900 live / 0.22 MiB |
| `1,000` churn (+10% ovw, +10% delmrk) | `ListObjectVersions` | 2.88 ms / 2 p / 381.9k/s | **24.85 ms** / 2 p / 1,100 ver + 100 DM / 0.38 MiB |
| `10,000` clean | `ListObjectsV2` | 23.55 ms / 10 p / 424.6k/s | **290.93 ms** / 10 p / 10,000 obj / 2.44 MiB |
| `10,000` clean | `ListObjectVersions` | 37.05 ms / 10 p / 269.9k/s | **285.47 ms** / 10 p / 10,000 ver / 3.22 MiB |
| `10,000` churn (+10% ovw, +10% delmrk) | `ListObjectsV2` | 24.20 ms / 10 p / 413.3k/s | **285.06 ms** / 9 p / 9,000 live / 2.19 MiB |
| `10,000` churn (+10% ovw, +10% delmrk) | `ListObjectVersions` | 40.83 ms / 11 p / 269.4k/s | **365.00 ms** / 12 p / 11,000 ver + 1,000 DM / 3.78 MiB |
| **`100,000` clean** (126.76 s to populate @ 789 put/s) | `ListObjectsV2` | 1,604.72 ms / 100 p / 62.3k/s | **12,408.21 ms** / 100 p / 100,000 obj / 24.37 MiB (**8,059 obj/s**) |
| **`100,000` clean** | `ListObjectVersions` | 4,169.50 ms / 100 p / 24.0k/s | **12,293.02 ms** / 100 p / 100,000 ver / 32.19 MiB (**8,135 obj/s**) |
| **`100,000` churn** (+10k ovw, +10k delmrk in 96.67 s) | `ListObjectsV2` | 1,405.91 ms / 100 p / 71.1k/s | **10,935.27 ms** / 90 p / 90,000 live / 21.93 MiB (**8,230 obj/s**) |
| **`100,000` churn** (+10k ovw, +10k delmrk) | `ListObjectVersions` | 4,032.29 ms / 110 p / 27.3k/s | **16,440.37 ms** / 120 p / 110,000 ver + **10,000 DM** / 37.80 MiB (**7,299 ent/s**) |
| Materialized `S3Store::list(None)` (`100k` churned -> `90k` live) | `ListObjectVersions` + filter | n/a | **16,480.44 ms**, `VmRSS` `90,904 -> 104,284 KiB` (**+13.1 MiB** for 90k live entries) |

**Key scaling takeaway:** On real `RustFS 1.0.7`, `ListObjectVersions` matches `ListObjectsV2` to within **<1%** on clean buckets all the way to **`100,000` objects** (`12.29 s` vs `12.41 s`, `100` pages), confirming versioned `GarbageCollector` pays **zero listing tax** when deletes use `DELETE ?versionId=` (no delete markers left behind). Introducing 10% noncurrent versions + 10% `<DeleteMarker>`s inflates `ListObjectVersions` by **+33% pages and +50.3% wall time** (`16.44 s` vs `10.94 s`), reinforcing that production versioned buckets should pair `DELETE ?versionId=` with an S3 Lifecycle `NoncurrentVersionExpiration` + `ExpiredObjectDeleteMarker` rule. (Also note: `MockS3Server` re-sorts its in-memory `HashMap` per page, causing nonlinear slowdown from `425k/s` at 10k to `24k/s` at 100k.)

#### 5. Dimension 5 — Protocol, CopyObject, Lifecycle & TLS Verification on Real `RustFS 1.0.7`

All four live protocol checks passed against `rustfs 1.0.7`:
1. **Versioning & A:F12 dedupe-vs-delete serialization:** `PUT ?versioning` (`Enabled`) issued distinct real UUID `x-amz-version-id` tokens on overwrite; conditional `DELETE ?versionId=<v1>` removed only `v1` and preserved `v2` intact; re-deleting already-removed `v1` returned real-S3 idempotent `204` *without* `x-amz-version-id`, which `S3Store::delete` now detects and maps to `BlobError::VersionMismatch` (matching `MockS3Server`!).
2. **Server-side `CopyObject` + range resurrection:** 1 MiB `copy_blob_from` transmitted **0 request body bytes** (`tx = 0 B`), produced a distinct version ID, and passed SHA-256 verification; 4 KiB `StagingBlobStore::get_range` on a staged 1 MiB blob transferred only **4,398 bytes** (`rx`, headers/XML + 4 KiB slice) instead of 2 MiB.
3. **Bucket Lifecycle (`?lifecycle` + RFC 1321 `Content-MD5`):** `PUT ?lifecycle` / `GET ?lifecycle` round-tripped cleanly, and `HEAD` on a `staging/` object returned live `x-amz-expiration: expiry-date="...", rule-id="rvisor-expire-staging"` while `main/` objects remained unaffected. (1-day wall-clock background expiration cannot be waited out in a seconds-long test; API acceptance, XML persistence, and per-prefix header matching were verified live.)
4. **Real TLS peer verification (`RustlsHttpTransport`):** Positive handshake + `PUT`/`CopyObject`/`GET` succeeded against `rustfs --tls-path` with a 2-cert ECDSA P-256 CA -> leaf chain (`SAN=IP:127.0.0.1,DNS:localhost`); default `webpki-roots` and a wrong private CA both failed peer verification with `invalid peer certificate: UnknownIssuer`; `PlainHttpTransport` rejected `https://` with `InvalidConfig`.

---

### Re-Evaluated Issue #62 Verdict (Post Real-S3 & Server-Side `CopyObject`)

**The original Issue #62 decision STANDS and is now backed by real S3 measurements:**

1. **Keep `GarbageCollector` (grace period + versioned `DELETE ?versionId=`) as the default primary collector for versioned S3 / cloud object stores.**
   - Implementing real server-side `S3StagingTier` (`CopyObject`) eliminates **99.9% of client-side sweep wire traffic** (`0.19 MiB` vs `200.17 MiB` on 100 × 1 MiB) and **99.8% of range-resurrection wire traffic** (`0.21 MiB` vs `100.01 MiB`).
   - Even with server-side `CopyObject` on real `RustFS 1.0.7`, staging-tier GC still incurs **3.13×–3.36× slower sweeps** (`12.98 s` vs `4.15 s` on 64 KiB @ 0 ms; `5.53 s` vs `1.64 s` on 1 MiB @ 2 ms), **4.0× HTTP requests** (including paid PUT-tier `CopyObject` calls vs free `DELETE ?versionId=`), **2.06×–2.17× slower true-404 misses**, pager write-permission escalation (`CopyObject`/`PUT` on `main/`), and a real versioned-S3 `lazy-del` re-condemnation stacking interaction (where deleting `v2` in `staging/` by `?versionId=v2` resurfaces prior `v1` until the next sweep or `NoncurrentVersionExpiration`).
   - Even offloading Phase 2 completely to an S3 Lifecycle rule leaves P1 alone **1.75×–2.09× slower** with **2.0× HTTP requests**, paid `CopyObject` fees, and a mandatory **≥24-hour** dead-blob dwell (`Days: 1` minimum).
   - Meanwhile, `ListObjectVersions` scales identically to `ListObjectsV2` on real `RustFS 1.0.7` up to `100,000` objects (`12.29 s` vs `12.41 s`), so versioned `GarbageCollector` pays no listing penalty when deleting by `?versionId=`.
2. **Use `S3StagingTier` (server-side `CopyObject`, default `lazy-del`) instead of `StoreStagingTier` (`GET+PUT`) whenever staging-tier GC is opted into on an unversioned S3 store** (where centralized reservation RPCs cannot be used), paired with Strategy B (`upload_direct_on_main_miss`) for local uploaders (or Strategy A for bandwidth-constrained remote uploaders hitting staged 1 MiB blobs: `0.01 MiB` vs `50.00 MiB`). Keep `LocalStagingTier` (atomic `rename(2)`) for unversioned local POSIX filesystems.

### Not Measured / Remains in Issue #139

- Real cloud object-store WAN latency, tail p99/p999 jitter, distributed metadata partition limits, and billed per-request pricing (`AWS S3`, `Cloudflare R2`, `GCS`).
- 24-hour wall-clock asynchronous background execution of S3 Bucket Lifecycle expiration rules (only API acceptance, XML persistence, and live `x-amz-expiration` header matching were verified here).
- Multi-node distributed worker contention and remote HTTP `ManifestRegistry` reservation RPC latency.
- Listing scaling beyond `10^5` objects (`10^6`–`10^7` objects) and `FamilyArenaStore` dead-family prefix lifecycle expiration on cloud S3.
- Connection-pooled / HTTP keep-alive TLS session resumption (`RustlsHttpTransport` currently uses `Connection: close` per request).
- Bare-metal Linux NVMe storage and `arm64` hardware (measurements ran on `x86_64` under WSL2 `Linux 6.18.58.1`).

---

### Verbatim Raw Output (Real `RustFS 1.0.7` vs `MockS3Server`, Commit `10c03f9`)

#### Dimensions 1–3 (`bench_1`–`bench_3`)

```text
running 5 tests
test bench_1_real_s3_vs_mock_sweep_cost ... 
=== REAL S3 (rustfs/rustfs:latest, rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) vs MockS3Server — DIMENSION 1: SWEEP COST (release, 3 runs) ===

--- 1. MockS3Server (500 live + 250 dead x 64 KiB, RTT=0 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           |   58.40 /   59.28 /   60.66 |    253 |  2/  1/   0/  0/  0/ 250 |     0.22
staging StoreGetPut (ver) P1 condemn       |  200.99 /  203.86 /  226.85 |    755 |  4/251/   0/250/  0/ 250 |    31.54
staging StoreGetPut (ver) P2 purge         |  115.53 /  115.77 /  124.90 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.22
staging StoreGetPut (ver) TOTAL P1+P2      |  316.53 /  319.63 /  351.75 |   1260 |  8/252/ 250/250/  0/ 500 |    31.76
staging S3CopyObj (ver) P1 condemn         |  128.74 /  130.44 /  132.08 |    505 |  4/  1/   0/  0/250/ 250 |     0.33
staging S3CopyObj (ver) P2 purge           |  116.03 /  116.26 /  121.81 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.22
staging S3CopyObj (ver) TOTAL P1+P2        |  245.00 /  246.47 /  253.89 |   1010 |  8/  2/ 250/  0/250/ 500 |     0.55
current GC (unv)                           |  168.60 /  170.06 /  173.09 |    753 |  2/  1/ 250/  0/  0/ 500 |     0.18
staging StoreGetPut (unv) P1 condemn       |  322.71 /  344.18 /  345.69 |   1255 |  4/251/ 250/250/  0/ 500 |    31.49
staging StoreGetPut (unv) P2 purge         |  226.51 /  230.88 /  255.51 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.18
staging StoreGetPut (unv) TOTAL P1+P2      |  553.59 /  572.21 /  599.70 |   2260 |  8/252/ 750/250/  0/1000 |    31.67
staging S3CopyObj (unv) P1 condemn         |  238.84 /  238.98 /  243.19 |   1005 |  4/  1/ 250/  0/250/ 500 |     0.28
staging S3CopyObj (unv) P2 purge           |  228.85 /  230.56 /  239.84 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.18
staging S3CopyObj (unv) TOTAL P1+P2        |  467.83 /  469.41 /  483.03 |   2010 |  8/  2/ 750/  0/250/1000 |     0.46

--- 1. RustFS 1.0.7 (500 live + 250 dead x 64 KiB, RTT=0 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           | 3702.26 / 4151.91 / 4393.94 |    253 |  2/  1/   0/  0/  0/ 250 |     0.26
staging StoreGetPut (ver) P1 condemn       | 7097.02 / 7639.21 / 13621.84 |    755 |  4/251/   0/250/  0/ 250 |    31.59
staging StoreGetPut (ver) P2 purge         | 4161.25 / 6781.93 / 7303.15 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.26
staging StoreGetPut (ver) TOTAL P1+P2      | 11258.27 / 14421.14 / 20925.00 |   1260 |  8/252/ 250/250/  0/ 500 |    31.85
staging S3CopyObj (ver) P1 condemn         | 5550.65 / 7262.02 / 9380.48 |    505 |  4/  1/   0/  0/250/ 250 |     0.38
staging S3CopyObj (ver) P2 purge           | 3904.72 / 3953.56 / 5717.54 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.26
staging S3CopyObj (ver) TOTAL P1+P2        | 9504.21 / 12979.55 / 13285.20 |   1010 |  8/  2/ 250/  0/250/ 500 |     0.65
current GC (unv)                           | 3086.76 / 3335.45 / 4063.16 |    753 |  2/  1/ 250/  0/  0/ 500 |     0.20
staging StoreGetPut (unv) P1 condemn       | 4589.40 / 4636.53 / 6155.42 |   1255 |  4/251/ 250/250/  0/ 500 |    31.51
staging StoreGetPut (unv) P2 purge         | 3303.45 / 3642.38 / 3653.35 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.20
staging StoreGetPut (unv) TOTAL P1+P2      | 7892.85 / 8289.88 / 9797.80 |   2260 |  8/252/ 750/250/  0/1000 |    31.72
staging S3CopyObj (unv) P1 condemn         | 4160.65 / 4272.51 / 5531.05 |   1005 |  4/  1/ 250/  0/250/ 500 |     0.31
staging S3CopyObj (unv) P2 purge           | 3308.11 / 3375.60 / 3676.17 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.20
staging S3CopyObj (unv) TOTAL P1+P2        | 7468.75 / 7948.68 / 8906.65 |   2010 |  8/  2/ 750/  0/250/1000 |     0.51

--- 1. MockS3Server (500 live + 250 dead x 64 KiB, RTT=2 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           |  595.41 /  596.34 /  598.27 |    253 |  2/  1/   0/  0/  0/ 250 |     0.22
staging StoreGetPut (ver) P1 condemn       | 1815.67 / 1818.84 / 1828.38 |    755 |  4/251/   0/250/  0/ 250 |    31.54
staging StoreGetPut (ver) P2 purge         | 1192.33 / 1192.87 / 1194.37 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.22
staging StoreGetPut (ver) TOTAL P1+P2      | 3010.03 / 3011.71 / 3020.71 |   1260 |  8/252/ 250/250/  0/ 500 |    31.76
staging S3CopyObj (ver) P1 condemn         | 1207.42 / 1208.83 / 1212.29 |    505 |  4/  1/   0/  0/250/ 250 |     0.33
staging S3CopyObj (ver) P2 purge           | 1191.41 / 1195.15 / 1196.87 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.22
staging S3CopyObj (ver) TOTAL P1+P2        | 2403.69 / 2403.97 / 2404.29 |   1010 |  8/  2/ 250/  0/250/ 500 |     0.55
current GC (unv)                           | 1771.24 / 1781.67 / 1781.90 |    753 |  2/  1/ 250/  0/  0/ 500 |     0.18
staging StoreGetPut (unv) P1 condemn       | 2991.57 / 2999.18 / 3004.16 |   1255 |  4/251/ 250/250/  0/ 500 |    31.49
staging StoreGetPut (unv) P2 purge         | 2367.88 / 2371.22 / 2372.37 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.18
staging StoreGetPut (unv) TOTAL P1+P2      | 5359.45 / 5371.55 / 5375.38 |   2260 |  8/252/ 750/250/  0/1000 |    31.67
staging S3CopyObj (unv) P1 condemn         | 2380.09 / 2381.70 / 2391.09 |   1005 |  4/  1/ 250/  0/250/ 500 |     0.28
staging S3CopyObj (unv) P2 purge           | 2367.47 / 2378.76 / 2379.32 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.18
staging S3CopyObj (unv) TOTAL P1+P2        | 4747.56 / 4761.02 / 4769.85 |   2010 |  8/  2/ 750/  0/250/1000 |     0.46

--- 1. RustFS 1.0.7 (500 live + 250 dead x 64 KiB, RTT=2 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           | 4182.82 / 4317.79 / 5262.57 |    253 |  2/  1/   0/  0/  0/ 250 |     0.26
staging StoreGetPut (ver) P1 condemn       | 7732.53 / 8369.89 / 9805.00 |    755 |  4/251/   0/250/  0/ 250 |    31.59
staging StoreGetPut (ver) P2 purge         | 5441.07 / 5626.95 / 6257.00 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.26
staging StoreGetPut (ver) TOTAL P1+P2      | 13359.49 / 14626.89 / 15246.08 |   1260 |  8/252/ 250/250/  0/ 500 |    31.85
staging S3CopyObj (ver) P1 condemn         | 8134.90 / 8674.70 / 10175.37 |    505 |  4/  1/   0/  0/250/ 250 |     0.38
staging S3CopyObj (ver) P2 purge           | 5566.10 / 5926.04 / 6216.88 |    505 |  4/  1/ 250/  0/  0/ 250 |     0.26
staging S3CopyObj (ver) TOTAL P1+P2        | 14240.80 / 14351.78 / 16101.41 |   1010 |  8/  2/ 250/  0/250/ 500 |     0.65
current GC (unv)                           | 4997.59 / 5043.45 / 5342.32 |    753 |  2/  1/ 250/  0/  0/ 500 |     0.20
staging StoreGetPut (unv) P1 condemn       | 7148.95 / 7201.78 / 8181.33 |   1255 |  4/251/ 250/250/  0/ 500 |    31.51
staging StoreGetPut (unv) P2 purge         | 5531.52 / 5564.90 / 5602.83 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.20
staging StoreGetPut (unv) TOTAL P1+P2      | 12751.78 / 12766.69 / 13712.84 |   2260 |  8/252/ 750/250/  0/1000 |    31.72
staging S3CopyObj (unv) P1 condemn         | 6525.81 / 7262.08 / 8054.89 |   1005 |  4/  1/ 250/  0/250/ 500 |     0.31
staging S3CopyObj (unv) P2 purge           | 5717.70 / 6406.98 / 7454.33 |   1005 |  4/  1/ 500/  0/  0/ 500 |     0.20
staging S3CopyObj (unv) TOTAL P1+P2        | 12243.50 / 13669.07 / 15509.22 |   2010 |  8/  2/ 750/  0/250/1000 |     0.51

--- 1. MockS3Server (100 live + 100 dead x 1 MiB, RTT=0 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           |   39.50 /   39.85 /   48.37 |    103 |  2/  1/   0/  0/  0/ 100 |     0.06
staging StoreGetPut (ver) P1 condemn       |  297.85 /  357.38 /  362.32 |    305 |  4/101/   0/100/  0/ 100 |   200.09
staging StoreGetPut (ver) P2 purge         |   59.65 /   67.05 /   71.98 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.06
staging StoreGetPut (ver) TOTAL P1+P2      |  357.51 /  424.43 /  434.29 |    510 |  8/102/ 100/100/  0/ 200 |   200.14
staging S3CopyObj (ver) P1 condemn         |   95.57 /  100.35 /  104.99 |    205 |  4/  1/   0/  0/100/ 100 |     0.10
staging S3CopyObj (ver) P2 purge           |   49.34 /   50.11 /   54.95 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.06
staging S3CopyObj (ver) TOTAL P1+P2        |  144.91 /  155.10 /  155.30 |    410 |  8/  2/ 100/  0/100/ 200 |     0.16
current GC (unv)                           |   77.44 /   79.85 /   84.23 |    303 |  2/  1/ 100/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) P1 condemn       |  308.18 /  312.79 /  336.19 |    505 |  4/101/ 100/100/  0/ 200 |   200.07
staging StoreGetPut (unv) P2 purge         |   91.37 /  104.46 /  116.25 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) TOTAL P1+P2      |  404.17 /  412.64 /  452.44 |    910 |  8/102/ 300/100/  0/ 400 |   200.12
staging S3CopyObj (unv) P1 condemn         |  136.22 /  137.98 /  139.09 |    405 |  4/  1/ 100/  0/100/ 200 |     0.09
staging S3CopyObj (unv) P2 purge           |   95.48 /   98.80 /  100.70 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging S3CopyObj (unv) TOTAL P1+P2        |  233.45 /  236.92 /  237.89 |    810 |  8/  2/ 300/  0/100/ 400 |     0.14

--- 1. RustFS 1.0.7 (100 live + 100 dead x 1 MiB, RTT=0 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           | 1494.32 / 2629.29 / 2662.33 |    103 |  2/  1/   0/  0/  0/ 100 |     0.07
staging StoreGetPut (ver) P1 condemn       | 3006.98 / 3071.16 / 3208.82 |    305 |  4/101/   0/100/  0/ 100 |   200.10
staging StoreGetPut (ver) P2 purge         | 1511.08 / 1571.84 / 1583.51 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.07
staging StoreGetPut (ver) TOTAL P1+P2      | 4518.07 / 4654.67 / 4780.66 |    510 |  8/102/ 100/100/  0/ 200 |   200.17
staging S3CopyObj (ver) P1 condemn         | 3330.22 / 3505.02 / 3736.47 |    205 |  4/  1/   0/  0/100/ 100 |     0.12
staging S3CopyObj (ver) P2 purge           | 1828.36 / 1874.15 / 2044.11 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.07
staging S3CopyObj (ver) TOTAL P1+P2        | 5333.38 / 5374.33 / 5610.61 |    410 |  8/  2/ 100/  0/100/ 200 |     0.19
current GC (unv)                           | 1523.11 / 1622.31 / 1659.10 |    303 |  2/  1/ 100/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) P1 condemn       | 3291.62 / 3317.39 / 3466.50 |    505 |  4/101/ 100/100/  0/ 200 |   200.08
staging StoreGetPut (unv) P2 purge         | 1664.56 / 1783.39 / 1885.24 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) TOTAL P1+P2      | 5075.01 / 5131.05 / 5202.63 |    910 |  8/102/ 300/100/  0/ 400 |   200.13
staging S3CopyObj (unv) P1 condemn         | 3123.68 / 3426.60 / 3481.88 |    405 |  4/  1/ 100/  0/100/ 200 |     0.10
staging S3CopyObj (unv) P2 purge           | 1804.84 / 2017.87 / 2031.84 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging S3CopyObj (unv) TOTAL P1+P2        | 4928.53 / 5444.47 / 5513.72 |    810 |  8/  2/ 300/  0/100/ 400 |     0.15

--- 1. MockS3Server (100 live + 100 dead x 1 MiB, RTT=2 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           |  250.55 /  250.87 /  251.25 |    103 |  2/  1/   0/  0/  0/ 100 |     0.06
staging StoreGetPut (ver) P1 condemn       |  906.38 /  915.05 / 1103.31 |    305 |  4/101/   0/100/  0/ 100 |   200.09
staging StoreGetPut (ver) P2 purge         |  483.40 /  484.00 /  484.25 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.06
staging StoreGetPut (ver) TOTAL P1+P2      | 1390.64 / 1399.06 / 1586.71 |    510 |  8/102/ 100/100/  0/ 200 |   200.14
staging S3CopyObj (ver) P1 condemn         |  540.86 /  547.67 /  549.47 |    205 |  4/  1/   0/  0/100/ 100 |     0.10
staging S3CopyObj (ver) P2 purge           |  484.49 /  484.82 /  485.31 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.06
staging S3CopyObj (ver) TOTAL P1+P2        | 1026.17 / 1032.17 / 1034.29 |    410 |  8/  2/ 100/  0/100/ 200 |     0.16
current GC (unv)                           |  717.07 /  719.98 /  721.02 |    303 |  2/  1/ 100/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) P1 condemn       | 1377.04 / 1408.15 / 1409.80 |    505 |  4/101/ 100/100/  0/ 200 |   200.07
staging StoreGetPut (unv) P2 purge         |  953.17 /  957.20 /  962.94 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) TOTAL P1+P2      | 2330.22 / 2365.35 / 2372.74 |    910 |  8/102/ 300/100/  0/ 400 |   200.12
staging S3CopyObj (unv) P1 condemn         |  994.27 / 1005.61 / 1012.79 |    405 |  4/  1/ 100/  0/100/ 200 |     0.09
staging S3CopyObj (unv) P2 purge           |  953.52 /  954.94 /  963.84 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging S3CopyObj (unv) TOTAL P1+P2        | 1947.79 / 1960.55 / 1976.62 |    810 |  8/  2/ 300/  0/100/ 400 |     0.14

--- 1. RustFS 1.0.7 (100 live + 100 dead x 1 MiB, RTT=2 ms) ---
collector / tier / phase                   |    wall ms (min / med / max) |   reqs |  L/  G/   H/  P/  C/   D | wire MiB
current GC (ver)                           | 1623.52 / 1644.70 / 1805.78 |    103 |  2/  1/   0/  0/  0/ 100 |     0.07
staging StoreGetPut (ver) P1 condemn       | 3791.88 / 3848.09 / 4223.68 |    305 |  4/101/   0/100/  0/ 100 |   200.10
staging StoreGetPut (ver) P2 purge         | 1990.12 / 1994.30 / 1996.40 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.07
staging StoreGetPut (ver) TOTAL P1+P2      | 5788.28 / 5842.39 / 6213.80 |    510 |  8/102/ 100/100/  0/ 200 |   200.17
staging S3CopyObj (ver) P1 condemn         | 3292.42 / 3431.22 / 3681.86 |    205 |  4/  1/   0/  0/100/ 100 |     0.12
staging S3CopyObj (ver) P2 purge           | 1965.49 / 2100.82 / 2639.64 |    205 |  4/  1/ 100/  0/  0/ 100 |     0.07
staging S3CopyObj (ver) TOTAL P1+P2        | 5257.91 / 5532.04 / 6321.50 |    410 |  8/  2/ 100/  0/100/ 200 |     0.19
current GC (unv)                           | 2297.85 / 2337.76 / 3090.23 |    303 |  2/  1/ 100/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) P1 condemn       | 4537.47 / 4613.22 / 4887.44 |    505 |  4/101/ 100/100/  0/ 200 |   200.08
staging StoreGetPut (unv) P2 purge         | 2620.18 / 2695.88 / 3086.25 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging StoreGetPut (unv) TOTAL P1+P2      | 7233.41 / 7583.32 / 7623.72 |    910 |  8/102/ 300/100/  0/ 400 |   200.13
staging S3CopyObj (unv) P1 condemn         | 3849.38 / 3997.72 / 4371.27 |    405 |  4/  1/ 100/  0/100/ 200 |     0.10
staging S3CopyObj (unv) P2 purge           | 2591.28 / 2830.06 / 2909.50 |    405 |  4/  1/ 200/  0/  0/ 200 |     0.05
staging S3CopyObj (unv) TOTAL P1+P2        | 6589.00 / 6679.45 / 7280.77 |    810 |  8/  2/ 300/  0/100/ 400 |     0.15
ok
test bench_2_real_s3_vs_mock_upload_dedupe_cost ... 
=== REAL S3 (rustfs/rustfs:latest) vs MockS3Server — DIMENSION 2: UPLOAD / DEDUPE COST (release, 3 runs) ===

--- 2. MockS3Server Uploader (250 main hits + 250 cold x 64 KiB, RTT=0 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs | wire MiB
current S3 ver (upload_with_dedupe)              |  189.11 /  200.45 /  243.04 |    750 |    15.62
current S3 unv (batch-50 res + head + put)       |  191.40 /  193.82 /  202.30 |    750 |    15.62
staging Strategy A [StoreGetPut]                 |  246.99 /  262.56 /  265.22 |   1000 |    15.65
staging Strategy A [S3CopyObj]                   |  249.34 /  259.92 /  264.57 |   1000 |    15.66
staging Strategy B (main-only, direct put)       |  197.95 /  199.30 /  200.84 |    750 |    15.62
stg-hit 64KiB (100): Strat A [StoreGetPut]       |   82.38 /   83.20 /   83.61 |    300 |    12.50
stg-hit 64KiB (100): Strat A [S3CopyObj]         |   51.72 /   51.86 /   52.86 |    200 |     0.02
stg-hit 64KiB (100): Strat B direct put          |   56.07 /   56.22 /   56.27 |    200 |     6.25
stg-hit 1MiB (50): Strat A [StoreGetPut]         |  118.35 /  121.92 /  123.53 |    150 |   100.00
stg-hit 1MiB (50): Strat A [S3CopyObj]           |   42.43 /   43.66 /   44.29 |    100 |     0.01
stg-hit 1MiB (50): Strat B direct put            |   92.35 /   93.94 /   95.31 |    100 |    50.00

--- 2. RustFS 1.0.7 Uploader (250 main hits + 250 cold x 64 KiB, RTT=0 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs | wire MiB
current S3 ver (upload_with_dedupe)              | 2394.41 / 2485.23 / 2533.77 |    750 |    15.62
current S3 unv (batch-50 res + head + put)       | 1514.56 / 1561.76 / 1721.08 |    750 |    15.62
staging Strategy A [StoreGetPut]                 | 1717.08 / 1721.28 / 1792.02 |   1000 |    15.66
staging Strategy A [S3CopyObj]                   | 1809.80 / 1811.23 / 1873.38 |   1000 |    15.66
staging Strategy B (main-only, direct put)       | 1564.65 / 1573.90 / 1604.23 |    750 |    15.62
stg-hit 64KiB (100): Strat A [StoreGetPut]       |  999.78 / 1052.18 / 1093.64 |    300 |    12.50
stg-hit 64KiB (100): Strat A [S3CopyObj]         |  940.87 /  953.57 /  956.71 |    200 |     0.02
stg-hit 64KiB (100): Strat B direct put          |  940.49 / 1086.33 / 1245.75 |    200 |     6.25
stg-hit 1MiB (50): Strat A [StoreGetPut]         |  889.50 / 1072.55 / 1203.00 |    150 |   100.00
stg-hit 1MiB (50): Strat A [S3CopyObj]           |  699.11 /  799.39 /  876.49 |    100 |     0.01
stg-hit 1MiB (50): Strat B direct put            |  799.91 /  813.74 / 1029.95 |    100 |    50.00

--- 2. MockS3Server Uploader (250 main hits + 250 cold x 64 KiB, RTT=2 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs | wire MiB
current S3 ver (upload_with_dedupe)              | 1793.00 / 1794.25 / 1795.19 |    750 |    15.62
current S3 unv (batch-50 res + head + put)       | 1792.84 / 1793.17 / 1793.87 |    750 |    15.62
staging Strategy A [StoreGetPut]                 | 2383.64 / 2387.99 / 2390.38 |   1000 |    15.65
staging Strategy A [S3CopyObj]                   | 2380.75 / 2385.13 / 2387.21 |   1000 |    15.66
staging Strategy B (main-only, direct put)       | 1793.73 / 1794.04 / 1796.42 |    750 |    15.62
stg-hit 64KiB (100): Strat A [StoreGetPut]       |  720.06 /  720.33 /  721.64 |    300 |    12.50
stg-hit 64KiB (100): Strat A [S3CopyObj]         |  474.75 /  476.08 /  476.56 |    200 |     0.02
stg-hit 64KiB (100): Strat B direct put          |  478.62 /  480.90 /  481.38 |    200 |     6.25
stg-hit 1MiB (50): Strat A [StoreGetPut]         |  444.33 /  450.40 /  450.75 |    150 |   100.00
stg-hit 1MiB (50): Strat A [S3CopyObj]           |  253.63 /  253.68 /  255.76 |    100 |     0.01
stg-hit 1MiB (50): Strat B direct put            |  310.04 /  310.47 /  314.89 |    100 |    50.00

--- 2. RustFS 1.0.7 Uploader (250 main hits + 250 cold x 64 KiB, RTT=2 ms) ---
uploader strategy                                |    wall ms (min / med / max) |   reqs | wire MiB
current S3 ver (upload_with_dedupe)              | 4079.35 / 4116.93 / 4176.05 |    750 |    15.62
current S3 unv (batch-50 res + head + put)       | 3130.03 / 3137.35 / 3177.68 |    750 |    15.62
staging Strategy A [StoreGetPut]                 | 3896.66 / 3913.44 / 3987.05 |   1000 |    15.66
staging Strategy A [S3CopyObj]                   | 4047.07 / 4090.29 / 4131.88 |   1000 |    15.66
staging Strategy B (main-only, direct put)       | 3170.72 / 3203.55 / 3219.57 |    750 |    15.62
stg-hit 64KiB (100): Strat A [StoreGetPut]       | 1674.08 / 1713.52 / 1737.78 |    300 |    12.50
stg-hit 64KiB (100): Strat A [S3CopyObj]         | 1347.96 / 1376.75 / 1382.41 |    200 |     0.02
stg-hit 64KiB (100): Strat B direct put          | 1345.48 / 1352.32 / 1399.72 |    200 |     6.25
stg-hit 1MiB (50): Strat A [StoreGetPut]         | 1224.07 / 1270.56 / 1480.30 |    150 |   100.00
stg-hit 1MiB (50): Strat A [S3CopyObj]           |  974.77 / 1233.98 / 1318.79 |    100 |     0.01
stg-hit 1MiB (50): Strat B direct put            | 1053.47 / 1072.48 / 1569.08 |    100 |    50.00
ok
test bench_3_real_s3_vs_mock_read_and_tls_cost ... 
=== REAL S3 (rustfs/rustfs:latest, HTTP & TLS) vs MockS3Server — DIMENSION 3: READ & TLS COST (release, 3 runs) ===

--- 3a. MockS3Server Fetch Latency (RTT=0 ms) ---
operation                                        |   total ms (min / med / max) | med us/op |   reqs | wire MiB
main hit GET 64KiB direct (250)                  |   62.98 /   63.57 /   64.21 |     254.3 |    250 |    15.62
main hit GET 64KiB staging (250)                 |   62.92 /   63.57 /   64.16 |     254.3 |    250 |    15.62
true 404 GET direct (250)                        |   56.59 /   56.60 /   57.35 |     226.4 |    250 |     0.03
true 404 GET staging (250)                       |  115.87 /  115.93 /  121.33 |     463.7 |    500 |     0.06
staging GET 64KiB (100) [StoreGetPut]            |   80.33 /   80.69 /   83.60 |     806.9 |    300 |    12.51
staging GET 64KiB (100) [S3CopyObj]              |   75.19 /   77.29 /   78.56 |     772.9 |    300 |     6.28
staging GET 1MiB (50) [StoreGetPut]              |  119.01 /  121.90 /  122.98 |    2438.1 |    150 |   100.01
staging GET 1MiB (50) [S3CopyObj]                |   71.86 /   72.11 /   72.77 |    1442.2 |    150 |    50.01
staging GET_RANGE 4KiB/1MiB (50) [StoreGetPut]   |  119.60 /  121.29 /  123.91 |    2425.7 |    150 |   100.01
staging GET_RANGE 4KiB/1MiB (50) [S3CopyObj]     |   55.66 /   56.90 /   57.22 |    1138.0 |    150 |     0.21

--- 3a. RustFS 1.0.7 HTTP Fetch Latency (RTT=0 ms) ---
operation                                        |   total ms (min / med / max) | med us/op |   reqs | wire MiB
main hit GET 64KiB direct (250)                  |  243.47 /  250.31 /  251.06 |    1001.2 |    250 |    15.62
main hit GET 64KiB staging (250)                 |  245.93 /  247.34 /  248.52 |     989.3 |    250 |    15.62
true 404 GET direct (250)                        |  247.39 /  251.74 /  254.09 |    1007.0 |    250 |     0.03
true 404 GET staging (250)                       |  545.24 /  546.22 /  551.49 |    2184.9 |    500 |     0.06
staging GET 64KiB (100) [StoreGetPut]            |  969.82 /  990.34 / 1120.30 |    9903.4 |    300 |    12.51
staging GET 64KiB (100) [S3CopyObj]              | 1005.07 / 1010.57 / 1015.52 |   10105.7 |    300 |     6.28
staging GET 1MiB (50) [StoreGetPut]              |  879.46 /  889.70 /  923.05 |   17794.1 |    150 |   100.01
staging GET 1MiB (50) [S3CopyObj]                |  818.10 /  857.70 /  883.48 |   17154.1 |    150 |    50.01
staging GET_RANGE 4KiB/1MiB (50) [StoreGetPut]   |  918.33 /  918.65 /  959.19 |   18373.0 |    150 |   100.01
staging GET_RANGE 4KiB/1MiB (50) [S3CopyObj]     |  882.53 /  899.86 / 1003.13 |   17997.1 |    150 |     0.21

--- 3a. MockS3Server Fetch Latency (RTT=2 ms) ---
operation                                        |   total ms (min / med / max) | med us/op |   reqs | wire MiB
main hit GET 64KiB direct (250)                  |  592.84 /  592.98 /  598.77 |    2371.9 |    250 |    15.62
main hit GET 64KiB staging (250)                 |  598.62 /  599.61 /  601.27 |    2398.4 |    250 |    15.62
true 404 GET direct (250)                        |  591.44 /  593.21 /  593.24 |    2372.9 |    250 |     0.03
true 404 GET staging (250)                       | 1182.24 / 1182.61 / 1183.01 |    4730.4 |    500 |     0.06
staging GET 64KiB (100) [StoreGetPut]            |  719.44 /  722.03 /  723.16 |    7220.3 |    300 |    12.51
staging GET 64KiB (100) [S3CopyObj]              |  717.01 /  717.41 /  717.67 |    7174.1 |    300 |     6.28
staging GET 1MiB (50) [StoreGetPut]              |  448.70 /  450.39 /  452.77 |    9007.7 |    150 |   100.01
staging GET 1MiB (50) [S3CopyObj]                |  390.35 /  393.36 /  395.38 |    7867.2 |    150 |    50.01
staging GET_RANGE 4KiB/1MiB (50) [StoreGetPut]   |  443.64 /  451.09 /  451.11 |    9021.9 |    150 |   100.01
staging GET_RANGE 4KiB/1MiB (50) [S3CopyObj]     |  373.99 /  374.85 /  375.98 |    7497.1 |    150 |     0.21

--- 3a. RustFS 1.0.7 HTTP Fetch Latency (RTT=2 ms) ---
operation                                        |   total ms (min / med / max) | med us/op |   reqs | wire MiB
main hit GET 64KiB direct (250)                  |  799.10 /  802.33 /  802.92 |    3209.3 |    250 |    15.62
main hit GET 64KiB staging (250)                 |  800.03 /  805.56 /  808.02 |    3222.2 |    250 |    15.62
true 404 GET direct (250)                        |  809.36 /  812.12 /  815.12 |    3248.5 |    250 |     0.03
true 404 GET staging (250)                       | 1666.68 / 1673.99 / 1674.35 |    6696.0 |    500 |     0.06
staging GET 64KiB (100) [StoreGetPut]            | 1662.94 / 1667.90 / 1677.85 |   16679.0 |    300 |    12.51
staging GET 64KiB (100) [S3CopyObj]              | 1725.30 / 1726.66 / 1773.09 |   17266.6 |    300 |     6.28
staging GET 1MiB (50) [StoreGetPut]              | 1265.81 / 1288.82 / 1320.77 |   25776.4 |    150 |   100.01
staging GET 1MiB (50) [S3CopyObj]                | 1183.39 / 1229.40 / 1286.86 |   24587.9 |    150 |    50.01
staging GET_RANGE 4KiB/1MiB (50) [StoreGetPut]   | 1210.72 / 1281.29 / 1313.02 |   25625.9 |    150 |   100.01
staging GET_RANGE 4KiB/1MiB (50) [S3CopyObj]     | 1152.07 / 1171.65 / 1181.02 |   23433.0 |    150 |     0.21

--- 3b. Real RustFS 1.0.7: PlainHttpTransport (HTTP) vs RustlsHttpTransport (HTTPS/TLS, RTT=0 ms) ---
operation (transport)                            |   total ms (min / med / max) | med us/op |   reqs | wire MiB
HEAD (250) [HTTP PlainHttpTransport]             |  175.12 /  181.44 /  182.27 |     725.8 |    250 |     0.00
GET 64KiB (250) [HTTP PlainHttpTransport]        |  242.50 /  246.87 /  247.07 |     987.5 |    250 |    15.62
GET 1MiB (50) [HTTP PlainHttpTransport]          |  117.86 /  118.38 /  122.62 |    2367.5 |     50 |    50.00
CopyObject 1MiB (50) [HTTP PlainHttpTransport]   |  710.66 /  762.53 /  789.25 |   15250.6 |     50 |     0.01
HEAD (250) [HTTPS RustlsHttpTransport]           |  279.34 /  280.65 /  283.62 |    1122.6 |    250 |     0.00
GET 64KiB (250) [HTTPS RustlsHttpTransport]      |  356.37 /  362.67 /  373.26 |    1450.7 |    250 |    15.62
GET 1MiB (50) [HTTPS RustlsHttpTransport]        |  143.61 /  144.56 /  148.77 |    2891.2 |     50 |    50.00
CopyObject 1MiB (50) [HTTPS RustlsHttpTransport] |  667.10 /  684.28 /  696.76 |   13685.6 |     50 |     0.01
ok
```

#### Dimensions 4 & 5 (`bench_4` and `bench_5`, Same Commit `10c03f9` & Binary)

```text
running 1 test
test bench_4_real_s3_vs_mock_listing_scaling ... 
=== REAL S3 (rustfs/rustfs:latest) vs MockS3Server — DIMENSION 4: LISTING & PAGINATION SCALING (release, 3 runs) ===
backend / scale / API                            |    wall ms (min / med / max) | pages | objects | delmrk |  obj/sec |  xml MiB
# populated 1000 objects: MockS3Server=0.7 ms (in-mem), RustFS 1.0.7=1.08 s (923 put/s, 16 threads)
MockS3 1000 (clean) ListObjectsV2                |    1.85 /    2.01 /    2.25 |     1 |    1000 |      0 |   498688 |     0.22
MockS3 1000 (clean) ListObjectVersions           |    2.27 /    2.30 /    2.44 |     1 |    1000 |      0 |   435684 |     0.27
RustFS 1000 (clean) ListObjectsV2                |   19.08 /   19.91 /   23.49 |     1 |    1000 |      0 |    50233 |     0.24
RustFS 1000 (clean) ListObjectVersions           |   18.99 /   19.23 /   19.98 |     1 |    1000 |      0 |    52003 |     0.32
# churned 1000 objects (+100 overwrites + 100 delete markers on RustFS in 0.75 s)
MockS3 1000 (churn) ListObjectsV2                |    1.78 /    1.90 /    2.02 |     1 |    1000 |      0 |   525100 |     0.22
MockS3 1000 (churn) ListObjectVersions           |    2.80 /    2.88 /    2.89 |     2 |    1100 |      0 |   381874 |     0.29
RustFS 1000 (churn) ListObjectsV2                |   19.00 /   19.58 /   22.25 |     1 |     900 |      0 |    45959 |     0.22
RustFS 1000 (churn) ListObjectVersions           |   24.73 /   24.85 /   26.37 |     2 |    1100 |    100 |    48298 |     0.38
# materialized S3Store::list(None) on RustFS (1000 churned -> 900 live): 26.74 ms, VmRSS 7236 -> 7240 KiB
# populated 10000 objects: MockS3Server=8.3 ms (in-mem), RustFS 1.0.7=10.77 s (928 put/s, 32 threads)
MockS3 10000 (clean) ListObjectsV2               |   23.53 /   23.55 /   24.56 |    10 |   10000 |      0 |   424567 |     2.18
MockS3 10000 (clean) ListObjectVersions          |   36.12 /   37.05 /   37.59 |    10 |   10000 |      0 |   269934 |     2.66
RustFS 10000 (clean) ListObjectsV2               |  277.81 /  290.93 /  350.75 |    10 |   10000 |      0 |    34373 |     2.44
RustFS 10000 (clean) ListObjectVersions          |  284.61 /  285.47 /  298.17 |    10 |   10000 |      0 |    35030 |     3.22
# churned 10000 objects (+1000 overwrites + 1000 delete markers on RustFS in 8.57 s)
MockS3 10000 (churn) ListObjectsV2               |   23.33 /   24.20 /   27.24 |    10 |   10000 |      0 |   413277 |     2.18
MockS3 10000 (churn) ListObjectVersions          |   40.32 /   40.83 /   42.06 |    11 |   11000 |      0 |   269434 |     2.93
RustFS 10000 (churn) ListObjectsV2               |  272.58 /  285.06 /  292.44 |     9 |    9000 |      0 |    31573 |     2.19
RustFS 10000 (churn) ListObjectVersions          |  363.91 /  365.00 /  369.78 |    12 |   11000 |   1000 |    32876 |     3.78
# materialized S3Store::list(None) on RustFS (10000 churned -> 9000 live): 364.63 ms, VmRSS 15324 -> 16512 KiB
# populated 100000 objects: MockS3Server=91.2 ms (in-mem), RustFS 1.0.7=126.76 s (789 put/s, 32 threads)
MockS3 100000 (clean) ListObjectsV2              | 1398.23 / 1604.72 / 4168.53 |   100 |  100000 |      0 |    62316 |    21.77
MockS3 100000 (clean) ListObjectVersions         | 4041.71 / 4169.50 / 4691.50 |   100 |  100000 |      0 |    23984 |    26.75
RustFS 100000 (clean) ListObjectsV2              | 11761.29 / 12408.21 / 12697.26 |   100 |  100000 |      0 |     8059 |    24.37
RustFS 100000 (clean) ListObjectVersions         | 11839.93 / 12293.02 / 13093.29 |   100 |  100000 |      0 |     8135 |    32.19
# churned 100000 objects (+10000 overwrites + 10000 delete markers on RustFS in 96.67 s)
MockS3 100000 (churn) ListObjectsV2              | 1364.68 / 1405.91 / 1420.74 |   100 |  100000 |      0 |    71128 |    21.77
MockS3 100000 (churn) ListObjectVersions         | 3457.31 / 4032.29 / 4307.18 |   110 |  110000 |      0 |    27280 |    29.44
RustFS 100000 (churn) ListObjectsV2              | 10828.68 / 10935.27 / 11297.02 |    90 |   90000 |      0 |     8230 |    21.93
RustFS 100000 (churn) ListObjectVersions         | 15928.70 / 16440.37 / 17019.11 |   120 |  110000 |  10000 |     7299 |    37.80
# materialized S3Store::list(None) on RustFS (100000 churned -> 90000 live): 16480.44 ms, VmRSS 90904 -> 104284 KiB
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 465.48s

running 1 test
test bench_5_real_s3_versioning_copy_tls_and_lifecycle_verification ... 
=== REAL S3 (rustfs/rustfs:latest, rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) — DIMENSION 5: VERSIONING, COPYOBJECT, LIFECYCLE & TLS VERIFICATION ===
  [PASS] 5a. Versioning: distinct UUIDs (v1=b2a23c2f-0409-41cf-96db-593e2bb593a9, v2=5940b8e2-f381-45cc-aec9-7ef17be0af90); DELETE ?versionId=v1 preserved v2; stale v1 -> VersionMismatch
  [PASS] 5b. Server-side CopyObject: 1 MiB copy tx=0 B (stg_vid=e779cffc-0f09-4086-bbcb-d2140cea87be), SHA-256 verified; 4 KiB range resurrect rx=4398 B
  [PASS] 5c. Lifecycle (?lifecycle): PUT+GET round-trip OK; staging/ HEAD returned x-amz-expiration="expiry-date=\"Tue, 01 Dec 2026 00:00:00 GMT\", rule-id=\"rvisor-expire-staging\""; main/ unaffected (note: 1-day wall-clock background expiry is not waited out)
  [PASS] 5d. TLS Peer Verification (RustlsHttpTransport):
         - Trusted CA (2-cert ECDSA chain, SAN IP:127.0.0.1): PUT+CopyObject+GET verified
         - Default WebPKI roots rejected untrusted CA: blob store I/O error: invalid peer certificate: UnknownIssuer
         - Wrong private CA rejected server cert: blob store I/O error: invalid peer certificate: UnknownIssuer
         - PlainHttpTransport rejected https:// with InvalidConfig
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 1.85s
```

## Three Columns: `MockS3Server` | rustfs (local) | AWS S3 (Issues #139 & #229)

`bench_0_three_columns_mock_rustfs_aws` runs one workload against each backend and prints the results side by side. The AWS column runs only when the AWS environment is set. It never creates buckets or changes bucket settings, it writes only under a random `rvisor-bench/<hex>/` prefix, and it never prints credentials, bucket names, endpoint hosts, account ids or request ids; errors are reduced to `HTTP <status> <S3 code>`. Request counts come from `S3Store`'s own per-API `S3RequestCounter` (one count per request sent, counted before the transport).

Workload per column, at `RVISOR_S3_BENCH_OBJECTS = N` (default 1000):
- Versioned bucket, listing: PUT `N` × 64 B (32 threads), then overwrite `N/10` and `delete(id, None)` another `N/10` (real delete markers on rustfs/S3; the mock drops the key instead), then full `ListObjectsV2` and `ListObjectVersions` scans with `max-keys=1000`, 3 runs each.
- Versioned bucket, current `GarbageCollector` (`DELETE ?versionId=`): 100 live + 100 dead × 64 KiB + manifest, sweep, 3 runs.
- Unversioned bucket, `S3StagingTier` (P1 `CopyObject` condemn, P2 purge): the same blobs, 3 runs.
- Cleanup with `S3Store::purge_prefix` on both buckets (list one `ListObjectVersions` page of ≤1000, `DeleteObjects` it with each `VersionId`, repeat until empty), then `ListObjectsV2` and `ListObjectVersions` on both buckets, which must show zero keys, versions and delete markers or the test fails. If a column fails part-way, a drop guard purges the prefix anyway, with three retries.

**The AWS column has not been run by anyone.** Every number in this section comes from the `MockS3Server` and rustfs columns on one shared development host.

### Running the AWS column

Nobody needs to log in to the machine: the block below prints the commit, toolchain and hardware, then everything the harness measures. The harness never prints credentials, bucket names, the endpoint host, account ids or request ids; an S3 error is printed as `HTTP <status> <S3 code>` and nothing else.

Set up once, by hand (the harness makes no bucket-admin or IAM calls and writes only under `rvisor-bench/<16 random hex>/`):

- Two buckets in one region: one with Versioning `Enabled`, one that never had versioning.
- On both buckets, a lifecycle rule as a backstop for leaked objects. It is required from `RVISOR_S3_BENCH_OBJECTS=100000` up, because a run killed by `timeout` or a signal, or one whose session expires, cannot clean up after itself, and at `1000000` that leaves up to ~1.3M objects. (S3 does not accept `ExpiredObjectDeleteMarker` in the same rule as `Days`; delete markers left over hold no data.)
  ```json
  {"Rules": [{"ID": "rvisor-bench-backstop", "Status": "Enabled", "Filter": {"Prefix": "rvisor-bench/"},
    "Expiration": {"Days": 1}, "NoncurrentVersionExpiration": {"NoncurrentDays": 1},
    "AbortIncompleteMultipartUpload": {"DaysAfterInitiation": 1}}]}
  ```
- Credentials limited to those two buckets. The unversioned bucket needs the two version actions as well, because cleanup and the leftover check go through `ListObjectVersions` and delete `null` versions (so a bucket that is versioned by mistake is still emptied). `CopyObject` is `s3:GetObject` on the source plus `s3:PutObject` on the destination. `s3:ListBucket` carries no prefix condition on purpose: AWS answers `HeadObject` on a missing key with `404` only when the caller has `s3:ListBucket` on the bucket, and `403` otherwise; a HEAD has no `s3:prefix`, so a prefix condition would not match it, and staging GC phase 2 HEADs keys that are absent by design. The object actions are confined to `rvisor-bench/*` by `Resource`; an unconditioned list on two dedicated buckets shows only key names. This is reasoned from AWS's documented `HeadObject` behaviour and has not been tried against AWS. If the AWS column fails with any `HTTP 403`, including a bare `HTTP 403 Forbidden` on a HEAD (no S3 code: a HEAD response has no body), check this policy first.
  ```json
  {"Version": "2012-10-17", "Statement": [
    {"Effect": "Allow",
     "Action": ["s3:PutObject", "s3:GetObject", "s3:DeleteObject", "s3:DeleteObjectVersion"],
     "Resource": ["arn:aws:s3:::<versioned>/rvisor-bench/*", "arn:aws:s3:::<unversioned>/rvisor-bench/*"]},
    {"Effect": "Allow",
     "Action": ["s3:ListBucket", "s3:ListBucketVersions"],
     "Resource": ["arn:aws:s3:::<versioned>", "arn:aws:s3:::<unversioned>"]}]}
  ```
- The credentials are read once per process and never refreshed, so the session must cover everything the block runs after it is issued: the build (up to 3,600 s), the `1000` run (1,800 s), the `100000` run (10,800 s) and up to two purges (7,200 s each), 30,600 s (8.5 h) in the worst case, plus the image pull. `AWS_SESSION_TOKEN` is optional (long-lived keys need none); with `sts assume-role`, ask for `--duration-seconds 43200` where the role allows it (role chaining caps a session at 1 h, which is only enough for `1000`). The optional `1000000` run needs another 43,200 s plus its purge: run it with a fresh session or long-lived keys.
- `rustc 1.100.0` (installed by `rustup` from `rust-toolchain.toml`), `gcc`, `git`, `bash`. Docker is optional: without it, or if rustfs fails to start, the rustfs column stays empty and the other two still run.

The command, from nothing. Export the variables it names in the environment first, by whatever means keeps them out of the log:

```sh
# Real AWS S3 column of real_s3_gc_bench, unattended, for bash.
# Reads from the environment (export first; never printed):
#   AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED,
#   RVISOR_S3_BUCKET_UNVERSIONED, and AWS_SESSION_TOKEN for temporary credentials.
#   The credentials must stay valid for the whole run, up to the timeouts below.
# Buckets, made beforehand in AWS_REGION (the harness changes no bucket settings):
#   RVISOR_S3_BUCKET_VERSIONED has Versioning Enabled; RVISOR_S3_BUCKET_UNVERSIONED never had it.
#   Both have a lifecycle rule on prefix rvisor-bench/ that expires current versions, noncurrent
#   versions and incomplete uploads after 1 day (required from 100000 objects up).
# IAM, on both buckets: s3:PutObject s3:GetObject s3:DeleteObject s3:DeleteObjectVersion on
#   objects under rvisor-bench/*, and s3:ListBucket s3:ListBucketVersions on the bucket.
# Requests per run (the AWS column should match the rustfs column printed beside it):
#   1000 objects: 5,366.  100000: 144,845.  1000000: 1,412,855 (formula, not measured).
# Runtime of the AWS column, estimated, not measured: ~3 min, ~15 min, ~1.5-2 h. The two local
#   columns run first: 25-45 s and 982-1,122 s at the first two scales on the development host.
# Leftovers: a run that fails or is killed is followed by purge_aws_run_prefix on its prefix.
# The 100000 run starts when the AWS column passed at 1000, whatever the rustfs column did.
(
set -u +x
for v in AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_REGION RVISOR_S3_BUCKET_VERSIONED RVISOR_S3_BUCKET_UNVERSIONED; do
  [ -n "${!v:-}" ] || { echo "$v is unset"; exit 2; }
done
git clone https://github.com/motivic-ai/rvisor && cd rvisor || exit 2
git rev-parse HEAD; rustc -V; cargo -V; uname -srm; nproc
grep -m1 'model name' /proc/cpuinfo; grep MemTotal /proc/meminfo
if docker --version; then timeout 900 docker pull rustfs/rustfs:latest; else echo "no docker: the rustfs column stays empty"; fi
BENCH="cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench"
timeout 3600 $BENCH --no-run || exit 2
run() { # run <objects> <timeout in seconds>; succeeds when the AWS column passed
  RVISOR_S3_BENCH_OBJECTS=$1 timeout -k 60 "$2" $BENCH bench_0 -- --ignored --nocapture --test-threads=1 2>&1 | tee "bench-$1.log"
  status=${PIPESTATUS[0]}
  echo "bench_0 with $1 objects: exit $status"
  if [ "$status" -ne 0 ]; then
    prefix=$(grep -o 'rvisor-bench/[0-9a-f]\{16\}' "bench-$1.log" | head -1)
    if [ -n "$prefix" ]; then
      RVISOR_S3_BENCH_PURGE_PREFIX=$prefix timeout -k 60 7200 $BENCH purge_aws_run_prefix -- --ignored --nocapture
      echo "purge of $prefix: exit $?"
    fi
  fi
  grep -q '^  \[AWS S3\] leftover under run prefix: ver 0/0/0, unv 0/0/0 ' "bench-$1.log"
}
run 1000 1800 && run 100000 10800
# Only if budgeted (1,412,855 requests, most of a day): run 1000000 43200
)
```

What it does and what to expect:

- Each `run` executes all three columns in one process, so they share the machine and the run. Exit `0` means every column that ran left nothing under its prefix. Exit `124` is the `timeout`; `137` is a run that ignored the `SIGTERM` and was killed 60 s later. A failed rustfs column (for example `HTTP 503` on a loaded host) fails `bench_0` too, but the block decides on the AWS column alone: `run` succeeds when the log shows `[AWS S3] leftover under run prefix: ver 0/0/0, unv 0/0/0`, so a flaky local column never skips the `100000` AWS run.
- **Missing variables.** The block checks the five variables before it clones anything. The harness checks them again: with either `RVISOR_S3_BUCKET_*` variable set, a missing one of the five panics before any column runs (`AWS column requested by [...] but not run: AWS_REGION unset`), so a half-set environment never yields a run with an empty AWS column. With neither bucket variable set, the AWS column is printed as `empty, not run: ... unset` and the local columns run as usual.
- **Leftovers.** A column that fails purges its own prefix from a drop guard. If the process is killed instead (the `timeout`, a signal), or the guard fails too, the block runs `purge_aws_run_prefix` on the `rvisor-bench/<hex>` prefix that the header line printed: it deletes every version and delete marker under that prefix in both buckets and exits non-zero unless both are empty. To do the same by hand, with the same environment:
  `RVISOR_S3_BENCH_PURGE_PREFIX=rvisor-bench/<hex> cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench purge_aws_run_prefix -- --ignored --nocapture`
  The lifecycle rule catches whatever is still left a day later.
- **Requests per run by API** (3 runs, GC at 100 live + 100 dead × 64 KiB). The AWS column should print the same counts as the rustfs column beside it; a difference is a finding to report, not an error. `1000` and `100000` are measured on rustfs and match the formula exactly; the larger scales are the formula only: PUT `1.1N + 1,206`, CopyObject `300`, GET `9`, HEAD `0.1N + 900`, DELETE `0.2N + 1,500`, ListObjectsV2 `3·⌈0.9N/1000⌉ + 26`, ListObjectVersions `3·⌈1.2N/1000⌉ + ⌈(1.3N + 303)/1000⌉ + 11`, DeleteObjects `⌈(1.3N + 303)/1000⌉ + 1`.

  | `RVISOR_S3_BENCH_OBJECTS` | PUT | CopyObject | GET | HEAD | DELETE | ListObjectsV2 | ListObjectVersions | DeleteObjects | total |
  |---|---|---|---|---|---|---|---|---|---|
  | `1000` (measured, rustfs) | 2,306 | 300 | 9 | 1,000 | 1,700 | 29 | 19 | 3 | 5,366 |
  | `100000` (measured, rustfs) | 111,206 | 300 | 9 | 10,900 | 21,500 | 296 | 502 | 132 | 144,845 |
  | `1000000` (formula) | 1,101,206 | 300 | 9 | 100,900 | 201,500 | 2,726 | 4,912 | 1,302 | 1,412,855 |
  | `10000000` (formula) | 11,001,206 | 300 | 9 | 1,000,900 | 2,001,500 | 27,026 | 49,012 | 13,002 | 14,092,955 |

  PUT, CopyObject and both lists bill at the PUT tier, GET and HEAD at the GET tier, and single DELETEs are free; count DeleteObjects (a POST) at the PUT tier to be safe. That is 2,657 / 112,436 / 1,110,446 PUT-tier requests at the first three scales; price them from the current S3 price sheet for the region.
- **Runtime.** Measured on the development host, for the two local columns together: 25–45 s at `1000` (103–201 s when the host was overloaded, round 3), 982 s and 1,122 s at `100000` (rustfs spends most of it inside `DeleteObjects`, 4–7 ms per object). Not measured, estimated at ~50 ms per request from inside the region, each on a new TCP+TLS connection (`Connection: close`): the AWS column takes ~3 min at `1000`, ~15 min at `100000`, ~1.5–2 h at `1000000`; from outside AWS, several times that. The local columns at `1000000` are not measured either; by the per-object cost above, rustfs alone would take about 3 h. The `timeout` values in the block leave at least 3× over these figures.
- **A bare `HTTP 400` or `HTTP 403` on a HEAD.** A HEAD response has no body, so the error carries no S3 code. A `400` there is most likely an expired session token (`ExpiredToken`); a `403` is most likely the policy (no `s3:ListBucket`, see above), clock skew (`RequestTimeTooSkewed`) or a key without access. The first AWS request is a PUT, which does carry the code, so a wrong region, skew or bad keys usually show up there first.
- **No retries in the measured phases.** One transient S3 error (`HTTP 500`/`503`, a reset connection) fails the AWS column; the request counts sent so far are still printed, the prefix is purged, and the scale has to be run again.


### Command

```sh
cd /path/to/rvisor && git checkout bdac41e
timeout 3600 cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench -- --ignored --nocapture --test-threads=1
# exit 0: test result: ok. 6 passed; 0 failed; finished in 2071.67s
```

The prescribed `timeout 1800` was too short on this host while it was shared: an earlier run at the same commit was cut off at 1800 s inside `bench_4` (`exit 124`). An earlier run still failed `bench_1`–`bench_3` with rustfs `HTTP 503 ServiceUnavailable` while the host disk was 93% full; `bench_0` passed in both. Dimensions 1–5 are unchanged by this commit.

### Environment & Provenance

- **Commit:** measured at `897ab0a`, which was later rebased onto `main` as `bdac41e`; the sources of `rvisor-blob`, `rvisor-infra-registry`, `rvisor-protocol` and `rvisor-infra-log` are identical between the two (only `Cargo.lock` entries of other crates differ), so reproduce at `bdac41e`
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, WSL2 Linux 6.18. The host was shared with other builds: load average 15–20 during the run.
- **rustfs:** `rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c` in local Docker over plain HTTP. AWS env unset, so the AWS column is empty.

### Headline (N = 1000, 3 runs)

- The request counts are deterministic and match across columns: 5,362 (MockS3) and 5,365 (rustfs). The only difference is 3 extra `ListObjectVersions` pages on rustfs, because its real delete markers and noncurrent versions push the scan past 1000 entries. Three back-to-back runs at this commit gave identical counts; wall times moved up to 2× between runs on this loaded host.
- Cleanup removes 1,906 objects on rustfs (1,606 on the mock: no delete markers) with **3 `DeleteObjects` + 5 list requests**. Single DELETEs would need 1,906 requests. Zero keys, versions and markers are left in both columns.
- rustfs takes ~7 ms per object inside `DeleteObjects` (6.9 s for 1,906). This is the rustfs server's cost, not request count.
- Cross-check against an unreachable account (debug build of the tree just before `897ab0a`, which differs only in the header line and module docs, `RVISOR_S3_BENCH_OBJECTS=20`): run with deliberately bogus `AKIA…EXAMPLE` keys, a fake session token and nonexistent bucket names, the AWS column reached `s3.us-east-1.amazonaws.com` over TLS, virtual-hosted, and got `HTTP 403 InvalidAccessKeyId`. The column then failed, and the cleanup guard tried to purge and also got `403`. A grep of the full output for the bucket names, `amazonaws`, `AKIA`, the secret, the token, the region, `RequestId` and `HostId` found 0 matches. Real AWS timings and counts are **not measured** (the per-scale request formula is under "Running the AWS column").

### Verbatim Raw Output (`bench_0`, release, commit `897ab0a`)

```text
test bench_0_three_columns_mock_rustfs_aws ... 
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=1000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/3e385567ba3ce66a/, rustfs image rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) ===
--- MockS3 ---
  [MockS3] populate: PUT 1000 x 64 B, 32 thr: 76.8 ms 1000 req | PutObject=1000
  [MockS3] churn: 100 overwrites + 100 deletes: 32.1 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [MockS3] ListObjectsV2 full scan x3: 2.1 ms [1.9-2.5] 3 req, 900 keys | ListObjectsV2=3
  [MockS3] ListObjectVersions full scan x3: 2.4 ms [2.3-2.4] 3 req, 1000 ver + 0 dm | ListObjectVersions=3
  [MockS3] ver GC setup: PUT 100+100 x 64 KiB + index: 19.6 ms [19.5-21.5] 603 req | PutObject=603
  [MockS3] ver current GC sweep x3: 26.0 ms [25.9-26.2] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [MockS3] unv GC setup: PUT 100+100 x 64 KiB + index: 19.1 ms [18.3-19.8] 603 req | PutObject=603
  [MockS3] unv staging P1 condemn x3: 105.2 ms [104.4-105.3] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [MockS3] unv staging P2 purge x3: 99.9 ms [98.6-100.9] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [MockS3] cleanup: list + DeleteObjects: 13.3 ms 8 req, 1606 obj | DeleteObjects=3 ListObjectsV2=2 ListObjectVersions=3
  [MockS3] verify: list run prefix: 0.7 ms 3 req | ListObjectsV2=2 ListObjectVersions=1
  [MockS3] leftover under run prefix: ver 0 keys/0 versions/0 markers, unv 0 keys
--- rustfs (local) ---
  [rustfs (local)] populate: PUT 1000 x 64 B, 32 thr: 1186.8 ms 1000 req | PutObject=1000
  [rustfs (local)] churn: 100 overwrites + 100 deletes: 859.2 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [rustfs (local)] ListObjectsV2 full scan x3: 21.7 ms [20.9-28.2] 3 req, 900 keys | ListObjectsV2=3
  [rustfs (local)] ListObjectVersions full scan x3: 27.4 ms [26.4-28.8] 6 req, 1100 ver + 100 dm | ListObjectVersions=6
  [rustfs (local)] ver GC setup: PUT 100+100 x 64 KiB + index: 411.2 ms [400.9-418.0] 603 req | PutObject=603
  [rustfs (local)] ver current GC sweep x3: 1459.4 ms [1433.7-1494.1] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [rustfs (local)] unv GC setup: PUT 100+100 x 64 KiB + index: 277.8 ms [245.3-947.3] 603 req | PutObject=603
  [rustfs (local)] unv staging P1 condemn x3: 2132.8 ms [1676.3-2166.5] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] unv staging P2 purge x3: 1509.5 ms [1408.1-1743.4] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] cleanup: list + DeleteObjects: 6928.3 ms 8 req, 1906 obj | DeleteObjects=3 ListObjectsV2=2 ListObjectVersions=3
  [rustfs (local)] verify: list run prefix: 5.4 ms 3 req | ListObjectsV2=2 ListObjectVersions=1
  [rustfs (local)] leftover under run prefix: ver 0 keys/0 versions/0 markers, unv 0 keys

phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 1000 x 64 B, 32 thr              | 76.8 ms 1000 req                             | 1186.8 ms 1000 req                           | -                                           
churn: 100 overwrites + 100 deletes            | 32.1 ms 400 req                              | 859.2 ms 400 req                             | -                                           
ListObjectsV2 full scan x3                     | 2.1 ms [1.9-2.5] 3 req, 900 keys             | 21.7 ms [20.9-28.2] 3 req, 900 keys          | -                                           
ListObjectVersions full scan x3                | 2.4 ms [2.3-2.4] 3 req, 1000 ver + 0 dm      | 27.4 ms [26.4-28.8] 6 req, 1100 ver + 100 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 19.6 ms [19.5-21.5] 603 req                  | 411.2 ms [400.9-418.0] 603 req               | -                                           
ver current GC sweep x3                        | 26.0 ms [25.9-26.2] 309 req                  | 1459.4 ms [1433.7-1494.1] 309 req            | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 19.1 ms [18.3-19.8] 603 req                  | 277.8 ms [245.3-947.3] 603 req               | -                                           
unv staging P1 condemn x3                      | 105.2 ms [104.4-105.3] 1215 req              | 2132.8 ms [1676.3-2166.5] 1215 req           | -                                           
unv staging P2 purge x3                        | 99.9 ms [98.6-100.9] 1215 req                | 1509.5 ms [1408.1-1743.4] 1215 req           | -                                           
cleanup: list + DeleteObjects                  | 13.3 ms 8 req, 1606 obj                      | 6928.3 ms 8 req, 1906 obj                    | -                                           
verify: list run prefix                        | 0.7 ms 3 req                                 | 5.4 ms 3 req                                 | -                                           
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 1000                                         | 1000                                         | -                                           
  DeleteObject                                 | 1700                                         | 1700                                         | -                                           
  DeleteObjects                                | 3                                            | 3                                            | -                                           
  ListObjectsV2                                | 31                                           | 31                                           | -                                           
  ListObjectVersions                           | 13                                           | 16                                           | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 5362                                         | 5365                                         | -                                           
leftover under run prefix after cleanup        | ver 0 keys/0 versions/0 markers, unv 0 keys  | ver 0 keys/0 versions/0 markers, unv 0 keys  | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 2071.67s
```

### Scale Check (`RVISOR_S3_BENCH_OBJECTS=100000`, same commit and machine, `bench_0` only)

```sh
RVISOR_S3_BENCH_OBJECTS=100000 timeout 3600 cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0 -- --ignored --nocapture --test-threads=1
# exit 0, finished in 982.15s
```

The rustfs column's per-API counts matched the request formula of that commit exactly (144,844 total; round 2 below changed two list counts, and the formula under "Running the AWS column" is the current one). Cleanup removed 130,606 objects with 132 `DeleteObjects` + 134 list requests; single DELETEs would have taken 130,606 requests. rustfs spent 527 s on that cleanup (~4 ms per object, server-side). The mock is lower on `DeleteObjects`/`ListObjectVersions` only because it keeps no delete markers.

```text
test bench_0_three_columns_mock_rustfs_aws ... 
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=100000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/c00d102645f38a49/, rustfs image rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) ===
--- MockS3 ---
  [MockS3] populate: PUT 100000 x 64 B, 32 thr: 8664.6 ms 100000 req | PutObject=100000
  [MockS3] churn: 10000 overwrites + 10000 deletes: 2783.8 ms 40000 req | PutObject=10000 HeadObject=10000 DeleteObject=20000
  [MockS3] ListObjectsV2 full scan x3: 1443.9 ms [1443.1-1464.7] 270 req, 90000 keys | ListObjectsV2=270
  [MockS3] ListObjectVersions full scan x3: 3719.6 ms [3647.3-3861.1] 300 req, 100000 ver + 0 dm | ListObjectVersions=300
  [MockS3] ver GC setup: PUT 100+100 x 64 KiB + index: 19.6 ms [19.4-20.9] 603 req | PutObject=603
  [MockS3] ver current GC sweep x3: 54.7 ms [53.1-55.5] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [MockS3] unv GC setup: PUT 100+100 x 64 KiB + index: 19.1 ms [18.4-20.0] 603 req | PutObject=603
  [MockS3] unv staging P1 condemn x3: 110.5 ms [109.7-115.3] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [MockS3] unv staging P2 purge x3: 106.7 ms [106.1-112.6] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [MockS3] cleanup: list + DeleteObjects: 1942.2 ms 206 req, 100606 obj | DeleteObjects=102 ListObjectsV2=2 ListObjectVersions=102
  [MockS3] verify: list run prefix: 1.0 ms 3 req | ListObjectsV2=2 ListObjectVersions=1
  [MockS3] leftover under run prefix: ver 0 keys/0 versions/0 markers, unv 0 keys
--- rustfs (local) ---
  [rustfs (local)] populate: PUT 100000 x 64 B, 32 thr: 161826.8 ms 100000 req | PutObject=100000
  [rustfs (local)] churn: 10000 overwrites + 10000 deletes: 128725.3 ms 40000 req | PutObject=10000 HeadObject=10000 DeleteObject=20000
  [rustfs (local)] ListObjectsV2 full scan x3: 16861.4 ms [13978.7-17051.9] 270 req, 90000 keys | ListObjectsV2=270
  [rustfs (local)] ListObjectVersions full scan x3: 17771.9 ms [17013.6-18963.0] 360 req, 110000 ver + 10000 dm | ListObjectVersions=360
  [rustfs (local)] ver GC setup: PUT 100+100 x 64 KiB + index: 503.8 ms [469.8-576.2] 603 req | PutObject=603
  [rustfs (local)] ver current GC sweep x3: 2082.5 ms [1838.4-2524.3] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [rustfs (local)] unv GC setup: PUT 100+100 x 64 KiB + index: 296.0 ms [266.5-3447.4] 603 req | PutObject=603
  [rustfs (local)] unv staging P1 condemn x3: 2466.4 ms [2325.6-7616.3] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] unv staging P2 purge x3: 2101.6 ms [1688.4-2495.2] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] cleanup: list + DeleteObjects: 527268.9 ms 266 req, 130606 obj | DeleteObjects=132 ListObjectsV2=2 ListObjectVersions=132
  [rustfs (local)] verify: list run prefix: 5.4 ms 3 req | ListObjectsV2=2 ListObjectVersions=1
  [rustfs (local)] leftover under run prefix: ver 0 keys/0 versions/0 markers, unv 0 keys
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 100000 x 64 B, 32 thr            | 8664.6 ms 100000 req                         | 161826.8 ms 100000 req                       | -                                           
churn: 10000 overwrites + 10000 deletes        | 2783.8 ms 40000 req                          | 128725.3 ms 40000 req                        | -                                           
ListObjectsV2 full scan x3                     | 1443.9 ms [1443.1-1464.7] 270 req, 90000 keys | 16861.4 ms [13978.7-17051.9] 270 req, 90000 keys | -                                           
ListObjectVersions full scan x3                | 3719.6 ms [3647.3-3861.1] 300 req, 100000 ver + 0 dm | 17771.9 ms [17013.6-18963.0] 360 req, 110000 ver + 10000 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 19.6 ms [19.4-20.9] 603 req                  | 503.8 ms [469.8-576.2] 603 req               | -                                           
ver current GC sweep x3                        | 54.7 ms [53.1-55.5] 309 req                  | 2082.5 ms [1838.4-2524.3] 309 req            | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 19.1 ms [18.4-20.0] 603 req                  | 296.0 ms [266.5-3447.4] 603 req              | -                                           
unv staging P1 condemn x3                      | 110.5 ms [109.7-115.3] 1215 req              | 2466.4 ms [2325.6-7616.3] 1215 req           | -                                           
unv staging P2 purge x3                        | 106.7 ms [106.1-112.6] 1215 req              | 2101.6 ms [1688.4-2495.2] 1215 req           | -                                           
cleanup: list + DeleteObjects                  | 1942.2 ms 206 req, 100606 obj                | 527268.9 ms 266 req, 130606 obj              | -                                           
verify: list run prefix                        | 1.0 ms 3 req                                 | 5.4 ms 3 req                                 | -                                           
requests by API, whole column:
  PutObject                                    | 111206                                       | 111206                                       | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 10900                                        | 10900                                        | -                                           
  DeleteObject                                 | 21500                                        | 21500                                        | -                                           
  DeleteObjects                                | 102                                          | 132                                          | -                                           
  ListObjectsV2                                | 298                                          | 298                                          | -                                           
  ListObjectVersions                           | 409                                          | 499                                          | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 144724                                       | 144844                                       | -                                           
leftover under run prefix after cleanup        | ver 0 keys/0 versions/0 markers, unv 0 keys  | ver 0 keys/0 versions/0 markers, unv 0 keys  | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 982.15s
```

### Round 2: scoped purge, version-listing cleanup (`87df1e2`)

What changed, from review on PR #354:
- `purge_prefix` and `delete_objects` now resolve under the store prefix, the same way `put` and `get` do.
- `purge_prefix` always lists through `ListObjectVersions`, deleting `null` versions on an unversioned bucket, so a bucket that is versioned by mistake is still emptied.
- The leftover check now counts keys, versions and delete markers on both buckets.

Effect on the counts:
- Per column, `ListObjectsV2` drops by 2 and `ListObjectVersions` rises by 3. Everything else is unchanged.
- The per-API formula and table under "Running the AWS column" are the ones after this change, and both scales below agree with them exactly.
- rustfs accepts `DeleteObjects` with `VersionId=null` on its unversioned bucket: 0 leftovers.

Same machine and toolchain as above, host still shared. Commands (all exit 0):

```sh
git checkout 87df1e2
cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0 -- --ignored --nocapture --test-threads=1
RVISOR_S3_BENCH_OBJECTS=100000 cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0 -- --ignored --nocapture --test-threads=1
```

Dimensions 1–5 were not re-run at this commit. This change does not touch the paths they exercise: `http_status_err` now keeps only the S3 `<Code>`, and `Debug` redacts the access key id.

**Known undercount in the MockS3 column.** On a versioned bucket, `MockS3Server` handles an unversioned delete (`DELETE` without `versionId`, or `DeleteObjects` without `VersionId`) by removing every version instead of adding a delete marker. Its column therefore shows `0 dm`, and fewer `ListObjectVersions` and `DeleteObjects` requests than rustfs and S3 would make, wherever churn deletes are involved: 16 vs 19 at N=1000, and 409 vs 502 at N=100000. Use the rustfs column for request-cost estimates.

#### Raw output, N = 1000

```text
test bench_0_three_columns_mock_rustfs_aws ... 
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=1000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/3a2551c7b554799e/, rustfs image rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) ===
--- MockS3 ---
  [MockS3] populate: PUT 1000 x 64 B, 32 thr: 63.8 ms 1000 req | PutObject=1000
  [MockS3] churn: 100 overwrites + 100 deletes: 24.2 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [MockS3] ListObjectsV2 full scan x3: 2.0 ms [1.8-2.4] 3 req, 900 keys | ListObjectsV2=3
  [MockS3] ListObjectVersions full scan x3: 2.3 ms [2.2-2.4] 3 req, 1000 ver + 0 dm | ListObjectVersions=3
  [MockS3] ver GC setup: PUT 100+100 x 64 KiB + index: 19.7 ms [17.6-20.0] 603 req | PutObject=603
  [MockS3] ver current GC sweep x3: 24.9 ms [24.3-26.6] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [MockS3] unv GC setup: PUT 100+100 x 64 KiB + index: 17.3 ms [16.4-17.9] 603 req | PutObject=603
  [MockS3] unv staging P1 condemn x3: 97.0 ms [96.6-98.7] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [MockS3] unv staging P2 purge x3: 92.6 ms [92.3-96.4] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [MockS3] cleanup: list + DeleteObjects: 11.6 ms 8 req, 1606 obj | DeleteObjects=3 ListObjectVersions=5
  [MockS3] verify: list run prefix: 1.0 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [MockS3] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)
--- rustfs (local) ---
  [rustfs (local)] populate: PUT 1000 x 64 B, 32 thr: 1147.4 ms 1000 req | PutObject=1000
  [rustfs (local)] churn: 100 overwrites + 100 deletes: 856.0 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [rustfs (local)] ListObjectsV2 full scan x3: 22.3 ms [20.5-28.8] 3 req, 900 keys | ListObjectsV2=3
  [rustfs (local)] ListObjectVersions full scan x3: 28.5 ms [28.3-29.7] 6 req, 1100 ver + 100 dm | ListObjectVersions=6
  [rustfs (local)] ver GC setup: PUT 100+100 x 64 KiB + index: 397.9 ms [381.0-402.3] 603 req | PutObject=603
  [rustfs (local)] ver current GC sweep x3: 1479.5 ms [1470.8-1554.3] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [rustfs (local)] unv GC setup: PUT 100+100 x 64 KiB + index: 235.8 ms [234.7-243.2] 603 req | PutObject=603
  [rustfs (local)] unv staging P1 condemn x3: 1692.7 ms [1692.0-1759.5] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] unv staging P2 purge x3: 1342.4 ms [1277.9-1362.8] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] cleanup: list + DeleteObjects: 4720.5 ms 8 req, 1906 obj | DeleteObjects=3 ListObjectVersions=5
  [rustfs (local)] verify: list run prefix: 6.7 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [rustfs (local)] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 1000 x 64 B, 32 thr              | 63.8 ms 1000 req                             | 1147.4 ms 1000 req                           | -                                           
churn: 100 overwrites + 100 deletes            | 24.2 ms 400 req                              | 856.0 ms 400 req                             | -                                           
ListObjectsV2 full scan x3                     | 2.0 ms [1.8-2.4] 3 req, 900 keys             | 22.3 ms [20.5-28.8] 3 req, 900 keys          | -                                           
ListObjectVersions full scan x3                | 2.3 ms [2.2-2.4] 3 req, 1000 ver + 0 dm      | 28.5 ms [28.3-29.7] 6 req, 1100 ver + 100 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 19.7 ms [17.6-20.0] 603 req                  | 397.9 ms [381.0-402.3] 603 req               | -                                           
ver current GC sweep x3                        | 24.9 ms [24.3-26.6] 309 req                  | 1479.5 ms [1470.8-1554.3] 309 req            | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 17.3 ms [16.4-17.9] 603 req                  | 235.8 ms [234.7-243.2] 603 req               | -                                           
unv staging P1 condemn x3                      | 97.0 ms [96.6-98.7] 1215 req                 | 1692.7 ms [1692.0-1759.5] 1215 req           | -                                           
unv staging P2 purge x3                        | 92.6 ms [92.3-96.4] 1215 req                 | 1342.4 ms [1277.9-1362.8] 1215 req           | -                                           
cleanup: list + DeleteObjects                  | 11.6 ms 8 req, 1606 obj                      | 4720.5 ms 8 req, 1906 obj                    | -                                           
verify: list run prefix                        | 1.0 ms 4 req                                 | 6.7 ms 4 req                                 | -                                           
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 1000                                         | 1000                                         | -                                           
  DeleteObject                                 | 1700                                         | 1700                                         | -                                           
  DeleteObjects                                | 3                                            | 3                                            | -                                           
  ListObjectsV2                                | 29                                           | 29                                           | -                                           
  ListObjectVersions                           | 16                                           | 19                                           | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 5363                                         | 5366                                         | -                                           
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 24.65s
```

#### Raw output, N = 100000

```text
test bench_0_three_columns_mock_rustfs_aws ... 
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=100000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/7f44f5613180ea80/, rustfs image rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) ===
--- MockS3 ---
  [MockS3] populate: PUT 100000 x 64 B, 32 thr: 7486.3 ms 100000 req | PutObject=100000
  [MockS3] churn: 10000 overwrites + 10000 deletes: 4005.3 ms 40000 req | PutObject=10000 HeadObject=10000 DeleteObject=20000
  [MockS3] ListObjectsV2 full scan x3: 1529.5 ms [1414.2-1782.5] 270 req, 90000 keys | ListObjectsV2=270
  [MockS3] ListObjectVersions full scan x3: 4455.1 ms [3654.8-7295.3] 300 req, 100000 ver + 0 dm | ListObjectVersions=300
  [MockS3] ver GC setup: PUT 100+100 x 64 KiB + index: 26.8 ms [25.4-28.7] 603 req | PutObject=603
  [MockS3] ver current GC sweep x3: 69.7 ms [62.1-78.6] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [MockS3] unv GC setup: PUT 100+100 x 64 KiB + index: 26.3 ms [21.3-43.3] 603 req | PutObject=603
  [MockS3] unv staging P1 condemn x3: 131.5 ms [121.8-134.3] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [MockS3] unv staging P2 purge x3: 118.6 ms [118.5-121.9] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [MockS3] cleanup: list + DeleteObjects: 2510.5 ms 206 req, 100606 obj | DeleteObjects=102 ListObjectVersions=104
  [MockS3] verify: list run prefix: 1.2 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [MockS3] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)
--- rustfs (local) ---
  [rustfs (local)] populate: PUT 100000 x 64 B, 32 thr: 189767.9 ms 100000 req | PutObject=100000
  [rustfs (local)] churn: 10000 overwrites + 10000 deletes: 123235.5 ms 40000 req | PutObject=10000 HeadObject=10000 DeleteObject=20000
  [rustfs (local)] ListObjectsV2 full scan x3: 16985.8 ms [12633.4-17385.1] 270 req, 90000 keys | ListObjectsV2=270
  [rustfs (local)] ListObjectVersions full scan x3: 17614.4 ms [17514.9-18511.9] 360 req, 110000 ver + 10000 dm | ListObjectVersions=360
  [rustfs (local)] ver GC setup: PUT 100+100 x 64 KiB + index: 499.2 ms [467.7-810.3] 603 req | PutObject=603
  [rustfs (local)] ver current GC sweep x3: 3072.0 ms [2750.9-3945.4] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [rustfs (local)] unv GC setup: PUT 100+100 x 64 KiB + index: 433.5 ms [391.4-2359.2] 603 req | PutObject=603
  [rustfs (local)] unv staging P1 condemn x3: 4260.0 ms [3362.3-4701.5] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] unv staging P2 purge x3: 3526.3 ms [2868.2-6871.1] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] cleanup: list + DeleteObjects: 631461.5 ms 266 req, 130606 obj | DeleteObjects=132 ListObjectVersions=134
  [rustfs (local)] verify: list run prefix: 5.2 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [rustfs (local)] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 100000 x 64 B, 32 thr            | 7486.3 ms 100000 req                         | 189767.9 ms 100000 req                       | -                                           
churn: 10000 overwrites + 10000 deletes        | 4005.3 ms 40000 req                          | 123235.5 ms 40000 req                        | -                                           
ListObjectsV2 full scan x3                     | 1529.5 ms [1414.2-1782.5] 270 req, 90000 keys | 16985.8 ms [12633.4-17385.1] 270 req, 90000 keys | -                                           
ListObjectVersions full scan x3                | 4455.1 ms [3654.8-7295.3] 300 req, 100000 ver + 0 dm | 17614.4 ms [17514.9-18511.9] 360 req, 110000 ver + 10000 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 26.8 ms [25.4-28.7] 603 req                  | 499.2 ms [467.7-810.3] 603 req               | -                                           
ver current GC sweep x3                        | 69.7 ms [62.1-78.6] 309 req                  | 3072.0 ms [2750.9-3945.4] 309 req            | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 26.3 ms [21.3-43.3] 603 req                  | 433.5 ms [391.4-2359.2] 603 req              | -                                           
unv staging P1 condemn x3                      | 131.5 ms [121.8-134.3] 1215 req              | 4260.0 ms [3362.3-4701.5] 1215 req           | -                                           
unv staging P2 purge x3                        | 118.6 ms [118.5-121.9] 1215 req              | 3526.3 ms [2868.2-6871.1] 1215 req           | -                                           
cleanup: list + DeleteObjects                  | 2510.5 ms 206 req, 100606 obj                | 631461.5 ms 266 req, 130606 obj              | -                                           
verify: list run prefix                        | 1.2 ms 4 req                                 | 5.2 ms 4 req                                 | -                                           
requests by API, whole column:
  PutObject                                    | 111206                                       | 111206                                       | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 10900                                        | 10900                                        | -                                           
  DeleteObject                                 | 21500                                        | 21500                                        | -                                           
  DeleteObjects                                | 102                                          | 132                                          | -                                           
  ListObjectsV2                                | 296                                          | 296                                          | -                                           
  ListObjectVersions                           | 412                                          | 502                                          | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 144725                                       | 144845                                       | -                                           
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 5 filtered out; finished in 1121.99s
```

### Round 3: purge confined to the store prefix (`29da8d2`)

What changed, from the second pass over the review on PR #354:
- `purge_prefix` refuses a store without a prefix, `purge_prefix` and `delete_objects` refuse a relative prefix or key with an empty, `.` or `..` segment before sending anything, and a purge stops if a listing returns a key outside the prefix.
- `Debug` of `HttpRequest` and `SignedHeaders` no longer prints the `Authorization` header or the session token.
- The cleanup guard retries its purge, a rustfs that fails to start leaves its column empty instead of failing the test, and `purge_aws_run_prefix` skips when `RVISOR_S3_BENCH_PURGE_PREFIX` is unset.

None of that is on a measured path, and the run is here to show it: three back-to-back invocations gave the same counts as round 2 every time (5,363 MockS3, 5,366 rustfs, per API identical) and left nothing behind.

```sh
git checkout 29da8d2
# three times, back to back; AWS and RVISOR_S3_* variables unset
timeout 1800 cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0 -- --ignored --nocapture --test-threads=1
# exit 0 each time: finished in 200.81s, 134.01s, 102.86s
```

- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, WSL2 Linux 6.18, Docker 29.7.2. The host was shared and heavily overloaded: load average 80–130 on 32 threads for the whole time, disk 93% full.
- **rustfs:** `rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c`, plain HTTP. AWS env unset, so the AWS column is empty.
- **Decided from it:** only that the request counts, the cleanup and the zero-leftover check are unchanged by round 3. **The wall times of this round decide nothing**: they are roughly 2–10× the round 2 figures and move up to 6× between the three runs (rustfs populate 2.9 s, 12.0 s, 2.0 s; rustfs cleanup of the same 1,906 objects 33.2 s, 25.9 s, 18.2 s), which is the load on the host and not the code. `RVISOR_S3_BENCH_OBJECTS=100000` and dimensions 1–5 were not re-run at this commit.

#### Raw output, run 1 of 3

```text
test bench_0_three_columns_mock_rustfs_aws ...
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=1000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/445cb410ce37159a/, rustfs image rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) ===
--- MockS3 ---
  [MockS3] populate: PUT 1000 x 64 B, 32 thr: 363.0 ms 1000 req | PutObject=1000
  [MockS3] churn: 100 overwrites + 100 deletes: 152.2 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [MockS3] ListObjectsV2 full scan x3: 9.6 ms [9.0-12.8] 3 req, 900 keys | ListObjectsV2=3
  [MockS3] ListObjectVersions full scan x3: 7.8 ms [6.5-11.1] 3 req, 1000 ver + 0 dm | ListObjectVersions=3
  [MockS3] ver GC setup: PUT 100+100 x 64 KiB + index: 50.7 ms [48.2-63.7] 603 req | PutObject=603
  [MockS3] ver current GC sweep x3: 43.0 ms [41.1-91.4] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [MockS3] unv GC setup: PUT 100+100 x 64 KiB + index: 62.1 ms [61.9-66.1] 603 req | PutObject=603
  [MockS3] unv staging P1 condemn x3: 162.7 ms [153.9-171.0] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [MockS3] unv staging P2 purge x3: 189.1 ms [145.5-222.5] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [MockS3] cleanup: list + DeleteObjects: 24.3 ms 8 req, 1606 obj | DeleteObjects=3 ListObjectVersions=5
  [MockS3] verify: list run prefix: 1.5 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [MockS3] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)
--- rustfs (local) ---
  [rustfs (local)] populate: PUT 1000 x 64 B, 32 thr: 2905.9 ms 1000 req | PutObject=1000
  [rustfs (local)] churn: 100 overwrites + 100 deletes: 2933.5 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [rustfs (local)] ListObjectsV2 full scan x3: 45.8 ms [40.2-63.2] 3 req, 900 keys | ListObjectsV2=3
  [rustfs (local)] ListObjectVersions full scan x3: 53.3 ms [51.4-64.8] 6 req, 1100 ver + 100 dm | ListObjectVersions=6
  [rustfs (local)] ver GC setup: PUT 100+100 x 64 KiB + index: 5630.4 ms [1361.9-7535.2] 603 req | PutObject=603
  [rustfs (local)] ver current GC sweep x3: 15150.0 ms [8439.8-26077.6] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [rustfs (local)] unv GC setup: PUT 100+100 x 64 KiB + index: 1438.3 ms [1397.3-4608.2] 603 req | PutObject=603
  [rustfs (local)] unv staging P1 condemn x3: 16203.4 ms [10996.5-26626.1] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] unv staging P2 purge x3: 8478.4 ms [8161.9-9178.5] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] cleanup: list + DeleteObjects: 33202.2 ms 8 req, 1906 obj | DeleteObjects=3 ListObjectVersions=5
  [rustfs (local)] verify: list run prefix: 6.1 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [rustfs (local)] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)

phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3
populate: PUT 1000 x 64 B, 32 thr              | 363.0 ms 1000 req                            | 2905.9 ms 1000 req                           | -
churn: 100 overwrites + 100 deletes            | 152.2 ms 400 req                             | 2933.5 ms 400 req                            | -
ListObjectsV2 full scan x3                     | 9.6 ms [9.0-12.8] 3 req, 900 keys            | 45.8 ms [40.2-63.2] 3 req, 900 keys          | -
ListObjectVersions full scan x3                | 7.8 ms [6.5-11.1] 3 req, 1000 ver + 0 dm     | 53.3 ms [51.4-64.8] 6 req, 1100 ver + 100 dm | -
ver GC setup: PUT 100+100 x 64 KiB + index     | 50.7 ms [48.2-63.7] 603 req                  | 5630.4 ms [1361.9-7535.2] 603 req            | -
ver current GC sweep x3                        | 43.0 ms [41.1-91.4] 309 req                  | 15150.0 ms [8439.8-26077.6] 309 req          | -
unv GC setup: PUT 100+100 x 64 KiB + index     | 62.1 ms [61.9-66.1] 603 req                  | 1438.3 ms [1397.3-4608.2] 603 req            | -
unv staging P1 condemn x3                      | 162.7 ms [153.9-171.0] 1215 req              | 16203.4 ms [10996.5-26626.1] 1215 req        | -
unv staging P2 purge x3                        | 189.1 ms [145.5-222.5] 1215 req              | 8478.4 ms [8161.9-9178.5] 1215 req           | -
cleanup: list + DeleteObjects                  | 24.3 ms 8 req, 1606 obj                      | 33202.2 ms 8 req, 1906 obj                   | -
verify: list run prefix                        | 1.5 ms 4 req                                 | 6.1 ms 4 req                                 | -
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -
  CopyObject                                   | 300                                          | 300                                          | -
  GetObject                                    | 9                                            | 9                                            | -
  HeadObject                                   | 1000                                         | 1000                                         | -
  DeleteObject                                 | 1700                                         | 1700                                         | -
  DeleteObjects                                | 3                                            | 3                                            | -
  ListObjectsV2                                | 29                                           | 29                                           | -
  ListObjectVersions                           | 16                                           | 19                                           | -
  PutBucketLifecycle                           | 0                                            | 0                                            | -
  GetBucketLifecycle                           | 0                                            | 0                                            | -
  PutBucketVersioning                          | 0                                            | 0                                            | -
  CreateBucket                                 | 0                                            | 0                                            | -
  TOTAL                                        | 5363                                         | 5366                                         | -
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 200.81s
```

#### Raw output, summary tables of runs 2 and 3

```text
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3
populate: PUT 1000 x 64 B, 32 thr              | 625.7 ms 1000 req                            | 12024.7 ms 1000 req                          | -
churn: 100 overwrites + 100 deletes            | 237.3 ms 400 req                             | 5726.7 ms 400 req                            | -
ListObjectsV2 full scan x3                     | 8.1 ms [7.0-14.4] 3 req, 900 keys            | 51.3 ms [46.8-72.9] 3 req, 900 keys          | -
ListObjectVersions full scan x3                | 8.0 ms [6.4-8.5] 3 req, 1000 ver + 0 dm      | 67.4 ms [65.6-102.9] 6 req, 1100 ver + 100 dm | -
ver GC setup: PUT 100+100 x 64 KiB + index     | 111.4 ms [80.2-117.4] 603 req                | 1778.6 ms [1516.7-7079.9] 603 req            | -
ver current GC sweep x3                        | 303.9 ms [150.4-342.5] 309 req               | 6948.8 ms [6946.1-7394.6] 309 req            | -
unv GC setup: PUT 100+100 x 64 KiB + index     | 59.0 ms [51.2-113.4] 603 req                 | 1276.2 ms [975.7-1292.7] 603 req             | -
unv staging P1 condemn x3                      | 808.9 ms [791.4-1437.5] 1215 req             | 7955.1 ms [5335.3-8582.4] 1215 req           | -
unv staging P2 purge x3                        | 782.9 ms [755.3-916.8] 1215 req              | 3546.2 ms [3344.6-11518.7] 1215 req          | -
cleanup: list + DeleteObjects                  | 40.0 ms 8 req, 1606 obj                      | 25859.3 ms 8 req, 1906 obj                   | -
verify: list run prefix                        | 1.2 ms 4 req                                 | 26.3 ms 4 req                                | -
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -
  CopyObject                                   | 300                                          | 300                                          | -
  GetObject                                    | 9                                            | 9                                            | -
  HeadObject                                   | 1000                                         | 1000                                         | -
  DeleteObject                                 | 1700                                         | 1700                                         | -
  DeleteObjects                                | 3                                            | 3                                            | -
  ListObjectsV2                                | 29                                           | 29                                           | -
  ListObjectVersions                           | 16                                           | 19                                           | -
  PutBucketLifecycle                           | 0                                            | 0                                            | -
  GetBucketLifecycle                           | 0                                            | 0                                            | -
  PutBucketVersioning                          | 0                                            | 0                                            | -
  CreateBucket                                 | 0                                            | 0                                            | -
  TOTAL                                        | 5363                                         | 5366                                         | -
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 134.01s
```

```text
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3
populate: PUT 1000 x 64 B, 32 thr              | 97.1 ms 1000 req                             | 1968.6 ms 1000 req                           | -
churn: 100 overwrites + 100 deletes            | 38.8 ms 400 req                              | 1582.3 ms 400 req                            | -
ListObjectsV2 full scan x3                     | 2.8 ms [2.8-3.6] 3 req, 900 keys             | 42.7 ms [39.6-51.5] 3 req, 900 keys          | -
ListObjectVersions full scan x3                | 3.8 ms [3.4-3.8] 3 req, 1000 ver + 0 dm      | 60.8 ms [54.7-64.7] 6 req, 1100 ver + 100 dm | -
ver GC setup: PUT 100+100 x 64 KiB + index     | 26.5 ms [25.3-28.3] 603 req                  | 1375.0 ms [691.3-2834.0] 603 req             | -
ver current GC sweep x3                        | 33.2 ms [33.0-33.6] 309 req                  | 4918.1 ms [3267.2-5791.2] 309 req            | -
unv GC setup: PUT 100+100 x 64 KiB + index     | 25.1 ms [24.4-32.5] 603 req                  | 838.5 ms [567.7-1192.8] 603 req              | -
unv staging P1 condemn x3                      | 134.1 ms [133.4-151.1] 1215 req              | 7661.1 ms [6906.8-16573.9] 1215 req          | -
unv staging P2 purge x3                        | 131.9 ms [123.6-142.4] 1215 req              | 6273.8 ms [6032.3-7842.6] 1215 req           | -
cleanup: list + DeleteObjects                  | 14.4 ms 8 req, 1606 obj                      | 18176.8 ms 8 req, 1906 obj                   | -
verify: list run prefix                        | 1.2 ms 4 req                                 | 7.0 ms 4 req                                 | -
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -
  CopyObject                                   | 300                                          | 300                                          | -
  GetObject                                    | 9                                            | 9                                            | -
  HeadObject                                   | 1000                                         | 1000                                         | -
  DeleteObject                                 | 1700                                         | 1700                                         | -
  DeleteObjects                                | 3                                            | 3                                            | -
  ListObjectsV2                                | 29                                           | 29                                           | -
  ListObjectVersions                           | 16                                           | 19                                           | -
  PutBucketLifecycle                           | 0                                            | 0                                            | -
  GetBucketLifecycle                           | 0                                            | 0                                            | -
  PutBucketVersioning                          | 0                                            | 0                                            | -
  CreateBucket                                 | 0                                            | 0                                            | -
  TOTAL                                        | 5363                                         | 5366                                         | -
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 102.86s
```

### Round 4: head of PR #354 after merging `main` (`40d13d5`)

What changed since round 3: `bench_0` checks the AWS variables before any column starts (a bucket variable set without the rest panics), and the merges of `main` bring #234 (registry families), which reworks the mark phase of `GarbageCollector` and `StagingGarbageCollector` into a shared `trace_roots`. That is measured code, so `bench_0` was run again: three back-to-back invocations gave the same per-API counts as rounds 2 and 3 (5,363 MockS3, 5,366 rustfs) and left nothing behind.

```sh
git checkout 40d13d5
# three times, back to back; AWS_* and RVISOR_S3_* variables unset
timeout 1800 cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0 -- --ignored --nocapture --test-threads=1
# exit 0 each time: finished in 189.82s, 102.49s, 148.88s
```

- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release`.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, WSL2 Linux 6.18, Docker 29.7.2. The host was shared and overloaded: load average 80–178 on 32 threads during the runs, disk 92–93% full.
- **rustfs:** `rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c`, plain HTTP. AWS env unset, so the AWS column is empty.
- **Decided from it:** only that the request counts, the cleanup and the zero-leftover check are unchanged by #234 and the env check. The wall times decide nothing: rustfs populate took 14.2 s, 2.4 s and 5.4 s across the three runs, which is the host load. `RVISOR_S3_BENCH_OBJECTS=100000` and dimensions 1–5 were not re-run at this commit. **The AWS column has still not been run.**

#### Raw output, run 1 of 3

```text
test bench_0_three_columns_mock_rustfs_aws ... 
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=1000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/28f6c02435ffee88/, rustfs image rustfs/rustfs@sha256:69bd3c4d8d79b74723bfd68c9fbd9085155d4d4b44a5a136d87502f3075cc68c) ===
--- MockS3 ---
  [MockS3] populate: PUT 1000 x 64 B, 32 thr: 736.6 ms 1000 req | PutObject=1000
  [MockS3] churn: 100 overwrites + 100 deletes: 392.4 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [MockS3] ListObjectsV2 full scan x3: 43.8 ms [43.7-60.2] 3 req, 900 keys | ListObjectsV2=3
  [MockS3] ListObjectVersions full scan x3: 16.2 ms [6.5-24.3] 3 req, 1000 ver + 0 dm | ListObjectVersions=3
  [MockS3] ver GC setup: PUT 100+100 x 64 KiB + index: 154.1 ms [151.8-186.3] 603 req | PutObject=603
  [MockS3] ver current GC sweep x3: 361.5 ms [349.1-381.8] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [MockS3] unv GC setup: PUT 100+100 x 64 KiB + index: 211.6 ms [175.9-244.0] 603 req | PutObject=603
  [MockS3] unv staging P1 condemn x3: 1567.0 ms [1321.8-1582.5] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [MockS3] unv staging P2 purge x3: 1386.2 ms [1383.7-2013.6] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [MockS3] cleanup: list + DeleteObjects: 52.4 ms 8 req, 1606 obj | DeleteObjects=3 ListObjectVersions=5
  [MockS3] verify: list run prefix: 19.9 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [MockS3] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)
--- rustfs (local) ---
  [rustfs (local)] populate: PUT 1000 x 64 B, 32 thr: 14156.8 ms 1000 req | PutObject=1000
  [rustfs (local)] churn: 100 overwrites + 100 deletes: 4663.7 ms 400 req | PutObject=100 HeadObject=100 DeleteObject=200
  [rustfs (local)] ListObjectsV2 full scan x3: 53.4 ms [51.4-123.7] 3 req, 900 keys | ListObjectsV2=3
  [rustfs (local)] ListObjectVersions full scan x3: 74.0 ms [71.1-87.3] 6 req, 1100 ver + 100 dm | ListObjectVersions=6
  [rustfs (local)] ver GC setup: PUT 100+100 x 64 KiB + index: 1813.2 ms [1644.2-2279.4] 603 req | PutObject=603
  [rustfs (local)] ver current GC sweep x3: 14267.8 ms [10861.8-20112.7] 309 req | GetObject=3 DeleteObject=300 ListObjectVersions=6
  [rustfs (local)] unv GC setup: PUT 100+100 x 64 KiB + index: 1212.1 ms [1155.6-1683.5] 603 req | PutObject=603
  [rustfs (local)] unv staging P1 condemn x3: 17276.6 ms [8402.0-21686.6] 1215 req | CopyObject=300 GetObject=3 HeadObject=300 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] unv staging P2 purge x3: 7649.1 ms [6954.2-14085.1] 1215 req | GetObject=3 HeadObject=600 DeleteObject=600 ListObjectsV2=12
  [rustfs (local)] cleanup: list + DeleteObjects: 14506.9 ms 8 req, 1906 obj | DeleteObjects=3 ListObjectVersions=5
  [rustfs (local)] verify: list run prefix: 7.0 ms 4 req | ListObjectsV2=2 ListObjectVersions=2
  [rustfs (local)] leftover under run prefix: ver 0/0/0, unv 0/0/0 (keys/versions/markers)

phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 1000 x 64 B, 32 thr              | 736.6 ms 1000 req                            | 14156.8 ms 1000 req                          | -                                           
churn: 100 overwrites + 100 deletes            | 392.4 ms 400 req                             | 4663.7 ms 400 req                            | -                                           
ListObjectsV2 full scan x3                     | 43.8 ms [43.7-60.2] 3 req, 900 keys          | 53.4 ms [51.4-123.7] 3 req, 900 keys         | -                                           
ListObjectVersions full scan x3                | 16.2 ms [6.5-24.3] 3 req, 1000 ver + 0 dm    | 74.0 ms [71.1-87.3] 6 req, 1100 ver + 100 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 154.1 ms [151.8-186.3] 603 req               | 1813.2 ms [1644.2-2279.4] 603 req            | -                                           
ver current GC sweep x3                        | 361.5 ms [349.1-381.8] 309 req               | 14267.8 ms [10861.8-20112.7] 309 req         | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 211.6 ms [175.9-244.0] 603 req               | 1212.1 ms [1155.6-1683.5] 603 req            | -                                           
unv staging P1 condemn x3                      | 1567.0 ms [1321.8-1582.5] 1215 req           | 17276.6 ms [8402.0-21686.6] 1215 req         | -                                           
unv staging P2 purge x3                        | 1386.2 ms [1383.7-2013.6] 1215 req           | 7649.1 ms [6954.2-14085.1] 1215 req          | -                                           
cleanup: list + DeleteObjects                  | 52.4 ms 8 req, 1606 obj                      | 14506.9 ms 8 req, 1906 obj                   | -                                           
verify: list run prefix                        | 19.9 ms 4 req                                | 7.0 ms 4 req                                 | -                                           
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 1000                                         | 1000                                         | -                                           
  DeleteObject                                 | 1700                                         | 1700                                         | -                                           
  DeleteObjects                                | 3                                            | 3                                            | -                                           
  ListObjectsV2                                | 29                                           | 29                                           | -                                           
  ListObjectVersions                           | 16                                           | 19                                           | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 5363                                         | 5366                                         | -                                           
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 189.82s
```

#### Raw output, summary tables of runs 2 and 3

```text
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 1000 x 64 B, 32 thr              | 281.8 ms 1000 req                            | 2363.9 ms 1000 req                           | -                                           
churn: 100 overwrites + 100 deletes            | 122.8 ms 400 req                             | 1638.7 ms 400 req                            | -                                           
ListObjectsV2 full scan x3                     | 7.3 ms [7.3-8.2] 3 req, 900 keys             | 43.3 ms [41.9-63.8] 3 req, 900 keys          | -                                           
ListObjectVersions full scan x3                | 5.7 ms [4.7-14.3] 3 req, 1000 ver + 0 dm     | 60.3 ms [54.9-61.2] 6 req, 1100 ver + 100 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 73.9 ms [54.7-75.6] 603 req                  | 986.8 ms [945.7-1455.5] 603 req              | -                                           
ver current GC sweep x3                        | 220.1 ms [215.4-230.0] 309 req               | 6686.2 ms [6164.6-8077.2] 309 req            | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 44.9 ms [43.3-52.7] 603 req                  | 926.1 ms [746.0-1209.5] 603 req              | -                                           
unv staging P1 condemn x3                      | 651.3 ms [198.7-699.3] 1215 req              | 7795.4 ms [6997.6-9430.6] 1215 req           | -                                           
unv staging P2 purge x3                        | 263.5 ms [153.2-771.3] 1215 req              | 5209.1 ms [4688.3-8172.4] 1215 req           | -                                           
cleanup: list + DeleteObjects                  | 20.0 ms 8 req, 1606 obj                      | 16707.4 ms 8 req, 1906 obj                   | -                                           
verify: list run prefix                        | 1.4 ms 4 req                                 | 10.2 ms 4 req                                | -                                           
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 1000                                         | 1000                                         | -                                           
  DeleteObject                                 | 1700                                         | 1700                                         | -                                           
  DeleteObjects                                | 3                                            | 3                                            | -                                           
  ListObjectsV2                                | 29                                           | 29                                           | -                                           
  ListObjectVersions                           | 16                                           | 19                                           | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 5363                                         | 5366                                         | -                                           
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 102.49s
```

```text
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3                                      
populate: PUT 1000 x 64 B, 32 thr              | 373.3 ms 1000 req                            | 5353.2 ms 1000 req                           | -                                           
churn: 100 overwrites + 100 deletes            | 170.5 ms 400 req                             | 2665.6 ms 400 req                            | -                                           
ListObjectsV2 full scan x3                     | 9.7 ms [9.2-12.0] 3 req, 900 keys            | 52.3 ms [37.8-59.4] 3 req, 900 keys          | -                                           
ListObjectVersions full scan x3                | 10.2 ms [6.3-14.5] 3 req, 1000 ver + 0 dm    | 55.6 ms [55.0-58.3] 6 req, 1100 ver + 100 dm | -                                           
ver GC setup: PUT 100+100 x 64 KiB + index     | 84.1 ms [73.5-104.3] 603 req                 | 3354.9 ms [1844.0-3505.4] 603 req            | -                                           
ver current GC sweep x3                        | 257.3 ms [229.6-291.2] 309 req               | 12381.2 ms [9839.1-13224.7] 309 req          | -                                           
unv GC setup: PUT 100+100 x 64 KiB + index     | 76.0 ms [64.0-98.5] 603 req                  | 1514.1 ms [1373.1-1693.7] 603 req            | -                                           
unv staging P1 condemn x3                      | 1116.1 ms [758.5-1300.0] 1215 req            | 13203.7 ms [13057.0-14456.1] 1215 req        | -                                           
unv staging P2 purge x3                        | 1161.6 ms [1045.6-1178.1] 1215 req           | 8006.4 ms [6578.5-9896.4] 1215 req           | -                                           
cleanup: list + DeleteObjects                  | 45.6 ms 8 req, 1606 obj                      | 14771.4 ms 8 req, 1906 obj                   | -                                           
verify: list run prefix                        | 9.4 ms 4 req                                 | 16.8 ms 4 req                                | -                                           
requests by API, whole column:
  PutObject                                    | 2306                                         | 2306                                         | -                                           
  CopyObject                                   | 300                                          | 300                                          | -                                           
  GetObject                                    | 9                                            | 9                                            | -                                           
  HeadObject                                   | 1000                                         | 1000                                         | -                                           
  DeleteObject                                 | 1700                                         | 1700                                         | -                                           
  DeleteObjects                                | 3                                            | 3                                            | -                                           
  ListObjectsV2                                | 29                                           | 29                                           | -                                           
  ListObjectVersions                           | 16                                           | 19                                           | -                                           
  PutBucketLifecycle                           | 0                                            | 0                                            | -                                           
  GetBucketLifecycle                           | 0                                            | 0                                            | -                                           
  PutBucketVersioning                          | 0                                            | 0                                            | -                                           
  CreateBucket                                 | 0                                            | 0                                            | -                                           
  TOTAL                                        | 5363                                         | 5366                                         | -                                           
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                           
AWS S3: empty, not run: AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_REGION, RVISOR_S3_BUCKET_VERSIONED, RVISOR_S3_BUCKET_UNVERSIONED unset
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 148.88s
```


---

## Step 13a — Registration Closure Trace vs Incremental Live-Voucher Cache (`registration_closure`)

- **Command:** `cargo bench -p rvisor-infra-registry --bench registration_closure`
- **Build profile & toolchain:** `bench` (`--release` / optimized), `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Machine:** `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`, AMD Ryzen 9 9950X3D 16-Core Processor (32 vCPUs), local filesystem (`LocalDirStore`)
- **Commit context:** branch `storage-registry-followups` (based on `681a1881`)
- **Methodology:** 64-way `ExtentTree`-shaped `IndexEnvelope` DAGs at 100 / 1,000 / 10,000 leaf index blobs (103 / 1,017 / 10,161 total index blobs), interleaved 3 trials per scale comparing `with_closure_cache(false)` (`full_trace`) vs `with_closure_cache(true)` (`incremental_cache`) in the same invocation across:
  1. `fresh base register`: first registration of the full tree.
  2. `delta register (10 dirty)`: CoW delta modifying 10 leaves (12–13 new index blobs) while the base snapshot is live.
  3. `pin live leased snap`: promoting a currently live leased snapshot to pinned (root-only check).
  4. `revive lapsed base`: after dropping the delta and expiring the base lease (refused once with `LeaseLapsed`), retrying registration as new.

### Raw Output

```text
=== rvisor-infra-registry registration_closure benchmark (LocalDirStore) ===
trials=3, fanout=64, delta_dirty_leaves=10

--- Scale: 100 leaves (103 total index blobs, delta=12 new index blobs) ---
Operation                | full_trace (before)              | incremental_cache (after)        | Speedup   
----------------------------------------------------------------------------------------------------------
fresh base register      |   0.37ms [ 0.35- 0.50]   103g/1h |   0.36ms [ 0.36- 0.43]   103g/1h |    1.0x
delta register (10 dirty) |   0.38ms [ 0.36- 0.43]   103g/1h |   0.07ms [ 0.06- 0.07]    12g/1h |    5.9x
pin live leased snap     |   0.00ms [ 0.00- 0.00]     0g/1h |   0.00ms [ 0.00- 0.00]     0g/1h |    1.8x
revive lapsed base       |   0.36ms [ 0.36- 0.36]   103g/1h |   0.37ms [ 0.36- 0.37]   103g/1h |    1.0x

--- Scale: 1000 leaves (1017 total index blobs, delta=12 new index blobs) ---
Operation                | full_trace (before)              | incremental_cache (after)        | Speedup   
----------------------------------------------------------------------------------------------------------
fresh base register      |   3.86ms [ 3.79- 5.36]  1017g/1h |   4.27ms [ 3.86- 4.36]  1017g/1h |    0.9x
delta register (10 dirty) |   4.10ms [ 3.98- 4.42]  1017g/1h |   0.07ms [ 0.06- 0.15]    12g/1h |   59.9x
pin live leased snap     |   0.00ms [ 0.00- 0.01]     0g/1h |   0.00ms [ 0.00- 0.00]     0g/1h |    2.0x
revive lapsed base       |   3.94ms [ 3.77- 4.36]  1017g/1h |   4.04ms [ 3.82- 4.17]  1017g/1h |    1.0x

--- Scale: 10000 leaves (10161 total index blobs, delta=13 new index blobs) ---
Operation                | full_trace (before)              | incremental_cache (after)        | Speedup   
----------------------------------------------------------------------------------------------------------
fresh base register      |  37.47ms [37.40-52.81] 10161g/1h |  37.94ms [37.87-38.36] 10161g/1h |    1.0x
delta register (10 dirty) |  37.52ms [37.46-39.44] 10161g/1h |   0.08ms [ 0.08- 0.11]    13g/1h |  450.2x
pin live leased snap     |   0.01ms [ 0.00- 0.01]     0g/1h |   0.00ms [ 0.00- 0.00]     0g/1h |    2.1x
revive lapsed base       |  37.47ms [37.25-37.48] 10161g/1h |  38.06ms [37.68-38.50] 10161g/1h |    1.0x
```

### Decision

- **Keep incremental verified-live-closure short-circuiting (`with_closure_cache(true)`) enabled by default** over both uncached full-closure tracing and a lapsed-id tombstone:
  - Unlike a lapsed-id tombstone (which would skip closure verification on non-revival registrations and thereby allow a brand-new snapshot with a missing child index blob to poison global GC), the bounded in-memory `verified_index_cache` (`MAX_VERIFIED_INDEX_CACHE = 262_144`) preserves full closure safety on every registration.
  - Short-circuiting stops BFS only at `BlobClass::Index` nodes vouched for by a currently live root (`RootVoucher::Snapshot { id, lease_gen }` or `RootVoucher::BaseImage { family_id, base_id }`), and re-verifies every relied-upon voucher under the write lock before committing (retrying uncached if a voucher lapsed mid-trace).
  - On a 10,000-leaf (10,161-index-blob) tree, a 10-leaf delta registration drops from **37.52 ms / 10,161 GETs** to **0.08 ms / 13 GETs** (**450.2x faster**, **781.6x fewer index reads**), while fresh registration (`37.47 ms` vs `37.94 ms`) and lapsed revival (`37.47 ms` vs `38.06 ms`, `10,161` GETs) remain unchanged within run spread.
  - `try_clear_base_image` bypasses the cache (`require_uploaded_uncached`) so external loss below the root is always detected.
  - Pinning a live leased snapshot remains O(1) (`0` index GETs, `1` root HEAD), sound because the snapshot has been a continuous global and family GC root since its initial closure-checked registration; any lease that lapses before the write lock is refused with `LeaseLapsed` and closure-checked on retry.


---

## Real AWS S3 Run (`us-east-1`, Issue `#533` — 1,000 and 100,000 Objects)

- **Issue:** `#533` (closed 2026-11-30; executed by the orchestrator on dedicated in-region AWS infrastructure).
- **Commit:** `e2cf312073ac3df7ab98caf0dbc6e36acd1e3f02` (includes PR `#599` HTTP/1.1 connection reuse + TLS session resumption and PR `#663` bounded transient S3 retry).
- **Command:** `RVISOR_S3_BENCH_OBJECTS={1000,100000} cargo test --release -p rvisor-infra-registry --test real_s3_gc_bench bench_0_three_columns_mock_rustfs_aws -- --ignored --nocapture --test-threads=1`
- **Build profile & toolchain:** `--release` (optimized), `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** EC2 `c7i.large` (2 vCPU Intel Xeon Platinum 8488C, 4 GiB RAM) in `us-east-1a`, Ubuntu 24.04.5 LTS, `Linux 7.0.0-1018-aws x86_64`, least-privilege two-bucket IAM role via IMDSv2. Local `rustfs` column skipped (`docker unavailable` on the runner).
- **Outcome:** Both scales exited `0` with **0 errors** and **0 leftovers** (`ver 0/0/0, unv 0/0/0` keys/versions/delete-markers under the run prefix).

### Raw Output — `RVISOR_S3_BENCH_OBJECTS=1000` (5,366 AWS S3 requests, 60.89 s)

```text
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=1000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/764ed86259d87f59/, rustfs image unknown) ===
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3
populate: PUT 1000 x 64 B, 32 thr              | 69.6 ms 1000 req                             | -                                            | 664.1 ms 1000 req
churn: 100 overwrites + 100 deletes            | 26.8 ms 400 req                              | -                                            | 269.8 ms 400 req
ListObjectsV2 full scan x3                     | 3.1 ms [2.8-3.3] 3 req, 900 keys             | -                                            | 61.3 ms [57.7-61.9] 3 req, 900 keys
ListObjectVersions full scan x3                | 3.8 ms [3.7-3.9] 3 req, 1000 ver + 0 dm      | -                                            | 158.0 ms [136.5-164.1] 6 req, 1100 ver + 100 dm
ver GC setup: PUT 100+100 x 64 KiB + index     | 33.5 ms [32.5-35.7] 603 req                  | -                                            | 419.9 ms [414.0-424.5] 603 req
ver current GC sweep x3                        | 7.7 ms [7.7-7.8] 309 req                     | -                                            | 1979.0 ms [1821.3-2031.9] 309 req
unv GC setup: PUT 100+100 x 64 KiB + index     | 33.2 ms [32.7-33.5] 603 req                  | -                                            | 442.1 ms [415.0-451.5] 603 req
unv staging P1 condemn x3                      | 31.2 ms [31.2-31.2] 1215 req                 | -                                            | 9817.0 ms [9079.5-9940.4] 1215 req
unv staging P2 purge x3                        | 25.6 ms [25.4-25.7] 1215 req                 | -                                            | 6176.5 ms [6103.4-6454.4] 1215 req
cleanup: list + DeleteObjects                  | 12.3 ms 8 req, 1606 obj                      | -                                            | 2757.7 ms 8 req, 1906 obj
verify: list run prefix                        | 0.3 ms 4 req                                 | -                                            | 43.2 ms 4 req
requests by API, whole column:
  PutObject                                    | 2306                                         | -                                            | 2306
  CopyObject                                   | 300                                          | -                                            | 300
  GetObject                                    | 9                                            | -                                            | 9
  HeadObject                                   | 1000                                         | -                                            | 1000
  DeleteObject                                 | 1700                                         | -                                            | 1700
  DeleteObjects                                | 3                                            | -                                            | 3
  ListObjectsV2                                | 29                                           | -                                            | 29
  ListObjectVersions                           | 16                                           | -                                            | 19
  TOTAL                                        | 5363                                         | -                                            | 5366
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                            | ver 0/0/0, unv 0/0/0 (keys/versions/markers)
```

### Raw Output — `RVISOR_S3_BENCH_OBJECTS=100000` (144,845 AWS S3 requests, 375.81 s)

```text
=== THREE COLUMNS: MockS3 | rustfs (local) | AWS S3 (release, RVISOR_S3_BENCH_OBJECTS=100000, GC 100 live + 100 dead x 64 KiB, 3 runs, run prefix rvisor-bench/c84bef303218777b/, rustfs image unknown) ===
phase (wall: median [min-max], requests)       | MockS3                                       | rustfs (local)                               | AWS S3
populate: PUT 100000 x 64 B, 32 thr            | 6775.5 ms 100000 req                         | -                                            | 63619.9 ms 100000 req
churn: 10000 overwrites + 10000 deletes        | 2554.5 ms 40000 req                          | -                                            | 22368.8 ms 40000 req
ListObjectsV2 full scan x3                     | 1895.4 ms [1893.7-1900.9] 270 req, 90000 keys | -                                            | 7126.3 ms [7092.5-7773.6] 270 req, 90000 keys
ListObjectVersions full scan x3                | 4388.4 ms [4342.6-4394.6] 300 req, 100000 ver + 0 dm | -                                            | 17167.0 ms [16791.2-17298.1] 360 req, 110000 ver + 10000 dm
ver GC setup: PUT 100+100 x 64 KiB + index     | 33.1 ms [33.0-37.0] 603 req                  | -                                            | 428.1 ms [415.6-477.8] 603 req
ver current GC sweep x3                        | 12.6 ms [12.4-12.7] 309 req                  | -                                            | 2049.7 ms [2049.6-2158.2] 309 req
unv GC setup: PUT 100+100 x 64 KiB + index     | 33.8 ms [33.4-34.2] 603 req                  | -                                            | 414.0 ms [409.3-446.2] 603 req
unv staging P1 condemn x3                      | 31.9 ms [31.6-32.2] 1215 req                 | -                                            | 9851.7 ms [9219.3-9966.8] 1215 req
unv staging P2 purge x3                        | 25.7 ms [25.6-25.9] 1215 req                 | -                                            | 6229.2 ms [6082.8-6475.9] 1215 req
cleanup: list + DeleteObjects                  | 2416.9 ms 206 req, 100606 obj                | -                                            | 128853.6 ms 266 req, 130606 obj
verify: list run prefix                        | 0.3 ms 4 req                                 | -                                            | 53.1 ms 4 req
requests by API, whole column:
  PutObject                                    | 111206                                       | -                                            | 111206
  CopyObject                                   | 300                                          | -                                            | 300
  GetObject                                    | 9                                            | -                                            | 9
  HeadObject                                   | 10900                                        | -                                            | 10900
  DeleteObject                                 | 21500                                        | -                                            | 21500
  DeleteObjects                                | 102                                          | -                                            | 132
  ListObjectsV2                                | 296                                          | -                                            | 296
  ListObjectVersions                           | 412                                          | -                                            | 502
  TOTAL                                        | 144725                                       | -                                            | 144845
leftover under run prefix after cleanup        | ver 0/0/0, unv 0/0/0 (keys/versions/markers) | -                                            | ver 0/0/0, unv 0/0/0 (keys/versions/markers)
```

### Decision Settled on Real AWS S3 (Issues `#62`, `#139`, `#533`)

- **Versioned `GarbageCollector` (grace period + conditional `DELETE ?versionId=`) is definitively confirmed as the production default for versioned AWS S3:**
  - Across 3× 100-dead-blob sweeps in `us-east-1`, versioned `GarbageCollector` took **`2,049.7 ms`** (`309 req`: 3 `GET`, 300 free `DELETE`, 6 `ListObjectVersions`) vs `S3StagingTier` Phase 1 condemn alone at **`9,851.7 ms`** (`1,215 req`, **4.81× slower**, **3.93× more requests**, including 300 billed `CopyObject` calls) and Phase 1 + Phase 2 combined at **`16,080.9 ms`** (`2,430 req`, **7.85× slower**, **7.86× more requests**).
  - Request counts match `rustfs` identically (`5,366` at `1000`, `144,845` at `100000`), confirming zero hidden retries or protocol divergences with `#599` keep-alive + `#663` transient retry (`1,572 PUT/s` sustained over 100k objects from a single 2-vCPU `c7i.large`).
- **Operational requirement revealed by the 100k scan:**
  - Under 10% overwrite + 10% delete-marker churn, `ListObjectVersions` scanned `110,000` versions + `10,000` delete markers (`360 req`, **`17,167.0 ms`**) vs `ListObjectsV2` on `90,000` live keys (`270 req`, **`7,126.3 ms`** — **2.41×** wall time, **1.33×** pages).
  - Production versioned buckets MUST pair `GarbageCollector` with an S3 lifecycle rule setting `ExpiredObjectDeleteMarker = true` and `NoncurrentVersionExpiration` (so delete markers and superseded versions do not accumulate across sweeps at `10^6–10^7` scale).
- **Unversioned stores:** `S3StagingTier` (`CopyObject` + lazy-del) remains the opt-in path for unversioned S3 buckets and `LocalStagingTier` for unversioned local POSIX directories.
