# `rvisor-worker-pager` Benchmarks

Reproducible release-mode benchmarks comparing `VerifyMode::{Eager, Lazy, SkipTrusted}`, warm cache hits vs cold fetches across fetch-unit sizes (`64 KiB`..`1024 KiB`) over `rvisor-ring::RingPair` + `SCM_RIGHTS`, `PutMemfd` private-copy uploads vs freshness-window `F` dedupe hits, and cold vs `WorkingSetList`-prefetched fault latency against a 2 ms RTT `MockS3Server`.

## Command

```sh
cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/bench.rs`](tests/bench.rs).

---

## Run 1 & Repeat Run 2 — Linux 6.18.58

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, AVX-512F/BW/VL + SHA-NI), 78 GiB RAM
- **OS / Kernel:** Ubuntu 24.04 on WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile
- **Commit:** `b70cb93` (branch `storage-p2-pager`)

### Raw Output (Run 1)

```text
running 3 tests
test bench_cold_vs_prefetched_latency_injected_s3 ...
=== 4. LATENCY-INJECTED S3 (2 ms RTT, 16 x 256 KiB working set) ===
  cold sequential faults:   50.91 ms | after WorkingSetList prefetch:    1.52 ms (33.6x speedup)
ok
test bench_fetch_unit_sweep_and_put_memfd ...
=== 2. FETCH UNIT SWEEP: EAGER COLD RESOLVE OVER RingPair (32 MiB total) ===
    unit_kib |   units |  mean (us) |   p99 (us) |      GiB/s
          64 |     512 |     231.33 |     522.33 |       0.26
         128 |     256 |     306.49 |     397.73 |       0.40
         256 |     128 |     385.12 |     705.20 |       0.63
         512 |      64 |     623.42 |     781.26 |       0.78
        1024 |      32 |     917.01 |    1179.44 |       1.06

=== 3. PutMemfd PRIVATE-COPY UPLOAD VS FRESHNESS-F DEDUPE HIT (1 MiB, n=64) ===
  cold upload (pread+hash+put) | mean=  651.60 us | p50=  625.13 us | p99= 1013.59 us
  dedupe hit  (pread+hash+hit) | mean=  310.51 us | p50=  300.66 us | p99=  656.09 us
ok
test bench_verify_modes_and_cache_hit_latency ...
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     346.14 |     304.58 |     394.90 |     471.38 |       0.71
  WarmCacheHit |      78.17 |      75.51 |     101.42 |     129.77 |        n/a
  Lazy         |     250.29 |     240.84 |     324.45 |     402.88 |       0.97
  SkipTrusted  |     231.17 |     224.75 |     278.25 |     309.01 |       1.06
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.82s
```

### Raw Output (Repeat Run 2)

```text
running 3 tests
test bench_cold_vs_prefetched_latency_injected_s3 ...
=== 4. LATENCY-INJECTED S3 (2 ms RTT, 16 x 256 KiB working set) ===
  cold sequential faults:   50.44 ms | after WorkingSetList prefetch:    1.23 ms (41.1x speedup)
ok
test bench_fetch_unit_sweep_and_put_memfd ...
=== 2. FETCH UNIT SWEEP: EAGER COLD RESOLVE OVER RingPair (32 MiB total) ===
    unit_kib |   units |  mean (us) |   p99 (us) |      GiB/s
          64 |     512 |     224.17 |     447.06 |       0.27
         128 |     256 |     267.43 |     407.77 |       0.46
         256 |     128 |     299.60 |     470.07 |       0.81
         512 |      64 |     422.05 |     679.38 |       1.16
        1024 |      32 |     599.99 |    1034.84 |       1.63

=== 3. PutMemfd PRIVATE-COPY UPLOAD VS FRESHNESS-F DEDUPE HIT (1 MiB, n=64) ===
  cold upload (pread+hash+put) | mean=  624.63 us | p50=  616.36 us | p99=  938.30 us
  dedupe hit  (pread+hash+hit) | mean=  298.03 us | p50=  293.21 us | p99=  377.99 us
ok
test bench_verify_modes_and_cache_hit_latency ...
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     316.16 |     295.35 |     366.02 |     653.36 |       0.77
  WarmCacheHit |      80.18 |      76.92 |     106.84 |     141.27 |        n/a
  Lazy         |     269.71 |     257.93 |     332.94 |     484.03 |       0.90
  SkipTrusted  |     248.09 |     232.01 |     381.28 |     446.89 |       0.98
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.78s
```

