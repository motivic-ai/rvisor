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

---

## Issue 301: heartbeat replies off the follower's fsync path, and the leader lease

### What changed and what is measured

- **`eb43014`**: a follower answers an `AppendEntries` that writes nothing (heartbeat, ReadIndex probe, resend) at once, with `match_index` capped at its persisted index; an append that writes entries is still acknowledged only once synced. Before it, every reply waited for the follower's pending WAL sync, so a sync stall longer than `check_quorum_timeout_ms` (480 ms) deposed a healthy leader.
- **`02f90cd`**: leader lease (`ReplicatedLog::has_lease`). Measured: the cost of a lease check against a ReadIndex round, same trial.
- Before/after for the reply change: `e6381d2` (main plus the `OutcomeUnknown` commit, old reply rule) against `eb43014`, back to back, alternating A B A B, one binary per commit built from the same tree with only `crates/rvisor-infra-log/src` switched.

### Commands

```sh
# replication cells, leader changes: rvisor-infra-data's 3-node Raft bench (the one issue 301 reported)
cargo test --release -p rvisor-infra-data --test replication_bench -- --ignored --nocapture --test-threads=1
# rvisor-infra-log's own replication, failover and (at 02f90cd) read cells
cargo run --release -p rvisor-infra-log --example bench_raft
```

### Environment & Metadata

- **Commits:** `e6381d2` (before) and `eb43014` (after) for the reply change; `02f90cd` for the read cell. Branch `control-raft-followups`.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`; `--release`.
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, `ext4` on a virtualised disk shared with other agents' builds; WALs under `/tmp` on it.
- **Host load:** 1-minute load average 80-176 during the runs (32 hardware threads); exact values per run below.
- **Order and exit status:** `bench_raft` e6381d2 (exit 0, 71.9 s), eb43014 (exit 0), e6381d2 (exit 101: `shard leader` panic at the start of the third 16-shard `mem` trial, no leader at that instant at load 170; the bench now waits for one), eb43014 (exit 0); then `replication_bench` e6381d2, eb43014, e6381d2, eb43014 (all exit 0, 62.9-69.6 s); then `bench_raft` 02f90cd (exit 0, 72.5 s).

### Summary: leader changes under fdatasync (`replication_bench`, Raft write cells)

12 write cells per run (2 ops x 1/16 clients x 3 trials), 24 per commit.

| Commit | Cells with redirects | Redirects per affected cell | Errors | Write ops/s range (all cells) |
|---|---:|---|---:|---|
| `e6381d2` (old reply rule) | 3 of 24 | 2586 (CounterAdd 16), 20 (RingAppend 1), 1634 (RingAppend 16) | 60 | 88-2406 |
| `eb43014` (heartbeats off the fsync path) | 0 of 24 | - | 0 | 75-1988 |

`bench_raft`'s own `wal-fdatasync` cells (1-shard, `B=1024 c=8` and `B=1 c=16`) showed `leader_changes=0` at every commit in every trial, so they neither show the problem nor its absence. Its 16-shard (48-node) cells changed leader at both commits (`leader_changes` 6-45 before, 0-17 after) including the `mem` cells that never touch a disk: that is CPU starvation on this host, not the reply rule.

### Summary: leader reads (`bench_raft` at `02f90cd`, 3 nodes, in-memory, 16 readers on the leader)

| Trial | ReadIndex reads/s (p50 / p99 us) | Lease-check reads/s (p50 / p99 us) | Fallbacks to ReadIndex |
|---|---:|---:|---:|
| 1 | 31,874 (444 / 1,768) | 172,364,620 (0.05 / 0.06) | 0 |
| 2 | 27,452 (586 / 971) | 213,216,494 (0.04 / 0.05) | 0 |
| 3 | 26,937 (594 / 964) | 174,302,574 (0.05 / 0.06) | 0 |

The lease read is an atomic load and a clock read; `applied_index()` stands in for the local state read in both modes, so this is the gate's cost, not a service's read path.

### What was decided

- The reply change stays. On this host the old rule lost leadership in 3 of 24 fsync write cells (20-2586 redirects in the affected cells, the shape issue 301 reported), the new one in none of 24. With 24 cells each that is suggestive, not statistically settled; the mechanism is shown by the DST tests (`dst_stalled_follower_disks_do_not_depose_leader` fails on the old rule). Throughput: the before and after ranges overlap, so nothing is claimed about it.
- The lease stays, opt-in (`RaftConfig::lease_reads`, off by default; the read cell turns it on). The figure above is the cost of the gate alone (172-213M against 27-32k reads/s) and is not the reason for it: what a service gains depends on its own read path (issue 301 reports 24.7-25.8k ops/s ReadIndex reads against 196-580k leader-local reads in `rvisor-infra-data`). The read cell ran at `02f90cd`, before lease reads became opt-in.
- Not measured: real NVMe `fdatasync`, separate machines, the lease under a real network partition outside the tests.

### Raw Output: `replication_bench`

stdout and stderr together, verbatim; the `bench op failed` lines are the bench's stderr.

<details><summary>run 1, e6381d2</summary>

```text

running 1 test
test bench_3node_raft ... trial=1 op=CounterAdd clients=1 ops/s=259 p50_us=3361 p99_us=10042 redirects=0 errors=0
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
trial=1 op=CounterAdd clients=16 ops/s=500 p50_us=7734 p99_us=1377165 redirects=2586 errors=16
trial=1 op=RingAppend clients=1 ops/s=243 p50_us=3460 p99_us=10137 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=2283 p50_us=5889 p99_us=25820 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=4154 p50_us=181 p99_us=1925 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=17248 p50_us=740 p99_us=5805 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=16449 p50_us=21 p99_us=184 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=316378 p50_us=20 p99_us=293 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=173 p50_us=5279 p99_us=16053 redirects=0 errors=0
trial=2 op=CounterAdd clients=16 ops/s=2406 p50_us=5716 p99_us=16654 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=190 p50_us=4040 p99_us=19952 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=821 p50_us=14454 p99_us=66430 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=4207 p50_us=154 p99_us=2979 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=17979 p50_us=679 p99_us=4938 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=45313 p50_us=18 p99_us=92 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=300524 p50_us=19 p99_us=308 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=271 p50_us=2855 p99_us=12418 redirects=0 errors=0
trial=3 op=CounterAdd clients=16 ops/s=1244 p50_us=7575 p99_us=43182 redirects=0 errors=0
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
trial=3 op=RingAppend clients=1 ops/s=113 p50_us=5646 p99_us=15258 redirects=20 errors=1
trial=3 op=RingAppend clients=16 ops/s=1387 p50_us=8792 p99_us=52542 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=4023 p50_us=173 p99_us=2288 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=21655 p50_us=566 p99_us=5036 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=42704 p50_us=18 p99_us=121 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=393287 p50_us=19 p99_us=182 redirects=0 errors=0

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 173-271 | 2855-5279 | 10042-16053 | 0 |
| CounterAdd | 16 | 500-2406 | 5716-7734 | 16654-1377165 | 16 |
| RingAppend | 1 | 113-243 | 3460-5646 | 10137-19952 | 1 |
| RingAppend | 16 | 821-2283 | 5889-14454 | 25820-66430 | 0 |
| CounterGet | 1 | 4023-4207 | 154-181 | 1925-2979 | 0 |
| CounterGet | 16 | 17248-21655 | 566-740 | 4938-5805 | 0 |
| CounterGetStale | 1 | 16449-45313 | 18-21 | 92-184 | 0 |
| CounterGetStale | 16 | 300524-393287 | 19-20 | 182-308 | 0 |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 62.88s

wall=62.89s exit=0
```

</details>

<details><summary>run 1, eb43014</summary>

```text

running 1 test
test bench_3node_raft ... trial=1 op=CounterAdd clients=1 ops/s=210 p50_us=3516 p99_us=12013 redirects=0 errors=0
trial=1 op=CounterAdd clients=16 ops/s=1988 p50_us=6889 p99_us=20080 redirects=0 errors=0
trial=1 op=RingAppend clients=1 ops/s=258 p50_us=3398 p99_us=9814 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=1331 p50_us=10519 p99_us=32047 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=3389 p50_us=150 p99_us=4245 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=12172 p50_us=797 p99_us=9200 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=33434 p50_us=18 p99_us=112 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=161720 p50_us=24 p99_us=1759 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=87 p50_us=7946 p99_us=75368 redirects=0 errors=0
trial=2 op=CounterAdd clients=16 ops/s=709 p50_us=17455 p99_us=107235 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=117 p50_us=7844 p99_us=28108 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=1052 p50_us=13127 p99_us=44610 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=2492 p50_us=167 p99_us=5302 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=12168 p50_us=768 p99_us=8873 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=45475 p50_us=17 p99_us=75 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=92383 p50_us=41 p99_us=3760 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=98 p50_us=8008 p99_us=46985 redirects=0 errors=0
trial=3 op=CounterAdd clients=16 ops/s=1050 p50_us=14906 p99_us=38209 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=105 p50_us=7966 p99_us=39214 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=824 p50_us=16204 p99_us=82949 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=4416 p50_us=160 p99_us=2469 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=15655 p50_us=769 p99_us=6000 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=45949 p50_us=17 p99_us=58 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=192548 p50_us=26 p99_us=1111 redirects=0 errors=0

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 87-210 | 3516-8008 | 12013-75368 | 0 |
| CounterAdd | 16 | 709-1988 | 6889-17455 | 20080-107235 | 0 |
| RingAppend | 1 | 105-258 | 3398-7966 | 9814-39214 | 0 |
| RingAppend | 16 | 824-1331 | 10519-16204 | 32047-82949 | 0 |
| CounterGet | 1 | 2492-4416 | 150-167 | 2469-5302 | 0 |
| CounterGet | 16 | 12168-15655 | 768-797 | 6000-9200 | 0 |
| CounterGetStale | 1 | 33434-45949 | 17-18 | 58-112 | 0 |
| CounterGetStale | 16 | 92383-192548 | 24-41 | 1111-3760 | 0 |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 69.60s

wall=69.60s exit=0
```

</details>

<details><summary>run 2, e6381d2</summary>

```text

