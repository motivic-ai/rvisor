# `rvisor-infra-log` Benchmarks

Reproducible release-mode hot-path benchmarks for `ShardLog` state-machine throughput, WAL buffering and group-commit `fdatasync` batching, O(1) placement lookup layout/hasher alternatives, and `RVSC` control RPC framing.

## Command

```sh
cargo run --release -p rvisor-infra-log --example bench_log
```

Benchmark source: [`examples/bench_log.rs`](examples/bench_log.rs).

---

## Run — Linux 6.18.58 (3 back-to-back runs)

- **Commit:** `0a507420078aa1a22ffd8a2a5138e7c1dc3b1c27` (`0a50742`, branch `control-n1-log`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 cores / 32 threads; 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM, `ext4` root filesystem on virtualized disk
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM)

### Summary & Spread Across 3 Runs

| Benchmark | Run 1 | Run 2 | Run 3 | Min–Max Spread |
|---|---:|---:|---:|---:|
| In-memory create (`N=200k`) | 1,723,208 ops/s (580.3 ns) | 1,800,194 ops/s (555.5 ns) | 1,815,137 ops/s (550.9 ns) | 1.72M–1.82M ops/s (550.9–580.3 ns) |
| In-memory create dedup hit (`N=500k`) | 39,300,606 ops/s (25.4 ns) | 42,093,718 ops/s (23.8 ns) | 30,930,412 ops/s (32.3 ns) | 30.9M–42.1M ops/s (23.8–32.3 ns) |
| In-memory full lifecycle (3 recs/job, `N=100k`) | 1,974,897 jobs/s (168.8 ns/rec) | 1,949,776 jobs/s (171.0 ns/rec) | 2,045,785 jobs/s (162.9 ns/rec) | 1.95M–2.05M jobs/s (162.9–171.0 ns/rec) |
| WAL buffered, no fsync (`N=200k`) | 1,406,718 ops/s (710.9 ns) | 1,269,579 ops/s (787.7 ns) | 1,449,380 ops/s (690.0 ns) | 1.27M–1.45M ops/s (690.0–787.7 ns) |
| WAL group-commit `B=1` (`Always`, `N=200`) | 1,020 ops/s (980.7 µs/sync) | 498 ops/s (2,006.3 µs/sync) | 929 ops/s (1,076.9 µs/sync) | 498–1,020 ops/s (980.7–2,006.3 µs/sync) |
| WAL group-commit `B=16` (`N=3,200`) | 15,367 ops/s (1,041.2 µs/sync) | 9,559 ops/s (1,673.8 µs/sync) | 13,856 ops/s (1,154.7 µs/sync) | 9.6k–15.4k ops/s (1,041.2–1,673.8 µs/sync) |
| WAL group-commit `B=64` (`N=12,800`) | 57,630 ops/s (1,110.5 µs/sync) | 29,022 ops/s (2,205.2 µs/sync) | 51,811 ops/s (1,235.3 µs/sync) | 29.0k–57.6k ops/s (1,110.5–2,205.2 µs/sync) |
| WAL group-commit `B=256` (`N=51,200`) | 198,096 ops/s (1,292.3 µs/sync) | 89,504 ops/s (2,860.2 µs/sync) | 187,827 ops/s (1,363.0 µs/sync) | 89.5k–198.1k ops/s (1,292.3–2,860.2 µs/sync) |
| WAL group-commit `B=1024` (`N=102,400`) | 512,838 ops/s (1,996.7 µs/sync) | 447,362 ops/s (2,289.0 µs/sync) | 515,340 ops/s (1,987.0 µs/sync) | 447.4k–515.3k ops/s (1,987.0–2,289.0 µs/sync) |
| WAL group-commit `B=4096` (`N=204,800`) | 770,125 ops/s (5,318.6 µs/sync) | 800,888 ops/s (5,114.3 µs/sync) | 813,995 ops/s (5,032.0 µs/sync) | 770.1k–814.0k ops/s (5,032.0–5,318.6 µs/sync) |
| Placement lookup `N=1,000` (`ShardLog` vs `RandomState` vs `fat_entry`) | 1.2 ns \| 4.0 ns \| 1.8 ns | 1.3 ns \| 4.1 ns \| 1.8 ns | 1.2 ns \| 4.0 ns \| 1.8 ns | **1.2–1.3 ns** vs 4.0–4.1 ns vs 1.8 ns |
| Placement lookup `N=10,000` (`ShardLog` vs `RandomState` vs `fat_entry`) | 1.6 ns \| 4.9 ns \| 2.1 ns | 2.2 ns \| 5.2 ns \| 2.3 ns | 1.5 ns \| 4.9 ns \| 2.1 ns | **1.5–2.2 ns** vs 4.9–5.2 ns vs 2.1–2.3 ns |
| Placement lookup `N=100,000` (`ShardLog` vs `RandomState` vs `fat_entry`) | 3.1 ns \| 10.2 ns \| 7.2 ns | 3.1 ns \| 10.0 ns \| 7.5 ns | 5.4 ns \| 10.5 ns \| 9.5 ns | **3.1–5.4 ns** vs 10.0–10.5 ns vs 7.2–9.5 ns |
| RPC `AppendCreate` encode+decode (`N=500k`) | 8,428,202 ops/s (118.6 ns) | 8,520,928 ops/s (117.4 ns) | 9,061,055 ops/s (110.4 ns) | 8.43M–9.06M ops/s (110.4–118.6 ns) |
| RPC `AppendCreateReply` encode+decode (`N=500k`) | 16,364,105 ops/s (61.1 ns) | 15,880,220 ops/s (63.0 ns) | 16,226,273 ops/s (61.6 ns) | 15.88M–16.36M ops/s (61.1–63.0 ns) |