### Summary & Spread Across Runs

| Measurement | Run 1 | Run 2 |
|---|---:|---:|
| Cold 256 KiB resolve — `VerifyMode::Eager` (p50 / mean) | 304.6 / 346.1 µs | 295.4 / 316.2 µs |
| Cold 256 KiB resolve — `VerifyMode::Lazy` (p50 / mean) | 240.8 / 250.3 µs | 257.9 / 269.7 µs |
| Cold 256 KiB resolve — `VerifyMode::SkipTrusted` (p50 / mean) | 224.8 / 231.2 µs | 232.0 / 248.1 µs |
| Warm cache-hit resolve over `RingPair` + `SCM_RIGHTS` (p50 / mean) | 75.5 / 78.2 µs | 76.9 / 80.2 µs |
| `PutMemfd` 1 MiB cold upload (`pread` + hash + `put`, p50) | 625.1 µs | 616.4 µs |
| `PutMemfd` 1 MiB freshness-`F` dedupe hit (`pread` + hash + hit, p50) | 300.7 µs | 293.2 µs |
| Latency-injected S3 (2 ms RTT, 16 × 256 KiB) cold vs prefetched | 50.91 → 1.52 ms (33.6×) | 50.44 → 1.23 ms (41.1×) |

---

## Decisions Settled

1. **Default verification mode (`VerifyMode::Eager`):** On cold 256 KiB fetches, `Eager` adds only **~45–75 µs** at p50 over `Lazy` and `SkipTrusted` (well outside the ~10–17 µs run-to-run WSL2 spread, and <4% of a 2 ms remote S3 RTT) while completely preventing unverified bytes from ever entering the shared multi-tenant host cache. `Lazy` and `SkipTrusted` remain configurable for trusted tiers or future measurement.
2. **Default fetch unit (`DEFAULT_FETCH_UNIT = 256 KiB`):** Amortizes per-unit atomic presence-bitmap persistence (`temp + rename`) and `SCM_RIGHTS` overhead from 0.27 GiB/s (64 KiB) up to **0.63–0.81 GiB/s** (256 KiB) while keeping cold-fault p50 near ~300 µs on local backing stores.
3. **Private-copy `PutMemfd` + freshness-`F` existence cache:** Kernel `pread(2)` private copy + `rotary-sha256` hashing of a 1 MiB dirty extent completes in **~300 µs** (~3.3 GiB/s) on a fresh dedupe hit vs ~620 µs on a cold local upload, preventing TOCTOU corruption at negligible cost.
4. **Working-set prefetch (`WorkingSetList`):** Against a 2 ms RTT S3 backend, prefetching a 16-unit working set eliminates remote fault stalls during spawn, cutting 16-fault resolution from **~50.7 ms** to **~1.2–1.5 ms** (**33×–41× speedup**).

## Not Measured on This Host

- Bare-metal Linux NVMe filesystem rename/pwrite latency (runs executed inside WSL2 ext4 virtual disk).
- Real WAN S3 / CDN latency and multi-worker peer fallback tiers.
- `arm64` Linux hardware and 64-sandbox concurrent page-fault storms under KVM / systrap.

---

## Issue #100 — Delta Snapshots (`ExtentTree`), `BlobProfile`, `HotSetHintIndex`, and Family Copy-Out