running 1 test
test bench_3node_raft ... trial=1 op=CounterAdd clients=1 ops/s=114 p50_us=7985 p99_us=27456 redirects=0 errors=0
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
trial=1 op=CounterAdd clients=16 ops/s=346 p50_us=11958 p99_us=672543 redirects=0 errors=16
trial=1 op=RingAppend clients=1 ops/s=103 p50_us=8031 p99_us=36204 redirects=0 errors=0
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: proposal outcome unknown: appended, then leadership was lost (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
bench op failed: timeout: proposal outcome unknown: not leader (term=1, hint=None)
trial=1 op=RingAppend clients=16 ops/s=248 p50_us=16197 p99_us=953123 redirects=1634 errors=27
trial=1 op=CounterGet clients=1 ops/s=5434 p50_us=155 p99_us=500 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=12769 p50_us=829 p99_us=7905 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=21641 p50_us=17 p99_us=195 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=120287 p50_us=25 p99_us=3409 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=103 p50_us=8077 p99_us=50562 redirects=0 errors=0
trial=2 op=CounterAdd clients=16 ops/s=1127 p50_us=15085 p99_us=28186 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=138 p50_us=6979 p99_us=16411 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=1088 p50_us=13956 p99_us=41131 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=4207 p50_us=166 p99_us=2844 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=6153 p50_us=1029 p99_us=26959 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=14756 p50_us=17 p99_us=1011 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=212690 p50_us=18 p99_us=707 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=88 p50_us=8084 p99_us=69240 redirects=0 errors=0
trial=3 op=CounterAdd clients=16 ops/s=533 p50_us=18031 p99_us=203428 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=105 p50_us=8072 p99_us=44795 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=1020 p50_us=15417 p99_us=38823 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=1529 p50_us=158 p99_us=8651 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=4815 p50_us=1039 p99_us=27491 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=14937 p50_us=17 p99_us=390 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=196110 p50_us=20 p99_us=351 redirects=0 errors=0

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 88-114 | 7985-8084 | 27456-69240 | 0 |
| CounterAdd | 16 | 346-1127 | 11958-18031 | 28186-672543 | 16 |
| RingAppend | 1 | 103-138 | 6979-8072 | 16411-44795 | 0 |
| RingAppend | 16 | 248-1088 | 13956-16197 | 38823-953123 | 27 |
| CounterGet | 1 | 1529-5434 | 155-166 | 500-8651 | 0 |
| CounterGet | 16 | 4815-12769 | 829-1039 | 7905-27491 | 0 |
| CounterGetStale | 1 | 14756-21641 | 17-17 | 195-1011 | 0 |
| CounterGetStale | 16 | 120287-212690 | 18-25 | 351-3409 | 0 |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 67.53s

wall=67.59s exit=0
```

</details>

<details><summary>run 2, eb43014</summary>

```text

running 1 test
test bench_3node_raft ... trial=1 op=CounterAdd clients=1 ops/s=75 p50_us=8082 p99_us=270749 redirects=0 errors=0
trial=1 op=CounterAdd clients=16 ops/s=657 p50_us=18530 p99_us=111639 redirects=0 errors=0
trial=1 op=RingAppend clients=1 ops/s=112 p50_us=7988 p99_us=26421 redirects=0 errors=0
trial=1 op=RingAppend clients=16 ops/s=770 p50_us=15180 p99_us=61464 redirects=0 errors=0
trial=1 op=CounterGet clients=1 ops/s=3562 p50_us=125 p99_us=4414 redirects=0 errors=0
trial=1 op=CounterGet clients=16 ops/s=11278 p50_us=775 p99_us=10867 redirects=0 errors=0
trial=1 op=CounterGetStale clients=1 ops/s=30855 p50_us=18 p99_us=141 redirects=0 errors=0
trial=1 op=CounterGetStale clients=16 ops/s=102128 p50_us=28 p99_us=3394 redirects=0 errors=0
trial=2 op=CounterAdd clients=1 ops/s=98 p50_us=8063 p99_us=56140 redirects=0 errors=0
trial=2 op=CounterAdd clients=16 ops/s=1105 p50_us=14460 p99_us=44343 redirects=0 errors=0
trial=2 op=RingAppend clients=1 ops/s=150 p50_us=5202 p99_us=19565 redirects=0 errors=0
trial=2 op=RingAppend clients=16 ops/s=1261 p50_us=12154 p99_us=25746 redirects=0 errors=0
trial=2 op=CounterGet clients=1 ops/s=4737 p50_us=161 p99_us=1642 redirects=0 errors=0
trial=2 op=CounterGet clients=16 ops/s=12030 p50_us=656 p99_us=12301 redirects=0 errors=0
trial=2 op=CounterGetStale clients=1 ops/s=26200 p50_us=18 p99_us=128 redirects=0 errors=0
trial=2 op=CounterGetStale clients=16 ops/s=253704 p50_us=18 p99_us=446 redirects=0 errors=0
trial=3 op=CounterAdd clients=1 ops/s=140 p50_us=6599 p99_us=30623 redirects=0 errors=0
trial=3 op=CounterAdd clients=16 ops/s=1159 p50_us=12422 p99_us=44454 redirects=0 errors=0
trial=3 op=RingAppend clients=1 ops/s=123 p50_us=7962 p99_us=52191 redirects=0 errors=0
trial=3 op=RingAppend clients=16 ops/s=1371 p50_us=10823 p99_us=39338 redirects=0 errors=0
trial=3 op=CounterGet clients=1 ops/s=3451 p50_us=168 p99_us=3948 redirects=0 errors=0
trial=3 op=CounterGet clients=16 ops/s=13970 p50_us=697 p99_us=7982 redirects=0 errors=0
trial=3 op=CounterGetStale clients=1 ops/s=30312 p50_us=18 p99_us=172 redirects=0 errors=0
trial=3 op=CounterGetStale clients=16 ops/s=246755 p50_us=20 p99_us=460 redirects=0 errors=0

| op | clients | ops/s (min-max) | p50 us (min-max) | p99 us (min-max) | errors |
|---|---:|---:|---:|---:|---:|
| CounterAdd | 1 | 75-140 | 6599-8082 | 30623-270749 | 0 |
| CounterAdd | 16 | 657-1159 | 12422-18530 | 44343-111639 | 0 |
| RingAppend | 1 | 112-150 | 5202-7988 | 19565-52191 | 0 |
| RingAppend | 16 | 770-1371 | 10823-15180 | 25746-61464 | 0 |
| CounterGet | 1 | 3451-4737 | 125-168 | 1642-4414 | 0 |
| CounterGet | 16 | 11278-13970 | 656-775 | 7982-12301 | 0 |
| CounterGetStale | 1 | 26200-30855 | 18-18 | 128-172 | 0 |
| CounterGetStale | 16 | 102128-253704 | 18-28 | 446-3394 | 0 |
ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 64.54s

wall=64.56s exit=0
```

</details>

### Raw Output: `bench_raft`

<details><summary>1-e6381d2</summary>

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.658 batches=298 creates=305152 creates_per_s=184025 batches_per_s=179.7 mb_per_s=35.3 p50_us=33565.2 p95_us=109694.8 p99_us=192821.1 max_us=295997.6 leader_syncs=73 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.582 batches=149 creates=152576 creates_per_s=96434 batches_per_s=94.2 mb_per_s=18.5 p50_us=80213.0 p95_us=158890.3 p99_us=192551.4 max_us=194750.7 leader_syncs=38 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.718 batches=145 creates=148480 creates_per_s=86444 batches_per_s=84.4 mb_per_s=16.6 p50_us=70781.2 p95_us=337990.4 p99_us=338740.7 max_us=338831.8 leader_syncs=37 leader_changes=0 errors=0
--- 1-shard (3 nodes) wal-fdatasync batch=1 conc=16 (3 trials x 5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.078 batches=1078 creates=1078 creates_per_s=212 batches_per_s=212.3 mb_per_s=0.0 p50_us=23777.3 p95_us=289776.9 p99_us=343869.4 max_us=417618.5 leader_syncs=110 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.028 batches=1617 creates=1617 creates_per_s=322 batches_per_s=321.6 mb_per_s=0.1 p50_us=20007.9 p95_us=163349.4 p99_us=364743.0 max_us=449471.1 leader_syncs=174 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.009 batches=3143 creates=3143 creates_per_s=627 batches_per_s=627.5 mb_per_s=0.1 p50_us=14192.2 p95_us=96108.4 p99_us=162662.3 max_us=187912.8 leader_syncs=262 leader_changes=0 errors=0
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.736 batches=366 creates=374784 creates_per_s=215875 batches_per_s=210.8 mb_per_s=41.4 p50_us=107673.3 p95_us=621383.2 p99_us=709324.0 max_us=912888.7 leader_syncs=0 leader_changes=14 errors=25593
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.806 batches=675 creates=691200 creates_per_s=382731 batches_per_s=373.8 mb_per_s=73.5 p50_us=135192.8 p95_us=346906.8 p99_us=446428.7 max_us=517942.2 leader_syncs=0 leader_changes=16 errors=24296
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.764 batches=790 creates=808960 creates_per_s=458672 batches_per_s=447.9 mb_per_s=88.1 p50_us=109375.8 p95_us=482076.8 p99_us=610269.7 max_us=778645.5 leader_syncs=0 leader_changes=14 errors=18703
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.622 batches=889 creates=910336 creates_per_s=561213 batches_per_s=548.1 mb_per_s=107.8 p50_us=149144.1 p95_us=412475.4 p99_us=541480.5 max_us=603925.6 leader_syncs=0 leader_changes=6 errors=8671
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=2.179 batches=849 creates=869376 creates_per_s=398943 batches_per_s=389.6 mb_per_s=76.6 p50_us=96692.5 p95_us=402658.7 p99_us=1277668.6 max_us=1281586.1 leader_syncs=0 leader_changes=45 errors=869
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.691 batches=615 creates=629760 creates_per_s=372512 batches_per_s=363.8 mb_per_s=71.5 p50_us=91703.6 p95_us=299020.3 p99_us=937483.2 max_us=950954.9 leader_syncs=0 leader_changes=45 errors=37026
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=209.57 max_retry_ms=216.50 acked=7424 retries=348 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=3 new_leader=1 old_term=1 new_term=2 failover_ms=189.43 max_retry_ms=194.05 acked=5696 retries=284 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=1 new_leader=2 old_term=1 new_term=2 failover_ms=175.48 max_retry_ms=189.32 acked=7872 retries=238 duplicates=0 losses=0 quorum_match=true
wall=71.89s exit=0
```

</details>

<details><summary>1-eb43014</summary>

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.586 batches=207 creates=211968 creates_per_s=133682 batches_per_s=130.5 mb_per_s=25.7 p50_us=56925.0 p95_us=104695.8 p99_us=118762.8 max_us=148979.0 leader_syncs=57 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.541 batches=403 creates=412672 creates_per_s=267838 batches_per_s=261.6 mb_per_s=51.4 p50_us=26651.7 p95_us=54981.8 p99_us=62640.5 max_us=69596.4 leader_syncs=111 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.509 batches=445 creates=455680 creates_per_s=301905 batches_per_s=294.8 mb_per_s=58.0 p50_us=23352.8 p95_us=50737.0 p99_us=74932.4 max_us=75272.7 leader_syncs=124 leader_changes=0 errors=0
--- 1-shard (3 nodes) wal-fdatasync batch=1 conc=16 (3 trials x 5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.012 batches=7582 creates=7582 creates_per_s=1513 batches_per_s=1512.8 mb_per_s=0.3 p50_us=9151.6 p95_us=19231.1 p99_us=55575.0 max_us=74182.8 leader_syncs=800 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.096 batches=5911 creates=5911 creates_per_s=1160 batches_per_s=1160.0 mb_per_s=0.2 p50_us=9910.6 p95_us=37270.2 p99_us=83547.2 max_us=119767.7 leader_syncs=611 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.085 batches=1483 creates=1483 creates_per_s=292 batches_per_s=291.6 mb_per_s=0.1 p50_us=15895.0 p95_us=204165.2 p99_us=389661.3 max_us=539209.5 leader_syncs=126 leader_changes=0 errors=0
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.585 batches=1152 creates=1179648 creates_per_s=744125 batches_per_s=726.7 mb_per_s=142.9 p50_us=49365.4 p95_us=172910.1 p99_us=247750.0 max_us=364380.3 leader_syncs=0 leader_changes=10 errors=60602
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.666 batches=1154 creates=1181696 creates_per_s=709452 batches_per_s=692.8 mb_per_s=136.2 p50_us=44572.2 p95_us=235771.8 p99_us=339547.8 max_us=442926.0 leader_syncs=0 leader_changes=16 errors=36390
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.908 batches=1087 creates=1113088 creates_per_s=583450 batches_per_s=569.8 mb_per_s=112.0 p50_us=47825.0 p95_us=207073.6 p99_us=402907.1 max_us=452658.5 leader_syncs=0 leader_changes=17 errors=41200
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=2.095 batches=929 creates=951296 creates_per_s=454069 batches_per_s=443.4 mb_per_s=87.2 p50_us=125701.6 p95_us=570472.5 p99_us=1085923.4 max_us=1168122.1 leader_syncs=0 leader_changes=6 errors=558
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.669 batches=1714 creates=1755136 creates_per_s=1051735 batches_per_s=1027.1 mb_per_s=201.9 p50_us=87098.2 p95_us=298086.3 p99_us=344350.9 max_us=553638.9 leader_syncs=0 leader_changes=0 errors=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=2.006 batches=1728 creates=1769472 creates_per_s=881932 batches_per_s=861.3 mb_per_s=169.3 p50_us=77326.4 p95_us=366053.4 p99_us=502197.2 max_us=553664.9 leader_syncs=0 leader_changes=6 errors=1151
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=2 failover_ms=193.55 max_retry_ms=217.22 acked=1664 retries=252 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=3 failover_ms=367.40 max_retry_ms=373.02 acked=3904 retries=553 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=1 new_leader=2 old_term=1 new_term=2 failover_ms=234.19 max_retry_ms=245.62 acked=5376 retries=408 duplicates=0 losses=0 quorum_match=true
wall=77.34s exit=0
```

</details>

<details><summary>2-e6381d2</summary>

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.579 batches=137 creates=140288 creates_per_s=88847 batches_per_s=86.8 mb_per_s=17.1 p50_us=86538.5 p95_us=153994.7 p99_us=170320.1 max_us=171028.0 leader_syncs=39 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.543 batches=166 creates=169984 creates_per_s=110174 batches_per_s=107.6 mb_per_s=21.2 p50_us=57447.1 p95_us=170774.1 p99_us=199966.8 max_us=204772.2 leader_syncs=46 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.532 batches=217 creates=222208 creates_per_s=145045 batches_per_s=141.6 mb_per_s=27.8 p50_us=48612.2 p95_us=131996.7 p99_us=134884.1 max_us=136046.3 leader_syncs=59 leader_changes=0 errors=0
--- 1-shard (3 nodes) wal-fdatasync batch=1 conc=16 (3 trials x 5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.045 batches=3892 creates=3892 creates_per_s=771 batches_per_s=771.5 mb_per_s=0.1 p50_us=15850.7 p95_us=49781.0 p99_us=78611.0 max_us=168060.2 leader_syncs=398 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.041 batches=3767 creates=3767 creates_per_s=747 batches_per_s=747.3 mb_per_s=0.1 p50_us=16247.2 p95_us=51956.3 p99_us=80154.9 max_us=131557.9 leader_syncs=387 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.019 batches=2399 creates=2399 creates_per_s=478 batches_per_s=478.0 mb_per_s=0.1 p50_us=23829.6 p95_us=100450.9 p99_us=133039.2 max_us=220634.5 leader_syncs=242 leader_changes=0 errors=0
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.579 batches=82 creates=83968 creates_per_s=53193 batches_per_s=51.9 mb_per_s=10.2 p50_us=151905.8 p95_us=658391.3 p99_us=730532.1 max_us=790503.4 leader_syncs=0 leader_changes=20 errors=48259
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=2.101 batches=389 creates=398336 creates_per_s=189638 batches_per_s=185.2 mb_per_s=36.4 p50_us=120584.9 p95_us=404253.9 p99_us=801058.0 max_us=859952.3 leader_syncs=0 leader_changes=20 errors=39887

thread 'main' (1428324) panicked at crates/rvisor-infra-log/examples/bench_raft/main.rs:413:63:
shard leader
note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace
Command exited with non-zero status 101
wall=41.20s exit=101
```

</details>

<details><summary>2-eb43014</summary>

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.521 batches=183 creates=187392 creates_per_s=123237 batches_per_s=120.3 mb_per_s=23.7 p50_us=55986.1 p95_us=108475.8 p99_us=131193.1 max_us=142877.0 leader_syncs=55 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.541 batches=247 creates=252928 creates_per_s=164183 batches_per_s=160.3 mb_per_s=31.5 p50_us=42438.9 p95_us=106185.5 p99_us=128781.1 max_us=128791.3 leader_syncs=55 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.525 batches=261 creates=267264 creates_per_s=175263 batches_per_s=171.2 mb_per_s=33.7 p50_us=39464.7 p95_us=94732.6 p99_us=99300.6 max_us=130032.0 leader_syncs=71 leader_changes=0 errors=0
--- 1-shard (3 nodes) wal-fdatasync batch=1 conc=16 (3 trials x 5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.058 batches=3813 creates=3813 creates_per_s=754 batches_per_s=753.8 mb_per_s=0.1 p50_us=15945.3 p95_us=59998.2 p99_us=91346.4 max_us=135953.6 leader_syncs=436 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.033 batches=4244 creates=4244 creates_per_s=843 batches_per_s=843.3 mb_per_s=0.2 p50_us=13807.4 p95_us=49133.5 p99_us=91649.3 max_us=295343.8 leader_syncs=442 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.007 batches=4100 creates=4100 creates_per_s=819 batches_per_s=818.8 mb_per_s=0.2 p50_us=15674.9 p95_us=47946.6 p99_us=88168.5 max_us=115002.8 leader_syncs=466 leader_changes=0 errors=0
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.703 batches=418 creates=428032 creates_per_s=251357 batches_per_s=245.5 mb_per_s=48.3 p50_us=118368.0 p95_us=459946.4 p99_us=719152.7 max_us=800490.9 leader_syncs=0 leader_changes=12 errors=34217
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=2.031 batches=330 creates=337920 creates_per_s=166386 batches_per_s=162.5 mb_per_s=31.9 p50_us=176116.0 p95_us=439096.5 p99_us=582401.4 max_us=660342.1 leader_syncs=0 leader_changes=17 errors=36513
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.729 batches=910 creates=931840 creates_per_s=538896 batches_per_s=526.3 mb_per_s=103.5 p50_us=113196.0 p95_us=400271.3 p99_us=554847.4 max_us=648590.6 leader_syncs=0 leader_changes=13 errors=20814
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.851 batches=756 creates=774144 creates_per_s=418126 batches_per_s=408.3 mb_per_s=80.3 p50_us=224087.3 p95_us=540941.9 p99_us=699950.2 max_us=815886.3 leader_syncs=0 leader_changes=8 errors=2213
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.736 batches=745 creates=762880 creates_per_s=439332 batches_per_s=429.0 mb_per_s=84.4 p50_us=184011.5 p95_us=535306.3 p99_us=834114.0 max_us=904992.2 leader_syncs=0 leader_changes=9 errors=4623
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.698 batches=886 creates=907264 creates_per_s=534169 batches_per_s=521.6 mb_per_s=102.6 p50_us=135930.0 p95_us=425414.3 p99_us=571261.4 max_us=626155.6 leader_syncs=0 leader_changes=9 errors=11153
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=2 failover_ms=179.77 max_retry_ms=192.20 acked=5888 retries=240 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=184.26 max_retry_ms=269.30 acked=5088 retries=118 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=274.60 max_retry_ms=282.22 acked=6336 retries=437 duplicates=0 losses=0 quorum_match=true
wall=64.18s exit=0
```

</details>

<details><summary>head-02f90cd</summary>

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.543 batches=56 creates=57344 creates_per_s=37172 batches_per_s=36.3 mb_per_s=7.1 p50_us=38237.8 p95_us=1326152.2 p99_us=1334077.9 max_us=1335116.4 leader_syncs=25 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.858 batches=74 creates=75776 creates_per_s=40781 batches_per_s=39.8 mb_per_s=7.8 p50_us=129743.0 p95_us=593705.4 p99_us=593894.3 max_us=594078.2 leader_syncs=24 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.866 batches=50 creates=51200 creates_per_s=27442 batches_per_s=26.8 mb_per_s=5.3 p50_us=171333.8 p95_us=543981.6 p99_us=694047.6 max_us=694047.6 leader_syncs=18 leader_changes=0 errors=0
--- 1-shard (3 nodes) wal-fdatasync batch=1 conc=16 (3 trials x 5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.011 batches=6976 creates=6976 creates_per_s=1392 batches_per_s=1392.3 mb_per_s=0.3 p50_us=10389.5 p95_us=21325.1 p99_us=34747.2 max_us=88776.0 leader_syncs=759 leader_changes=0 errors=0
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.013 batches=6598 creates=6598 creates_per_s=1316 batches_per_s=1316.2 mb_per_s=0.3 p50_us=12056.4 p95_us=20088.7 p99_us=28605.8 max_us=40260.3 leader_syncs=734 leader_changes=0 errors=0
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1 conc=16 secs=5.005 batches=5230 creates=5230 creates_per_s=1045 batches_per_s=1045.0 mb_per_s=0.2 p50_us=12365.1 p95_us=36614.9 p99_us=55233.8 max_us=110580.2 leader_syncs=538 leader_changes=0 errors=0
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.630 batches=643 creates=658432 creates_per_s=403907 batches_per_s=394.4 mb_per_s=77.6 p50_us=107391.0 p95_us=272277.0 p99_us=447319.9 max_us=457840.2 leader_syncs=0 leader_changes=14 errors=44280
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=2.093 batches=933 creates=955392 creates_per_s=456533 batches_per_s=445.8 mb_per_s=87.7 p50_us=92060.4 p95_us=300271.7 p99_us=499342.3 max_us=775499.7 leader_syncs=0 leader_changes=11 errors=40937
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=2.428 batches=699 creates=715776 creates_per_s=294828 batches_per_s=287.9 mb_per_s=56.6 p50_us=106844.8 p95_us=337050.5 p99_us=1164760.1 max_us=1277928.7 leader_syncs=0 leader_changes=15 errors=31831
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.709 batches=524 creates=536576 creates_per_s=314010 batches_per_s=306.6 mb_per_s=60.3 p50_us=240473.6 p95_us=544361.2 p99_us=637244.9 max_us=694602.2 leader_syncs=0 leader_changes=13 errors=20387
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.577 batches=1189 creates=1217536 creates_per_s=772161 batches_per_s=754.1 mb_per_s=148.3 p50_us=82688.2 p95_us=282007.1 p99_us=646933.0 max_us=667363.5 leader_syncs=0 leader_changes=12 errors=16496
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.651 batches=1818 creates=1861632 creates_per_s=1127651 batches_per_s=1101.2 mb_per_s=216.5 p50_us=64097.3 p95_us=182904.5 p99_us=320258.5 max_us=396116.3 leader_syncs=0 leader_changes=9 errors=19050
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=208.82 max_retry_ms=208.92 acked=12704 retries=357 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=2 failover_ms=202.72 max_retry_ms=211.43 acked=17120 retries=375 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=1 new_term=2 failover_ms=180.45 max_retry_ms=188.26 acked=16864 retries=313 duplicates=0 losses=0 quorum_match=true
--- 1-shard (3 nodes) mem leader reads: read_index vs lease, conc=16 (3 trials x 2s) ---
[trial=1] READ mode=read_index clients=16 secs=2.0 reads=63748 reads_per_s=31874 p50_us=444.12 p99_us=1768.21 max_us=9392.2 fallbacks=0 errors=0
[trial=1] READ mode=lease clients=16 secs=2.0 reads=344729240 reads_per_s=172364620 p50_us=0.05 p99_us=0.06 max_us=40035.6 fallbacks=0 errors=0
[trial=2] READ mode=read_index clients=16 secs=2.0 reads=54903 reads_per_s=27452 p50_us=586.36 p99_us=970.83 max_us=5643.0 fallbacks=0 errors=0
[trial=2] READ mode=lease clients=16 secs=2.0 reads=426432989 reads_per_s=213216494 p50_us=0.04 p99_us=0.05 max_us=12606.9 fallbacks=0 errors=0
[trial=3] READ mode=read_index clients=16 secs=2.0 reads=53874 reads_per_s=26937 p50_us=594.03 p99_us=964.25 max_us=5915.1 fallbacks=0 errors=0
[trial=3] READ mode=lease clients=16 secs=2.0 reads=348605147 reads_per_s=174302574 p50_us=0.05 p99_us=0.06 max_us=24050.6 fallbacks=0 errors=0
wall=72.54s exit=0
```

</details>

### Run log (load average before/after each run)

```text
=== run=1 commit=e6381d2 load=95.58 92.61 80.30 start=15:30:36
exit=0 end=15:31:48 load=130.11 104.45 85.34
=== run=1 commit=eb43014 load=130.11 104.45 85.34 start=15:31:48
exit=0 end=15:33:06 load=120.42 106.01 87.37
=== run=2 commit=e6381d2 load=120.42 106.01 87.37 start=15:33:06
exit=101 end=15:33:47 load=170.17 119.77 92.74
=== run=2 commit=eb43014 load=170.17 119.77 92.74 start=15:33:47
exit=0 end=15:34:51 load=175.82 132.77 99.15
=== repl run=1 commit=e6381d2 load=101.93 140.10 121.57 start=15:43:55
exit=0 end=15:44:57 load=79.35 125.36 117.68
=== repl run=1 commit=eb43014 load=79.35 125.36 117.68 start=15:44:57
exit=0 end=15:46:07 load=108.38 123.07 117.35
=== repl run=2 commit=e6381d2 load=108.38 123.07 117.35 start=15:46:07
exit=0 end=15:47:15 load=119.77 122.81 117.60
=== repl run=2 commit=eb43014 load=119.77 122.81 117.60 start=15:47:15
exit=0 end=15:48:19 load=135.07 125.44 118.80
=== bench_raft 02f90cd load=135.07 125.44 118.80 start=15:48:19
exit=0 end=15:49:32 load=84.37 113.58 115.27
```

---

## SharedShardLog Group-Commit Run — 2026-12-01 (3 back-to-back runs)

Reproducible release-mode measurements of `SharedShardLog`'s leader-follower WAL group commit (`SyncMode::Always` on real files in fresh temporary directories), added to `examples/bench_log.rs`. Only the new `SharedShardLog` section is recorded here; earlier sections above are left untouched and not compared against this run.

### Command

```sh
cargo run --release -p rvisor-infra-log --example bench_log
```

Benchmark source: [`examples/bench_log.rs`](examples/bench_log.rs).

### Environment & Metadata

- **Commit:** `5681e9a270ea772ff855313a2b6cd469f153a367` (`5681e9a2`, branch `control/write-path-stall`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release` (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (96 online cores, 1 thread/core; 4.5 MiB L1d, 6 MiB L1i, 192 MiB L2, 480 MiB L3), 743 GiB RAM, shared host
- **OS / Kernel:** Ubuntu 24.04, Linux `7.0.0-1017-aws` (`x86_64`)
- **Filesystem:** `ext4` (`rw,relatime,discard,errors=remount-ro,commit=30`; detected at runtime as `tempdir filesystem: ext4`)
- **Host load & exit status:** 3 back-to-back invocations, all exit 0; 1-minute load average 7.97 → 10.21 (Run 1), 10.21 → 11.60 (Run 2), 11.60 → 11.19 (Run 3)

### Summary & Spread Across 3 Runs

| Row | ops/s (min–max) | WAL syncs (min–max) | rec/sync (min–max) | p50 µs (min–max) | p99 µs (min–max) |
|---|---:|---:|---:|---:|---:|
| `shared create (W= 1)` (`N=200`) | 236–343 | 200 | 1.00 | 2,800.0–3,949.4 | 4,046.1–7,415.3 |
| `shared create (W= 4)` (`N=800`) | 477–706 | 359–375 | 2.13–2.23 | 5,335.3–6,714.4 | 8,522.0–16,406.5 |
| `shared create (W=16)` (`N=3200`) | 2,147–2,413 | 399–400 | 8.00–8.02 | 6,102.0–6,938.8 | 11,082.1–16,524.8 |
| `shared create (W=64)` (`N=12800`) | 8,140–8,924 | 400 | 32.00 | 6,763.7–7,492.5 | 10,829.6–14,109.7 |
| `shared lifecycle 3x (W= 1)` (`N=192`, 64 jobs) | 293–310 | 192 | 1.00 | 3,041.2–3,321.1 | 4,263.3–6,477.1 |
| `shared lifecycle 3x (W= 4)` (`N=768`, 256 jobs) | 633–675 | 345–360 | 2.13–2.23 | 5,604.1–5,632.7 | 7,668.5–11,213.9 |
| `shared lifecycle 3x (W=16)` (`N=3072`, 1024 jobs) | 2,353–2,555 | 384 | 8.00 | 6,060.6–6,290.0 | 8,418.4–10,703.1 |
| `shared lifecycle 3x (W=64)` (`N=12288`, 4096 jobs) | 8,948–9,368 | 384 | 32.00 | 6,566.7–6,968.5 | 9,668.5–11,289.0 |
| `shared query_job (baseline)` (1 reader, 0 writers) | 9.99M–10.89M | 0 | - | 0.06–0.07 | 0.07 |
| `shared query_job (W=16 wr)` (1 reader, 16 writers) | 9.98M–10.84M | 109–165 | 8.55–8.60 | 0.06–0.07 | 0.07 |
| `shared append_placements (B= 1)` (`128×1`) | 306–347 | 128 | 1.00 | 2,871.8–3,048.1 | 3,251.2–6,888.9 |
| `shared append_placement  (B= 1)` (`128×1` loop) | 309–344 | 128 | 1.00 | 2,886.7–3,092.7 | 3,667.0–5,367.2 |
| `shared append_placements (B=16)` (`16×16`) | 5,254–5,665 | 16 | 16.00 | 2,846.3–3,050.4 | 3,062.6–3,459.1 |
| `shared append_placement  (B=16)` (`16×16` loop) | 320–346 | 256 | 1.00 | 45,926.6–49,103.8 | 50,114.1–62,837.8 |
| `shared append_placements (B=64)` (`8×64`) | 18,933–21,333 | 8 | 64.00 | 2,870.0–3,147.8 | 3,257.5–4,747.3 |
| `shared append_placement  (B=64)` (`8×64` loop) | 318–339 | 512 | 1.00 | 190,642.6–201,643.9 | 192,284.4–213,260.4 |

### Raw Output (New Section, Verbatim)

```text
--- Run 1 ---
--- SharedShardLog group-commit (SyncMode::Always, file-backed WAL) ---
tempdir filesystem: ext4
note: lifecycle counts 3 durable records/job as 3 ops (jobs/s = ops/s / 3); placement rows report per-batch latency for B records; reader rows run 1 thread over 1000 seeded jobs (syncs/rec/sync reflect background writers)
benchmark                             ops/s    syncs rec/sync      p50 us      p99 us  notes
shared create (W= 1)                    236      200     1.00     3949.42     7415.29  N=200
shared create (W= 4)                    477      375     2.13     6714.44    16406.52  N=800
shared create (W=16)                   2147      400     8.00     6938.81    14517.69  N=3200
shared create (W=64)                   8140      400    32.00     7492.46    12522.99  N=12800
shared lifecycle 3x (W= 1)              310      192     1.00     3192.84     4263.26  N=192 (64 jobs)
shared lifecycle 3x (W= 4)              667      360     2.13     5632.71     7668.48  N=768 (256 jobs)
shared lifecycle 3x (W=16)             2555      384     8.00     6060.64     8418.35  N=3072 (1024 jobs)
shared lifecycle 3x (W=64)             8948      384    32.00     6968.52     9668.51  N=12288 (4096 jobs)
shared query_job (baseline)        10057946        0        -        0.06        0.07  N=5028976
shared query_job (W=16 wr)         10706071      156     8.60        0.06        0.07  N=5353037 (wr=1341)
shared append_placements (B= 1)         333      128     1.00     2948.19     3635.50  N=128 (128x1)
shared append_placement  (B= 1)         339      128     1.00     2904.45     4512.18  N=128 (128x1)
shared append_placements (B=16)        5665       16    16.00     2846.25     3062.64  N=256 (16x16)
shared append_placement  (B=16)         331      256     1.00    47935.56    52246.30  N=256 (16x16)
shared append_placements (B=64)       20500        8    64.00     3147.76     3257.53  N=512 (8x64)
shared append_placement  (B=64)         328      512     1.00   193827.47   213260.44  N=512 (8x64)
--- Run 2 ---
--- SharedShardLog group-commit (SyncMode::Always, file-backed WAL) ---
tempdir filesystem: ext4
note: lifecycle counts 3 durable records/job as 3 ops (jobs/s = ops/s / 3); placement rows report per-batch latency for B records; reader rows run 1 thread over 1000 seeded jobs (syncs/rec/sync reflect background writers)
benchmark                             ops/s    syncs rec/sync      p50 us      p99 us  notes
shared create (W= 1)                    343      200     1.00     2799.99     4046.14  N=200
shared create (W= 4)                    668      359     2.23     5663.27    11877.34  N=800
shared create (W=16)                   2189      399     8.02     6525.86    16524.80  N=3200
shared create (W=64)                   8435      400    32.00     6944.75    14109.65  N=12800
shared lifecycle 3x (W= 1)              302      192     1.00     3041.19     6477.07  N=192 (64 jobs)
shared lifecycle 3x (W= 4)              633      360     2.13     5623.20    10705.06  N=768 (256 jobs)
shared lifecycle 3x (W=16)             2353      384     8.00     6289.98    10703.12  N=3072 (1024 jobs)
shared lifecycle 3x (W=64)             9070      384    32.00     6576.20    11288.99  N=12288 (4096 jobs)
shared query_job (baseline)         9985514        0        -        0.07        0.07  N=4992760
shared query_job (W=16 wr)          9978430      109     8.57        0.07        0.07  N=4989218 (wr=934)
shared append_placements (B= 1)         306      128     1.00     3048.06     6888.94  N=128 (128x1)
shared append_placement  (B= 1)         309      128     1.00     3092.69     5367.15  N=128 (128x1)
shared append_placements (B=16)        5318       16    16.00     3050.42     3459.11  N=256 (16x16)
shared append_placement  (B=16)         320      256     1.00    49103.76    62837.80  N=256 (16x16)
shared append_placements (B=64)       18933        8    64.00     3124.32     4747.31  N=512 (8x64)
shared append_placement  (B=64)         318      512     1.00   201643.89   208613.92  N=512 (8x64)
--- Run 3 ---
--- SharedShardLog group-commit (SyncMode::Always, file-backed WAL) ---
tempdir filesystem: ext4
note: lifecycle counts 3 durable records/job as 3 ops (jobs/s = ops/s / 3); placement rows report per-batch latency for B records; reader rows run 1 thread over 1000 seeded jobs (syncs/rec/sync reflect background writers)
benchmark                             ops/s    syncs rec/sync      p50 us      p99 us  notes
shared create (W= 1)                    312      200     1.00     3070.08     4490.19  N=200
shared create (W= 4)                    706      375     2.13     5335.27     8521.97  N=800
shared create (W=16)                   2413      400     8.00     6102.00    11082.05  N=3200
shared create (W=64)                   8924      400    32.00     6763.68    10829.61  N=12800
shared lifecycle 3x (W= 1)              293      192     1.00     3321.14     5666.49  N=192 (64 jobs)
shared lifecycle 3x (W= 4)              675      345     2.23     5604.11    11213.89  N=768 (256 jobs)
shared lifecycle 3x (W=16)             2433      384     8.00     6127.11     9561.25  N=3072 (1024 jobs)
shared lifecycle 3x (W=64)             9368      384    32.00     6566.69    10166.95  N=12288 (4096 jobs)
shared query_job (baseline)        10890871        0        -        0.06        0.07  N=5445437
shared query_job (W=16 wr)         10839327      165     8.55        0.06        0.07  N=5419665 (wr=1411)
shared append_placements (B= 1)         347      128     1.00     2871.75     3251.22  N=128 (128x1)
shared append_placement  (B= 1)         344      128     1.00     2886.70     3666.95  N=128 (128x1)
shared append_placements (B=16)        5254       16    16.00     3036.06     3450.26  N=256 (16x16)
shared append_placement  (B=16)         346      256     1.00    45926.60    50114.07  N=256 (16x16)
shared append_placements (B=64)       21333        8    64.00     2870.01     3418.45  N=512 (8x64)
shared append_placement  (B=64)         339      512     1.00   190642.56   192284.39  N=512 (8x64)
```

### What Was Decided

1. **Coalescing and throughput scaling across concurrent writers (`W = 1, 4, 16, 64`):**
   - On both pure `append_create` and mixed `create + placement + exit` lifecycles, `W = 1` performs exactly 1 WAL `fdatasync` per record (`rec/sync = 1.00`, `236–343` creates/s and `293–310` lifecycle rec/s).
   - With concurrent writers, leader-follower group commit consistently coalesced **`2.13–2.23`** records/sync at `W = 4`, **`8.00–8.02`** records/sync at `W = 16`, and **`32.00`** records/sync at `W = 64` (~`W / 2` per sync as writers alternate across two in-flight waves). Across all 3 runs, durable throughput scaled cleanly without overlapping spreads: `236–343` → `477–706` → `2,147–2,413` → `8,140–8,924` creates/s, and `293–310` → `633–675` → `2,353–2,555` → `8,948–9,368` lifecycle rec/s (`2,983–3,123` full jobs/s at `W = 64`).
   - Per-op `p50` rose from one `fdatasync` at `W = 1` (`2.80–3.95 ms` creates, `3.04–3.32 ms` lifecycle) to roughly two `fdatasync`s at `W = 4..64` (`5.34–7.49 ms` creates, `5.60–6.97 ms` lifecycle), because a writer arriving while a leader sync is active waits for that sync plus its own batch's sync. Across `W = 4`, `W = 16`, and `W = 64`, the `p99` spreads overlap (`8.52–16.41 ms`, `11.08–16.52 ms`, `10.83–14.11 ms` for creates; `7.67–11.21 ms`, `8.42–10.70 ms`, `9.67–11.29 ms` for lifecycle), and create `p50` overlaps between adjacent `W` values (`W = 4` vs `16` and `16` vs `64`), so nothing is decided about per-op latency differences among `W = 4`, `16`, and `64` on this shared host.
2. **Readers do not block on WAL `fdatasync`:**
   - While `W = 16` writers performed `109–165` WAL syncs (`934–1,411` creates, `8.55–8.60` rec/sync) during the 500 ms read window, the concurrent `query_job` reader measured **`p50 = 0.06–0.07 µs`** and **`p99 = 0.07 µs`** (`9.98M–10.84M ops/s`), matching the zero-writer baseline (**`p50 = 0.06–0.07 µs`**, **`p99 = 0.07 µs`**, `9.99M–10.89M ops/s`) against ~2.8–4.0 ms disk syncs. Because baseline and concurrent reader `ops/s` spreads overlap completely, nothing is decided about any throughput gap between them; what is settled is that readers do not wait on WAL syncs at `p50` or `p99`.
3. **Batched `append_placements` vs `append_placement` loop:**
   - At `B = 1` (`128` records), both paths perform `128` syncs (`1.00` rec/sync) and their `ops/s` (`306–347` vs `309–344`), `p50` (`2.87–3.05 ms` vs `2.89–3.09 ms`), and `p99` (`3.25–6.89 ms` vs `3.67–5.37 ms`) spreads overlap completely; nothing is decided between them at `B = 1`.
   - At `B = 16` (`256` records), `append_placements` cuts WAL syncs 16× (`16` vs `256`), lifting throughput from `320–346` to `5,254–5,665` placements/s and cutting per-batch `p50` from `45.93–49.10 ms` to `2.85–3.05 ms`.
   - At `B = 64` (`512` records), `append_placements` cuts WAL syncs 64× (`8` vs `512`), lifting throughput from `318–339` to `18,933–21,333` placements/s and cutting per-batch `p50` from `190.64–201.64 ms` to `2.87–3.15 ms`.
4. **Not measured here:**
   - Direct before/after comparison against the pre-group-commit mutex implementation in the same binary (the `W = 1` and `append_placement` loop rows stand in as the 1-sync-per-record reference within each run).
   - Remote TCP/mTLS `LogServer`/`LogClient` overhead, full API/scheduler/worker end-to-end stacks, bare-metal local NVMe `fdatasync`, and `arm64` Linux.

## Raft WAL Growth Under `fdatasync` — 2026-12-02 (issue 1957)

How `raft.wal` is grown decides what a commit costs: when every append extends the file, every `fdatasync` also has to make the new size and the new blocks durable. `benches/wal_growth.rs` times one group commit (one `write_all`, one `fdatasync`) per append through `RaftWal`, for seven ways of growing the file, in one process and one directory, in an order that rotates each round:

- `per-append`: the file is as long as its records (what the WAL did before this change).
- `set_len` at 1, 8 and 64 MiB: the length is raised to the next extent boundary, leaving a hole.
- `zero-fill` at 1, 8 and 64 MiB: the next extent is written as zeros and synced once, so appends overwrite allocated blocks.

Two shapes: one 200-byte entry per commit (242 bytes on disk) and sixteen (3,872 bytes). Opening the file, which makes the first reservation, is outside the timed loop; growth after that is inside it. With 3,050 commits per candidate the one-entry shape writes 0.70 MiB and never leaves the first extent of any candidate; the sixteen-entry shape writes 11.3 MiB, so the 1 MiB candidates grow eleven times inside the loop, the 8 MiB candidates once and the 64 MiB candidates never (computed from the record size, not counted by the benchmark).

### Command

```sh
cargo bench -p rvisor-infra-log --bench wal_growth -- --dir <directory on the volume to measure> --appends 3000 --rounds 5
```

Benchmark source: [`benches/wal_growth.rs`](benches/wal_growth.rs). Without `--dir` it uses `TMPDIR`, then the system temporary directory; the output names the filesystem it ran on.

### Environment & Metadata

- **Commit:** `bde236b236059cb15013f8725861d9739bd4e7d5` (`bde236b2`, branch `control/wal-extents`) for Run 2. Run 1 was made about fifteen minutes earlier from the same working tree before it was committed and before `WalGrowth::DEFAULT` was switched from `SetLen` to `ZeroFill`; the benchmark passes every candidate explicitly, so the default does not enter, and the benchmark source and the growth code are the same in both.
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `bench` (optimized)
- **Machine:** `x86_64`, `Intel(R) Xeon(R) 6975P-C` (96 online cores, 1 thread/core), 743 GiB RAM, shared host
- **OS / Kernel:** Ubuntu 24.04.5, Linux `7.0.0-1017-aws` (`x86_64`)
- **Filesystem and device:** `ext4` (`rw,relatime,discard,errors=remount-ro,commit=30`) on the machine's 800 GiB Amazon Elastic Block Store root volume (NVMe-attached); reported by the benchmark as `ext4 (/dev/root on /)`
- **Host load & exit status:** both runs exit 0; 1-minute load average 7.91 → 7.16 (Run 1), 10.89 → 8.53 (Run 2). Other builds and tests ran on the host during both.

### Summary (median of 5 rounds, min–max), Both Runs

Mean latency per commit, µs:

| growth | 1 entry, Run 1 | 1 entry, Run 2 | 16 entries, Run 1 | 16 entries, Run 2 |
|---|---:|---:|---:|---:|
| per-append | 2,988.0 (2,862.3–3,176.4) | 2,958.3 (2,832.4–3,163.9) | 3,591.3 (3,304.9–3,660.4) | 3,220.4 (3,130.4–3,491.8) |
| set_len 1 MiB | 1,076.5 (1,045.4–1,150.8) | 1,059.4 (1,036.6–1,119.3) | 3,577.5 (3,213.4–3,900.3) | 3,200.4 (2,956.1–3,451.3) |
| set_len 8 MiB | 1,097.8 (1,049.3–1,147.1) | 1,076.2 (1,024.4–1,120.9) | 3,327.9 (3,255.2–3,521.8) | 3,095.7 (3,049.1–3,358.6) |
| set_len 64 MiB | 1,101.7 (1,045.9–1,148.5) | 1,046.0 (1,027.2–1,138.1) | 3,624.3 (3,289.3–3,861.8) | 3,339.9 (2,981.2–3,543.9) |
| zero-fill 1 MiB | 913.9 (902.2–965.3) | 921.6 (902.4–961.7) | 992.1 (968.7–1,160.0) | 972.9 (865.2–1,015.4) |
| zero-fill 8 MiB | 907.3 (898.2–963.4) | 904.6 (885.7–957.1) | 987.7 (953.0–1,039.4) | 955.3 (946.1–997.7) |
| zero-fill 64 MiB | 849.4 (831.2–930.1) | 901.0 (887.5–938.8) | 930.3 (887.1–949.9) | 908.7 (875.9–978.8) |

p99 latency per commit, µs:

| growth | 1 entry, Run 1 | 1 entry, Run 2 | 16 entries, Run 1 | 16 entries, Run 2 |
|---|---:|---:|---:|---:|
| per-append | 4,052.2 (3,957.1–5,432.6) | 4,996.8 (3,711.8–5,503.5) | 5,446.8 (4,686.3–6,211.0) | 5,231.9 (4,959.2–6,091.7) |
| set_len 1 MiB | 3,689.3 (3,580.3–4,182.2) | 3,524.4 (3,247.0–3,938.0) | 6,242.3 (4,950.0–7,765.5) | 5,386.1 (4,770.0–6,302.9) |
| set_len 8 MiB | 3,985.1 (3,592.7–4,242.2) | 3,591.4 (3,325.5–3,992.2) | 5,792.1 (5,608.6–7,186.2) | 5,243.7 (4,934.6–6,522.2) |
| set_len 64 MiB | 3,960.2 (3,453.9–4,179.5) | 3,579.2 (3,355.2–4,114.7) | 6,015.7 (4,836.9–12,097.6) | 5,622.3 (4,730.2–6,240.9) |
| zero-fill 1 MiB | 1,354.9 (1,041.2–2,765.6) | 2,024.8 (1,044.6–2,784.4) | 1,845.4 (1,201.3–4,356.8) | 2,199.4 (1,196.5–2,765.6) |
| zero-fill 8 MiB | 1,132.5 (993.3–2,708.5) | 1,065.2 (1,000.6–2,454.5) | 1,812.7 (1,370.1–2,587.4) | 1,430.4 (1,346.8–2,596.2) |
| zero-fill 64 MiB | 1,084.2 (980.6–2,848.1) | 1,619.4 (986.5–2,051.1) | 2,290.6 (1,068.0–2,650.0) | 1,179.6 (1,013.4–2,606.0) |

### Decided

- **`WalGrowth::DEFAULT` is `ZeroFill`.** In both shapes and both runs every round of every zero-fill candidate is faster than every round of `per-append`: the slowest zero-fill round has a mean of 1,160.0 µs, the fastest `per-append` round 2,832.4 µs. At their closest rounds the two groups are 1,672 µs apart.
- **A hole is not enough.** `set_len` matches zero-fill at the median for one-entry commits (p50 about 0.9 ms in both) but keeps a p99 of 3.2 to 4.2 ms there, and for sixteen-entry commits it is not distinguishable from `per-append` (means of 2,956 to 3,900 µs against 3,130 to 3,660 µs). A commit that reaches a block the file has not allocated still pays for the allocation; with 4 KiB blocks that is one commit in about seventeen at 242 bytes and nearly every one at 3,872 bytes (the block size is ext4's default and was not read from the volume).

### Not Decided Here

- **The extent size.** Among the three zero-fill sizes the rounds overlap in both shapes and both runs, except that in Run 1 the 64 MiB rounds of the sixteen-entry shape (887.1–949.9 µs) lie just below the 1 MiB rounds (968.7–1,160.0 µs) and the 8 MiB rounds (953.0–1,039.4 µs); Run 2 does not repeat that (875.9–978.8 against 865.2–1,015.4 and 946.1–997.7). `WAL_EXTENT` is 1 MiB as the smallest size measured: least space held per WAL, and the shortest single fill. That is a choice of the smaller cost where the benchmark shows no difference, not a measured optimum.

### Not Measured

- A file's first reservation (one extent written as zeros and synced, at open or with the first append after a rotation), which is outside the timed loop. Later reservations are inside it.
- `fallocate`: the standard library does not offer it and the crate has no dependency that does without `unsafe`.
- Any other filesystem or device (xfs, local NVMe), a volume with different provisioned throughput, and a machine with no other load.
- A cluster: this is one WAL in one process. The end-to-end comparison issue 1957 names (`rvisor-infra-data`'s `shared_object` bench) is not on `main` at this commit.
- Power loss. The recovery rule is tested by constructing every state an interrupted write can leave (`raft::wal::tests`), not by cutting power.

### Run 3: With the 24-Byte Record Prefix

After Runs 1 and 2 the record prefix grew from 20 to 24 bytes (a checksum of the prefix itself, which recovery needs; see `raft/wal.rs`), so every record is four bytes longer and the writer computes one more CRC-32 over 20 bytes per record. The same command was run again at the commit that makes that change, to see whether what was decided still holds.

- **Commit:** `636356eb6274f9fcbb58e05dab4cce739c0464d0` (`636356eb`, branch `control/wal-extents`).
- **Shapes:** one 200-byte entry per commit is 246 bytes on disk, sixteen are 3,936 bytes. The sixteen-entry shape writes 11.4 MiB, so the 1 MiB candidates still grow eleven times inside the loop, the 8 MiB candidates once and the 64 MiB candidates never (computed, not counted).
- **Everything else as above:** the same machine, toolchain, build profile, filesystem and volume. Exit 0; 1-minute load average 4.65 before and 11.06 after. Other builds ran on the host during it.

Median of 5 rounds (min–max), µs per commit:

| growth | 1 entry, mean | 1 entry, p99 | 16 entries, mean | 16 entries, p99 |
|---|---:|---:|---:|---:|
| per-append | 3,108.3 (2,909.6–3,379.1) | 5,364.1 (4,944.7–5,937.2) | 3,325.6 (3,131.6–3,496.2) | 5,663.0 (4,357.6–6,378.2) |
| set_len 1 MiB | 1,045.3 (1,035.5–1,150.3) | 3,490.3 (3,312.5–4,804.4) | 3,219.6 (3,162.8–3,372.6) | 5,733.4 (5,240.6–6,587.7) |
| set_len 8 MiB | 1,066.5 (1,048.0–1,181.8) | 3,732.5 (3,385.5–4,776.6) | 3,290.5 (3,172.3–3,524.4) | 5,684.9 (5,109.0–5,782.7) |
| set_len 64 MiB | 1,055.2 (1,029.7–1,120.9) | 3,676.3 (3,379.7–4,021.5) | 3,077.5 (2,922.6–3,490.1) | 5,314.9 (4,988.1–6,570.6) |
| zero-fill 1 MiB | 887.5 (885.9–940.2) | 1,028.7 (963.5–2,652.7) | 1,013.3 (970.7–1,029.9) | 2,377.8 (1,225.2–2,718.1) |
| zero-fill 8 MiB | 887.6 (882.6–949.3) | 984.5 (963.6–2,392.5) | 1,005.9 (960.9–1,022.1) | 2,195.0 (1,715.3–2,711.2) |
| zero-fill 64 MiB | 886.7 (879.9–936.8) | 1,037.0 (1,024.2–2,324.9) | 982.7 (906.1–1,007.1) | 2,212.6 (1,057.6–2,764.9) |

- **What was decided still holds.** Every round of every zero-fill candidate is faster than every round of `per-append` in both shapes: the slowest zero-fill round has a mean of 1,029.9 µs, the fastest `per-append` round 2,909.6 µs. `set_len` again matches zero-fill only at the median of one-entry commits and is not distinguishable from `per-append` for sixteen.
- **The extent size is still not decided:** the three zero-fill sizes overlap in both shapes.
- **Not measured: what the four bytes and the second checksum cost.** The 20-byte prefix is not in this binary, and Runs 1 and 2 are from another hour under another load, so the difference between their numbers and these says nothing about it.

### Raw Output, Run 3 (at `636356eb`; the benchmark's own output, cargo's build lines omitted)

```text
wal_growth: 3000 timed appends after 50, 5 rounds, fdatasync
filesystem: ext4 (/dev/root on /)

shape 1 x 200 B per commit; per round: mean / p50 / p99 us, commits/s
  round 0 per-append           3379.1    3215.9    5937.2       296
  round 0 set_len 1 MiB        1059.9     901.8    3312.5       944
  round 0 set_len 8 MiB        1048.0     890.4    3445.9       954
  round 0 set_len 64 MiB       1048.9     887.1    3676.3       953
  round 0 zero-fill 1 MiB       887.5     883.8     963.5      1127
  round 0 zero-fill 8 MiB       882.6     879.1     963.6      1133
  round 0 zero-fill 64 MiB      879.9     874.3    1037.0      1136
  round 1 set_len 1 MiB        1035.5     885.8    3491.3       966
  round 1 set_len 8 MiB        1066.5     908.5    3385.5       938
  round 1 set_len 64 MiB       1055.2     907.2    3379.7       948
  round 1 zero-fill 1 MiB       926.8     900.2    1881.9      1079
  round 1 zero-fill 8 MiB       949.3     902.9    2392.5      1053
  round 1 zero-fill 64 MiB      936.8     891.7    2324.9      1067
  round 1 per-append           3108.6    2874.8    5364.1       322
  round 2 set_len 8 MiB        1132.7     909.9    3928.9       883
  round 2 set_len 64 MiB       1120.9     910.6    3749.2       892
  round 2 zero-fill 1 MiB       940.2     898.7    2652.7      1064
  round 2 zero-fill 8 MiB       887.6     881.6     984.5      1127
  round 2 zero-fill 64 MiB      884.8     881.7    1024.5      1130
  round 2 per-append           2962.3    2881.1    4944.7       338
  round 2 set_len 1 MiB        1044.5     893.6    3490.3       957
  round 3 set_len 64 MiB       1029.7     883.9    3524.2       971
  round 3 zero-fill 1 MiB       887.1     880.6    1028.7      1127
  round 3 zero-fill 8 MiB       884.6     879.7     967.8      1130
  round 3 zero-fill 64 MiB      886.7     879.9    1024.2      1128
  round 3 per-append           2909.6    2764.3    5011.7       344
  round 3 set_len 1 MiB        1045.3     892.6    3444.8       957
  round 3 set_len 8 MiB        1056.5     891.0    3732.5       947
  round 4 zero-fill 1 MiB       885.9     880.7     976.3      1129
  round 4 zero-fill 8 MiB       899.2     883.5    1519.1      1112
  round 4 zero-fill 64 MiB      936.6     890.9    2143.7      1068
  round 4 per-append           3108.3    2825.4    5579.4       322
  round 4 set_len 1 MiB        1150.3     904.2    4804.4       869
  round 4 set_len 8 MiB        1181.8     917.3    4776.6       846
  round 4 set_len 64 MiB       1114.2     907.3    4021.5       898
summary 1 x 200 B: median of rounds (min-max)
  growth                               mean us                     p50 us                     p99 us                  commits/s
  per-append            3108.3 (2909.6-3379.1)     2874.8 (2764.3-3215.9)     5364.1 (4944.7-5937.2)        321.7 (295.9-343.7)
  set_len 1 MiB         1045.3 (1035.5-1150.3)        893.6 (885.8-904.2)     3490.3 (3312.5-4804.4)        956.7 (869.4-965.7)
  set_len 8 MiB         1066.5 (1048.0-1181.8)        908.5 (890.4-917.3)     3732.5 (3385.5-4776.6)        937.7 (846.2-954.2)
  set_len 64 MiB        1055.2 (1029.7-1120.9)        907.2 (883.9-910.6)     3676.3 (3379.7-4021.5)        947.7 (892.1-971.2)
  zero-fill 1 MiB          887.5 (885.9-940.2)        883.8 (880.6-900.2)      1028.7 (963.5-2652.7)     1126.7 (1063.6-1128.8)
  zero-fill 8 MiB          887.6 (882.6-949.3)        881.6 (879.1-902.9)       984.5 (963.6-2392.5)     1126.6 (1053.4-1133.0)
  zero-fill 64 MiB         886.7 (879.9-936.8)        881.7 (874.3-891.7)     1037.0 (1024.2-2324.9)     1127.8 (1067.5-1136.5)

shape 16 x 200 B per commit; per round: mean / p50 / p99 us, commits/s
  round 0 per-append           3325.6    3202.9    4918.5       301
  round 0 set_len 1 MiB        3177.1    3171.5    6587.7       315
  round 0 set_len 8 MiB        3298.9    3163.5    5655.2       303
  round 0 set_len 64 MiB       2922.6    3043.1    5168.6       342
  round 0 zero-fill 1 MiB      1029.9     946.1    2694.5       971
  round 0 zero-fill 8 MiB      1022.1     948.8    2711.2       978
  round 0 zero-fill 64 MiB     1007.1     937.2    2764.9       993
  round 1 set_len 1 MiB        3372.6    3195.6    6050.7       297
  round 1 set_len 8 MiB        3524.4    3500.1    5684.9       284
  round 1 set_len 64 MiB       3343.6    3171.6    5629.7       299
  round 1 zero-fill 1 MiB      1013.3     948.8    2377.8       987
  round 1 zero-fill 8 MiB      1015.6     956.2    2445.2       985
  round 1 zero-fill 64 MiB      982.8     940.5    2207.2      1018
  round 1 per-append           3496.2    3213.5    6378.2       286
  round 2 set_len 8 MiB        3255.6    3061.0    5782.7       307
  round 2 set_len 64 MiB       3045.4    3011.8    5314.9       328
  round 2 zero-fill 1 MiB       974.1     940.0    1258.5      1027
  round 2 zero-fill 8 MiB       960.9     933.5    1715.3      1041
  round 2 zero-fill 64 MiB      906.1     915.5    1057.6      1104
  round 2 per-append           3131.6    3045.0    4357.6       319
  round 2 set_len 1 MiB        3219.6    3094.2    5381.6       311
  round 3 set_len 64 MiB       3490.1    3274.9    6570.6       287
  round 3 zero-fill 1 MiB      1028.5     947.9    2718.1       972
  round 3 zero-fill 8 MiB      1005.9     949.5    2169.9       994
  round 3 zero-fill 64 MiB      982.7     937.1    2212.6      1018
  round 3 per-append           3292.8    3132.8    5663.0       304
  round 3 set_len 1 MiB        3162.8    3121.7    5240.6       316
  round 3 set_len 8 MiB        3172.3    3140.0    5109.0       315
  round 4 zero-fill 1 MiB       970.7     937.5    1225.2      1030
  round 4 zero-fill 8 MiB       990.9     948.7    2195.0      1009
  round 4 zero-fill 64 MiB      981.1     935.6    2288.6      1019
  round 4 per-append           3443.0    3192.8    5978.8       290
  round 4 set_len 1 MiB        3315.4    3157.6    5733.4       302
  round 4 set_len 8 MiB        3290.5    3150.1    5737.9       304
  round 4 set_len 64 MiB       3077.5    3055.6    4988.1       325
summary 16 x 200 B: median of rounds (min-max)
  growth                               mean us                     p50 us                     p99 us                  commits/s
  per-append            3325.6 (3131.6-3496.2)     3192.8 (3045.0-3213.5)     5663.0 (4357.6-6378.2)        300.7 (286.0-319.3)
  set_len 1 MiB         3219.6 (3162.8-3372.6)     3157.6 (3094.2-3195.6)     5733.4 (5240.6-6587.7)        310.6 (296.5-316.2)
  set_len 8 MiB         3290.5 (3172.3-3524.4)     3150.1 (3061.0-3500.1)     5684.9 (5109.0-5782.7)        303.9 (283.7-315.2)
  set_len 64 MiB        3077.5 (2922.6-3490.1)     3055.6 (3011.8-3274.9)     5314.9 (4988.1-6570.6)        324.9 (286.5-342.2)
  zero-fill 1 MiB        1013.3 (970.7-1029.9)        946.1 (937.5-948.8)     2377.8 (1225.2-2718.1)       986.9 (971.0-1030.2)
  zero-fill 8 MiB        1005.9 (960.9-1022.1)        948.8 (933.5-956.2)     2195.0 (1715.3-2711.2)       994.2 (978.4-1040.7)
  zero-fill 64 MiB        982.7 (906.1-1007.1)        937.1 (915.5-940.5)     2212.6 (1057.6-2764.9)      1017.6 (992.9-1103.6)
```

### Raw Output, Run 2 (at the commit; the benchmark's own output, cargo's build lines omitted)

```text
wal_growth: 3000 timed appends after 50, 5 rounds, fdatasync
filesystem: ext4 (/dev/root on /)

shape 1 x 200 B per commit; per round: mean / p50 / p99 us, commits/s
  round 0 per-append           2958.3    2874.4    5136.1       338
  round 0 set_len 1 MiB        1037.4     889.8    3376.1       964
  round 0 set_len 8 MiB        1030.7     882.8    3463.7       970
  round 0 set_len 64 MiB       1046.0     897.7    3355.2       956
  round 0 zero-fill 1 MiB       902.4     891.4    1044.6      1108
  round 0 zero-fill 8 MiB       897.5     892.5    1051.6      1114
  round 0 zero-fill 64 MiB      913.2     897.9    1619.4      1095
  round 1 set_len 1 MiB        1091.9     910.1    3617.4       916
  round 1 set_len 8 MiB        1091.2     906.7    3789.3       916
  round 1 set_len 64 MiB       1138.1     906.6    4114.7       879
  round 1 zero-fill 1 MiB       961.7     902.1    2784.4      1040
  round 1 zero-fill 8 MiB       957.1     903.8    2454.5      1045
  round 1 zero-fill 64 MiB      887.5     887.3    2051.1      1127
  round 1 per-append           2999.6    2807.8    4996.8       333
  round 2 set_len 8 MiB        1024.4     892.6    3325.5       976
  round 2 set_len 64 MiB       1027.2     892.1    3538.8       974
  round 2 zero-fill 1 MiB       914.1     897.0    1235.7      1094
  round 2 zero-fill 8 MiB       904.6     894.8    1065.2      1105
  round 2 zero-fill 64 MiB      901.0     896.6     987.5      1110
  round 2 per-append           2936.7    2856.4    4564.8       341
  round 2 set_len 1 MiB        1059.4     903.1    3524.4       944
  round 3 set_len 64 MiB       1045.4     886.0    3579.2       957
  round 3 zero-fill 1 MiB       927.1     898.2    2024.8      1079
  round 3 zero-fill 8 MiB       945.1     902.1    2170.3      1058
  round 3 zero-fill 64 MiB      938.8     902.0    2047.6      1065
  round 3 per-append           3163.9    2948.2    5503.5       316
  round 3 set_len 1 MiB        1119.3     907.3    3938.0       893
  round 3 set_len 8 MiB        1120.9     900.7    3992.2       892
  round 4 zero-fill 1 MiB       921.6     887.6    2172.4      1085
  round 4 zero-fill 8 MiB       885.7     881.4    1000.6      1129
  round 4 zero-fill 64 MiB      889.4     893.7     986.5      1124
  round 4 per-append           2832.4    2776.0    3711.8       353
  round 4 set_len 1 MiB        1036.6     899.9    3247.0       965
  round 4 set_len 8 MiB        1076.2     908.7    3591.4       929
  round 4 set_len 64 MiB       1073.6     910.4    3820.2       931
summary 1 x 200 B: median of rounds (min-max)
  growth                               mean us                     p50 us                     p99 us                  commits/s
  per-append            2958.3 (2832.4-3163.9)     2856.4 (2776.0-2948.2)     4996.8 (3711.8-5503.5)        338.0 (316.1-353.1)
  set_len 1 MiB         1059.4 (1036.6-1119.3)        903.1 (889.8-910.1)     3524.4 (3247.0-3938.0)        944.0 (893.4-964.7)
  set_len 8 MiB         1076.2 (1024.4-1120.9)        900.7 (882.8-908.7)     3591.4 (3325.5-3992.2)        929.2 (892.2-976.2)
  set_len 64 MiB        1046.0 (1027.2-1138.1)        897.7 (886.0-910.4)     3579.2 (3355.2-4114.7)        956.0 (878.7-973.6)
  zero-fill 1 MiB          921.6 (902.4-961.7)        897.0 (887.6-902.1)     2024.8 (1044.6-2784.4)     1085.1 (1039.8-1108.1)
  zero-fill 8 MiB          904.6 (885.7-957.1)        894.8 (881.4-903.8)     1065.2 (1000.6-2454.5)     1105.5 (1044.9-1129.0)
  zero-fill 64 MiB         901.0 (887.5-938.8)        896.6 (887.3-902.0)      1619.4 (986.5-2051.1)     1109.9 (1065.1-1126.8)

shape 16 x 200 B per commit; per round: mean / p50 / p99 us, commits/s
  round 0 per-append           3220.4    3097.4    5231.9       311
  round 0 set_len 1 MiB        3200.4    3048.9    5386.1       312
  round 0 set_len 8 MiB        3358.6    3131.6    6522.2       298
  round 0 set_len 64 MiB       3339.9    3208.3    6177.5       299
  round 0 zero-fill 1 MiB       865.2     910.7    2537.3      1156
  round 0 zero-fill 8 MiB       955.3     940.4    1361.9      1047
  round 0 zero-fill 64 MiB      887.0     923.1    1247.6      1127
  round 1 set_len 1 MiB        2956.1    3022.3    4770.0       338
  round 1 set_len 8 MiB        3095.7    3086.7    5126.3       323
  round 1 set_len 64 MiB       3262.4    3173.7    5480.0       307
  round 1 zero-fill 1 MiB      1015.4     937.0    2765.6       985
  round 1 zero-fill 8 MiB       997.7     938.6    2596.2      1002
  round 1 zero-fill 64 MiB      978.8     930.2    2606.0      1022
  round 1 per-append           3307.4    2998.6    5940.1       302
  round 2 set_len 8 MiB        3049.1    3035.0    5243.7       328
  round 2 set_len 64 MiB       2981.2    3010.3    4730.2       335
  round 2 zero-fill 1 MiB       962.9     932.1    1196.5      1039
  round 2 zero-fill 8 MiB       963.4     946.0    1535.1      1038
  round 2 zero-fill 64 MiB      940.3     932.8    1179.6      1063
  round 2 per-append           3130.4    2975.3    4959.2       319
  round 2 set_len 1 MiB        3328.5    3199.7    5932.1       300
  round 3 set_len 64 MiB       3403.0    3217.7    6240.9       294
  round 3 zero-fill 1 MiB       972.9     925.8    2199.4      1028
  round 3 zero-fill 8 MiB       946.1     927.1    1430.4      1057
  round 3 zero-fill 64 MiB      908.7     913.0    1013.4      1100
  round 3 per-append           3186.7    3076.4    5017.3       314
  round 3 set_len 1 MiB        3065.4    3066.5    4951.8       326
  round 3 set_len 8 MiB        3051.0    3032.9    4934.6       328
  round 4 zero-fill 1 MiB       987.3     941.6    2051.4      1013
  round 4 zero-fill 8 MiB       948.9     933.2    1346.8      1054
  round 4 zero-fill 64 MiB      875.9     911.0    1116.2      1142
  round 4 per-append           3491.8    3229.2    6091.7       286
  round 4 set_len 1 MiB        3451.3    3292.9    6302.9       290
  round 4 set_len 8 MiB        3196.5    3119.7    5374.6       313
  round 4 set_len 64 MiB       3543.9    3553.2    5622.3       282
summary 16 x 200 B: median of rounds (min-max)
  growth                               mean us                     p50 us                     p99 us                  commits/s
  per-append            3220.4 (3130.4-3491.8)     3076.4 (2975.3-3229.2)     5231.9 (4959.2-6091.7)        310.5 (286.4-319.4)
  set_len 1 MiB         3200.4 (2956.1-3451.3)     3066.5 (3022.3-3292.9)     5386.1 (4770.0-6302.9)        312.5 (289.7-338.3)
  set_len 8 MiB         3095.7 (3049.1-3358.6)     3086.7 (3032.9-3131.6)     5243.7 (4934.6-6522.2)        323.0 (297.7-328.0)
  set_len 64 MiB        3339.9 (2981.2-3543.9)     3208.3 (3010.3-3553.2)     5622.3 (4730.2-6240.9)        299.4 (282.2-335.4)
  zero-fill 1 MiB         972.9 (865.2-1015.4)        932.1 (910.7-941.6)     2199.4 (1196.5-2765.6)      1027.9 (984.9-1155.8)
  zero-fill 8 MiB          955.3 (946.1-997.7)        938.6 (927.1-946.0)     1430.4 (1346.8-2596.2)     1046.8 (1002.3-1056.9)
  zero-fill 64 MiB         908.7 (875.9-978.8)        923.1 (911.0-932.8)     1179.6 (1013.4-2606.0)     1100.5 (1021.6-1141.7)
```

### Raw Output, Run 1

```text
wal_growth: 3000 timed appends after 50, 5 rounds, fdatasync
filesystem: ext4 (/dev/root on /)

shape 1 x 200 B per commit; per round: mean / p50 / p99 us, commits/s
  round 0 per-append           2862.3    2794.0    4052.2       349
  round 0 set_len 1 MiB        1061.7     888.1    3607.8       942
  round 0 set_len 8 MiB        1097.8     895.8    4242.2       911
  round 0 set_len 64 MiB       1086.5     895.6    3960.2       920
  round 0 zero-fill 1 MiB       958.7     910.2    2485.8      1043
  round 0 zero-fill 8 MiB       961.3     899.4    2688.6      1040
  round 0 zero-fill 64 MiB      913.1     884.5    2763.8      1095
  round 1 set_len 1 MiB        1150.8     897.6    4182.2       869
  round 1 set_len 8 MiB        1147.1     901.4    3985.1       872
  round 1 set_len 64 MiB       1101.7     903.8    3836.0       908
  round 1 zero-fill 1 MiB       913.9     892.9    1354.9      1094
  round 1 zero-fill 8 MiB       907.3     895.9    1083.2      1102
  round 1 zero-fill 64 MiB      849.4     886.0    1062.2      1177
  round 1 per-append           2950.1    2891.5    3957.1       339
  round 2 set_len 8 MiB        1063.5     900.2    3640.9       940
  round 2 set_len 64 MiB       1045.9     896.4    3453.9       956
  round 2 zero-fill 1 MiB       902.2     892.7    1041.2      1108
  round 2 zero-fill 8 MiB       905.3     893.2    1132.5      1105
  round 2 zero-fill 64 MiB      831.2     882.5    1084.2      1203
  round 2 per-append           3176.4    3025.9    5148.4       315
  round 2 set_len 1 MiB        1125.7     911.0    3982.3       888
  round 3 set_len 64 MiB       1148.5     908.3    4049.0       871
  round 3 zero-fill 1 MiB       965.3     900.2    2765.6      1036
  round 3 zero-fill 8 MiB       963.4     900.9    2708.5      1038
  round 3 zero-fill 64 MiB      930.1     892.4    2848.1      1075
  round 3 per-append           3048.7    2890.7    5432.6       328
  round 3 set_len 1 MiB        1045.4     895.8    3580.3       957
  round 3 set_len 8 MiB        1049.3     893.7    3592.7       953
  round 4 zero-fill 1 MiB       905.9     892.3    1155.5      1104
  round 4 zero-fill 8 MiB       898.2     892.5     993.3      1113
  round 4 zero-fill 64 MiB      836.3     880.3     980.6      1196
  round 4 per-append           2988.0    2931.6    4031.2       335
  round 4 set_len 1 MiB        1076.5     905.2    3689.3       929
  round 4 set_len 8 MiB        1129.6     917.1    4160.0       885
  round 4 set_len 64 MiB       1130.9     913.8    4179.5       884
summary 1 x 200 B: median of rounds (min-max)
  growth                               mean us                     p50 us                     p99 us                  commits/s
  per-append            2988.0 (2862.3-3176.4)     2891.5 (2794.0-3025.9)     4052.2 (3957.1-5432.6)        334.7 (314.8-349.4)
  set_len 1 MiB         1076.5 (1045.4-1150.8)        897.6 (888.1-911.0)     3689.3 (3580.3-4182.2)        928.9 (869.0-956.5)
  set_len 8 MiB         1097.8 (1049.3-1147.1)        900.2 (893.7-917.1)     3985.1 (3592.7-4242.2)        910.9 (871.8-953.0)
  set_len 64 MiB        1101.7 (1045.9-1148.5)        903.8 (895.6-913.8)     3960.2 (3453.9-4179.5)        907.7 (870.7-956.1)
  zero-fill 1 MiB          913.9 (902.2-965.3)        892.9 (892.3-910.2)     1354.9 (1041.2-2765.6)     1094.2 (1036.0-1108.4)
  zero-fill 8 MiB          907.3 (898.2-963.4)        895.9 (892.5-900.9)      1132.5 (993.3-2708.5)     1102.2 (1038.0-1113.3)
  zero-fill 64 MiB         849.4 (831.2-930.1)        884.5 (880.3-892.4)      1084.2 (980.6-2848.1)     1177.3 (1075.1-1203.1)

shape 16 x 200 B per commit; per round: mean / p50 / p99 us, commits/s
  round 0 per-append           3660.4    3477.0    6182.7       273
  round 0 set_len 1 MiB        3584.0    3480.1    6260.1       279
  round 0 set_len 8 MiB        3357.2    3267.0    5608.6       298
  round 0 set_len 64 MiB       3624.3    3647.0    5822.3       276
  round 0 zero-fill 1 MiB      1160.0     946.0    2250.9       862
  round 0 zero-fill 8 MiB      1039.4     983.9    1812.7       962
  round 0 zero-fill 64 MiB      949.9     933.3    2290.6      1053
  round 1 set_len 1 MiB        3900.3    3710.6    7765.5       256
  round 1 set_len 8 MiB        3255.2    3075.6    6027.6       307
  round 1 set_len 64 MiB       3861.8    3492.2   12097.6       259
  round 1 zero-fill 1 MiB       992.1     938.2    1845.4      1008
  round 1 zero-fill 8 MiB       953.0     934.6    1475.1      1049
  round 1 zero-fill 64 MiB      927.8     926.1    1208.6      1078
  round 1 per-append           3591.3    3525.6    5020.3       278
  round 2 set_len 8 MiB        3521.8    3376.2    7186.2       284
  round 2 set_len 64 MiB       3647.0    3562.2    6438.4       274
  round 2 zero-fill 1 MiB      1068.3     944.9    4356.8       936
  round 2 zero-fill 8 MiB      1006.0     946.5    2587.4       994
  round 2 zero-fill 64 MiB      933.5     926.7    2650.0      1071
  round 2 per-append           3464.2    3337.3    5446.8       289
  round 2 set_len 1 MiB        3213.4    3164.6    4950.0       311
  round 3 set_len 64 MiB       3289.3    3288.7    4836.9       304
  round 3 zero-fill 1 MiB       970.1     937.4    1250.2      1031
  round 3 zero-fill 8 MiB       987.7     941.3    2291.8      1012
  round 3 zero-fill 64 MiB      930.3     925.6    2489.0      1075
  round 3 per-append           3655.8    3476.9    6211.0       274
  round 3 set_len 1 MiB        3577.5    3519.1    6242.3       280
  round 3 set_len 8 MiB        3327.9    3277.5    5699.6       300
  round 4 zero-fill 1 MiB       968.7     935.0    1201.3      1032
  round 4 zero-fill 8 MiB       953.5     936.9    1370.1      1049
  round 4 zero-fill 64 MiB      887.1     917.4    1068.0      1127
  round 4 per-append           3304.9    3195.4    4686.3       303
  round 4 set_len 1 MiB        3306.5    3228.4    5713.3       302
  round 4 set_len 8 MiB        3318.4    3213.4    5792.1       301
  round 4 set_len 64 MiB       3457.5    3379.7    6015.7       289
summary 16 x 200 B: median of rounds (min-max)
  growth                               mean us                     p50 us                     p99 us                  commits/s
  per-append            3591.3 (3304.9-3660.4)     3476.9 (3195.4-3525.6)     5446.8 (4686.3-6211.0)        278.4 (273.2-302.6)
  set_len 1 MiB         3577.5 (3213.4-3900.3)     3480.1 (3164.6-3710.6)     6242.3 (4950.0-7765.5)        279.5 (256.4-311.2)
  set_len 8 MiB         3327.9 (3255.2-3521.8)     3267.0 (3075.6-3376.2)     5792.1 (5608.6-7186.2)        300.5 (283.9-307.2)
  set_len 64 MiB        3624.3 (3289.3-3861.8)     3492.2 (3288.7-3647.0)    6015.7 (4836.9-12097.6)        275.9 (258.9-304.0)
  zero-fill 1 MiB         992.1 (968.7-1160.0)        938.2 (935.0-946.0)     1845.4 (1201.3-4356.8)      1008.0 (862.0-1032.3)
  zero-fill 8 MiB         987.7 (953.0-1039.4)        941.3 (934.6-983.9)     1812.7 (1370.1-2587.4)      1012.5 (962.1-1049.4)
  zero-fill 64 MiB         930.3 (887.1-949.9)        926.1 (917.4-933.3)     2290.6 (1068.0-2650.0)     1074.9 (1052.7-1127.3)
```
