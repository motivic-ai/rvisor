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