### Raw Output

```text
--- Run 1 ---
=== rvisor-infra-log release benchmarks ===
in-memory create:                 1723208 ops/s  ( 580.3 ns/op, N=200000)
in-memory create dedup hit:      39300606 ops/s  (  25.4 ns/op, N=500000)
in-memory full lifecycle (3x):    5924690 rec/s  ( 168.8 ns/rec,    1974897 jobs/s, N=100000)
WAL buffered (no fsync):          1406718 ops/s  ( 710.9 ns/op, N=200000)
WAL group-commit (B=   1):           1020 ops/s  (  980.7 us/sync, N=200)
WAL group-commit (B=  16):          15367 ops/s  ( 1041.2 us/sync, N=3200)
WAL group-commit (B=  64):          57630 ops/s  ( 1110.5 us/sync, N=12800)
WAL group-commit (B= 256):         198096 ops/s  ( 1292.3 us/sync, N=51200)
WAL group-commit (B=1024):         512838 ops/s  ( 1996.7 us/sync, N=102400)
WAL group-commit (B=4096):         770125 ops/s  ( 5318.6 us/sync, N=204800)
lookup (N=  1000): ShardLog(Fast+compact)=  1.2 ns  |  std::RandomState=  4.0 ns  |  Fast+fat_entry=  1.8 ns
lookup (N= 10000): ShardLog(Fast+compact)=  1.6 ns  |  std::RandomState=  4.9 ns  |  Fast+fat_entry=  2.1 ns
lookup (N=100000): ShardLog(Fast+compact)=  3.1 ns  |  std::RandomState= 10.2 ns  |  Fast+fat_entry=  7.2 ns
RPC AppendCreate encode+decode:   8428202 ops/s  ( 118.6 ns/op, N=500000)
RPC CreateReply encode+decode:   16364105 ops/s  (  61.1 ns/op, N=500000)
--- Run 2 ---
=== rvisor-infra-log release benchmarks ===
in-memory create:                 1800194 ops/s  ( 555.5 ns/op, N=200000)
in-memory create dedup hit:      42093718 ops/s  (  23.8 ns/op, N=500000)
in-memory full lifecycle (3x):    5849329 rec/s  ( 171.0 ns/rec,    1949776 jobs/s, N=100000)
WAL buffered (no fsync):          1269579 ops/s  ( 787.7 ns/op, N=200000)
WAL group-commit (B=   1):            498 ops/s  ( 2006.3 us/sync, N=200)
WAL group-commit (B=  16):           9559 ops/s  ( 1673.8 us/sync, N=3200)
WAL group-commit (B=  64):          29022 ops/s  ( 2205.2 us/sync, N=12800)
WAL group-commit (B= 256):          89504 ops/s  ( 2860.2 us/sync, N=51200)
WAL group-commit (B=1024):         447362 ops/s  ( 2289.0 us/sync, N=102400)
WAL group-commit (B=4096):         800888 ops/s  ( 5114.3 us/sync, N=204800)
lookup (N=  1000): ShardLog(Fast+compact)=  1.3 ns  |  std::RandomState=  4.1 ns  |  Fast+fat_entry=  1.8 ns
lookup (N= 10000): ShardLog(Fast+compact)=  2.2 ns  |  std::RandomState=  5.2 ns  |  Fast+fat_entry=  2.3 ns
lookup (N=100000): ShardLog(Fast+compact)=  3.1 ns  |  std::RandomState= 10.0 ns  |  Fast+fat_entry=  7.5 ns
RPC AppendCreate encode+decode:   8520928 ops/s  ( 117.4 ns/op, N=500000)
RPC CreateReply encode+decode:   15880220 ops/s  (  63.0 ns/op, N=500000)
--- Run 3 ---
=== rvisor-infra-log release benchmarks ===
in-memory create:                 1815137 ops/s  ( 550.9 ns/op, N=200000)
in-memory create dedup hit:      30930412 ops/s  (  32.3 ns/op, N=500000)
in-memory full lifecycle (3x):    6137355 rec/s  ( 162.9 ns/rec,    2045785 jobs/s, N=100000)
WAL buffered (no fsync):          1449380 ops/s  ( 690.0 ns/op, N=200000)
WAL group-commit (B=   1):            929 ops/s  ( 1076.9 us/sync, N=200)
WAL group-commit (B=  16):          13856 ops/s  ( 1154.7 us/sync, N=3200)
WAL group-commit (B=  64):          51811 ops/s  ( 1235.3 us/sync, N=12800)
WAL group-commit (B= 256):         187827 ops/s  ( 1363.0 us/sync, N=51200)
WAL group-commit (B=1024):         515340 ops/s  ( 1987.0 us/sync, N=102400)
WAL group-commit (B=4096):         813995 ops/s  ( 5032.0 us/sync, N=204800)
lookup (N=  1000): ShardLog(Fast+compact)=  1.2 ns  |  std::RandomState=  4.0 ns  |  Fast+fat_entry=  1.8 ns
lookup (N= 10000): ShardLog(Fast+compact)=  1.5 ns  |  std::RandomState=  4.9 ns  |  Fast+fat_entry=  2.1 ns
lookup (N=100000): ShardLog(Fast+compact)=  5.4 ns  |  std::RandomState= 10.5 ns  |  Fast+fat_entry=  9.5 ns
RPC AppendCreate encode+decode:   9061055 ops/s  ( 110.4 ns/op, N=500000)
RPC CreateReply encode+decode:   16226273 ops/s  (  61.6 ns/op, N=500000)
```

