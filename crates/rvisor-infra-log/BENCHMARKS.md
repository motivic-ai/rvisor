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

---

## Production M5 C1 Replicated ShardLog Benchmarks

Reproducible release-mode benchmarks for the production M5 Package C1 pure-Rust, zero-dependency, `#![forbid(unsafe_code)]` Multi-Raft engine (`rvisor_infra_log::raft::ReplicatedShardLog` wrapping N1's full `ShardLog` state machine over persistent `TCP_NODELAY` `RVRF` v1 sockets and a dedicated background async WAL group-commit writer thread).

### Command

```sh
cargo run --release -p rvisor-infra-log --example bench_raft
```

Benchmark source: [`examples/bench_raft/main.rs`](examples/bench_raft/main.rs) (multi-host mode in [`examples/bench_raft/remote.rs`](examples/bench_raft/remote.rs)).

### Environment & Metadata

- **Commit:** `3db6d4b97abdb7dc1dfb5d12a5cfb2b44e59f44f` (`3db6d4b`, branch `control-c1-raft`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (optimized)
- **Machine:** `x86_64`, `AMD Ryzen 9 9950X3D` (16 physical cores / 32 threads; 768 KiB L1d, 16 MiB L2, 96 MiB L3), 78 GiB RAM (16 GiB swap), `ext4` root filesystem on virtualized disk (shared host)
- **OS / Kernel:** Linux `6.18.58.1-microsoft-standard-WSL2` (WSL2 VM)

### Summary & Spread Across 3 Back-to-Back Trials

| Scenario | Trial 1 | Trial 2 | Trial 3 | Min–Max Spread (Median) |
|---|---:|---:|---:|---:|
| **1-shard (3 nodes), `wal-fdatasync`, `B=1024`, `c=8`** | 492,252/s (p50 15.08 ms, p99 39.69 ms, 197 syncs) | 447,181/s (p50 17.28 ms, p99 42.57 ms, 186 syncs) | 490,636/s (p50 14.73 ms, p99 47.31 ms, 203 syncs) | **447.2k–492.3k creates/s** (med **490.6k/s**, p99 39.69–47.31 ms) |
| **16-shard (48 nodes), `mem`, `B=1024`, `c=8`** | 2,440,117/s (p50 40.15 ms, p99 191.47 ms) | 1,349,403/s (p50 26.49 ms, p99 308.01 ms) | 1,218,301/s (p50 39.74 ms, p99 289.37 ms) | **1.22M–2.44M creates/s** (med **1.35M/s**, p99 191.47–308.01 ms) |
| **16-shard (48 nodes), `wal-write`, `B=1024`, `c=8`** | 2,385,265/s (p50 32.32 ms, p99 210.49 ms) | 2,619,331/s (p50 29.50 ms, p99 179.14 ms) | 1,666,302/s (p50 42.09 ms, p99 323.97 ms) | **1.67M–2.62M creates/s** (med **2.39M/s**, p99 179.14–323.97 ms) |
| **3-node leader-kill failover (`wal-fdatasync`)** | 213.63 ms (max retry 217.68 ms, 19,680 acked, 0 dup / 0 loss) | 186.80 ms (max retry 192.12 ms, 16,768 acked, 0 dup / 0 loss) | 151.88 ms (max retry 157.16 ms, 20,480 acked, 0 dup / 0 loss) | **151.88–213.63 ms** (med **186.80 ms**, `duplicates=0`, `losses=0`, `quorum_match=true`) |

### Verbatim Raw Output

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.519 batches=730 creates=747520 creates_per_s=492252 batches_per_s=480.7 mb_per_s=94.5 p50_us=15081.0 p95_us=28892.4 p99_us=39686.2 max_us=48199.8 leader_syncs=197
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.509 batches=659 creates=674816 creates_per_s=447181 batches_per_s=436.7 mb_per_s=85.9 p50_us=17275.3 p95_us=31656.0 p99_us=42571.4 max_us=68641.3 leader_syncs=186
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.519 batches=728 creates=745472 creates_per_s=490636 batches_per_s=479.1 mb_per_s=94.2 p50_us=14730.7 p95_us=30617.4 p99_us=47306.4 max_us=54972.1 leader_syncs=203
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.596 batches=3802 creates=3893248 creates_per_s=2440117 batches_per_s=2382.9 mb_per_s=468.5 p50_us=40151.0 p95_us=119069.5 p99_us=191468.2 max_us=218807.5 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.533 batches=2020 creates=2068480 creates_per_s=1349403 batches_per_s=1317.8 mb_per_s=259.1 p50_us=26485.6 p95_us=164815.8 p99_us=308011.6 max_us=354060.8 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.637 batches=1948 creates=1994752 creates_per_s=1218301 batches_per_s=1189.7 mb_per_s=233.9 p50_us=39736.4 p95_us=143612.4 p99_us=289374.3 max_us=434178.6 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.785 batches=4158 creates=4257792 creates_per_s=2385265 batches_per_s=2329.4 mb_per_s=458.0 p50_us=32321.1 p95_us=137190.0 p99_us=210493.2 max_us=432040.9 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.590 batches=4066 creates=4163584 creates_per_s=2619331 batches_per_s=2557.9 mb_per_s=502.9 p50_us=29495.7 p95_us=129834.6 p99_us=179136.2 max_us=205757.7 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.701 batches=2768 creates=2834432 creates_per_s=1666302 batches_per_s=1627.2 mb_per_s=319.9 p50_us=42088.2 p95_us=143786.0 p99_us=323967.9 max_us=569837.9 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=3 new_leader=1 old_term=1 new_term=2 failover_ms=213.63 max_retry_ms=217.68 acked=19680 retries=400 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=1 new_leader=2 old_term=1 new_term=2 failover_ms=186.80 max_retry_ms=192.12 acked=16768 retries=348 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=2 failover_ms=151.88 max_retry_ms=157.16 acked=20480 retries=284 duplicates=0 losses=0 quorum_match=true
```

### Observations from This Run

1. **Async WAL group commit (`src/raft/wal.rs`):**
   - On 1-shard `wal-fdatasync` (`B=1024`, `c=8`), the dedicated coalescing WAL writer thread amortized **659–730** committed batches into **186–203** leader `fdatasync` calls (**3.54–3.71** batches per sync), sustaining **447.2k–492.3k creates/s** (median **490.6k/s**, `p50 = 14.73–17.28 ms`, `p99 = 39.69–47.31 ms`).
2. **Multi-shard throughput and shared-host spread (`mem` vs `wal-write`, 16 shards / 48 live nodes):**
   - In the same invocation, 16-shard `mem` ranged **1.22M–2.44M creates/s** (median **1.35M/s**) and 16-shard `wal-write` ranged **1.67M–2.62M creates/s** (median **2.39M/s**). Because the 48-node runs executed on a shared WSL2 host with concurrent CPU/disk contention, the trial-to-trial spread overlaps between `mem` and `wal-write`, so no fine-grained gap between those two modes is claimed from this run; both scale past 1.2M–2.6M creates/s across 16 shards.
3. **Leader-kill failover (`wal-fdatasync`):**
   - Across all 3 trials, hard-killing the live leader under active client writes elected a new leader in **151.88–213.63 ms** (median **186.80 ms**, max client retry latency **157.16–217.68 ms**) with `duplicates=0`, `losses=0`, and `quorum_match=true`.
4. **Historical note (non-comparative):**
   - The earlier consensus-engine selection between custom Raft and `openraft` was recorded separately in [`eval/m5-consensus/BENCHMARKS.md`](eval/m5-consensus/BENCHMARKS.md) on another day and is not directly compared against the measurements above.
5. **What was not measured on this host:**
   - Cross-host / cross-AZ WAN RTT (all 3–48 nodes ran on loopback `127.0.0.1`).
   - Bare-metal Linux NVMe `fdatasync` latency (WSL2 virtualized `ext4` exhibits multi-millisecond `fdatasync` jitter and shared-host CPU variance).
   - Native `arm64` Linux execution.

---

## Multi-Host Mode: 3-Process Loopback Verification

`bench_raft` can run as one process per machine. Each process serves one replica of every shard, and a process given `RVISOR_RAFT_PEERS` drives, with or without serving a node itself. For each trial the driver sets up the clusters over a small length-prefixed TCP protocol. First, prepare: each node binds its Raft listeners on its own IP with port 0 and reports the ports. Then, start: each node spawns its replicas with the full peer list. The driver sends the same create batches to the shard leaders over TCP. For failover it asks the leader's process to hard-kill its replica with `ReplicatedShardLog::kill`, the same call the in-process run makes; this is not a process or machine crash. A node-only process exits 0 once the driver says the run is done. It exits 1 if the driver's session ends before that (including when the driver dies), if no driver connects within 30 minutes, or if a connection sits idle for 5 minutes. The driver reaches every node (up to 20 minutes in total) before it greets any of them, so the nodes can start in any order and at different times (after commit `d40b9f3`; see the round-2 review on PR 266). The in-process and multi-host runs share the trial code through a backend trait, so the output lines have the same shape.

### Commands

One per machine; addresses come only from the environment. `RVISOR_DATA_DIR` holds the WALs, so the `wal-fdatasync` trials `fdatasync` files there.

```sh
# nodes 1, 2, 3 (one machine each)
RVISOR_NODE_ID=<n> RVISOR_LISTEN=<ip_n>:<port> RVISOR_DATA_DIR=<dir> \
  cargo run --release -p rvisor-infra-log --example bench_raft
# driver: a 4th machine, or add it to node 1's command
RVISOR_RAFT_PEERS=1=<ip1>:<port>,2=<ip2>:<port>,3=<ip3>:<port> \
  cargo run --release -p rvisor-infra-log --example bench_raft
```

The same shape on 127.0.0.1, with free ports picked by the launcher (node 1 also drives):

```sh
crates/rvisor-infra-log/examples/bench_raft/loopback.sh
```

`LATE_NODE_S=330 crates/rvisor-infra-log/examples/bench_raft/loopback.sh` starts node 3 330 s late. This checks the start-order fix: run once at its commit, exit 0 with all nodes exiting 0. With the driver-only process and nodes 2-3 started 330 s after node 1, every process also exited 0. Before the fix, node 1 exited 1 and the driver 101.

### How the multi-host numbers differ from the in-process ones

- Every append crosses one more TCP hop, from the driver to the leader's process.
- The driver prints a ping RTT line per node first.
- **`failover_ms` has a bias of a few RTTs.** The 4 failover clients and the main thread's `wait_for_leader` share one status connection per node (`Mutex<Conn>` in `remote.rs`). Each retry polls 3 nodes, and a poll can queue behind the other clients' polls before it sees the new leader. On a real network this is a few RTTs, small next to the 120-240 ms election timeout but not zero. The in-process run reads atomics and has no such delay.
- Not established: whether the extra hop and status polling change the number of batches acked in the failover window. On this host `acked` varied more between runs than between modes (multi-host 13184/10560/5664 in the first recorded run and 16000/16768/16672 below; in-process 4832/6368/5792 and 10176/8288/7520).
- When the driver shares a machine with node 1, the driver's threads (up to 128 appenders in the 16-shard trials) compete with node 1's replicas for CPU. On a small machine, a separate driver machine avoids that skew.

### Environment & Metadata

- **Commit:** `11ca5ef4ed766f426275323eb13f3131f92e71cc` (`11ca5ef`, branch `control-raft-multihost`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, `ext4` on a virtualised disk. **Loopback only:** all 3 node processes and the driver on one host, data dirs under `/tmp` on that `ext4`.
- **Host load:** shared with other agents' builds; 1-minute load average 59.2 before and 62.4 after the pair of runs (32 hardware threads).
- **Invocations:** `target/release/examples/bench_raft` (in-process, exit 0, 30.2 s wall), then `crates/rvisor-infra-log/examples/bench_raft/loopback.sh` (exit 0, 37.7 s wall; all 3 nodes exited 0), back to back at the same commit.

### Raw Output: loopback, 3 processes

stdout and stderr together, verbatim. The `bench node` lines are stderr. Before them, the launcher's `cargo build` printed the workspace's manifest warnings and `Finished`; those lines are omitted here.

```text
bench node 2 ready
bench node 3 ready
bench node 1 ready
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
mode=multi-host nodes=3
[node=1] RTT pings=1000 p50_us=112.7 p99_us=167.0 max_us=276.9
[node=2] RTT pings=1000 p50_us=115.0 p99_us=169.6 max_us=491.0
[node=3] RTT pings=1000 p50_us=119.7 p99_us=189.6 max_us=284.9
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.501 batches=116 creates=118784 creates_per_s=79158 batches_per_s=77.3 mb_per_s=15.2 p50_us=19739.5 p95_us=88417.5 p99_us=103122.1 max_us=103347.1 leader_syncs=36
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.530 batches=440 creates=450560 creates_per_s=294391 batches_per_s=287.5 mb_per_s=56.5 p50_us=15806.9 p95_us=81245.7 p99_us=250776.2 max_us=377830.6 leader_syncs=127
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.535 batches=544 creates=557056 creates_per_s=362929 batches_per_s=354.4 mb_per_s=69.7 p50_us=20125.4 p95_us=39828.7 p99_us=65748.1 max_us=74166.5 leader_syncs=153
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.792 batches=1784 creates=1826816 creates_per_s=1019170 batches_per_s=995.3 mb_per_s=195.7 p50_us=85436.6 p95_us=290849.4 p99_us=395432.9 max_us=821121.9 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.721 batches=2250 creates=2304000 creates_per_s=1338592 batches_per_s=1307.2 mb_per_s=257.0 p50_us=65905.4 p95_us=235604.4 p99_us=355257.0 max_us=553975.2 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.938 batches=1960 creates=2007040 creates_per_s=1035614 batches_per_s=1011.3 mb_per_s=198.8 p50_us=58854.5 p95_us=270231.0 p99_us=504857.6 max_us=629515.3 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.687 batches=1765 creates=1807360 creates_per_s=1071346 batches_per_s=1046.2 mb_per_s=205.7 p50_us=91055.0 p95_us=276396.3 p99_us=375639.1 max_us=454762.6 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.764 batches=2523 creates=2583552 creates_per_s=1464541 batches_per_s=1430.2 mb_per_s=281.2 p50_us=55472.0 p95_us=202214.5 p99_us=364287.4 max_us=716465.8 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.815 batches=2911 creates=2980864 creates_per_s=1642701 batches_per_s=1604.2 mb_per_s=315.4 p50_us=42570.6 p95_us=207000.9 p99_us=325468.5 max_us=480015.2 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=220.23 max_retry_ms=226.83 acked=16000 retries=349 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=3 new_leader=2 old_term=1 new_term=2 failover_ms=191.05 max_retry_ms=195.03 acked=16768 retries=304 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=138.06 max_retry_ms=144.84 acked=16672 retries=216 duplicates=0 losses=0 quorum_match=true
bench node 2 done
bench node 3 done
```

### Raw Output: in-process, same commit, immediately before

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.506 batches=206 creates=210944 creates_per_s=140054 batches_per_s=136.8 mb_per_s=26.9 p50_us=24118.6 p95_us=45284.8 p99_us=48012.4 max_us=57927.2 leader_syncs=70
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.541 batches=275 creates=281600 creates_per_s=182746 batches_per_s=178.5 mb_per_s=35.1 p50_us=42854.6 p95_us=76914.5 p99_us=82754.8 max_us=83882.2 leader_syncs=73
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.548 batches=280 creates=286720 creates_per_s=185274 batches_per_s=180.9 mb_per_s=35.6 p50_us=43310.2 p95_us=67315.1 p99_us=110879.2 max_us=111046.0 leader_syncs=76
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.571 batches=3112 creates=3186688 creates_per_s=2028673 batches_per_s=1981.1 mb_per_s=389.5 p50_us=44373.2 p95_us=140127.4 p99_us=217903.7 max_us=236449.9 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.567 batches=2115 creates=2165760 creates_per_s=1382343 batches_per_s=1349.9 mb_per_s=265.4 p50_us=20435.9 p95_us=170133.1 p99_us=304982.3 max_us=604685.7 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.741 batches=2517 creates=2577408 creates_per_s=1480441 batches_per_s=1445.7 mb_per_s=284.2 p50_us=21563.6 p95_us=148672.7 p99_us=234892.0 max_us=372370.8 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.798 batches=1739 creates=1780736 creates_per_s=990357 batches_per_s=967.1 mb_per_s=190.1 p50_us=48395.0 p95_us=214094.2 p99_us=310772.5 max_us=470946.6 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.661 batches=2175 creates=2227200 creates_per_s=1340703 batches_per_s=1309.3 mb_per_s=257.4 p50_us=52358.8 p95_us=210263.6 p99_us=311754.4 max_us=406580.3 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.634 batches=2111 creates=2161664 creates_per_s=1323116 batches_per_s=1292.1 mb_per_s=254.0 p50_us=51158.7 p95_us=208918.8 p99_us=356026.7 max_us=534121.4 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=253.10 max_retry_ms=256.25 acked=10176 retries=452 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=3 new_leader=1 old_term=1 new_term=2 failover_ms=266.10 max_retry_ms=271.12 acked=8288 retries=463 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=1 new_leader=2 old_term=1 new_term=2 failover_ms=143.22 max_retry_ms=157.35 acked=7520 retries=264 duplicates=0 losses=0 quorum_match=true
```

### What This Run Shows

- The 3-process shape works by the documented command. All 12 trials ran, every failover trial had `duplicates=0 losses=0 quorum_match=true`, and the nodes exited 0 on their own. Separately, with SIGKILL on a driver-only process mid-run, all 3 nodes exited 1 and removed their trial dirs.
- Nothing is decided from these numbers. The host was loaded (load average around 60), and trial-to-trial spread within each mode is wider than any gap between the modes.
- Not measured here: real network RTT, real NVMe `fdatasync`, or CPUs on separate machines. That is the rented run requested in issue 267.

---

## Multi-Host Run: 3 Rented x86-64 Machines, Local NVMe (issue 267)

Run by the orchestrator on rented machines (issue 267). These are the first control-swath replication numbers across separate machines and on real NVMe.

### Environment & Metadata

- **Commit:** `d40b9f3ca5df6aeb99b7b3625a1e512bed5f0272` (`d40b9f3`, branch `control-raft-multihost`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`. **Build profile:** `--release`.
- **Machines:** three rented x86-64 virtual machines, each with 4 vCPUs (Intel Xeon Platinum 8375C @ 2.90 GHz, 2 cores x 2 threads), 16 GiB RAM and a 220.7 GiB local NVMe SSD (instance storage, not a network volume). The NVMe disk was freshly formatted `ext4` and mounted `rw,noatime`; the checkout, `target/` and `RVISOR_DATA_DIR` were all on it. Ubuntu 24.04.5, Linux 7.0. Nothing else ran on them.
- **Network:** one zone, one private subnet, no placement group. The driver's ping RTT to the other two nodes was p50 141.7-200.5 us; node 1's RTT line is loopback, because the driver ran on node 1.
- **Shape:** each machine served one node. Node 1 also drove the run (the original request; the corrected request moves the driver to a 4th machine). Afterwards, node 1 ran the in-process `bench_raft` and `bench_log` with `TMPDIR` on the NVMe disk.
- **Exit status:** multi-host driver 0, in-process 0, `bench_log` 0. Nodes 2 and 3 printed `bench node N ready` and `bench node N done` and exited 0.

### Summary (3 trials each, same session)

The two columns use different resources. Multi-host spreads one replica of each shard over 3 machines (12 vCPU and 3 disks in total). In-process puts all 3 replicas, the driver and every WAL on node 1 alone (4 vCPU, 1 disk). So this table shows what separate machines buy; it does not compare two implementations.

| Scenario | Multi-host, 3 machines (min-max, median) | In-process, node 1 only (min-max, median) |
|---|---:|---:|
| 1-shard `wal-fdatasync`, `B=1024`, `c=8` | **886,376-894,159** creates/s (med 888,556; p50 8.49-8.71 ms, p99 42.93-44.70 ms) | 274,426-513,018 creates/s (med 280,366; p50 9.67-32.13 ms, p99 37.18-39.76 ms) |
| 16-shard `mem`, `B=1024`, `c=8` | **3,522,380-3,817,122** creates/s (med 3,633,020) | 807,041-1,021,151 creates/s (med 956,359) |
| 16-shard `wal-write`, `B=1024`, `c=8` | **2,890,392-2,948,254** creates/s (med 2,921,496) | 742,746-792,493 creates/s (med 786,934) |
| 3-node leader-kill failover (`wal-fdatasync`) | 156.13-211.08 ms (med 172.75), 0 dup / 0 loss, `quorum_match=true` | 134.37-173.40 ms (med 152.86), 0 dup / 0 loss, `quorum_match=true` |
| `bench_log` WAL group commit `B=1` (single node, node 1 NVMe) | - | 9,096 ops/s, **109.9 us per `fdatasync`** |

### Observations

1. **One shard over three machines sustained 886k-894k durable creates/s** (p50 8.5-8.7 ms, 331-340 leader `fdatasync`s per 1.5 s trial, under 1% spread). Inference, not measured: the network and the NVMe disk are probably not what limits this. At `c=8` the clients are latency-bound (8 / 868 batches/s is about 9.2 ms), and that is about 40x one 0.14-0.20 ms RTT plus one `B=1024` group-commit sync (0.69 ms in `bench_log`). What sets the 8.5 ms was not identified. Candidates are node 1's CPU, which it shares with the driver, and where the leader sat; the output does not show the throughput trials' leader.
2. **The 16-shard trials reach 0.74M-1.02M creates/s in-process on one machine, against 2.89M-3.82M across three.** The in-process run is probably CPU-bound: 48 replicas and 128 appender threads share 4 vCPUs. Neither CPU utilisation nor a profile was taken.
3. **Failover:** the multi-host range (156-211 ms) and the in-process range (134-173 ms) overlap, so no difference is claimed. Both sit inside the 120-240 ms election timeout. The multi-host `failover_ms` also carries the few-RTT status-poll bias noted above. In all 6 trials, `duplicates=0 losses=0 quorum_match=true`. Unlike loopback, this run shows a gap in `acked`: 99,488-100,352 multi-host against 173,856-184,640 in-process, tight within each mode. The cause is not established (candidates: the extra TCP hop and the status polls).
4. **Local NVMe `fdatasync` costs about 110 us** (`bench_log`, `B=1`), and the WAL scales to 1.49M ops/s at `B=1024`. These are single-node numbers from one run on one machine.
5. **Decided:** nothing among alternatives; no mechanism changed. These numbers partly answer the earlier "not measured" entries: replication across hosts in one zone, and `fdatasync` on a VM's local instance NVMe, are now measured on x86-64. Cross-zone RTT and bare-metal NVMe are still unmeasured.
6. **Not measured:** arm64, bare metal, the driver on a separate machine (the corrected request in issue 267), cross-zone RTT, and the membership join benchmark.

### Raw Output: multi-host driver (node 1)

Program output, verbatim. Before this point, node 1's log has the hardware probe (`lscpu`, `lsblk`, `findmnt`) and the `cargo` build and manifest-warning lines; those are summarised above rather than copied.

```text
bench node 1 ready
waiting for bench node 2
waiting for bench node 3
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
mode=multi-host nodes=3
[node=1] RTT pings=1000 p50_us=20.1 p99_us=30.2 max_us=38.5
[node=2] RTT pings=1000 p50_us=200.5 p99_us=224.4 max_us=250.3
[node=3] RTT pings=1000 p50_us=141.7 p99_us=169.0 max_us=347.9
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.505 batches=1306 creates=1337344 creates_per_s=888556 batches_per_s=867.7 mb_per_s=170.6 p50_us=8491.4 p95_us=9706.3 p99_us=44697.3 max_us=81796.7 leader_syncs=340
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.509 batches=1306 creates=1337344 creates_per_s=886376 batches_per_s=865.6 mb_per_s=170.2 p50_us=8707.5 p95_us=9530.1 p99_us=42929.9 max_us=82255.1 leader_syncs=331
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.508 batches=1317 creates=1348608 creates_per_s=894159 batches_per_s=873.2 mb_per_s=171.7 p50_us=8712.7 p95_us=10007.3 p99_us=43425.4 max_us=45248.1 leader_syncs=337
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.607 batches=5527 creates=5659648 creates_per_s=3522380 batches_per_s=3439.8 mb_per_s=676.3 p50_us=31364.5 p95_us=77010.8 p99_us=106201.6 max_us=180668.2 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.614 batches=5727 creates=5864448 creates_per_s=3633020 batches_per_s=3547.9 mb_per_s=697.5 p50_us=30587.5 p95_us=68161.1 p99_us=96740.4 max_us=147572.4 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.564 batches=5831 creates=5970944 creates_per_s=3817122 batches_per_s=3727.7 mb_per_s=732.9 p50_us=30211.3 p95_us=66943.0 p99_us=109828.7 max_us=176285.6 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.629 batches=4691 creates=4803584 creates_per_s=2948254 batches_per_s=2879.2 mb_per_s=566.1 p50_us=38420.9 p95_us=88212.4 p99_us=132769.2 max_us=217351.1 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.656 batches=4725 creates=4838400 creates_per_s=2921496 batches_per_s=2853.0 mb_per_s=560.9 p50_us=36727.2 p95_us=94831.8 p99_us=133063.6 max_us=221039.1 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.651 batches=4661 creates=4772864 creates_per_s=2890392 batches_per_s=2822.6 mb_per_s=555.0 p50_us=37109.3 p95_us=87915.7 p99_us=116560.8 max_us=157708.6 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=3 new_leader=1 old_term=1 new_term=2 failover_ms=156.13 max_retry_ms=159.09 acked=99488 retries=254 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=211.08 max_retry_ms=211.89 acked=100032 retries=340 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=2 failover_ms=172.75 max_retry_ms=173.72 acked=100352 retries=280 duplicates=0 losses=0 quorum_match=true
```

### Raw Output: in-process `bench_raft` on node 1, same session

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.531 batches=767 creates=785408 creates_per_s=513018 batches_per_s=501.0 mb_per_s=98.5 p50_us=9669.9 p95_us=32739.4 p99_us=37182.9 max_us=48282.3 leader_syncs=214
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.527 batches=418 creates=428032 creates_per_s=280366 batches_per_s=273.8 mb_per_s=53.8 p50_us=32127.7 p95_us=33417.0 p99_us=38631.0 max_us=42369.5 leader_syncs=114
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.522 batches=408 creates=417792 creates_per_s=274426 batches_per_s=268.0 mb_per_s=52.7 p50_us=32118.5 p95_us=33016.8 p99_us=39764.1 max_us=40443.3 leader_syncs=109
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.709 batches=1347 creates=1379328 creates_per_s=807041 batches_per_s=788.1 mb_per_s=155.0 p50_us=75560.1 p95_us=248445.3 p99_us=384655.3 max_us=422046.5 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.580 batches=1476 creates=1511424 creates_per_s=956359 batches_per_s=933.9 mb_per_s=183.6 p50_us=69497.7 p95_us=209728.4 p99_us=407196.5 max_us=515019.0 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.590 batches=1586 creates=1624064 creates_per_s=1021151 batches_per_s=997.2 mb_per_s=196.1 p50_us=69938.6 p95_us=188063.9 p99_us=275352.7 max_us=343682.4 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.566 batches=1212 creates=1241088 creates_per_s=792493 batches_per_s=773.9 mb_per_s=152.2 p50_us=84359.0 p95_us=223799.6 p99_us=354018.8 max_us=458734.6 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.675 batches=1287 creates=1317888 creates_per_s=786934 batches_per_s=768.5 mb_per_s=151.1 p50_us=98642.3 p95_us=254527.8 p99_us=421196.9 max_us=483509.1 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.649 batches=1196 creates=1224704 creates_per_s=742746 batches_per_s=725.3 mb_per_s=142.6 p50_us=103597.0 p95_us=284892.4 p99_us=392376.7 max_us=487058.6 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=1 new_leader=2 old_term=1 new_term=2 failover_ms=173.40 max_retry_ms=174.48 acked=184640 retries=336 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=3 new_leader=2 old_term=1 new_term=2 failover_ms=152.86 max_retry_ms=154.24 acked=183616 retries=296 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=3 new_leader=1 old_term=1 new_term=2 failover_ms=134.37 max_retry_ms=134.97 acked=173856 retries=260 duplicates=0 losses=0 quorum_match=true
```

### Raw Output: `bench_log` on node 1, same session

```text
=== rvisor-infra-log release benchmarks ===
in-memory create:                 3163533 ops/s  ( 316.1 ns/op, N=200000)
in-memory create dedup hit:      25949986 ops/s  (  38.5 ns/op, N=500000)
in-memory full lifecycle (3x):    8408746 rec/s  ( 118.9 ns/rec,    2802915 jobs/s, N=100000)
WAL buffered (no fsync):          2185093 ops/s  ( 457.6 ns/op, N=200000)
WAL group-commit (B=   1):           9096 ops/s  (  109.9 us/sync, N=200)
WAL group-commit (B=  16):         112440 ops/s  (  142.3 us/sync, N=3200)
WAL group-commit (B=  64):         344198 ops/s  (  185.9 us/sync, N=12800)
WAL group-commit (B= 256):         914044 ops/s  (  280.1 us/sync, N=51200)
WAL group-commit (B=1024):        1492038 ops/s  (  686.3 us/sync, N=102400)
WAL group-commit (B=4096):        1653639 ops/s  ( 2477.0 us/sync, N=204800)
lookup (N=  1000): ShardLog(Fast+compact)=  4.3 ns  |  std::RandomState=  9.3 ns  |  Fast+fat_entry=  3.2 ns
lookup (N= 10000): ShardLog(Fast+compact)=  2.9 ns  |  std::RandomState= 10.5 ns  |  Fast+fat_entry=  4.8 ns
lookup (N=100000): ShardLog(Fast+compact)=  6.7 ns  |  std::RandomState= 19.4 ns  |  Fast+fat_entry= 11.2 ns
RPC AppendCreate encode+decode:   4274095 ops/s  ( 234.0 ns/op, N=500000)
RPC CreateReply encode+decode:    6831364 ops/s  ( 146.4 ns/op, N=500000)
```