Reproducible 3-run release-mode benchmarks evaluating:
1. **Delta write amplification & false-dirt suppression** across `16`, `64`, and `128 MiB` snapshots (`clustered` vs `scattered` dirty sets with ~20% false-dirty pages written with identical content).
2. **Cold and warm restore time across delta depth `1`, `10`, and `100` vs full snapshots** (`default` layout vs `profile-layout`, demand-paged vs `BlobProfile` 8-way parallel prefetch vs `HotSetHintIndex` contiguous hot-set blob) on both `LocalDirStore` and 2 ms RTT `MockS3Server`.
3. **Cross-worker function cold start** (Worker A records a tenant-isolated `BlobProfile` on 2 MiB working set scattered across 32 distinct blobs -> Worker B cold-starts with empty cache against 2 ms RTT `MockS3Server`).
4. **Copy-out of one large snapshot (`16 MiB` and `64 MiB`, 20 stacked deltas) out of a family** into a self-contained full snapshot (`plain` vs `profile-layout`).

### Command

```sh
cargo test --release -p rvisor-worker-pager --test delta_profile_bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/delta_profile_bench.rs`](tests/delta_profile_bench.rs).

### Environment & Metadata

- **Measured commit:** `b7ffaf68c7b20ae09b65f4c588a5b19e55662ac4` (branch `storage-issue100-deltas-profiles`)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads, AVX-512F/BW/VL + SHA-NI), ~78 GiB RAM
- **OS / Kernel:** Ubuntu 24.04 under WSL2 (WSL 3.0.5), `Linux 6.18.58.1-microsoft-standard-WSL2 x86_64`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` (`optimized`)

### Methodology Notes

- **Bench 2:** `ExtentTree` roots are pre-loaded into memory outside the timed window to isolate demand-paging / prefetch / hot-set data-path latency; `PrefetchPool` (8 threads) is pre-spawned outside timing so warm `(+prefetch)` reflects resolution + cache-hit dispatch rather than OS thread spawn/teardown.
- **Bench 3:** Worker 2 fetches both the metadata blob (`BlobProfile` / `HotSetHintIndex`) and data blobs through its own 2 ms RTT counted `S3Store` client (so the 1 extra metadata fetch is fully included in both wall time and read counts). Because `S3Store` is wrapped via `PlainBlobStore` (no remote `.lm` leaf-manifest sidecars), each cold blob fetch performs `HEAD` + full-blob verification reads; the relative speedups across all three modes share this identical `PlainBlobStore<S3Store>` path.
- **Bench 4:** Each `plain` and `profile-layout` iteration runs against a separate fresh `TempDir` + `FamilyArenaStore` so neither warms the other's shared store or host dentry cache.

### Verbatim Raw Output (3 Back-to-Back Runs in One Invocation)

```text
running 3 tests
test bench_1_delta_write_amp_and_false_dirt ... 
=== ISSUE #100 BENCH 1: DELTA WRITE AMPLIFICATION & FALSE DIRT (3 RUNS) ===
size_mib   | pattern    |  dirty_kib |    false_% |   data_kib |    idx_kib |   tot_amp | idx_share | time_ms (min/med/max)
16         | clustered  |     1024.0 |      20.3% |      816.0 |        4.7 |    1.006x |     0.57% |  0.67/ 0.71/ 1.41
16         | scattered  |     1024.0 |      20.3% |      816.0 |       16.7 |    1.020x |     2.00% |  2.54/ 2.65/ 2.76
64         | clustered  |     4096.0 |      20.3% |     3264.0 |       17.5 |    1.005x |     0.53% |  2.43/ 2.93/ 5.53
64         | scattered  |     4096.0 |      20.0% |     3276.0 |       66.5 |    1.020x |     1.99% |  7.84/ 8.42/ 8.86
128        | clustered  |     4096.0 |      20.3% |     3264.0 |       22.8 |    1.007x |     0.69% |  2.51/ 2.82/ 3.22
128        | scattered  |     4096.0 |      20.0% |     3276.0 |       87.0 |    1.027x |     2.59% | 14.98/15.37/16.35
ok
test bench_2_restore_depth_1_10_100_vs_full_and_blob_profile ... 
=== ISSUE #100 BENCH 2: RESTORE AT DEPTH 1, 10, 100 VS FULL + BLOB PROFILE (3 RUNS) ===
backend    | variant                      | cache  | time_ms (min/med/max) |     reqs |    ws_kib
local      | full (default)               | cold   |  5.24/ 7.40/ 7.60 |       18 |     256.0
local      | full (default)               | warm   |  0.18/ 0.19/ 0.25 |        0 |     256.0
local      | full (profile-layout)        | cold   |  0.49/ 0.51/ 0.53 |        3 |     256.0
local      | full (profile-layout)        | warm   |  0.18/ 0.18/ 0.21 |        0 |     256.0
local      | delta depth=1 (demand)       | cold   |  5.09/ 5.19/ 5.57 |       21 |     256.0
local      | delta depth=1 (demand)       | warm   |  0.18/ 0.18/ 0.19 |        0 |     256.0
local      | delta depth=10 (demand)      | cold   |  5.80/ 5.91/ 6.08 |       46 |     256.0
local      | delta depth=10 (demand)      | warm   |  0.17/ 0.19/ 0.20 |        0 |     256.0
local      | delta depth=max (demand)     | cold   |  8.52/ 8.65/ 8.82 |      192 |     256.0
local      | delta depth=max (demand)     | warm   |  0.18/ 0.21/ 0.26 |        0 |     256.0
local      | delta depth=max (+prefetch)  | cold   |  4.75/ 5.09/ 5.18 |      192 |     256.0
local      | delta depth=max (+prefetch)  | warm   |  0.61/ 0.61/ 0.70 |        0 |     256.0
local      | delta depth=max (+HotSetHint) | cold   |  0.36/ 0.37/ 0.39 |        3 |     256.0
local      | delta depth=max (+HotSetHint) | warm   |  0.02/ 0.02/ 0.02 |        0 |     256.0
s3-2ms     | full (default)               | cold   | 54.28/54.61/56.67 |       18 |     256.0
s3-2ms     | full (default)               | warm   |  0.17/ 0.18/ 0.20 |        0 |     256.0
s3-2ms     | full (profile-layout)        | cold   | 10.05/10.08/10.22 |        3 |     256.0
s3-2ms     | full (profile-layout)        | warm   |  0.17/ 0.17/ 0.17 |        0 |     256.0
s3-2ms     | delta depth=1 (demand)       | cold   | 63.51/64.04/65.41 |       21 |     256.0
s3-2ms     | delta depth=1 (demand)       | warm   |  0.17/ 0.19/ 0.19 |        0 |     256.0
s3-2ms     | delta depth=10 (demand)      | cold   | 145.07/146.37/146.47 |       46 |     256.0
s3-2ms     | delta depth=10 (demand)      | warm   |  0.18/ 0.18/ 0.22 |        0 |     256.0
s3-2ms     | delta depth=max (demand)     | cold   | 615.43/616.43/633.64 |      192 |     256.0
s3-2ms     | delta depth=max (demand)     | warm   |  0.20/ 0.26/ 0.45 |        0 |     256.0
s3-2ms     | delta depth=max (+prefetch)  | cold   | 79.34/79.60/84.24 |      192 |     256.0
s3-2ms     | delta depth=max (+prefetch)  | warm   |  0.62/ 0.65/ 0.93 |        0 |     256.0
s3-2ms     | delta depth=max (+HotSetHint) | cold   |  9.97/10.18/10.29 |        3 |     256.0
s3-2ms     | delta depth=max (+HotSetHint) | warm   |  0.02/ 0.02/ 0.02 |        0 |     256.0
ok
test bench_3_and_4_cross_worker_function_profile_and_copy_out ... 
=== ISSUE #100 BENCH 3: CROSS-WORKER FUNCTION COLD START WITH BLOB PROFILE (3 RUNS, S3 2ms RTT) ===
  no-profile (demand)          | 335.03/341.11/357.04 ms |   96 reads | ws=2.0 MiB
  BlobProfile (8x prefetch)    | 46.62/49.76/50.60 ms |   97 reads | ws=2.0 MiB
  BlobProfile + HotSetHint     | 35.30/35.48/35.51 ms |   11 reads | ws=2.0 MiB

