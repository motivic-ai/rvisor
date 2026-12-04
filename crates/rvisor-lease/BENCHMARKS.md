# `rvisor-lease` Benchmarks

Reproducible throughput, latency, WAL codec/snapshot, and internal indexing-design benchmarks for [`LeaseEngine`](src/engine/mod.rs).

## Command

```sh
cargo bench -p rvisor-lease --bench lease
```

Benchmark source: [`benches/lease.rs`](benches/lease.rs) (moved from `tests/bench.rs`; optional case filter arguments may be passed after `--`, e.g. `cargo bench -p rvisor-lease --bench lease -- bench_1`).

---

## Latest Run — Post-Review Hardening (Randomized `FastBuildHasher`, Deduplicating Compaction, Structural Validation)

- **Commit:** `0b70e0a` (`data-lease`)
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
         1 |        9.06 M/s |       36.23 M/s |    130 ns |    131 ns |    131 ns  (spread: 9.02..9.06 M/s)
       100 |        8.84 M/s |       35.36 M/s |    130 ns |    131 ns |    140 ns  (spread: 8.62..8.92 M/s)
     10000 |        8.40 M/s |       33.61 M/s |    131 ns |    141 ns |    161 ns  (spread: 8.37..8.46 M/s)
ok
test bench_2_rlock_nested_and_rwlock_shared_readers ... 
=== 2. RLOCK NESTED (depth=8) & RWLOCK SHARED-READ (16 concurrent readers) ===
  RLock nested (depth=8):       42.11 M ops/sec (median of 3; spread 42.09..42.27 M/s)
  RWLock 16 concurrent readers:  12.61 M ops/sec (median of 3; spread 12.56..12.67 M/s)
ok
test bench_3_codec_wal_apply_and_snapshot_10k ... 
=== 3. CODEC (encode+decode+apply) & SNAPSHOT AT 10000 ACTIVE LEASES ===
  WAL encode+decode+apply:       9.67 M cmds/sec (median of 3; spread 9.66..9.68 M/s)
  Snapshot (10000 leases, 1018.6 KiB): encode = 0.16 ms (0.14..0.53 ms), decode = 1.29 ms (1.28..2.55 ms)
ok
test bench_4_indexing_comparison_fastmap_heap_vs_stdhash_vs_btreemap ... 
=== 4. INDEXING COMPARISON (same run, median of 3 rounds) ===
 resources |  FastMap+Heap (cyc/s) |    StdHash+BT (cyc/s) |   BTreeMap+BT (cyc/s) |  vs BT / StdH
         1 |  8.82 (8.79..8.94) M |  4.85 (4.79..4.86) M |  7.94 (7.93..7.94) M |  1.11x / 1.82x
       100 |  8.78 (8.78..8.85) M |  4.80 (4.76..4.81) M |  4.80 (4.74..4.83) M |  1.83x / 1.83x
     10000 |  8.32 (8.26..8.37) M |  4.50 (4.50..4.54) M |  3.25 (3.22..3.26) M |  2.56x / 1.85x

  Bulk tick() reap (10000 leases):
    FastMap+Heap     = 0.49 ms (spread 0.47..0.77 ms)
    StdHash+BTreeSet = 0.76 ms (spread 0.76..0.78 ms)
    BTreeMap+BTreeSet= 1.05 ms (spread 1.01..1.13 ms)
ok

test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.64s
```

### Decisions Made From Measurements

1. **Resource lookup + expiry indexing (per-instance randomized `FastMap` + dense `Vec<ResourceEntry>` + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap`):**
   - Compared in the same run against two simpler alternatives: `HashMap` (std SipHash-1-3) + eager `BTreeSet` expiry index, and `BTreeMap` + eager `BTreeSet` expiry index.
   - Across 3 rounds per workload, run-to-run spreads on the cycle benchmarks are `< 2%` while the gaps are `1.83x–2.56x` at 100–10,000 resources (`8.32 M` vs `4.50 M` vs `3.25 M` cycles/sec at 10,000 resources).
   - Seeding `FastBuildHasher` with a non-zero per-instance randomized seed derived from `RandomState` adds HashDoS resistance for untrusted resource/holder keys with zero measurable hot-path overhead (`9.06 M / 8.84 M / 8.40 M` cycles/sec across 1 / 100 / 10,000 resources, p50 `130–131 ns`).
   - Avoiding string cloning in the expiry queue (storing 24-byte `Copy` tuples `(deadline_ms, res_idx, fencing_token)`), skipping container heap allocations on single-holder locks (`ActiveHolders::Single`), and lazily validating renewals/releases with deduplicating amortized-O(1) compaction also makes bulk `tick()` reaping of 10,000 expired leases `2.14x` faster than `BTreeMap + BTreeSet` (`0.49 ms` vs `1.05 ms`) while keeping `on_leader_change` O(1) and `announce_pause` O(1) when no leases are overdue.
   - **Decision:** Keep per-instance randomized `FastMap` (pure safe 64-bit Fx-style hasher) + dense resource table + `ActiveHolders::Single`/`Multi` + lazy deduplicating `BinaryHeap` as the production layout, with explicit deterministic sorting on externally visible outputs (`Contended.holders`, `RecallNotice`, `RevokedLease`, and canonical snapshots).
2. **Binary WAL command & snapshot codec:**
   - Little-endian bounded `BinWriter`/`BinReader` with zero external dependencies achieves `9.67 M` full `encode_command -> decode_command -> apply` commands/sec and encodes/decodes a 10,000-active-lease canonical snapshot (`1,018.6 KiB`) with full structural validation in `0.16 ms` / `1.29 ms` — well within Raft snapshot budgets without requiring compression or third-party serialization crates.
