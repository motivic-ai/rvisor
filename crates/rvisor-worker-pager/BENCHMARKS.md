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
3. **Private-copy `PutMemfd` + freshness-`F` existence cache:** Kernel `pread(2)` private copy + `rotary-sha256` hashing of a 1 MiB dirty extent completes in **~300 µs** (~3.3 GiB/s) on a fresh dedupe hit vs ~620 µs on a cold local upload, preventing TOCTOU corruption (`A:F12.4`) at negligible cost.
4. **Working-set prefetch (`WorkingSetList`):** Against a 2 ms RTT S3 backend, prefetching a 16-unit working set eliminates remote fault stalls during spawn, cutting 16-fault resolution from **~50.7 ms** to **~1.2–1.5 ms** (**33×–41× speedup**).

## Not Measured on This Host

- Bare-metal Linux NVMe filesystem rename/pwrite latency (runs executed inside WSL2 ext4 virtual disk).
- Real WAN S3 / CDN latency and multi-worker peer fallback tiers.
- `arm64` Linux hardware and 64-sandbox concurrent page-fault storms under KVM / systrap.