=== ISSUE #100 BENCH 4: COPY-OUT ONE LARGE SNAPSHOT OUT OF A FAMILY (3 RUNS) ===
  16 MiB snapshot (20 deltas): plain=14.38/17.46/17.89 ms (916.3 MiB/s) | profile-layout=13.98/16.75/18.91 ms | blobs=2 bytes=16.00 MiB
  64 MiB snapshot (20 deltas): plain=63.72/71.73/80.87 ms (892.2 MiB/s) | profile-layout=44.37/47.12/74.24 ms | blobs=8 bytes=64.02 MiB
ok

test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 10.08s
```

### Decisions Settled from Issue #100 Benchmarks

1. **CoW `ExtentTree` (fixed `512 KiB` leaf span, `64`-way radix) achieves near-1× write amplification without parent-chain walking:** Across `16–128 MiB` snapshots with `20%` false-dirty pages, direct raw byte comparison against `base_bytes` suppresses all false dirt cleanly and total write amplification stays at **`1.005×–1.007×`** (clustered, `0.53%–0.69%` index share) and **`1.020×–1.027×`** (worst-case scattered, `1.99%–2.59%` index share).
2. **Depth-invariant warm restores, and `HotSetHintIndex` eliminates cold depth-100 fragmentation completely:**
   - Warm cache restores take **`0.17–0.26 ms`** (`0` upstream reads) regardless of whether the snapshot is full or depth `1`, `10`, or `100` — because `ExtentTree` is a full-read CoW mapping, never a parent-chain walk.
   - On cold `2 ms` RTT S3, scattering a `256 KiB` working set across 100 stacked deltas degrades unprofiled demand paging from `54.61 ms` (full, 18 reqs) to `616.43 ms` (depth 100, 192 reqs across 64 delta blobs). `BlobProfile` 8-way parallel prefetch recovers **7.74×** (`79.60 ms`), and writing a contiguous `HotSetHintIndex` blob beside the snapshot recovers **60.6×** (**`10.18 ms`**, `3` requests) — matching `full (profile-layout)` (**`10.08 ms`**, `3` requests) with **zero full-snapshot rewrite**.
3. **One generalized, tenant-isolated `BlobProfile` handles both functions and snapshots:** On a cross-worker function cold start (`2.0 MiB` working set across 32 distinct blobs, 2 ms RTT S3, including Worker 2's 2 ms RTT metadata fetch), `BlobProfile` parallel prefetch cuts cold start **6.86×** (`341.11 ms -> 49.76 ms`), and pairing with `HotSetHintIndex` cuts cold start **9.61×** (`341.11 ms -> 35.48 ms`) while cutting S3 reads **8.7×** (`96 -> 11`).
4. **Sparse-streaming family copy-out runs at ~`892–916 MiB/s`:** Materializing a `64 MiB` snapshot out of a 20-delta family into a standalone full snapshot takes **`71.73 ms`** (plain, `892.2 MiB/s`) or **`47.12 ms`** median (`[44.37 .. 74.24 ms]`, `profile-layout`, packing hot pages into the first contiguous blob) while using bounded `O(blob_cap)` RAM.

### Not Measured on This Host

- Real WAN cloud S3 latency/throughput and server-side `CopyObject` (measured against loopback `MockS3Server` with deterministic 2 ms transport RTT injection).
- Live Linux `userfaultfd` / KVM dirty-page bitmap capture feeding `ExtentTree::write_delta` inside `rvisor-warden-snapshot`.
- `arm64` hardware performance.