---

## Decisions Settled

1. **Dedicated compact placement lookup map (`HashMap<u64, PlacementRecord, FastBuildHasher>`):**
   Measured in the same binary and same run across 1k, 10k, and 100k live jobs:
   - Compared against `std::collections::hash_map::RandomState` (SipHash-1-3), the two-seed keyed `FastBuildHasher` cuts random O(1) lookup latency by **~2–3.3×** across every working-set size (`1.2–1.3 ns` vs `4.0–4.1 ns` at 1k; `3.1–5.4 ns` vs `10.0–10.5 ns` at 100k), with the gap well outside the 3-run spread.
   - Compared against probing the fat `HashMap<u64, JobEntry, FastBuildHasher>` directly, maintaining a separate 64-byte-value `placements` table cuts 100k-entry lookup latency by **~1.8–2.4×** (`3.1–5.4 ns` vs `7.2–9.5 ns`) because each entry fits in one cache line instead of spanning ~5 cache lines.
   - **Decision:** Keep the dedicated compact `placements` map paired with the 2-seed `FastBuildHasher`.
2. **Group-commit WAL batching (`SyncMode::Buffered` + explicit `sync()`):**
   - Per-record `fdatasync` (`SyncMode::Always`, `B=1`) is disk-sync-bound at **498–1,020 ops/s** (~1.0–2.0 ms/sync in WSL2), whereas amortizing `fdatasync` across a batch via `SyncMode::Buffered` + `sync()` scales cleanly to **447k–515k ops/s** at `B=1024` and **770k–814k ops/s** at `B=4096` (~800× higher durable throughput, approaching the **1.27M–1.45M ops/s** un-synced buffered ceiling).
   - **Decision:** Default standalone single-node durability to `SyncMode::Always` for simplicity and safety while keeping `SyncMode::Buffered` + explicit `ShardLog::sync()` as the group-commit primitive for high-throughput batching and M5 replicated shards.
3. **Zero-copy-friendly binary `RVSC` framing:**
   - Full `AppendCreate` frame encode + decode takes **110.4–118.6 ns** (8.4M–9.1M ops/s) and `AppendCreateReply` takes **61.1–63.0 ns** (15.9M–16.4M ops/s), keeping RPC serialization well below the state-machine and network budget with zero external dependencies.

## Not Measured on This Host

- Bare-metal Linux NVMe `fdatasync` latency (these measurements ran on `ext4` inside a WSL2 virtual disk, where `fdatasync` shows ~1–2 ms jitter per call).
- Native `arm64` Linux execution and cache-line behavior.
- Multi-shard / 64-thread concurrent throughput and network-level `LogServer`/`LogClient` RPS under loadgen.
