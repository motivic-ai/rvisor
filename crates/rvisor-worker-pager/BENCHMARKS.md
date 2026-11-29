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

---

## Per-job held quota (`max_job_bytes`) — warm and cold resolve before / after

The change charges a job for each cache file it is handed, under the cache state lock that the resolve already takes: one `HashMap` lookup by `JobId` and one `HashSet<BlobId>` lookup on every resolve that has a job, and nothing else. This run checks that the change adds nothing measurable to the warm path.

### Command

```sh
cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1
```

Run as six interleaved pairs (base 1, head 1, base 2, head 2, ... head 6) in one worktree and one target directory, checking out each commit before its run. Rebuilding the crate takes about 5 s, so both sides use the same dependency artifacts.

- **base:** `079f8d3` (`origin/main` at the time of the run)
- **head:** `2eaeafb` (the change applied on `c468eec`, which is `079f8d3`'s parent; `079f8d3` changes only platform files). The branch was rebased later onto `25424df` (#234), which changes nothing on the resolve path.
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 on WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. The host was shared and **heavily loaded** during the run: 1-minute load average 104–135 on 32 threads.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile.

### Summary (µs)

| run | warm cache-hit p50 / mean | cold 256 KiB `Eager` p50 |
|---|---:|---:|
| base 1 | 24.30 / 51.30 | 531.43 |
| base 2 | 21.42 / 25.48 | 645.74 |
| base 3 | 22.35 / 25.99 | 572.21 |
| base 4 | 25.16 / 33.30 | 418.81 |
| base 5 | 27.19 / 32.93 | 383.66 |
| base 6 | 22.27 / 38.09 | 891.78 |
| head 1 | 22.82 / 33.22 | 429.09 |
| head 2 | 25.74 / 61.92 | 430.89 |
| head 3 | 27.65 / 36.33 | 490.38 |
| head 4 | 22.09 / 124.77 | 477.28 |
| head 5 | 22.46 / 42.37 | 460.46 |
| head 6 | 24.10 / 39.96 | 681.03 |

Warm p50: base 21.42–27.19 (median 23.3), head 22.09–27.65 (median 23.5). The 0.2 µs gap between the medians is much smaller than the 5.6–5.8 µs spread on each side. The means and every cold row move by milliseconds between runs because of the load, so they decide nothing.

To check for syscalls, run `strace -f -c` on the release `bench` binary (`bench_verify_modes_and_cache_hit_latency`, which does 128 cold and 128 warm resolves per mode), once at each commit. The per-syscall counts match exactly (`flock` 1387, `sendmsg` / `recvmsg` 2768, `pwrite64` 384, `rename` 389, `close` 3626, ...). The only differences are scheduling noise: `futex` 45 vs 31, `poll` 2726 vs 2723, `read` 2740 vs 2737, `write` 3140 vs 3138 and `mprotect` 41 vs 42.

### Raw output (section 1 of each run; sections 2–4 ran too and passed in every run, but they only show the load)

```text
### base-1
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1456.85 |     531.43 |    6268.39 |    9369.55 |       0.17
  WarmCacheHit |      51.30 |      24.30 |      49.84 |    1065.68 |        n/a
  Lazy         |     877.38 |     475.14 |    3797.83 |    5363.76 |       0.28
  SkipTrusted  |     478.02 |     302.97 |     630.51 |    5038.58 |       0.51
ok
### base-2
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1947.11 |     645.74 |    6184.76 |   17323.54 |       0.13
  WarmCacheHit |      25.48 |      21.42 |      39.53 |      78.59 |        n/a
  Lazy         |    1242.26 |     448.37 |    4675.19 |   12925.02 |       0.20
  SkipTrusted  |     889.28 |     351.23 |    3141.45 |    7344.16 |       0.27
ok
### base-3
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     696.45 |     572.21 |    1066.00 |    3265.84 |       0.35
  WarmCacheHit |      25.99 |      22.35 |      44.67 |      86.28 |        n/a
  Lazy         |    1096.54 |     532.15 |    3917.52 |    8658.57 |       0.22
  SkipTrusted  |     814.32 |     376.34 |    3391.33 |    8341.14 |       0.30
ok
### base-4
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     489.17 |     418.81 |     966.12 |    1159.02 |       0.50
  WarmCacheHit |      33.30 |      25.16 |      52.34 |     173.41 |        n/a
  Lazy         |    1320.19 |     518.89 |    6061.11 |    7526.39 |       0.18
  SkipTrusted  |     625.46 |     359.60 |    2482.91 |    4937.56 |       0.39
ok
### base-5
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     531.67 |     383.66 |    1345.64 |    3528.97 |       0.46
  WarmCacheHit |      32.93 |      27.19 |      50.30 |      84.80 |        n/a
  Lazy         |     675.71 |     351.93 |    3268.71 |    3934.88 |       0.36
  SkipTrusted  |     465.65 |     299.81 |    1232.31 |    3466.88 |       0.52
ok
### base-6
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    2682.24 |     891.78 |    9322.69 |   22920.04 |       0.09
  WarmCacheHit |      38.09 |      22.27 |      58.17 |     510.74 |        n/a
  Lazy         |    2255.51 |     726.24 |    4337.64 |   31214.76 |       0.11
  SkipTrusted  |    1857.05 |     399.43 |    7674.55 |   18186.21 |       0.13
ok
### head-1
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     990.74 |     429.09 |    3265.70 |    9536.10 |       0.25
  WarmCacheHit |      33.22 |      22.82 |      52.85 |     114.43 |        n/a
  Lazy         |     569.62 |     450.78 |    1128.16 |    4400.29 |       0.43
  SkipTrusted  |     713.73 |     262.43 |    3282.96 |    8749.03 |       0.34
ok
### head-2
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    3914.90 |     430.89 |    5105.33 |  165308.90 |       0.06
  WarmCacheHit |      61.92 |      25.74 |      53.70 |     219.78 |        n/a
  Lazy         |     499.00 |     459.35 |     844.61 |    1184.39 |       0.49
  SkipTrusted  |     450.64 |     299.06 |     822.71 |    3306.75 |       0.54
ok
### head-3
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     972.86 |     490.38 |    4269.18 |    6676.70 |       0.25
  WarmCacheHit |      36.33 |      27.65 |      62.79 |     165.33 |        n/a
  Lazy         |     692.69 |     538.23 |    1944.59 |    2924.52 |       0.35
  SkipTrusted  |     364.22 |     307.07 |     796.82 |    1200.25 |       0.67
ok
### head-4
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     879.66 |     477.28 |    3014.76 |    5147.38 |       0.28
  WarmCacheHit |     124.77 |      22.09 |      61.69 |    4045.30 |        n/a
  Lazy         |   23445.81 |     744.72 |   97301.84 |  415653.61 |       0.01
  SkipTrusted  |    1571.99 |     501.32 |    5322.27 |    8411.35 |       0.16
ok
### head-5
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1846.26 |     460.46 |    7231.93 |   18990.74 |       0.13
  WarmCacheHit |      42.37 |      22.46 |      56.47 |     237.14 |        n/a
  Lazy         |    1138.91 |     499.80 |    6895.17 |    8039.38 |       0.21
  SkipTrusted  |     653.17 |     333.08 |    3240.78 |    4474.90 |       0.37
ok
### head-6
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1437.06 |     681.03 |    5492.04 |   13123.01 |       0.17
  WarmCacheHit |      39.96 |      24.10 |      49.83 |      95.44 |        n/a
  Lazy         |    1060.14 |     663.69 |    2627.85 |    5390.54 |       0.23
  SkipTrusted  |     616.94 |     328.74 |    2686.50 |    3860.24 |       0.40
ok
```

### Decided

- The per-job charge stays on the warm path as it is. At this host's resolution it costs nothing measurable and adds no syscall, so a cheaper mechanism is not needed.
