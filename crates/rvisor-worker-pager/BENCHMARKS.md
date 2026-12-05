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

### Re-run after the review fixes (fast path opens the cache file under the state lock)

The fast path now does its `open` and a non-blocking `flock(LOCK_SH)` while it holds the state lock, so the descriptor it hands out is the file it just charged. It falls back to the blocking lock only after releasing the state lock. The syscalls are the same as before; only their place moved. The charge is now rounded up to whole fetch units plus 8 KiB. Same command and procedure as above: six interleaved pairs, one worktree, one target directory.

- **base:** `ebf36dd3` (`origin/main` at the time of the run)
- **head:** `8f7f997c` (the branch at that time; the merge from `ebf36dd3` touches neither this crate nor `rvisor-ring`)
- **Machine and toolchain:** as above. The 1-minute load average was 111–152 on 32 threads, which is worse than in the first run.

| run | warm cache-hit p50 / mean (µs) | cold 256 KiB `Eager` p50 (µs) |
|---|---:|---:|
| base 1 | 22.04 / 35.60 | 410.63 |
| base 2 | 29.94 / 80.86 | 436.96 |
| base 3 | 24.58 / 59.64 | 543.69 |
| base 4 | 22.22 / 28.24 | 405.19 |
| base 5 | 22.35 / 43.56 | 582.86 |
| base 6 | 21.89 / 53.55 | 519.58 |
| head 1 | 23.09 / 40.48 | 425.90 |
| head 2 | 23.58 / 27.64 | 398.59 |
| head 3 | 23.01 / 37.93 | 544.67 |
| head 4 | 21.37 / 40.25 | 434.65 |
| head 5 | 22.63 / 135.44 | 624.39 |
| head 6 | 24.26 / 84.76 | 572.08 |

Warm p50: base 21.89–29.94 (median 22.3), head 21.37–24.26 (median 23.1). The 0.8 µs gap between the medians is smaller than either side's spread (8.1 µs and 2.9 µs), so nothing is decided. The means move by tens of µs between runs and say nothing.

`strace -f -c` was run three times per side. `flock` (1387), `openat`, `sendmsg` / `recvmsg` (2768), `pwrite64` (384), `rename` (389) and `close` (3626) match exactly on every run. `poll`, `read` and `write` are the ring's eventfd wake-ups; they vary by up to 160 between runs of the same commit (base `poll`: 2589 / 2724 / 2749; head: 2742 / 2755 / 2742), and `futex` varies the same way.

Raw output (section 1 of each run):

```text
### base-1
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1451.60 |     410.63 |    5208.46 |   29167.00 |       0.17
  WarmCacheHit |      35.60 |      22.04 |      43.80 |      90.41 |        n/a
  Lazy         |     674.76 |     367.68 |    2761.90 |    5581.87 |       0.36
  SkipTrusted  |     581.21 |     304.21 |    1257.04 |    5878.82 |       0.42
ok
### base-2
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     942.24 |     436.96 |    3906.59 |    7272.73 |       0.26
  WarmCacheHit |      80.86 |      29.94 |      63.08 |    2247.93 |        n/a
  Lazy         |     795.20 |     438.43 |    3488.91 |    4650.84 |       0.31
  SkipTrusted  |    3259.29 |     680.37 |   15575.62 |   48882.10 |       0.07
ok
### base-3
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     644.20 |     543.69 |    1132.27 |    2502.25 |       0.38
  WarmCacheHit |      59.64 |      24.58 |      51.05 |      88.91 |        n/a
  Lazy         |    5552.53 |     617.81 |    5986.12 |   57016.85 |       0.04
  SkipTrusted  |     667.53 |     279.91 |    2667.89 |    5833.65 |       0.37
ok
### base-4
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     592.06 |     405.19 |    1271.88 |    5014.32 |       0.41
  WarmCacheHit |      28.24 |      22.22 |      38.16 |      67.14 |        n/a
  Lazy         |     674.45 |     373.61 |    1162.87 |    6059.40 |       0.36
  SkipTrusted  |    1354.97 |     332.74 |    5664.86 |   12778.10 |       0.18
ok
### base-5
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1261.41 |     582.86 |    5056.49 |    9286.50 |       0.19
  WarmCacheHit |      43.56 |      22.35 |      43.40 |     113.92 |        n/a
  Lazy         |    1035.93 |     420.30 |    5143.07 |    6444.68 |       0.24
  SkipTrusted  |     759.12 |     334.59 |    4275.63 |    5370.73 |       0.32
ok
### base-6
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1403.87 |     519.58 |    6460.21 |   11874.11 |       0.17
  WarmCacheHit |      53.55 |      21.89 |      42.05 |     496.08 |        n/a
  Lazy         |    1487.36 |     438.85 |    7256.62 |   17867.30 |       0.16
  SkipTrusted  |    1515.82 |     352.84 |    8149.83 |   12644.65 |       0.16
ok
### head-1
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     472.52 |     425.90 |     841.42 |    1134.19 |       0.52
  WarmCacheHit |      40.48 |      23.09 |     141.31 |     193.85 |        n/a
  Lazy         |     660.16 |     505.69 |    1372.54 |    2967.28 |       0.37
  SkipTrusted  |     516.03 |     409.95 |    1091.39 |    2108.78 |       0.47
ok
### head-2
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     484.70 |     398.59 |     830.31 |    1995.19 |       0.50
  WarmCacheHit |      27.64 |      23.58 |      52.88 |      90.95 |        n/a
  Lazy         |     431.73 |     320.07 |     875.86 |    2846.05 |       0.57
  SkipTrusted  |    1558.72 |     317.18 |    1126.56 |   30724.62 |       0.16
ok
### head-3
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    1374.98 |     544.67 |    4626.30 |    8103.70 |       0.18
  WarmCacheHit |      37.93 |      23.01 |      42.61 |      65.62 |        n/a
  Lazy         |    1241.56 |     537.66 |    5310.71 |    7405.13 |       0.20
  SkipTrusted  |     507.06 |     309.96 |    1788.08 |    4683.32 |       0.48
ok
### head-4
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     937.69 |     434.65 |    3679.43 |    7848.79 |       0.26
  WarmCacheHit |      40.25 |      21.37 |      42.29 |     100.97 |        n/a
  Lazy         |    1144.05 |     407.86 |    4889.16 |   13922.14 |       0.21
  SkipTrusted  |    1008.37 |     327.64 |    4229.96 |   12148.88 |       0.24
ok
### head-5
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    4174.47 |     624.39 |   21250.19 |   35608.36 |       0.06
  WarmCacheHit |     135.44 |      22.63 |      87.33 |    3412.52 |        n/a
  Lazy         |    3343.31 |     530.32 |   17643.17 |   31819.63 |       0.07
  SkipTrusted  |     919.37 |     358.21 |    4452.73 |    6435.74 |       0.27
ok
### head-6
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |    2696.02 |     572.08 |   10932.46 |   23032.43 |       0.09
  WarmCacheHit |      84.76 |      24.26 |      56.73 |    2375.33 |        n/a
  Lazy         |    2444.39 |     806.29 |    9140.90 |   15154.27 |       0.10
  SkipTrusted  |    2321.23 |     332.51 |   11708.74 |   19107.71 |       0.11
ok
```

Decided: opening under the state lock stays. It adds no syscall and nothing measurable to the warm path at this host's resolution. This bench is single-threaded, so it does not show how much longer the lock is held under contention; that has not been measured. (Superseded by the next section.)

---

## Shared-blob `flock` stall fix, and the warm resolve's `open` under contention

Two changes to the warm resolve are measured here:

- **The stall fix.** The resolve only tries the shared `flock` and never waits on it. A descriptor it hands out unlocked is recorded for the job. Both the warm and the cold path still make one `openat` and one `flock` per resolve.
- **Where the warm path opens the file.** The first shape keeps the `open` and the `flock` under the global state lock, as #416 left them. The second opens outside the lock, then takes the lock again and checks that the cache entry still has the generation it had when it was charged; if the entry changed, the resolve starts over. That costs one more uncontended mutex acquisition and no syscall.

The commits:

- **base:** `27373d97` (`origin/main` at the time of the run)
- **under the lock:** `25c3c800` (the stall fix and the error-path cleanup, with the open still under the lock; it adds section 5 to the bench)
- **outside + generation:** `8392046f` (`25c3c800` plus the second shape)

### Command

```sh
cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1
```

Each commit's release `bench` binary was built once in the same target directory and copied aside, so all of them ran from the same build. They were then run interleaved from a script, with the order alternating between rounds:

- **Section 1** (`bench_verify_modes_and_cache_hit_latency`, single-threaded warm and cold resolves over a `RingPair`): six rounds of base / under / outside.
- **Section 5** (`bench_concurrent_warm_resolve`): six rounds of under / outside. It runs 2, 8 or 32 jobs at once, each with its own session, either all on one blob or on one blob each, with four warm 256 KiB units per blob. Every job resolves 4 KiB ranges round-robin, over its `RingPair` session (2 000 resolves per job) or by calling `PagerCache::resolve` directly from its own thread (20 000 per job; this leaves out the ring and isolates the cache). `resolves/s` is the total over all jobs divided by the wall time from the start barrier to the last join.

- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (16 cores / 32 threads), 78 GiB RAM, Ubuntu 24.04 on WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`. The host was shared and loaded: the 1-minute load average was 37–49 on 32 threads at the start of each run.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release` profile.

### Section 5: warm resolves per second, median of six runs (min–max)

| path | blobs | jobs | under the lock (`25c3c800`) | outside + generation (`8392046f`) |
|---|---|---:|---:|---:|
| ring | one | 2 | 24k (16k–40k) | 18k (16k–41k) |
| ring | one | 8 | 51k (43k–64k) | 64k (55k–79k) |
| ring | one | 32 | 55k (32k–76k) | 239k (80k–264k) |
| ring | one each | 2 | 26k (19k–67k) | 18k (18k–47k) |
| ring | one each | 8 | 58k (34k–72k) | 69k (64k–95k) |
| ring | one each | 32 | 52k (43k–79k) | 298k (120k–328k) |
| direct | one | 2 | 191k (77k–211k) | 520k (394k–547k) |
| direct | one | 8 | 147k (102k–209k) | 512k (467k–605k) |
| direct | one | 32 | 145k (99k–187k) | 426k (313k–449k) |
| direct | one each | 2 | 109k (78k–170k) | 485k (359k–539k) |
| direct | one each | 8 | 103k (89k–210k) | 579k (491k–599k) |
| direct | one each | 32 | 113k (89k–174k) | 506k (363k–703k) |

- **Under the lock, the cache is serialised.** Direct calls stay at about 100k–210k resolves/s whatever the number of jobs: each resolve holds the state lock across an `openat` and a `flock`.
- **Outside the lock, direct calls go 2.7–5.6× faster** (by median) at every job count, and the two ranges do not overlap in any row.
- **Over the ring with 32 sessions**, it is 4–6× faster, and the ranges do not overlap. With 8 sessions it is faster too, but the ranges overlap.
- **With 2 sessions over the ring**, the ring dominates and the ranges overlap, so nothing is decided there.

A single direct resolve's p50 does rise with 32 threads when the file is opened outside the lock (about 4 µs to 27–29 µs; see the raw output). That is the 32 threads' `openat`s and `flock`s now running at the same time on one dentry and inode. Under the lock they queue instead, which shows up as lower throughput rather than as a higher p50.

### Section 1: single-threaded warm cache-hit p50 (µs)

| run | base | under the lock | outside + generation |
|---|---:|---:|---:|
| 1 | 23.45 | 21.09 | 25.66 |
| 2 | 20.08 | 20.82 | 20.62 |
| 3 | 25.04 | 21.17 | 20.20 |
| 4 | 21.23 | 19.78 | 20.18 |
| 5 | 20.41 | 19.82 | 20.95 |
| 6 | 23.69 | 21.06 | 22.83 |

- **Medians:** base 22.3 (range 20.1–25.0), under the lock 20.9 (19.8–21.2), outside + generation 20.8 (20.2–25.7). The gaps are at most 1.5 µs, inside the spreads.
- **The first combined script** (sections 1 and 5 interleaved, six rounds; its raw output is below) measured warm p50 at about 24 µs in round 1 for all three commits, then 94–120 µs in rounds 2–6, again for all three. That is consistent with something else loading the host. Those rounds are not used for the comparison; the six section-1-only rounds above are.

### Syscalls

`strace -f -c` ran on the release binary's section 1 (128 cold and 128 warm resolves per mode): three runs at base, three at outside + generation, and one at under the lock. `flock` (1387), `openat` (2212), `close` (3626), `sendmsg` / `recvmsg` (2768), `pwrite64` (384), `rename` (389), `statx` (781) and `fstat` (43) are identical on every run. Only `futex`, `poll`, `read`, `write`, `mprotect` and `munmap` vary, and they vary as much between runs of the same commit (base `futex` 946 / 839 / 835).

### Decided

- **The warm resolve opens the cache file outside the state lock and re-checks the entry's generation.** Under contention it is several times faster, far outside the spread. Single-threaded, it costs nothing measurable. It adds no syscall, and the code grows by one field and one comparison.
- **The non-blocking `flock` costs nothing.** The syscalls are the same as before, and single-threaded latency is unchanged within the spread.

### Raw output

The combined script was invoked twice, first for one round and then for five, so its round numbers start again at 1. The test summary lines are as printed.

Section 1, the six section-1-only rounds (`###` lines give the commit, the round, and the 1-minute load average at the start):

```text
### s1 27373d97 round 1 load 37.20
  Eager        |     684.40 |     477.66 |    1542.24 |    4397.10 |       0.36
  WarmCacheHit |      33.45 |      23.45 |      51.81 |      71.98 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.30s
### s1 25c3c800 round 1 load 37.20
  Eager        |     632.00 |     401.50 |    2268.35 |    4587.36 |       0.39
  WarmCacheHit |      23.67 |      21.09 |      37.20 |      50.84 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.27s
### s1 8392046f round 1 load 37.20
  Eager        |     412.29 |     318.31 |     715.62 |    2585.72 |       0.59
  WarmCacheHit |      34.50 |      25.66 |      47.11 |      72.77 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.30s
### s1 8392046f round 2 load 37.20
  Eager        |     482.99 |     282.99 |     384.27 |    1574.36 |       0.51
  WarmCacheHit |      22.86 |      20.62 |      36.58 |      52.81 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.27s
### s1 25c3c800 round 2 load 37.20
  Eager        |     522.33 |     339.73 |     730.22 |    1937.08 |       0.47
  WarmCacheHit |      26.81 |      20.82 |      39.44 |      80.76 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.26s
### s1 27373d97 round 2 load 37.20
  Eager        |     300.87 |     269.12 |     396.21 |     897.43 |       0.81
  WarmCacheHit |      23.58 |      20.08 |      40.21 |      70.32 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.23s
### s1 27373d97 round 3 load 37.20
  Eager        |     399.77 |     313.36 |     883.80 |    1548.53 |       0.61
  WarmCacheHit |      32.75 |      25.04 |      44.24 |     117.47 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.34s
### s1 25c3c800 round 3 load 37.20
  Eager        |     465.59 |     340.22 |    1278.39 |    1751.74 |       0.52
  WarmCacheHit |      24.92 |      21.17 |      40.34 |     114.89 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.68s
### s1 8392046f round 3 load 41.27
  Eager        |     625.06 |     323.14 |     617.39 |   16524.53 |       0.39
  WarmCacheHit |      22.55 |      20.20 |      33.55 |      57.94 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.26s
### s1 8392046f round 4 load 41.27
  Eager        |     444.78 |     306.58 |     840.15 |    2907.16 |       0.55
  WarmCacheHit |      23.92 |      20.18 |      35.79 |      77.99 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.35s
### s1 25c3c800 round 4 load 41.27
  Eager        |     568.07 |     372.88 |    1838.20 |    2862.20 |       0.43
  WarmCacheHit |      23.20 |      19.78 |      34.83 |      70.94 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.31s
### s1 27373d97 round 4 load 41.27
  Eager        |     912.31 |     354.48 |    3956.30 |    7222.76 |       0.27
  WarmCacheHit |      29.31 |      21.23 |      46.81 |     147.68 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.37s
### s1 27373d97 round 5 load 41.27
  Eager        |     503.10 |     357.70 |     876.44 |    4462.34 |       0.49
  WarmCacheHit |      23.47 |      20.41 |      40.64 |      64.63 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.25s
### s1 25c3c800 round 5 load 41.27
  Eager        |     296.83 |     256.44 |     435.42 |     736.24 |       0.82
  WarmCacheHit |      23.16 |      19.82 |      37.55 |      72.40 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.24s
### s1 8392046f round 5 load 41.27
  Eager        |     494.72 |     300.10 |     588.17 |    5588.93 |       0.49
  WarmCacheHit |      27.98 |      20.95 |      44.78 |     138.45 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.28s
### s1 8392046f round 6 load 41.27
  Eager        |     514.06 |     323.64 |    1623.55 |    3563.87 |       0.47
  WarmCacheHit |      26.95 |      22.83 |      52.61 |     100.00 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.35s
### s1 25c3c800 round 6 load 41.27
  Eager        |     992.08 |     358.16 |    4011.30 |   16939.29 |       0.25
  WarmCacheHit |      30.54 |      21.06 |      39.13 |      59.08 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.39s
### s1 27373d97 round 6 load 41.27
  Eager        |     599.08 |     424.82 |    1687.93 |    2766.24 |       0.41
  WarmCacheHit |      44.99 |      23.69 |     132.50 |     160.74 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.33s
```

Section 5, six rounds from the combined script:

```text
  path   | blobs    | jobs |   resolves/s |   p50 (us) |   p99 (us)
### s5 25c3c800 round 1 load 37.77
  ring   | one      |    2 |        29723 |      58.52 |     172.81
  ring   | one      |    8 |        52157 |     108.56 |     611.55
  ring   | one      |   32 |        32322 |     603.26 |    6643.81
  ring   | one each |    2 |        22816 |      56.79 |     290.63
  ring   | one each |    8 |        33827 |     175.84 |    1076.19
  ring   | one each |   32 |        42930 |     549.31 |    5705.53
  direct | one      |    2 |       187864 |       3.99 |      10.48
  direct | one      |    8 |       194013 |       4.00 |      28.25
  direct | one      |   32 |       187391 |       4.06 |      18.86
  direct | one each |    2 |       170457 |       3.94 |      26.46
  direct | one each |    8 |       174360 |       4.15 |      14.34
  direct | one each |   32 |       173596 |       4.17 |      14.19
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 14.70s
### s5 8392046f round 1 load 49.07
  ring   | one      |    2 |        40692 |      23.47 |     140.07
  ring   | one      |    8 |        54551 |      73.68 |     655.41
  ring   | one      |   32 |        80179 |     195.84 |    3590.55
  ring   | one each |    2 |        47173 |      24.69 |      89.95
  ring   | one each |    8 |        68875 |      56.28 |     322.32
  ring   | one each |   32 |       119879 |     140.96 |    2451.39
  direct | one      |    2 |       495572 |       3.44 |       9.32
  direct | one      |    8 |       510689 |       7.86 |     132.35
  direct | one      |   32 |       448638 |      18.28 |    1074.58
  direct | one each |    2 |       492680 |       3.52 |       8.75
  direct | one each |    8 |       597992 |       5.09 |      98.70
  direct | one each |   32 |       675544 |       5.42 |     687.24
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 6.99s
### s5 25c3c800 round 1 load 46.78
  ring   | one      |    2 |        17903 |     107.97 |     174.19
  ring   | one      |    8 |        43944 |     140.67 |     559.48
  ring   | one      |   32 |        61213 |     314.23 |    2884.28
  ring   | one each |    2 |        66031 |      22.79 |     130.53
  ring   | one each |    8 |        64464 |      88.98 |     479.46
  ring   | one each |   32 |        79171 |     289.29 |    2265.95
  direct | one      |    2 |       193436 |       3.93 |      62.98
  direct | one      |    8 |       170366 |       3.97 |     366.69
  direct | one      |   32 |        99051 |       6.61 |    2687.64
  direct | one each |    2 |        77949 |       7.25 |     111.26
  direct | one each |    8 |        90288 |       9.22 |     560.66
  direct | one each |   32 |        89347 |       8.22 |    2548.43
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 20.11s
### s5 8392046f round 1 load 43.83
  ring   | one      |    2 |        18512 |     105.23 |     156.33
  ring   | one      |    8 |        64648 |     117.89 |     203.60
  ring   | one      |   32 |       243798 |      98.26 |     502.09
  ring   | one each |    2 |        17561 |     110.67 |     163.72
  ring   | one each |    8 |        63581 |     120.58 |     201.83
  ring   | one each |   32 |       259596 |      85.82 |     571.63
  direct | one      |    2 |       522948 |       3.31 |       8.27
  direct | one      |    8 |       512523 |       7.62 |     119.47
  direct | one      |   32 |       313307 |      69.37 |     480.83
  direct | one each |    2 |       535355 |       3.39 |       6.47
  direct | one each |    8 |       599037 |       4.83 |     110.94
  direct | one each |   32 |       397534 |      42.88 |     422.25
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 6.77s
### s5 8392046f round 2 load 43.20
  ring   | one      |    2 |        19003 |     103.18 |     158.38
  ring   | one      |    8 |        62876 |     123.28 |     219.74
  ring   | one      |   32 |       263766 |      96.54 |     398.56
  ring   | one each |    2 |        18367 |     105.98 |     157.65
  ring   | one each |    8 |        69603 |     112.66 |     161.04
  ring   | one each |   32 |       298622 |      83.46 |     367.62
  direct | one      |    2 |       540057 |       3.35 |       7.35
  direct | one      |    8 |       604702 |       7.53 |     100.47
  direct | one      |   32 |       431567 |      22.37 |    1028.10
  direct | one each |    2 |       359161 |       4.61 |      14.82
  direct | one each |    8 |       593584 |       5.44 |     124.05
  direct | one each |   32 |       702758 |       7.46 |     573.36
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 4.75s
### s5 25c3c800 round 2 load 40.70
  ring   | one      |    2 |        37515 |      29.72 |     191.45
  ring   | one      |    8 |        63628 |      87.88 |     541.68
  ring   | one      |   32 |        62420 |     303.59 |    2979.66
  ring   | one each |    2 |        29566 |      55.53 |     171.62
  ring   | one each |    8 |        71648 |      86.64 |     427.35
  ring   | one each |   32 |        70362 |     315.86 |    2701.12
  direct | one      |    2 |       193393 |       4.04 |      68.72
  direct | one      |    8 |       209204 |       4.04 |      10.57
  direct | one      |   32 |       124347 |       4.09 |    2722.80
  direct | one each |    2 |        78045 |       7.28 |     126.44
  direct | one each |    8 |        92625 |       9.83 |     516.91
  direct | one each |   32 |       126852 |       4.10 |    2803.38
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 16.51s
### s5 25c3c800 round 3 load 40.00
  ring   | one      |    2 |        40377 |      25.97 |     187.01
  ring   | one      |    8 |        50112 |     128.46 |     594.68
  ring   | one      |   32 |        49710 |     201.33 |    3486.25
  ring   | one each |    2 |        21247 |     112.85 |     207.98
  ring   | one each |    8 |        52091 |     121.73 |     599.47
  ring   | one each |   32 |        49751 |     194.83 |    3461.18
  direct | one      |    2 |       210880 |       4.18 |      11.57
  direct | one      |    8 |       101827 |       7.51 |     508.24
  direct | one      |   32 |       109507 |       4.25 |    2616.94
  direct | one each |    2 |       126006 |       4.17 |     108.30
  direct | one each |    8 |       209984 |       3.88 |      20.45
  direct | one each |   32 |       132125 |       4.02 |    2287.20
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 17.45s
### s5 8392046f round 3 load 38.35
  ring   | one      |    2 |        16097 |     123.13 |     186.09
  ring   | one      |    8 |        79158 |     117.35 |     208.65
  ring   | one      |   32 |       165123 |     116.49 |    1217.59
  ring   | one each |    2 |        25726 |      28.20 |     188.96
  ring   | one each |    8 |        81053 |     109.40 |     224.81
  ring   | one each |   32 |       328221 |      54.41 |     337.17
  direct | one      |    2 |       517681 |       3.39 |       6.83
  direct | one      |    8 |       467485 |       8.06 |     125.06
  direct | one      |   32 |       420230 |      36.54 |     784.46
  direct | one each |    2 |       477217 |       3.78 |       9.57
  direct | one each |    8 |       490551 |       5.23 |     122.11
  direct | one each |   32 |       376702 |      50.62 |     433.41
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 5.80s
### s5 8392046f round 4 load 37.95
  ring   | one      |    2 |        17046 |     115.15 |     176.09
  ring   | one      |    8 |        61587 |     124.28 |     226.96
  ring   | one      |   32 |       234858 |      96.39 |     574.88
  ring   | one each |    2 |        17584 |     110.39 |     171.76
  ring   | one each |    8 |        64079 |     122.10 |     207.57
  ring   | one each |   32 |       308245 |      61.79 |     337.26
  direct | one      |    2 |       394280 |       4.26 |      11.87
  direct | one      |    8 |       508270 |       7.70 |     133.23
  direct | one      |   32 |       444565 |      11.76 |    1533.54
  direct | one each |    2 |       392950 |       4.49 |      10.95
  direct | one each |    8 |       527216 |       5.43 |     130.67
  direct | one each |   32 |       615266 |      10.90 |     441.11
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 5.10s
### s5 25c3c800 round 4 load 42.12
  ring   | one      |    2 |        16080 |     120.30 |     202.75
  ring   | one      |    8 |        52325 |     115.18 |     568.52
  ring   | one      |   32 |        75802 |     324.66 |    2232.66
  ring   | one each |    2 |        67048 |      23.80 |     106.94
  ring   | one each |    8 |        69333 |      78.08 |     490.22
  ring   | one each |   32 |        51772 |     209.64 |    3281.73
  direct | one      |    2 |       146920 |       4.07 |     116.90
  direct | one      |    8 |       124010 |       4.12 |     701.65
  direct | one      |   32 |       165743 |       3.98 |    2213.38
  direct | one each |    2 |        92682 |       4.22 |     128.00
  direct | one each |    8 |        89333 |       9.08 |     582.98
  direct | one each |   32 |        91403 |       8.52 |    2412.44
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 17.98s
### s5 25c3c800 round 5 load 39.55
  ring   | one      |    2 |        18622 |     104.75 |     163.15
  ring   | one      |    8 |        43170 |     144.21 |     588.85
  ring   | one      |   32 |        48963 |     158.86 |    3366.62
  ring   | one each |    2 |        19013 |     101.97 |     167.89
  ring   | one each |    8 |        46504 |     133.41 |     528.70
  ring   | one each |   32 |        52433 |     154.40 |    3101.88
  direct | one      |    2 |        77301 |       7.15 |     109.43
  direct | one      |    8 |       105170 |       4.75 |     579.56
  direct | one      |   32 |       167392 |       4.10 |    2002.43
  direct | one each |    2 |       161238 |       4.07 |      98.50
  direct | one each |    8 |       113886 |       4.09 |     681.28
  direct | one each |   32 |       100115 |       7.15 |    2698.89
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 17.86s
### s5 8392046f round 5 load 37.09
  ring   | one      |    2 |        17659 |     110.23 |     169.53
  ring   | one      |    8 |        64511 |     119.56 |     202.41
  ring   | one      |   32 |       247222 |      89.10 |     496.63
  ring   | one each |    2 |        18116 |     107.76 |     162.78
  ring   | one each |    8 |        95286 |      38.26 |     219.75
  ring   | one each |   32 |       296879 |      56.91 |     485.82
  direct | one      |    2 |       546514 |       3.24 |       8.21
  direct | one      |    8 |       512994 |       7.83 |     114.50
  direct | one      |   32 |       365054 |      45.85 |     515.26
  direct | one each |    2 |       538742 |       3.25 |       6.66
  direct | one each |    8 |       563857 |       4.84 |     114.23
  direct | one each |   32 |       363289 |      56.76 |     423.00
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 5.86s
```

Section 1, from the same combined script (not used for the comparison, see above):

```text
### s1 27373d97 round 1 load 37.77
  Eager        |    1109.59 |     610.38 |    4682.13 |    6482.99 |       0.22
  WarmCacheHit |      33.48 |      24.30 |      56.88 |     179.94 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.39s
### s1 25c3c800 round 1 load 37.77
  Eager        |     440.16 |     388.05 |     793.41 |    1072.20 |       0.55
  WarmCacheHit |      30.37 |      25.37 |      48.00 |     122.81 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.27s
### s1 8392046f round 1 load 37.77
  Eager        |    1172.74 |     653.12 |    4235.42 |    8350.79 |       0.21
  WarmCacheHit |      35.38 |      25.94 |      49.88 |      90.49 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.50s
### s1 27373d97 round 1 load 46.78
  Eager        |     741.57 |     530.92 |     917.31 |    1293.45 |       0.33
  WarmCacheHit |     105.66 |     120.02 |     160.01 |     194.42 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.43s
### s1 25c3c800 round 1 load 46.78
  Eager        |     468.31 |     426.89 |     670.66 |     922.04 |       0.52
  WarmCacheHit |     117.30 |     114.89 |     146.67 |     170.64 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.34s
### s1 8392046f round 1 load 46.78
  Eager        |     418.71 |     381.46 |     623.63 |     706.82 |       0.58
  WarmCacheHit |     103.65 |     102.90 |     128.03 |     153.18 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.32s
### s1 27373d97 round 2 load 43.20
  Eager        |     406.36 |     394.34 |     533.52 |     741.04 |       0.60
  WarmCacheHit |     108.48 |     107.21 |     135.06 |     161.65 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.31s
### s1 8392046f round 2 load 43.20
  Eager        |     416.76 |     399.78 |     538.07 |     612.43 |       0.59
  WarmCacheHit |     106.33 |     105.95 |     131.59 |     155.88 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.31s
### s1 25c3c800 round 2 load 43.20
  Eager        |     369.72 |     360.51 |     444.55 |     487.24 |       0.66
  WarmCacheHit |      98.00 |      94.24 |     126.69 |     158.73 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.29s
### s1 27373d97 round 3 load 40.00
  Eager        |     956.52 |     408.50 |     854.90 |   15394.21 |       0.26
  WarmCacheHit |     105.42 |     103.99 |     130.79 |     168.16 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.38s
### s1 25c3c800 round 3 load 40.00
  Eager        |     430.19 |     368.21 |     525.29 |    1020.06 |       0.57
  WarmCacheHit |     105.35 |     104.47 |     131.01 |     158.78 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.43s
### s1 8392046f round 3 load 40.00
  Eager        |     486.59 |     445.98 |     656.46 |    1173.81 |       0.50
  WarmCacheHit |     118.17 |     117.35 |     148.81 |     188.82 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.62s
### s1 27373d97 round 4 load 37.95
  Eager        |     392.53 |     372.93 |     544.61 |     590.86 |       0.62
  WarmCacheHit |     108.08 |     106.34 |     132.15 |     169.44 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.31s
### s1 8392046f round 4 load 37.95
  Eager        |     378.99 |     365.76 |     452.85 |     674.44 |       0.64
  WarmCacheHit |     110.30 |     108.25 |     133.25 |     176.22 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.30s
### s1 25c3c800 round 4 load 37.95
  Eager        |     390.86 |     374.32 |     484.17 |     782.97 |       0.62
  WarmCacheHit |     112.73 |     111.06 |     140.01 |     163.91 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.32s
### s1 27373d97 round 5 load 42.12
  Eager        |     360.02 |     347.84 |     459.22 |     591.15 |       0.68
  WarmCacheHit |      99.12 |      97.13 |     121.67 |     154.18 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 0.28s
### s1 25c3c800 round 5 load 39.55
  Eager        |     361.11 |     351.03 |     436.48 |     598.79 |       0.68
  WarmCacheHit |      98.25 |      96.53 |     120.36 |     157.83 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.28s
### s1 8392046f round 5 load 39.55
  Eager        |     359.51 |     347.95 |     435.32 |     623.96 |       0.68
  WarmCacheHit |      99.79 |      96.16 |     125.22 |     165.52 |        n/a
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.28s
```

---

## Live Ubuntu 24.04 Image Cold Start via Worker Pager (`image_pager_bench`)

End-to-end start-to-exit of a workload reading Ubuntu 24.04's `bash`, loader, `libc.so.6`, `libtinfo.so.6`, `/etc/ld.so.cache`, and listing `/etc` from the pinned Ubuntu 24.04 root (`2,562` files, `171` blobs, `75.5 MiB` in store; `99.1 MiB` whole-image charge at 256 KiB units), comparing:
- `a-local`: `rvisor-warden --image --blob-dir` (local blob dir, warm host page cache).
- `b-pager-warm`: `rvisor-warden --image --pager-socket` (warm pager cache, 0 S3 requests).
- `c-pager-cold` / `c-pager-cold@1024KiB`: fresh empty pager cache over `MockS3Server` with `20 ms` injected per-request latency (256 KiB vs 1 MiB fetch unit).
- `d-pager-cold+profile` / `d-pager-cold+profile@1024KiB`: same as `c`, with the working set recorded from a prior boot (`24` ranges, `5.42 MiB`) queued via admin `PREFETCH` just before starting the warden.
- `e-runsc`: `runsc release-20261123.2 --platform=systrap --rootless --network=none do --root <tree>` on the exact same locally present tree.

- **Command:** `cargo test --release -p rvisor-warden --test image_pager_bench -- --ignored --nocapture --test-threads=1` (3 back-to-back runs, each 1 warm-up + 5 interleaved rotated rounds)
- **Commit:** `storage-image-via-pager` (over `4b79753d` merged with `main` `681a1881`)
- **Toolchain & build profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Machine:** AMD Ryzen 9 9950X3D (16 cores / 32 threads, `x86_64`), 78 GiB RAM, Ubuntu 24.04 under WSL2 (`Linux 6.18.58.1-microsoft-standard-WSL2`), shared host (1-min load average 5.82–13.73)
- **Exit status:** `0` for all 3 runs

### Raw Output (3 Runs)

```text
Run 1 (load 6.24-6.69):
| column | median ms | min-max ms | S3 requests | MiB from S3 | job charge MiB |
|---|---|---|---|---|---|
| a-local | 24.8 | 24.3-30.2 | 0,0,0,0,0 | 0.00 | 0.0 |
| b-pager-warm | 28.5 | 26.4-32.1 | 0,0,0,0,0 | 0.00 | 13.8 |
| c-pager-cold | 819.8 | 816.3-826.2 | 38,38,38,38,38 | 5.42 | 13.8 |
| d-pager-cold+profile | 301.8 | 299.5-305.0 | 39,39,39,39,39 | 5.42 | 13.8 |
| c-pager-cold@1024KiB | 530.5 | 526.0-532.1 | 24,24,24,24,24 | 6.17 | 17.1 |
| d-pager-cold+profile@1024KiB | 303.2 | 302.2-305.5 | 25,25,25,25,25 | 6.17 | 17.1 |
| e-runsc | 62.4 | 55.8-66.0 | 0,0,0,0,0 | 0.00 | 0.0 |

Run 2 (load 5.82-11.01, brief host contention spike during rounds 4-5):
| column | median ms | min-max ms | S3 requests | MiB from S3 | job charge MiB |
|---|---|---|---|---|---|
| a-local | 50.6 | 27.6-182.3 | 0,0,0,0,0 | 0.00 | 0.0 |
| b-pager-warm | 40.6 | 28.7-108.0 | 0,0,0,0,0 | 0.00 | 13.8 |
| c-pager-cold | 910.3 | 821.6-1024.9 | 38,38,38,38,38 | 5.42 | 13.8 |
| d-pager-cold+profile | 320.0 | 303.1-328.8 | 39,39,39,39,39 | 5.42 | 13.8 |
| c-pager-cold@1024KiB | 568.8 | 530.5-680.0 | 24,24,24,24,24 | 6.17 | 17.1 |
| d-pager-cold+profile@1024KiB | 323.8 | 303.7-410.6 | 25,25,25,25,25 | 6.17 | 17.1 |
| e-runsc | 101.5 | 69.2-153.6 | 0,0,0,0,0 | 0.00 | 0.0 |

Run 3 (load 12.39-13.73):
| column | median ms | min-max ms | S3 requests | MiB from S3 | job charge MiB |
|---|---|---|---|---|---|
| a-local | 25.4 | 25.3-26.4 | 0,0,0,0,0 | 0.00 | 0.0 |
| b-pager-warm | 27.5 | 27.4-32.0 | 0,0,0,0,0 | 0.00 | 13.8 |
| c-pager-cold | 824.9 | 823.8-871.2 | 38,38,38,38,38 | 5.42 | 13.8 |
| d-pager-cold+profile | 303.0 | 300.9-308.1 | 39,39,39,39,39 | 5.42 | 13.8 |
| c-pager-cold@1024KiB | 532.7 | 529.0-534.9 | 24,24,24,24,24 | 6.17 | 17.1 |
| d-pager-cold+profile@1024KiB | 305.0 | 303.7-306.8 | 25,25,25,25,25 | 6.17 | 17.1 |
| e-runsc | 63.5 | 60.0-68.9 | 0,0,0,0,0 | 0.00 | 0.0 |
```

### Decision

- **Keep `DEFAULT_FETCH_UNIT = 256 KiB`:** With working-set profile prefetch (`d-pager-cold+profile`), 256 KiB (`301.8–320.0 ms`) and 1 MiB (`303.2–323.8 ms`) finish in the same time, while 256 KiB transfers 12% fewer bytes (`5.42` vs `6.17 MiB`, just 7.2% of the 75.5 MiB Ubuntu root) and charges 19% less job quota (`13.8` vs `17.1 MiB`).
- **Working-set profile prefetch cuts cold S3 boot by 2.72x–2.84x** (`819.8–910.3 ms` -> `301.8–320.0 ms` at 20 ms RTT) with identical transferred bytes (`5.42 MiB`).
- **Warm pager boot (`27.5–40.6 ms`) adds ~2–4 ms over local blob dir (`24.8–50.6 ms`)** and stays **2.19x–2.50x faster than `runsc` (`62.4–101.5 ms`)** on the same locally present Ubuntu tree.
- Not measured: real WAN AWS S3 (see `#533`), `arm64` Linux, or dynamic `/bin/bash` init directly (waits on kernel `#430`).

---

## Native `arm64` Linux Hardware Run — `rvisor-worker-pager::bench` (AWS Graviton3, Issue `#828` / `#139`)

Reproducible native `aarch64` hardware run settling `VerifyMode::{Eager, Lazy, SkipTrusted}`, fetch-unit sweep, `PutMemfd` upload vs dedupe hit, latency-injected prefetch speedup, and 32-job concurrent warm resolve scaling on AWS Graviton3 (`Neoverse-V1`).

### Command

```sh
cargo test --release -p rvisor-worker-pager --test bench -- --ignored --nocapture --test-threads=1
```

### Environment

- **Commit:** `d1fab8803db079cb9582b9eaa87ab93c24058399` (`main`)
- **Build profile:** `--release` (optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Machine:** AWS EC2 `c7g.xlarge` spot (`aarch64`, 4 vCPU AWS Graviton3 `Neoverse-V1`, 8 GiB RAM)
- **OS / Kernel:** Ubuntu 24.04.5 LTS (`aarch64`), Linux `7.0.0-1018-aws aarch64`
- **Source run:** Issue `#828` (exited `0`)

### Verbatim Raw Output

```text
running 4 tests
test bench_cold_vs_prefetched_latency_injected_s3 ... 
=== 4. LATENCY-INJECTED S3 (2 ms RTT, 16 x 256 KiB working set) ===
  cold sequential faults:   46.09 ms | after WorkingSetList prefetch:    0.43 ms (106.0x speedup)
ok
test bench_concurrent_warm_resolve ... 
=== 5. CONCURRENT WARM CACHE-HIT RESOLVE (distinct jobs, 256 KiB units) ===
  path   | blobs    | jobs |   resolves/s |   p50 (us) |   p99 (us)
  ring   | one      |    2 |        92557 |      20.98 |      26.29
  ring   | one      |    8 |       158260 |      46.53 |     104.33
  ring   | one      |   32 |       150036 |     196.79 |     359.55
  ring   | one each |    2 |        91398 |      21.26 |      27.95
  ring   | one each |    8 |       170405 |      34.84 |     107.59
  ring   | one each |   32 |       158374 |     172.01 |     406.69
  direct | one      |    2 |       478966 |       4.08 |       4.58
  direct | one      |    8 |       724416 |       4.75 |     147.46
  direct | one      |   32 |       704655 |       5.45 |     513.08
  direct | one each |    2 |       554143 |       3.52 |       3.97
  direct | one each |    8 |       728590 |       4.30 |      98.92
  direct | one each |   32 |       749049 |       4.38 |     583.50
ok
test bench_fetch_unit_sweep_and_put_memfd ... 
=== 2. FETCH UNIT SWEEP: EAGER COLD RESOLVE OVER RingPair (32 MiB total) ===
    unit_kib |   units |  mean (us) |   p99 (us) |      GiB/s
          64 |     512 |     522.00 |     950.82 |       0.12
         128 |     256 |     542.75 |    1745.51 |       0.22
         256 |     128 |     526.46 |     911.74 |       0.46
         512 |      64 |     643.48 |     937.32 |       0.76
        1024 |      32 |     808.92 |    1030.10 |       1.21

=== 3. PutMemfd PRIVATE-COPY UPLOAD VS FRESHNESS-F DEDUPE HIT (1 MiB, n=64) ===
  cold upload (pread+hash+put) | mean=  899.85 us | p50=  885.83 us | p99= 1220.13 us
  dedupe hit  (pread+hash+hit) | mean=  521.34 us | p50=  516.96 us | p99=  822.77 us
ok
test bench_verify_modes_and_cache_hit_latency ... 
=== 1. VERIFY MODE: COLD 256 KiB FETCH OVER RingPair (128 units, release) ===
  mode         |  mean (us) |   p50 (us) |   p95 (us) |   p99 (us) |      GiB/s
  Eager        |     574.31 |     417.70 |     936.81 |     957.32 |       0.43
  WarmCacheHit |      20.22 |      19.98 |      22.18 |      25.97 |        n/a
  Lazy         |     529.18 |     304.42 |     932.69 |     942.83 |       0.46
  SkipTrusted  |     530.88 |     262.67 |     940.69 |     958.73 |       0.46
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 4.74s
```

### Decisions Confirmed on Native `arm64`

1. **`VerifyMode::Eager` remains the right default on `arm64`:** Cold `256 KiB` eager resolve adds only `+45.1 µs` mean (`574.31` vs `529.18 µs`, `+8.5%`) / `+113.3 µs` p50 (`417.70` vs `304.42 µs`) over `Lazy`, and identical `p99` (`957.32` vs `942.83 µs`), which is negligible relative to remote S3 RTT while preventing unverified cache poisoning.
2. **Warm cache hits & concurrency scale cleanly on 4-vCPU Graviton3:** Single-client warm resolve over `RingPair` + `SCM_RIGHTS` takes **`19.98 µs` p50** (`25.97 µs` p99); concurrent warm resolves saturate 4 vCPUs at **`158k–170k resolves/s`** over `RingPair` at `8` jobs (`150k–158k resolves/s` at `32` jobs) and **`705k–749k resolves/s`** (`3.52–5.45 µs` p50) direct at `32` jobs, with no contention cliff between shared-blob (`one`) and distinct-blob (`one each`) workloads.
3. **`WorkingSetList` prefetch delivers `106.0×` speedup (`46.09 ms -> 0.43 ms`)** against 2 ms RTT S3 on native `arm64`.
4. **Not measured in this run:** Real WAN AWS S3 cross-host `BlobProfile` prefetch (recorded below in `#1068`) and 64-core bare-metal Linux scaling (run used a 4-vCPU `c7g.xlarge` instance).

---

## Real AWS S3 Cross-Host `BlobProfile` (`RVBP`) Prefetch (EC2 `c7i.large` + AWS S3 `us-east-1`, `#1068`)

Recorded from the unattended AWS run in Issue `#1068` (Run 3a follow-up to `#828`) comparing two independent `PagerDaemon` instances sharing a real AWS S3 bucket in `us-east-1`: Worker A executes a `4 MiB` (`16 × 256 KiB`) working set across `32 × 512 KiB` (`16 MiB` total) blobs and uploads a tenant-scoped `BlobProfile` (`RVBP`), then Worker B boots with an empty local cache and runs cold demand vs 8-worker parallel `BlobProfile` prefetch vs local warm cache hit.

- **Commit:** `6fa6f10fe3a608bfa1a04555daf30526e75d0c20`
- **Machine:** AWS EC2 `c7i.large` (2 vCPU Intel Xeon Platinum 8488C, 4 GiB RAM) in `us-east-1c`
- **S3 target:** `https://s3.us-east-1.amazonaws.com` (`us-east-1`, virtual-hosted style `path_style=false`, scoped temporary EC2 IAM profile via IMDSv2; bucket name redacted as `<BENCH_BUCKET>`)
- **OS / Kernel:** Ubuntu 24.04.5 LTS (`Linux 7.0.0-1018-aws x86_64`)
- **Toolchain / Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `--release`
- **Command:**

```sh
RVISOR_PAGER_S3_ENDPOINT="https://s3.us-east-1.amazonaws.com" \
RVISOR_PAGER_S3_REGION="us-east-1" \
RVISOR_PAGER_S3_BUCKET="<BENCH_BUCKET>" \
RVISOR_PAGER_S3_PATH_STYLE="false" \
cargo test --release -p rvisor-worker-pager --test cross_host_prefetch_bench -- --ignored --nocapture --test-threads=1
```

### Summary (3-Trial Median [Min..Max], `16 MiB` total / `4 MiB` working set, 8 prefetch workers)

| Variant | Wall Time (ms) | Speedup | S3 Requests |
|---|---:|---:|---|
| Worker B cold (no profile, on-demand) | `1120.00` `[1035.61..1246.45]` | `1.00×` | `GET=32 HEAD=16 PUT=0` (total `48`) |
| Worker B cold + `RVBP` profile prefetch | **`281.55`** `[265.57..297.13]` | **`3.98×`** | `GET=34 HEAD=17 PUT=0` (total `51`; resolve: **`0`**) |
| Worker B warm cache (local hit) | **`1.55`** `[1.46..1.84]` | **`722.05×`** | `GET=0 HEAD=0 PUT=0` (total `0`) |

Breakdown of `Worker B cold + RVBP profile prefetch` median: parallel prefetch **`279.86 ms`** + warm resolve **`1.76 ms`** (`0` post-prefetch S3 `GET`/`HEAD` requests).

### Raw Output (`cross_host_prefetch_bench`, real AWS S3 `us-east-1`)

```text
running 1 test

=== M4 CROSS-HOST PAGER COLD-FETCH VS RVBP PROFILE PREFETCH (3 TRIALS) ===
backend          : remote-s3 (endpoint=https://s3.us-east-1.amazonaws.com, bucket=<BENCH_BUCKET>, prefix=rvisor-pager-bench/5bac0326a6c2d44c/, path_style=false)
workload         : 32 x 512 KiB blobs (16 MiB total), 16 x 256 KiB working set (4 MiB)
prefetch_workers : 8
trial 1: cold=1246.45ms | cold+prefetch=265.57ms (prefetch=263.55ms + resolve=2.02ms) | warm=1.84ms
trial 2: cold=1120.00ms | cold+prefetch=297.13ms (prefetch=295.37ms + resolve=1.76ms) | warm=1.55ms
trial 3: cold=1035.61ms | cold+prefetch=281.55ms (prefetch=279.86ms + resolve=1.69ms) | warm=1.46ms

variant                                    |   wall_ms med [min..max] |   speedup | S3 requests
-------------------------------------------+--------------------------+-----------+-------------------------------------
Worker B cold (no profile, on-demand)      | 1120.00 [1035.61..1246.45] |     1.00x | GET=32 HEAD=16 PUT=0 (total=48)
Worker B cold + RVBP profile prefetch      | 281.55 [265.57..297.13] |     3.98x | GET=34 HEAD=17 PUT=0 (total=51) (resolve: GET=0 HEAD=0 PUT=0 (total=0))
  (breakdown: parallel prefetch=279.86ms + warm resolve=1.76ms)
Worker B warm cache (local hit)            |   1.55 [  1.46..  1.84] |   722.05x | GET=0 HEAD=0 PUT=0 (total=0)
[cleanup] purged 134 object versions under remote prefix "rvisor-pager-bench/5bac0326a6c2d44c/"
.
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2 filtered out; finished in 10.30s
```

### Decision Confirmed on Real AWS S3

1. **Tenant-scoped `BlobProfile` (`RVBP`) prefetch delivers a `3.98×` cold-start speedup on real AWS S3 (`1,120.00 ms -> 281.55 ms` median, non-overlapping spreads `[1,035.61..1,246.45]` vs `[265.57..297.13] ms`):** With 8 prefetch workers over `RustlsHttpTransport` (HTTP/1.1 keep-alive + TLS session reuse), Worker B absorbs almost all S3 round-trip latency up front (`279.86 ms`), resolves the entire `4 MiB` working set locally in **`1.76 ms`** with **`0` post-prefetch S3 calls**, and incurs only `+3` S3 requests (`1 HEAD + 2 GET` to fetch the profile index and blob).
2. **Warm local pager cache hits are `722.05×` faster than cold on-demand S3 (`1.55 ms` vs `1,120.00 ms`):** Confirms the value of retaining warm working sets in `PagerCache` under `--max-tenant-bytes`.
3. **Not measured in this run:** Cross-region WAN S3 latency (this run measured in-region `us-east-1c` -> `s3.us-east-1.amazonaws.com`; cross-region RTT multiplies sequential demand latency proportionally more than parallel prefetch).

---

## Warm Cached Page-Read Round Trip vs Client Ring Spin Policy (Issue #1546)

Measures a warm cache-hit `PagerClient::resolve_blob` round trip (4 KiB range across 16 pre-warmed 256 KiB fetch units) through the real `PagerClient` and `PagerDaemon` over `RingPair` + `SCM_RIGHTS`, varying the client ring's pre-sleep spin policy (`iter=0`, `iter=128` default, `iter=4096`, `time=20us`) while the daemon ring stays at the shipped default (`DEFAULT_SPIN_ITERS = 128`).

### Command

```sh
cargo test --release -p rvisor-worker-pager --test bench bench_warm_resolve_spin_policy -- --ignored --nocapture --test-threads=1
```

### Environment

- **Commit:** `68ec349719f45e72965bbc3dbb60416a03e73f58` (`storage/ring-spin-measure`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`optimized`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **Host load (`uptime`):** before `41.27, 44.50, 50.45`; after `41.27, 44.50, 50.45` (192 vCPUs, shared and active; run immediately after `rvisor-ring::bench_spin_policy_vs_service_time`)

### Summary (3 Repetitions, median `[min..max]`, `n = 2000`/policy)

| Client ring policy | p50 (µs) | p95 (µs) | p99 (µs) | Client `wake_frac` | Daemon `srv_wake` |
|---|---:|---:|---:|---:|---:|
| `iter=0` | `28.13 [15.24..36.06]` | `40.80 [31.26..46.89]` | `48.53 [39.23..57.38]` | `1.0000 [1.0000..1.0000]` | `0.9970 [0.9965..0.9980]` |
| `iter=128` (default) | `15.12 [13.74..35.82]` | `37.52 [30.93..46.26]` | `45.87 [37.38..54.51]` | `0.9990 [0.9985..0.9990]` | `0.9995 [0.9965..0.9995]` |
| `iter=4096` | `12.63 [ 9.95..15.82]` | `20.38 [13.35..31.67]` | `25.07 [20.07..41.03]` | `0.0000 [0.0000..0.0030]` | `1.0000 [0.9935..1.0000]` |
| `time=20us` | `13.38 [ 9.92..15.21]` | `24.28 [12.71..26.30]` | `39.04 [19.19..42.42]` | `0.0290 [0.0010..0.0305]` | `0.9960 [0.9845..0.9970]` |

### Reading

- **The shipped default (`iter=128`, ~2.87 µs on this host) pays a client `eventfd` wake on 99.85–99.90% of warm cached page reads.** A warm pager resolve (`openat` + `flock` + `SCM_RIGHTS` send) takes longer than ~2.9 µs, so `iter=128` expires and sleeps in `poll(2)` on nearly every call, matching `iter=0` in wake fraction (`0.9990` vs `1.0000`) and tail latency (`p95 37.52` vs `40.80 µs`, `p99 45.87` vs `48.53 µs`).
- **`time=20us` avoids 97–99.9% of client wakes (`wake_frac 0.0010..0.0305`), and `iter=4096` (~106 µs on this host) avoids 99.7–100% (`0.0000..0.0030`).**
- **Daemon-side wakes:** With the daemon ring left at the default `iter=128`, `srv_wake` stays at `0.9845..1.0000` across all client policies because client-side `recv_all_fds` + fd `close` + next request encode exceeds ~2.9 µs. That daemon wake falls inside every round trip measured here, under every client policy: no client setting removes it, and the daemon ring's policy was not varied.
- **Spread vs gaps:** On client wake fraction, the gap (~97–100 percentage points) is orders of magnitude larger than the spread (`<= 0.03`). On `p95`, `time=20us` (`12.71..26.30 µs`) is completely below `iter=0` (`31.26..46.89 µs`) and `iter=128` (`30.93..46.26 µs`). On `p50` alone, the shared host's wakeup variance (`13.74..35.82 µs` for `iter=128` vs `9.95..15.82 µs` for `iter=4096` and `9.92..15.21 µs` for `time=20us`) causes slight range overlap across repetitions even though `iter=4096` and `time=20us` beat `iter=128` on rep 1 and rep 3.
- **Decided (storage lead, #1770):** `DEFAULT_SPIN_ITERS` stays `128`, because the ring's other users were not measured (`crates/rvisor-ring/BENCHMARKS.md`). The pager client's ring is moved to `SpinPolicy::Duration` of `20 µs` in this pull request (see the concurrent warm and cold S3 decision below). A time budget rather than `iter=4096`: the iteration count lasted `92–106 µs` on this host across two invocations, several times this round trip, and its length follows the CPU.
- **Not run:** `arm64`; an idle host (shared cloud VM, load average ~41 across 192 vCPUs in this invocation, ~9 in the second one below); any change to the daemon ring's spin.

### Raw Output (All 3 Repetitions)

```text
running 1 test
test bench_warm_resolve_spin_policy ... 

=== 6. WARM CACHE-HIT PAGE RESOLVE VS CLIENT RING SPIN POLICY (release, 3 reps, n=2000/policy) ===

--- Repetition 1/3 ---
  policy     |     n |   p50_us |   p95_us |   p99_us | wake_frac |  srv_wake
  iter=0     |  2000 |    36.06 |    46.89 |    57.38 |    1.0000 |    0.9980
  iter=128   |  2000 |    35.82 |    46.26 |    54.51 |    0.9985 |    0.9995
  iter=4096  |  2000 |     9.95 |    13.35 |    20.07 |    0.0000 |    1.0000
  time=20us  |  2000 |    13.38 |    24.28 |    42.42 |    0.0305 |    0.9845

--- Repetition 2/3 ---
  policy     |     n |   p50_us |   p95_us |   p99_us | wake_frac |  srv_wake
  iter=0     |  2000 |    28.13 |    40.80 |    48.53 |    1.0000 |    0.9965
  iter=128   |  2000 |    13.74 |    37.52 |    45.87 |    0.9990 |    0.9995
  iter=4096  |  2000 |    15.82 |    31.67 |    41.03 |    0.0030 |    0.9935
  time=20us  |  2000 |    15.21 |    26.30 |    39.04 |    0.0290 |    0.9970

--- Repetition 3/3 ---
  policy     |     n |   p50_us |   p95_us |   p99_us | wake_frac |  srv_wake
  iter=0     |  2000 |    15.24 |    31.26 |    39.23 |    1.0000 |    0.9970
  iter=128   |  2000 |    15.12 |    30.93 |    37.38 |    0.9990 |    0.9965
  iter=4096  |  2000 |    12.63 |    20.38 |    25.07 |    0.0000 |    1.0000
  time=20us  |  2000 |     9.92 |    12.71 |    19.19 |    0.0010 |    0.9960

--- 3-Repetition Summary (median [min..max]) ---
  policy     |   p50_us med [min..max] |   p95_us med [min..max] |   p99_us med [min..max] |     wake med [min..max] | srv_wake med [min..max]
  iter=0     |  28.13 [ 15.24.. 36.06] |  40.80 [ 31.26.. 46.89] |  48.53 [ 39.23.. 57.38] | 1.0000 [1.0000..1.0000] | 0.9970 [0.9965..0.9980]
  iter=128   |  15.12 [ 13.74.. 35.82] |  37.52 [ 30.93.. 46.26] |  45.87 [ 37.38.. 54.51] | 0.9990 [0.9985..0.9990] | 0.9995 [0.9965..0.9995]
  iter=4096  |  12.63 [  9.95.. 15.82] |  20.38 [ 13.35.. 31.67] |  25.07 [ 20.07.. 41.03] | 0.0000 [0.0000..0.0030] | 1.0000 [0.9935..1.0000]
  time=20us  |  13.38 [  9.92.. 15.21] |  24.28 [ 12.71.. 26.30] |  39.04 [ 19.19.. 42.42] | 0.0290 [0.0010..0.0305] | 0.9960 [0.9845..0.9970]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 1.04s
```

### Second Invocation (same benchmark code and host, lower load)

Run by the storage lead directly after the second invocation recorded in `crates/rvisor-ring/BENCHMARKS.md`: the same command at `b241ce49` (benchmark code unchanged since `68ec3497`), same toolchain, `--release`. Host load (`uptime`) before: `9.18, 11.43, 20.48`; the reading after was not kept.

```text
running 1 test
test bench_warm_resolve_spin_policy ... 
=== 6. WARM CACHE-HIT PAGE RESOLVE VS CLIENT RING SPIN POLICY (release, 3 reps, n=2000/policy) ===

--- Repetition 1/3 ---
  policy     |     n |   p50_us |   p95_us |   p99_us | wake_frac |  srv_wake
  iter=0     |  2000 |    36.53 |    46.78 |    51.76 |    1.0000 |    0.9980
  iter=128   |  2000 |    34.93 |    43.98 |    51.13 |    0.9960 |    0.9955
  iter=4096  |  2000 |     9.79 |    14.85 |    19.93 |    0.0000 |    0.9855
  time=20us  |  2000 |     9.78 |    10.97 |    18.86 |    0.0020 |    0.9975

--- Repetition 2/3 ---
  policy     |     n |   p50_us |   p95_us |   p99_us | wake_frac |  srv_wake
  iter=0     |  2000 |    35.25 |    44.01 |    49.71 |    1.0000 |    0.9985
  iter=128   |  2000 |    36.35 |    47.13 |    52.59 |    0.9995 |    0.9995
  iter=4096  |  2000 |     9.52 |    11.51 |    18.47 |    0.0000 |    0.9885
  time=20us  |  2000 |     9.76 |    12.09 |    18.34 |    0.0000 |    0.9850

--- Repetition 3/3 ---
  policy     |     n |   p50_us |   p95_us |   p99_us | wake_frac |  srv_wake
  iter=0     |  2000 |    36.34 |    45.56 |    52.48 |    1.0000 |    0.9995
  iter=128   |  2000 |    36.55 |    45.55 |    52.38 |    1.0000 |    1.0000
  iter=4096  |  2000 |     9.54 |    10.86 |    19.28 |    0.0000 |    0.9985
  time=20us  |  2000 |    12.02 |    18.19 |    21.69 |    0.0030 |    0.9985

--- 3-Repetition Summary (median [min..max]) ---
  policy     |   p50_us med [min..max] |   p95_us med [min..max] |   p99_us med [min..max] |     wake med [min..max] | srv_wake med [min..max]
  iter=0     |  36.34 [ 35.25.. 36.53] |  45.56 [ 44.01.. 46.78] |  51.76 [ 49.71.. 52.48] | 1.0000 [1.0000..1.0000] | 0.9985 [0.9980..0.9995]
  iter=128   |  36.35 [ 34.93.. 36.55] |  45.55 [ 43.98.. 47.13] |  52.38 [ 51.13.. 52.59] | 0.9995 [0.9960..1.0000] | 0.9995 [0.9955..1.0000]
  iter=4096  |   9.54 [  9.52..  9.79] |  11.51 [ 10.86.. 14.85] |  19.28 [ 18.47.. 19.93] | 0.0000 [0.0000..0.0000] | 0.9885 [0.9855..0.9985]
  time=20us  |   9.78 [  9.76.. 12.02] |  12.09 [ 10.97.. 18.19] |  18.86 [ 18.34.. 21.69] | 0.0020 [0.0000..0.0030] | 0.9975 [0.9850..0.9985]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.89s
```

The two invocations agree on what the client does. With the default of 128 iterations it takes an `eventfd` wake on `99.6–100%` of warm round trips here and on `99.85–99.90%` in the first; with 4096 iterations or a 20 µs budget, on at most `0.3%` here and at most `3.1%` in the first.

They differ on what that wake costs at the median. In the first invocation the default's p50 was `15.12 µs` with repetitions from `13.74` to `35.82`, overlapping the others. Here it is `36.35 µs [34.93..36.55]` against `9.78 [9.76..12.02]` for the 20 µs budget and `9.54 [9.52..9.79]` for 4096 iterations: at least `22.9 µs` between the ranges, each `2.3 µs` wide or less. p95 is lower with the budget in both (here `12.09 [10.97..18.19]` against `45.55 [43.98..47.13]`). So the wake is certain, and its price at the median on this shared host went from about `2 µs` (first invocation, `15.12` vs `13.38`) to about `27 µs` (this one, `36.35` vs `9.78`).

---

## Concurrent Warm Resolves and Cold Latency-Injected S3 Calls vs Client Ring Spin Policy (`iter=128` vs `time=20us`)

Follow-up measurements before moving `PagerClient`'s ring endpoints from `SpinPolicy::Iters(128)` (`DEFAULT_SPIN_ITERS`) to `SpinPolicy::Duration(20 µs)`:

1. **`bench_concurrent_warm_resolve_spin_policy`:** `1`, `2`, `8`, and `32` client threads, each with its own `PagerClient` connected to one `PagerDaemon`, each resolving 4 KiB ranges round-robin across 4 pre-warmed 256 KiB fetch units of its own blob (`20,000` / `20,000` / `40,000` / `64,000` total measured resolves per cell after pre-warming and 100 warmup resolves per thread). Daemon ring stays at `DEFAULT_SPIN_ITERS = 128`.
2. **`bench_cold_resolve_spin_policy`:** `1` and `8` client threads resolving 100% cold 256 KiB fetch units (unit 0 pre-warmed outside the window so blob size and leaf manifest are cached; every measured resolve verified to issue 1 cold HTTP `GET`) through `MockS3Server` + `S3Store` at `2 ms` (same injected RTT as `bench_cold_vs_prefetched_latency_injected_s3`) and `10 ms` (typical S3 RTT, same as `demo4_pager_kill`).

Whole-process user + system CPU time is read from `/proc/self/stat` (`utime + stime` at Linux `USER_HZ = 100`, `10,000 µs/tick`) across the measured start-barrier to end-barrier window and divided by total resolves (`cpu_us/op`). Tick resolution is `0.50 µs/op` (`1` and `2` threads warm), `0.25 µs/op` (`8` threads warm), `0.16 µs/op` (`32` threads warm), `19.53 µs/op` (`2 ms` 1t and `10 ms` 8t cold), `9.77 µs/op` (`2 ms` 8t cold), and `39.06 µs/op` (`10 ms` 1t cold).

### Commands

```sh
cargo test --release -p rvisor-worker-pager --test bench bench_concurrent_warm_resolve_spin_policy -- --ignored --nocapture --test-threads=1
cargo test --release -p rvisor-worker-pager --test bench bench_cold_resolve_spin_policy -- --ignored --nocapture --test-threads=1
```

### Environment

- **Commit:** `ad9ba662cfad0c58e7f5edd13da780add057af65` (`storage/pager-client-spin-budget`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, `--release` (`optimized`)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **Host load (`uptime`):**
  - Concurrent warm, Invocation 1: before `13.03, 16.50, 15.13`; after `14.79, 16.81, 15.24`
  - Concurrent warm, Invocation 2: before `14.32, 16.64, 15.20`; after `16.22, 16.99, 15.32`
  - Cold S3, Invocation 1: before `16.95, 17.12, 15.38`; after `15.47, 16.82, 15.35`
  - Cold S3, Invocation 2: before `14.96, 16.69, 15.31`; after `10.91, 15.52, 14.97`

### Summary — Concurrent Warm Resolves (3 Repetitions per Invocation, median `[min..max]`)

| Inv | Threads | Policy | p50 (µs) | p95 (µs) | p99 (µs) | resolves/s | Client `wake_frac` | CPU (µs/resolve) |
|---:|---:|---|---:|---:|---:|---:|---:|---:|
| 1 | 1 | `iter=128` | `35.96 [35.17..36.34]` | `44.58 [41.84..44.94]` | `50.72 [47.45..51.55]` | `26213 [26033..27336]` | `0.9993 [0.9991..0.9995]` | `39.00 [38.00..40.00]` |
| 1 | 1 | `time=20us` | `11.04 [ 9.59..13.04]` | `14.96 [10.44..18.55]` | `20.52 [18.28..25.36]` | `81435 [70942..94673]` | `0.0014 [0.0005..0.0061]` | `21.50 [19.00..24.50]` |
| 2 | 1 | `iter=128` | `35.92 [35.55..36.58]` | `44.18 [43.99..44.79]` | `51.84 [50.77..52.23]` | `26740 [26228..27050]` | `0.9987 [0.9983..0.9991]` | `38.50 [38.50..39.50]` |
| 2 | 1 | `time=20us` | `12.49 [ 9.71..13.36]` | `18.05 [16.13..18.88]` | `24.01 [21.99..24.74]` | `70105 [69014..87121]` | `0.0056 [0.0040..0.0071]` | `25.50 [20.50..25.50]` |
| 1 | 2 | `iter=128` | `36.18 [36.14..37.20]` | `43.24 [43.14..44.16]` | `49.48 [48.92..50.58]` | `52420 [51371..53312]` | `0.9989 [0.9982..0.9990]` | `38.50 [38.00..40.00]` |
| 1 | 2 | `time=20us` | `12.01 [10.63..12.86]` | `14.93 [13.77..17.60]` | `21.30 [20.55..24.08]` | `151649 [131187..165870]` | `0.0043 [0.0008..0.0049]` | `23.50 [22.00..25.50]` |
| 2 | 2 | `iter=128` | `37.63 [36.14..39.80]` | `47.65 [45.74..48.98]` | `57.18 [54.09..58.30]` | `50661 [47159..51395]` | `0.9987 [0.9969..0.9992]` | `41.00 [40.00..43.50]` |
| 2 | 2 | `time=20us` | `11.95 [11.85..13.58]` | `14.38 [13.32..18.15]` | `21.84 [20.57..33.11]` | `147045 [126996..153215]` | `0.0029 [0.0007..0.0115]` | `23.50 [23.00..26.50]` |
| 1 | 8 | `iter=128` | `37.87 [37.70..40.08]` | `48.75 [47.70..53.08]` | `61.05 [60.37..67.71]` | `190233 [181955..194129]` | `0.9989 [0.9988..0.9990]` | `41.25 [41.25..44.25]` |
| 1 | 8 | `time=20us` | `14.62 [14.28..15.68]` | `22.52 [21.01..40.01]` | `35.48 [34.27..58.76]` | `435201 [362873..465276]` | `0.0229 [0.0189..0.0989]` | `31.75 [29.00..33.00]` |
| 2 | 8 | `iter=128` | `39.36 [38.81..40.77]` | `51.12 [50.27..58.95]` | `66.22 [63.36..73.89]` | `176671 [172749..184097]` | `0.9985 [0.9970..0.9985]` | `43.00 [42.50..45.25]` |
| 2 | 8 | `time=20us` | `17.17 [15.57..25.05]` | `54.80 [35.07..60.78]` | `71.68 [54.51..76.21]` | `291771 [224162..401293]` | `0.2644 [0.0835..0.4118]` | `41.25 [33.25..48.25]` |
| 1 | 32 | `iter=128` | `80.82 [80.58..80.84]` | `185.82 [184.10..189.06]` | `268.16 [248.16..281.12]` | `314204 [309842..330000]` | `0.9999 [0.9999..1.0000]` | `80.47 [79.84..80.47]` |
| 1 | 32 | `time=20us` | `81.65 [77.75..82.08]` | `188.42 [182.81..190.45]` | `257.88 [257.11..273.93]` | `323156 [322887..335859]` | `0.9279 [0.9273..0.9321]` | `98.28 [96.25..100.94]` |
| 2 | 32 | `iter=128` | `86.35 [85.66..96.32]` | `203.10 [198.26..224.69]` | `305.29 [271.21..322.78]` | `301324 [268724..312349]` | `0.9999 [0.9999..0.9999]` | `87.66 [85.47..95.78]` |
| 2 | 32 | `time=20us` | `92.59 [87.20..96.22]` | `223.12 [204.20..224.25]` | `309.19 [296.74..316.38]` | `292230 [281593..305836]` | `0.9205 [0.9127..0.9356]` | `107.81 [105.00..113.28]` |

### Summary — Cold Latency-Injected S3 Resolves (3 Repetitions per Invocation, median `[min..max]`)

| Inv | S3 RTT | Threads | Policy | p50 (µs) | p95 (µs) | Client `wake_frac` | CPU (µs/resolve) |
|---:|---:|---:|---|---:|---:|---:|---:|
| 1 | `2 ms` | 1 | `iter=128` | `3066.03 [3027.91..3184.75]` | `4144.83 [4130.87..7120.66]` | `1.0000 [1.0000..1.0000]` | `957.03 [937.50..996.09]` |
| 1 | `2 ms` | 1 | `time=20us` | `3087.19 [3086.79..3092.77]` | `4228.21 [4067.71..4275.54]` | `1.0000 [1.0000..1.0000]` | `976.56 [957.03..1015.62]` |
| 2 | `2 ms` | 1 | `iter=128` | `3042.59 [3025.39..3068.05]` | `3636.10 [3619.84..4725.29]` | `1.0000 [1.0000..1.0000]` | `878.91 [859.38..957.03]` |
| 2 | `2 ms` | 1 | `time=20us` | `3026.34 [2992.12..3033.18]` | `3816.04 [3744.91..3877.19]` | `1.0000 [1.0000..1.0000]` | `898.44 [898.44..937.50]` |
| 1 | `2 ms` | 8 | `iter=128` | `2906.57 [2903.86..2948.70]` | `4686.58 [3668.52..6225.94]` | `1.0000 [1.0000..1.0000]` | `937.50 [878.91..947.27]` |
| 1 | `2 ms` | 8 | `time=20us` | `2919.36 [2882.87..2939.93]` | `4399.46 [4016.00..4882.77]` | `1.0000 [1.0000..1.0000]` | `937.50 [869.14..976.56]` |
| 2 | `2 ms` | 8 | `iter=128` | `2914.77 [2911.35..2942.99]` | `4317.02 [4050.89..4524.05]` | `1.0000 [1.0000..1.0000]` | `878.91 [869.14..888.67]` |
| 2 | `2 ms` | 8 | `time=20us` | `2908.91 [2902.87..2927.53]` | `3831.86 [3548.97..3869.82]` | `1.0000 [1.0000..1.0000]` | `888.67 [878.91..898.44]` |
| 1 | `10 ms` | 1 | `iter=128` | `11259.05 [11156.20..11262.01]` | `12581.35 [12305.08..12710.80]` | `1.0000 [1.0000..1.0000]` | `1093.75 [1015.62..1132.81]` |
| 1 | `10 ms` | 1 | `time=20us` | `11219.67 [11218.19..11221.70]` | `12121.11 [12017.84..12811.80]` | `1.0000 [1.0000..1.0000]` | `1054.69 [1015.62..1093.75]` |
| 2 | `10 ms` | 1 | `iter=128` | `11176.93 [11081.71..11239.35]` | `11796.75 [11516.56..12646.67]` | `1.0000 [1.0000..1.0000]` | `976.56 [976.56..1015.62]` |
| 2 | `10 ms` | 1 | `time=20us` | `11136.87 [11048.43..11177.49]` | `11891.37 [11607.06..12429.98]` | `1.0000 [1.0000..1.0000]` | `976.56 [976.56..976.56]` |
| 1 | `10 ms` | 8 | `iter=128` | `11066.91 [11014.92..11112.99]` | `12605.80 [12107.64..12740.67]` | `1.0000 [1.0000..1.0000]` | `996.09 [996.09..1054.69]` |
| 1 | `10 ms` | 8 | `time=20us` | `11071.78 [11023.22..11120.42]` | `12309.35 [12004.60..12555.96]` | `1.0000 [1.0000..1.0000]` | `1035.16 [996.09..1054.69]` |
| 2 | `10 ms` | 8 | `iter=128` | `11055.73 [11046.92..11071.86]` | `12664.86 [11975.74..12821.38]` | `1.0000 [1.0000..1.0000]` | `937.50 [917.97..976.56]` |
| 2 | `10 ms` | 8 | `time=20us` | `11142.75 [11131.30..11177.42]` | `12326.18 [11891.20..12896.95]` | `1.0000 [1.0000..1.0000]` | `1015.62 [996.09..1015.62]` |

### Reading

- **1 and 2 threads warm (clean win on latency, throughput, and CPU):** Across both invocations, `time=20us` cuts client wakes from `0.9969..0.9995` to `0.0005..0.0115`, cutting p50 from `35.17..39.80 µs` to `9.59..13.58 µs` and p95 from `41.84..48.98 µs` to `10.44..18.88 µs` with completely disjoint ranges (a `21.59 µs` gap between those pooled p50 ranges; `> 22 µs` holds per `(threads, invocation)` cell and on pooled p95). Median throughput rises roughly 3× (`26213–26740 -> 70105–81435 resolves/s` at 1 thread; `50661–52420 -> 147045–151649 resolves/s` at 2 threads). Whole-process CPU per resolve actually **drops** (`38.50–39.00 -> 21.50–25.50 µs/op` at 1 thread; `38.50–41.00 -> 23.50 µs/op` at 2 threads), because avoiding the `poll(2)` + `eventfd` sleep/wake kernel path saves more CPU than ~10–12 µs of userspace spinning costs.
- **8 threads warm (p50 and throughput win cleanly; p95/p99 and CPU gaps are NOT established):** Across both invocations, `time=20us` stays cleanly below `iter=128` on p50 (`14.28..25.05 µs` vs `37.70..40.77 µs`) and above it on throughput (`224162..465276` vs `172749..194129 resolves/s`). CPU per resolve is **not established as higher**: it was lower in Invocation 1 (`31.75 [29.00..33.00]` vs `41.25 [41.25..44.25]`) and overlapped in Invocation 2 (`41.25 [33.25..48.25]` vs `43.00 [42.50..45.25]`), where in Invocation 2, Repetition 3, with a wake fraction of `0.4118`, it was `48.25` against `42.50 µs` per resolve. On **p95 and p99**, the two invocations diverge because 8-thread service time sits close to the `20 µs` budget boundary:
  - In Invocation 1, `wake_frac` was `0.0229 [0.0189..0.0989]`, p95 was `22.52 [21.01..40.01] µs` against `48.75 [47.70..53.08] µs`, and p99 was `35.48 [34.27..58.76] µs` against `61.05 [60.37..67.71] µs` (`time=20us` below `iter=128` by more than the spread).
  - In Invocation 2, `wake_frac` rose to `0.2644 [0.0835..0.4118]`. Once more than 5% of resolves cross the 20 µs spin ceiling and then sleep on `eventfd`, tail latency pays both the spin and the wakeup: `time=20us` had higher medians on p95 (`54.80 [35.07..60.78]` vs `51.12 [50.27..58.95] µs`; Repetition 3: `60.78` vs `50.27 µs`) and p99 (`71.68 [54.51..76.21]` vs `66.22 [63.36..73.89] µs`; Repetition 3: `76.21` vs `63.36 µs`). Across both invocations combined, `time=20us` overlaps `iter=128` on both p95 (`[21.01..60.78]` vs `[47.70..58.95] µs`) and p99 (`[34.27..76.21]` vs `[60.37..73.89] µs`), so neither a tail improvement nor a latency regression is established beyond the spread at 8 threads.
- **32 threads warm (saturated daemon; no latency regression established beyond the spread, CPU rises by `+17.81` and `+20.15 µs/op`):** At 32 threads, warm round trips average `80–96 µs` p50, exceeding the 20 µs budget on `91.3–93.6%` of calls (`wake_frac 0.9127..0.9356` vs `0.9999..1.0000`). `time=20us` had higher medians on p50 (`81.65 [77.75..82.08]` vs `80.82 [80.58..80.84]` in Inv 1; `92.59 [87.20..96.22]` vs `86.35 [85.66..96.32]` in Inv 2), p95 (`188.42 [182.81..190.45]` vs `185.82 [184.10..189.06]` in Inv 1; `223.12 [204.20..224.25]` vs `203.10 [198.26..224.69]` in Inv 2), and Inv 2 p99 (`309.19 [296.74..316.38]` vs `305.29 [271.21..322.78]`; Inv 1 p99 was `257.88 [257.11..273.93]` vs `268.16 [248.16..281.12]`), while all latency and throughput ranges (`323156 [322887..335859]` vs `314204 [309842..330000]` in Inv 1; `292230 [281593..305836]` vs `301324 [268724..312349]` in Inv 2) overlap in both invocations, so no latency regression is established beyond the spread. Whole-process CPU/op rises cleanly outside the spread by `+17.81 µs/op` in Inv 1 (`98.28 [96.25..100.94]` vs `80.47 [79.84..80.47]`) and `+20.15 µs/op` in Inv 2 (`107.81 [105.00..113.28]` vs `87.66 [85.47..95.78]`), matching the expected ~17 µs difference between a 20 µs spin and `iter=128` (~2.87 µs).
- **Cold latency-injected S3 calls (`2 ms` and `10 ms`, 1 and 8 threads):** Every call wakes on `eventfd` under both policies (`wake_frac = 1.0000`). Nothing in the cold rows is established across both invocations: once Invocation 1 and Invocation 2 are pooled, `time=20us` and `iter=128` overlap on p50, p95, and CPU in every cell, so no latency regression is established beyond the spread. There are three single-invocation disjoint exceptions, all in Invocation 2, and all three overlap once the two invocations are pooled:
  - `2 ms`, 8 clients, Invocation 2 p95 is disjoint and lower with `time=20us` (`3831.86 [3548.97..3869.82]` against `4317.02 [4050.89..4524.05]`), overlapping when pooled with Invocation 1 (`[3548.97..4882.77]` against `[3668.52..6225.94]`);
  - `10 ms`, 8 clients, Invocation 2 p50 is disjoint and higher with `time=20us` (`11142.75 [11131.30..11177.42]` against `11055.73 [11046.92..11071.86]`), overlapping when pooled (`[11023.22..11177.42]` against `[11014.92..11112.99]`);
  - `10 ms`, 8 clients, Invocation 2 CPU is disjoint and higher with `time=20us` (`1015.62 [996.09..1015.62]` against `937.50 [917.97..976.56]`), overlapping when pooled (`[996.09..1054.69]` against `[917.97..1054.69]`).
  - **Cold CPU resolution:** The cold benchmark cannot resolve the budget's CPU cost. One tick of the 100 Hz `/proc/self/stat` CPU clock is `9.77` (`2 ms` 8t, `1024` ops) to `39.06 µs` (`10 ms` 1t, `256` ops; `19.53 µs` at `2 ms` 1t and `10 ms` 8t, `512` ops) per resolve in those cells, against an expected extra spin cost of about 17 µs per call (`20 µs` less ~2.87 µs for `iter=128`), on top of `878.91–1093.75 µs/op` of baseline cold-fetch CPU (HTTP + `MockS3Server` + SHA-256 verify + cache write/rename). A cold `resolve_blob` therefore pays up to one budget of CPU that this record does not show; the 32-client warm rows are the measurement of that cost (`+17.81` and `+20.15 µs` per resolve).
- **Decision (storage lead — `PagerClient` moved to `SpinPolicy::Duration(20 µs)` for cacheable and local calls):** The previous round applied the brief's rule and did not make the change because one clause failed: at 8 client threads warm, p95 with `time=20us` was below `iter=128` in Invocation 1 (`22.52 [21.01..40.01]` vs `48.75 [47.70..53.08] µs`) and overlapped it in Invocation 2 (`54.80 [35.07..60.78]` vs `51.12 [50.27..58.95] µs`; combined `[21.01..60.78]` vs `[47.70..58.95] µs`). After reading this record, the storage lead decided to move `PagerClient` to `SpinPolicy::Duration(20 µs)` (`PAGER_CLIENT_SPIN_BUDGET`) on both ring halves for cacheable and local daemon calls, leaving the daemon side and `default_pager_ring_config` untouched, and keeping `SpinPolicy::Iters(DEFAULT_SPIN_ITERS)` (`128`) on calls that always wait on the network, a store write, or an uncached peer copy, for these reasons:
  - At 1 and 2 clients warm, p50 and p95 fall with disjoint ranges in both invocations (a `21.59 µs` gap between pooled p50 ranges, and `> 22 µs` per `(threads, invocation)` cell and on pooled p95), throughput is about three times higher, and CPU per resolve is lower.
  - At 8 clients warm, p50 falls by more than 13 µs (`14.28..15.68` vs `37.70..40.08 µs` in Inv 1; `15.57..25.05` vs `38.81..40.77 µs` in Inv 2) and throughput rises, with disjoint ranges in both invocations; CPU per resolve is not established as higher (lower in Inv 1, overlapping in Inv 2, where in Invocation 2, Repetition 3, with a wake fraction of `0.4118`, it was `48.25` against `42.50 µs` per resolve). On p95 and p99, `time=20us` was lower in Inv 1 and had higher overlapping medians in Inv 2 (`p95 54.80 [35.07..60.78]` vs `51.12 [50.27..58.95] µs`; `p99 71.68 [54.51..76.21]` vs `66.22 [63.36..73.89] µs`), so no latency regression is established beyond the spread; the rule's 8-thread p95 clause asked for more than the decision needs.
  - At 32 clients warm, where the daemon is saturated and nearly every call outlasts the budget, `time=20us` had higher medians on p50 and p95 in both invocations and on p99 in Invocation 2, but latency and throughput overlap within the spread (no latency regression is established beyond the spread); CPU per resolve is higher by `+17.81` and `+20.15 µs` per resolve in the two invocations, with disjoint ranges. That is the measured price of one budget of spinning per call that then sleeps anyway.
  - Cold S3 calls: nothing in the cold rows is established across both invocations (`10 ms` 8 clients Inv 2 had a higher p50 median `11142.75` vs `11055.73 µs` and higher CPU `1015.62` vs `937.50 µs/op`, and `2 ms` 8 clients Inv 2 had a lower p95 `3831.86` vs `4317.02 µs`, all overlapping once pooled with Inv 1). No latency regression is established beyond the spread across any measured cell (the higher `time=20us` medians at 8 clients p95/p99 in Inv 2, 32 clients, and `10 ms` cold at 8 clients p50 in Inv 2 all overlap across invocations). Because the cold benchmark's `9.77` to `39.06 µs` tick resolution cannot resolve an expected ~17 µs per-call spin cost, a cold `resolve_blob` (and a cold `resolve_external`) pays up to one budget of CPU that the cold rows do not show; the 32-client warm rows (`+17.81` and `+20.15 µs` per resolve) measure that cost.
  - Relayed Volume requests, uploads, and peer pulls (`PagerClient::volume_relay_call`, `PagerClient::put_fd`, `PagerClient::put_memfd`, and `PagerClient::peer_pull`) do not use the budget: the call path sets both ring halves to `SpinPolicy::Iters(DEFAULT_SPIN_ITERS)` (`128`) for the duration of the call and restores the client's current policy afterwards, so they pay nothing new. That is by construction and not measured.
  - If CPU at saturation comes to matter, the follow-up is a client that stops spinning after consecutive waits that ended in a wake; not built now.
- **Not run:** `PagerClient::volume_relay_call`, `PagerClient::put_fd`, `PagerClient::put_memfd`, and `PagerClient::peer_pull` (they do not use the budget by construction, so they pay nothing new, and were not measured); `arm64` (an earlier Graviton3 record in this file has a warm cache hit at `19.98 µs` p50, which sits right on the `20 µs` budget boundary, so the `20 µs` figure is x86-64-specific); idle bare-metal Linux (measurements ran on a shared 192-vCPU cloud VM at load average `10.9–17.1`); any change to the daemon ring's spin policy.

### Raw Output — `bench_concurrent_warm_resolve_spin_policy` (Invocation 1)

`uptime` before: `02:02:13 up 18 days,  2:24, 21 users,  load average: 13.03, 16.50, 15.13`
`uptime` after: `02:02:20 up 18 days,  2:24, 22 users,  load average: 14.79, 16.81, 15.24`

```text
running 1 test
test bench_concurrent_warm_resolve_spin_policy ... 
=== 7. CONCURRENT WARM RESOLVE VS CLIENT RING SPIN POLICY (release, 3 reps, 256 KiB units, one blob/thread) ===

--- Repetition 1/3 ---
  threads | policy     |     ops |   p50_us |   p95_us |   p99_us | resolves/s | wake_frac | cpu_us/op
        1 | iter=128   |   20000 |    35.96 |    44.94 |    50.72 |      26033 |    0.9995 |     40.00
        1 | time=20us  |   20000 |     9.59 |    10.44 |    18.28 |      94673 |    0.0005 |     19.00
        2 | iter=128   |   20000 |    36.18 |    43.24 |    48.92 |      53312 |    0.9982 |     38.00
        2 | time=20us  |   20000 |    10.63 |    14.93 |    21.30 |     165870 |    0.0043 |     22.00
        8 | iter=128   |   40000 |    37.70 |    48.75 |    61.05 |     190233 |    0.9989 |     41.25
        8 | time=20us  |   40000 |    14.62 |    40.01 |    58.76 |     362873 |    0.0989 |     33.00
       32 | iter=128   |   64000 |    80.58 |   189.06 |   281.12 |     314204 |    1.0000 |     80.47
       32 | time=20us  |   64000 |    77.75 |   182.81 |   257.11 |     335859 |    0.9279 |     96.25

--- Repetition 2/3 ---
  threads | policy     |     ops |   p50_us |   p95_us |   p99_us | resolves/s | wake_frac | cpu_us/op
        1 | iter=128   |   20000 |    36.34 |    44.58 |    51.55 |      26213 |    0.9991 |     39.00
        1 | time=20us  |   20000 |    11.04 |    14.96 |    20.52 |      81435 |    0.0014 |     21.50
        2 | iter=128   |   20000 |    36.14 |    43.14 |    49.48 |      52420 |    0.9989 |     38.50
        2 | time=20us  |   20000 |    12.86 |    17.60 |    24.08 |     131187 |    0.0049 |     25.50
        8 | iter=128   |   40000 |    37.87 |    47.70 |    60.37 |     194129 |    0.9990 |     41.25
        8 | time=20us  |   40000 |    14.28 |    21.01 |    35.48 |     465276 |    0.0189 |     29.00
       32 | iter=128   |   64000 |    80.84 |   184.10 |   248.16 |     330000 |    0.9999 |     79.84
       32 | time=20us  |   64000 |    81.65 |   190.45 |   273.93 |     322887 |    0.9273 |     98.28

--- Repetition 3/3 ---
  threads | policy     |     ops |   p50_us |   p95_us |   p99_us | resolves/s | wake_frac | cpu_us/op
        1 | iter=128   |   20000 |    35.17 |    41.84 |    47.45 |      27336 |    0.9993 |     38.00
        1 | time=20us  |   20000 |    13.04 |    18.55 |    25.36 |      70942 |    0.0061 |     24.50
        2 | iter=128   |   20000 |    37.20 |    44.16 |    50.58 |      51371 |    0.9990 |     40.00
        2 | time=20us  |   20000 |    12.01 |    13.77 |    20.55 |     151649 |    0.0008 |     23.50
        8 | iter=128   |   40000 |    40.08 |    53.08 |    67.71 |     181955 |    0.9988 |     44.25
        8 | time=20us  |   40000 |    15.68 |    22.52 |    34.27 |     435201 |    0.0229 |     31.75
       32 | iter=128   |   64000 |    80.82 |   185.82 |   268.16 |     309842 |    0.9999 |     80.47
       32 | time=20us  |   64000 |    82.08 |   188.42 |   257.88 |     323156 |    0.9321 |    100.94

--- 3-Repetition Summary (median [min..max]) ---
  threads | policy     |   p50_us med [min..max] |   p95_us med [min..max] |   p99_us med [min..max] |  resolves/s med [min..max] |     wake med [min..max] | cpu_us/op med [min..max]
        1 | iter=128   |  35.96 [ 35.17.. 36.34] |  44.58 [ 41.84.. 44.94] |  50.72 [ 47.45.. 51.55] |   26213 [  26033..  27336] | 0.9993 [0.9991..0.9995] |  39.00 [ 38.00.. 40.00]
        1 | time=20us  |  11.04 [  9.59.. 13.04] |  14.96 [ 10.44.. 18.55] |  20.52 [ 18.28.. 25.36] |   81435 [  70942..  94673] | 0.0014 [0.0005..0.0061] |  21.50 [ 19.00.. 24.50]
        2 | iter=128   |  36.18 [ 36.14.. 37.20] |  43.24 [ 43.14.. 44.16] |  49.48 [ 48.92.. 50.58] |   52420 [  51371..  53312] | 0.9989 [0.9982..0.9990] |  38.50 [ 38.00.. 40.00]
        2 | time=20us  |  12.01 [ 10.63.. 12.86] |  14.93 [ 13.77.. 17.60] |  21.30 [ 20.55.. 24.08] |  151649 [ 131187.. 165870] | 0.0043 [0.0008..0.0049] |  23.50 [ 22.00.. 25.50]
        8 | iter=128   |  37.87 [ 37.70.. 40.08] |  48.75 [ 47.70.. 53.08] |  61.05 [ 60.37.. 67.71] |  190233 [ 181955.. 194129] | 0.9989 [0.9988..0.9990] |  41.25 [ 41.25.. 44.25]
        8 | time=20us  |  14.62 [ 14.28.. 15.68] |  22.52 [ 21.01.. 40.01] |  35.48 [ 34.27.. 58.76] |  435201 [ 362873.. 465276] | 0.0229 [0.0189..0.0989] |  31.75 [ 29.00.. 33.00]
       32 | iter=128   |  80.82 [ 80.58.. 80.84] | 185.82 [184.10..189.06] | 268.16 [248.16..281.12] |  314204 [ 309842.. 330000] | 0.9999 [0.9999..1.0000] |  80.47 [ 79.84.. 80.47]
       32 | time=20us  |  81.65 [ 77.75.. 82.08] | 188.42 [182.81..190.45] | 257.88 [257.11..273.93] |  323156 [ 322887.. 335859] | 0.9279 [0.9273..0.9321] |  98.28 [ 96.25..100.94]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 7.20s
```

### Raw Output — `bench_concurrent_warm_resolve_spin_policy` (Invocation 2)

`uptime` before: `02:02:28 up 18 days,  2:24, 23 users,  load average: 14.32, 16.64, 15.20`
`uptime` after: `02:02:35 up 18 days,  2:24, 22 users,  load average: 16.22, 16.99, 15.32`

```text
running 1 test
test bench_concurrent_warm_resolve_spin_policy ... 
=== 7. CONCURRENT WARM RESOLVE VS CLIENT RING SPIN POLICY (release, 3 reps, 256 KiB units, one blob/thread) ===

--- Repetition 1/3 ---
  threads | policy     |     ops |   p50_us |   p95_us |   p99_us | resolves/s | wake_frac | cpu_us/op
        1 | iter=128   |   20000 |    35.55 |    44.18 |    51.84 |      27050 |    0.9983 |     38.50
        1 | time=20us  |   20000 |     9.71 |    18.05 |    21.99 |      87121 |    0.0071 |     20.50
        2 | iter=128   |   20000 |    36.14 |    45.74 |    54.09 |      51395 |    0.9987 |     40.00
        2 | time=20us  |   20000 |    11.95 |    13.32 |    20.57 |     153215 |    0.0007 |     23.50
        8 | iter=128   |   40000 |    40.77 |    58.95 |    73.89 |     172749 |    0.9985 |     45.25
        8 | time=20us  |   40000 |    17.17 |    54.80 |    71.68 |     291771 |    0.2644 |     41.25
       32 | iter=128   |   64000 |    86.35 |   198.26 |   271.21 |     312349 |    0.9999 |     87.66
       32 | time=20us  |   64000 |    87.20 |   204.20 |   296.74 |     305836 |    0.9127 |    105.00

--- Repetition 2/3 ---
  threads | policy     |     ops |   p50_us |   p95_us |   p99_us | resolves/s | wake_frac | cpu_us/op
        1 | iter=128   |   20000 |    35.92 |    43.99 |    50.77 |      26740 |    0.9991 |     38.50
        1 | time=20us  |   20000 |    12.49 |    18.88 |    24.74 |      69014 |    0.0056 |     25.50
        2 | iter=128   |   20000 |    39.80 |    48.98 |    57.18 |      47159 |    0.9992 |     43.50
        2 | time=20us  |   20000 |    11.85 |    14.38 |    21.84 |     147045 |    0.0029 |     23.00
        8 | iter=128   |   40000 |    39.36 |    51.12 |    66.22 |     184097 |    0.9985 |     43.00
        8 | time=20us  |   40000 |    15.57 |    35.07 |    54.51 |     401293 |    0.0835 |     33.25
       32 | iter=128   |   64000 |    85.66 |   203.10 |   305.29 |     301324 |    0.9999 |     85.47
       32 | time=20us  |   64000 |    96.22 |   224.25 |   316.38 |     281593 |    0.9356 |    113.28

--- Repetition 3/3 ---
  threads | policy     |     ops |   p50_us |   p95_us |   p99_us | resolves/s | wake_frac | cpu_us/op
        1 | iter=128   |   20000 |    36.58 |    44.79 |    52.23 |      26228 |    0.9987 |     39.50
        1 | time=20us  |   20000 |    13.36 |    16.13 |    24.01 |      70105 |    0.0040 |     25.50
        2 | iter=128   |   20000 |    37.63 |    47.65 |    58.30 |      50661 |    0.9969 |     41.00
        2 | time=20us  |   20000 |    13.58 |    18.15 |    33.11 |     126996 |    0.0115 |     26.50
        8 | iter=128   |   40000 |    38.81 |    50.27 |    63.36 |     176671 |    0.9970 |     42.50
        8 | time=20us  |   40000 |    25.05 |    60.78 |    76.21 |     224162 |    0.4118 |     48.25
       32 | iter=128   |   64000 |    96.32 |   224.69 |   322.78 |     268724 |    0.9999 |     95.78
       32 | time=20us  |   64000 |    92.59 |   223.12 |   309.19 |     292230 |    0.9205 |    107.81

--- 3-Repetition Summary (median [min..max]) ---
  threads | policy     |   p50_us med [min..max] |   p95_us med [min..max] |   p99_us med [min..max] |  resolves/s med [min..max] |     wake med [min..max] | cpu_us/op med [min..max]
        1 | iter=128   |  35.92 [ 35.55.. 36.58] |  44.18 [ 43.99.. 44.79] |  51.84 [ 50.77.. 52.23] |   26740 [  26228..  27050] | 0.9987 [0.9983..0.9991] |  38.50 [ 38.50.. 39.50]
        1 | time=20us  |  12.49 [  9.71.. 13.36] |  18.05 [ 16.13.. 18.88] |  24.01 [ 21.99.. 24.74] |   70105 [  69014..  87121] | 0.0056 [0.0040..0.0071] |  25.50 [ 20.50.. 25.50]
        2 | iter=128   |  37.63 [ 36.14.. 39.80] |  47.65 [ 45.74.. 48.98] |  57.18 [ 54.09.. 58.30] |   50661 [  47159..  51395] | 0.9987 [0.9969..0.9992] |  41.00 [ 40.00.. 43.50]
        2 | time=20us  |  11.95 [ 11.85.. 13.58] |  14.38 [ 13.32.. 18.15] |  21.84 [ 20.57.. 33.11] |  147045 [ 126996.. 153215] | 0.0029 [0.0007..0.0115] |  23.50 [ 23.00.. 26.50]
        8 | iter=128   |  39.36 [ 38.81.. 40.77] |  51.12 [ 50.27.. 58.95] |  66.22 [ 63.36.. 73.89] |  176671 [ 172749.. 184097] | 0.9985 [0.9970..0.9985] |  43.00 [ 42.50.. 45.25]
        8 | time=20us  |  17.17 [ 15.57.. 25.05] |  54.80 [ 35.07.. 60.78] |  71.68 [ 54.51.. 76.21] |  291771 [ 224162.. 401293] | 0.2644 [0.0835..0.4118] |  41.25 [ 33.25.. 48.25]
       32 | iter=128   |  86.35 [ 85.66.. 96.32] | 203.10 [198.26..224.69] | 305.29 [271.21..322.78] |  301324 [ 268724.. 312349] | 0.9999 [0.9999..0.9999] |  87.66 [ 85.47.. 95.78]
       32 | time=20us  |  92.59 [ 87.20.. 96.22] | 223.12 [204.20..224.25] | 309.19 [296.74..316.38] |  292230 [ 281593.. 305836] | 0.9205 [0.9127..0.9356] | 107.81 [105.00..113.28]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 7.56s
```

### Raw Output — `bench_cold_resolve_spin_policy` (Invocation 1)

`uptime` before: `02:02:43 up 18 days,  2:24, 22 users,  load average: 16.95, 17.12, 15.38`
`uptime` after: `02:03:20 up 18 days,  2:25, 22 users,  load average: 15.47, 16.82, 15.35`

```text
running 1 test
test bench_cold_resolve_spin_policy ... 
=== 8. COLD LATENCY-INJECTED S3 RESOLVE VS CLIENT RING SPIN POLICY (release, 3 reps, 256 KiB units) ===

--- Repetition 1/3 ---
   s3_rtt | threads | policy     |   ops |    p50_us |    p95_us | wake_frac | cpu_us/op
      2ms |       1 | iter=128   |   512 |   3027.91 |   4144.83 |    1.0000 |    937.50
      2ms |       1 | time=20us  |   512 |   3087.19 |   4275.54 |    1.0000 |    957.03
      2ms |       8 | iter=128   |  1024 |   2948.70 |   6225.94 |    1.0000 |    947.27
      2ms |       8 | time=20us  |  1024 |   2919.36 |   4399.46 |    1.0000 |    937.50
     10ms |       1 | iter=128   |   256 |  11259.05 |  12581.35 |    1.0000 |   1093.75
     10ms |       1 | time=20us  |   256 |  11218.19 |  12811.80 |    1.0000 |   1093.75
     10ms |       8 | iter=128   |   512 |  11014.92 |  12107.64 |    1.0000 |    996.09
     10ms |       8 | time=20us  |   512 |  11071.78 |  12309.35 |    1.0000 |    996.09

--- Repetition 2/3 ---
   s3_rtt | threads | policy     |   ops |    p50_us |    p95_us | wake_frac | cpu_us/op
      2ms |       1 | iter=128   |   512 |   3066.03 |   4130.87 |    1.0000 |    996.09
      2ms |       1 | time=20us  |   512 |   3092.77 |   4228.21 |    1.0000 |   1015.62
      2ms |       8 | iter=128   |  1024 |   2906.57 |   4686.58 |    1.0000 |    937.50
      2ms |       8 | time=20us  |  1024 |   2939.93 |   4882.77 |    1.0000 |    976.56
     10ms |       1 | iter=128   |   256 |  11262.01 |  12710.80 |    1.0000 |   1132.81
     10ms |       1 | time=20us  |   256 |  11221.70 |  12017.84 |    1.0000 |   1054.69
     10ms |       8 | iter=128   |   512 |  11066.91 |  12740.67 |    1.0000 |   1054.69
     10ms |       8 | time=20us  |   512 |  11023.22 |  12555.96 |    1.0000 |   1054.69

--- Repetition 3/3 ---
   s3_rtt | threads | policy     |   ops |    p50_us |    p95_us | wake_frac | cpu_us/op
      2ms |       1 | iter=128   |   512 |   3184.75 |   7120.66 |    1.0000 |    957.03
      2ms |       1 | time=20us  |   512 |   3086.79 |   4067.71 |    1.0000 |    976.56
      2ms |       8 | iter=128   |  1024 |   2903.86 |   3668.52 |    1.0000 |    878.91
      2ms |       8 | time=20us  |  1024 |   2882.87 |   4016.00 |    1.0000 |    869.14
     10ms |       1 | iter=128   |   256 |  11156.20 |  12305.08 |    1.0000 |   1015.62
     10ms |       1 | time=20us  |   256 |  11219.67 |  12121.11 |    1.0000 |   1015.62
     10ms |       8 | iter=128   |   512 |  11112.99 |  12605.80 |    1.0000 |    996.09
     10ms |       8 | time=20us  |   512 |  11120.42 |  12004.60 |    1.0000 |   1035.16

--- 3-Repetition Summary (median [min..max]) ---
   s3_rtt | threads | policy     |       p50_us med [min..max] |       p95_us med [min..max] |     wake med [min..max] | cpu_us/op med [min..max]
      2ms |       1 | iter=128   |  3066.03 [ 3027.91.. 3184.75] |  4144.83 [ 4130.87.. 7120.66] | 1.0000 [1.0000..1.0000] | 957.03 [937.50..996.09]
      2ms |       1 | time=20us  |  3087.19 [ 3086.79.. 3092.77] |  4228.21 [ 4067.71.. 4275.54] | 1.0000 [1.0000..1.0000] | 976.56 [957.03..1015.62]
      2ms |       8 | iter=128   |  2906.57 [ 2903.86.. 2948.70] |  4686.58 [ 3668.52.. 6225.94] | 1.0000 [1.0000..1.0000] | 937.50 [878.91..947.27]
      2ms |       8 | time=20us  |  2919.36 [ 2882.87.. 2939.93] |  4399.46 [ 4016.00.. 4882.77] | 1.0000 [1.0000..1.0000] | 937.50 [869.14..976.56]
     10ms |       1 | iter=128   | 11259.05 [11156.20..11262.01] | 12581.35 [12305.08..12710.80] | 1.0000 [1.0000..1.0000] | 1093.75 [1015.62..1132.81]
     10ms |       1 | time=20us  | 11219.67 [11218.19..11221.70] | 12121.11 [12017.84..12811.80] | 1.0000 [1.0000..1.0000] | 1054.69 [1015.62..1093.75]
     10ms |       8 | iter=128   | 11066.91 [11014.92..11112.99] | 12605.80 [12107.64..12740.67] | 1.0000 [1.0000..1.0000] | 996.09 [996.09..1054.69]
     10ms |       8 | time=20us  | 11071.78 [11023.22..11120.42] | 12309.35 [12004.60..12555.96] | 1.0000 [1.0000..1.0000] | 1035.16 [996.09..1054.69]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 36.07s
```

### Raw Output — `bench_cold_resolve_spin_policy` (Invocation 2)

`uptime` before: `02:03:27 up 18 days,  2:25, 22 users,  load average: 14.96, 16.69, 15.31`
`uptime` after: `02:04:02 up 18 days,  2:26, 21 users,  load average: 10.91, 15.52, 14.97`

```text
running 1 test
test bench_cold_resolve_spin_policy ... 
=== 8. COLD LATENCY-INJECTED S3 RESOLVE VS CLIENT RING SPIN POLICY (release, 3 reps, 256 KiB units) ===

--- Repetition 1/3 ---
   s3_rtt | threads | policy     |   ops |    p50_us |    p95_us | wake_frac | cpu_us/op
      2ms |       1 | iter=128   |   512 |   3025.39 |   3636.10 |    1.0000 |    957.03
      2ms |       1 | time=20us  |   512 |   2992.12 |   3816.04 |    1.0000 |    937.50
      2ms |       8 | iter=128   |  1024 |   2911.35 |   4050.89 |    1.0000 |    878.91
      2ms |       8 | time=20us  |  1024 |   2927.53 |   3869.82 |    1.0000 |    888.67
     10ms |       1 | iter=128   |   256 |  11239.35 |  12646.67 |    1.0000 |   1015.62
     10ms |       1 | time=20us  |   256 |  11177.49 |  12429.98 |    1.0000 |    976.56
     10ms |       8 | iter=128   |   512 |  11055.73 |  12821.38 |    1.0000 |    917.97
     10ms |       8 | time=20us  |   512 |  11177.42 |  12896.95 |    1.0000 |   1015.62

--- Repetition 2/3 ---
   s3_rtt | threads | policy     |   ops |    p50_us |    p95_us | wake_frac | cpu_us/op
      2ms |       1 | iter=128   |   512 |   3068.05 |   4725.29 |    1.0000 |    878.91
      2ms |       1 | time=20us  |   512 |   3026.34 |   3744.91 |    1.0000 |    898.44
      2ms |       8 | iter=128   |  1024 |   2942.99 |   4317.02 |    1.0000 |    888.67
      2ms |       8 | time=20us  |  1024 |   2908.91 |   3548.97 |    1.0000 |    898.44
     10ms |       1 | iter=128   |   256 |  11176.93 |  11796.75 |    1.0000 |    976.56
     10ms |       1 | time=20us  |   256 |  11048.43 |  11891.37 |    1.0000 |    976.56
     10ms |       8 | iter=128   |   512 |  11071.86 |  12664.86 |    1.0000 |    976.56
     10ms |       8 | time=20us  |   512 |  11142.75 |  11891.20 |    1.0000 |   1015.62

--- Repetition 3/3 ---
   s3_rtt | threads | policy     |   ops |    p50_us |    p95_us | wake_frac | cpu_us/op
      2ms |       1 | iter=128   |   512 |   3042.59 |   3619.84 |    1.0000 |    859.38
      2ms |       1 | time=20us  |   512 |   3033.18 |   3877.19 |    1.0000 |    898.44
      2ms |       8 | iter=128   |  1024 |   2914.77 |   4524.05 |    1.0000 |    869.14
      2ms |       8 | time=20us  |  1024 |   2902.87 |   3831.86 |    1.0000 |    878.91
     10ms |       1 | iter=128   |   256 |  11081.71 |  11516.56 |    1.0000 |    976.56
     10ms |       1 | time=20us  |   256 |  11136.87 |  11607.06 |    1.0000 |    976.56
     10ms |       8 | iter=128   |   512 |  11046.92 |  11975.74 |    1.0000 |    937.50
     10ms |       8 | time=20us  |   512 |  11131.30 |  12326.18 |    1.0000 |    996.09

--- 3-Repetition Summary (median [min..max]) ---
   s3_rtt | threads | policy     |       p50_us med [min..max] |       p95_us med [min..max] |     wake med [min..max] | cpu_us/op med [min..max]
      2ms |       1 | iter=128   |  3042.59 [ 3025.39.. 3068.05] |  3636.10 [ 3619.84.. 4725.29] | 1.0000 [1.0000..1.0000] | 878.91 [859.38..957.03]
      2ms |       1 | time=20us  |  3026.34 [ 2992.12.. 3033.18] |  3816.04 [ 3744.91.. 3877.19] | 1.0000 [1.0000..1.0000] | 898.44 [898.44..937.50]
      2ms |       8 | iter=128   |  2914.77 [ 2911.35.. 2942.99] |  4317.02 [ 4050.89.. 4524.05] | 1.0000 [1.0000..1.0000] | 878.91 [869.14..888.67]
      2ms |       8 | time=20us  |  2908.91 [ 2902.87.. 2927.53] |  3831.86 [ 3548.97.. 3869.82] | 1.0000 [1.0000..1.0000] | 888.67 [878.91..898.44]
     10ms |       1 | iter=128   | 11176.93 [11081.71..11239.35] | 11796.75 [11516.56..12646.67] | 1.0000 [1.0000..1.0000] | 976.56 [976.56..1015.62]
     10ms |       1 | time=20us  | 11136.87 [11048.43..11177.49] | 11891.37 [11607.06..12429.98] | 1.0000 [1.0000..1.0000] | 976.56 [976.56..976.56]
     10ms |       8 | iter=128   | 11055.73 [11046.92..11071.86] | 12664.86 [11975.74..12821.38] | 1.0000 [1.0000..1.0000] | 937.50 [917.97..976.56]
     10ms |       8 | time=20us  | 11142.75 [11131.30..11177.42] | 12326.18 [11891.20..12896.95] | 1.0000 [1.0000..1.0000] | 1015.62 [996.09..1015.62]
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out; finished in 35.16s
```

## Vivid Job Disk: Disk Tree, Materialise, Private Copy and Capture (`job_disk`)

What a Vivid job's root disk costs with the first mechanism (#1918): the image's disk is an `ExtentTree` in the blob store, it is materialised once per worker as a sparse file, each job gets a private copy of that file, and a capture stores the pages the job wrote. Two disks: 128 MiB with 32 MiB of data, and 2 GiB with 300 MiB of data.

The `File` and `JobDisk` rows compare `JobDisk`'s read and write calls with the same calls on a plain file: two files made the same way from the same base, both warmed the same way, the same offsets, timed over 8 rounds in alternating order; each row is the median over the rounds with its range. An earlier version of this record compared two files in different states in a fixed order and drew conclusions from it; the review of the pull request showed those rows measured nothing, and they were replaced with this harness.

### Command

```sh
cargo bench -p rvisor-worker-pager --bench job_disk
```

### Environment

- **Commit:** `4dcbd41dedae60c2e81106adc105dff9e96be969` (`storage/vivid-job-disk`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **File system of the temporary directory:** ext4 (no reflinks)
- **Host load:** printed at the start and end of each invocation in the raw output. It rose during the third invocation (load average 15.6 at its start, 20.7 at its end), and that invocation's large-disk rows are its slowest.
- Three invocations back to back. Store and source are a `LocalDirStore` on the same file system, so every figure is page cache to page cache: no network, no pager daemon, and no durable sync except where the code under test calls one. (Added with the `lazy_disk` record below: that the files stayed in the page cache was assumed here and not checked. On this host it does not always hold; the `lazy_disk` record has an invocation on a memory file system for comparison.)

### Summary (3 Invocations, median `[min..max]`)

| Disk | Operation | ms |
|---|---|---|
| 2 GiB / 300 MiB | `write_disk_tree` | 253.49 `[249.23..344.07]` |
| 2 GiB / 300 MiB | `materialize` | 141.64 `[140.04..246.38]` |
| 2 GiB / 300 MiB | `JobDisk::create` (copy of the data runs, `reflinked=false`) | 111.46 `[96.93..138.10]` |
| 2 GiB / 300 MiB | `capture`, 1 MiB written | 1.12 `[1.12..1.21]` |
| 2 GiB / 300 MiB | `capture`, 64 MiB written | 48.66 `[48.12..52.48]` |
| 2 GiB / 300 MiB | `capture`, 1024 MiB written | 787.98 `[785.36..895.89]` |
| 128 MiB / 32 MiB | `write_disk_tree` | 28.12 `[28.07..28.14]` |
| 128 MiB / 32 MiB | `materialize` | 18.16 `[16.76..19.38]` |
| 128 MiB / 32 MiB | `JobDisk::create` | 10.55 `[10.50..11.16]` |
| 128 MiB / 32 MiB | `capture`, 1 MiB written | 1.42 `[1.40..1.70]` |
| 128 MiB / 32 MiB | `capture`, 64 MiB written | 52.03 `[51.69..55.00]` |

`JobDisk` against `File`, ratio of the medians as each invocation prints it:

| Disk | Operation | Invocation 1 | Invocation 2 | Invocation 3 |
|---|---|---|---|---|
| 2 GiB / 300 MiB | 4 KiB random write | -1.15% | +4.30% | +2.17% |
| 128 MiB / 32 MiB | 4 KiB random write | -0.73% | +0.58% | +0.03% |
| 2 GiB / 300 MiB | 64 KiB sequential read | +16.65% | +12.10% | +6.45% |
| 128 MiB / 32 MiB | 64 KiB sequential read | +5.77% | +12.23% | +13.89% |

### Reading

- **The private copy is acceptable for the first slice and is the cost to beat.** On a file system without reflinks a job's disk cost 97 to 138 ms for 300 MiB of image data across the three invocations (the slowest under the highest load), and the copy allocates what the data needs (`copy_alloc=300.0MiB` of a 2 GiB disk). It is linear in the image's data by construction; larger images were not measured. This is the baseline the write layer over a lazily fetched base will be compared against, in the same run, before it replaces the copy. Nothing about the write layer is decided by this record.
- **The reflink path was not measured.** The host's file system is ext4, so every `JobDisk::create` here is the copy (`reflinked=false`).
- **A capture costs what the job wrote, not what the disk holds:** about 1.1 ms for 1 MiB written on a 2 GiB disk, about 50 ms for 64 MiB on either disk, 0.8 to 0.9 s for 1 GiB.
- **Random writes through `JobDisk` are not measurably slower than through a plain file here.** The ratio is between -1.2% and +4.3%, and each side's range over its 8 rounds (for example 16.2 to 21.0 ms) is several times wider than the gap. No cost can be assigned to the written-page bitmap from this.
- **Sequential reads through `JobDisk` came out 6% to 17% slower than through the plain file in all six comparisons, and this record does not explain it.** `JobDisk::read_at` is a bounds check and the same `pread` the baseline makes, which cannot account for 0.1 to 0.7 ms over a 32 or 64 MiB pass; each side's range over its rounds (for example 3.7 to 6.4 ms) is again wider than the gap. Nothing is decided from it. It is worth one look at what differs between the two files before a number for read overhead is quoted anywhere.
- `write_disk_tree`, `materialize` and `JobDisk::create` on the larger disk were 38%, 76% and 42% slower in the third invocation than in the fastest; read the minimum and median, not the maximum.

### Raw Output (All 3 Invocations)

```text
     Running benches/job_disk.rs (target/release/build/rvisor-worker-pager/976da395777cc42d/out/job_disk-976da395777cc42d)
load average at start: 12.94 10.47 9.19 3/8218 4184021
temp dir: /tmp
File vs JobDisk comparison (8 interleaved rounds, alternating order A B B A ...):
  seq_read: two separate copies made via JobDisk::create from the same base, each warmed with 1 full 64KiB sequential read pass over the measured span, then timed over the same offset sequence.
  rand_w4k: two separate copies made via JobDisk::create from the same base, each warmed with 1 full pass of the same PRNG 4KiB offset sequence (pre-allocating written extents and warming page cache/bitmap), then timed over that same offset sequence.
  Comparison rows report median elapsed_ms, median MiB/s, [min..max]ms over rounds, and JobDisk/File median ratio.

disk          | operation                    | elapsed_ms |      MiB/s | detail
--------------+------------------------------+------------+------------+---------------------------------------------
128MiB/32MiB  | write_disk_tree              |      28.12 |     1137.8 | data=32.0MiB blobs=4 holes_skipped=96.0MiB src_alloc=32.0MiB
128MiB/32MiB  | materialize (local)          |      18.16 |     1762.6 | data=32.0MiB alloc=32.0MiB runs=16 fetches=4
128MiB/32MiB  | JobDisk::create              |      10.50 |     3047.8 | reflinked=false base_alloc=32.0MiB copy_alloc=32.0MiB
128MiB/32MiB  | seq_read File (32MiB)        |       1.64 |    19560.3 | median [1.56..2.84]ms (8 rounds, 64KiB pread)
128MiB/32MiB  | seq_read JobDisk (32MiB)     |       1.73 |    18493.7 | median [1.54..3.12]ms JobDisk/File=1.058x (+5.77%)
128MiB/32MiB  | rand_w4k File (8192)         |       5.76 |     5559.9 | 1423322 ops/s median [5.62..7.73]ms (8 rounds)
128MiB/32MiB  | rand_w4k JobDisk (8192)      |       5.71 |     5600.6 | 1433759 ops/s median [5.64..8.10]ms JobDisk/File=0.993x (-0.73%)
128MiB/32MiB  | capture (1MiB dirty)         |       1.42 |      705.4 | blobs=1 idx_nodes=4 reused_leaves=62
128MiB/32MiB  | capture (64MiB dirty)        |      52.03 |     1230.1 | blobs=8 idx_nodes=131 reused_leaves=32
2GiB/300MiB   | write_disk_tree              |     249.23 |     1203.7 | data=300.0MiB blobs=38 holes_skipped=1748.0MiB src_alloc=300.0MiB
2GiB/300MiB   | materialize (local)          |     141.64 |     2118.0 | data=300.0MiB alloc=300.0MiB runs=53 fetches=38
2GiB/300MiB   | JobDisk::create              |      96.93 |     3095.1 | reflinked=false base_alloc=300.0MiB copy_alloc=300.0MiB
2GiB/300MiB   | seq_read File (64MiB)        |       4.13 |    15487.5 | median [3.72..6.40]ms (8 rounds, 64KiB pread)
2GiB/300MiB   | seq_read JobDisk (64MiB)     |       4.82 |    13276.6 | median [4.00..6.48]ms JobDisk/File=1.167x (+16.65%)
2GiB/300MiB   | rand_w4k File (16384)        |      17.26 |     3708.5 | 949379 ops/s median [16.16..20.96]ms (8 rounds)
2GiB/300MiB   | rand_w4k JobDisk (16384)     |      17.06 |     3751.6 | 960405 ops/s median [15.94..28.06]ms JobDisk/File=0.989x (-1.15%)
2GiB/300MiB   | capture (1MiB dirty)         |       1.21 |      828.3 | blobs=1 idx_nodes=4 reused_leaves=606
2GiB/300MiB   | capture (64MiB dirty)        |      52.48 |     1219.6 | blobs=8 idx_nodes=131 reused_leaves=570
2GiB/300MiB   | capture (1024MiB dirty)      |     785.36 |     1303.9 | blobs=128 idx_nodes=2081 reused_leaves=304

load average at end: 15.58 11.06 9.39 4/8232 4188763
```

```text
     Running benches/job_disk.rs (target/release/build/rvisor-worker-pager/976da395777cc42d/out/job_disk-976da395777cc42d)
load average at start: 15.58 11.06 9.39 8/8240 4188835
temp dir: /tmp
File vs JobDisk comparison (8 interleaved rounds, alternating order A B B A ...):
  seq_read: two separate copies made via JobDisk::create from the same base, each warmed with 1 full 64KiB sequential read pass over the measured span, then timed over the same offset sequence.
  rand_w4k: two separate copies made via JobDisk::create from the same base, each warmed with 1 full pass of the same PRNG 4KiB offset sequence (pre-allocating written extents and warming page cache/bitmap), then timed over that same offset sequence.
  Comparison rows report median elapsed_ms, median MiB/s, [min..max]ms over rounds, and JobDisk/File median ratio.

disk          | operation                    | elapsed_ms |      MiB/s | detail
--------------+------------------------------+------------+------------+---------------------------------------------
128MiB/32MiB  | write_disk_tree              |      28.14 |     1137.2 | data=32.0MiB blobs=4 holes_skipped=96.0MiB src_alloc=32.0MiB
128MiB/32MiB  | materialize (local)          |      16.76 |     1909.8 | data=32.0MiB alloc=32.0MiB runs=16 fetches=4
128MiB/32MiB  | JobDisk::create              |      10.55 |     3034.2 | reflinked=false base_alloc=32.0MiB copy_alloc=32.0MiB
128MiB/32MiB  | seq_read File (32MiB)        |       1.50 |    21264.0 | median [1.45..2.81]ms (8 rounds, 64KiB pread)
128MiB/32MiB  | seq_read JobDisk (32MiB)     |       1.69 |    18946.4 | median [1.44..3.11]ms JobDisk/File=1.122x (+12.23%)
128MiB/32MiB  | rand_w4k File (8192)         |       5.56 |     5752.3 | 1472578 ops/s median [5.51..7.86]ms (8 rounds)
128MiB/32MiB  | rand_w4k JobDisk (8192)      |       5.60 |     5719.2 | 1464108 ops/s median [5.51..8.38]ms JobDisk/File=1.006x (+0.58%)
128MiB/32MiB  | capture (1MiB dirty)         |       1.40 |      712.1 | blobs=1 idx_nodes=4 reused_leaves=62
128MiB/32MiB  | capture (64MiB dirty)        |      51.69 |     1238.3 | blobs=8 idx_nodes=131 reused_leaves=32
2GiB/300MiB   | write_disk_tree              |     253.49 |     1183.5 | data=300.0MiB blobs=38 holes_skipped=1748.0MiB src_alloc=300.0MiB
2GiB/300MiB   | materialize (local)          |     140.04 |     2142.3 | data=300.0MiB alloc=300.0MiB runs=53 fetches=38
2GiB/300MiB   | JobDisk::create              |     111.46 |     2691.6 | reflinked=false base_alloc=300.0MiB copy_alloc=300.0MiB
2GiB/300MiB   | seq_read File (64MiB)        |       4.21 |    15192.7 | median [3.88..6.29]ms (8 rounds, 64KiB pread)
2GiB/300MiB   | seq_read JobDisk (64MiB)     |       4.72 |    13553.2 | median [4.03..6.43]ms JobDisk/File=1.121x (+12.10%)
2GiB/300MiB   | rand_w4k File (16384)        |      19.30 |     3315.7 | 848827 ops/s median [16.93..23.24]ms (8 rounds)
2GiB/300MiB   | rand_w4k JobDisk (16384)     |      20.13 |     3179.1 | 813851 ops/s median [16.92..25.69]ms JobDisk/File=1.043x (+4.30%)
2GiB/300MiB   | capture (1MiB dirty)         |       1.12 |      889.1 | blobs=1 idx_nodes=4 reused_leaves=606
2GiB/300MiB   | capture (64MiB dirty)        |      48.12 |     1330.1 | blobs=8 idx_nodes=131 reused_leaves=570
2GiB/300MiB   | capture (1024MiB dirty)      |     787.98 |     1299.5 | blobs=128 idx_nodes=2081 reused_leaves=304

load average at end: 15.58 11.06 9.39 25/8227 4192984
```

```text
     Running benches/job_disk.rs (target/release/build/rvisor-worker-pager/976da395777cc42d/out/job_disk-976da395777cc42d)
load average at start: 15.58 11.06 9.39 3/8220 4193041
temp dir: /tmp
File vs JobDisk comparison (8 interleaved rounds, alternating order A B B A ...):
  seq_read: two separate copies made via JobDisk::create from the same base, each warmed with 1 full 64KiB sequential read pass over the measured span, then timed over the same offset sequence.
  rand_w4k: two separate copies made via JobDisk::create from the same base, each warmed with 1 full pass of the same PRNG 4KiB offset sequence (pre-allocating written extents and warming page cache/bitmap), then timed over that same offset sequence.
  Comparison rows report median elapsed_ms, median MiB/s, [min..max]ms over rounds, and JobDisk/File median ratio.

disk          | operation                    | elapsed_ms |      MiB/s | detail
--------------+------------------------------+------------+------------+---------------------------------------------
128MiB/32MiB  | write_disk_tree              |      28.07 |     1140.1 | data=32.0MiB blobs=4 holes_skipped=96.0MiB src_alloc=32.0MiB
128MiB/32MiB  | materialize (local)          |      19.38 |     1651.6 | data=32.0MiB alloc=32.0MiB runs=16 fetches=4
128MiB/32MiB  | JobDisk::create              |      11.16 |     2868.7 | reflinked=false base_alloc=32.0MiB copy_alloc=32.0MiB
128MiB/32MiB  | seq_read File (32MiB)        |       1.62 |    19783.9 | median [1.56..2.85]ms (8 rounds, 64KiB pread)
128MiB/32MiB  | seq_read JobDisk (32MiB)     |       1.84 |    17370.7 | median [1.64..3.10]ms JobDisk/File=1.139x (+13.89%)
128MiB/32MiB  | rand_w4k File (8192)         |       9.10 |     3515.9 | 900071 ops/s median [7.90..10.48]ms (8 rounds)
128MiB/32MiB  | rand_w4k JobDisk (8192)      |       9.10 |     3514.8 | 899793 ops/s median [7.34..10.47]ms JobDisk/File=1.000x (+0.03%)
128MiB/32MiB  | capture (1MiB dirty)         |       1.70 |      586.9 | blobs=1 idx_nodes=4 reused_leaves=62
128MiB/32MiB  | capture (64MiB dirty)        |      55.00 |     1163.7 | blobs=8 idx_nodes=131 reused_leaves=32
2GiB/300MiB   | write_disk_tree              |     344.07 |      871.9 | data=300.0MiB blobs=38 holes_skipped=1748.0MiB src_alloc=300.0MiB
2GiB/300MiB   | materialize (local)          |     246.38 |     1217.6 | data=300.0MiB alloc=300.0MiB runs=53 fetches=38
2GiB/300MiB   | JobDisk::create              |     138.10 |     2172.4 | reflinked=false base_alloc=300.0MiB copy_alloc=300.0MiB
2GiB/300MiB   | seq_read File (64MiB)        |       4.65 |    13774.5 | median [4.01..6.74]ms (8 rounds, 64KiB pread)
2GiB/300MiB   | seq_read JobDisk (64MiB)     |       4.95 |    12939.8 | median [4.05..6.83]ms JobDisk/File=1.065x (+6.45%)
2GiB/300MiB   | rand_w4k File (16384)        |      16.19 |     3951.9 | 1011696 ops/s median [14.39..24.31]ms (8 rounds)
2GiB/300MiB   | rand_w4k JobDisk (16384)     |      16.55 |     3868.1 | 990234 ops/s median [15.03..26.36]ms JobDisk/File=1.022x (+2.17%)
2GiB/300MiB   | capture (1MiB dirty)         |       1.12 |      896.4 | blobs=1 idx_nodes=4 reused_leaves=606
2GiB/300MiB   | capture (64MiB dirty)        |      48.66 |     1315.3 | blobs=8 idx_nodes=131 reused_leaves=570
2GiB/300MiB   | capture (1024MiB dirty)      |     895.89 |     1143.0 | blobs=128 idx_nodes=2081 reused_leaves=304

load average at end: 20.74 12.20 9.77 206/8786 9721
```

## Vivid Job Disk: Private Copy against a Lazily Read Base (`lazy_disk`, #1971)

Two ways to give a job its root disk from the same image (`ExtentTree`), measured side by side:

- **copied** (`JobDisk`, the first mechanism): the image is materialised once per worker as a sparse file and each job gets a private copy of it.
- **lazy** (`LazyJobDisk`): a job starts with an empty private file and a bitmap of the pages it has written. A read of a page it has not written goes to the image's blobs through a `BlobRangeSource`; a first write of part of a page copies that page up.

Two disks, as in the `job_disk` record: 128 MiB with 32 MiB of data, and 2 GiB with 300 MiB of data. Two sources for the image: `store`, a `LocalDirStore` read directly, and `pager`, a `PagerDaemon` in the benchmark's process read through its client, which is how a worker reads. Setting up the source and its connection is outside every timed section on both sides. (Since the change recorded in "Disk-Tree Data Blobs Carry Their Leaf Manifests" at the end of this file, the benchmark no longer attaches sidecars to the image itself, labels the pager's rows with its fetch unit, and adds cold rows at a 64 KiB unit; the rows of this section are from before it.)

- **cold** rows: a worker that has never seen the image. Three fresh workers per side. The copied side has to materialise the image before its first job; the lazy side does not.
- **warm** rows: the image is on the worker. Eight rounds, a fresh pair of disks each, the sides in alternating order, the same offsets and bytes on both. Each cell is the median of the rounds with its range.

### Command

```sh
cargo bench -q -p rvisor-worker-pager --bench lazy_disk
```

### Environment

- **Commit:** `145f310dce299ec8eaa8eb7fdc9bc48fbd15f275` (`storage/lazy-job-disk`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **File system of the temporary directory:** ext4 (no reflinks)
- **Host load:** printed at the start and end of each invocation; 1-minute load average between 3.0 and 5.0. The author ran nothing on the host during them beyond short file reads.
- Three invocations back to back with the temporary directory on ext4 (a network block volume), and a fourth, an hour later, with it on a memory file system (`TMPDIR` on a directory under `/dev/shm`). The fourth was added after the control row of the root-disk comparison (`root_disk_control` in `rvisor-image`'s record) found that on this host a large file can be out of the page cache minutes after it is written. No network and no object store. Whether the files stayed in the page cache during the ext4 invocations was not checked. At this commit the pager cache's unit is 256 KiB, so the `pager` rows resolve the image 256 KiB at a time (1,200 resolves for 300 MiB, against 38 through the store).

### Summary (ms, median of each invocation: 1 / 2 / 3)

2 GiB disk with 300 MiB of data, image read through the pager:

| Phase | Operation | copied | lazy | lazy / copied |
|---|---|---|---|---|
| cold | start a job and read one page | 1001.5 / 1484.0 / 989.6 | 0.613 / 0.610 / 0.589 | 0.001 / 0.000 / 0.001 |
| cold | start a job and read all its data | 1032.2 / 1514.6 / 1020.1 | 808.3 / 761.2 / 819.3 | 0.783 / 0.503 / 0.803 |
| warm | start a job | 106.3 / 104.6 / 103.6 | 0.108 / 0.107 / 0.111 | 0.001 / 0.001 / 0.001 |
| warm | read one page | 0.004 / 0.004 / 0.005 | 0.265 / 0.244 / 0.247 | 59.8 / 56.3 / 54.0 |
| warm | read all its data, 64 KiB at a time | 30.69 / 30.62 / 30.24 | 64.20 / 64.10 / 64.52 | 2.092 / 2.094 / 2.134 |
| warm | read all its data again | 30.50 / 30.58 / 30.12 | 33.88 / 33.85 / 33.39 | 1.111 / 1.107 / 1.108 |
| warm | 8192 random 4 KiB reads of data | 8.16 / 8.20 / 8.08 | 7.79 / 7.76 / 7.81 | 0.955 / 0.946 / 0.966 |
| warm | 8192 random 4 KiB writes | 23.39 / 22.60 / 22.55 | 23.46 / 23.43 / 23.34 | 1.003 / 1.037 / 1.035 |
| warm | the same 8192 writes again | 10.64 / 10.60 / 10.69 | 9.95 / 9.93 / 9.83 | 0.935 / 0.937 / 0.920 |
| warm | 512 bytes into each of 8192 unwritten pages | 13.23 / 13.34 / 13.27 | 29.02 / 29.63 / 28.99 | 2.194 / 2.221 / 2.184 |
| warm | flush | 191.5 / 186.1 / 192.8 | 389.1 / 379.5 / 397.0 | 2.032 / 2.039 / 2.059 |
| warm | capture | 143.5 / 144.7 / 149.9 | 145.5 / 145.2 / 149.2 | 1.014 / 1.004 / 0.996 |
| warm | write a quarter of the disk, 64 MiB at most | 21.83 / 22.13 / 21.49 | 29.51 / 29.68 / 29.09 | 1.352 / 1.341 / 1.353 |
| warm | capture again | 193.7 / 194.8 / 194.7 | 194.7 / 195.7 / 202.0 | 1.005 / 1.005 / 1.037 |

The same disk with the image read directly from the store:

| Phase | Operation | copied | lazy | lazy / copied |
|---|---|---|---|---|
| cold | start a job and read one page | 231.0 / 233.2 / 231.2 | 0.109 / 0.106 / 0.110 | 0.000 / 0.000 / 0.000 |
| cold | start a job and read all its data | 261.3 / 263.5 / 261.5 | 31.43 / 31.53 / 31.69 | 0.120 / 0.120 / 0.121 |
| warm | start a job | 118.0 / 101.7 / 102.8 | 0.122 / 0.123 / 0.122 | 0.001 / 0.001 / 0.001 |
| warm | read one page | 0.004 / 0.004 / 0.005 | 0.019 / 0.018 / 0.018 | 4.75 / 4.32 / 3.92 |
| warm | read all its data, 64 KiB at a time | 30.48 / 30.37 / 30.45 | 34.08 / 33.64 / 33.75 | 1.118 / 1.108 / 1.109 |
| warm | 8192 random 4 KiB reads of data | 8.10 / 8.14 / 8.02 | 7.15 / 7.06 / 7.07 | 0.883 / 0.868 / 0.882 |
| warm | 512 bytes into each of 8192 unwritten pages | 12.21 / 11.77 / 11.75 | 28.86 / 28.59 / 28.51 | 2.364 / 2.428 / 2.426 |
| warm | flush | 192.8 / 190.2 / 188.6 | 396.6 / 392.1 / 388.2 | 2.056 / 2.062 / 2.058 |

128 MiB disk with 32 MiB of data, image read through the pager:

| Phase | Operation | copied | lazy | lazy / copied |
|---|---|---|---|---|
| cold | start a job and read one page | 104.4 / 110.0 / 109.3 | 0.530 / 0.743 / 0.613 | 0.005 / 0.007 / 0.006 |
| cold | start a job and read all its data | 106.5 / 112.4 / 111.6 | 89.88 / 85.52 / 90.70 | 0.844 / 0.761 / 0.813 |
| warm | start a job | 10.53 / 10.38 / 10.40 | 0.045 / 0.042 / 0.042 | 0.004 / 0.004 / 0.004 |
| warm | read all its data, 64 KiB at a time | 2.97 / 2.96 / 2.98 | 7.24 / 7.10 / 6.99 | 2.441 / 2.398 / 2.345 |
| warm | read all its data again | 2.94 / 2.93 / 2.96 | 3.66 / 3.67 / 3.65 | 1.246 / 1.254 / 1.235 |
| warm | 8192 random 4 KiB writes | 15.18 / 15.59 / 15.40 | 17.92 / 18.04 / 17.92 | 1.181 / 1.158 / 1.164 |
| warm | 512 bytes into each of 6364 unwritten pages | 3.47 / 3.49 / 3.48 | 18.15 / 18.01 / 17.82 | 5.229 / 5.169 / 5.126 |
| warm | flush | 108.2 / 107.2 / 106.1 | 108.1 / 108.3 / 106.8 | 0.999 / 1.010 / 1.007 |
| warm | capture | 47.30 / 47.35 / 47.58 | 49.32 / 49.05 / 49.37 | 1.043 / 1.036 / 1.038 |

Space, the same in all three invocations: a job's file holds 300.0 MiB when a copied job starts and nothing when a lazy job starts; at the end of a round 371.8 MiB against 124.9 MiB. On the small disk 32.0 MiB against nothing at the start and 71.7 MiB on both sides at the end, where the round has written every page of the image's data. The last capture stores the same bytes on both sides (76.7 MiB and 55.6 MiB of data).

### On a Memory File System (One Invocation)

The same benchmark with every file in memory, so that no row can wait on the volume. 2 GiB disk with 300 MiB of data, image read through the pager, ms as median `[min..max]` of the invocation. The host was busier than during the ext4 invocations (1-minute load average 11.8 at the start and 8.2 at the end).

| Phase | Operation | copied | lazy | lazy / copied |
|---|---|---|---|---|
| cold | start a job and read one page | 590.8 `[586.2..592.2]` | 0.818 `[0.577..0.971]` | 0.001 |
| cold | start a job and read all its data | 635.2 `[631.9..644.9]` | 516.8 `[495.2..526.3]` | 0.814 |
| warm | start a job | 125.7 `[119.3..126.3]` | 0.093 `[0.084..0.143]` | 0.001 |
| warm | read all its data, 64 KiB at a time | 51.96 `[50.88..52.78]` | 86.06 `[84.80..87.27]` | 1.656 |
| warm | read all its data again | 51.67 `[50.86..52.96]` | 57.46 `[56.62..57.92]` | 1.112 |
| warm | 8192 random 4 KiB reads of data | 8.25 `[7.89..8.57]` | 9.53 `[9.20..9.75]` | 1.155 |
| warm | 8192 random 4 KiB writes | 13.05 `[12.21..13.28]` | 13.77 `[13.23..14.15]` | 1.055 |
| warm | 512 bytes into each of 8192 unwritten pages | 5.65 `[5.49..5.84]` | 22.49 `[21.76..23.42]` | 3.979 |
| warm | flush | 0.001 | 0.001 | |
| warm | capture | 105.4 `[102.9..136.7]` | 105.8 `[102.1..106.9]` | 1.004 |
| warm | write a quarter of the disk, 64 MiB at most | 14.21 `[13.73..14.55]` | 15.85 `[15.46..18.25]` | 1.116 |

- The two large effects are the same as on ext4: a warm start of 126 ms against 0.09 ms, and a first page on a fresh worker after 0.8 ms against 591 ms.
- The fresh worker's copied side took 591 ms here and 990 to 1,484 ms on ext4, so 400 ms or more of the ext4 figure was the volume and not the copy. The lazy side's full cold read moved the same way (517 ms against 761 to 819 ms).
- `flush` does nothing on a memory file system, and writing a quarter of the disk is 12% slower on the lazy side here against 34% to 54% on ext4. Both ext4 gaps are therefore costs of putting newly written blocks on the volume, which the copied side has presumably paid at its copy, and not of the lazy disk's own code. The doubled `flush` still stands for a disk-backed worker.
- The copy-up of a partly written page costs about 2 µs a page here as on ext4 (16.8 ms more for 8,192 pages).

### Reading

- **Starting a job no longer costs the image.** A copied job's disk costs 102 to 118 ms for 300 MiB of image data and 10 ms for 32 MiB; a lazy one costs about 0.11 ms and 0.05 ms. On a worker that has never seen the image, the first page is read after 0.6 ms through the pager where the copied side takes 1.0 to 1.5 s, because it materialises the whole image first.
- **A job that reads everything pays less in total on a cold worker and more per read on a warm one.** Cold, start plus a full read is 0.50 to 0.84 of the copied side through the pager. Warm, the first full read through the pager is 2.1 to 2.4 times the copied side's, which is the cost of one resolve per 256 KiB at this commit; through the store, where a blob is one resolve, it is 1.11 to 1.21 times. A second full read is 1.10 to 1.25 times. This should be measured again with the pager's one-blob unit (#1980) before the per-read figure is quoted.
- **Random reads and writes are within a few per cent on the large disk** (0.87 to 0.97 for reads, 1.00 to 1.06 for first writes, 0.92 to 0.94 for rewrites). On the small disk random reads are 9% to 16% slower and first random writes 16% to 20% slower.
- **A first write of part of a page costs a copy-up:** about 2 microseconds more per page on both disks (16 ms more for 8,192 pages, 14.5 ms more for 6,364), which is 2.2 to 2.4 times the copied side on the large disk and 5.1 to 5.4 times on the small one, where the copied side's write is cheaper.
- **`flush` on the large disk takes twice as long on the lazy side** (380 to 397 ms against 186 to 193 ms) in all six ext4 comparisons, and is equal on the small disk. This record does not explain it beyond what the memory file system invocation shows: it is a cost of the volume, not of the lazy disk's code. The lazy file's blocks are allocated by the job's writes in the order they arrive and the copied file's by one copy; whether that is the cause was not tested. It is the first thing to look at before the lazy disk is used for a workload that syncs often.
- **Writing a quarter of the disk** is 34% to 54% slower on the large disk and 4% to 9% on the small one. Captures are within 5% on both, except one invocation at 9% on the large disk.
- **Space per job is what the job writes**, not the image: 124.9 MiB against 371.8 MiB at the end of the large round.
- **What this decides:** `LazyJobDisk` is kept beside `JobDisk` as the second alternative of #1971, and nothing switches a job to it yet. The start and cold-worker rows are large enough, and stable enough across the invocations, to say the lazy base removes the per-job copy and the materialise step. The `flush` row and the per-read cost through the pager are open and are named above. The choice between root-disk layouts is #1971's and uses more rows than these.
- **Not measured:** a network or object store behind the pager; a file system with reflinks, where the copied side's start would be cheaper; more than one job on a worker at a time; a guest.

### Raw Output (Invocation 1)

```text
load average at start: 3.09 5.39 6.66 7/8214 489618
temp dir: /tmp
ms as median [min..max]; cold over 3 fresh workers per side, warm over 8 rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians
disk          | base  |      | operation                                    |                      copied ms |                        lazy ms |    ratio |
128MiB/32MiB  | store | cold | start a job and read one page                |        24.523 [21.196..26.367] |           0.032 [0.022..0.035] |    0.001 | 
128MiB/32MiB  | store | cold | start a job and read all its data            |        26.305 [22.799..28.390] |           2.012 [1.909..2.242] |    0.076 | 
128MiB/32MiB  | store | warm | start a job                                  |         10.236 [6.600..10.366] |           0.055 [0.035..0.073] |    0.005 | 
128MiB/32MiB  | store | warm | read one page                                |           0.004 [0.003..0.131] |           0.016 [0.005..0.017] |    4.164 | 
128MiB/32MiB  | store | warm | read all its data, 64 KiB at a time          |           2.969 [1.578..3.003] |           3.558 [1.981..3.597] |    1.199 | 
128MiB/32MiB  | store | warm | read all its data again                      |           2.928 [1.520..2.975] |           3.600 [1.900..3.622] |    1.229 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB reads of data              |           4.090 [3.950..4.460] |           4.734 [4.334..4.813] |    1.158 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB writes                     |        15.073 [14.480..15.641] |        18.023 [17.354..21.214] |    1.196 | 
128MiB/32MiB  | store | warm | the same 8192 writes again                   |           7.206 [7.120..7.648] |           7.232 [6.972..7.478] |    1.004 | 
128MiB/32MiB  | store | warm | 512 bytes into each of 6364 unwritten pages  |           3.299 [3.242..3.394] |        17.903 [17.625..18.010] |    5.427 | 
128MiB/32MiB  | store | warm | flush                                        |     106.566 [103.177..118.989] |     106.740 [103.520..113.050] |    1.002 | 
128MiB/32MiB  | store | warm | capture                                      |        46.799 [45.876..51.706] |        48.975 [47.905..52.196] |    1.047 | 
128MiB/32MiB  | store | warm | write a quarter of the disk, 64 MiB at most  |        14.188 [13.005..16.607] |        14.784 [13.909..17.153] |    1.042 | 
128MiB/32MiB  | store | warm | capture again                                |        62.001 [61.045..68.080] |        63.968 [62.924..64.672] |    1.032 | 
128MiB/32MiB  | store | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | start a job and read one page                |      104.421 [76.176..108.549] |           0.530 [0.521..0.612] |    0.005 | 
128MiB/32MiB  | pager | cold | start a job and read all its data            |      106.497 [78.233..111.064] |        89.881 [56.963..96.153] |    0.844 | 
128MiB/32MiB  | pager | warm | start a job                                  |         10.527 [7.044..13.060] |           0.045 [0.039..0.049] |    0.004 | 
128MiB/32MiB  | pager | warm | read one page                                |           0.004 [0.003..0.005] |           0.225 [0.045..0.303] |   54.824 | 
128MiB/32MiB  | pager | warm | read all its data, 64 KiB at a time          |           2.966 [1.923..3.037] |           7.240 [5.274..7.376] |    2.441 | 
128MiB/32MiB  | pager | warm | read all its data again                      |           2.937 [1.820..2.995] |           3.660 [2.166..3.682] |    1.246 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB reads of data              |           4.339 [4.209..5.400] |           4.928 [4.518..4.986] |    1.136 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB writes                     |        15.178 [14.724..15.669] |        17.924 [17.512..18.173] |    1.181 | 
128MiB/32MiB  | pager | warm | the same 8192 writes again                   |           7.507 [7.338..7.729] |           7.315 [7.199..7.634] |    0.974 | 
128MiB/32MiB  | pager | warm | 512 bytes into each of 6364 unwritten pages  |           3.471 [3.443..3.647] |        18.149 [17.785..21.266] |    5.229 | 
128MiB/32MiB  | pager | warm | flush                                        |     108.175 [102.795..108.744] |     108.066 [104.496..114.832] |    0.999 | 
128MiB/32MiB  | pager | warm | capture                                      |        47.304 [46.398..51.260] |        49.316 [48.016..49.499] |    1.043 | 
128MiB/32MiB  | pager | warm | write a quarter of the disk, 64 MiB at most  |        13.837 [12.742..14.115] |        14.734 [13.934..16.615] |    1.065 | 
128MiB/32MiB  | pager | warm | capture again                                |        61.784 [61.551..62.060] |        63.824 [63.427..68.597] |    1.033 | 
128MiB/32MiB  | pager | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 128, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
2GiB/300MiB   | store | cold | start a job and read one page                |     231.019 [229.222..250.350] |           0.109 [0.076..0.109] |    0.000 | 
2GiB/300MiB   | store | cold | start a job and read all its data            |     261.283 [259.369..280.956] |        31.434 [29.986..31.480] |    0.120 | 
2GiB/300MiB   | store | warm | start a job                                  |     118.046 [100.069..150.836] |           0.122 [0.109..0.798] |    0.001 | 
2GiB/300MiB   | store | warm | read one page                                |           0.004 [0.003..0.005] |           0.019 [0.008..0.021] |    4.747 | 
2GiB/300MiB   | store | warm | read all its data, 64 KiB at a time          |        30.481 [30.121..30.700] |        34.077 [31.736..34.128] |    1.118 | 
2GiB/300MiB   | store | warm | read all its data again                      |        30.417 [30.124..30.660] |        33.412 [31.408..33.662] |    1.098 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB reads of data              |           8.097 [7.807..8.558] |           7.151 [6.656..7.340] |    0.883 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB writes                     |        23.197 [21.969..33.166] |        24.441 [23.077..33.091] |    1.054 | 
2GiB/300MiB   | store | warm | the same 8192 writes again                   |        10.554 [10.172..14.845] |          9.813 [9.686..13.141] |    0.930 | 
2GiB/300MiB   | store | warm | 512 bytes into each of 8192 unwritten pages  |        12.209 [10.867..17.624] |        28.858 [28.230..41.263] |    2.364 | 
2GiB/300MiB   | store | warm | flush                                        |     192.846 [176.759..283.935] |     396.578 [379.221..548.207] |    2.056 | 
2GiB/300MiB   | store | warm | capture                                      |     146.083 [142.430..220.076] |     159.481 [143.041..214.212] |    1.092 | 
2GiB/300MiB   | store | warm | write a quarter of the disk, 64 MiB at most  |        22.039 [21.005..31.404] |        33.853 [28.727..41.341] |    1.536 | 
2GiB/300MiB   | store | warm | capture again                                |     203.757 [191.222..323.777] |     198.291 [191.622..403.177] |    0.973 | 
2GiB/300MiB   | store | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | start a job and read one page                |   1001.506 [991.898..1024.182] |           0.613 [0.584..0.897] |    0.001 | 
2GiB/300MiB   | pager | cold | start a job and read all its data            |  1032.171 [1022.448..1054.953] |     808.259 [785.071..846.442] |    0.783 | 
2GiB/300MiB   | pager | warm | start a job                                  |     106.270 [103.152..119.545] |           0.108 [0.103..0.116] |    0.001 | 
2GiB/300MiB   | pager | warm | read one page                                |           0.004 [0.004..0.008] |           0.265 [0.077..0.346] |   59.796 | 
2GiB/300MiB   | pager | warm | read all its data, 64 KiB at a time          |        30.688 [30.346..30.865] |        64.198 [62.249..65.422] |    2.092 | 
2GiB/300MiB   | pager | warm | read all its data again                      |        30.499 [30.293..31.014] |        33.879 [32.966..34.002] |    1.111 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB reads of data              |           8.159 [8.003..8.584] |           7.791 [7.118..7.914] |    0.955 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB writes                     |        23.394 [22.352..48.004] |        23.456 [23.015..24.446] |    1.003 | 
2GiB/300MiB   | pager | warm | the same 8192 writes again                   |        10.638 [10.152..11.214] |          9.948 [9.568..12.896] |    0.935 | 
2GiB/300MiB   | pager | warm | 512 bytes into each of 8192 unwritten pages  |        13.226 [12.830..15.196] |        29.020 [28.616..29.601] |    2.194 | 
2GiB/300MiB   | pager | warm | flush                                        |     191.469 [183.302..198.902] |     389.052 [380.113..396.032] |    2.032 | 
2GiB/300MiB   | pager | warm | capture                                      |     143.520 [142.128..149.796] |     145.477 [143.264..151.282] |    1.014 | 
2GiB/300MiB   | pager | warm | write a quarter of the disk, 64 MiB at most  |        21.833 [20.747..26.184] |        29.513 [28.209..30.779] |    1.352 | 
2GiB/300MiB   | pager | warm | capture again                                |     193.673 [191.337..198.984] |     194.695 [192.491..203.035] |    1.005 | 
2GiB/300MiB   | pager | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 1200, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
load average at end: 4.97 5.46 6.61 2/8068 503745
```

### Raw Output (Invocation 2)

```text
load average at start: 4.97 5.46 6.61 3/8068 503909
temp dir: /tmp
ms as median [min..max]; cold over 3 fresh workers per side, warm over 8 rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians
disk          | base  |      | operation                                    |                      copied ms |                        lazy ms |    ratio |
128MiB/32MiB  | store | cold | start a job and read one page                |        25.463 [20.650..26.241] |           0.036 [0.027..0.055] |    0.001 | 
128MiB/32MiB  | store | cold | start a job and read all its data            |        27.580 [22.407..28.754] |           2.008 [1.948..2.267] |    0.073 | 
128MiB/32MiB  | store | warm | start a job                                  |         10.289 [6.773..10.457] |           0.051 [0.035..0.067] |    0.005 | 
128MiB/32MiB  | store | warm | read one page                                |           0.004 [0.002..0.004] |           0.016 [0.006..0.018] |    4.073 | 
128MiB/32MiB  | store | warm | read all its data, 64 KiB at a time          |           2.978 [1.685..2.994] |           3.614 [1.970..3.720] |    1.213 | 
128MiB/32MiB  | store | warm | read all its data again                      |           2.959 [1.625..3.200] |           3.635 [1.885..3.704] |    1.228 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB reads of data              |           4.206 [3.953..4.525] |           4.786 [4.356..4.887] |    1.138 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB writes                     |        15.077 [14.692..17.884] |        18.020 [17.263..23.567] |    1.195 | 
128MiB/32MiB  | store | warm | the same 8192 writes again                   |           7.301 [7.094..7.907] |           7.189 [6.946..7.526] |    0.985 | 
128MiB/32MiB  | store | warm | 512 bytes into each of 6364 unwritten pages  |           3.338 [3.174..3.375] |        17.619 [17.229..17.783] |    5.279 | 
128MiB/32MiB  | store | warm | flush                                        |      107.612 [99.363..109.795] |      106.289 [98.179..108.685] |    0.988 | 
128MiB/32MiB  | store | warm | capture                                      |        46.911 [45.925..49.909] |        49.033 [47.692..49.421] |    1.045 | 
128MiB/32MiB  | store | warm | write a quarter of the disk, 64 MiB at most  |        13.875 [12.800..14.370] |        14.574 [13.852..14.945] |    1.050 | 
128MiB/32MiB  | store | warm | capture again                                |        62.091 [60.773..64.602] |        64.699 [62.734..66.032] |    1.042 | 
128MiB/32MiB  | store | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | start a job and read one page                |      110.028 [70.635..114.684] |           0.743 [0.527..0.779] |    0.007 | 
128MiB/32MiB  | pager | cold | start a job and read all its data            |      112.370 [73.255..117.633] |        85.521 [50.578..91.328] |    0.761 | 
128MiB/32MiB  | pager | warm | start a job                                  |         10.381 [7.607..14.383] |           0.042 [0.038..0.048] |    0.004 | 
128MiB/32MiB  | pager | warm | read one page                                |           0.004 [0.003..0.005] |           0.268 [0.053..0.301] |   71.411 | 
128MiB/32MiB  | pager | warm | read all its data, 64 KiB at a time          |           2.962 [2.118..3.027] |           7.102 [5.314..7.406] |    2.398 | 
128MiB/32MiB  | pager | warm | read all its data again                      |           2.925 [1.960..2.979] |           3.667 [2.250..3.696] |    1.254 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB reads of data              |           4.457 [4.287..4.675] |           4.863 [4.629..5.005] |    1.091 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB writes                     |        15.586 [14.638..17.606] |        18.044 [17.673..22.534] |    1.158 | 
128MiB/32MiB  | pager | warm | the same 8192 writes again                   |           7.541 [7.339..8.061] |           7.269 [7.142..7.687] |    0.964 | 
128MiB/32MiB  | pager | warm | 512 bytes into each of 6364 unwritten pages  |           3.485 [3.428..3.565] |        18.012 [17.822..21.756] |    5.169 | 
128MiB/32MiB  | pager | warm | flush                                        |     107.210 [100.758..111.580] |     108.296 [103.535..110.776] |    1.010 | 
128MiB/32MiB  | pager | warm | capture                                      |        47.349 [46.318..50.991] |        49.046 [47.958..52.828] |    1.036 | 
128MiB/32MiB  | pager | warm | write a quarter of the disk, 64 MiB at most  |        14.072 [12.927..14.414] |        14.722 [13.872..15.762] |    1.046 | 
128MiB/32MiB  | pager | warm | capture again                                |        61.948 [61.692..63.949] |        64.932 [63.383..69.572] |    1.048 | 
128MiB/32MiB  | pager | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 128, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
2GiB/300MiB   | store | cold | start a job and read one page                |     233.178 [229.222..238.147] |           0.106 [0.076..0.107] |    0.000 | 
2GiB/300MiB   | store | cold | start a job and read all its data            |     263.527 [260.152..269.073] |        31.528 [30.045..31.565] |    0.120 | 
2GiB/300MiB   | store | warm | start a job                                  |     101.686 [100.245..114.718] |           0.123 [0.110..0.143] |    0.001 | 
2GiB/300MiB   | store | warm | read one page                                |           0.004 [0.003..0.005] |           0.018 [0.009..0.020] |    4.321 | 
2GiB/300MiB   | store | warm | read all its data, 64 KiB at a time          |        30.369 [30.209..30.619] |        33.641 [32.096..34.341] |    1.108 | 
2GiB/300MiB   | store | warm | read all its data again                      |        30.266 [30.072..30.675] |        33.230 [31.723..33.426] |    1.098 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB reads of data              |           8.140 [7.869..8.426] |           7.064 [6.646..7.160] |    0.868 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB writes                     |        22.331 [21.737..27.001] |        23.565 [22.451..25.923] |    1.055 | 
2GiB/300MiB   | store | warm | the same 8192 writes again                   |        10.368 [10.144..10.848] |          9.721 [9.487..14.393] |    0.938 | 
2GiB/300MiB   | store | warm | 512 bytes into each of 8192 unwritten pages  |        11.771 [11.311..12.096] |        28.586 [27.982..30.061] |    2.428 | 
2GiB/300MiB   | store | warm | flush                                        |     190.208 [182.200..272.159] |     392.115 [384.920..501.621] |    2.062 | 
2GiB/300MiB   | store | warm | capture                                      |     147.432 [141.407..224.246] |     144.370 [141.237..176.894] |    0.979 | 
2GiB/300MiB   | store | warm | write a quarter of the disk, 64 MiB at most  |        21.452 [20.469..31.157] |        29.282 [28.372..36.781] |    1.365 | 
2GiB/300MiB   | store | warm | capture again                                |     192.680 [189.923..265.271] |     197.087 [191.613..272.592] |    1.023 | 
2GiB/300MiB   | store | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | start a job and read one page                |  1484.048 [1020.846..1522.321] |           0.610 [0.583..2.172] |    0.000 | 
2GiB/300MiB   | pager | cold | start a job and read all its data            |  1514.635 [1051.524..1552.831] |    761.177 [669.819..1269.049] |    0.503 | 
2GiB/300MiB   | pager | warm | start a job                                  |     104.573 [102.931..106.132] |           0.107 [0.097..0.170] |    0.001 | 
2GiB/300MiB   | pager | warm | read one page                                |           0.004 [0.003..0.006] |           0.244 [0.086..0.478] |   56.278 | 
2GiB/300MiB   | pager | warm | read all its data, 64 KiB at a time          |        30.616 [30.328..30.803] |        64.104 [63.199..64.699] |    2.094 | 
2GiB/300MiB   | pager | warm | read all its data again                      |        30.579 [30.117..30.811] |        33.848 [33.135..33.864] |    1.107 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB reads of data              |           8.196 [7.864..8.560] |           7.757 [7.194..7.903] |    0.946 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB writes                     |        22.603 [21.984..25.010] |        23.431 [22.542..24.772] |    1.037 | 
2GiB/300MiB   | pager | warm | the same 8192 writes again                   |        10.598 [10.292..11.150] |          9.929 [9.654..11.287] |    0.937 | 
2GiB/300MiB   | pager | warm | 512 bytes into each of 8192 unwritten pages  |        13.340 [12.834..13.879] |        29.628 [29.036..32.558] |    2.221 | 
2GiB/300MiB   | pager | warm | flush                                        |     186.136 [177.979..188.681] |     379.528 [348.115..388.000] |    2.039 | 
2GiB/300MiB   | pager | warm | capture                                      |     144.693 [141.820..149.828] |     145.237 [141.873..149.369] |    1.004 | 
2GiB/300MiB   | pager | warm | write a quarter of the disk, 64 MiB at most  |        22.134 [20.781..22.916] |        29.678 [28.564..33.581] |    1.341 | 
2GiB/300MiB   | pager | warm | capture again                                |     194.816 [191.232..203.053] |     195.727 [193.887..220.931] |    1.005 | 
2GiB/300MiB   | pager | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 1200, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
load average at end: 2.96 4.80 6.32 2/8063 517732
```

### Raw Output (Invocation 3)

```text
load average at start: 2.96 4.80 6.32 3/8063 517746
temp dir: /tmp
ms as median [min..max]; cold over 3 fresh workers per side, warm over 8 rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians
disk          | base  |      | operation                                    |                      copied ms |                        lazy ms |    ratio |
128MiB/32MiB  | store | cold | start a job and read one page                |        24.827 [21.384..26.708] |           0.032 [0.021..0.034] |    0.001 | 
128MiB/32MiB  | store | cold | start a job and read all its data            |        26.628 [23.094..28.842] |           2.068 [2.036..2.282] |    0.078 | 
128MiB/32MiB  | store | warm | start a job                                  |         10.323 [6.863..10.513] |           0.053 [0.036..0.060] |    0.005 | 
128MiB/32MiB  | store | warm | read one page                                |           0.004 [0.003..0.004] |           0.016 [0.006..0.043] |    4.056 | 
128MiB/32MiB  | store | warm | read all its data, 64 KiB at a time          |           2.976 [1.694..3.028] |           3.584 [2.062..3.658] |    1.204 | 
128MiB/32MiB  | store | warm | read all its data again                      |           2.959 [1.626..3.356] |           3.642 [2.120..3.664] |    1.231 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB reads of data              |           4.333 [4.095..5.001] |           4.890 [4.494..5.559] |    1.129 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB writes                     |        15.163 [14.877..15.895] |        18.243 [17.457..22.030] |    1.203 | 
128MiB/32MiB  | store | warm | the same 8192 writes again                   |          7.328 [7.158..10.945] |           7.149 [6.954..7.629] |    0.976 | 
128MiB/32MiB  | store | warm | 512 bytes into each of 6364 unwritten pages  |           3.330 [3.263..3.795] |        17.615 [17.105..18.112] |    5.290 | 
128MiB/32MiB  | store | warm | flush                                        |     104.406 [101.101..107.318] |     107.099 [101.434..111.759] |    1.026 | 
128MiB/32MiB  | store | warm | capture                                      |        47.295 [46.280..51.505] |        48.915 [48.073..52.565] |    1.034 | 
128MiB/32MiB  | store | warm | write a quarter of the disk, 64 MiB at most  |        13.774 [12.870..14.210] |        14.973 [13.902..15.322] |    1.087 | 
128MiB/32MiB  | store | warm | capture again                                |        62.617 [61.211..64.878] |        63.900 [63.320..68.105] |    1.020 | 
128MiB/32MiB  | store | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | start a job and read one page                |      109.343 [77.216..112.850] |           0.613 [0.463..0.777] |    0.006 | 
128MiB/32MiB  | pager | cold | start a job and read all its data            |      111.582 [79.424..115.375] |        90.700 [57.216..95.823] |    0.813 | 
128MiB/32MiB  | pager | warm | start a job                                  |         10.398 [7.447..10.800] |           0.042 [0.037..0.045] |    0.004 | 
128MiB/32MiB  | pager | warm | read one page                                |           0.004 [0.003..0.005] |           0.220 [0.064..0.343] |   53.918 | 
128MiB/32MiB  | pager | warm | read all its data, 64 KiB at a time          |           2.981 [1.986..3.063] |           6.991 [5.476..8.496] |    2.345 | 
128MiB/32MiB  | pager | warm | read all its data again                      |           2.957 [1.833..3.016] |           3.651 [2.261..3.709] |    1.235 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB reads of data              |           4.543 [4.379..4.878] |           4.964 [4.640..5.065] |    1.093 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB writes                     |        15.395 [14.631..15.921] |        17.918 [17.661..21.812] |    1.164 | 
128MiB/32MiB  | pager | warm | the same 8192 writes again                   |          7.659 [7.381..10.253] |           7.292 [7.238..7.715] |    0.952 | 
128MiB/32MiB  | pager | warm | 512 bytes into each of 6364 unwritten pages  |           3.476 [3.438..3.580] |        17.819 [17.661..18.509] |    5.126 | 
128MiB/32MiB  | pager | warm | flush                                        |     106.063 [103.511..107.581] |     106.757 [102.128..110.502] |    1.007 | 
128MiB/32MiB  | pager | warm | capture                                      |        47.584 [47.036..49.489] |        49.370 [48.392..52.736] |    1.038 | 
128MiB/32MiB  | pager | warm | write a quarter of the disk, 64 MiB at most  |        14.159 [13.189..14.732] |        15.227 [14.075..16.633] |    1.075 | 
128MiB/32MiB  | pager | warm | capture again                                |        62.690 [61.728..65.709] |        64.073 [63.392..66.035] |    1.022 | 
128MiB/32MiB  | pager | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 128, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
2GiB/300MiB   | store | cold | start a job and read one page                |     231.172 [225.933..238.898] |           0.110 [0.076..0.110] |    0.000 | 
2GiB/300MiB   | store | cold | start a job and read all its data            |     261.503 [256.284..269.484] |        31.694 [30.019..31.700] |    0.121 | 
2GiB/300MiB   | store | warm | start a job                                  |     102.821 [100.893..106.920] |           0.122 [0.110..0.134] |    0.001 | 
2GiB/300MiB   | store | warm | read one page                                |           0.005 [0.003..0.005] |           0.018 [0.009..0.020] |    3.917 | 
2GiB/300MiB   | store | warm | read all its data, 64 KiB at a time          |        30.446 [30.218..30.657] |        33.751 [32.002..33.911] |    1.109 | 
2GiB/300MiB   | store | warm | read all its data again                      |        30.371 [30.099..30.573] |        33.295 [31.470..33.529] |    1.096 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB reads of data              |           8.017 [7.729..8.351] |           7.071 [6.638..7.167] |    0.882 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB writes                     |        22.380 [22.052..23.216] |        23.431 [23.141..26.872] |    1.047 | 
2GiB/300MiB   | store | warm | the same 8192 writes again                   |        10.465 [10.190..10.803] |          9.730 [9.572..10.035] |    0.930 | 
2GiB/300MiB   | store | warm | 512 bytes into each of 8192 unwritten pages  |        11.751 [10.946..14.221] |        28.508 [27.890..31.923] |    2.426 | 
2GiB/300MiB   | store | warm | flush                                        |     188.582 [185.733..193.409] |     388.176 [382.538..406.289] |    2.058 | 
2GiB/300MiB   | store | warm | capture                                      |     146.586 [141.474..147.866] |     144.050 [142.279..146.852] |    0.983 | 
2GiB/300MiB   | store | warm | write a quarter of the disk, 64 MiB at most  |        21.491 [20.819..23.920] |        29.274 [28.718..29.736] |    1.362 | 
2GiB/300MiB   | store | warm | capture again                                |     193.254 [190.856..205.759] |     197.019 [191.885..202.574] |    1.019 | 
2GiB/300MiB   | store | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | start a job and read one page                |     989.589 [710.491..991.644] |           0.589 [0.580..0.997] |    0.001 | 
2GiB/300MiB   | pager | cold | start a job and read all its data            |   1020.112 [740.958..1021.918] |     819.300 [801.480..826.791] |    0.803 | 
2GiB/300MiB   | pager | warm | start a job                                  |     103.631 [102.296..142.506] |           0.111 [0.106..0.157] |    0.001 | 
2GiB/300MiB   | pager | warm | read one page                                |           0.005 [0.004..1.072] |           0.247 [0.077..0.285] |   53.964 | 
2GiB/300MiB   | pager | warm | read all its data, 64 KiB at a time          |        30.235 [29.984..30.516] |        64.518 [63.003..64.593] |    2.134 | 
2GiB/300MiB   | pager | warm | read all its data again                      |        30.123 [29.698..30.462] |        33.386 [32.790..33.591] |    1.108 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB reads of data              |           8.084 [7.784..8.494] |           7.811 [7.126..8.032] |    0.966 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB writes                     |        22.548 [21.826..27.665] |        23.343 [22.609..34.105] |    1.035 | 
2GiB/300MiB   | pager | warm | the same 8192 writes again                   |        10.690 [10.217..16.402] |          9.831 [9.660..14.557] |    0.920 | 
2GiB/300MiB   | pager | warm | 512 bytes into each of 8192 unwritten pages  |        13.273 [12.895..18.433] |        28.991 [28.550..36.379] |    2.184 | 
2GiB/300MiB   | pager | warm | flush                                        |     192.774 [184.849..276.905] |     396.990 [382.292..571.310] |    2.059 | 
2GiB/300MiB   | pager | warm | capture                                      |     149.880 [141.522..299.194] |     149.245 [141.007..293.901] |    0.996 | 
2GiB/300MiB   | pager | warm | write a quarter of the disk, 64 MiB at most  |        21.492 [20.558..57.128] |        29.087 [28.264..47.825] |    1.353 | 
2GiB/300MiB   | pager | warm | capture again                                |     194.697 [191.469..373.003] |     201.986 [191.394..299.794] |    1.037 | 
2GiB/300MiB   | pager | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 1200, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
load average at end: 3.10 4.59 6.16 1/8052 531458
```

### Raw Output (Memory File System; the Directory's Name Replaced)

```text
load average at start: 11.79 7.26 5.61 12/8160 2372036
temp dir: /dev/shm/<dir>
ms as median [min..max]; cold over 3 fresh workers per side, warm over 8 rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians
disk          | base  |      | operation                                    |                      copied ms |                        lazy ms |    ratio |
128MiB/32MiB  | store | cold | start a job and read one page                |        22.860 [22.001..24.958] |           0.031 [0.022..0.034] |    0.001 | 
128MiB/32MiB  | store | cold | start a job and read all its data            |        26.640 [25.970..29.377] |           5.127 [5.020..5.558] |    0.192 | 
128MiB/32MiB  | store | warm | start a job                                  |         12.685 [9.881..15.012] |           0.048 [0.030..0.063] |    0.004 | 
128MiB/32MiB  | store | warm | read one page                                |           0.003 [0.002..0.005] |           0.017 [0.007..0.021] |    6.559 | 
128MiB/32MiB  | store | warm | read all its data, 64 KiB at a time          |           4.837 [3.453..5.306] |           5.819 [4.862..6.089] |    1.203 | 
128MiB/32MiB  | store | warm | read all its data again                      |           4.524 [3.480..4.900] |           5.711 [4.867..5.967] |    1.263 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB reads of data              |           5.093 [4.768..5.481] |           5.950 [5.566..6.446] |    1.168 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB writes                     |           8.782 [8.063..9.269] |         10.016 [9.436..10.549] |    1.141 | 
128MiB/32MiB  | store | warm | the same 8192 writes again                   |           6.366 [6.056..6.920] |           6.718 [6.327..7.322] |    1.055 | 
128MiB/32MiB  | store | warm | 512 bytes into each of 6364 unwritten pages  |           3.320 [3.049..4.245] |        15.280 [13.679..16.638] |    4.602 | 
128MiB/32MiB  | store | warm | flush                                        |           0.001 [0.000..0.002] |           0.002 [0.000..0.002] |    1.073 | 
128MiB/32MiB  | store | warm | capture                                      |        45.130 [43.690..49.254] |        46.507 [44.439..47.575] |    1.031 | 
128MiB/32MiB  | store | warm | write a quarter of the disk, 64 MiB at most  |           6.632 [6.020..6.721] |           6.571 [6.194..6.852] |    0.991 | 
128MiB/32MiB  | store | warm | capture again                                |        61.227 [59.659..66.282] |        61.831 [61.157..70.913] |    1.010 | 
128MiB/32MiB  | store | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.6 MiB, lazy 71.6 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | start a job and read one page                |        59.636 [58.518..60.169] |           0.705 [0.521..1.561] |    0.012 | 
128MiB/32MiB  | pager | cold | start a job and read all its data            |        64.070 [63.036..64.250] |        57.024 [55.997..57.173] |    0.890 | 
128MiB/32MiB  | pager | warm | start a job                                  |         12.775 [8.586..14.192] |           0.028 [0.024..0.029] |    0.002 | 
128MiB/32MiB  | pager | warm | read one page                                |           0.003 [0.002..0.003] |           0.204 [0.076..0.323] |   80.360 | 
128MiB/32MiB  | pager | warm | read all its data, 64 KiB at a time          |           4.700 [3.819..4.980] |           8.345 [7.834..8.811] |    1.775 | 
128MiB/32MiB  | pager | warm | read all its data again                      |           4.536 [3.366..4.725] |           4.522 [4.118..5.000] |    0.997 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB reads of data              |           5.025 [4.868..5.128] |           6.158 [6.093..6.237] |    1.225 | 
128MiB/32MiB  | pager | warm | 8192 random 4 KiB writes                     |           8.206 [7.722..8.744] |          9.675 [9.157..10.061] |    1.179 | 
128MiB/32MiB  | pager | warm | the same 8192 writes again                   |           6.373 [5.887..6.834] |           6.904 [6.341..7.085] |    1.083 | 
128MiB/32MiB  | pager | warm | 512 bytes into each of 6364 unwritten pages  |           3.349 [3.070..3.429] |        14.644 [14.251..15.606] |    4.373 | 
128MiB/32MiB  | pager | warm | flush                                        |           0.002 [0.000..0.002] |           0.001 [0.000..0.002] |    0.889 | 
128MiB/32MiB  | pager | warm | capture                                      |        45.772 [44.144..51.506] |        46.105 [43.957..49.353] |    1.007 | 
128MiB/32MiB  | pager | warm | write a quarter of the disk, 64 MiB at most  |           6.531 [6.056..7.012] |           6.974 [5.991..7.336] |    1.068 | 
128MiB/32MiB  | pager | warm | capture again                                |        61.482 [59.708..62.804] |        61.654 [60.402..66.312] |    1.003 | 
128MiB/32MiB  | pager | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.6 MiB, lazy 71.6 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 128, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
2GiB/300MiB   | store | cold | start a job and read one page                |     231.769 [229.117..245.136] |           0.096 [0.073..0.109] |    0.000 | 
2GiB/300MiB   | store | cold | start a job and read all its data            |     275.676 [270.884..289.650] |        56.359 [56.010..62.245] |    0.204 | 
2GiB/300MiB   | store | warm | start a job                                  |     125.611 [110.511..136.519] |           0.122 [0.103..0.132] |    0.001 | 
2GiB/300MiB   | store | warm | read one page                                |           0.003 [0.002..0.005] |           0.019 [0.007..0.023] |    5.534 | 
2GiB/300MiB   | store | warm | read all its data, 64 KiB at a time          |        52.147 [42.838..58.983] |        57.579 [56.669..65.516] |    1.104 | 
2GiB/300MiB   | store | warm | read all its data again                      |        52.976 [42.555..63.477] |        56.854 [55.983..66.959] |    1.073 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB reads of data              |           8.070 [7.755..9.296] |          9.576 [9.170..12.404] |    1.187 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB writes                     |        12.884 [11.899..15.626] |        13.764 [12.895..18.662] |    1.068 | 
2GiB/300MiB   | store | warm | the same 8192 writes again                   |          9.260 [8.530..11.285] |          9.479 [8.861..11.441] |    1.024 | 
2GiB/300MiB   | store | warm | 512 bytes into each of 8192 unwritten pages  |           5.620 [5.225..6.401] |        22.271 [21.240..22.605] |    3.963 | 
2GiB/300MiB   | store | warm | flush                                        |           0.001 [0.000..0.002] |           0.001 [0.000..0.002] |    0.940 | 
2GiB/300MiB   | store | warm | capture                                      |     105.341 [103.324..116.316] |     105.716 [103.891..112.426] |    1.004 | 
2GiB/300MiB   | store | warm | write a quarter of the disk, 64 MiB at most  |        14.299 [13.955..18.078] |        16.186 [15.652..19.882] |    1.132 | 
2GiB/300MiB   | store | warm | capture again                                |     153.550 [150.631..161.057] |     151.179 [150.738..153.535] |    0.985 | 
2GiB/300MiB   | store | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.7 MiB, lazy 124.7 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | start a job and read one page                |     590.785 [586.220..592.167] |           0.818 [0.577..0.971] |    0.001 | 
2GiB/300MiB   | pager | cold | start a job and read all its data            |     635.197 [631.893..644.899] |     516.799 [495.232..526.327] |    0.814 | 
2GiB/300MiB   | pager | warm | start a job                                  |     125.726 [119.302..126.310] |           0.093 [0.084..0.143] |    0.001 | 
2GiB/300MiB   | pager | warm | read one page                                |           0.004 [0.002..0.004] |           0.123 [0.081..0.144] |   34.205 | 
2GiB/300MiB   | pager | warm | read all its data, 64 KiB at a time          |        51.962 [50.876..52.780] |        86.058 [84.797..87.271] |    1.656 | 
2GiB/300MiB   | pager | warm | read all its data again                      |        51.665 [50.861..52.964] |        57.459 [56.623..57.915] |    1.112 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB reads of data              |           8.250 [7.887..8.570] |           9.528 [9.196..9.751] |    1.155 | 
2GiB/300MiB   | pager | warm | 8192 random 4 KiB writes                     |        13.047 [12.211..13.279] |        13.766 [13.232..14.148] |    1.055 | 
2GiB/300MiB   | pager | warm | the same 8192 writes again                   |          9.266 [8.924..10.006] |           9.607 [8.747..9.765] |    1.037 | 
2GiB/300MiB   | pager | warm | 512 bytes into each of 8192 unwritten pages  |           5.653 [5.490..5.844] |        22.494 [21.763..23.418] |    3.979 | 
2GiB/300MiB   | pager | warm | flush                                        |           0.001 [0.000..0.002] |           0.001 [0.000..0.002] |    1.055 | 
2GiB/300MiB   | pager | warm | capture                                      |     105.408 [102.896..136.664] |     105.817 [102.078..106.934] |    1.004 | 
2GiB/300MiB   | pager | warm | write a quarter of the disk, 64 MiB at most  |        14.206 [13.727..14.550] |        15.848 [15.461..18.250] |    1.116 | 
2GiB/300MiB   | pager | warm | capture again                                |     152.451 [151.205..154.269] |     151.769 [149.892..153.832] |    0.996 | 
2GiB/300MiB   | pager | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.7 MiB, lazy 124.7 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 1200, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
load average at end: 8.15 6.81 5.51 3/8118 2381362
```

## Pager Cache Fill Unit: 256 KiB, 4 MiB and One Blob (`fill_unit`, #1980)

What the worker cache reads from upstream on a miss. The cache indexes a blob in units counted from its first byte and fetches whole units; the question on #1980 was whether the unit should be 256 KiB, 4 MiB or one blob (`DEFAULT_BLOB_CAP`, 8 MiB). The benchmark drives the production cache behind its store adapter (`PagerCacheBlobStore`) with each unit in its own process, against an in-memory upstream that counts the payload ranges it is asked for. Every returned byte is checked.

The upstream comes in two forms. `instant` answers at once, so the time is the cache's own work. `delayed` sleeps 5 ms per request and 4 ns per byte (about 250 MB/s), a stand-in for a remote miss that anyone can run. The request and byte counts are exact and the same in every repeat and in both invocations. The `delayed` times follow from that model and are not a measurement of an object store.

Rows, each on a fresh cache directory, three repeats:

- `dense_48mib`: six 8 MiB blobs read end to end in 1 MiB reads.
- `scattered_256_pages`: 256 single pages at pseudo-random offsets across the same 48 MiB (the offsets of the diagnostic on #1980).
- `seams_between_blobs`: the last page of each blob and the first page of the next, ten pages in six blobs.
- `short_blobs_64x100kib`: 64 blobs of 100 KiB, each read whole.
- `inside_and_tail_of_short_last_unit`: a 5 MiB + 12 KiB blob, three pages in its middle and then its last two.
- `waiters_*`: eight threads released together on one cold blob: the same page, eight pages of one 256 KiB unit, eight pages 1 MiB apart.

### Commands

```sh
cargo bench -q -p rvisor-worker-pager --bench fill_unit
```

Run twice, back to back: once at the commit that adds the benchmark (the default unit was still 256 KiB there; the benchmark sets each unit itself), and once at the commit that changes the default and the job charge.

### Environment

- **Commits:** invocation 1 at `15e4d63d7659cb7d4c6afff726ceff7fc96c816d`, invocation 2 at `738aeebe4bc4155f3780c1e9b8eb5627b5c2dc5f` (`storage/pager-fill-default`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **File system of the cache directory:** ext4
- **Host load:** 1-minute load average 3.9 at the start of invocation 1 and 3.2 at its end; 3.6 and 3.1 for invocation 2. The author ran nothing on the host during either beyond short file reads.
- The upstream is in memory in the benchmark's own process. No network, no pager daemon, no object store.

### Summary

Requests and bytes asked of the upstream (identical in every repeat, for both upstream forms, in both invocations):

| Row | 256 KiB | 4 MiB | one blob (8 MiB) |
|---|---|---|---|
| `dense_48mib` | 192 requests, 50,331,648 B | 12, 50,331,648 B | 6, 50,331,648 B |
| `scattered_256_pages` (1,015,808 distinct bytes read) | 136, 35,651,584 B | 12, 50,331,648 B | 6, 50,331,648 B |
| `seams_between_blobs` (40,960 bytes read) | 10, 2,621,440 B | 10, 41,943,040 B | 6, 50,331,648 B |
| `short_blobs_64x100kib` | 64, 6,553,600 B | 64, 6,553,600 B | 64, 6,553,600 B |
| `inside_and_tail_of_short_last_unit` (20,480 bytes read) | 2, 274,432 B | 2, 5,255,168 B | 1, 5,255,168 B |
| `waiters_same_page` | 1 (7 joined) | 1 (7 joined) | 1 (7 joined) |
| `waiters_pages_of_one_256kib` | 1 (7 joined) | 1 (7 joined) | 1 (7 joined) |
| `waiters_pages_1mib_apart` | 8 (0 joined) | 2 (6 joined) | 1 (7 joined) |

No byte was asked of the upstream twice in any row (`asked_again_bytes=0` on all 78 rows of both invocations), and a second pass over a warm cache asked for nothing.

Total time of the first pass with the `delayed` upstream, ms, median `(min-max)` of three repeats, invocation 1 / invocation 2:

| Row | 256 KiB | 4 MiB | one blob (8 MiB) |
|---|---|---|---|
| `dense_48mib` | 1239.13 (1236.89-1245.67) / 1243.67 (1239.63-1252.64) | 303.32 (303.08-306.40) / 305.28 (303.79-309.72) | 271.46 (271.37-277.97) / 274.20 (272.33-284.49) |
| `scattered_256_pages` | 874.59 (871.36-875.22) / 873.17 (871.96-873.97) | 295.85 (295.42-296.90) / 298.44 (295.79-303.83) | 263.56 (263.27-263.64) / 263.99 (263.95-266.20) |
| `seams_between_blobs` | 63.93 (63.92-64.00) / 63.95 (63.88-70.29) | 245.62 (245.42-247.70) / 248.18 (245.92-248.32) | 263.76 (263.25-268.46) / 263.88 (262.88-265.32) |
| `short_blobs_64x100kib` | 363.39 (360.84-364.39) / 364.54 (360.64-368.01) | 363.55 (362.58-365.52) / 362.90 (360.43-364.33) | 363.54 (362.42-364.69) / 362.45 (360.32-363.32) |
| `inside_and_tail_of_short_last_unit` | 11.58 (11.57-11.63) / 11.60 (11.57-11.63) | 34.68 (34.60-34.78) / 34.88 (34.56-35.67) | 29.48 (29.44-29.64) / 29.59 (29.52-29.59) |
| `waiters_same_page` | 8.14 (7.45-8.61) / 7.51 (7.33-7.70) | 28.69 (25.46-29.68) / 25.82 (25.79-26.12) | 46.21 (44.83-48.60) / 48.61 (48.37-51.64) |
| `waiters_pages_1mib_apart` | 11.88 (11.37-12.06) / 16.69 (14.69-21.48) | 27.10 (27.08-27.37) / 27.08 (27.04-30.98) | 45.77 (45.12-45.80) / 45.87 (45.57-48.46) |

The same with the `instant` upstream (the cache's own cost of a fill):

| Row | 256 KiB | 4 MiB | one blob (8 MiB) |
|---|---|---|---|
| `dense_48mib` | 129.46 (125.78-130.24) / 130.43 (127.92-139.65) | 39.67 (39.65-44.53) / 40.21 (39.18-49.40) | 40.56 (39.03-47.18) / 39.45 (39.29-47.71) |
| `scattered_256_pages` | 54.22 (53.93-54.67) / 54.32 (53.20-54.76) | 35.13 (32.02-35.30) / 32.10 (31.50-36.11) | 31.47 (30.96-32.41) / 31.77 (30.73-44.84) |
| `seams_between_blobs` | 2.62 (2.60-2.63) / 2.66 (2.61-2.70) | 28.00 (27.82-29.60) / 25.62 (25.56-25.63) | 30.00 (29.33-30.11) / 30.01 (29.57-30.37) |
| `short_blobs_64x100kib` | 9.74 (9.73-10.02) / 9.78 (9.55-10.18) | 9.84 (9.58-10.19) / 9.80 (9.58-10.07) | 10.02 (9.47-10.57) / 9.78 (9.55-10.16) |

The wait of the first read of a cold blob, `delayed` upstream, `scattered_256_pages` (`first_ms`), invocation 1 / 2: 6.44 / 6.42 ms at 256 KiB, 24.59 / 24.69 ms at 4 MiB, 43.79 / 43.93 ms at one blob. The 95th percentile read of the same row: 6.50 ms, 0.01 ms, 0.00 ms (invocation 1).

What a job is charged for the 64 short blobs (6,553,600 bytes stored; `cache_accounted_bytes=6553600` at every unit in both invocations):

| Commit | 256 KiB | 4 MiB | one blob (8 MiB) |
|---|---|---|---|
| `15e4d63d` (charge rounds to the fill unit) | 17,301,504 | 268,959,744 | 537,395,200 |
| `738aeebe` (charge rounds to `JOB_CHARGE_UNIT`, 256 KiB) | 17,301,504 | 17,301,504 | 17,301,504 |

Peak resident memory of the benchmark process, which also holds the upstream's blobs (about 59 MiB), invocation 1 / 2: 124,448 / 130,264 kB at 256 KiB, 162,080 / 162,744 kB at 4 MiB, 215,580 / 215,748 kB at one blob.

### Reading

- **Decided: the cache fills one blob per miss by default** (`DEFAULT_FILL_UNIT = DEFAULT_BLOB_CAP`), as #1980 asks. A blob read densely costs 6 requests where 256 KiB costs 192, and under the delay model 271 ms where 256 KiB costs 1,239 ms; the two invocations agree to about 1% on these rows and the ranges do not overlap. The cache's own cost for the same read falls from about 130 ms to about 40 ms.
- **4 MiB and one blob are close on the dense and scattered rows** (303 against 271 ms, 296 against 264 ms under the model). The gap between them is the 5 ms per request the model charges, so it moves with that parameter. One blob is chosen because it is what #1980 asks for and it is one request per blob; this record does not show 4 MiB to be worse by more than the model's round trip.
- **Measured exception, sparse touches:** a few pages of each of many blobs cost more with a larger unit. Ten pages at the seams of six blobs take 64 ms and 2.6 MB at 256 KiB, and 264 ms and 50.3 MB at one blob: 4.1 times the time and 19 times the bytes. The first read of a cold blob waits for the whole fill: 6.4 ms at 256 KiB, 43.8 ms at one blob under the model. Later reads of the blob wait for nothing. A workload that touches one page of each blob and never returns pays this in full; the scattered row, 256 pages over six blobs, is already faster with one blob (264 against 875 ms) because the pages share blobs.
- **Measured exception, waiters:** eight readers of one cold blob share one fill at every unit, and each waits for that fill: 7 to 8 ms at 256 KiB, 45 to 49 ms at one blob under the model.
- **Short blobs are unaffected.** A blob shorter than the unit is one request for its own length at every unit.
- **The job charge no longer follows the fill unit.** At `15e4d63d` a job that read 64 blobs of 100 KiB was charged 537 MB with a one-blob unit, 82 times the bytes stored. At `738aeebe` the charge rounds to `JOB_CHARGE_UNIT` (256 KiB) at every fill unit, so the default change does not alter what a job's budget admits.
- **Memory:** the process peak rose by 32 to 38 MB from 256 KiB to 4 MiB and by 85 to 91 MB from 256 KiB to one blob, with at most eight readers and one fill of a blob at a time. What a worker with many concurrent fills holds was not measured.
- **Not measured here:** a real object store or network; the pager daemon and its client (the benchmark calls the cache in process); the bucket-mount cache (`ExternalCache`), which keeps a unit of at most 256 KiB and is not changed by this default; replay of a recorded working set; a host with a file system other than ext4.

### Raw Output (Invocation 1, `15e4d63d`)

```text
delayed upstream: 5 ms per request and 4 ns per byte; repeats=3; times are median (min-max) ms
unit=262144 upstream=instant row=dense_48mib requests=192 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=129.46 (125.78-130.24) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=2.21 (2.16-2.91) p95_ms=2.98 (2.86-3.18)
unit=262144 upstream=instant row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=9.37 (8.72-9.58) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.19 (0.17-0.19) p95_ms=0.19 (0.18-0.20)
unit=262144 upstream=instant row=scattered_256_pages requests=136 upstream_bytes=35651584 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=54.22 (53.93-54.67) distinct_bytes=1015808 upstream_over_distinct=35.10 first_ms=0.29 (0.28-0.32) p95_ms=0.86 (0.84-0.86)
unit=262144 upstream=instant row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.71 (0.70-0.76) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=instant row=seams_between_blobs requests=10 upstream_bytes=2621440 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=2.62 (2.60-2.63) distinct_bytes=40960 upstream_over_distinct=64.00 first_ms=0.29 (0.28-0.30) p95_ms=0.30 (0.29-0.30)
unit=262144 upstream=instant row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=instant row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=262144 upstream=instant row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=9.74 (9.73-10.02) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=0.16 (0.16-0.16) p95_ms=0.17 (0.17-0.18)
unit=262144 upstream=instant row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.27 (1.27-1.67) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=262144 upstream=instant row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=274432 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.31 (0.31-0.38) distinct_bytes=20480 upstream_over_distinct=13.40 first_ms=0.26 (0.26-0.32) p95_ms=0.26 (0.26-0.32)
unit=262144 upstream=instant row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=instant row=waiters_same_page requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=1.56 (1.08-1.72) joined_in_flight=7
unit=262144 upstream=instant row=waiters_pages_of_one_256kib requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=0.85 (0.79-1.09) joined_in_flight=7
unit=262144 upstream=instant row=waiters_pages_1mib_apart requests=8 upstream_bytes=2097152 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=5.22 (4.28-5.86) joined_in_flight=0
unit=262144 upstream=delayed row=dense_48mib requests=192 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=1239.13 (1236.89-1245.67) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=25.77 (25.74-25.95) p95_ms=26.34 (25.93-26.84)
unit=262144 upstream=delayed row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=11.16 (10.80-11.38) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.24 (0.22-0.24) p95_ms=0.23 (0.22-0.26)
unit=262144 upstream=delayed row=scattered_256_pages requests=136 upstream_bytes=35651584 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=874.59 (871.36-875.22) distinct_bytes=1015808 upstream_over_distinct=35.10 first_ms=6.44 (6.43-6.55) p95_ms=6.50 (6.49-6.50)
unit=262144 upstream=delayed row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.82 (0.81-1.22) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.01) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=delayed row=seams_between_blobs requests=10 upstream_bytes=2621440 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=63.93 (63.92-64.00) distinct_bytes=40960 upstream_over_distinct=64.00 first_ms=6.39 (6.39-6.42) p95_ms=6.41 (6.41-6.44)
unit=262144 upstream=delayed row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.04) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.01 (0.01-0.01) p95_ms=0.01 (0.01-0.01)
unit=262144 upstream=delayed row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=262144 upstream=delayed row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=363.39 (360.84-364.39) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=5.64 (5.64-5.65) p95_ms=5.66 (5.64-5.67)
unit=262144 upstream=delayed row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.68 (1.35-1.84) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.03 (0.02-0.03) p95_ms=0.03 (0.02-0.03)
unit=262144 upstream=delayed row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=274432 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=11.58 (11.57-11.63) distinct_bytes=20480 upstream_over_distinct=13.40 first_ms=6.40 (6.40-6.43) p95_ms=6.40 (6.40-6.43)
unit=262144 upstream=delayed row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=delayed row=waiters_same_page requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=8.14 (7.45-8.61) joined_in_flight=7
unit=262144 upstream=delayed row=waiters_pages_of_one_256kib requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=7.30 (7.16-8.16) joined_in_flight=7
unit=262144 upstream=delayed row=waiters_pages_1mib_apart requests=8 upstream_bytes=2097152 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=11.88 (11.37-12.06) joined_in_flight=0
unit=262144 peak_rss_of_the_process=124448 kB
unit=4194304 upstream=instant row=dense_48mib requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=39.67 (39.65-44.53) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=2.84 (2.80-4.96) p95_ms=2.82 (2.82-3.84)
unit=4194304 upstream=instant row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=7.94 (7.77-8.07) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.15 (0.15-0.16) p95_ms=0.16 (0.16-0.16)
unit=4194304 upstream=instant row=scattered_256_pages requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=35.13 (32.02-35.30) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=2.64 (2.61-2.65) p95_ms=0.02 (0.02-0.02)
unit=4194304 upstream=instant row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.60 (0.59-0.61) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=4194304 upstream=instant row=seams_between_blobs requests=10 upstream_bytes=41943040 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=28.00 (27.82-29.60) distinct_bytes=40960 upstream_over_distinct=1024.00 first_ms=2.55 (2.51-2.56) p95_ms=3.33 (3.26-4.30)
unit=4194304 upstream=instant row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.01) p95_ms=0.00 (0.00-0.01)
unit=4194304 upstream=instant row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=268959744
unit=4194304 upstream=instant row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=9.84 (9.58-10.19) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=0.15 (0.15-0.19) p95_ms=0.17 (0.17-0.18)
unit=4194304 upstream=instant row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.32 (1.29-1.87) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.03 (0.02-0.04) p95_ms=0.02 (0.02-0.03)
unit=4194304 upstream=instant row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=3.40 (3.24-5.40) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=2.67 (2.59-2.69) p95_ms=2.67 (2.59-2.71)
unit=4194304 upstream=instant row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.01) p95_ms=0.00 (0.00-0.01)
unit=4194304 upstream=instant row=waiters_same_page requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=5.35 (5.14-5.80) joined_in_flight=7
unit=4194304 upstream=instant row=waiters_pages_of_one_256kib requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=5.03 (4.21-6.40) joined_in_flight=7
unit=4194304 upstream=instant row=waiters_pages_1mib_apart requests=2 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=6.83 (5.46-8.59) joined_in_flight=6
unit=4194304 upstream=delayed row=dense_48mib requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=303.32 (303.08-306.40) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=24.73 (24.66-26.20) p95_ms=24.81 (24.77-24.84)
unit=4194304 upstream=delayed row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=8.40 (8.05-9.25) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.18 (0.15-0.18) p95_ms=0.18 (0.16-0.20)
unit=4194304 upstream=delayed row=scattered_256_pages requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=295.85 (295.42-296.90) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=24.59 (24.54-24.66) p95_ms=0.01 (0.01-0.01)
unit=4194304 upstream=delayed row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.66 (0.64-0.69) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=4194304 upstream=delayed row=seams_between_blobs requests=10 upstream_bytes=41943040 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=245.62 (245.42-247.70) distinct_bytes=40960 upstream_over_distinct=1024.00 first_ms=24.60 (24.47-26.43) p95_ms=24.66 (24.60-26.43)
unit=4194304 upstream=delayed row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.04 (0.04-0.04) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.01 (0.01-0.01) p95_ms=0.01 (0.01-0.01)
unit=4194304 upstream=delayed row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=268959744
unit=4194304 upstream=delayed row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=363.55 (362.58-365.52) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=5.66 (5.64-5.66) p95_ms=5.74 (5.73-5.74)
unit=4194304 upstream=delayed row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.36 (1.14-1.72) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.02) p95_ms=0.02 (0.02-0.03)
unit=4194304 upstream=delayed row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=34.68 (34.60-34.78) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=24.56 (24.43-24.75) p95_ms=24.56 (24.43-24.75)
unit=4194304 upstream=delayed row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.01 (0.01-0.01) p95_ms=0.01 (0.01-0.01)
unit=4194304 upstream=delayed row=waiters_same_page requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=28.69 (25.46-29.68) joined_in_flight=7
unit=4194304 upstream=delayed row=waiters_pages_of_one_256kib requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=25.54 (25.35-28.68) joined_in_flight=7
unit=4194304 upstream=delayed row=waiters_pages_1mib_apart requests=2 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=27.10 (27.08-27.37) joined_in_flight=6
unit=4194304 peak_rss_of_the_process=162080 kB
unit=8388608 upstream=instant row=dense_48mib requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=40.56 (39.03-47.18) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=5.38 (5.26-8.75) p95_ms=5.38 (5.32-7.29)
unit=8388608 upstream=instant row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=7.95 (7.92-7.97) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.16 (0.15-0.18) p95_ms=0.16 (0.16-0.16)
unit=8388608 upstream=instant row=scattered_256_pages requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=31.47 (30.96-32.41) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=5.13 (5.12-5.57) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.62 (0.61-0.66) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=seams_between_blobs requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=30.00 (29.33-30.11) distinct_bytes=40960 upstream_over_distinct=1228.80 first_ms=4.92 (4.81-5.06) p95_ms=5.09 (5.02-5.14)
unit=8388608 upstream=instant row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=537395200
unit=8388608 upstream=instant row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=10.02 (9.47-10.57) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=0.17 (0.16-0.18) p95_ms=0.18 (0.17-0.18)
unit=8388608 upstream=instant row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.27 (1.27-1.69) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=8388608 upstream=instant row=inside_and_tail_of_short_last_unit requests=1 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=3.22 (3.04-3.25) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=3.22 (3.04-3.24) p95_ms=3.22 (3.04-3.24)
unit=8388608 upstream=instant row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.00-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=waiters_same_page requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=9.62 (9.19-9.85) joined_in_flight=7
unit=8388608 upstream=instant row=waiters_pages_of_one_256kib requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=8.09 (5.22-8.48) joined_in_flight=7
unit=8388608 upstream=instant row=waiters_pages_1mib_apart requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=8.39 (5.39-9.12) joined_in_flight=7
unit=8388608 upstream=delayed row=dense_48mib requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=271.46 (271.37-277.97) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=43.91 (43.88-46.88) p95_ms=43.94 (43.93-44.24)
unit=8388608 upstream=delayed row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=8.72 (8.49-9.32) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.18 (0.17-0.19) p95_ms=0.18 (0.18-0.20)
unit=8388608 upstream=delayed row=scattered_256_pages requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=263.56 (263.27-263.64) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=43.79 (43.74-43.85) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=delayed row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.67 (0.67-0.68) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=delayed row=seams_between_blobs requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=263.76 (263.25-268.46) distinct_bytes=40960 upstream_over_distinct=1228.80 first_ms=43.87 (43.80-46.59) p95_ms=44.06 (44.02-46.59)
unit=8388608 upstream=delayed row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.04) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.01 (0.01-0.01) p95_ms=0.01 (0.01-0.01)
unit=8388608 upstream=delayed row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=537395200
unit=8388608 upstream=delayed row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=363.54 (362.42-364.69) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=5.66 (5.65-7.98) p95_ms=5.74 (5.73-5.74)
unit=8388608 upstream=delayed row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.42 (1.29-1.64) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.02) p95_ms=0.02 (0.02-0.03)
unit=8388608 upstream=delayed row=inside_and_tail_of_short_last_unit requests=1 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=29.48 (29.44-29.64) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=29.47 (29.43-29.63) p95_ms=29.47 (29.43-29.63)
unit=8388608 upstream=delayed row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=delayed row=waiters_same_page requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=46.21 (44.83-48.60) joined_in_flight=7
unit=8388608 upstream=delayed row=waiters_pages_of_one_256kib requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=46.07 (45.33-48.04) joined_in_flight=7
unit=8388608 upstream=delayed row=waiters_pages_1mib_apart requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=45.77 (45.12-45.80) joined_in_flight=7
unit=8388608 peak_rss_of_the_process=215580 kB
```

### Raw Output (Invocation 2, `738aeebe`)

```text
delayed upstream: 5 ms per request and 4 ns per byte; repeats=3; times are median (min-max) ms
unit=262144 upstream=instant row=dense_48mib requests=192 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=130.43 (127.92-139.65) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=2.27 (2.14-2.71) p95_ms=3.09 (2.92-4.26)
unit=262144 upstream=instant row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=8.64 (8.62-9.05) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.16 (0.16-0.19) p95_ms=0.18 (0.18-0.19)
unit=262144 upstream=instant row=scattered_256_pages requests=136 upstream_bytes=35651584 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=54.32 (53.20-54.76) distinct_bytes=1015808 upstream_over_distinct=35.10 first_ms=0.30 (0.29-0.30) p95_ms=0.84 (0.81-0.85)
unit=262144 upstream=instant row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.70 (0.68-0.72) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=instant row=seams_between_blobs requests=10 upstream_bytes=2621440 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=2.66 (2.61-2.70) distinct_bytes=40960 upstream_over_distinct=64.00 first_ms=0.27 (0.26-0.31) p95_ms=0.31 (0.29-0.32)
unit=262144 upstream=instant row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=instant row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=262144 upstream=instant row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=9.78 (9.55-10.18) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=0.16 (0.16-0.19) p95_ms=0.18 (0.17-0.19)
unit=262144 upstream=instant row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.34 (1.31-1.65) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=262144 upstream=instant row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=274432 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.35 (0.31-0.37) distinct_bytes=20480 upstream_over_distinct=13.40 first_ms=0.29 (0.27-0.30) p95_ms=0.29 (0.27-0.30)
unit=262144 upstream=instant row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=instant row=waiters_same_page requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=1.51 (1.13-1.53) joined_in_flight=7
unit=262144 upstream=instant row=waiters_pages_of_one_256kib requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=1.09 (0.95-1.22) joined_in_flight=7
unit=262144 upstream=instant row=waiters_pages_1mib_apart requests=8 upstream_bytes=2097152 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=4.87 (4.66-5.32) joined_in_flight=0
unit=262144 upstream=delayed row=dense_48mib requests=192 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=1243.67 (1239.63-1252.64) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=25.74 (25.72-38.01) p95_ms=27.67 (26.54-27.72)
unit=262144 upstream=delayed row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=9.05 (8.84-9.14) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.17 (0.17-0.18) p95_ms=0.19 (0.18-0.19)
unit=262144 upstream=delayed row=scattered_256_pages requests=136 upstream_bytes=35651584 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=873.17 (871.96-873.97) distinct_bytes=1015808 upstream_over_distinct=35.10 first_ms=6.42 (6.42-6.43) p95_ms=6.40 (6.40-6.40)
unit=262144 upstream=delayed row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.72 (0.68-0.74) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=delayed row=seams_between_blobs requests=10 upstream_bytes=2621440 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=63.95 (63.88-70.29) distinct_bytes=40960 upstream_over_distinct=64.00 first_ms=6.39 (6.39-6.44) p95_ms=6.44 (6.42-12.76)
unit=262144 upstream=delayed row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.01) p95_ms=0.00 (0.00-0.01)
unit=262144 upstream=delayed row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=262144 upstream=delayed row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=364.54 (360.64-368.01) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=5.64 (5.63-5.68) p95_ms=5.68 (5.66-6.42)
unit=262144 upstream=delayed row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.35 (1.30-1.65) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=262144 upstream=delayed row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=274432 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=11.60 (11.57-11.63) distinct_bytes=20480 upstream_over_distinct=13.40 first_ms=6.42 (6.39-6.43) p95_ms=6.42 (6.39-6.43)
unit=262144 upstream=delayed row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=262144 upstream=delayed row=waiters_same_page requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=7.51 (7.33-7.70) joined_in_flight=7
unit=262144 upstream=delayed row=waiters_pages_of_one_256kib requests=1 upstream_bytes=262144 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=7.49 (7.03-8.00) joined_in_flight=7
unit=262144 upstream=delayed row=waiters_pages_1mib_apart requests=8 upstream_bytes=2097152 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=16.69 (14.69-21.48) joined_in_flight=0
unit=262144 peak_rss_of_the_process=130264 kB
unit=4194304 upstream=instant row=dense_48mib requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=40.21 (39.18-49.40) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=2.76 (2.72-6.84) p95_ms=2.82 (2.80-4.54)
unit=4194304 upstream=instant row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=7.97 (7.67-8.01) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.15 (0.15-0.16) p95_ms=0.17 (0.16-0.17)
unit=4194304 upstream=instant row=scattered_256_pages requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=32.10 (31.50-36.11) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=2.62 (2.62-2.62) p95_ms=0.03 (0.00-0.03)
unit=4194304 upstream=instant row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.61 (0.61-0.64) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=4194304 upstream=instant row=seams_between_blobs requests=10 upstream_bytes=41943040 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=25.62 (25.56-25.63) distinct_bytes=40960 upstream_over_distinct=1024.00 first_ms=2.55 (2.55-2.55) p95_ms=2.61 (2.58-2.65)
unit=4194304 upstream=instant row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.01) p95_ms=0.00 (0.00-0.01)
unit=4194304 upstream=instant row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=4194304 upstream=instant row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=9.80 (9.58-10.07) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=0.16 (0.16-0.17) p95_ms=0.18 (0.17-0.18)
unit=4194304 upstream=instant row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.33 (1.30-1.76) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=4194304 upstream=instant row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=3.44 (3.29-3.51) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=2.72 (2.59-2.74) p95_ms=2.72 (2.59-2.74)
unit=4194304 upstream=instant row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.01) p95_ms=0.00 (0.00-0.01)
unit=4194304 upstream=instant row=waiters_same_page requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=3.94 (3.58-6.11) joined_in_flight=7
unit=4194304 upstream=instant row=waiters_pages_of_one_256kib requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=4.70 (3.36-5.00) joined_in_flight=7
unit=4194304 upstream=instant row=waiters_pages_1mib_apart requests=2 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=4.98 (4.72-6.50) joined_in_flight=6
unit=4194304 upstream=delayed row=dense_48mib requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=305.28 (303.79-309.72) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=24.71 (24.71-26.06) p95_ms=24.87 (24.84-24.92)
unit=4194304 upstream=delayed row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=7.90 (7.88-7.90) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.14 (0.14-0.15) p95_ms=0.17 (0.17-0.17)
unit=4194304 upstream=delayed row=scattered_256_pages requests=12 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=298.44 (295.79-303.83) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=24.69 (24.62-26.64) p95_ms=0.01 (0.01-0.03)
unit=4194304 upstream=delayed row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.65 (0.62-0.66) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=4194304 upstream=delayed row=seams_between_blobs requests=10 upstream_bytes=41943040 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=248.18 (245.92-248.32) distinct_bytes=40960 upstream_over_distinct=1024.00 first_ms=24.58 (24.55-24.58) p95_ms=26.50 (24.64-26.60)
unit=4194304 upstream=delayed row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.04) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.01 (0.01-0.01) p95_ms=0.01 (0.01-0.01)
unit=4194304 upstream=delayed row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=4194304 upstream=delayed row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=362.90 (360.43-364.33) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=5.65 (5.65-5.65) p95_ms=5.65 (5.65-5.66)
unit=4194304 upstream=delayed row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.33 (1.33-1.70) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=4194304 upstream=delayed row=inside_and_tail_of_short_last_unit requests=2 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=34.88 (34.56-35.67) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=24.69 (24.55-24.80) p95_ms=24.69 (24.55-24.80)
unit=4194304 upstream=delayed row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.01 (0.00-0.01) p95_ms=0.01 (0.00-0.01)
unit=4194304 upstream=delayed row=waiters_same_page requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=25.82 (25.79-26.12) joined_in_flight=7
unit=4194304 upstream=delayed row=waiters_pages_of_one_256kib requests=1 upstream_bytes=4194304 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=27.77 (25.53-29.93) joined_in_flight=7
unit=4194304 upstream=delayed row=waiters_pages_1mib_apart requests=2 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=27.08 (27.04-30.98) joined_in_flight=6
unit=4194304 peak_rss_of_the_process=162744 kB
unit=8388608 upstream=instant row=dense_48mib requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=39.45 (39.29-47.71) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=5.40 (5.20-8.80) p95_ms=5.41 (5.41-7.41)
unit=8388608 upstream=instant row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=7.81 (7.78-7.89) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.15 (0.15-0.15) p95_ms=0.16 (0.16-0.17)
unit=8388608 upstream=instant row=scattered_256_pages requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=31.77 (30.73-44.84) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=5.23 (5.12-5.51) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.63 (0.62-0.64) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=seams_between_blobs requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=30.01 (29.57-30.37) distinct_bytes=40960 upstream_over_distinct=1228.80 first_ms=4.90 (4.90-5.01) p95_ms=5.10 (5.00-5.24)
unit=8388608 upstream=instant row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.03 (0.03-0.03) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=8388608 upstream=instant row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=9.78 (9.55-10.16) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=0.18 (0.15-0.20) p95_ms=0.17 (0.17-0.19)
unit=8388608 upstream=instant row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.34 (1.33-1.69) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.02 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=8388608 upstream=instant row=inside_and_tail_of_short_last_unit requests=1 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=3.28 (3.17-3.29) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=3.28 (3.16-3.29) p95_ms=3.28 (3.16-3.29)
unit=8388608 upstream=instant row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.00-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=instant row=waiters_same_page requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=8.70 (8.34-9.78) joined_in_flight=7
unit=8388608 upstream=instant row=waiters_pages_of_one_256kib requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=6.98 (5.52-8.97) joined_in_flight=7
unit=8388608 upstream=instant row=waiters_pages_1mib_apart requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=9.61 (5.43-9.80) joined_in_flight=7
unit=8388608 upstream=delayed row=dense_48mib requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=274.20 (272.33-284.49) distinct_bytes=50331648 upstream_over_distinct=1.00 first_ms=43.89 (43.89-53.53) p95_ms=44.20 (44.19-44.52)
unit=8388608 upstream=delayed row=dense_48mib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=50331648 counts_same_in_every_repeat=true total_ms=8.08 (8.01-8.13) distinct_bytes=50331648 upstream_over_distinct=0.00 first_ms=0.15 (0.14-0.17) p95_ms=0.17 (0.17-0.17)
unit=8388608 upstream=delayed row=scattered_256_pages requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=263.99 (263.95-266.20) distinct_bytes=1015808 upstream_over_distinct=49.55 first_ms=43.93 (43.89-46.08) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=delayed row=scattered_256_pages_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=1048576 counts_same_in_every_repeat=true total_ms=0.65 (0.64-0.67) distinct_bytes=1015808 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=delayed row=seams_between_blobs requests=6 upstream_bytes=50331648 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=263.88 (262.88-265.32) distinct_bytes=40960 upstream_over_distinct=1228.80 first_ms=43.78 (43.69-43.89) p95_ms=44.92 (43.89-46.36)
unit=8388608 upstream=delayed row=seams_between_blobs_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=40960 counts_same_in_every_repeat=true total_ms=0.04 (0.03-0.06) distinct_bytes=40960 upstream_over_distinct=0.00 first_ms=0.01 (0.01-0.01) p95_ms=0.01 (0.01-0.03)
unit=8388608 upstream=delayed row=short_blobs_64x100kib_charge stored_bytes=6553600 cache_accounted_bytes=6553600 job_charged_bytes=17301504
unit=8388608 upstream=delayed row=short_blobs_64x100kib requests=64 upstream_bytes=6553600 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=362.45 (360.32-363.32) distinct_bytes=6553600 upstream_over_distinct=1.00 first_ms=5.65 (5.64-5.66) p95_ms=5.67 (5.64-5.76)
unit=8388608 upstream=delayed row=short_blobs_64x100kib_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=6553600 counts_same_in_every_repeat=true total_ms=1.33 (1.21-1.88) distinct_bytes=6553600 upstream_over_distinct=0.00 first_ms=0.03 (0.02-0.03) p95_ms=0.02 (0.02-0.03)
unit=8388608 upstream=delayed row=inside_and_tail_of_short_last_unit requests=1 upstream_bytes=5255168 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=29.59 (29.52-29.59) distinct_bytes=20480 upstream_over_distinct=256.60 first_ms=29.58 (29.51-29.58) p95_ms=29.58 (29.51-29.58)
unit=8388608 upstream=delayed row=inside_and_tail_of_short_last_unit_again requests=0 upstream_bytes=0 asked_again_bytes=0 returned_bytes=20480 counts_same_in_every_repeat=true total_ms=0.01 (0.01-0.01) distinct_bytes=20480 upstream_over_distinct=0.00 first_ms=0.00 (0.00-0.00) p95_ms=0.00 (0.00-0.00)
unit=8388608 upstream=delayed row=waiters_same_page requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=48.61 (48.37-51.64) joined_in_flight=7
unit=8388608 upstream=delayed row=waiters_pages_of_one_256kib requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=45.16 (44.98-48.46) joined_in_flight=7
unit=8388608 upstream=delayed row=waiters_pages_1mib_apart requests=1 upstream_bytes=8388608 asked_again_bytes=0 returned_bytes=32768 counts_same_in_every_repeat=true total_ms=45.87 (45.57-48.46) joined_in_flight=7
unit=8388608 peak_rss_of_the_process=215748 kB
```

## Disk-Tree Data Blobs Carry Their Leaf Manifests: the `lazy_disk` Cold Pager Counters Before and After (#2426)

`write_disk_tree` now asks the store, after each data blob it puts, to keep the blob's leaf manifest beside it (`put_leaf_manifest_sidecar`). The request is a hook of the store: `LocalDirStore`, `MemoryStore` and `S3Store` store the manifest, and the trait's default does nothing. Where a sidecar lookup returns nothing for a raw blob, as it does through `PlainBlobStore`, a cold pager in its default verifying mode still fetches the blob whole. The tree and its root are the same either way. Before, the disk writer never asked for a sidecar, and the local fixtures that read a tree through the pager, this benchmark among them, attached their own. That whole GET, on first touch, is how the pager derives and verifies the manifest of a raw blob such as these, before it fills the unit that was asked for. The tree measured here is `main` at `0e0728a07` plus this change and does not have #2503, which changes what follows that GET and not the GET.

The benchmark changed with the writer: it no longer attaches anything, so the pager reads the image as the writer left it; one image per disk is written once and read by the `store` arm and both `pager` arms; the pager runs at its default fetch unit (8 MiB, labelled `pager/8192KiB`) and at 64 KiB (`pager/64KiB`, cold rows only); and on the cold pager rows a counting wrapper between the pager and its `LocalDirStore` reports the calls the pager made to the store and the payload bytes they returned, as `cold_reads` lines. `first_page` is the count when the first 4 KiB page has been read, `all_data` when all of the disk's data has. A HEAD returns metadata and no payload; a sidecar lookup that finds nothing counts as one call and no bytes.

This record is about those counters. The millisecond rows are in the raw output, from one invocation per side, and nothing is concluded from them.

### Command

```sh
cargo bench -q -p rvisor-worker-pager --bench lazy_disk
```

Run twice, back to back, in one build directory on one host: "after" on the tree of the commit below, then "before" on the same tree with `crates/rvisor-worker-pager/src/job_disk.rs` replaced by that of `0e0728a07` (`main`), the benchmark itself unchanged. Both exited 0.

### Environment

- **Commit:** `8632ac3a3` (`storage/disk-tree-sidecars`)
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (192 vCPUs), 371 GiB RAM, shared cloud VM
- **OS / Kernel:** Ubuntu 24.04 (`Linux 7.0.0-1017-aws x86_64`)
- **Store:** a `LocalDirStore` in the temporary directory, on ext4 (a network block volume). No remote object-store client. The counters are the pager's calls to this store and say nothing of cost. Another store can answer the same calls differently: `S3Store`'s sidecar lookup, on a miss, itself fetches the whole object and returns the manifest it derives, so against it the "before" rows would not have this shape. That was not run.
- **Host load:** 1-minute load average 11.41 at the start and 18.11 at the end of "after", 18.58 and 15.08 for "before"; the host is shared.

### Summary (The Pager's Calls to Its `LocalDirStore`, Cold Worker)

Each cell is the same in all three fresh-worker repeats of its invocation. Bytes are payload bytes returned. "copied" materialises the whole image before its first page, so its `first_page` and `all_data` counts are equal, and equal to the lazy side's `all_data`; one row is shown.

| disk (logical/data) | fetch unit | read | writer | sidecar calls | sidecar bytes | HEAD | GET | GET bytes | range reads | range bytes | calls | bytes |
|---|---:|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 128MiB/32MiB | 8,192 KiB | lazy, first 4 KiB page | before | 1 | 0 | 1 | 1 | 8,388,608 | 2 | 8,396,800 | 5 | 16,785,408 |
| 128MiB/32MiB | 8,192 KiB | lazy, first 4 KiB page | after | 1 | 4,120 | 1 | 0 | 0 | 1 | 8,388,608 | 3 | 8,392,728 |
| 128MiB/32MiB | 8,192 KiB | lazy, all data | before | 4 | 0 | 4 | 4 | 33,554,432 | 8 | 33,587,200 | 20 | 67,141,632 |
| 128MiB/32MiB | 8,192 KiB | lazy, all data | after | 4 | 16,480 | 4 | 0 | 0 | 4 | 33,554,432 | 12 | 33,570,912 |
| 128MiB/32MiB | 8,192 KiB | copied, first 4 KiB page | before | 4 | 0 | 4 | 4 | 33,554,432 | 8 | 33,587,200 | 20 | 67,141,632 |
| 128MiB/32MiB | 8,192 KiB | copied, first 4 KiB page | after | 4 | 16,480 | 4 | 0 | 0 | 4 | 33,554,432 | 12 | 33,570,912 |
| 128MiB/32MiB | 64 KiB | lazy, first 4 KiB page | before | 1 | 0 | 1 | 1 | 8,388,608 | 2 | 73,728 | 5 | 8,462,336 |
| 128MiB/32MiB | 64 KiB | lazy, first 4 KiB page | after | 1 | 4,120 | 1 | 0 | 0 | 1 | 65,536 | 3 | 69,656 |
| 128MiB/32MiB | 64 KiB | lazy, all data | before | 4 | 0 | 4 | 4 | 33,554,432 | 516 | 33,587,200 | 528 | 67,141,632 |
| 128MiB/32MiB | 64 KiB | lazy, all data | after | 4 | 16,480 | 4 | 0 | 0 | 512 | 33,554,432 | 520 | 33,570,912 |
| 128MiB/32MiB | 64 KiB | copied, first 4 KiB page | before | 4 | 0 | 4 | 4 | 33,554,432 | 516 | 33,587,200 | 528 | 67,141,632 |
| 128MiB/32MiB | 64 KiB | copied, first 4 KiB page | after | 4 | 16,480 | 4 | 0 | 0 | 512 | 33,554,432 | 520 | 33,570,912 |
| 2GiB/300MiB | 8,192 KiB | lazy, first 4 KiB page | before | 1 | 0 | 1 | 1 | 8,388,608 | 2 | 8,396,800 | 5 | 16,785,408 |
| 2GiB/300MiB | 8,192 KiB | lazy, first 4 KiB page | after | 1 | 4,120 | 1 | 0 | 0 | 1 | 8,388,608 | 3 | 8,392,728 |
| 2GiB/300MiB | 8,192 KiB | lazy, all data | before | 38 | 0 | 38 | 38 | 314,572,800 | 76 | 314,884,096 | 190 | 629,456,896 |
| 2GiB/300MiB | 8,192 KiB | lazy, all data | after | 38 | 154,512 | 38 | 0 | 0 | 38 | 314,572,800 | 114 | 314,727,312 |
| 2GiB/300MiB | 8,192 KiB | copied, first 4 KiB page | before | 38 | 0 | 38 | 38 | 314,572,800 | 76 | 314,884,096 | 190 | 629,456,896 |
| 2GiB/300MiB | 8,192 KiB | copied, first 4 KiB page | after | 38 | 154,512 | 38 | 0 | 0 | 38 | 314,572,800 | 114 | 314,727,312 |
| 2GiB/300MiB | 64 KiB | lazy, first 4 KiB page | before | 1 | 0 | 1 | 1 | 8,388,608 | 2 | 73,728 | 5 | 8,462,336 |
| 2GiB/300MiB | 64 KiB | lazy, first 4 KiB page | after | 1 | 4,120 | 1 | 0 | 0 | 1 | 65,536 | 3 | 69,656 |
| 2GiB/300MiB | 64 KiB | lazy, all data | before | 38 | 0 | 38 | 38 | 314,572,800 | 4,838 | 314,884,096 | 4,952 | 629,456,896 |
| 2GiB/300MiB | 64 KiB | lazy, all data | after | 38 | 154,512 | 38 | 0 | 0 | 4,800 | 314,572,800 | 4,876 | 314,727,312 |
| 2GiB/300MiB | 64 KiB | copied, first 4 KiB page | before | 38 | 0 | 38 | 38 | 314,572,800 | 4,838 | 314,884,096 | 4,952 | 629,456,896 |
| 2GiB/300MiB | 64 KiB | copied, first 4 KiB page | after | 38 | 154,512 | 38 | 0 | 0 | 4,800 | 314,572,800 | 4,876 | 314,727,312 |

### Reading

- **At a 64 KiB unit the first page of a lazy disk no longer costs a whole blob.** On both disks: before, one whole GET of 8,388,608 bytes and two range reads of 73,728 bytes together (an 8,192-byte prefix read and the 65,536-byte unit), 8,462,336 bytes in all; after, a 4,120-byte sidecar and the one 65,536-byte unit, 69,656 bytes. The prefix read goes with the GET: with a sidecar whose raw length equals the stored length, as here, the blob is not probed.
- **At the default 8 MiB unit the blob is fetched once instead of twice.** The first page costs 16,785,408 bytes before (8,388,608 by GET, 8,396,800 by range) and 8,392,728 after. The unit is the blob here, so the first page still costs one blob.
- **Reading all of the data fetches it once.** For the 2 GiB disk's 38 blobs: before, 314,572,800 bytes by GET and 314,884,096 by range at either unit; after, 314,572,800 bytes by range and 154,512 of sidecars. Calls at the 64 KiB unit go from 4,952 to 4,876 and at the 8 MiB unit from 190 to 114.
- **Unchanged:** one HEAD and one sidecar lookup per blob, before and after.
- **What this decides:** the disk writer asks for the sidecars, so on a store that keeps them a disk tree needs nothing attached afterwards to be read by the unit. This is alternative 2 of #2426 for disk trees.
- **Not covered:** the blobs a capture adds (`JobDisk::capture` and `LazyJobDisk::capture` write through the delta writer, which does not ask for a sidecar; whether such a blob has one depends on the store); index nodes (the benchmark hands the disk a decoded tree, so none is read through the pager); a store other than `LocalDirStore` (`S3Store` was not run); what the 64 KiB unit costs in time against a remote store (in this `LocalDirStore` run, with sidecars, all 300 MiB took 4,800 range reads and 4,876 calls at 64 KiB and 38 and 114 at 8 MiB).

### Raw Output ("after")

```text
load average at start: 11.41 15.38 14.63 18/9078 3081823
temp dir: /tmp
ms as median [min..max]; cold over 3 fresh workers per side, warm over 8 rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians
disk          | base  |      | operation                                    |                      copied ms |                        lazy ms |    ratio |
record,disk,write_disk_tree_ms
record,disk,fetch_unit_bytes,repeat,disk_mode,milestone,sidecar_reads,sidecar_bytes,heads,gets,get_bytes,ranges,range_bytes
write_disk_tree,128MiB/32MiB,27.778
128MiB/32MiB  | store | cold | start a job and read one page                |        29.927 [28.510..33.291] |           0.039 [0.021..0.069] |    0.001 | 
128MiB/32MiB  | store | cold | start a job and read all its data            |        33.106 [31.224..36.092] |           2.642 [2.597..2.733] |    0.080 | 
128MiB/32MiB  | store | warm | start a job                                  |         11.277 [8.936..11.385] |           0.047 [0.042..0.059] |    0.004 | 
128MiB/32MiB  | store | warm | read one page                                |           0.004 [0.002..0.005] |           0.016 [0.007..0.017] |    4.213 | 
128MiB/32MiB  | store | warm | read all its data, 64 KiB at a time          |           3.277 [2.413..3.391] |           3.648 [2.614..3.805] |    1.113 | 
128MiB/32MiB  | store | warm | read all its data again                      |           3.280 [2.338..3.377] |           3.632 [2.467..3.781] |    1.107 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB reads of data              |           4.754 [4.418..4.909] |           5.131 [4.774..5.544] |    1.079 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB writes                     |        15.478 [15.068..16.676] |        18.008 [17.647..20.494] |    1.163 | 
128MiB/32MiB  | store | warm | the same 8192 writes again                   |           8.121 [7.476..8.426] |           7.488 [7.072..7.882] |    0.922 | 
128MiB/32MiB  | store | warm | 512 bytes into each of 6364 unwritten pages  |           3.877 [3.720..4.225] |        18.200 [17.598..20.600] |    4.694 | 
128MiB/32MiB  | store | warm | flush                                        |     110.409 [100.117..149.529] |     108.440 [102.955..116.004] |    0.982 | 
128MiB/32MiB  | store | warm | capture                                      |        47.936 [46.604..51.172] |        50.580 [48.558..51.992] |    1.055 | 
128MiB/32MiB  | store | warm | write a quarter of the disk, 64 MiB at most  |        14.361 [12.814..16.847] |        14.862 [13.785..17.193] |    1.035 | 
128MiB/32MiB  | store | warm | capture again                                |        66.156 [60.625..77.748] |        69.134 [63.762..74.157] |    1.045 | 
128MiB/32MiB  | store | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | lazy first_page, unit 8388608 B, repeat 1 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (8388608 B)
cold_reads,128MiB/32MiB,8388608,1,lazy,first_page,1,4120,1,0,0,1,8388608
128MiB/32MiB  | pager | cold | lazy all_data, unit 8388608 B, repeat 1 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,1,lazy,all_data,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | copied first_page, unit 8388608 B, repeat 1 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,1,copied,first_page,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | copied all_data, unit 8388608 B, repeat 1 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,1,copied,all_data,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | copied first_page, unit 8388608 B, repeat 2 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,2,copied,first_page,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | copied all_data, unit 8388608 B, repeat 2 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,2,copied,all_data,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | lazy first_page, unit 8388608 B, repeat 2 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (8388608 B)
cold_reads,128MiB/32MiB,8388608,2,lazy,first_page,1,4120,1,0,0,1,8388608
128MiB/32MiB  | pager | cold | lazy all_data, unit 8388608 B, repeat 2 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,2,lazy,all_data,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | lazy first_page, unit 8388608 B, repeat 3 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (8388608 B)
cold_reads,128MiB/32MiB,8388608,3,lazy,first_page,1,4120,1,0,0,1,8388608
128MiB/32MiB  | pager | cold | lazy all_data, unit 8388608 B, repeat 3 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,3,lazy,all_data,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | copied first_page, unit 8388608 B, repeat 3 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,3,copied,first_page,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager | cold | copied all_data, unit 8388608 B, repeat 3 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 4 (33554432 B)
cold_reads,128MiB/32MiB,8388608,3,copied,all_data,4,16480,4,0,0,4,33554432
128MiB/32MiB  | pager/8192KiB | cold | start a job and read one page                |        62.368 [52.764..66.396] |           7.711 [6.081..8.645] |    0.124 | 
128MiB/32MiB  | pager/8192KiB | cold | start a job and read all its data            |        66.067 [55.397..69.760] |        29.021 [27.734..33.767] |    0.439 | 
128MiB/32MiB  | pager/8192KiB | warm | start a job                                  |         11.160 [9.282..12.604] |           0.043 [0.041..0.145] |    0.004 | 
128MiB/32MiB  | pager/8192KiB | warm | read one page                                |           0.004 [0.003..0.006] |           0.135 [0.088..0.252] |   34.817 | 
128MiB/32MiB  | pager/8192KiB | warm | read all its data, 64 KiB at a time          |           3.368 [2.133..3.908] |           4.268 [2.620..5.235] |    1.267 | 
128MiB/32MiB  | pager/8192KiB | warm | read all its data again                      |           3.310 [1.987..3.912] |           4.084 [2.418..4.513] |    1.234 | 
128MiB/32MiB  | pager/8192KiB | warm | 8192 random 4 KiB reads of data              |           4.913 [4.647..5.135] |           5.439 [5.257..6.673] |    1.107 | 
128MiB/32MiB  | pager/8192KiB | warm | 8192 random 4 KiB writes                     |        17.503 [15.797..25.187] |        21.579 [18.416..24.888] |    1.233 | 
128MiB/32MiB  | pager/8192KiB | warm | the same 8192 writes again                   |           8.640 [7.936..9.609] |          8.304 [7.814..14.773] |    0.961 | 
128MiB/32MiB  | pager/8192KiB | warm | 512 bytes into each of 6364 unwritten pages  |           4.443 [4.079..8.571] |        19.297 [17.885..30.583] |    4.343 | 
128MiB/32MiB  | pager/8192KiB | warm | flush                                        |     106.573 [104.310..126.166] |     109.811 [105.332..117.798] |    1.030 | 
128MiB/32MiB  | pager/8192KiB | warm | capture                                      |        51.202 [47.823..54.602] |        53.040 [48.799..57.831] |    1.036 | 
128MiB/32MiB  | pager/8192KiB | warm | write a quarter of the disk, 64 MiB at most  |        14.510 [13.046..15.941] |        14.987 [13.707..20.232] |    1.033 | 
128MiB/32MiB  | pager/8192KiB | warm | capture again                                |        69.033 [62.975..70.496] |        67.516 [63.268..74.680] |    0.978 | 
128MiB/32MiB  | pager/8192KiB | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | lazy first_page, unit 65536 B, repeat 1 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (65536 B)
cold_reads,128MiB/32MiB,65536,1,lazy,first_page,1,4120,1,0,0,1,65536
128MiB/32MiB  | pager | cold | lazy all_data, unit 65536 B, repeat 1 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,1,lazy,all_data,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | copied first_page, unit 65536 B, repeat 1 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,1,copied,first_page,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | copied all_data, unit 65536 B, repeat 1 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,1,copied,all_data,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | copied first_page, unit 65536 B, repeat 2 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,2,copied,first_page,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | copied all_data, unit 65536 B, repeat 2 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,2,copied,all_data,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | lazy first_page, unit 65536 B, repeat 2 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (65536 B)
cold_reads,128MiB/32MiB,65536,2,lazy,first_page,1,4120,1,0,0,1,65536
128MiB/32MiB  | pager | cold | lazy all_data, unit 65536 B, repeat 2 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,2,lazy,all_data,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | lazy first_page, unit 65536 B, repeat 3 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (65536 B)
cold_reads,128MiB/32MiB,65536,3,lazy,first_page,1,4120,1,0,0,1,65536
128MiB/32MiB  | pager | cold | lazy all_data, unit 65536 B, repeat 3 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,3,lazy,all_data,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | copied first_page, unit 65536 B, repeat 3 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,3,copied,first_page,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager | cold | copied all_data, unit 65536 B, repeat 3 | sidecar 4 (16480 B), HEAD 4, GET 0 (0 B), range 512 (33554432 B)
cold_reads,128MiB/32MiB,65536,3,copied,all_data,4,16480,4,0,0,512,33554432
128MiB/32MiB  | pager/64KiB | cold | start a job and read one page                |     330.724 [319.358..345.722] |           0.389 [0.316..1.030] |    0.001 | 
128MiB/32MiB  | pager/64KiB | cold | start a job and read all its data            |     333.936 [322.475..349.197] |     312.417 [278.088..327.005] |    0.936 | 
write_disk_tree,2GiB/300MiB,228.821
2GiB/300MiB   | store | cold | start a job and read one page                |     262.332 [260.688..284.553] |           0.112 [0.089..0.125] |    0.000 | 
2GiB/300MiB   | store | cold | start a job and read all its data            |     293.439 [291.790..315.638] |        34.226 [32.142..34.520] |    0.117 | 
2GiB/300MiB   | store | warm | start a job                                  |     129.134 [100.827..140.609] |           0.149 [0.135..0.386] |    0.001 | 
2GiB/300MiB   | store | warm | read one page                                |           0.005 [0.004..0.887] |           0.023 [0.013..0.026] |    4.484 | 
2GiB/300MiB   | store | warm | read all its data, 64 KiB at a time          |        31.756 [30.822..34.658] |        34.676 [33.978..37.670] |    1.092 | 
2GiB/300MiB   | store | warm | read all its data again                      |        31.188 [30.318..33.780] |        33.814 [33.207..36.654] |    1.084 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB reads of data              |           9.043 [8.377..9.298] |           7.347 [7.115..8.247] |    0.812 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB writes                     |        21.814 [21.556..34.273] |        26.020 [22.104..35.013] |    1.193 | 
2GiB/300MiB   | store | warm | the same 8192 writes again                   |        11.854 [10.786..19.429] |         11.018 [9.109..14.519] |    0.930 | 
2GiB/300MiB   | store | warm | 512 bytes into each of 8192 unwritten pages  |        13.096 [12.155..17.962] |        28.827 [27.353..51.940] |    2.201 | 
2GiB/300MiB   | store | warm | flush                                        |     282.057 [238.616..517.100] |     451.534 [423.777..598.007] |    1.601 | 
2GiB/300MiB   | store | warm | capture                                      |     168.530 [155.660..254.555] |     178.378 [153.728..267.180] |    1.058 | 
2GiB/300MiB   | store | warm | write a quarter of the disk, 64 MiB at most  |        24.829 [20.136..39.191] |        33.802 [25.867..45.287] |    1.361 | 
2GiB/300MiB   | store | warm | capture again                                |     235.019 [216.727..392.149] |     214.294 [205.236..428.560] |    0.912 | 
2GiB/300MiB   | store | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | lazy first_page, unit 8388608 B, repeat 1 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (8388608 B)
cold_reads,2GiB/300MiB,8388608,1,lazy,first_page,1,4120,1,0,0,1,8388608
2GiB/300MiB   | pager | cold | lazy all_data, unit 8388608 B, repeat 1 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,1,lazy,all_data,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | copied first_page, unit 8388608 B, repeat 1 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,1,copied,first_page,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | copied all_data, unit 8388608 B, repeat 1 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,1,copied,all_data,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | copied first_page, unit 8388608 B, repeat 2 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,2,copied,first_page,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | copied all_data, unit 8388608 B, repeat 2 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,2,copied,all_data,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | lazy first_page, unit 8388608 B, repeat 2 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (8388608 B)
cold_reads,2GiB/300MiB,8388608,2,lazy,first_page,1,4120,1,0,0,1,8388608
2GiB/300MiB   | pager | cold | lazy all_data, unit 8388608 B, repeat 2 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,2,lazy,all_data,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | lazy first_page, unit 8388608 B, repeat 3 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (8388608 B)
cold_reads,2GiB/300MiB,8388608,3,lazy,first_page,1,4120,1,0,0,1,8388608
2GiB/300MiB   | pager | cold | lazy all_data, unit 8388608 B, repeat 3 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,3,lazy,all_data,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | copied first_page, unit 8388608 B, repeat 3 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,3,copied,first_page,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager | cold | copied all_data, unit 8388608 B, repeat 3 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 38 (314572800 B)
cold_reads,2GiB/300MiB,8388608,3,copied,all_data,38,154512,38,0,0,38,314572800
2GiB/300MiB   | pager/8192KiB | cold | start a job and read one page                |     478.798 [465.526..486.223] |           8.292 [8.228..8.658] |    0.017 | 
2GiB/300MiB   | pager/8192KiB | cold | start a job and read all its data            |     510.106 [496.403..517.603] |     287.828 [259.887..309.026] |    0.564 | 
2GiB/300MiB   | pager/8192KiB | warm | start a job                                  |      110.309 [96.637..113.569] |           0.130 [0.108..0.271] |    0.001 | 
2GiB/300MiB   | pager/8192KiB | warm | read one page                                |           0.004 [0.004..0.008] |           0.146 [0.093..0.454] |   33.808 | 
2GiB/300MiB   | pager/8192KiB | warm | read all its data, 64 KiB at a time          |        31.100 [30.425..32.430] |        35.938 [35.263..37.197] |    1.156 | 
2GiB/300MiB   | pager/8192KiB | warm | read all its data again                      |        31.155 [30.537..31.538] |        33.849 [33.370..35.017] |    1.086 | 
2GiB/300MiB   | pager/8192KiB | warm | 8192 random 4 KiB reads of data              |           8.944 [8.495..9.346] |           7.393 [7.218..7.648] |    0.827 | 
2GiB/300MiB   | pager/8192KiB | warm | 8192 random 4 KiB writes                     |        23.017 [21.295..29.709] |        22.673 [22.133..24.402] |    0.985 | 
2GiB/300MiB   | pager/8192KiB | warm | the same 8192 writes again                   |        10.864 [10.535..19.012] |          9.727 [9.414..12.482] |    0.895 | 
2GiB/300MiB   | pager/8192KiB | warm | 512 bytes into each of 8192 unwritten pages  |        11.877 [11.587..13.153] |        28.243 [27.749..28.605] |    2.378 | 
2GiB/300MiB   | pager/8192KiB | warm | flush                                        |     258.494 [229.392..273.495] |     427.433 [404.793..445.346] |    1.654 | 
2GiB/300MiB   | pager/8192KiB | warm | capture                                      |     156.585 [145.668..170.291] |     157.098 [146.597..179.053] |    1.003 | 
2GiB/300MiB   | pager/8192KiB | warm | write a quarter of the disk, 64 MiB at most  |        21.286 [19.429..27.284] |        28.850 [26.008..38.183] |    1.355 | 
2GiB/300MiB   | pager/8192KiB | warm | capture again                                |     206.798 [195.442..218.637] |     212.589 [197.207..238.055] |    1.028 | 
2GiB/300MiB   | pager/8192KiB | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.9 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | lazy first_page, unit 65536 B, repeat 1 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (65536 B)
cold_reads,2GiB/300MiB,65536,1,lazy,first_page,1,4120,1,0,0,1,65536
2GiB/300MiB   | pager | cold | lazy all_data, unit 65536 B, repeat 1 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,1,lazy,all_data,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | copied first_page, unit 65536 B, repeat 1 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,1,copied,first_page,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | copied all_data, unit 65536 B, repeat 1 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,1,copied,all_data,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | copied first_page, unit 65536 B, repeat 2 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,2,copied,first_page,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | copied all_data, unit 65536 B, repeat 2 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,2,copied,all_data,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | lazy first_page, unit 65536 B, repeat 2 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (65536 B)
cold_reads,2GiB/300MiB,65536,2,lazy,first_page,1,4120,1,0,0,1,65536
2GiB/300MiB   | pager | cold | lazy all_data, unit 65536 B, repeat 2 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,2,lazy,all_data,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | lazy first_page, unit 65536 B, repeat 3 | sidecar 1 (4120 B), HEAD 1, GET 0 (0 B), range 1 (65536 B)
cold_reads,2GiB/300MiB,65536,3,lazy,first_page,1,4120,1,0,0,1,65536
2GiB/300MiB   | pager | cold | lazy all_data, unit 65536 B, repeat 3 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,3,lazy,all_data,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | copied first_page, unit 65536 B, repeat 3 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,3,copied,first_page,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager | cold | copied all_data, unit 65536 B, repeat 3 | sidecar 38 (154512 B), HEAD 38, GET 0 (0 B), range 4800 (314572800 B)
cold_reads,2GiB/300MiB,65536,3,copied,all_data,38,154512,38,0,0,4800,314572800
2GiB/300MiB   | pager/64KiB | cold | start a job and read one page                |  3053.856 [2927.137..3134.167] |           0.446 [0.423..0.484] |    0.000 | 
2GiB/300MiB   | pager/64KiB | cold | start a job and read all its data            |  3084.811 [2959.253..3166.083] |  3026.741 [2979.155..3035.986] |    0.981 | 
load average at end: 18.11 16.28 14.98 14/9204 3128092
```

### Raw Output ("before")

```text
load average at start: 18.58 16.41 15.03 31/9154 3131371
temp dir: /tmp
ms as median [min..max]; cold over 3 fresh workers per side, warm over 8 rounds with a fresh pair of disks each, sides in alternating order; ratio is lazy/copied of the medians
disk          | base  |      | operation                                    |                      copied ms |                        lazy ms |    ratio |
record,disk,write_disk_tree_ms
record,disk,fetch_unit_bytes,repeat,disk_mode,milestone,sidecar_reads,sidecar_bytes,heads,gets,get_bytes,ranges,range_bytes
write_disk_tree,128MiB/32MiB,44.064
128MiB/32MiB  | store | cold | start a job and read one page                |        50.276 [34.817..56.667] |           0.054 [0.027..0.061] |    0.001 | 
128MiB/32MiB  | store | cold | start a job and read all its data            |        53.614 [37.728..59.908] |           3.368 [3.274..5.481] |    0.063 | 
128MiB/32MiB  | store | warm | start a job                                  |        11.570 [10.509..20.622] |           0.061 [0.053..1.401] |    0.005 | 
128MiB/32MiB  | store | warm | read one page                                |           0.004 [0.002..0.005] |           0.019 [0.008..0.023] |    4.475 | 
128MiB/32MiB  | store | warm | read all its data, 64 KiB at a time          |           3.347 [2.843..3.560] |           3.639 [2.873..3.790] |    1.087 | 
128MiB/32MiB  | store | warm | read all its data again                      |           3.297 [2.946..3.566] |           3.635 [2.636..3.750] |    1.103 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB reads of data              |           4.735 [4.558..5.959] |           5.184 [4.682..6.747] |    1.095 | 
128MiB/32MiB  | store | warm | 8192 random 4 KiB writes                     |        22.081 [16.286..30.899] |        28.933 [18.617..45.365] |    1.310 | 
128MiB/32MiB  | store | warm | the same 8192 writes again                   |         12.135 [7.960..13.714] |          8.897 [7.396..18.423] |    0.733 | 
128MiB/32MiB  | store | warm | 512 bytes into each of 6364 unwritten pages  |           4.209 [3.881..8.468] |        26.520 [18.081..41.515] |    6.301 | 
128MiB/32MiB  | store | warm | flush                                        |     143.110 [114.602..176.473] |     157.469 [115.445..181.259] |    1.100 | 
128MiB/32MiB  | store | warm | capture                                      |        67.240 [50.645..79.648] |        55.598 [50.991..72.823] |    0.827 | 
128MiB/32MiB  | store | warm | write a quarter of the disk, 64 MiB at most  |        19.387 [14.820..28.407] |        20.786 [15.627..24.690] |    1.072 | 
128MiB/32MiB  | store | warm | capture again                                |        89.078 [63.106..95.046] |        82.975 [63.798..98.908] |    0.931 | 
128MiB/32MiB  | store | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | lazy first_page, unit 8388608 B, repeat 1 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (8396800 B)
cold_reads,128MiB/32MiB,8388608,1,lazy,first_page,1,0,1,1,8388608,2,8396800
128MiB/32MiB  | pager | cold | lazy all_data, unit 8388608 B, repeat 1 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,1,lazy,all_data,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | copied first_page, unit 8388608 B, repeat 1 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,1,copied,first_page,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | copied all_data, unit 8388608 B, repeat 1 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,1,copied,all_data,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | copied first_page, unit 8388608 B, repeat 2 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,2,copied,first_page,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | copied all_data, unit 8388608 B, repeat 2 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,2,copied,all_data,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | lazy first_page, unit 8388608 B, repeat 2 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (8396800 B)
cold_reads,128MiB/32MiB,8388608,2,lazy,first_page,1,0,1,1,8388608,2,8396800
128MiB/32MiB  | pager | cold | lazy all_data, unit 8388608 B, repeat 2 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,2,lazy,all_data,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | lazy first_page, unit 8388608 B, repeat 3 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (8396800 B)
cold_reads,128MiB/32MiB,8388608,3,lazy,first_page,1,0,1,1,8388608,2,8396800
128MiB/32MiB  | pager | cold | lazy all_data, unit 8388608 B, repeat 3 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,3,lazy,all_data,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | copied first_page, unit 8388608 B, repeat 3 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,3,copied,first_page,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager | cold | copied all_data, unit 8388608 B, repeat 3 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 8 (33587200 B)
cold_reads,128MiB/32MiB,8388608,3,copied,all_data,4,0,4,4,33554432,8,33587200
128MiB/32MiB  | pager/8192KiB | cold | start a job and read one page                |        81.468 [74.172..85.926] |         11.955 [9.334..12.643] |    0.147 | 
128MiB/32MiB  | pager/8192KiB | cold | start a job and read all its data            |        85.017 [77.430..89.151] |        45.379 [40.051..64.084] |    0.534 | 
128MiB/32MiB  | pager/8192KiB | warm | start a job                                  |        11.311 [10.197..11.737] |           0.047 [0.042..0.061] |    0.004 | 
128MiB/32MiB  | pager/8192KiB | warm | read one page                                |           0.004 [0.004..0.008] |           0.118 [0.084..0.220] |   26.306 | 
128MiB/32MiB  | pager/8192KiB | warm | read all its data, 64 KiB at a time          |           3.405 [2.907..3.445] |           3.820 [3.111..3.966] |    1.122 | 
128MiB/32MiB  | pager/8192KiB | warm | read all its data again                      |           3.288 [2.844..3.504] |           3.642 [2.615..3.686] |    1.108 | 
128MiB/32MiB  | pager/8192KiB | warm | 8192 random 4 KiB reads of data              |           5.437 [4.698..5.704] |           5.311 [4.917..5.929] |    0.977 | 
128MiB/32MiB  | pager/8192KiB | warm | 8192 random 4 KiB writes                     |        16.979 [15.786..22.917] |        20.227 [18.701..28.781] |    1.191 | 
128MiB/32MiB  | pager/8192KiB | warm | the same 8192 writes again                   |          8.687 [7.911..16.680] |          8.468 [7.614..14.325] |    0.975 | 
128MiB/32MiB  | pager/8192KiB | warm | 512 bytes into each of 6364 unwritten pages  |           4.195 [4.093..7.698] |        22.216 [19.076..27.117] |    5.296 | 
128MiB/32MiB  | pager/8192KiB | warm | flush                                        |     130.060 [110.371..210.003] |     117.714 [108.126..136.489] |    0.905 | 
128MiB/32MiB  | pager/8192KiB | warm | capture                                      |        53.003 [48.257..62.224] |        55.398 [48.967..60.451] |    1.045 | 
128MiB/32MiB  | pager/8192KiB | warm | write a quarter of the disk, 64 MiB at most  |        16.073 [13.498..18.898] |        17.441 [15.819..22.519] |    1.085 | 
128MiB/32MiB  | pager/8192KiB | warm | capture again                                |       72.572 [65.095..104.283] |        71.333 [65.492..74.228] |    0.983 | 
128MiB/32MiB  | pager/8192KiB | warm | a job's file when it starts: copied 32.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 71.7 MiB, lazy 71.7 MiB; last capture stored 55.6 MiB and 55.6 MiB of data; lazy disk LazyDiskStats { base_resolves: 4, base_bytes_read: 126734336, base_bytes_touched: 33554432, upper_bytes_read: 0, bytes_written: 103921664, pages_copied_up: 6364 }
128MiB/32MiB  | pager | cold | lazy first_page, unit 65536 B, repeat 1 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (73728 B)
cold_reads,128MiB/32MiB,65536,1,lazy,first_page,1,0,1,1,8388608,2,73728
128MiB/32MiB  | pager | cold | lazy all_data, unit 65536 B, repeat 1 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,1,lazy,all_data,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | copied first_page, unit 65536 B, repeat 1 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,1,copied,first_page,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | copied all_data, unit 65536 B, repeat 1 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,1,copied,all_data,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | copied first_page, unit 65536 B, repeat 2 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,2,copied,first_page,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | copied all_data, unit 65536 B, repeat 2 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,2,copied,all_data,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | lazy first_page, unit 65536 B, repeat 2 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (73728 B)
cold_reads,128MiB/32MiB,65536,2,lazy,first_page,1,0,1,1,8388608,2,73728
128MiB/32MiB  | pager | cold | lazy all_data, unit 65536 B, repeat 2 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,2,lazy,all_data,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | lazy first_page, unit 65536 B, repeat 3 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (73728 B)
cold_reads,128MiB/32MiB,65536,3,lazy,first_page,1,0,1,1,8388608,2,73728
128MiB/32MiB  | pager | cold | lazy all_data, unit 65536 B, repeat 3 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,3,lazy,all_data,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | copied first_page, unit 65536 B, repeat 3 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,3,copied,first_page,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager | cold | copied all_data, unit 65536 B, repeat 3 | sidecar 4 (0 B), HEAD 4, GET 4 (33554432 B), range 516 (33587200 B)
cold_reads,128MiB/32MiB,65536,3,copied,all_data,4,0,4,4,33554432,516,33587200
128MiB/32MiB  | pager/64KiB | cold | start a job and read one page                |     335.079 [331.218..336.330] |           3.890 [3.774..6.365] |    0.012 | 
128MiB/32MiB  | pager/64KiB | cold | start a job and read all its data            |     338.722 [334.998..339.528] |     315.796 [306.016..323.766] |    0.932 | 
write_disk_tree,2GiB/300MiB,254.817
2GiB/300MiB   | store | cold | start a job and read one page                |     285.592 [276.527..329.923] |           0.123 [0.108..0.198] |    0.000 | 
2GiB/300MiB   | store | cold | start a job and read all its data            |     325.587 [312.893..373.583] |        37.998 [37.366..44.830] |    0.117 | 
2GiB/300MiB   | store | warm | start a job                                  |     109.859 [101.581..127.224] |           0.181 [0.146..0.220] |    0.002 | 
2GiB/300MiB   | store | warm | read one page                                |           0.006 [0.004..1.938] |           0.025 [0.013..0.031] |    4.325 | 
2GiB/300MiB   | store | warm | read all its data, 64 KiB at a time          |        30.795 [30.175..38.707] |        37.415 [36.552..48.842] |    1.215 | 
2GiB/300MiB   | store | warm | read all its data again                      |        31.107 [30.037..41.996] |        37.029 [36.023..38.242] |    1.190 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB reads of data              |           8.840 [8.419..9.725] |           7.747 [7.646..8.005] |    0.876 | 
2GiB/300MiB   | store | warm | 8192 random 4 KiB writes                     |        23.926 [22.954..28.734] |        24.260 [23.221..27.332] |    1.014 | 
2GiB/300MiB   | store | warm | the same 8192 writes again                   |        11.918 [11.320..19.590] |        10.954 [10.191..13.191] |    0.919 | 
2GiB/300MiB   | store | warm | 512 bytes into each of 8192 unwritten pages  |        12.963 [11.354..15.900] |        31.292 [29.557..36.849] |    2.414 | 
2GiB/300MiB   | store | warm | flush                                        |     267.255 [243.210..287.769] |     457.969 [427.439..549.350] |    1.714 | 
2GiB/300MiB   | store | warm | capture                                      |     175.808 [153.268..199.530] |     179.673 [152.794..196.084] |    1.022 | 
2GiB/300MiB   | store | warm | write a quarter of the disk, 64 MiB at most  |        30.854 [21.520..39.005] |        32.793 [29.997..42.048] |    1.063 | 
2GiB/300MiB   | store | warm | capture again                                |     235.398 [207.710..273.014] |     226.771 [202.327..262.418] |    0.963 | 
2GiB/300MiB   | store | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.8 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | lazy first_page, unit 8388608 B, repeat 1 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (8396800 B)
cold_reads,2GiB/300MiB,8388608,1,lazy,first_page,1,0,1,1,8388608,2,8396800
2GiB/300MiB   | pager | cold | lazy all_data, unit 8388608 B, repeat 1 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,1,lazy,all_data,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | copied first_page, unit 8388608 B, repeat 1 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,1,copied,first_page,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | copied all_data, unit 8388608 B, repeat 1 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,1,copied,all_data,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | copied first_page, unit 8388608 B, repeat 2 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,2,copied,first_page,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | copied all_data, unit 8388608 B, repeat 2 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,2,copied,all_data,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | lazy first_page, unit 8388608 B, repeat 2 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (8396800 B)
cold_reads,2GiB/300MiB,8388608,2,lazy,first_page,1,0,1,1,8388608,2,8396800
2GiB/300MiB   | pager | cold | lazy all_data, unit 8388608 B, repeat 2 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,2,lazy,all_data,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | lazy first_page, unit 8388608 B, repeat 3 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (8396800 B)
cold_reads,2GiB/300MiB,8388608,3,lazy,first_page,1,0,1,1,8388608,2,8396800
2GiB/300MiB   | pager | cold | lazy all_data, unit 8388608 B, repeat 3 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,3,lazy,all_data,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | copied first_page, unit 8388608 B, repeat 3 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,3,copied,first_page,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager | cold | copied all_data, unit 8388608 B, repeat 3 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 76 (314884096 B)
cold_reads,2GiB/300MiB,8388608,3,copied,all_data,38,0,38,38,314572800,76,314884096
2GiB/300MiB   | pager/8192KiB | cold | start a job and read one page                |     587.314 [584.461..593.487] |          8.997 [8.832..11.961] |    0.015 | 
2GiB/300MiB   | pager/8192KiB | cold | start a job and read all its data            |     618.017 [615.066..623.567] |     378.662 [373.280..416.352] |    0.613 | 
2GiB/300MiB   | pager/8192KiB | warm | start a job                                  |     113.568 [101.554..126.483] |           0.129 [0.102..0.242] |    0.001 | 
2GiB/300MiB   | pager/8192KiB | warm | read one page                                |           0.007 [0.005..1.223] |           0.122 [0.084..0.306] |   18.537 | 
2GiB/300MiB   | pager/8192KiB | warm | read all its data, 64 KiB at a time          |        30.578 [29.726..31.583] |        40.382 [36.541..42.258] |    1.321 | 
2GiB/300MiB   | pager/8192KiB | warm | read all its data again                      |        30.456 [29.463..31.006] |        35.389 [34.582..35.688] |    1.162 | 
2GiB/300MiB   | pager/8192KiB | warm | 8192 random 4 KiB reads of data              |           8.704 [8.049..9.155] |           7.473 [7.282..7.817] |    0.859 | 
2GiB/300MiB   | pager/8192KiB | warm | 8192 random 4 KiB writes                     |        23.496 [22.811..29.029] |        23.999 [23.052..27.219] |    1.021 | 
2GiB/300MiB   | pager/8192KiB | warm | the same 8192 writes again                   |        11.797 [11.081..12.786] |        10.753 [10.116..14.266] |    0.911 | 
2GiB/300MiB   | pager/8192KiB | warm | 512 bytes into each of 8192 unwritten pages  |        12.807 [11.835..17.816] |        29.962 [28.545..34.087] |    2.340 | 
2GiB/300MiB   | pager/8192KiB | warm | flush                                        |     265.602 [249.325..296.861] |     453.247 [439.012..495.128] |    1.706 | 
2GiB/300MiB   | pager/8192KiB | warm | capture                                      |     158.509 [154.696..181.079] |     160.825 [149.039..177.800] |    1.015 | 
2GiB/300MiB   | pager/8192KiB | warm | write a quarter of the disk, 64 MiB at most  |        21.439 [19.620..35.173] |        28.171 [26.641..35.207] |    1.314 | 
2GiB/300MiB   | pager/8192KiB | warm | capture again                                |     208.982 [202.436..213.823] |     213.011 [194.690..228.254] |    1.019 | 
2GiB/300MiB   | pager/8192KiB | warm | a job's file when it starts: copied 300.0 MiB allocated, lazy 0.0 MiB; at the end of a round: copied 371.9 MiB, lazy 124.9 MiB; last capture stored 76.7 MiB and 76.7 MiB of data; lazy disk LazyDiskStats { base_resolves: 38, base_bytes_read: 696258560, base_bytes_touched: 314572800, upper_bytes_read: 0, bytes_written: 138412032, pages_copied_up: 8192 }
2GiB/300MiB   | pager | cold | lazy first_page, unit 65536 B, repeat 1 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (73728 B)
cold_reads,2GiB/300MiB,65536,1,lazy,first_page,1,0,1,1,8388608,2,73728
2GiB/300MiB   | pager | cold | lazy all_data, unit 65536 B, repeat 1 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,1,lazy,all_data,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | copied first_page, unit 65536 B, repeat 1 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,1,copied,first_page,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | copied all_data, unit 65536 B, repeat 1 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,1,copied,all_data,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | copied first_page, unit 65536 B, repeat 2 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,2,copied,first_page,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | copied all_data, unit 65536 B, repeat 2 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,2,copied,all_data,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | lazy first_page, unit 65536 B, repeat 2 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (73728 B)
cold_reads,2GiB/300MiB,65536,2,lazy,first_page,1,0,1,1,8388608,2,73728
2GiB/300MiB   | pager | cold | lazy all_data, unit 65536 B, repeat 2 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,2,lazy,all_data,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | lazy first_page, unit 65536 B, repeat 3 | sidecar 1 (0 B), HEAD 1, GET 1 (8388608 B), range 2 (73728 B)
cold_reads,2GiB/300MiB,65536,3,lazy,first_page,1,0,1,1,8388608,2,73728
2GiB/300MiB   | pager | cold | lazy all_data, unit 65536 B, repeat 3 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,3,lazy,all_data,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | copied first_page, unit 65536 B, repeat 3 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,3,copied,first_page,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager | cold | copied all_data, unit 65536 B, repeat 3 | sidecar 38 (0 B), HEAD 38, GET 38 (314572800 B), range 4838 (314884096 B)
cold_reads,2GiB/300MiB,65536,3,copied,all_data,38,0,38,38,314572800,4838,314884096
2GiB/300MiB   | pager/64KiB | cold | start a job and read one page                |  3175.763 [3174.402..4494.576] |           6.146 [6.038..6.224] |    0.002 | 
2GiB/300MiB   | pager/64KiB | cold | start a job and read all its data            |  3206.210 [3204.822..4524.681] |  3103.229 [3091.067..3825.312] |    0.968 | 
load average at end: 15.08 15.86 14.96 12/9011 3177103
```

---

## Vivid Full-Tree Root Layouts: Blob-Backed Fetch Policies (`root_layouts`, #2561)

Paired evaluation of the blob-backed `LazyJobDisk` fetch policies (`lazy-64k`, `lazy-8m`, `lazy-8m-prefetch`) against local materialized controls (`ext4-copy` and `lower-upper` at `files-50000`; `lower-upper` at `files-2000000`), using **`LocalDirStore`** (`blob_store=local-dir` on ext4, with `#2600` leaf-manifest sidecars so no data blob requires a whole-object GET).

### Fetch Policy & Prefetch Configuration
- **Origin store:** `LocalDirStore` (`blob_store=local-dir`) backed by the same `disk_tree` root blob (`files-50000`: 35 data blobs, `290,750,464 B` data; `files-2000000`: 1,382 data blobs, `11,588,952,064 B` data).
- **Arms compared (same VM shape: 1 vCPU, 1,024 MiB guest RAM, pinned Vivid x86-64 Linux 6.1.193 guest kernel, fresh per-trial pager cache & private upper, alternating arm order across trials):**
  - `ext4-copy` (`files-50000` only): per-VM copied ext4 root image.
  - `lower-upper`: local materialized read-only EROFS lower + private empty ext4 upper.
  - `lazy-64k`: `LazyJobDisk` over `PagerDaemon` with `fetch_unit_bytes = 65536` (exact 64 KiB range demand).
  - `lazy-8m`: `LazyJobDisk` over `PagerDaemon` with `fetch_unit_bytes = 8388608` (aligned 8 MiB demand fills).
  - `lazy-8m-prefetch`: `LazyJobDisk` over `PagerDaemon` with `fetch_unit_bytes = 8388608` and bounded background prefetch (`prefetch_workers = 4`). Prefetched blobs are selected from the workload's recorded `WorkingSetList` blob (`files-50000`: 35 entries for both `enumerate` and `verify`; `files-2000000`: 284 entries / 260 unique blobs for `enumerate`, 1,675 entries / 1,382 unique blobs for `verify`). Prefetch starts on sandbox registration inside `prepare` (immediately before VM boot, with any registration/manifest time charged to `prepare_ms`) and overlaps asynchronously with VM boot (`ready_ms`), first-read verification (`read_ms`), and workload execution (`enumerate_ms` / `verify_ms`).
- **Host cache:** `--drop-caches` was not passed (`drop_caches_open=unavailable`, `host_cache=as_left_by_setup_and_prior_runs`).
- **Not measured here:** S3 / remote-network origin store; `ext4-copy` at `files-2000000` (measured by platform-x86 in `crates/rvisor-vivid/BENCHMARKS.md` via PR #2720).

### Environment & Commands
- **Machine:** `x86_64`, AMD Ryzen 9 9950X3D (32 logical CPUs), 78 GiB RAM, WSL2 Linux `6.18.58.1` x86_64 with `/dev/kvm`
- **Toolchain & profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (optimized)
- **`files-50000` sitting:** `main` at `6676166af` (`root_layouts.rs` SHA-256 `e759c0711dad9319eb040dd26c56723d108e39d5ed051bdff2ceed6b4424f4b1`), 2 back-to-back invocations × 5 alternating trials (50 KVM boots per workload):
  ```sh
  RVISOR_VIVID_FIXTURE=<vivid-fixture-dir> cargo bench -p rvisor-vivid --bench root_layouts -- \
    files-50000 --work <tmp-dir> --arms ext4-copy,lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch --trials 5
  ```
- **`files-2000000` sitting:** `main` at `aaa109880` (`root_layouts.rs` SHA-256 `e759c0711dad9319eb040dd26c56723d108e39d5ed051bdff2ceed6b4424f4b1`), 2 back-to-back invocations × 3 alternating trials (24 KVM boots per workload):
  ```sh
  RVISOR_VIVID_FIXTURE=<vivid-fixture-dir> cargo bench -p rvisor-vivid --bench root_layouts -- \
    files-2000000 --work <tmp-dir> --arms lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch --trials 3
  ```

### Summary Tables (`rep 1 median [min..max] / rep 2 median [min..max]`)

#### `files-50000` — `enumerate` (50,771 entries; 2 × 5 trials)

| Arm | `ready_ms` | `read_ms` (259 files) | `enumerate_ms` | Store reqs total (`work`) | Whole GETs | Store MB `ready` | Store MB `read` | Store MB `work` | Store MB total | Pager hits / coalesced | Private upper |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `ext4-copy` | 256.7 [237.1..402.7] / 415.4 [261.8..1224.7] | 72.5 [71.5..81.8] / 74.5 [68.2..83.9] | 328.6 [320.7..411.1] / 343.6 [304.2..387.7] | 0 (0) | 0 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0 / 0 | 458,756 KiB |
| `lower-upper` | 134.9 [126.3..142.1] / 140.7 [125.6..149.3] | 77.3 [76.0..78.0] / 75.1 [69.6..80.8] | 426.6 [422.7..435.9] / 432.5 [413.6..466.5] | 0 (0) | 0 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0 / 0 | 164 KiB |
| `lazy-64k` | 134.5 [129.8..140.2] / 129.6 [126.2..134.0] | 214.4 [183.8..232.0] / 210.4 [195.8..219.5] | 435.6 [422.8..480.9] / 433.7 [409.4..462.6] | 414 (3) | 0 | 0.07 / 0.07 | 22.36 / 22.36 | 0.20 / 0.20 | 22.69 / 22.69 | 7 / 0 | 164 KiB |
| `lazy-8m` | 133.3 [131.0..136.0] / 143.2 [134.6..250.3] | 327.6 [225.6..412.2] / 339.5 [249.5..358.2] | 453.6 [404.8..489.9] / 453.1 [433.9..633.7] | 105 (0) | 0 | 8.39 / 8.39 | 282.50 / 282.50 | 0.00 / 0.00 | 290.89 / 290.89 | 0 / 0 | 164 KiB |
| `lazy-8m-prefetch` | 140.0 [133.9..149.8] / 135.1 [131.2..255.4] | 79.3 [73.6..88.6] / 79.1 [78.5..112.7] | 438.6 [426.4..506.5] / 427.8 [414.8..783.0] | 106 (0) | 1 | 290.88 / 290.88 | 0.00 / 0.00 | 0.00 / 0.00 | 290.90 / 290.90 | 35 / 0 | 164 KiB |

#### `files-50000` — `verify` (50,000 files, 149,762,908 B; 2 × 5 trials)

| Arm | `ready_ms` | `read_ms` (259 files) | `verify_ms` | Store reqs total (`work`) | Whole GETs | Store MB `ready` | Store MB `read` | Store MB `work` | Store MB total | Pager hits / coalesced | Private upper |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `ext4-copy` | 484.6 [249.5..1016.6] / 257.3 [237.4..1103.4] | 72.5 [70.5..79.3] / 71.1 [66.7..73.1] | 7075.3 [6861.1..7314.2] / 6767.9 [6355.6..7288.2] | 0 (0) | 0 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0 / 0 | 458,756 KiB |
| `lower-upper` | 132.8 [129.6..142.7] / 126.9 [122.9..131.2] | 77.6 [73.4..173.7] / 77.7 [70.3..84.6] | 6942.6 [6697.8..7276.9] / 6943.4 [6672.9..7064.9] | 0 (0) | 0 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0 / 0 | 184 KiB |
| `lazy-64k` | 132.5 [129.4..137.2] / 130.9 [126.8..136.7] | 214.0 [203.4..237.9] / 213.5 [198.0..219.3] | 9109.9 [8283.6..11073.1] / 9037.3 [8441.3..9345.3] | 4,491 (4,080) | 0 | 0.07 / 0.07 | 22.36 / 22.36 | 267.35 / 267.35 | 289.84 / 289.84 | 1,186 / 0 | 184 KiB |
| `lazy-8m` | 136.7 [134.0..152.7] / 145.7 [134.4..148.9] | 262.6 [222.8..369.0] / 296.4 [229.4..516.2] | 7126.0 [6690.7..7545.4] / 7464.3 [6891.9..11325.2] | 105 (0) | 0 | 8.39 / 8.39 | 282.50 / 282.50 | 0.00 / 0.00 | 290.89 / 290.89 | 0 / 0 | 184 KiB |
| `lazy-8m-prefetch` | 136.3 [130.4..149.2] / 149.1 [128.3..243.9] | 83.1 [80.7..87.0] / 80.4 [72.8..100.1] | 7061.1 [6904.0..7184.7] / 6983.3 [6343.5..7316.5] | 106 (0) | 1 | 290.88 / 290.88 | 0.00 / 0.00 | 0.00 / 0.00 | 290.90 / 290.90 | 35 / 0 | 184 KiB |

#### `files-2000000` — `enumerate` (2,029,243 entries; 2 × 3 trials)

| Arm | `ready_ms` | `read_ms` (259 files) | `enumerate_ms` | Store reqs total (`work`) | Whole GETs | Store MB `ready` | Store MB `read` | Store MB `work` | Store MB total | Pager hits / coalesced | Private upper |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `lower-upper` | 144.6 [131.0..151.7] / 121.8 [118.4..133.1] | 106.4 [104.7..107.1] / 98.1 [95.5..103.8] | 24026.9 [23980.8..32200.9] / 23472.4 [21409.8..23508.2] | 0 (0) | 0 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0 / 0 | 1,284 KiB |
| `lazy-64k` | 128.2 [126.3..143.9] / 135.9 [117.6..212.1] | 390.7 [385.1..415.7] / 346.2 [344.2..378.5] | 32318.7 [25371.0..32774.7] / 22535.8 [22471.0..25937.9] | 3,687 (2,394) | 0 | 0.07 / 0.07 | 51.66 / 51.66 | 156.89 / 156.89 | 208.62 / 208.62 | 512 / 0 | 1,284 KiB |
| `lazy-8m` | 179.3 [136.4..259.2] / 133.2 [132.1..245.0] | 2132.4 [1978.7..2258.4] / 1167.1 [1092.8..1855.5] | 24288.5 [21906.8..30920.6] / 23742.7 [21260.2..23784.4] | 780 (0) | 0 | 8.39 / 8.39 | 2173.72 / 2173.72 | 0.00 / 0.00 | 2182.11 / 2182.11 | 24 / 0 | 1,284 KiB |
| `lazy-8m-prefetch` | 155.2 [154.9..162.0] / 160.7 [149.7..227.0] | 230.0 [228.8..327.3] / 182.6 [147.9..204.4] | 30671.2 [23887.2..33646.2] / 23931.8 [23045.1..24529.8] | 781 (0) | 1 | 797.31 / 965.16 | 1368.00 / 1183.37 | 0.00 / 0.00 | 2182.12 / 2182.12 | 257 (51) / 284 (24) | 1,284 KiB |

#### `files-2000000` — `verify` (2,000,000 files, 6,038,363,176 B; 2 × 3 trials)

| Arm | `ready_ms` | `read_ms` (259 files) | `verify_ms` | Store reqs total (`work`) | Whole GETs | Store MB `ready` | Store MB `read` | Store MB `work` | Store MB total | Pager hits / coalesced | Private upper |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `lower-upper` | 212.6 [160.3..294.8] / 126.8 [124.1..138.8] | 121.3 [111.1..185.6] / 94.6 [94.0..97.1] | 241607.2 [230763.7..267490.8] / 204471.2 [202093.2..206623.9] | 0 (0) | 0 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0.00 / 0.00 | 0 / 0 | 1,284 KiB |
| `lazy-64k` | 136.8 [136.0..160.0] / 129.7 [126.0..159.5] | 368.5 [360.6..474.5] / 353.1 [351.1..353.7] | 331644.6 [317028.1..390173.9] / 282539.1 [278928.0..284674.6] | 179,581 (178,288) | 0 | 0.07 / 0.07 | 51.66 / 51.66 | 11541.80 / 11541.80 | 11593.53 / 11593.53 | 50,334 / 0 | 1,284 KiB |
| `lazy-8m` | 137.9 [133.8..230.2] / 134.4 [127.8..135.4] | 1523.8 [1239.6..5368.6] / 1256.8 [1100.8..2074.8] | 252395.5 [245756.9..254121.5] / 214133.8 [213097.8..214268.5] | 4,146 (3,366) | 0 | 8.39 / 8.39 | 2173.72 / 2173.72 | 9412.53 / 9412.53 | 11594.64 / 11594.64 | 297 / 0 | 1,284 KiB |
| `lazy-8m-prefetch` | 147.3 [142.9..150.7] / 142.4 [141.4..143.7] | 231.3 [218.4..243.8] / 218.7 [208.0..238.0] | 238824.0 [237030.0..268849.0] / 208033.6 [206051.0..208863.6] | 4,147 (3,355 / 3,354) | 1 | 805.71 / 830.89 | 1376.41 / 1351.22 | 9387.35 / 9378.96 | 11594.72 / 11594.72 | 1,916 (57) / 1,923 (50) | 1,284 KiB |

### Key Findings & Decision

1. **Zero whole-blob data GETs across every lazy arm:** With `#2600` leaf-manifest sidecars, `store_gets_total` is `0` on `lazy-64k` and `lazy-8m` and `1` on `lazy-8m-prefetch` (the small `WorkingSetList` manifest itself: `1,879 B` on `files-50000`; `14,284 B` / `79,130 B` on `files-2000000`).
2. **Background prefetch (`lazy-8m-prefetch`) cuts cold first-read latency dramatically with zero wasted bytes:**
   - At `files-50000`, `lazy-8m-prefetch` overlaps fetching all 35 blobs (`290.9 MB` / `277.4 MiB` total store bytes) with VM boot (`ready_ms` `135–149 ms`), cutting `read_ms` from `262.6–339.5 ms` (`lazy-8m`) / `210–214 ms` (`lazy-64k`) to `79–83 ms` (parity with local `lower-upper`) and hitting `35/35` pager cache hits with `0` store requests during `read` and `work`.
   - At `files-2000000`, `lazy-8m-prefetch` cuts `read_ms` from `1,167–2,132 ms` (`lazy-8m`) down to **`182.6–230.0 ms`** on `enumerate` (**6.4×–9.3× faster**) and from `1,257–1,524 ms` down to **`218.7–231.3 ms`** on `verify` (**5.7×–6.6× faster**), also beating `lazy-64k` (`346–391 ms`). Total store bytes match `lazy-8m` byte-for-byte on data blobs (`0` wasted prefetch bytes; `pager_hits` 257–284 on `enumerate`, 1,916–1,923 on `verify`).
3. **Full-tree `verify` favors 8 MiB fills (`lazy-8m-prefetch` matches local `lower-upper`):**
   - At `files-2000000`, `lazy-8m-prefetch` completes `verify_ms` in `208.0–238.8 s` (overlapping local materialized `lower-upper` at `204.5–241.6 s`, and faster than `lazy-8m` at `214.1–252.4 s`), while `lazy-64k` takes `282.5–331.6 s` (+74–93 s) due to `179,581` store requests vs `4,147` (**43.3× more requests**).
   - At `files-50000`, `lazy-8m-prefetch` (`6,983–7,061 ms`) matches `lower-upper` (`6,942.6–6,943.4 ms`), while `lazy-64k` takes `9,037–9,110 ms` (+2.1 s, `4,491` vs `105` requests).
4. **Metadata-only `enumerate` byte-amplification trade-off:**
   - `lazy-64k` pulls **12.8× fewer bytes** on `files-50000` (`22.69 MB` vs `290.89 MB`) and **10.5× fewer bytes** on `files-2000000` (`208.62 MB` vs `2,182.11 MB`) at `4.7×` more requests (`3,687` vs `780`). On a bandwidth-constrained remote store for sparse/metadata-only jobs, smaller fetch units save upstream bytes; for general workloads that touch file content, aligned 8 MiB fills with working-set background prefetch (`lazy-8m-prefetch`) is the clear default, matching local `lower-upper` throughput while keeping per-VM private disk at `164–184 KiB` (`files-50000`) / `1,284 KiB` (`files-2000000`).

<details>
<summary>Raw output: files-50000 (5-arm, rep 1 and rep 2 at 6676166af) and files-2000000 (4-arm, rep 1 and rep 2 at aaa109880)</summary>

```text
=== files-50000 rep 1 (6676166af) ===
corpus=files-50000 seed=1971 files=50000 trials=5 guest_mib=1024 vcpus=1 filesystem=ext4 arms=ext4-copy,lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch
phase=corpus_tar ms=352.873 tar_bytes=190668800 corpus_tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest ms=404.059 image_id=812a14bf9002d0b04cf9a21768ad6cbae6cdbd6420c84ca426c7b30eacb9c59ab5
phase=build_ext4 ms=234.182 size_bytes=469762048 allocated_bytes=300699648
phase=build_lower ms=237.254 size_bytes=291504128 allocated_bytes=290750464
phase=disk_tree ms=380.413 blob_store=local-dir data_blobs=35 index_nodes=565 data_bytes=290750464 index_bytes=79579 logical_bytes=291504128 root_blob=8152a4470ed93aae475ca3d2c39f2a87d00a84654aba866a9bf8e41c1e6aff8629
phase=sample files=259 bytes=693129
phase=tree ms=183.041 entries=50771 files=50000 bytes=149762908 listing_sha256=078ccdb911dd2299084f2e0e13b0afa9e75dc8096e7e36a945a819b016306fb4
enumerate: set -o pipefail; /busybox find /empty /links /nested /wide /names /deep | /busybox wc -l
verify: set -o pipefail; { for d in /nested/*/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /wide/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /names/; do printf '%s\0' "$d"*; done; for d in /deep/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/; do printf '%s\0' "$d"*; done; } | /busybox xargs -0 /busybox sha256sum | /busybox sha256sum
phase=lower_before sha256=97d0ebc2b83b4c16fbedc91a439b66b19edd5a57db317cdb068e4813c786f769
phase=pager_config arm=lazy-64k blob_store=local-dir fetch_unit_bytes=65536 prefetch_workers=4 max_cache_bytes=8589934592
phase=pager_config arm=lazy-8m blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=8589934592
phase=pager_config arm=lazy-8m-prefetch blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=8589934592
phase=record workload=enumerate ms=1320.045 ws_blob=81ade2e78dcbd59ccc12e0cb5d0f545e72b638cbca8831126af12d22bedd629b6f entries=35
phase=record workload=verify ms=7697.996 ws_blob=81ade2e78dcbd59ccc12e0cb5d0f545e72b638cbca8831126af12d22bedd629b6f entries=35
drop_caches_requested=false drop_caches_open=unavailable
phase=begin trial=1 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=15.256 enumerate_ms=411.069 exec_ms=2.080 prepare_ms=359.863 private_allocated_bytes=469766144.000 read_ms=81.825 ready_ms=256.739 start_ms=15.449 stop_ms=0.301 write_ms=10.577
phase=begin trial=1 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=14.560 exec_ms=2.068 prepare_ms=135.702 private_allocated_bytes=469766144.000 read_ms=79.260 ready_ms=249.520 start_ms=14.767 stop_ms=0.111 verify_ms=7089.127 write_ms=11.584
phase=begin trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.358 enumerate_ms=435.906 exec_ms=1.977 prepare_ms=0.312 private_allocated_bytes=167936.000 read_ms=76.327 ready_ms=142.143 start_ms=17.566 stop_ms=0.252 write_ms=6.602
phase=begin trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=13.580 exec_ms=1.876 prepare_ms=0.355 private_allocated_bytes=188416.000 read_ms=77.440 ready_ms=129.646 start_ms=13.778 stop_ms=0.250 verify_ms=7276.864 write_ms=5.159
phase=begin trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=19.669 enumerate_ms=480.934 exec_ms=7.027 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.536 private_allocated_bytes=167936.000 read_ms=221.125 ready_ms=140.246 start_ms=19.933 stop_ms=0.520 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.218
phase=begin trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=18.144 exec_ms=6.098 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.585 private_allocated_bytes=188416.000 read_ms=237.913 ready_ms=131.104 start_ms=18.376 stop_ms=0.235 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=11073.137 write_ms=10.120
phase=begin trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.888 enumerate_ms=489.882 exec_ms=1.998 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.492 private_allocated_bytes=167936.000 read_ms=412.164 ready_ms=135.858 start_ms=18.096 stop_ms=0.234 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.117
phase=begin trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=16.056 exec_ms=2.752 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.630 private_allocated_bytes=188416.000 read_ms=262.567 ready_ms=136.688 start_ms=16.442 stop_ms=0.139 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7299.376 write_ms=5.207
phase=begin trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.715 enumerate_ms=479.954 exec_ms=2.020 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.794 private_allocated_bytes=167936.000 read_ms=79.325 ready_ms=133.863 start_ms=17.989 stop_ms=0.155 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=8.376
phase=begin trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=24.244 exec_ms=2.259 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.826 private_allocated_bytes=188416.000 read_ms=86.956 ready_ms=149.166 start_ms=24.516 stop_ms=0.301 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7184.706 write_ms=4.564
phase=begin trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=17.906 exec_ms=2.127 prepare_ms=0.414 private_allocated_bytes=188416.000 read_ms=78.302 ready_ms=142.712 start_ms=18.107 stop_ms=0.156 verify_ms=7070.034 write_ms=5.190
phase=begin trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.082 enumerate_ms=426.629 exec_ms=1.904 prepare_ms=0.214 private_allocated_bytes=167936.000 read_ms=78.022 ready_ms=132.521 start_ms=16.292 stop_ms=0.163 write_ms=9.843
phase=begin trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=18.429 exec_ms=6.167 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.571 private_allocated_bytes=188416.000 read_ms=215.745 ready_ms=129.421 start_ms=18.616 stop_ms=0.488 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9899.076 write_ms=6.398
phase=begin trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=18.105 enumerate_ms=435.562 exec_ms=6.125 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.613 private_allocated_bytes=167936.000 read_ms=232.042 ready_ms=132.447 start_ms=18.339 stop_ms=0.374 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.949
phase=begin trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.422 exec_ms=2.084 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.540 private_allocated_bytes=188416.000 read_ms=327.111 ready_ms=138.132 start_ms=15.646 stop_ms=0.243 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6969.151 write_ms=4.537
phase=begin trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=14.670 enumerate_ms=453.578 exec_ms=1.938 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.503 private_allocated_bytes=167936.000 read_ms=225.577 ready_ms=131.010 start_ms=14.880 stop_ms=0.276 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.533
phase=begin trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=19.834 exec_ms=2.068 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.653 private_allocated_bytes=188416.000 read_ms=81.869 ready_ms=130.409 start_ms=20.563 stop_ms=0.154 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7148.131 write_ms=6.216
phase=begin trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=21.758 enumerate_ms=506.481 exec_ms=2.059 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=1.249 private_allocated_bytes=167936.000 read_ms=88.560 ready_ms=149.810 start_ms=22.045 stop_ms=0.205 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=8.712
phase=begin trial=2 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=14.508 exec_ms=2.104 prepare_ms=302.765 private_allocated_bytes=469766144.000 read_ms=77.592 ready_ms=382.084 start_ms=14.712 stop_ms=0.133 verify_ms=7314.166 write_ms=14.479
phase=begin trial=2 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=16.202 enumerate_ms=328.592 exec_ms=2.057 prepare_ms=120.732 private_allocated_bytes=469766144.000 read_ms=71.588 ready_ms=402.655 start_ms=16.390 stop_ms=0.238 write_ms=9.472
phase=begin trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.792 enumerate_ms=448.995 exec_ms=5.782 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.759 private_allocated_bytes=167936.000 read_ms=214.447 ready_ms=129.821 start_ms=16.024 stop_ms=0.357 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.064
phase=begin trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=16.370 exec_ms=7.172 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.796 private_allocated_bytes=188416.000 read_ms=214.020 ready_ms=133.410 start_ms=16.608 stop_ms=0.277 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9109.896 write_ms=5.213
phase=begin trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.637 enumerate_ms=441.799 exec_ms=2.060 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.513 private_allocated_bytes=167936.000 read_ms=339.388 ready_ms=135.981 start_ms=17.847 stop_ms=0.246 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.794
phase=begin trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.739 exec_ms=1.991 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.682 private_allocated_bytes=188416.000 read_ms=236.285 ready_ms=134.194 start_ms=16.160 stop_ms=0.322 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7126.013 write_ms=4.993
phase=begin trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=18.546 enumerate_ms=438.636 exec_ms=1.951 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.743 private_allocated_bytes=167936.000 read_ms=86.341 ready_ms=140.012 start_ms=18.875 stop_ms=0.329 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.845
phase=begin trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=19.006 exec_ms=1.903 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.799 private_allocated_bytes=188416.000 read_ms=80.738 ready_ms=132.390 start_ms=19.347 stop_ms=0.127 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6903.973 write_ms=4.717
phase=begin trial=3 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=14.197 enumerate_ms=323.510 exec_ms=2.092 prepare_ms=218.690 private_allocated_bytes=469766144.000 read_ms=71.464 ready_ms=239.879 start_ms=14.362 stop_ms=0.204 write_ms=10.866
phase=begin trial=3 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=15.720 exec_ms=1.870 prepare_ms=121.414 private_allocated_bytes=469766144.000 read_ms=70.450 ready_ms=484.613 start_ms=15.891 stop_ms=0.140 verify_ms=7075.263 write_ms=11.167
phase=begin trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=14.148 enumerate_ms=424.177 exec_ms=1.809 prepare_ms=0.339 private_allocated_bytes=167936.000 read_ms=75.976 ready_ms=126.318 start_ms=14.349 stop_ms=0.122 write_ms=9.300
phase=begin trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=20.671 exec_ms=2.191 prepare_ms=0.200 private_allocated_bytes=188416.000 read_ms=73.366 ready_ms=132.951 start_ms=20.862 stop_ms=0.270 verify_ms=6745.480 write_ms=4.589
phase=begin trial=4 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=18.635 exec_ms=1.841 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.712 private_allocated_bytes=188416.000 read_ms=368.971 ready_ms=152.676 start_ms=18.868 stop_ms=0.208 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6690.654 write_ms=6.860
phase=begin trial=4 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.757 enumerate_ms=457.962 exec_ms=2.005 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.607 private_allocated_bytes=167936.000 read_ms=237.569 ready_ms=131.842 start_ms=16.150 stop_ms=0.209 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.718
phase=begin trial=4 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=19.504 exec_ms=2.085 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.721 private_allocated_bytes=188416.000 read_ms=83.143 ready_ms=136.261 start_ms=20.170 stop_ms=0.218 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=8.000 store_reqs_read=0.000 store_reqs_ready=98.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7061.117 write_ms=5.290
phase=begin trial=4 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=18.984 enumerate_ms=431.129 exec_ms=1.871 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=1.304 private_allocated_bytes=167936.000 read_ms=73.584 ready_ms=134.332 start_ms=19.228 stop_ms=0.201 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=8.918
phase=begin trial=4 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=21.174 exec_ms=1.973 prepare_ms=237.885 private_allocated_bytes=469766144.000 read_ms=72.450 ready_ms=487.387 start_ms=21.360 stop_ms=0.133 verify_ms=6861.147 write_ms=11.782
phase=begin trial=4 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=19.732 enumerate_ms=320.694 exec_ms=1.962 prepare_ms=133.675 private_allocated_bytes=469766144.000 read_ms=72.528 ready_ms=237.131 start_ms=19.903 stop_ms=0.124 write_ms=9.712
phase=begin trial=4 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=18.712 exec_ms=1.832 prepare_ms=0.204 private_allocated_bytes=188416.000 read_ms=173.702 ready_ms=131.032 start_ms=18.929 stop_ms=0.133 verify_ms=6697.807 write_ms=5.628
phase=begin trial=4 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.916 enumerate_ms=429.762 exec_ms=2.042 prepare_ms=0.241 private_allocated_bytes=167936.000 read_ms=77.304 ready_ms=136.961 start_ms=18.123 stop_ms=0.134 write_ms=7.496
phase=begin trial=4 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.752 exec_ms=5.927 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.501 private_allocated_bytes=188416.000 read_ms=203.400 ready_ms=137.169 start_ms=15.973 stop_ms=0.217 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=8478.838 write_ms=4.149
phase=begin trial=4 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.569 enumerate_ms=422.765 exec_ms=5.453 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.502 private_allocated_bytes=167936.000 read_ms=183.816 ready_ms=134.513 start_ms=15.770 stop_ms=0.348 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.900
phase=begin trial=5 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=18.514 enumerate_ms=426.449 exec_ms=2.046 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.728 private_allocated_bytes=167936.000 read_ms=74.428 ready_ms=145.342 start_ms=18.747 stop_ms=0.116 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.931
phase=begin trial=5 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=20.145 exec_ms=1.991 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.633 private_allocated_bytes=188416.000 read_ms=83.241 ready_ms=136.736 start_ms=20.546 stop_ms=0.152 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7024.631 write_ms=6.071
phase=begin trial=5 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=16.687 enumerate_ms=331.750 exec_ms=2.254 prepare_ms=211.030 private_allocated_bytes=469766144.000 read_ms=74.261 ready_ms=295.249 start_ms=16.845 stop_ms=0.119 write_ms=10.171
phase=begin trial=5 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=18.107 exec_ms=2.047 prepare_ms=121.949 private_allocated_bytes=469766144.000 read_ms=71.015 ready_ms=1016.616 start_ms=18.267 stop_ms=0.152 verify_ms=6976.986 write_ms=17.527
phase=begin trial=5 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.482 enumerate_ms=422.723 exec_ms=1.903 prepare_ms=0.218 private_allocated_bytes=167936.000 read_ms=77.475 ready_ms=134.852 start_ms=16.684 stop_ms=0.152 write_ms=7.068
phase=begin trial=5 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=19.304 exec_ms=2.054 prepare_ms=0.226 private_allocated_bytes=188416.000 read_ms=77.593 ready_ms=132.828 start_ms=19.584 stop_ms=0.187 verify_ms=6942.582 write_ms=4.996
phase=begin trial=5 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=21.138 enumerate_ms=428.932 exec_ms=6.071 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.863 private_allocated_bytes=167936.000 read_ms=209.991 ready_ms=137.991 start_ms=21.507 stop_ms=0.559 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=9.499
phase=begin trial=5 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=19.058 exec_ms=6.120 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.746 private_allocated_bytes=188416.000 read_ms=212.291 ready_ms=132.514 start_ms=19.258 stop_ms=0.306 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=8283.638 write_ms=5.112
phase=begin trial=5 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.791 enumerate_ms=404.752 exec_ms=1.936 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.499 private_allocated_bytes=167936.000 read_ms=327.594 ready_ms=133.278 start_ms=16.993 stop_ms=0.208 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=16.070
phase=begin trial=5 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.944 exec_ms=2.041 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.479 private_allocated_bytes=188416.000 read_ms=222.824 ready_ms=133.993 start_ms=16.124 stop_ms=0.237 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7545.409 write_ms=4.853
phase=lower_after sha256=97d0ebc2b83b4c16fbedc91a439b66b19edd5a57db317cdb068e4813c786f769
summary arm=ext4-copy workload=enumerate stat=min build_ms=14.197 enumerate_ms=320.694 exec_ms=1.962 prepare_ms=120.732 private_allocated_bytes=469766144.000 read_ms=71.464 ready_ms=237.131 start_ms=14.362 stop_ms=0.119 write_ms=9.472
summary arm=ext4-copy workload=enumerate stat=median build_ms=16.202 enumerate_ms=328.592 exec_ms=2.080 prepare_ms=211.030 private_allocated_bytes=469766144.000 read_ms=72.528 ready_ms=256.739 start_ms=16.390 stop_ms=0.204 write_ms=10.171
summary arm=ext4-copy workload=enumerate stat=max build_ms=19.732 enumerate_ms=411.069 exec_ms=2.254 prepare_ms=359.863 private_allocated_bytes=469766144.000 read_ms=81.825 ready_ms=402.655 start_ms=19.903 stop_ms=0.301 write_ms=10.866
summary arm=ext4-copy workload=verify stat=min build_ms=14.508 exec_ms=1.870 prepare_ms=121.414 private_allocated_bytes=469766144.000 read_ms=70.450 ready_ms=249.520 start_ms=14.712 stop_ms=0.111 verify_ms=6861.147 write_ms=11.167
summary arm=ext4-copy workload=verify stat=median build_ms=15.720 exec_ms=2.047 prepare_ms=135.702 private_allocated_bytes=469766144.000 read_ms=72.450 ready_ms=484.613 start_ms=15.891 stop_ms=0.133 verify_ms=7075.263 write_ms=11.782
summary arm=ext4-copy workload=verify stat=max build_ms=21.174 exec_ms=2.104 prepare_ms=302.765 private_allocated_bytes=469766144.000 read_ms=79.260 ready_ms=1016.616 start_ms=21.360 stop_ms=0.152 verify_ms=7314.166 write_ms=17.527
summary arm=lower-upper workload=enumerate stat=min build_ms=14.148 enumerate_ms=422.723 exec_ms=1.809 prepare_ms=0.214 private_allocated_bytes=167936.000 read_ms=75.976 ready_ms=126.318 start_ms=14.349 stop_ms=0.122 write_ms=6.602
summary arm=lower-upper workload=enumerate stat=median build_ms=16.482 enumerate_ms=426.629 exec_ms=1.904 prepare_ms=0.241 private_allocated_bytes=167936.000 read_ms=77.304 ready_ms=134.852 start_ms=16.684 stop_ms=0.152 write_ms=7.496
summary arm=lower-upper workload=enumerate stat=max build_ms=17.916 enumerate_ms=435.906 exec_ms=2.042 prepare_ms=0.339 private_allocated_bytes=167936.000 read_ms=78.022 ready_ms=142.143 start_ms=18.123 stop_ms=0.252 write_ms=9.843
summary arm=lower-upper workload=verify stat=min build_ms=13.580 exec_ms=1.832 prepare_ms=0.200 private_allocated_bytes=188416.000 read_ms=73.366 ready_ms=129.646 start_ms=13.778 stop_ms=0.133 verify_ms=6697.807 write_ms=4.589
summary arm=lower-upper workload=verify stat=median build_ms=18.712 exec_ms=2.054 prepare_ms=0.226 private_allocated_bytes=188416.000 read_ms=77.593 ready_ms=132.828 start_ms=18.929 stop_ms=0.187 verify_ms=6942.582 write_ms=5.159
summary arm=lower-upper workload=verify stat=max build_ms=20.671 exec_ms=2.191 prepare_ms=0.414 private_allocated_bytes=188416.000 read_ms=173.702 ready_ms=142.712 start_ms=20.862 stop_ms=0.270 verify_ms=7276.864 write_ms=5.628
summary arm=lazy-64k workload=enumerate stat=min build_ms=15.569 enumerate_ms=422.765 exec_ms=5.453 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.502 private_allocated_bytes=167936.000 read_ms=183.816 ready_ms=129.821 start_ms=15.770 stop_ms=0.348 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.900
summary arm=lazy-64k workload=enumerate stat=median build_ms=18.105 enumerate_ms=435.562 exec_ms=6.071 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.613 private_allocated_bytes=167936.000 read_ms=214.447 ready_ms=134.513 start_ms=18.339 stop_ms=0.374 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.218
summary arm=lazy-64k workload=enumerate stat=max build_ms=21.138 enumerate_ms=480.934 exec_ms=7.027 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.863 private_allocated_bytes=167936.000 read_ms=232.042 ready_ms=140.246 start_ms=21.507 stop_ms=0.559 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=9.499
summary arm=lazy-64k workload=verify stat=min build_ms=15.752 exec_ms=5.927 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.501 private_allocated_bytes=188416.000 read_ms=203.400 ready_ms=129.421 start_ms=15.973 stop_ms=0.217 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=8283.638 write_ms=4.149
summary arm=lazy-64k workload=verify stat=median build_ms=18.144 exec_ms=6.120 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.585 private_allocated_bytes=188416.000 read_ms=214.020 ready_ms=132.514 start_ms=18.376 stop_ms=0.277 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9109.896 write_ms=5.213
summary arm=lazy-64k workload=verify stat=max build_ms=19.058 exec_ms=7.172 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.796 private_allocated_bytes=188416.000 read_ms=237.913 ready_ms=137.169 start_ms=19.258 stop_ms=0.488 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=11073.137 write_ms=10.120
summary arm=lazy-8m workload=enumerate stat=min build_ms=14.670 enumerate_ms=404.752 exec_ms=1.936 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.492 private_allocated_bytes=167936.000 read_ms=225.577 ready_ms=131.010 start_ms=14.880 stop_ms=0.208 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.533
summary arm=lazy-8m workload=enumerate stat=median build_ms=16.791 enumerate_ms=453.578 exec_ms=1.998 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.503 private_allocated_bytes=167936.000 read_ms=327.594 ready_ms=133.278 start_ms=16.993 stop_ms=0.234 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.117
summary arm=lazy-8m workload=enumerate stat=max build_ms=17.888 enumerate_ms=489.882 exec_ms=2.060 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.607 private_allocated_bytes=167936.000 read_ms=412.164 ready_ms=135.981 start_ms=18.096 stop_ms=0.276 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=16.070
summary arm=lazy-8m workload=verify stat=min build_ms=15.422 exec_ms=1.841 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.479 private_allocated_bytes=188416.000 read_ms=222.824 ready_ms=133.993 start_ms=15.646 stop_ms=0.139 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6690.654 write_ms=4.537
summary arm=lazy-8m workload=verify stat=median build_ms=15.944 exec_ms=2.041 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.630 private_allocated_bytes=188416.000 read_ms=262.567 ready_ms=136.688 start_ms=16.160 stop_ms=0.237 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7126.013 write_ms=4.993
summary arm=lazy-8m workload=verify stat=max build_ms=18.635 exec_ms=2.752 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.712 private_allocated_bytes=188416.000 read_ms=368.971 ready_ms=152.676 start_ms=18.868 stop_ms=0.322 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7545.409 write_ms=6.860
summary arm=lazy-8m-prefetch workload=enumerate stat=min build_ms=17.715 enumerate_ms=426.449 exec_ms=1.871 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.728 private_allocated_bytes=167936.000 read_ms=73.584 ready_ms=133.863 start_ms=17.989 stop_ms=0.116 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.845
summary arm=lazy-8m-prefetch workload=enumerate stat=median build_ms=18.546 enumerate_ms=438.636 exec_ms=2.020 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.794 private_allocated_bytes=167936.000 read_ms=79.325 ready_ms=140.012 start_ms=18.875 stop_ms=0.201 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=8.376
summary arm=lazy-8m-prefetch workload=enumerate stat=max build_ms=21.758 enumerate_ms=506.481 exec_ms=2.059 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=1.304 private_allocated_bytes=167936.000 read_ms=88.560 ready_ms=149.810 start_ms=22.045 stop_ms=0.329 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=8.918
summary arm=lazy-8m-prefetch workload=verify stat=min build_ms=19.006 exec_ms=1.903 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.633 private_allocated_bytes=188416.000 read_ms=80.738 ready_ms=130.409 start_ms=19.347 stop_ms=0.127 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=8.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6903.973 write_ms=4.564
summary arm=lazy-8m-prefetch workload=verify stat=median build_ms=19.834 exec_ms=2.068 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.721 private_allocated_bytes=188416.000 read_ms=83.143 ready_ms=136.261 start_ms=20.546 stop_ms=0.154 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7061.117 write_ms=5.290
summary arm=lazy-8m-prefetch workload=verify stat=max build_ms=24.244 exec_ms=2.259 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.826 private_allocated_bytes=188416.000 read_ms=86.956 ready_ms=149.166 start_ms=24.516 stop_ms=0.301 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=98.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7184.706 write_ms=6.216
# Invocation 1 — loadavg after: 8.76 12.47 13.52 5/859 2457464

=== files-50000 rep 2 (6676166af) ===
corpus=files-50000 seed=1971 files=50000 trials=5 guest_mib=1024 vcpus=1 filesystem=ext4 arms=ext4-copy,lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch
phase=corpus_tar ms=284.493 tar_bytes=190668800 corpus_tar_sha256=45f0999aa5fa0a64cd4337ff6c3811f79ebc7dd67a74a40fb11b10f5fed89a5e
phase=ingest ms=332.502 image_id=812a14bf9002d0b04cf9a21768ad6cbae6cdbd6420c84ca426c7b30eacb9c59ab5
phase=build_ext4 ms=116.275 size_bytes=469762048 allocated_bytes=300699648
phase=build_lower ms=103.459 size_bytes=291504128 allocated_bytes=290750464
phase=disk_tree ms=206.285 blob_store=local-dir data_blobs=35 index_nodes=565 data_bytes=290750464 index_bytes=79579 logical_bytes=291504128 root_blob=8152a4470ed93aae475ca3d2c39f2a87d00a84654aba866a9bf8e41c1e6aff8629
phase=sample files=259 bytes=693129
phase=tree ms=180.593 entries=50771 files=50000 bytes=149762908 listing_sha256=078ccdb911dd2299084f2e0e13b0afa9e75dc8096e7e36a945a819b016306fb4
enumerate: set -o pipefail; /busybox find /empty /links /nested /wide /names /deep | /busybox wc -l
verify: set -o pipefail; { for d in /nested/*/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /wide/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /names/; do printf '%s\0' "$d"*; done; for d in /deep/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/; do printf '%s\0' "$d"*; done; } | /busybox xargs -0 /busybox sha256sum | /busybox sha256sum
phase=lower_before sha256=97d0ebc2b83b4c16fbedc91a439b66b19edd5a57db317cdb068e4813c786f769
phase=pager_config arm=lazy-64k blob_store=local-dir fetch_unit_bytes=65536 prefetch_workers=4 max_cache_bytes=8589934592
phase=pager_config arm=lazy-8m blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=8589934592
phase=pager_config arm=lazy-8m-prefetch blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=8589934592
phase=record workload=enumerate ms=1094.598 ws_blob=81ade2e78dcbd59ccc12e0cb5d0f545e72b638cbca8831126af12d22bedd629b6f entries=35
phase=record workload=verify ms=7561.301 ws_blob=81ade2e78dcbd59ccc12e0cb5d0f545e72b638cbca8831126af12d22bedd629b6f entries=35
drop_caches_requested=false drop_caches_open=unavailable
phase=begin trial=1 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=19.970 enumerate_ms=327.910 exec_ms=2.089 prepare_ms=163.502 private_allocated_bytes=469766144.000 read_ms=81.632 ready_ms=415.399 start_ms=20.161 stop_ms=0.197 write_ms=10.578
phase=begin trial=1 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=16.276 exec_ms=2.203 prepare_ms=127.808 private_allocated_bytes=469766144.000 read_ms=72.956 ready_ms=244.602 start_ms=16.467 stop_ms=0.179 verify_ms=6929.973 write_ms=10.402
phase=begin trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=13.949 enumerate_ms=466.452 exec_ms=2.067 prepare_ms=0.191 private_allocated_bytes=167936.000 read_ms=79.268 ready_ms=140.733 start_ms=14.186 stop_ms=0.196 write_ms=7.793
phase=begin trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=16.110 exec_ms=2.100 prepare_ms=0.202 private_allocated_bytes=188416.000 read_ms=74.668 ready_ms=128.146 start_ms=16.340 stop_ms=0.180 verify_ms=6910.687 write_ms=5.420
phase=begin trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.406 enumerate_ms=434.488 exec_ms=6.856 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.565 private_allocated_bytes=167936.000 read_ms=210.401 ready_ms=129.667 start_ms=16.595 stop_ms=0.329 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.216
phase=begin trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=17.544 exec_ms=6.111 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.711 private_allocated_bytes=188416.000 read_ms=213.465 ready_ms=129.732 start_ms=17.771 stop_ms=0.352 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9345.270 write_ms=6.188
phase=begin trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.819 enumerate_ms=436.782 exec_ms=2.077 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.510 private_allocated_bytes=167936.000 read_ms=339.478 ready_ms=143.166 start_ms=16.039 stop_ms=0.265 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=10.228
phase=begin trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=21.679 exec_ms=1.892 lazy_base_bytes_read=289447936.000 lazy_base_bytes_touched=289443840.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.555 private_allocated_bytes=188416.000 read_ms=296.374 ready_ms=148.915 start_ms=22.050 stop_ms=1.670 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=11325.163 write_ms=63.421
phase=begin trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=47.124 enumerate_ms=783.021 exec_ms=2.042 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=19.993 private_allocated_bytes=167936.000 read_ms=112.726 ready_ms=255.417 start_ms=47.385 stop_ms=0.236 store_bytes_prepare=16803815.000 store_bytes_read=0.000 store_bytes_ready=274091352.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=15.000 store_reqs_read=0.000 store_reqs_ready=91.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=18.294
phase=begin trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=33.186 exec_ms=2.384 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=12.989 private_allocated_bytes=188416.000 read_ms=80.444 ready_ms=213.100 start_ms=33.438 stop_ms=0.187 store_bytes_prepare=33572791.000 store_bytes_read=0.000 store_bytes_ready=257322376.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=13.000 store_reqs_read=0.000 store_reqs_ready=93.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7016.681 write_ms=6.677
phase=begin trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=16.261 exec_ms=2.053 prepare_ms=0.222 private_allocated_bytes=188416.000 read_ms=80.971 ready_ms=126.941 start_ms=16.497 stop_ms=0.157 verify_ms=7064.871 write_ms=5.463
phase=begin trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.719 enumerate_ms=447.997 exec_ms=2.195 prepare_ms=0.232 private_allocated_bytes=167936.000 read_ms=80.797 ready_ms=149.342 start_ms=16.924 stop_ms=0.187 write_ms=8.411
phase=begin trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=14.821 exec_ms=7.436 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.793 private_allocated_bytes=188416.000 read_ms=219.302 ready_ms=131.804 start_ms=15.046 stop_ms=0.386 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9037.270 write_ms=5.576
phase=begin trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=14.601 enumerate_ms=462.585 exec_ms=6.469 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.598 private_allocated_bytes=167936.000 read_ms=219.523 ready_ms=129.624 start_ms=14.849 stop_ms=0.343 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.494
phase=begin trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=14.842 exec_ms=1.977 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.712 private_allocated_bytes=188416.000 read_ms=516.188 ready_ms=143.133 start_ms=15.067 stop_ms=0.262 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7226.862 write_ms=5.580
phase=begin trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.809 enumerate_ms=453.131 exec_ms=2.067 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.665 private_allocated_bytes=167936.000 read_ms=249.506 ready_ms=134.637 start_ms=18.029 stop_ms=0.278 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=10.796
phase=begin trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=23.820 exec_ms=2.015 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.870 private_allocated_bytes=188416.000 read_ms=81.312 ready_ms=149.056 start_ms=24.303 stop_ms=0.149 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6947.437 write_ms=7.988
phase=begin trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=20.135 enumerate_ms=446.732 exec_ms=1.925 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.723 private_allocated_bytes=167936.000 read_ms=85.533 ready_ms=135.058 start_ms=20.400 stop_ms=0.207 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=10.314
phase=begin trial=2 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=19.618 exec_ms=2.006 prepare_ms=231.560 private_allocated_bytes=469766144.000 read_ms=73.131 ready_ms=1103.418 start_ms=19.779 stop_ms=0.155 verify_ms=7288.223 write_ms=35.779
phase=begin trial=2 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=15.678 enumerate_ms=349.670 exec_ms=2.567 prepare_ms=136.632 private_allocated_bytes=469766144.000 read_ms=83.861 ready_ms=1224.723 start_ms=15.833 stop_ms=0.176 write_ms=10.306
phase=begin trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.348 enumerate_ms=433.690 exec_ms=6.970 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.523 private_allocated_bytes=167936.000 read_ms=218.656 ready_ms=134.010 start_ms=16.583 stop_ms=0.326 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.879
phase=begin trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.365 exec_ms=6.363 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.682 private_allocated_bytes=188416.000 read_ms=216.559 ready_ms=126.783 start_ms=15.565 stop_ms=0.354 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=8864.745 write_ms=5.221
phase=begin trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=18.811 enumerate_ms=433.852 exec_ms=2.082 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.675 private_allocated_bytes=167936.000 read_ms=356.683 ready_ms=140.446 start_ms=19.021 stop_ms=0.263 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.892
phase=begin trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.098 exec_ms=1.899 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.482 private_allocated_bytes=188416.000 read_ms=245.249 ready_ms=134.368 start_ms=15.284 stop_ms=0.295 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6891.904 write_ms=4.474
phase=begin trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=18.835 enumerate_ms=424.974 exec_ms=2.082 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.716 private_allocated_bytes=167936.000 read_ms=79.046 ready_ms=142.736 start_ms=19.064 stop_ms=0.175 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.326
phase=begin trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=16.706 exec_ms=1.755 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.685 private_allocated_bytes=188416.000 read_ms=72.751 ready_ms=128.257 start_ms=17.073 stop_ms=0.365 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=7.000 store_reqs_read=0.000 store_reqs_ready=99.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6343.520 write_ms=4.719
phase=begin trial=3 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=18.015 enumerate_ms=304.222 exec_ms=1.706 prepare_ms=104.519 private_allocated_bytes=469766144.000 read_ms=68.157 ready_ms=634.798 start_ms=18.182 stop_ms=0.163 write_ms=8.577
phase=begin trial=3 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=20.996 exec_ms=1.720 prepare_ms=105.217 private_allocated_bytes=469766144.000 read_ms=66.654 ready_ms=237.417 start_ms=21.160 stop_ms=0.259 verify_ms=6355.601 write_ms=9.798
phase=begin trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.403 enumerate_ms=418.929 exec_ms=1.911 prepare_ms=0.212 private_allocated_bytes=167936.000 read_ms=69.609 ready_ms=125.644 start_ms=15.601 stop_ms=0.159 write_ms=8.808
phase=begin trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.999 exec_ms=2.058 prepare_ms=0.185 private_allocated_bytes=188416.000 read_ms=70.259 ready_ms=122.878 start_ms=16.190 stop_ms=0.243 verify_ms=6943.424 write_ms=5.839
phase=begin trial=4 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=14.309 exec_ms=1.986 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.618 private_allocated_bytes=188416.000 read_ms=481.576 ready_ms=145.659 start_ms=14.507 stop_ms=2.821 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7464.265 write_ms=20.562
phase=begin trial=4 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=26.188 enumerate_ms=633.694 exec_ms=2.536 lazy_base_bytes_read=6942720.000 lazy_base_bytes_touched=6938624.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=8.613 private_allocated_bytes=167936.000 read_ms=322.338 ready_ms=250.280 start_ms=26.381 stop_ms=0.210 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=40.190
phase=begin trial=4 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=29.204 exec_ms=12.387 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=13.993 private_allocated_bytes=188416.000 read_ms=100.130 ready_ms=243.893 start_ms=29.466 stop_ms=0.224 store_bytes_prepare=33581031.000 store_bytes_read=0.000 store_bytes_ready=257314136.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=17.000 store_reqs_read=0.000 store_reqs_ready=89.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6983.308 write_ms=6.082
phase=begin trial=4 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=19.090 enumerate_ms=427.750 exec_ms=2.148 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.660 private_allocated_bytes=167936.000 read_ms=79.074 ready_ms=131.150 start_ms=19.988 stop_ms=0.188 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.948
phase=begin trial=4 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=14.960 exec_ms=1.770 prepare_ms=207.883 private_allocated_bytes=469766144.000 read_ms=70.880 ready_ms=257.254 start_ms=15.125 stop_ms=0.249 verify_ms=6767.854 write_ms=11.440
phase=begin trial=4 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=18.638 enumerate_ms=387.678 exec_ms=2.000 prepare_ms=125.680 private_allocated_bytes=469766144.000 read_ms=74.530 ready_ms=265.359 start_ms=18.897 stop_ms=0.138 write_ms=10.204
phase=begin trial=4 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=14.839 exec_ms=1.880 prepare_ms=0.200 private_allocated_bytes=188416.000 read_ms=77.653 ready_ms=126.891 start_ms=15.076 stop_ms=0.173 verify_ms=7036.942 write_ms=6.635
phase=begin trial=4 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.267 enumerate_ms=432.468 exec_ms=2.088 prepare_ms=0.194 private_allocated_bytes=167936.000 read_ms=72.467 ready_ms=126.162 start_ms=15.464 stop_ms=0.130 write_ms=7.451
phase=begin trial=4 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=15.402 exec_ms=6.604 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.614 private_allocated_bytes=188416.000 read_ms=209.460 ready_ms=130.938 start_ms=15.614 stop_ms=0.252 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=8441.315 write_ms=6.119
phase=begin trial=4 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=4 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.914 enumerate_ms=418.403 exec_ms=5.820 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.801 private_allocated_bytes=167936.000 read_ms=201.677 ready_ms=128.953 start_ms=17.120 stop_ms=0.277 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=14.656
phase=begin trial=5 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=15.548 enumerate_ms=414.763 exec_ms=1.977 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.582 private_allocated_bytes=167936.000 read_ms=78.533 ready_ms=133.397 start_ms=15.761 stop_ms=0.239 store_bytes_prepare=14239.000 store_bytes_read=0.000 store_bytes_ready=290880928.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=4.000 store_reqs_read=0.000 store_reqs_ready=102.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.598
phase=begin trial=5 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=19.149 exec_ms=2.057 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.930 private_allocated_bytes=188416.000 read_ms=76.665 ready_ms=131.062 start_ms=19.871 stop_ms=0.201 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7316.485 write_ms=5.333
phase=begin trial=5 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=ext4-copy workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=false build_ms=13.276 enumerate_ms=343.610 exec_ms=1.949 prepare_ms=121.915 private_allocated_bytes=469766144.000 read_ms=70.886 ready_ms=261.836 start_ms=13.441 stop_ms=0.119 write_ms=9.570
phase=begin trial=5 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=ext4-copy workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=false build_ms=16.701 exec_ms=2.417 prepare_ms=125.387 private_allocated_bytes=469766144.000 read_ms=71.142 ready_ms=322.446 start_ms=16.870 stop_ms=0.131 verify_ms=6707.342 write_ms=608.869
phase=begin trial=5 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.358 enumerate_ms=413.577 exec_ms=1.886 prepare_ms=0.214 private_allocated_bytes=167936.000 read_ms=75.129 ready_ms=143.736 start_ms=17.600 stop_ms=0.149 write_ms=10.570
phase=begin trial=5 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=17.986 exec_ms=1.993 prepare_ms=0.193 private_allocated_bytes=188416.000 read_ms=84.605 ready_ms=131.195 start_ms=18.195 stop_ms=0.143 verify_ms=6672.862 write_ms=4.766
phase=begin trial=5 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=17.131 enumerate_ms=409.359 exec_ms=5.903 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.502 private_allocated_bytes=167936.000 read_ms=195.787 ready_ms=126.171 start_ms=17.462 stop_ms=0.311 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.089
phase=begin trial=5 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=17.082 exec_ms=5.445 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.467 private_allocated_bytes=188416.000 read_ms=197.974 ready_ms=136.705 start_ms=17.287 stop_ms=0.457 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9255.225 write_ms=8.906
phase=begin trial=5 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=50771 private_quota=false reflink=na build_ms=16.507 enumerate_ms=493.101 exec_ms=2.217 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=1.093 private_allocated_bytes=167936.000 read_ms=358.159 ready_ms=147.855 start_ms=16.735 stop_ms=0.163 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=17.997
phase=begin trial=5 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=5 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=50000 verify_bytes=149762908 private_quota=false reflink=na build_ms=14.713 exec_ms=2.026 lazy_base_bytes_read=289447936.000 lazy_base_bytes_touched=289443840.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.517 private_allocated_bytes=188416.000 read_ms=229.427 ready_ms=147.261 start_ms=15.195 stop_ms=0.374 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7612.744 write_ms=11.630
phase=lower_after sha256=97d0ebc2b83b4c16fbedc91a439b66b19edd5a57db317cdb068e4813c786f769
summary arm=ext4-copy workload=enumerate stat=min build_ms=13.276 enumerate_ms=304.222 exec_ms=1.706 prepare_ms=104.519 private_allocated_bytes=469766144.000 read_ms=68.157 ready_ms=261.836 start_ms=13.441 stop_ms=0.119 write_ms=8.577
summary arm=ext4-copy workload=enumerate stat=median build_ms=18.015 enumerate_ms=343.610 exec_ms=2.000 prepare_ms=125.680 private_allocated_bytes=469766144.000 read_ms=74.530 ready_ms=415.399 start_ms=18.182 stop_ms=0.163 write_ms=10.204
summary arm=ext4-copy workload=enumerate stat=max build_ms=19.970 enumerate_ms=387.678 exec_ms=2.567 prepare_ms=163.502 private_allocated_bytes=469766144.000 read_ms=83.861 ready_ms=1224.723 start_ms=20.161 stop_ms=0.197 write_ms=10.578
summary arm=ext4-copy workload=verify stat=min build_ms=14.960 exec_ms=1.720 prepare_ms=105.217 private_allocated_bytes=469766144.000 read_ms=66.654 ready_ms=237.417 start_ms=15.125 stop_ms=0.131 verify_ms=6355.601 write_ms=9.798
summary arm=ext4-copy workload=verify stat=median build_ms=16.701 exec_ms=2.006 prepare_ms=127.808 private_allocated_bytes=469766144.000 read_ms=71.142 ready_ms=257.254 start_ms=16.870 stop_ms=0.179 verify_ms=6767.854 write_ms=11.440
summary arm=ext4-copy workload=verify stat=max build_ms=20.996 exec_ms=2.417 prepare_ms=231.560 private_allocated_bytes=469766144.000 read_ms=73.131 ready_ms=1103.418 start_ms=21.160 stop_ms=0.259 verify_ms=7288.223 write_ms=608.869
summary arm=lower-upper workload=enumerate stat=min build_ms=13.949 enumerate_ms=413.577 exec_ms=1.886 prepare_ms=0.191 private_allocated_bytes=167936.000 read_ms=69.609 ready_ms=125.644 start_ms=14.186 stop_ms=0.130 write_ms=7.451
summary arm=lower-upper workload=enumerate stat=median build_ms=15.403 enumerate_ms=432.468 exec_ms=2.067 prepare_ms=0.212 private_allocated_bytes=167936.000 read_ms=75.129 ready_ms=140.733 start_ms=15.601 stop_ms=0.159 write_ms=8.411
summary arm=lower-upper workload=enumerate stat=max build_ms=17.358 enumerate_ms=466.452 exec_ms=2.195 prepare_ms=0.232 private_allocated_bytes=167936.000 read_ms=80.797 ready_ms=149.342 start_ms=17.600 stop_ms=0.196 write_ms=10.570
summary arm=lower-upper workload=verify stat=min build_ms=14.839 exec_ms=1.880 prepare_ms=0.185 private_allocated_bytes=188416.000 read_ms=70.259 ready_ms=122.878 start_ms=15.076 stop_ms=0.143 verify_ms=6672.862 write_ms=4.766
summary arm=lower-upper workload=verify stat=median build_ms=16.110 exec_ms=2.053 prepare_ms=0.200 private_allocated_bytes=188416.000 read_ms=77.653 ready_ms=126.941 start_ms=16.340 stop_ms=0.173 verify_ms=6943.424 write_ms=5.463
summary arm=lower-upper workload=verify stat=max build_ms=17.986 exec_ms=2.100 prepare_ms=0.222 private_allocated_bytes=188416.000 read_ms=84.605 ready_ms=131.195 start_ms=18.195 stop_ms=0.243 verify_ms=7064.871 write_ms=6.635
summary arm=lazy-64k workload=enumerate stat=min build_ms=14.601 enumerate_ms=409.359 exec_ms=5.820 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.502 private_allocated_bytes=167936.000 read_ms=195.787 ready_ms=126.171 start_ms=14.849 stop_ms=0.277 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.089
summary arm=lazy-64k workload=enumerate stat=median build_ms=16.406 enumerate_ms=433.690 exec_ms=6.469 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.565 private_allocated_bytes=167936.000 read_ms=210.401 ready_ms=129.624 start_ms=16.595 stop_ms=0.326 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=7.494
summary arm=lazy-64k workload=enumerate stat=max build_ms=17.131 enumerate_ms=462.585 exec_ms=6.970 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=334.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=7.000 pager_misses=344.000 pager_upstream_bytes=22544384.000 pager_upstream_fetches=344.000 prepare_ms=0.801 private_allocated_bytes=167936.000 read_ms=219.523 ready_ms=134.010 start_ms=17.462 stop_ms=0.343 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=22687208.000 store_bytes_work=196608.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=22544384.000 store_ranges_total=344.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=414.000 store_reqs_work=3.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=14.656
summary arm=lazy-64k workload=verify stat=min build_ms=14.821 exec_ms=5.445 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.467 private_allocated_bytes=188416.000 read_ms=197.974 ready_ms=126.783 start_ms=15.046 stop_ms=0.252 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=8441.315 write_ms=5.221
summary arm=lazy-64k workload=verify stat=median build_ms=15.402 exec_ms=6.363 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.682 private_allocated_bytes=188416.000 read_ms=213.465 ready_ms=130.938 start_ms=15.614 stop_ms=0.354 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9037.270 write_ms=6.119
summary arm=lazy-64k workload=verify stat=max build_ms=17.544 exec_ms=7.436 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=4411.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=1186.000 pager_misses=4421.000 pager_upstream_bytes=289701888.000 pager_upstream_fetches=4421.000 prepare_ms=0.793 private_allocated_bytes=188416.000 read_ms=219.302 ready_ms=136.705 start_ms=17.771 stop_ms=0.457 store_bytes_prepare=0.000 store_bytes_read=22355408.000 store_bytes_ready=69656.000 store_bytes_total=289844712.000 store_bytes_work=267354112.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=289701888.000 store_ranges_total=4421.000 store_reqs_prepare=0.000 store_reqs_read=407.000 store_reqs_ready=3.000 store_reqs_total=4491.000 store_reqs_work=4080.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=9345.270 write_ms=8.906
summary arm=lazy-8m workload=enumerate stat=min build_ms=15.819 enumerate_ms=433.852 exec_ms=2.067 lazy_base_bytes_read=6942720.000 lazy_base_bytes_touched=6938624.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.510 private_allocated_bytes=167936.000 read_ms=249.506 ready_ms=134.637 start_ms=16.039 stop_ms=0.163 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.892
summary arm=lazy-8m workload=enumerate stat=median build_ms=17.809 enumerate_ms=453.131 exec_ms=2.082 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.675 private_allocated_bytes=167936.000 read_ms=339.478 ready_ms=143.166 start_ms=18.029 stop_ms=0.263 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=10.796
summary arm=lazy-8m workload=enumerate stat=max build_ms=26.188 enumerate_ms=633.694 exec_ms=2.536 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=8.613 private_allocated_bytes=167936.000 read_ms=358.159 ready_ms=250.280 start_ms=26.381 stop_ms=0.278 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=40.190
summary arm=lazy-8m workload=verify stat=min build_ms=14.309 exec_ms=1.892 lazy_base_bytes_read=289447936.000 lazy_base_bytes_touched=289443840.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.482 private_allocated_bytes=188416.000 read_ms=229.427 ready_ms=134.368 start_ms=14.507 stop_ms=0.262 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6891.904 write_ms=4.474
summary arm=lazy-8m workload=verify stat=median build_ms=14.842 exec_ms=1.977 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.555 private_allocated_bytes=188416.000 read_ms=296.374 ready_ms=145.659 start_ms=15.195 stop_ms=0.374 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7464.265 write_ms=11.630
summary arm=lazy-8m workload=verify stat=max build_ms=21.679 exec_ms=2.026 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=0.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.712 private_allocated_bytes=188416.000 read_ms=516.188 ready_ms=148.915 start_ms=22.050 stop_ms=2.821 store_bytes_prepare=0.000 store_bytes_read=282500560.000 store_bytes_ready=8392728.000 store_bytes_total=290893288.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=0.000 store_reqs_read=102.000 store_reqs_ready=3.000 store_reqs_total=105.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=11325.163 write_ms=63.421
summary arm=lazy-8m-prefetch workload=enumerate stat=min build_ms=15.548 enumerate_ms=414.763 exec_ms=1.925 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.582 private_allocated_bytes=167936.000 read_ms=78.533 ready_ms=131.150 start_ms=15.761 stop_ms=0.175 store_bytes_prepare=14239.000 store_bytes_read=0.000 store_bytes_ready=274091352.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=4.000 store_reqs_read=0.000 store_reqs_ready=91.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.326
summary arm=lazy-8m-prefetch workload=enumerate stat=median build_ms=19.090 enumerate_ms=427.750 exec_ms=2.042 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.716 private_allocated_bytes=167936.000 read_ms=79.074 ready_ms=135.058 start_ms=19.988 stop_ms=0.207 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=6.948
summary arm=lazy-8m-prefetch workload=enumerate stat=max build_ms=47.124 enumerate_ms=783.021 exec_ms=2.148 lazy_base_bytes_read=7049216.000 lazy_base_bytes_touched=7045120.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=19.993 private_allocated_bytes=167936.000 read_ms=112.726 ready_ms=255.417 start_ms=47.385 stop_ms=0.239 store_bytes_prepare=16803815.000 store_bytes_read=0.000 store_bytes_ready=290880928.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=15.000 store_reqs_read=0.000 store_reqs_ready=102.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 write_ms=18.294
summary arm=lazy-8m-prefetch workload=verify stat=min build_ms=16.706 exec_ms=1.755 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.685 private_allocated_bytes=188416.000 read_ms=72.751 ready_ms=128.257 start_ms=17.073 stop_ms=0.149 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=257314136.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=7.000 store_reqs_read=0.000 store_reqs_ready=89.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6343.520 write_ms=4.719
summary arm=lazy-8m-prefetch workload=verify stat=median build_ms=23.820 exec_ms=2.057 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=0.930 private_allocated_bytes=188416.000 read_ms=80.444 ready_ms=149.056 start_ms=24.303 stop_ms=0.201 store_bytes_prepare=18359.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=9.000 store_reqs_read=0.000 store_reqs_ready=97.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=6983.308 write_ms=6.082
summary arm=lazy-8m-prefetch workload=verify stat=max build_ms=33.186 exec_ms=12.387 lazy_base_bytes_read=289554432.000 lazy_base_bytes_touched=289550336.000 lazy_base_resolves=35.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=35.000 pager_misses=35.000 pager_upstream_bytes=290750464.000 pager_upstream_fetches=35.000 prepare_ms=13.993 private_allocated_bytes=188416.000 read_ms=100.130 ready_ms=243.893 start_ms=33.438 stop_ms=0.365 store_bytes_prepare=33581031.000 store_bytes_read=0.000 store_bytes_ready=290876808.000 store_bytes_total=290895167.000 store_bytes_work=0.000 store_get_bytes_total=1879.000 store_gets_total=1.000 store_heads_total=35.000 store_range_bytes_total=290750464.000 store_ranges_total=35.000 store_reqs_prepare=17.000 store_reqs_read=0.000 store_reqs_ready=99.000 store_reqs_total=106.000 store_reqs_work=0.000 store_sidecar_bytes_total=142824.000 store_sidecars_total=35.000 verify_ms=7316.485 write_ms=7.988
# Invocation 2 — loadavg after: 11.48 11.96 13.10 21/902 2646328

=== files-2000000 rep 1 (aaa109880) ===
corpus=files-2000000 seed=1971 files=2000000 trials=3 guest_mib=1024 vcpus=1 filesystem=ext4 arms=lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch
phase=corpus_tar ms=13167.384 tar_bytes=7592069120 corpus_tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest ms=24731.605 image_id=810cd3b842e05df5f5a6b38e73d22668251b232cf1310c29e6269694859eaacbf3
phase=build_lower ms=14966.113 size_bytes=11590959104 allocated_bytes=11588960256
phase=disk_tree ms=14532.907 blob_store=local-dir data_blobs=1382 index_nodes=22458 data_bytes=11588952064 index_bytes=3167462 logical_bytes=11590959104 root_blob=81b3b462d4094e7e87364bec008343632a3dcb658ec5b9d1f2b39a0aeaa9c92149
phase=sample files=259 bytes=656346
phase=tree ms=7190.130 entries=2029243 files=2000000 bytes=6038363176 listing_sha256=3a99499026dda4df7b1729d174c8d799db2b29f60b7b137539bd6c55a5246d26
enumerate: set -o pipefail; /busybox find /empty /links /nested /wide /names /deep | /busybox wc -l
verify: set -o pipefail; { for d in /nested/*/*/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /wide/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /names/; do printf '%s\0' "$d"*; done; for d in /deep/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/; do printf '%s\0' "$d"*; done; } | /busybox xargs -0 /busybox sha256sum | /busybox sha256sum
phase=lower_before sha256=065e28786a7c7a12f260a8f6228bdd6c69bcc6339744f1e913f5e7c5f981dda9
phase=pager_config arm=lazy-64k blob_store=local-dir fetch_unit_bytes=65536 prefetch_workers=4 max_cache_bytes=23181918208
phase=pager_config arm=lazy-8m blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=23181918208
phase=pager_config arm=lazy-8m-prefetch blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=23181918208
phase=record workload=enumerate ms=31736.436 ws_blob=81b729e32b06dd52421ec5ee6144e15018ff5976cc478562476634aaa493754a07 entries=284
phase=record workload=verify ms=268132.773 ws_blob=81d2dddca0f1fbef92c958b500e9324241fdca3c936e35d893240497e40faa7b10 entries=1675
drop_caches_requested=false drop_caches_open=unavailable
phase=begin trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=16.574 enumerate_ms=23980.759 exec_ms=1.788 prepare_ms=2.085 private_allocated_bytes=1314816.000 read_ms=106.409 ready_ms=151.703 start_ms=16.784 stop_ms=0.460 write_ms=8.899
phase=begin trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=23.320 exec_ms=2.036 prepare_ms=1.515 private_allocated_bytes=1314816.000 read_ms=121.254 ready_ms=160.346 start_ms=23.679 stop_ms=0.323 verify_ms=230763.660 write_ms=7.309
phase=begin trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=17.252 enumerate_ms=25370.958 exec_ms=5.142 lazy_base_bytes_read=195186688.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=4.098 private_allocated_bytes=1314816.000 read_ms=385.060 ready_ms=126.315 start_ms=17.456 stop_ms=0.230 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=17.055
phase=begin trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=17.313 exec_ms=5.022 lazy_base_bytes_read=11637698560.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178366.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50334.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.542 private_allocated_bytes=1314816.000 read_ms=368.455 ready_ms=136.810 start_ms=17.710 stop_ms=0.260 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=390173.909 write_ms=11.749
phase=begin trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=24.436 enumerate_ms=24288.465 exec_ms=7.910 lazy_base_bytes_read=195182592.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=4.246 private_allocated_bytes=1314816.000 read_ms=2132.445 ready_ms=179.264 start_ms=24.762 stop_ms=0.269 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=25.759
phase=begin trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=19.101 exec_ms=9.088 lazy_base_bytes_read=11637755904.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.461 private_allocated_bytes=1314816.000 read_ms=1523.832 ready_ms=133.795 start_ms=19.317 stop_ms=0.203 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=254121.493 write_ms=8.191
phase=begin trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=23.996 enumerate_ms=33646.225 exec_ms=2.715 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=51.000 pager_evictions=0.000 pager_hits=257.000 pager_misses=311.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.923 private_allocated_bytes=1314816.000 read_ms=228.803 ready_ms=154.935 start_ms=24.273 stop_ms=0.147 store_bytes_prepare=16807980.000 store_bytes_read=1368002304.000 store_bytes_ready=797313280.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=11.000 store_reqs_read=483.000 store_reqs_ready=287.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=23.841
phase=begin trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=18.058 exec_ms=2.671 lazy_base_bytes_read=11637723136.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=59.000 pager_evictions=0.000 pager_hits=1913.000 pager_misses=1441.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=6.498 private_allocated_bytes=1314816.000 read_ms=243.752 ready_ms=147.278 start_ms=18.282 stop_ms=0.180 store_bytes_prepare=25261434.000 store_bytes_read=1376407392.000 store_bytes_ready=805706008.000 store_bytes_total=11594723050.000 store_bytes_work=9387348216.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=12.000 store_reqs_read=492.000 store_reqs_ready=290.000 store_reqs_total=4147.000 store_reqs_work=3353.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=238823.966 write_ms=9.565
phase=begin trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=16.799 exec_ms=5.068 lazy_base_bytes_read=11637919744.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178370.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50338.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.644 private_allocated_bytes=1314816.000 read_ms=360.623 ready_ms=135.990 start_ms=16.998 stop_ms=0.211 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=331644.551 write_ms=7.099
phase=begin trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=17.965 enumerate_ms=32774.651 exec_ms=5.209 lazy_base_bytes_read=195076096.000 lazy_base_bytes_touched=191741952.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=4.354 private_allocated_bytes=1314816.000 read_ms=415.690 ready_ms=143.887 start_ms=18.165 stop_ms=3.620 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=33.056
phase=begin trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=33.716 exec_ms=26.606 lazy_base_bytes_read=11637784576.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=21.161 private_allocated_bytes=1314816.000 read_ms=5368.569 ready_ms=230.184 start_ms=33.875 stop_ms=0.250 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=252395.467 write_ms=9.629
phase=begin trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=18.385 enumerate_ms=30920.635 exec_ms=6.246 lazy_base_bytes_read=195211264.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.730 private_allocated_bytes=1314816.000 read_ms=2258.383 ready_ms=136.407 start_ms=18.590 stop_ms=0.174 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=17.062
phase=begin trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=19.378 exec_ms=2.858 lazy_base_bytes_read=11637940224.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=57.000 pager_evictions=0.000 pager_hits=1916.000 pager_misses=1439.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.327 private_allocated_bytes=1314816.000 read_ms=231.271 ready_ms=142.931 start_ms=19.787 stop_ms=0.166 store_bytes_prepare=33650042.000 store_bytes_read=1401589696.000 store_bytes_ready=772130976.000 store_bytes_total=11594723050.000 store_bytes_work=9387352336.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=503.000 store_reqs_ready=276.000 store_reqs_total=4147.000 store_reqs_work=3355.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=268848.973 write_ms=7.375
phase=begin trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=26.825 enumerate_ms=30671.203 exec_ms=2.504 lazy_base_bytes_read=195162112.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=51.000 pager_evictions=0.000 pager_hits=257.000 pager_misses=311.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=7.221 private_allocated_bytes=1314816.000 read_ms=327.251 ready_ms=162.000 start_ms=27.102 stop_ms=0.221 store_bytes_prepare=33585196.000 store_bytes_read=1502290072.000 store_bytes_ready=646248296.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=533.000 store_reqs_ready=235.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=23.528
phase=begin trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=20.815 exec_ms=2.207 prepare_ms=2.167 private_allocated_bytes=1314816.000 read_ms=111.141 ready_ms=294.796 start_ms=21.013 stop_ms=0.224 verify_ms=267490.780 write_ms=12.247
phase=begin trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=14.972 enumerate_ms=24026.898 exec_ms=1.927 prepare_ms=1.295 private_allocated_bytes=1314816.000 read_ms=107.118 ready_ms=131.032 start_ms=15.191 stop_ms=0.297 write_ms=16.061
phase=begin trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=17.779 enumerate_ms=21906.806 exec_ms=9.187 lazy_base_bytes_read=195149824.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.520 private_allocated_bytes=1314816.000 read_ms=1978.664 ready_ms=259.153 start_ms=18.185 stop_ms=0.202 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=18.203
phase=begin trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=18.712 exec_ms=6.117 lazy_base_bytes_read=11637895168.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=298.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.365 private_allocated_bytes=1314816.000 read_ms=1239.629 ready_ms=137.906 start_ms=18.907 stop_ms=0.188 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=245756.941 write_ms=8.009
phase=begin trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=21.560 enumerate_ms=23887.183 exec_ms=2.713 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=45.000 pager_evictions=0.000 pager_hits=263.000 pager_misses=305.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.793 private_allocated_bytes=1314816.000 read_ms=230.029 ready_ms=155.163 start_ms=21.868 stop_ms=0.185 store_bytes_prepare=33585196.000 store_bytes_read=1351212728.000 store_bytes_ready=797325640.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=475.000 store_reqs_ready=293.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=13.077
phase=begin trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=24.495 exec_ms=2.609 lazy_base_bytes_read=11637751808.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=50.000 pager_evictions=0.000 pager_hits=1922.000 pager_misses=1432.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.330 private_allocated_bytes=1314816.000 read_ms=218.359 ready_ms=150.699 start_ms=25.042 stop_ms=0.149 store_bytes_prepare=33650042.000 store_bytes_read=1334439632.000 store_bytes_ready=839281040.000 store_bytes_total=11594723050.000 store_bytes_work=9387352336.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=475.000 store_reqs_ready=304.000 store_reqs_total=4147.000 store_reqs_work=3355.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=237030.042 write_ms=6.567
phase=begin trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=19.757 enumerate_ms=32200.949 exec_ms=1.851 prepare_ms=1.391 private_allocated_bytes=1314816.000 read_ms=104.743 ready_ms=144.623 start_ms=19.984 stop_ms=4.270 write_ms=32.058
phase=begin trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=21.664 exec_ms=2.957 prepare_ms=1.725 private_allocated_bytes=1314816.000 read_ms=185.605 ready_ms=212.562 start_ms=21.896 stop_ms=0.248 verify_ms=241607.159 write_ms=5.554
phase=begin trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=15.272 enumerate_ms=32318.708 exec_ms=4.800 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.715 private_allocated_bytes=1314816.000 read_ms=390.744 ready_ms=128.197 start_ms=15.682 stop_ms=0.156 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=26.445
phase=begin trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=21.254 exec_ms=7.316 lazy_base_bytes_read=11637686272.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178365.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50333.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=4.150 private_allocated_bytes=1314816.000 read_ms=474.493 ready_ms=160.000 start_ms=21.453 stop_ms=0.250 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=317028.084 write_ms=6.465
phase=lower_after sha256=065e28786a7c7a12f260a8f6228bdd6c69bcc6339744f1e913f5e7c5f981dda9
summary arm=lower-upper workload=enumerate stat=min build_ms=14.972 enumerate_ms=23980.759 exec_ms=1.788 prepare_ms=1.295 private_allocated_bytes=1314816.000 read_ms=104.743 ready_ms=131.032 start_ms=15.191 stop_ms=0.297 write_ms=8.899
summary arm=lower-upper workload=enumerate stat=median build_ms=16.574 enumerate_ms=24026.898 exec_ms=1.851 prepare_ms=1.391 private_allocated_bytes=1314816.000 read_ms=106.409 ready_ms=144.623 start_ms=16.784 stop_ms=0.460 write_ms=16.061
summary arm=lower-upper workload=enumerate stat=max build_ms=19.757 enumerate_ms=32200.949 exec_ms=1.927 prepare_ms=2.085 private_allocated_bytes=1314816.000 read_ms=107.118 ready_ms=151.703 start_ms=19.984 stop_ms=4.270 write_ms=32.058
summary arm=lower-upper workload=verify stat=min build_ms=20.815 exec_ms=2.036 prepare_ms=1.515 private_allocated_bytes=1314816.000 read_ms=111.141 ready_ms=160.346 start_ms=21.013 stop_ms=0.224 verify_ms=230763.660 write_ms=5.554
summary arm=lower-upper workload=verify stat=median build_ms=21.664 exec_ms=2.207 prepare_ms=1.725 private_allocated_bytes=1314816.000 read_ms=121.254 ready_ms=212.562 start_ms=21.896 stop_ms=0.248 verify_ms=241607.159 write_ms=7.309
summary arm=lower-upper workload=verify stat=max build_ms=23.320 exec_ms=2.957 prepare_ms=2.167 private_allocated_bytes=1314816.000 read_ms=185.605 ready_ms=294.796 start_ms=23.679 stop_ms=0.323 verify_ms=267490.780 write_ms=12.247
summary arm=lazy-64k workload=enumerate stat=min build_ms=15.272 enumerate_ms=25370.958 exec_ms=4.800 lazy_base_bytes_read=195076096.000 lazy_base_bytes_touched=191741952.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.715 private_allocated_bytes=1314816.000 read_ms=385.060 ready_ms=126.315 start_ms=15.682 stop_ms=0.156 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=17.055
summary arm=lazy-64k workload=enumerate stat=median build_ms=17.252 enumerate_ms=32318.708 exec_ms=5.142 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=4.098 private_allocated_bytes=1314816.000 read_ms=390.744 ready_ms=128.197 start_ms=17.456 stop_ms=0.230 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=26.445
summary arm=lazy-64k workload=enumerate stat=max build_ms=17.965 enumerate_ms=32774.651 exec_ms=5.209 lazy_base_bytes_read=195186688.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=4.354 private_allocated_bytes=1314816.000 read_ms=415.690 ready_ms=143.887 start_ms=18.165 stop_ms=3.620 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=33.056
summary arm=lazy-64k workload=verify stat=min build_ms=16.799 exec_ms=5.022 lazy_base_bytes_read=11637686272.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178365.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50333.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.542 private_allocated_bytes=1314816.000 read_ms=360.623 ready_ms=135.990 start_ms=16.998 stop_ms=0.211 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=317028.084 write_ms=6.465
summary arm=lazy-64k workload=verify stat=median build_ms=17.313 exec_ms=5.068 lazy_base_bytes_read=11637698560.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178366.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50334.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.644 private_allocated_bytes=1314816.000 read_ms=368.455 ready_ms=136.810 start_ms=17.710 stop_ms=0.250 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=331644.551 write_ms=7.099
summary arm=lazy-64k workload=verify stat=max build_ms=21.254 exec_ms=7.316 lazy_base_bytes_read=11637919744.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178370.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50338.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=4.150 private_allocated_bytes=1314816.000 read_ms=474.493 ready_ms=160.000 start_ms=21.453 stop_ms=0.260 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=390173.909 write_ms=11.749
summary arm=lazy-8m workload=enumerate stat=min build_ms=17.779 enumerate_ms=21906.806 exec_ms=6.246 lazy_base_bytes_read=195149824.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.520 private_allocated_bytes=1314816.000 read_ms=1978.664 ready_ms=136.407 start_ms=18.185 stop_ms=0.174 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=17.062
summary arm=lazy-8m workload=enumerate stat=median build_ms=18.385 enumerate_ms=24288.465 exec_ms=7.910 lazy_base_bytes_read=195182592.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.730 private_allocated_bytes=1314816.000 read_ms=2132.445 ready_ms=179.264 start_ms=18.590 stop_ms=0.202 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=18.203
summary arm=lazy-8m workload=enumerate stat=max build_ms=24.436 enumerate_ms=30920.635 exec_ms=9.187 lazy_base_bytes_read=195211264.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=4.246 private_allocated_bytes=1314816.000 read_ms=2258.383 ready_ms=259.153 start_ms=24.762 stop_ms=0.269 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=25.759
summary arm=lazy-8m workload=verify stat=min build_ms=18.712 exec_ms=6.117 lazy_base_bytes_read=11637755904.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.365 private_allocated_bytes=1314816.000 read_ms=1239.629 ready_ms=133.795 start_ms=18.907 stop_ms=0.188 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=245756.941 write_ms=8.009
summary arm=lazy-8m workload=verify stat=median build_ms=19.101 exec_ms=9.088 lazy_base_bytes_read=11637784576.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.461 private_allocated_bytes=1314816.000 read_ms=1523.832 ready_ms=137.906 start_ms=19.317 stop_ms=0.203 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=252395.467 write_ms=8.191
summary arm=lazy-8m workload=verify stat=max build_ms=33.716 exec_ms=26.606 lazy_base_bytes_read=11637895168.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=298.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=21.161 private_allocated_bytes=1314816.000 read_ms=5368.569 ready_ms=230.184 start_ms=33.875 stop_ms=0.250 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=254121.493 write_ms=9.629
summary arm=lazy-8m-prefetch workload=enumerate stat=min build_ms=21.560 enumerate_ms=23887.183 exec_ms=2.504 lazy_base_bytes_read=195162112.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=45.000 pager_evictions=0.000 pager_hits=257.000 pager_misses=305.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.793 private_allocated_bytes=1314816.000 read_ms=228.803 ready_ms=154.935 start_ms=21.868 stop_ms=0.147 store_bytes_prepare=16807980.000 store_bytes_read=1351212728.000 store_bytes_ready=646248296.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=11.000 store_reqs_read=475.000 store_reqs_ready=235.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=13.077
summary arm=lazy-8m-prefetch workload=enumerate stat=median build_ms=23.996 enumerate_ms=30671.203 exec_ms=2.713 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=51.000 pager_evictions=0.000 pager_hits=257.000 pager_misses=311.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.923 private_allocated_bytes=1314816.000 read_ms=230.029 ready_ms=155.163 start_ms=24.273 stop_ms=0.185 store_bytes_prepare=33585196.000 store_bytes_read=1368002304.000 store_bytes_ready=797313280.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=483.000 store_reqs_ready=287.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=23.528
summary arm=lazy-8m-prefetch workload=enumerate stat=max build_ms=26.825 enumerate_ms=33646.225 exec_ms=2.715 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=51.000 pager_evictions=0.000 pager_hits=263.000 pager_misses=311.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=7.221 private_allocated_bytes=1314816.000 read_ms=327.251 ready_ms=162.000 start_ms=27.102 stop_ms=0.221 store_bytes_prepare=33585196.000 store_bytes_read=1502290072.000 store_bytes_ready=797325640.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=533.000 store_reqs_ready=293.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=23.841
summary arm=lazy-8m-prefetch workload=verify stat=min build_ms=18.058 exec_ms=2.609 lazy_base_bytes_read=11637723136.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=50.000 pager_evictions=0.000 pager_hits=1913.000 pager_misses=1432.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.327 private_allocated_bytes=1314816.000 read_ms=218.359 ready_ms=142.931 start_ms=18.282 stop_ms=0.149 store_bytes_prepare=25261434.000 store_bytes_read=1334439632.000 store_bytes_ready=772130976.000 store_bytes_total=11594723050.000 store_bytes_work=9387348216.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=12.000 store_reqs_read=475.000 store_reqs_ready=276.000 store_reqs_total=4147.000 store_reqs_work=3353.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=237030.042 write_ms=6.567
summary arm=lazy-8m-prefetch workload=verify stat=median build_ms=19.378 exec_ms=2.671 lazy_base_bytes_read=11637751808.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=57.000 pager_evictions=0.000 pager_hits=1916.000 pager_misses=1439.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.330 private_allocated_bytes=1314816.000 read_ms=231.271 ready_ms=147.278 start_ms=19.787 stop_ms=0.166 store_bytes_prepare=33650042.000 store_bytes_read=1376407392.000 store_bytes_ready=805706008.000 store_bytes_total=11594723050.000 store_bytes_work=9387352336.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=492.000 store_reqs_ready=290.000 store_reqs_total=4147.000 store_reqs_work=3355.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=238823.966 write_ms=7.375
summary arm=lazy-8m-prefetch workload=verify stat=max build_ms=24.495 exec_ms=2.858 lazy_base_bytes_read=11637940224.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=59.000 pager_evictions=0.000 pager_hits=1922.000 pager_misses=1441.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=6.498 private_allocated_bytes=1314816.000 read_ms=243.752 ready_ms=150.699 start_ms=25.042 stop_ms=0.180 store_bytes_prepare=33650042.000 store_bytes_read=1401589696.000 store_bytes_ready=839281040.000 store_bytes_total=11594723050.000 store_bytes_work=9387352336.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=503.000 store_reqs_ready=304.000 store_reqs_total=4147.000 store_reqs_work=3355.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=268848.973 write_ms=9.565

=== files-2000000 rep 2 (aaa109880) ===
corpus=files-2000000 seed=1971 files=2000000 trials=3 guest_mib=1024 vcpus=1 filesystem=ext4 arms=lower-upper,lazy-64k,lazy-8m,lazy-8m-prefetch
phase=corpus_tar ms=12572.877 tar_bytes=7592069120 corpus_tar_sha256=2862b6ce12640f6f66ea1223c6183d5b29e97c3f6c9997c95cd99a420f316708
phase=ingest ms=20711.764 image_id=810cd3b842e05df5f5a6b38e73d22668251b232cf1310c29e6269694859eaacbf3
phase=build_lower ms=12960.729 size_bytes=11590959104 allocated_bytes=11588964352
phase=disk_tree ms=7840.884 blob_store=local-dir data_blobs=1382 index_nodes=22458 data_bytes=11588952064 index_bytes=3167462 logical_bytes=11590959104 root_blob=81b3b462d4094e7e87364bec008343632a3dcb658ec5b9d1f2b39a0aeaa9c92149
phase=sample files=259 bytes=656346
phase=tree ms=6858.370 entries=2029243 files=2000000 bytes=6038363176 listing_sha256=3a99499026dda4df7b1729d174c8d799db2b29f60b7b137539bd6c55a5246d26
enumerate: set -o pipefail; /busybox find /empty /links /nested /wide /names /deep | /busybox wc -l
verify: set -o pipefail; { for d in /nested/*/*/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /wide/*/; do printf '%s\0' "$d"f[0-9]*; done; for d in /names/; do printf '%s\0' "$d"*; done; for d in /deep/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/*/; do printf '%s\0' "$d"*; done; } | /busybox xargs -0 /busybox sha256sum | /busybox sha256sum
phase=lower_before sha256=065e28786a7c7a12f260a8f6228bdd6c69bcc6339744f1e913f5e7c5f981dda9
phase=pager_config arm=lazy-64k blob_store=local-dir fetch_unit_bytes=65536 prefetch_workers=4 max_cache_bytes=23181918208
phase=pager_config arm=lazy-8m blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=23181918208
phase=pager_config arm=lazy-8m-prefetch blob_store=local-dir fetch_unit_bytes=8388608 prefetch_workers=4 max_cache_bytes=23181918208
phase=record workload=enumerate ms=26620.185 ws_blob=81b729e32b06dd52421ec5ee6144e15018ff5976cc478562476634aaa493754a07 entries=284
phase=record workload=verify ms=219992.006 ws_blob=81fa8f61bd0c01be8759ad45994c2158ae005113cbe37e95ceeef75e94c04d07db entries=1675
drop_caches_requested=false drop_caches_open=unavailable
phase=begin trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=14.245 enumerate_ms=23508.223 exec_ms=1.774 prepare_ms=1.166 private_allocated_bytes=1314816.000 read_ms=98.130 ready_ms=118.407 start_ms=14.442 stop_ms=0.189 write_ms=20.301
phase=begin trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=17.183 exec_ms=1.759 prepare_ms=1.323 private_allocated_bytes=1314816.000 read_ms=94.616 ready_ms=124.076 start_ms=17.405 stop_ms=0.177 verify_ms=202093.185 write_ms=5.971
phase=begin trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=14.532 enumerate_ms=22471.050 exec_ms=4.488 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.420 private_allocated_bytes=1314816.000 read_ms=346.186 ready_ms=117.552 start_ms=14.896 stop_ms=0.192 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=19.995
phase=begin trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=22.159 exec_ms=4.541 lazy_base_bytes_read=11637813248.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178366.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50334.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.619 private_allocated_bytes=1314816.000 read_ms=353.145 ready_ms=159.496 start_ms=22.596 stop_ms=0.281 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=278928.045 write_ms=7.419
phase=begin trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=17.507 enumerate_ms=23784.446 exec_ms=6.368 lazy_base_bytes_read=195170304.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.489 private_allocated_bytes=1314816.000 read_ms=1167.116 ready_ms=244.985 start_ms=17.911 stop_ms=0.190 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=22.372
phase=begin trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=18.711 exec_ms=8.909 lazy_base_bytes_read=11637809152.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.606 private_allocated_bytes=1314816.000 read_ms=1256.836 ready_ms=134.359 start_ms=18.905 stop_ms=0.203 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=213097.759 write_ms=6.661
phase=begin trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=20.692 enumerate_ms=23931.793 exec_ms=2.520 lazy_base_bytes_read=195162112.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=308.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.142 private_allocated_bytes=1314816.000 read_ms=147.885 ready_ms=226.993 start_ms=21.052 stop_ms=0.280 store_bytes_prepare=8419372.000 store_bytes_read=822487344.000 store_bytes_ready=1351216848.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=10.000 store_reqs_read=294.000 store_reqs_ready=477.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=21.687
phase=begin trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=1 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=20.735 exec_ms=2.382 lazy_base_bytes_read=11637723136.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=46.000 pager_evictions=0.000 pager_hits=1926.000 pager_misses=1428.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.327 private_allocated_bytes=1314816.000 read_ms=218.694 ready_ms=143.702 start_ms=21.286 stop_ms=0.242 store_bytes_prepare=33650042.000 store_bytes_read=1351220968.000 store_bytes_ready=830888312.000 store_bytes_total=11594723050.000 store_bytes_work=9378963728.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=480.000 store_reqs_ready=300.000 store_reqs_total=4147.000 store_reqs_work=3354.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=208863.595 write_ms=6.708
phase=begin trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=17.851 exec_ms=4.529 lazy_base_bytes_read=11637690368.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178366.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50334.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.286 private_allocated_bytes=1314816.000 read_ms=353.667 ready_ms=129.705 start_ms=18.049 stop_ms=0.170 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=284674.645 write_ms=5.572
phase=begin trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=16.304 enumerate_ms=25937.895 exec_ms=4.830 lazy_base_bytes_read=195174400.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.745 private_allocated_bytes=1314816.000 read_ms=378.505 ready_ms=212.071 start_ms=16.508 stop_ms=0.353 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=19.093
phase=begin trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=20.494 exec_ms=9.601 lazy_base_bytes_read=11637923840.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=298.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.401 private_allocated_bytes=1314816.000 read_ms=2074.767 ready_ms=135.353 start_ms=20.861 stop_ms=0.335 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=214133.751 write_ms=7.457
phase=begin trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=21.696 enumerate_ms=23742.692 exec_ms=6.468 lazy_base_bytes_read=195162112.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=4.638 private_allocated_bytes=1314816.000 read_ms=1092.777 ready_ms=133.232 start_ms=21.918 stop_ms=0.277 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=22.304
phase=begin trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=23.639 exec_ms=2.547 lazy_base_bytes_read=11637948416.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=50.000 pager_evictions=0.000 pager_hits=1923.000 pager_misses=1432.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.404 private_allocated_bytes=1314816.000 read_ms=208.023 ready_ms=141.368 start_ms=23.922 stop_ms=0.402 store_bytes_prepare=33650042.000 store_bytes_read=1359621936.000 store_bytes_ready=822487344.000 store_bytes_total=11594723050.000 store_bytes_work=9378963728.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=486.000 store_reqs_ready=294.000 store_reqs_total=4147.000 store_reqs_work=3354.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=206050.994 write_ms=6.059
phase=begin trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=22.018 enumerate_ms=23045.126 exec_ms=2.744 lazy_base_bytes_read=195170304.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=24.000 pager_evictions=0.000 pager_hits=284.000 pager_misses=284.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.325 private_allocated_bytes=1314816.000 read_ms=182.569 ready_ms=160.735 start_ms=22.647 stop_ms=0.193 store_bytes_prepare=33585196.000 store_bytes_read=1183374648.000 store_bytes_ready=965163720.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=423.000 store_reqs_ready=345.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=9.228
phase=begin trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=21.981 exec_ms=2.006 prepare_ms=1.205 private_allocated_bytes=1314816.000 read_ms=97.062 ready_ms=138.818 start_ms=22.186 stop_ms=0.248 verify_ms=206623.924 write_ms=5.287
phase=begin trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=2 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=14.744 enumerate_ms=21409.756 exec_ms=1.800 prepare_ms=1.261 private_allocated_bytes=1314816.000 read_ms=95.473 ready_ms=121.766 start_ms=14.944 stop_ms=0.168 write_ms=15.103
phase=begin trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=19.142 enumerate_ms=21260.156 exec_ms=8.799 lazy_base_bytes_read=195149824.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.458 private_allocated_bytes=1314816.000 read_ms=1855.471 ready_ms=132.052 start_ms=19.466 stop_ms=0.269 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=13.819
phase=begin trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=14.491 exec_ms=6.248 lazy_base_bytes_read=11637735424.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.498 private_allocated_bytes=1314816.000 read_ms=1100.775 ready_ms=127.799 start_ms=14.686 stop_ms=0.170 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=214268.516 write_ms=7.132
phase=begin trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=17.563 enumerate_ms=24529.762 exec_ms=2.243 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=32.000 pager_evictions=0.000 pager_hits=276.000 pager_misses=292.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.331 private_allocated_bytes=1314816.000 read_ms=204.370 ready_ms=149.720 start_ms=18.271 stop_ms=0.260 store_bytes_prepare=33585196.000 store_bytes_read=1292475992.000 store_bytes_ready=856062376.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=460.000 store_reqs_ready=308.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=19.354
phase=begin trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-8m-prefetch workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=20.581 exec_ms=2.406 lazy_base_bytes_read=11637878784.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=61.000 pager_evictions=0.000 pager_hits=1912.000 pager_misses=1443.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.446 private_allocated_bytes=1314816.000 read_ms=237.974 ready_ms=142.402 start_ms=21.251 stop_ms=0.178 store_bytes_prepare=33650042.000 store_bytes_read=1342836480.000 store_bytes_ready=839272800.000 store_bytes_total=11594723050.000 store_bytes_work=9378963728.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=480.000 store_reqs_ready=300.000 store_reqs_total=4147.000 store_reqs_work=3354.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=208033.609 write_ms=6.469
phase=begin trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=14.763 enumerate_ms=23472.437 exec_ms=1.910 prepare_ms=1.311 private_allocated_bytes=1314816.000 read_ms=103.752 ready_ms=133.094 start_ms=14.964 stop_ms=0.238 write_ms=17.631
phase=begin trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lower-upper workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=21.065 exec_ms=1.838 prepare_ms=1.292 private_allocated_bytes=1314816.000 read_ms=93.967 ready_ms=126.802 start_ms=21.269 stop_ms=0.175 verify_ms=204471.235 write_ms=5.682
phase=begin trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=enumerate host_cache=as_left_by_setup_and_prior_runs enumerate_entries=2029243 private_quota=false reflink=na build_ms=22.200 enumerate_ms=22535.800 exec_ms=4.908 lazy_base_bytes_read=195170304.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.429 private_allocated_bytes=1314816.000 read_ms=344.220 ready_ms=135.926 start_ms=22.675 stop_ms=0.232 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=21.843
phase=begin trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs
run trial=3 arm=lazy-64k workload=verify host_cache=as_left_by_setup_and_prior_runs verify_files=2000000 verify_bytes=6038363176 private_quota=false reflink=na build_ms=14.928 exec_ms=4.624 lazy_base_bytes_read=11637886976.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178371.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50339.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.261 private_allocated_bytes=1314816.000 read_ms=351.122 ready_ms=126.044 start_ms=15.366 stop_ms=0.300 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=282539.068 write_ms=6.304
phase=lower_after sha256=065e28786a7c7a12f260a8f6228bdd6c69bcc6339744f1e913f5e7c5f981dda9
summary arm=lower-upper workload=enumerate stat=min build_ms=14.245 enumerate_ms=21409.756 exec_ms=1.774 prepare_ms=1.166 private_allocated_bytes=1314816.000 read_ms=95.473 ready_ms=118.407 start_ms=14.442 stop_ms=0.168 write_ms=15.103
summary arm=lower-upper workload=enumerate stat=median build_ms=14.744 enumerate_ms=23472.437 exec_ms=1.800 prepare_ms=1.261 private_allocated_bytes=1314816.000 read_ms=98.130 ready_ms=121.766 start_ms=14.944 stop_ms=0.189 write_ms=17.631
summary arm=lower-upper workload=enumerate stat=max build_ms=14.763 enumerate_ms=23508.223 exec_ms=1.910 prepare_ms=1.311 private_allocated_bytes=1314816.000 read_ms=103.752 ready_ms=133.094 start_ms=14.964 stop_ms=0.238 write_ms=20.301
summary arm=lower-upper workload=verify stat=min build_ms=17.183 exec_ms=1.759 prepare_ms=1.205 private_allocated_bytes=1314816.000 read_ms=93.967 ready_ms=124.076 start_ms=17.405 stop_ms=0.175 verify_ms=202093.185 write_ms=5.287
summary arm=lower-upper workload=verify stat=median build_ms=21.065 exec_ms=1.838 prepare_ms=1.292 private_allocated_bytes=1314816.000 read_ms=94.616 ready_ms=126.802 start_ms=21.269 stop_ms=0.177 verify_ms=204471.235 write_ms=5.682
summary arm=lower-upper workload=verify stat=max build_ms=21.981 exec_ms=2.006 prepare_ms=1.323 private_allocated_bytes=1314816.000 read_ms=97.062 ready_ms=138.818 start_ms=22.186 stop_ms=0.248 verify_ms=206623.924 write_ms=5.971
summary arm=lazy-64k workload=enumerate stat=min build_ms=14.532 enumerate_ms=22471.050 exec_ms=4.488 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.420 private_allocated_bytes=1314816.000 read_ms=344.220 ready_ms=117.552 start_ms=14.896 stop_ms=0.192 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=19.093
summary arm=lazy-64k workload=enumerate stat=median build_ms=16.304 enumerate_ms=22535.800 exec_ms=4.830 lazy_base_bytes_read=195170304.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.429 private_allocated_bytes=1314816.000 read_ms=346.186 ready_ms=135.926 start_ms=16.508 stop_ms=0.232 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=19.995
summary arm=lazy-64k workload=enumerate stat=max build_ms=22.200 enumerate_ms=25937.895 exec_ms=4.908 lazy_base_bytes_read=195174400.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=3666.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=512.000 pager_misses=3167.000 pager_upstream_bytes=207552512.000 pager_upstream_fetches=3167.000 prepare_ms=3.745 private_allocated_bytes=1314816.000 read_ms=378.505 ready_ms=212.071 start_ms=22.675 stop_ms=0.353 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=208623712.000 store_bytes_work=156893184.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=207552512.000 store_ranges_total=3167.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=3687.000 store_reqs_work=2394.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=21.843
summary arm=lazy-64k workload=verify stat=min build_ms=14.928 exec_ms=4.529 lazy_base_bytes_read=11637690368.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178366.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50334.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.261 private_allocated_bytes=1314816.000 read_ms=351.122 ready_ms=126.044 start_ms=15.366 stop_ms=0.170 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=278928.045 write_ms=5.572
summary arm=lazy-64k workload=verify stat=median build_ms=17.851 exec_ms=4.541 lazy_base_bytes_read=11637813248.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178366.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50334.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.286 private_allocated_bytes=1314816.000 read_ms=353.145 ready_ms=129.705 start_ms=18.049 stop_ms=0.281 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=282539.068 write_ms=6.304
summary arm=lazy-64k workload=verify stat=max build_ms=22.159 exec_ms=4.624 lazy_base_bytes_read=11637886976.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=178371.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=50339.000 pager_misses=176817.000 pager_upstream_bytes=11587837952.000 pager_upstream_fetches=176817.000 prepare_ms=3.619 private_allocated_bytes=1314816.000 read_ms=353.667 ready_ms=159.496 start_ms=22.596 stop_ms=0.300 store_bytes_prepare=0.000 store_bytes_read=51660872.000 store_bytes_ready=69656.000 store_bytes_total=11593529808.000 store_bytes_work=11541799280.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11587837952.000 store_ranges_total=176817.000 store_reqs_prepare=0.000 store_reqs_read=1290.000 store_reqs_ready=3.000 store_reqs_total=179581.000 store_reqs_work=178288.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=284674.645 write_ms=7.419
summary arm=lazy-8m workload=enumerate stat=min build_ms=17.507 enumerate_ms=21260.156 exec_ms=6.368 lazy_base_bytes_read=195149824.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.458 private_allocated_bytes=1314816.000 read_ms=1092.777 ready_ms=132.052 start_ms=17.911 stop_ms=0.190 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=13.819
summary arm=lazy-8m workload=enumerate stat=median build_ms=19.142 enumerate_ms=23742.692 exec_ms=6.468 lazy_base_bytes_read=195162112.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=3.489 private_allocated_bytes=1314816.000 read_ms=1167.116 ready_ms=133.232 start_ms=19.466 stop_ms=0.269 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=22.304
summary arm=lazy-8m workload=enumerate stat=max build_ms=21.696 enumerate_ms=23784.446 exec_ms=8.799 lazy_base_bytes_read=195170304.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=24.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=4.638 private_allocated_bytes=1314816.000 read_ms=1855.471 ready_ms=244.985 start_ms=21.918 stop_ms=0.277 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=2182109280.000 store_bytes_work=0.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=780.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=22.372
summary arm=lazy-8m workload=verify stat=min build_ms=14.491 exec_ms=6.248 lazy_base_bytes_read=11637735424.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.401 private_allocated_bytes=1314816.000 read_ms=1100.775 ready_ms=127.799 start_ms=14.686 stop_ms=0.170 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=213097.759 write_ms=6.661
summary arm=lazy-8m workload=verify stat=median build_ms=18.711 exec_ms=8.909 lazy_base_bytes_read=11637809152.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=297.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.498 private_allocated_bytes=1314816.000 read_ms=1256.836 ready_ms=134.359 start_ms=18.905 stop_ms=0.203 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=214133.751 write_ms=7.132
summary arm=lazy-8m workload=verify stat=max build_ms=20.494 exec_ms=9.601 lazy_base_bytes_read=11637923840.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=298.000 pager_misses=1382.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=3.606 private_allocated_bytes=1314816.000 read_ms=2074.767 ready_ms=135.353 start_ms=20.861 stop_ms=0.335 store_bytes_prepare=0.000 store_bytes_read=2173716552.000 store_bytes_ready=8392728.000 store_bytes_total=11594643920.000 store_bytes_work=9412534640.000 store_get_bytes_total=0.000 store_gets_total=0.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=0.000 store_reqs_read=777.000 store_reqs_ready=3.000 store_reqs_total=4146.000 store_reqs_work=3366.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=214268.516 write_ms=7.457
summary arm=lazy-8m-prefetch workload=enumerate stat=min build_ms=17.563 enumerate_ms=23045.126 exec_ms=2.243 lazy_base_bytes_read=195162112.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=0.000 pager_evictions=0.000 pager_hits=276.000 pager_misses=260.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.142 private_allocated_bytes=1314816.000 read_ms=147.885 ready_ms=149.720 start_ms=18.271 stop_ms=0.193 store_bytes_prepare=8419372.000 store_bytes_read=822487344.000 store_bytes_ready=856062376.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=10.000 store_reqs_read=294.000 store_reqs_ready=308.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=9.228
summary arm=lazy-8m-prefetch workload=enumerate stat=median build_ms=20.692 enumerate_ms=23931.793 exec_ms=2.520 lazy_base_bytes_read=195166208.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=24.000 pager_evictions=0.000 pager_hits=284.000 pager_misses=284.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.325 private_allocated_bytes=1314816.000 read_ms=182.569 ready_ms=160.735 start_ms=21.052 stop_ms=0.260 store_bytes_prepare=33585196.000 store_bytes_read=1183374648.000 store_bytes_ready=965163720.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=423.000 store_reqs_ready=345.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=19.354
summary arm=lazy-8m-prefetch workload=enumerate stat=max build_ms=22.018 enumerate_ms=24529.762 exec_ms=2.744 lazy_base_bytes_read=195170304.000 lazy_base_bytes_touched=191791104.000 lazy_base_resolves=284.000 pager_coalesced=32.000 pager_evictions=0.000 pager_hits=308.000 pager_misses=292.000 pager_upstream_bytes=2181038080.000 pager_upstream_fetches=260.000 prepare_ms=5.331 private_allocated_bytes=1314816.000 read_ms=204.370 ready_ms=226.993 start_ms=22.647 stop_ms=0.280 store_bytes_prepare=33585196.000 store_bytes_read=1292475992.000 store_bytes_ready=1351216848.000 store_bytes_total=2182123564.000 store_bytes_work=0.000 store_get_bytes_total=14284.000 store_gets_total=1.000 store_heads_total=260.000 store_range_bytes_total=2181038080.000 store_ranges_total=260.000 store_reqs_prepare=13.000 store_reqs_read=460.000 store_reqs_ready=477.000 store_reqs_total=781.000 store_reqs_work=0.000 store_sidecar_bytes_total=1071200.000 store_sidecars_total=260.000 write_ms=21.687
summary arm=lazy-8m-prefetch workload=verify stat=min build_ms=20.581 exec_ms=2.382 lazy_base_bytes_read=11637723136.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1679.000 pager_coalesced=46.000 pager_evictions=0.000 pager_hits=1912.000 pager_misses=1428.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.327 private_allocated_bytes=1314816.000 read_ms=208.023 ready_ms=141.368 start_ms=21.251 stop_ms=0.178 store_bytes_prepare=33650042.000 store_bytes_read=1342836480.000 store_bytes_ready=822487344.000 store_bytes_total=11594723050.000 store_bytes_work=9378963728.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=480.000 store_reqs_ready=294.000 store_reqs_total=4147.000 store_reqs_work=3354.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=206050.994 write_ms=6.059
summary arm=lazy-8m-prefetch workload=verify stat=median build_ms=20.735 exec_ms=2.406 lazy_base_bytes_read=11637878784.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=50.000 pager_evictions=0.000 pager_hits=1923.000 pager_misses=1432.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.404 private_allocated_bytes=1314816.000 read_ms=218.694 ready_ms=142.402 start_ms=21.286 stop_ms=0.242 store_bytes_prepare=33650042.000 store_bytes_read=1351220968.000 store_bytes_ready=830888312.000 store_bytes_total=11594723050.000 store_bytes_work=9378963728.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=480.000 store_reqs_ready=300.000 store_reqs_total=4147.000 store_reqs_work=3354.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=208033.609 write_ms=6.469
summary arm=lazy-8m-prefetch workload=verify stat=max build_ms=23.639 exec_ms=2.547 lazy_base_bytes_read=11637948416.000 lazy_base_bytes_touched=11587575808.000 lazy_base_resolves=1680.000 pager_coalesced=61.000 pager_evictions=0.000 pager_hits=1926.000 pager_misses=1443.000 pager_upstream_bytes=11588952064.000 pager_upstream_fetches=1382.000 prepare_ms=5.446 private_allocated_bytes=1314816.000 read_ms=237.974 ready_ms=143.702 start_ms=23.922 stop_ms=0.402 store_bytes_prepare=33650042.000 store_bytes_read=1359621936.000 store_bytes_ready=839272800.000 store_bytes_total=11594723050.000 store_bytes_work=9378963728.000 store_get_bytes_total=79130.000 store_gets_total=1.000 store_heads_total=1382.000 store_range_bytes_total=11588952064.000 store_ranges_total=1382.000 store_reqs_prepare=13.000 store_reqs_read=486.000 store_reqs_ready=300.000 store_reqs_total=4147.000 store_reqs_work=3354.000 store_sidecar_bytes_total=5691856.000 store_sidecars_total=1382.000 verify_ms=208863.595 write_ms=6.708
```

</details>

---

## Wave 4 — P2P Pager Chunk Seeding (`direct-s3` vs `az-tracker` vs `gossip-bloom`, `N = 1, 4, 8, 16, 32`)

Reproducible comparison of **Direct-S3**, **Centralized Ephemeral AZ Chunk Tracker** (zero Raft writes, rarest-first + striped peer selection), and **Gossip Bloom Filter** membership across `N = 1, 4, 8, 16, 32` workers hydrating a `32 × 256 KiB` (`8.0 MiB`) content-addressed image/snapshot under a shared S3 origin cap (`25 ms` per-request RTT, `1000 Mbps` aggregate S3 egress cap, `120 ms` S3 hedge timeout, concurrency `4`) over real loopback TCP `ChunkSeederServer` + `AzTrackerServer` + `GossipBloomMesh` with full SHA-256 verification on every fetched chunk.

### Command

```sh
cargo bench -p rvisor-worker-pager --bench p2p_seeding_bench
```

Benchmark source: [`benches/p2p_seeding_bench.rs`](benches/p2p_seeding_bench.rs). Supports multi-host real-AWS runs via `RVISOR_P2P_AWS_ROLE=tracker|worker`, `RVISOR_P2P_TRACKER_ADDR`, `RVISOR_P2P_BIND_ADDR`, `RVISOR_P2P_S3_ENDPOINT`, and `RVISOR_P2P_AZ`.

### Environment

- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D 16-Core Processor` (32 vCPUs), 78 GiB RAM
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (`x86_64`)
- **Toolchain & Profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `bench` profile (`--release` / optimized)
- **Revision:** branch `storage/wave4-p2p-seeding` (parent `5eeb48fea`)

### Raw Output (Two Back-to-Back Invocations)

#### Run 1

```text
rvisor P2P seeding benchmark: chunks=32 x 256 KiB (8.0 MiB image) | S3 latency=25 ms, bw=1000 Mbps | hedge=120 ms | conc=4
strategy      |   N |  wall_ms |   p50_ms |   p99_ms | s3_reqs |  s3_MiB | peer_MiB | offload_% | ctrl_KiB
--------------------------------------------------------------------------------------------------------
direct-s3     |   1 |    226.6 |    226.5 |    226.5 |      32 |    8.00 |     0.00 |      0.0% |      0.0
az-tracker    |   1 |    231.4 |    231.3 |    231.3 |      32 |    8.00 |     0.00 |      0.0% |     10.3
gossip-bloom  |   1 |    226.6 |    226.5 |    226.5 |      32 |    8.00 |     0.00 |      0.0% |      0.0
direct-s3     |   4 |    294.3 |    292.0 |    294.0 |     128 |   32.00 |     0.00 |      0.0% |      0.0
az-tracker    |   4 |    285.3 |    276.4 |    284.9 |     120 |   30.00 |     2.00 |      6.2% |     41.8
gossip-bloom  |   4 |    281.7 |    273.0 |    281.4 |     120 |   30.00 |     2.00 |      6.2% |    958.4
direct-s3     |   8 |    562.9 |    554.0 |    562.3 |     256 |   64.00 |     0.00 |      0.0% |      0.0
az-tracker    |   8 |    475.5 |    459.7 |    474.3 |     213 |   53.25 |    10.75 |     16.8% |     85.8
gossip-bloom  |   8 |    463.3 |    455.1 |    461.4 |     208 |   52.00 |    12.00 |     18.8% |   7669.1
direct-s3     |  16 |   1100.3 |   1080.3 |   1098.9 |     512 |  128.00 |     0.00 |      0.0% |      0.0
az-tracker    |  16 |    663.2 |    644.8 |    661.7 |     281 |   70.25 |    57.75 |     45.1% |    183.5
gossip-bloom  |  16 |    661.3 |    640.4 |    658.9 |     302 |   75.50 |    52.50 |     41.0% |  61685.8
direct-s3     |  32 |   2175.1 |   2130.1 |   2172.4 |    1024 |  256.00 |     0.00 |      0.0% |      0.0
az-tracker    |  32 |    625.5 |    561.7 |    622.5 |     224 |   56.00 |   200.00 |     78.1% |    395.4
gossip-bloom  |  32 |    880.9 |    848.0 |    877.0 |     175 |   43.75 |   212.25 |     82.9% | 495438.8
```

#### Run 2

```text
rvisor P2P seeding benchmark: chunks=32 x 256 KiB (8.0 MiB image) | S3 latency=25 ms, bw=1000 Mbps | hedge=120 ms | conc=4
strategy      |   N |  wall_ms |   p50_ms |   p99_ms | s3_reqs |  s3_MiB | peer_MiB | offload_% | ctrl_KiB
--------------------------------------------------------------------------------------------------------
direct-s3     |   1 |    227.4 |    227.1 |    227.1 |      32 |    8.00 |     0.00 |      0.0% |      0.0
az-tracker    |   1 |    231.0 |    230.8 |    230.8 |      32 |    8.00 |     0.00 |      0.0% |     10.3
gossip-bloom  |   1 |    226.6 |    226.5 |    226.5 |      32 |    8.00 |     0.00 |      0.0% |      0.0
direct-s3     |   4 |    294.3 |    292.0 |    294.1 |     128 |   32.00 |     0.00 |      0.0% |      0.0
az-tracker    |   4 |    279.5 |    274.9 |    279.2 |     118 |   29.50 |     2.50 |      7.8% |     41.8
gossip-bloom  |   4 |    281.6 |    279.2 |    281.3 |     120 |   30.00 |     2.00 |      6.2% |    958.4
direct-s3     |   8 |    563.0 |    556.3 |    562.4 |     256 |   64.00 |     0.00 |      0.0% |      0.0
az-tracker    |   8 |    470.7 |    459.3 |    469.9 |     211 |   52.75 |    11.25 |     17.6% |     85.9
gossip-bloom  |   8 |    466.4 |    459.3 |    465.8 |     210 |   52.50 |    11.50 |     18.0% |   7669.1
direct-s3     |  16 |   1100.3 |   1075.9 |   1098.8 |     512 |  128.00 |     0.00 |      0.0% |      0.0
az-tracker    |  16 |    631.2 |    614.6 |    629.2 |     275 |   68.75 |    59.25 |     46.3% |    184.1
gossip-bloom  |  16 |    633.9 |    615.0 |    629.3 |     288 |   72.00 |    56.00 |     43.8% |  61685.8
direct-s3     |  32 |   2175.3 |   2124.2 |   2172.4 |    1024 |  256.00 |     0.00 |      0.0% |      0.0
az-tracker    |  32 |    717.7 |    575.8 |    714.5 |     235 |   58.75 |   197.25 |     77.1% |    395.2
gossip-bloom  |  32 |    884.9 |    850.3 |    880.3 |     175 |   43.75 |   212.25 |     82.9% | 495438.8
```

### Decided

**Default intra-AZ discovery strategy is the ephemeral in-memory Centralized AZ Tracker (`AzChunkTracker` / `AzTrackerServer`, zero Raft writes).** Across both back-to-back runs at `N = 16` and `N = 32`, the separation cleanly exceeds run-to-run spread:

- **vs Direct-S3 (`N = 32`):** `az-tracker` cuts wall time **3.0–3.5×** (`625.5–717.7 ms` vs `2175.1–2175.3 ms`), cuts median latency **3.7–3.8×** (`561.7–575.8 ms` vs `2124.2–2130.1 ms`), and offloads **77.1–78.1%** of S3 origin bytes (`56.0–58.75 MiB` vs `256.0 MiB`).
- **vs Gossip Bloom Filter (`N = 32`):** `az-tracker` is **23–41% faster** in wall time (`625.5–717.7 ms` vs `880.9–884.9 ms`) and uses **~1,250× less control-plane traffic** (`395.2–395.4 KiB` vs `495,438.8 KiB` / ~484 MiB, which scales quadratically as peers gossip Bloom digests on every announce and exceeds the data payload itself at `N = 32`).
- **Interim note / not measured here:** This run uses a single WSL2 Linux x86-64 host with loopback TCP and a bandwidth/latency-shaped S3 simulator (`25 ms` RTT, `1000 Mbps` cap). Multi-host AWS AZ NIC/TLS latency, `arm64` hardware, and multi-GiB real S3 snapshots remain for the real AWS EC2 benchmark pass using the committed `RVISOR_P2P_AWS_ROLE` harness.
