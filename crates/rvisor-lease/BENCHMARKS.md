# `rvisor-lease` Benchmarks

Reproducible throughput, latency, WAL codec/snapshot, and internal indexing-design benchmarks for [`LeaseEngine`](src/engine.rs).

## Command

```sh
cargo test --release -p rvisor-lease --test bench -- --ignored --nocapture --test-threads=1
```

Benchmark source: [`tests/bench.rs`](tests/bench.rs).

---

## Run 1 — Indexing Design & Throughput Baseline

- **Commit:** `d5ed153` (`data-lease`)
- **Build profile:** `--release` (optimized)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads), 78 GiB RAM
- **OS / Kernel:** Ubuntu 24.04.3 LTS on WSL2, Linux `6.18.58.1-microsoft-standard-WSL2`

### Raw Output

```text
running 4 tests
test bench_1_uncontended_cycle_tps_and_latency ... 
=== 1. UNCONTENDED CYCLE: acquire + check + renew + release (LeaseEngine) ===
 resources |     cycles/sec |   ops/sec (4x) |  p50 (ns) |  p95 (ns) |  p99 (ns)
         1 |        8.63 M/s |       34.52 M/s |    130 ns |    131 ns |    150 ns  (spread: 8.46..8.79 M/s)
       100 |        8.58 M/s |       34.31 M/s |    130 ns |    141 ns |    160 ns  (spread: 8.57..8.61 M/s)
     10000 |        8.10 M/s |       32.40 M/s |    140 ns |    150 ns |    170 ns  (spread: 8.02..8.13 M/s)
ok
test bench_2_rlock_nested_and_rwlock_shared_readers ... 
=== 2. RLOCK NESTED (depth=8) & RWLOCK SHARED-READ (16 concurrent readers) ===
  RLock nested (depth=8):       40.52 M ops/sec (median of 3; spread 40.43..40.65 M/s)
  RWLock 16 concurrent readers:  12.66 M ops/sec (median of 3; spread 12.59..12.68 M/s)
ok
test bench_3_codec_wal_apply_and_snapshot_10k ... 
=== 3. CODEC (encode+decode+apply) & SNAPSHOT AT 10000 ACTIVE LEASES ===
  WAL encode+decode+apply:       9.32 M cmds/sec (median of 3; spread 9.17..9.32 M/s)
  Snapshot (10000 leases, 1018.6 KiB): encode = 0.18 ms (0.15..0.55 ms), decode = 1.27 ms (1.25..2.00 ms)
ok
test bench_4_indexing_comparison_fastmap_heap_vs_stdhash_vs_btreemap ... 
=== 4. INDEXING COMPARISON (same run, median of 3 rounds) ===
 resources |  FastMap+Heap (cyc/s) |    StdHash+BT (cyc/s) |   BTreeMap+BT (cyc/s) |  vs BT / StdH
         1 |  8.74 (8.66..8.84) M |  4.73 (4.72..4.78) M |  7.70 (7.55..7.71) M |  1.13x / 1.85x
       100 |  8.71 (8.71..8.73) M |  4.69 (4.68..4.70) M |  4.68 (4.61..4.68) M |  1.86x / 1.86x
     10000 |  8.25 (8.24..8.27) M |  4.46 (4.41..4.47) M |  3.12 (3.11..3.14) M |  2.65x / 1.85x

  Bulk tick() reap (10000 leases):
    FastMap+Heap     = 0.49 ms (spread 0.48..0.88 ms)
    StdHash+BTreeSet = 0.79 ms (spread 0.76..0.79 ms)
    BTreeMap+BTreeSet= 1.03 ms (spread 1.03..1.11 ms)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.67s
```

### Decisions Made From Measurements

1. **Resource lookup + expiry indexing (`FastMap` + dense `Vec<ResourceEntry>` + `ActiveHolders::Single`/`Multi` + lazy `BinaryHeap`):**
   - Compared in the same run against two simpler alternatives: `HashMap` (std SipHash-1-3) + eager `BTreeSet` expiry index, and `BTreeMap` + eager `BTreeSet` expiry index.
   - Across 3 rounds per workload, run-to-run spreads on the cycle benchmarks are `< 2%` while the gaps are `1.85x–2.65x` at 100–10,000 resources (`8.25 M` vs `4.46 M` vs `3.12 M` cycles/sec at 10,000 resources).
   - Avoiding string cloning in the expiry queue (storing 24-byte `Copy` tuples `(deadline_ms, res_idx, fencing_token)`), skipping container heap allocations on single-holder locks (`ActiveHolders::Single`), and lazily validating renewals/releases with amortized-O(1) compaction also makes bulk `tick()` reaping of 10,000 expired leases `2.10x` faster than `BTreeMap + BTreeSet` (`0.49 ms` vs `1.03 ms`) while keeping `on_leader_change` and `announce_pause` O(1).
   - **Decision:** Keep `FastMap` (pure safe 64-bit Fx-style hasher) + dense resource table + `ActiveHolders::Single`/`Multi` + lazy `BinaryHeap` as the production layout, with explicit deterministic sorting on externally visible outputs (`Contended.holders`, `RecallNotice`, `RevokedLease`, and canonical snapshots).
2. **Binary WAL command & snapshot codec:**
   - Little-endian bounded `BinWriter`/`BinReader` with zero external dependencies achieves `9.32 M` full `encode_command -> decode_command -> apply` commands/sec and encodes/decodes a 10,000-active-lease canonical snapshot (`1,018.6 KiB`) in `0.18 ms` / `1.27 ms` — well within Raft snapshot budgets without requiring compression or third-party serialization crates.
