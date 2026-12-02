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
- A cluster: this is one WAL in one process. The end-to-end comparison issue 1957 names (`rvisor-infra-data`'s `shared_object` bench) is not on `main` at this commit. It was run once the change had merged: see "End to End" at the end of this section.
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

### End to End: `shared_object` Before and After the Change (issue 1957)

`wal_growth` above times one WAL in one process. This is the comparison issue 1957 names: `rvisor-infra-data`'s `shared_object` benchmark, run on `main` just before this change and with it. The benchmark starts three nodes with Raft and `fdatasync` in one process over loopback and drives closed-loop clients on the leader for 2 s per row; it is described under "One object, many clients" in [`../rvisor-infra-data/BENCHMARKS.md`](../rvisor-infra-data/BENCHMARKS.md). The pair is recorded here because what it compares is this crate's WAL.

- **Command:** `cargo bench -p rvisor-infra-data --bench shared_object`, with no arguments, in two checkouts with a target directory each, alternated before, after, three times in one sitting (13:36Z to 13:51Z on 2026-12-02).
- **Commits:** before, `d441a81b44808f5c85fd8edbddfcb74f610ec40d` (`d441a81b`), the commit on `main` that precedes the change; after, `578f50dcd351494e639d52dd626ec99a182001f2` (`578f50dc`), the change as merged. The two differ in seven files: the WAL (`src/raft/wal.rs`, `src/raft/mod.rs`), `benches/wal_growth.rs`, `Cargo.toml`, `tests/raft_cluster.rs` and this file in this crate, and one test in `rvisor-infra-volume`. The benchmark's source and all of `rvisor-infra-data` are the same in both.
- **Toolchain / profile:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`, Cargo `bench` profile.
- **Machine:** the one described under "Environment & Metadata" above. The benchmark keeps its three Raft logs under the system temporary directory (`TMPDIR` was not set), which is on the same `ext4` root volume, so every `fdatasync` reaches that volume.
- **Load:** 1-minute load average at the start of the six runs, in order: 8.37, 12.60, 12.05, 18.68, 8.37, 7.93. Other builds and tests ran on the host throughout.
- **Outcome of the runs:** each of the six invocations printed all 30 rows, every row with `errors=0`. The exit status of the benchmark process was not captured (its output went through `tee`).

Median of the three runs (min–max). `commit_us` is the leader's mean time in the replicated commit per durable write, as the benchmark reports it.

| operation | clients | ops/s before | ops/s after | after / before | leader `commit_us` before | leader `commit_us` after |
|---|---:|---:|---:|---:|---:|---:|
| `counter_add` | 1 | 222 (213–237) | 815 (749–821) | 3.7 | 4,181 (3,913–4,376) | 1,153 (1,146–1,266) |
| `counter_add` | 4 | 235 (228–240) | 764 (757–770) | 3.3 | 4,127 (4,077–4,312) | 1,241 (1,198–1,244) |
| `counter_add` | 8 | 249 (228–256) | 724 (699–750) | 2.9 | 3,970 (3,827–4,305) | 1,291 (1,255–1,315) |
| `counter_add` | 16 | 257 (252–259) | 809 (801–822) | 3.1 | 3,854 (3,851–3,959) | 1,159 (1,151–1,184) |
| `counter_add` | 64 | 276 (271–283) | 817 (809–818) | 3.0 | 3,731 (3,657–3,825) | 1,181 (1,178–1,185) |
| `counter_add_own_object` | 1 | 247 (215–247) | 808 (732–810) | 3.3 | 3,946 (3,732–4,315) | 1,171 (1,157–1,270) |
| `counter_add_own_object` | 4 | 659 (611–694) | 2,202 (2,180–2,206) | 3.3 | 5,791 (5,550–6,291) | 1,636 (1,631–1,659) |
| `counter_add_own_object` | 8 | 1,230 (1,189–1,368) | 4,389 (4,301–4,437) | 3.6 | 6,203 (5,556–6,453) | 1,671 (1,648–1,692) |
| `counter_add_own_object` | 16 | 2,275 (2,262–2,645) | 8,704 (8,670–8,886) | 3.8 | 6,724 (5,750–6,829) | 1,698 (1,681–1,716) |
| `counter_add_own_object` | 64 | 8,117 (7,635–8,156) | 33,856 (33,442–33,877) | 4.2 | 7,669 (7,583–8,135) | 1,812 (1,803–1,835) |
| `dict_put` | 1 | 234 (230–244) | 756 (727–768) | 3.2 | 4,020 (3,839–4,051) | 1,217 (1,209–1,308) |
| `dict_put` | 4 | 246 (245–254) | 700 (683–702) | 2.8 | 3,980 (3,886–3,999) | 1,327 (1,325–1,343) |
| `dict_put` | 8 | 262 (237–272) | 708 (683–714) | 2.7 | 3,778 (3,633–4,166) | 1,327 (1,296–1,368) |
| `dict_put` | 16 | 255 (252–257) | 770 (669–782) | 3.0 | 3,883 (3,874–3,963) | 1,238 (1,211–1,392) |
| `dict_put` | 64 | 267 (262–270) | 744 (735–757) | 2.8 | 3,894 (3,847–3,968) | 1,301 (1,283–1,317) |
| `queue_put` | 1 | 232 (210–232) | 708 (701–753) | 3.1 | 4,006 (3,973–4,395) | 1,314 (1,238–1,322) |
| `queue_put` | 4 | 249 (223–249) | 672 (664–699) | 2.7 | 3,971 (3,955–4,439) | 1,373 (1,338–1,416) |
| `queue_put` | 8 | 248 (234–252) | 690 (641–720) | 2.8 | 3,974 (3,885–4,215) | 1,363 (1,304–1,466) |
| `queue_put` | 16 | 249 (240–254) | 729 (718–737) | 2.9 | 3,975 (3,902–4,160) | 1,296 (1,294–1,321) |
| `queue_put` | 64 | 248 (241–265) | 740 (731–783) | 3.0 | 4,198 (3,926–4,313) | 1,304 (1,236–1,326) |
| `queue_get_ack` | 1 | 135 (133–136) | 219 (216–220) | 1.6 | 5,783 (5,777–5,939) | 3,447 (3,342–3,678) |
| `queue_get_ack` | 4 | 156 (148–166) | 267 (246–278) | 1.7 | 6,267 (5,890–6,637) | 3,594 (3,473–3,962) |
| `queue_get_ack` | 8 | 177 (157–180) | 275 (274–278) | 1.6 | 5,583 (5,469–6,322) | 3,548 (3,497–3,550) |
| `queue_get_ack` | 16 | 159 (154–180) | 287 (268–289) | 1.8 | 6,343 (5,555–6,504) | 3,394 (3,376–3,645) |
| `queue_get_ack` | 64 | 175 (168–179) | 277 (268–295) | 1.6 | 6,068 (5,935–6,395) | 3,727 (3,496–3,859) |
| `queue_get_one_call` | 1 | 171 (165–176) | 271 (257–285) | 1.6 | 5,504 (5,491–5,678) | 3,433 (3,234–3,585) |
| `queue_get_one_call` | 4 | 188 (168–188) | 293 (279–296) | 1.6 | 5,266 (5,252–5,859) | 3,326 (3,272–3,529) |
| `queue_get_one_call` | 8 | 195 (176–196) | 286 (282–290) | 1.5 | 5,069 (5,037–5,659) | 3,434 (3,401–3,539) |
| `queue_get_one_call` | 16 | 181 (170–201) | 297 (265–312) | 1.6 | 5,549 (5,029–5,935) | 3,326 (3,173–3,746) |
| `queue_get_one_call` | 64 | 184 (162–210) | 307 (306–330) | 1.7 | 5,892 (5,150–6,517) | 3,348 (3,085–3,357) |

#### What It Shows

- **Every row separates.** In each of the 30 rows all three runs after the change have more operations per second than all three before it, and a lower commit time on the leader.
- **Writes that are one commit** (`counter_add`, `counter_add_own_object`, `dict_put`, `queue_put`): 2.7 to 4.2 times the operations per second. On `main` one object commits one write at a time, so the rows that share an object are flat over the number of clients: 210 to 283 per second before, 641 to 822 after, with the leader's commit time falling from 3.6–4.4 ms to 1.1–1.5 ms. With an object per client the commits are shared: at 64 clients, 8,117 per second before and 33,856 after.
- **The two queue reads** (`queue_get_ack`, `queue_get_one_call`): 1.5 to 1.8 times. Their commit time falls from 5.0–6.6 ms to 3.1–4.0 ms. Why a read's commit costs more than a put's on `main` was not looked at here.

#### The Same Pair on Top of Data's Shared Commits (Pull Request 2007, Not on `main`)

Pull request 2007 lets writes to one object share a commit. It was open when this was run, at head `1ad248353797c24766e6aeb4e3327232c5624d05` (`1ad24835`). The two trees are that head merged with each of the two commits above (`git checkout 1ad24835 && git merge d441a81b`, and the same with `578f50dc`); both merges are clean and their results differ in the same seven files. Neither merge is on a branch, so this pair measures code that is not committed as measured. It is here for context and decides nothing.

The same command, alternation, toolchain and machine, 13:55Z to 14:09Z the same day. Load at the start of the six runs: 11.11, 6.88, 7.89, 6.78, 6.87, 14.73. All 30 rows printed with `errors=0` in each run; exit status not captured, as above.

| operation | clients | ops/s before | ops/s after | after / before | leader `commit_us` before | leader `commit_us` after |
|---|---:|---:|---:|---:|---:|---:|
| `counter_add` | 1 | 232 (193–246) | 703 (691–721) | 3.0 | 3,990 (3,849–4,970) | 1,309 (1,276–1,325) |
| `counter_add` | 4 | 673 (642–682) | 2,128 (2,065–2,155) | 3.2 | 5,596 (5,497–5,852) | 1,622 (1,608–1,704) |
| `counter_add` | 8 | 1,267 (1,150–1,309) | 4,143 (4,076–4,393) | 3.3 | 6,033 (5,791–6,665) | 1,692 (1,599–1,728) |
| `counter_add` | 16 | 2,501 (2,350–2,584) | 8,312 (8,200–8,525) | 3.3 | 5,976 (5,727–6,363) | 1,677 (1,644–1,705) |
| `counter_add` | 64 | 8,653 (8,435–8,769) | 29,512 (29,063–30,559) | 3.4 | 6,434 (6,390–6,677) | 1,817 (1,698–1,846) |
| `counter_add_own_object` | 1 | 221 (221–267) | 723 (658–816) | 3.3 | 4,153 (3,558–4,165) | 1,281 (1,150–1,382) |
| `counter_add_own_object` | 4 | 672 (662–694) | 2,215 (2,011–2,453) | 3.3 | 5,682 (5,528–5,750) | 1,632 (1,521–1,759) |
| `counter_add_own_object` | 8 | 1,306 (1,217–1,361) | 4,193 (4,086–4,496) | 3.2 | 5,899 (5,621–6,249) | 1,738 (1,648–1,753) |
| `counter_add_own_object` | 16 | 2,497 (2,232–2,668) | 8,588 (8,101–8,690) | 3.4 | 6,149 (5,760–6,891) | 1,721 (1,699–1,840) |
| `counter_add_own_object` | 64 | 8,650 (8,356–8,720) | 33,428 (31,034–35,738) | 3.9 | 7,159 (7,083–7,426) | 1,829 (1,714–1,969) |
| `dict_put` | 1 | 248 (227–280) | 832 (816–843) | 3.4 | 3,744 (3,286–4,227) | 1,123 (1,115–1,143) |
| `dict_put` | 4 | 658 (590–673) | 2,188 (2,181–2,452) | 3.3 | 5,729 (5,653–6,423) | 1,597 (1,539–1,612) |
| `dict_put` | 8 | 1,316 (1,152–1,324) | 4,341 (4,339–4,363) | 3.3 | 5,689 (5,682–6,565) | 1,619 (1,615–1,668) |
| `dict_put` | 16 | 2,273 (2,113–2,452) | 8,412 (8,412–8,424) | 3.7 | 6,575 (6,095–7,133) | 1,637 (1,621–1,674) |
| `dict_put` | 64 | 7,360 (7,306–7,695) | 27,272 (27,265–27,914) | 3.7 | 7,717 (7,270–7,718) | 1,762 (1,735–1,821) |
| `queue_put` | 1 | 228 (217–242) | 774 (771–780) | 3.4 | 4,040 (3,872–4,230) | 1,197 (1,193–1,225) |
| `queue_put` | 4 | 600 (581–679) | 2,185 (2,022–2,211) | 3.6 | 6,254 (5,573–6,494) | 1,609 (1,602–1,772) |
| `queue_put` | 8 | 1,170 (1,144–1,240) | 4,324 (3,981–4,326) | 3.7 | 6,466 (6,080–6,588) | 1,623 (1,606–1,782) |
| `queue_put` | 16 | 2,295 (2,125–2,410) | 8,172 (7,771–8,372) | 3.6 | 6,558 (6,220–7,044) | 1,686 (1,626–1,786) |
| `queue_put` | 64 | 7,290 (7,276–7,506) | 25,835 (25,806–27,182) | 3.5 | 7,803 (7,642–7,847) | 1,876 (1,744–1,889) |
| `queue_get_ack` | 1 | 187 (183–227) | 586 (567–713) | 3.1 | 4,147 (3,539–4,152) | 1,315 (1,112–1,315) |
| `queue_get_ack` | 4 | 488 (486–571) | 1,561 (1,519–1,665) | 3.2 | 5,223 (4,441–5,281) | 1,484 (1,381–1,487) |
| `queue_get_ack` | 8 | 931 (819–946) | 2,662 (2,660–2,733) | 2.9 | 5,338 (5,254–6,148) | 1,580 (1,510–1,594) |
| `queue_get_ack` | 16 | 1,579 (1,062–1,703) | 4,973 (4,708–4,984) | 3.1 | 5,744 (5,139–8,912) | 1,551 (1,528–1,626) |
| `queue_get_ack` | 64 | 4,719 (4,602–5,215) | 16,724 (15,429–16,868) | 3.5 | 6,301 (5,659–6,614) | 1,539 (1,531–1,659) |
| `queue_get_one_call` | 1 | 236 (225–241) | 773 (708–773) | 3.3 | 4,038 (3,892–4,102) | 1,203 (1,197–1,306) |
| `queue_get_one_call` | 4 | 676 (564–686) | 2,181 (2,146–2,182) | 3.2 | 5,642 (5,526–6,686) | 1,630 (1,627–1,635) |
| `queue_get_one_call` | 8 | 1,326 (1,288–1,346) | 4,288 (4,087–4,299) | 3.2 | 5,676 (5,563–5,783) | 1,620 (1,608–1,753) |
| `queue_get_one_call` | 16 | 2,465 (2,290–2,626) | 8,509 (8,051–8,543) | 3.5 | 6,024 (5,607–6,571) | 1,630 (1,605–1,720) |
| `queue_get_one_call` | 64 | 8,488 (7,981–8,515) | 27,731 (26,137–28,262) | 3.3 | 6,531 (6,446–6,964) | 1,842 (1,675–1,844) |

- **Every row separates here too,** in operations per second and in commit time.
- With shared commits the rows that share an object scale with the number of clients, and the WAL change multiplies every one of them by 2.9 to 3.9: `queue_put` at 64 clients goes from 7,290 to 25,835 per second, `queue_get_ack` at 64 clients from 4,719 to 16,724. The leader's commit time falls from 3.3–8.9 ms to 1.1–2.0 ms.

#### Decided

- Nothing new. `WalGrowth::DEFAULT` was decided by `wal_growth` above. This pair shows that the gain reaches a durable data write end to end on this volume, which is the comparison issue 1957 named.

#### Not Measured

- Voters on separate machines, each with its own volume. A comparison of that shape was posted on issue 1957; it is not recorded in this file.
- A machine with no other load, another filesystem, another device.
- The exit status of each invocation.
- The cost of a queue read's commit against a put's.

#### Raw Output, `main` Before and After

Lines that start with `===` and the two `build=` lines are from the wrapper that alternated the runs (the start time and the load average of each run); the rest is the benchmark's own output. Cargo's lines went to a discarded stderr.

```text
before d441a81b build=0 rustc=rustc 1.100.0 (0ef1bc386 2026-11-09)
after 578f50dc build=0 rustc=rustc 1.100.0 (0ef1bc386 2026-11-09)
=== pair 1 before d441a81b 13:36:09Z loadavg 8.37 6.32 6.28
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     222 client mean_us=    4494 p50_us=   4443 p99_us=   6800 | gate_us=       0 commit_us=   4181 rest_us=    313 | commits=445 gate_waits=445 errors=0
counter_add        clients=4   ops/s=     228 client mean_us=   17518 p50_us=  16321 p99_us=  62762 | gate_us=   13027 commit_us=   4312 rest_us=    180 | commits=458 gate_waits=458 errors=0
counter_add        clients=8   ops/s=     249 client mean_us=   32176 p50_us=  31855 p99_us= 167449 | gate_us=   28034 commit_us=   3970 rest_us=    172 | commits=501 gate_waits=501 errors=0
counter_add        clients=16  ops/s=     259 client mean_us=   61772 p50_us=  62450 p99_us= 185357 | gate_us=   57712 commit_us=   3851 rest_us=    210 | commits=526 gate_waits=526 errors=0
counter_add        clients=64  ops/s=     283 client mean_us=  225831 p50_us= 240404 p99_us= 957656 | gate_us=  221982 commit_us=   3657 rest_us=    192 | commits=602 gate_waits=602 errors=0
counter_add_own_object clients=1   ops/s=     247 client mean_us=    4055 p50_us=   4015 p99_us=   6122 | gate_us=       0 commit_us=   3732 rest_us=    323 | commits=494 gate_waits=494 errors=0
counter_add_own_object clients=4   ops/s=     694 client mean_us=    5761 p50_us=   5629 p99_us=   8214 | gate_us=       0 commit_us=   5550 rest_us=    211 | commits=1389 gate_waits=1389 errors=0
counter_add_own_object clients=8   ops/s=    1368 client mean_us=    5846 p50_us=   5705 p99_us=   8683 | gate_us=       0 commit_us=   5556 rest_us=    290 | commits=2741 gate_waits=2741 errors=0
counter_add_own_object clients=16  ops/s=    2645 client mean_us=    6048 p50_us=   5809 p99_us=   8807 | gate_us=       0 commit_us=   5750 rest_us=    298 | commits=5304 gate_waits=5304 errors=0
counter_add_own_object clients=64  ops/s=    8156 client mean_us=    7846 p50_us=   7411 p99_us=  18805 | gate_us=       0 commit_us=   7583 rest_us=    263 | commits=16341 gate_waits=16341 errors=0
dict_put           clients=1   ops/s=     230 client mean_us=    4340 p50_us=   4258 p99_us=   6727 | gate_us=       0 commit_us=   4051 rest_us=    288 | commits=461 gate_waits=461 errors=0
dict_put           clients=4   ops/s=     245 client mean_us=   16324 p50_us=  16019 p99_us=  64145 | gate_us=   12088 commit_us=   3999 rest_us=    237 | commits=492 gate_waits=492 errors=0
dict_put           clients=8   ops/s=     237 client mean_us=   33743 p50_us=  33505 p99_us= 120321 | gate_us=   29365 commit_us=   4166 rest_us=    212 | commits=478 gate_waits=478 errors=0
dict_put           clients=16  ops/s=     252 client mean_us=   63512 p50_us=  63653 p99_us= 188093 | gate_us=   59336 commit_us=   3963 rest_us=    213 | commits=512 gate_waits=512 errors=0
dict_put           clients=64  ops/s=     262 client mean_us=  243949 p50_us= 256863 p99_us= 817151 | gate_us=  239789 commit_us=   3968 rest_us=    192 | commits=559 gate_waits=559 errors=0
queue_put          clients=1   ops/s=     232 client mean_us=    4301 p50_us=   4074 p99_us=   7863 | gate_us=       0 commit_us=   4006 rest_us=    295 | commits=465 gate_waits=465 errors=0
queue_put          clients=4   ops/s=     223 client mean_us=   17918 p50_us=  16260 p99_us=  72691 | gate_us=   13334 commit_us=   4439 rest_us=    146 | commits=448 gate_waits=448 errors=0
queue_put          clients=8   ops/s=     252 client mean_us=   31730 p50_us=  31620 p99_us=  83628 | gate_us=   27583 commit_us=   3885 rest_us=    263 | commits=509 gate_waits=509 errors=0
queue_put          clients=16  ops/s=     254 client mean_us=   63108 p50_us=  64034 p99_us= 188378 | gate_us=   58956 commit_us=   3902 rest_us=    250 | commits=514 gate_waits=514 errors=0
queue_put          clients=64  ops/s=     248 client mean_us=  257779 p50_us= 258743 p99_us=1145132 | gate_us=  253414 commit_us=   4198 rest_us=    167 | commits=531 gate_waits=531 errors=0
queue_get_ack      clients=1   ops/s=     135 client mean_us=    7395 p50_us=   7391 p99_us=   9132 | gate_us=       0 commit_us=   5783 rest_us=   1613 | commits=271 gate_waits=271 errors=0
queue_get_ack      clients=4   ops/s=     148 client mean_us=   27002 p50_us=  27044 p99_us=  33742 | gate_us=   18140 commit_us=   6637 rest_us=   2225 | commits=298 gate_waits=298 errors=0
queue_get_ack      clients=8   ops/s=     177 client mean_us=   45277 p50_us=  44950 p99_us=  54263 | gate_us=   37407 commit_us=   5583 rest_us=   2287 | commits=357 gate_waits=357 errors=0
queue_get_ack      clients=16  ops/s=     154 client mean_us=  103977 p50_us= 104205 p99_us= 150691 | gate_us=   94507 commit_us=   6504 rest_us=   2967 | commits=315 gate_waits=315 errors=0
queue_get_ack      clients=64  ops/s=     175 client mean_us=  365750 p50_us= 376059 p99_us= 492771 | gate_us=  357467 commit_us=   6068 rest_us=   2214 | commits=382 gate_waits=382 errors=0
queue_get_one_call clients=1   ops/s=     176 client mean_us=    5669 p50_us=   5564 p99_us=   8354 | gate_us=       0 commit_us=   5491 rest_us=    179 | commits=354 gate_waits=354 errors=0
queue_get_one_call clients=4   ops/s=     188 client mean_us=   21313 p50_us=  20882 p99_us=  57480 | gate_us=   15810 commit_us=   5266 rest_us=    237 | commits=377 gate_waits=377 errors=0
queue_get_one_call clients=8   ops/s=     195 client mean_us=   40970 p50_us=  40785 p99_us= 122062 | gate_us=   35644 commit_us=   5069 rest_us=    257 | commits=394 gate_waits=394 errors=0
queue_get_one_call clients=16  ops/s=     201 client mean_us=   79565 p50_us=  80158 p99_us= 304172 | gate_us=   74383 commit_us=   5029 rest_us=    153 | commits=411 gate_waits=411 errors=0
queue_get_one_call clients=64  ops/s=     210 client mean_us=  305446 p50_us= 324854 p99_us= 962406 | gate_us=  300092 commit_us=   5150 rest_us=    203 | commits=458 gate_waits=458 errors=0
=== pair 1 after 578f50dc 13:39:09Z loadavg 12.60 8.86 7.21
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     815 client mean_us=    1226 p50_us=   1142 p99_us=   2096 | gate_us=       0 commit_us=   1153 rest_us=     73 | commits=1632 gate_waits=1632 errors=0
counter_add        clients=4   ops/s=     770 client mean_us=    5197 p50_us=   5136 p99_us=  18675 | gate_us=    3728 commit_us=   1198 rest_us=    271 | commits=1541 gate_waits=1541 errors=0
counter_add        clients=8   ops/s=     750 client mean_us=   10672 p50_us=  10399 p99_us=  42448 | gate_us=    9225 commit_us=   1255 rest_us=    192 | commits=1503 gate_waits=1503 errors=0
counter_add        clients=16  ops/s=     809 client mean_us=   19785 p50_us=  19445 p99_us=  74546 | gate_us=   18423 commit_us=   1159 rest_us=    203 | commits=1626 gate_waits=1626 errors=0
counter_add        clients=64  ops/s=     817 client mean_us=   78356 p50_us=  78708 p99_us= 389545 | gate_us=   77001 commit_us=   1178 rest_us=    177 | commits=1664 gate_waits=1664 errors=0
counter_add_own_object clients=1   ops/s=     732 client mean_us=    1366 p50_us=   1175 p99_us=   3273 | gate_us=       0 commit_us=   1270 rest_us=     96 | commits=1464 gate_waits=1464 errors=0
counter_add_own_object clients=4   ops/s=    2180 client mean_us=    1834 p50_us=   1798 p99_us=   2558 | gate_us=       0 commit_us=   1631 rest_us=    203 | commits=4362 gate_waits=4362 errors=0
counter_add_own_object clients=8   ops/s=    4437 client mean_us=    1802 p50_us=   1783 p99_us=   2549 | gate_us=       0 commit_us=   1648 rest_us=    154 | commits=8881 gate_waits=8881 errors=0
counter_add_own_object clients=16  ops/s=    8886 client mean_us=    1800 p50_us=   1787 p99_us=   2484 | gate_us=       0 commit_us=   1681 rest_us=    118 | commits=17779 gate_waits=17779 errors=0
counter_add_own_object clients=64  ops/s=   33856 client mean_us=    1890 p50_us=   1836 p99_us=   3186 | gate_us=       0 commit_us=   1803 rest_us=     86 | commits=67744 gate_waits=67744 errors=0
dict_put           clients=1   ops/s=     727 client mean_us=    1375 p50_us=   1142 p99_us=   3796 | gate_us=       0 commit_us=   1308 rest_us=     66 | commits=1455 gate_waits=1455 errors=0
dict_put           clients=4   ops/s=     683 client mean_us=    5854 p50_us=   5568 p99_us=  21764 | gate_us=    4203 commit_us=   1343 rest_us=    309 | commits=1368 gate_waits=1368 errors=0
dict_put           clients=8   ops/s=     714 client mean_us=   11211 p50_us=  10200 p99_us=  50340 | gate_us=    9705 commit_us=   1327 rest_us=    179 | commits=1431 gate_waits=1431 errors=0
dict_put           clients=16  ops/s=     669 client mean_us=   23907 p50_us=  22363 p99_us=  86077 | gate_us=   22274 commit_us=   1392 rest_us=    241 | commits=1345 gate_waits=1345 errors=0
dict_put           clients=64  ops/s=     735 client mean_us=   87054 p50_us=  89106 p99_us= 359730 | gate_us=   85548 commit_us=   1317 rest_us=    189 | commits=1504 gate_waits=1504 errors=0
queue_put          clients=1   ops/s=     708 client mean_us=    1412 p50_us=   1168 p99_us=   4119 | gate_us=       0 commit_us=   1314 rest_us=     98 | commits=1416 gate_waits=1416 errors=0
queue_put          clients=4   ops/s=     664 client mean_us=    6025 p50_us=   5326 p99_us=  25865 | gate_us=    4372 commit_us=   1416 rest_us=    236 | commits=1330 gate_waits=1330 errors=0
queue_put          clients=8   ops/s=     720 client mean_us=   11116 p50_us=  10500 p99_us=  40918 | gate_us=    9590 commit_us=   1304 rest_us=    222 | commits=1443 gate_waits=1443 errors=0
queue_put          clients=16  ops/s=     729 client mean_us=   21938 p50_us=  20783 p99_us=  84561 | gate_us=   20423 commit_us=   1294 rest_us=    220 | commits=1467 gate_waits=1467 errors=0
queue_put          clients=64  ops/s=     783 client mean_us=   81708 p50_us=  82227 p99_us= 401842 | gate_us=   80304 commit_us=   1236 rest_us=    169 | commits=1596 gate_waits=1596 errors=0
queue_get_ack      clients=1   ops/s=     216 client mean_us=    4635 p50_us=   4629 p99_us=   5607 | gate_us=       0 commit_us=   3342 rest_us=   1292 | commits=432 gate_waits=432 errors=0
queue_get_ack      clients=4   ops/s=     267 client mean_us=   14978 p50_us=  14910 p99_us=  27898 | gate_us=    8654 commit_us=   3594 rest_us=   2730 | commits=536 gate_waits=536 errors=0
queue_get_ack      clients=8   ops/s=     274 client mean_us=   29146 p50_us=  29008 p99_us=  54640 | gate_us=   23043 commit_us=   3548 rest_us=   2556 | commits=553 gate_waits=553 errors=0
queue_get_ack      clients=16  ops/s=     268 client mean_us=   59640 p50_us=  60485 p99_us= 120845 | gate_us=   53272 commit_us=   3645 rest_us=   2723 | commits=545 gate_waits=545 errors=0
queue_get_ack      clients=64  ops/s=     268 client mean_us=  239285 p50_us= 253934 p99_us= 512802 | gate_us=  232790 commit_us=   3859 rest_us=   2636 | commits=570 gate_waits=570 errors=0
queue_get_one_call clients=1   ops/s=     257 client mean_us=    3884 p50_us=   3866 p99_us=   5010 | gate_us=       0 commit_us=   3585 rest_us=    299 | commits=515 gate_waits=515 errors=0
queue_get_one_call clients=4   ops/s=     279 client mean_us=   14375 p50_us=   4493 p99_us= 109752 | gate_us=   10726 commit_us=   3529 rest_us=    120 | commits=559 gate_waits=559 errors=0
queue_get_one_call clients=8   ops/s=     282 client mean_us=   28370 p50_us=  27358 p99_us=  75358 | gate_us=   24665 commit_us=   3539 rest_us=    166 | commits=570 gate_waits=570 errors=0
queue_get_one_call clients=16  ops/s=     265 client mean_us=   60286 p50_us=  58067 p99_us= 304431 | gate_us=   56369 commit_us=   3746 rest_us=    171 | commits=539 gate_waits=539 errors=0
queue_get_one_call clients=64  ops/s=     307 client mean_us=  208542 p50_us= 214340 p99_us= 650112 | gate_us=  204987 commit_us=   3348 rest_us=    207 | commits=644 gate_waits=644 errors=0
=== pair 2 before d441a81b 13:41:00Z loadavg 12.05 9.33 7.54
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     237 client mean_us=    4222 p50_us=   4165 p99_us=   5744 | gate_us=       0 commit_us=   3913 rest_us=    309 | commits=474 gate_waits=474 errors=0
counter_add        clients=4   ops/s=     235 client mean_us=   16999 p50_us=  16959 p99_us=  45996 | gate_us=   12547 commit_us=   4127 rest_us=    326 | commits=472 gate_waits=472 errors=0
counter_add        clients=8   ops/s=     228 client mean_us=   35028 p50_us=  32154 p99_us= 144982 | gate_us=   30499 commit_us=   4305 rest_us=    224 | commits=460 gate_waits=460 errors=0
counter_add        clients=16  ops/s=     257 client mean_us=   62240 p50_us=  63333 p99_us= 184087 | gate_us=   58146 commit_us=   3854 rest_us=    240 | commits=523 gate_waits=523 errors=0
counter_add        clients=64  ops/s=     271 client mean_us=  236800 p50_us= 249977 p99_us= 982892 | gate_us=  232760 commit_us=   3825 rest_us=    216 | commits=573 gate_waits=573 errors=0
counter_add_own_object clients=1   ops/s=     215 client mean_us=    4653 p50_us=   4648 p99_us=   6984 | gate_us=       0 commit_us=   4315 rest_us=    338 | commits=430 gate_waits=430 errors=0
counter_add_own_object clients=4   ops/s=     611 client mean_us=    6542 p50_us=   6449 p99_us=   8504 | gate_us=       0 commit_us=   6291 rest_us=    251 | commits=1224 gate_waits=1224 errors=0
counter_add_own_object clients=8   ops/s=    1189 client mean_us=    6730 p50_us=   7128 p99_us=   9338 | gate_us=       0 commit_us=   6453 rest_us=    277 | commits=2381 gate_waits=2381 errors=0
counter_add_own_object clients=16  ops/s=    2275 client mean_us=    7033 p50_us=   7351 p99_us=   8683 | gate_us=       0 commit_us=   6724 rest_us=    309 | commits=4554 gate_waits=4554 errors=0
counter_add_own_object clients=64  ops/s=    7635 client mean_us=    8382 p50_us=   7750 p99_us=  15992 | gate_us=       0 commit_us=   8135 rest_us=    247 | commits=15308 gate_waits=15308 errors=0
dict_put           clients=1   ops/s=     244 client mean_us=    4098 p50_us=   4033 p99_us=   6533 | gate_us=       0 commit_us=   3839 rest_us=    259 | commits=488 gate_waits=488 errors=0
dict_put           clients=4   ops/s=     254 client mean_us=   15731 p50_us=  15500 p99_us=  55663 | gate_us=   11694 commit_us=   3886 rest_us=    151 | commits=510 gate_waits=510 errors=0
dict_put           clients=8   ops/s=     262 client mean_us=   30553 p50_us=  30505 p99_us= 118927 | gate_us=   26598 commit_us=   3778 rest_us=    177 | commits=528 gate_waits=528 errors=0
dict_put           clients=16  ops/s=     255 client mean_us=   62735 p50_us=  63486 p99_us= 240105 | gate_us=   58638 commit_us=   3883 rest_us=    215 | commits=517 gate_waits=517 errors=0
dict_put           clients=64  ops/s=     270 client mean_us=  237391 p50_us= 249572 p99_us=1014395 | gate_us=  233353 commit_us=   3847 rest_us=    191 | commits=573 gate_waits=573 errors=0
queue_put          clients=1   ops/s=     210 client mean_us=    4757 p50_us=   4629 p99_us=   7619 | gate_us=       0 commit_us=   4395 rest_us=    362 | commits=421 gate_waits=421 errors=0
queue_put          clients=4   ops/s=     249 client mean_us=   16089 p50_us=   4671 p99_us= 128936 | gate_us=   11989 commit_us=   3955 rest_us=    145 | commits=499 gate_waits=499 errors=0
queue_put          clients=8   ops/s=     234 client mean_us=   34231 p50_us=  33998 p99_us= 126561 | gate_us=   29773 commit_us=   4215 rest_us=    243 | commits=472 gate_waits=472 errors=0
queue_put          clients=16  ops/s=     240 client mean_us=   66627 p50_us=  66450 p99_us= 324609 | gate_us=   62305 commit_us=   4160 rest_us=    162 | commits=489 gate_waits=489 errors=0
queue_put          clients=64  ops/s=     241 client mean_us=  265137 p50_us= 259100 p99_us= 917189 | gate_us=  260603 commit_us=   4313 rest_us=    220 | commits=514 gate_waits=514 errors=0
queue_get_ack      clients=1   ops/s=     136 client mean_us=    7377 p50_us=   7412 p99_us=   9412 | gate_us=       0 commit_us=   5777 rest_us=   1600 | commits=272 gate_waits=272 errors=0
queue_get_ack      clients=4   ops/s=     166 client mean_us=   24065 p50_us=  23943 p99_us=  27382 | gate_us=   15564 commit_us=   5890 rest_us=   2611 | commits=334 gate_waits=334 errors=0
queue_get_ack      clients=8   ops/s=     157 client mean_us=   50954 p50_us=  51714 p99_us=  59925 | gate_us=   42876 commit_us=   6322 rest_us=   1756 | commits=318 gate_waits=318 errors=0
queue_get_ack      clients=16  ops/s=     159 client mean_us=  100852 p50_us= 102236 p99_us= 118663 | gate_us=   92402 commit_us=   6343 rest_us=   2108 | commits=325 gate_waits=325 errors=0
queue_get_ack      clients=64  ops/s=     179 client mean_us=  356960 p50_us= 387278 p99_us= 403903 | gate_us=  348985 commit_us=   5935 rest_us=   2040 | commits=392 gate_waits=392 errors=0
queue_get_one_call clients=1   ops/s=     165 client mean_us=    6056 p50_us=   5996 p99_us=   8520 | gate_us=       0 commit_us=   5678 rest_us=    378 | commits=331 gate_waits=331 errors=0
queue_get_one_call clients=4   ops/s=     168 client mean_us=   23733 p50_us=  22919 p99_us= 146785 | gate_us=   17688 commit_us=   5859 rest_us=    185 | commits=339 gate_waits=339 errors=0
queue_get_one_call clients=8   ops/s=     176 client mean_us=   45341 p50_us=  45690 p99_us= 163464 | gate_us=   39455 commit_us=   5659 rest_us=    227 | commits=357 gate_waits=357 errors=0
queue_get_one_call clients=16  ops/s=     170 client mean_us=   94145 p50_us=  94935 p99_us= 397137 | gate_us=   87983 commit_us=   5935 rest_us=    226 | commits=348 gate_waits=348 errors=0
queue_get_one_call clients=64  ops/s=     162 client mean_us=  394266 p50_us= 360380 p99_us=1418789 | gate_us=  387505 commit_us=   6517 rest_us=    244 | commits=351 gate_waits=351 errors=0
=== pair 2 after 578f50dc 13:44:07Z loadavg 18.68 10.95 8.35
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     821 client mean_us=    1217 p50_us=   1120 p99_us=   2206 | gate_us=       0 commit_us=   1146 rest_us=     71 | commits=1643 gate_waits=1643 errors=0
counter_add        clients=4   ops/s=     757 client mean_us=    5288 p50_us=   4568 p99_us=  35248 | gate_us=    3885 commit_us=   1241 rest_us=    161 | commits=1515 gate_waits=1515 errors=0
counter_add        clients=8   ops/s=     724 client mean_us=   11046 p50_us=  10474 p99_us=  66118 | gate_us=    9575 commit_us=   1291 rest_us=    180 | commits=1454 gate_waits=1454 errors=0
counter_add        clients=16  ops/s=     822 client mean_us=   19456 p50_us=  18571 p99_us= 128858 | gate_us=   18174 commit_us=   1151 rest_us=    131 | commits=1654 gate_waits=1654 errors=0
counter_add        clients=64  ops/s=     809 client mean_us=   79113 p50_us=  79320 p99_us= 325764 | gate_us=   77738 commit_us=   1185 rest_us=    191 | commits=1653 gate_waits=1653 errors=0
counter_add_own_object clients=1   ops/s=     808 client mean_us=    1237 p50_us=   1140 p99_us=   2355 | gate_us=       0 commit_us=   1157 rest_us=     80 | commits=1617 gate_waits=1617 errors=0
counter_add_own_object clients=4   ops/s=    2202 client mean_us=    1815 p50_us=   1783 p99_us=   2819 | gate_us=       0 commit_us=   1659 rest_us=    156 | commits=4407 gate_waits=4407 errors=0
counter_add_own_object clients=8   ops/s=    4301 client mean_us=    1859 p50_us=   1792 p99_us=   2582 | gate_us=       0 commit_us=   1692 rest_us=    167 | commits=8605 gate_waits=8605 errors=0
counter_add_own_object clients=16  ops/s=    8704 client mean_us=    1838 p50_us=   1805 p99_us=   2792 | gate_us=       0 commit_us=   1716 rest_us=    122 | commits=17414 gate_waits=17414 errors=0
counter_add_own_object clients=64  ops/s=   33877 client mean_us=    1889 p50_us=   1837 p99_us=   3420 | gate_us=       0 commit_us=   1812 rest_us=     76 | commits=67786 gate_waits=67786 errors=0
dict_put           clients=1   ops/s=     756 client mean_us=    1322 p50_us=   1185 p99_us=   2384 | gate_us=       0 commit_us=   1217 rest_us=    105 | commits=1512 gate_waits=1512 errors=0
dict_put           clients=4   ops/s=     700 client mean_us=    5710 p50_us=   5282 p99_us=  23389 | gate_us=    4126 commit_us=   1325 rest_us=    259 | commits=1403 gate_waits=1403 errors=0
dict_put           clients=8   ops/s=     683 client mean_us=   11704 p50_us=  11425 p99_us=  38994 | gate_us=   10103 commit_us=   1368 rest_us=    233 | commits=1370 gate_waits=1370 errors=0
dict_put           clients=16  ops/s=     770 client mean_us=   20780 p50_us=  19267 p99_us=  91505 | gate_us=   19384 commit_us=   1238 rest_us=    158 | commits=1547 gate_waits=1547 errors=0
dict_put           clients=64  ops/s=     744 client mean_us=   86002 p50_us=  86710 p99_us= 436527 | gate_us=   84514 commit_us=   1301 rest_us=    187 | commits=1522 gate_waits=1522 errors=0
queue_put          clients=1   ops/s=     701 client mean_us=    1426 p50_us=   1181 p99_us=   4247 | gate_us=       0 commit_us=   1322 rest_us=    104 | commits=1402 gate_waits=1402 errors=0
queue_put          clients=4   ops/s=     672 client mean_us=    5954 p50_us=   5459 p99_us=  21645 | gate_us=    4318 commit_us=   1373 rest_us=    263 | commits=1345 gate_waits=1345 errors=0
queue_put          clients=8   ops/s=     641 client mean_us=   12478 p50_us=  11200 p99_us=  47475 | gate_us=   10804 commit_us=   1466 rest_us=    208 | commits=1290 gate_waits=1290 errors=0
queue_put          clients=16  ops/s=     737 client mean_us=   21708 p50_us=  19489 p99_us= 113868 | gate_us=   20256 commit_us=   1296 rest_us=    156 | commits=1481 gate_waits=1481 errors=0
queue_put          clients=64  ops/s=     731 client mean_us=   87544 p50_us=  87145 p99_us= 287660 | gate_us=   86029 commit_us=   1326 rest_us=    189 | commits=1493 gate_waits=1493 errors=0
queue_get_ack      clients=1   ops/s=     220 client mean_us=    4536 p50_us=   4510 p99_us=   5653 | gate_us=       0 commit_us=   3447 rest_us=   1089 | commits=441 gate_waits=441 errors=0
queue_get_ack      clients=4   ops/s=     278 client mean_us=   14414 p50_us=  14482 p99_us=  22508 | gate_us=    8880 commit_us=   3473 rest_us=   2061 | commits=557 gate_waits=557 errors=0
queue_get_ack      clients=8   ops/s=     278 client mean_us=   28808 p50_us=  28753 p99_us=  54548 | gate_us=   22996 commit_us=   3497 rest_us=   2314 | commits=559 gate_waits=559 errors=0
queue_get_ack      clients=16  ops/s=     289 client mean_us=   55407 p50_us=  56018 p99_us= 107608 | gate_us=   49656 commit_us=   3376 rest_us=   2376 | commits=585 gate_waits=585 errors=0
queue_get_ack      clients=64  ops/s=     295 client mean_us=  216924 p50_us= 220798 p99_us= 464919 | gate_us=  211143 commit_us=   3496 rest_us=   2285 | commits=631 gate_waits=631 errors=0
queue_get_one_call clients=1   ops/s=     271 client mean_us=    3696 p50_us=   3690 p99_us=   4659 | gate_us=       0 commit_us=   3433 rest_us=    263 | commits=542 gate_waits=542 errors=0
queue_get_one_call clients=4   ops/s=     296 client mean_us=   13497 p50_us=  13373 p99_us=  35914 | gate_us=    9986 commit_us=   3272 rest_us=    239 | commits=595 gate_waits=595 errors=0
queue_get_one_call clients=8   ops/s=     290 client mean_us=   27612 p50_us=  27321 p99_us= 127719 | gate_us=   23998 commit_us=   3401 rest_us=    213 | commits=584 gate_waits=584 errors=0
queue_get_one_call clients=16  ops/s=     312 client mean_us=   51276 p50_us=  51177 p99_us= 149373 | gate_us=   47883 commit_us=   3173 rest_us=    220 | commits=632 gate_waits=632 errors=0
queue_get_one_call clients=64  ops/s=     306 client mean_us=  208931 p50_us= 218569 p99_us= 662314 | gate_us=  205376 commit_us=   3357 rest_us=    199 | commits=645 gate_waits=645 errors=0
=== pair 3 before d441a81b 13:45:57Z loadavg 8.37 9.44 8.09
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     213 client mean_us=    4691 p50_us=   4503 p99_us=   7634 | gate_us=       0 commit_us=   4376 rest_us=    315 | commits=427 gate_waits=427 errors=0
counter_add        clients=4   ops/s=     240 client mean_us=   16647 p50_us=  16363 p99_us=  36934 | gate_us=   12281 commit_us=   4077 rest_us=    288 | commits=482 gate_waits=482 errors=0
counter_add        clients=8   ops/s=     256 client mean_us=   31214 p50_us=  30136 p99_us=  83689 | gate_us=   27103 commit_us=   3827 rest_us=    284 | commits=516 gate_waits=516 errors=0
counter_add        clients=16  ops/s=     252 client mean_us=   63433 p50_us=  63828 p99_us= 183228 | gate_us=   59246 commit_us=   3959 rest_us=    228 | commits=515 gate_waits=515 errors=0
counter_add        clients=64  ops/s=     276 client mean_us=  231556 p50_us= 238902 p99_us= 945023 | gate_us=  227606 commit_us=   3731 rest_us=    219 | commits=583 gate_waits=583 errors=0
counter_add_own_object clients=1   ops/s=     247 client mean_us=    4044 p50_us=   3966 p99_us=   6410 | gate_us=       0 commit_us=   3946 rest_us=     98 | commits=495 gate_waits=495 errors=0
counter_add_own_object clients=4   ops/s=     659 client mean_us=    6065 p50_us=   5869 p99_us=   8948 | gate_us=       0 commit_us=   5791 rest_us=    274 | commits=1321 gate_waits=1321 errors=0
counter_add_own_object clients=8   ops/s=    1230 client mean_us=    6501 p50_us=   6266 p99_us=  11559 | gate_us=       0 commit_us=   6203 rest_us=    298 | commits=2465 gate_waits=2465 errors=0
counter_add_own_object clients=16  ops/s=    2262 client mean_us=    7071 p50_us=   7225 p99_us=  12647 | gate_us=       0 commit_us=   6829 rest_us=    242 | commits=4534 gate_waits=4534 errors=0
counter_add_own_object clients=64  ops/s=    8117 client mean_us=    7884 p50_us=   7759 p99_us=  13188 | gate_us=       0 commit_us=   7669 rest_us=    215 | commits=16260 gate_waits=16260 errors=0
dict_put           clients=1   ops/s=     234 client mean_us=    4280 p50_us=   3972 p99_us=   8343 | gate_us=       0 commit_us=   4020 rest_us=    260 | commits=468 gate_waits=468 errors=0
dict_put           clients=4   ops/s=     246 client mean_us=   16292 p50_us=  15861 p99_us=  74379 | gate_us=   12073 commit_us=   3980 rest_us=    239 | commits=493 gate_waits=493 errors=0
dict_put           clients=8   ops/s=     272 client mean_us=   29386 p50_us=  30642 p99_us=  84907 | gate_us=   25527 commit_us=   3633 rest_us=    226 | commits=549 gate_waits=549 errors=0
dict_put           clients=16  ops/s=     257 client mean_us=   62346 p50_us=  63344 p99_us= 180236 | gate_us=   58240 commit_us=   3874 rest_us=    232 | commits=522 gate_waits=522 errors=0
dict_put           clients=64  ops/s=     267 client mean_us=  239666 p50_us= 252905 p99_us= 770818 | gate_us=  235569 commit_us=   3894 rest_us=    203 | commits=568 gate_waits=568 errors=0
queue_put          clients=1   ops/s=     232 client mean_us=    4317 p50_us=   4212 p99_us=   6827 | gate_us=       0 commit_us=   3973 rest_us=    344 | commits=464 gate_waits=464 errors=0
queue_put          clients=4   ops/s=     249 client mean_us=   16071 p50_us=   4805 p99_us= 127386 | gate_us=   11989 commit_us=   3971 rest_us=    112 | commits=500 gate_waits=500 errors=0
queue_put          clients=8   ops/s=     248 client mean_us=   32226 p50_us=  32030 p99_us= 133687 | gate_us=   28061 commit_us=   3974 rest_us=    192 | commits=500 gate_waits=500 errors=0
queue_put          clients=16  ops/s=     249 client mean_us=   64217 p50_us=  64367 p99_us= 237786 | gate_us=   59974 commit_us=   3975 rest_us=    268 | commits=508 gate_waits=508 errors=0
queue_put          clients=64  ops/s=     265 client mean_us=  241310 p50_us= 255530 p99_us=1015678 | gate_us=  237207 commit_us=   3926 rest_us=    178 | commits=564 gate_waits=564 errors=0
queue_get_ack      clients=1   ops/s=     133 client mean_us=    7492 p50_us=   7372 p99_us=  10283 | gate_us=       0 commit_us=   5939 rest_us=   1552 | commits=267 gate_waits=267 errors=0
queue_get_ack      clients=4   ops/s=     156 client mean_us=   25641 p50_us=  25458 p99_us=  30820 | gate_us=   17133 commit_us=   6267 rest_us=   2241 | commits=314 gate_waits=314 errors=0
queue_get_ack      clients=8   ops/s=     180 client mean_us=   44368 p50_us=  44276 p99_us=  51506 | gate_us=   36776 commit_us=   5469 rest_us=   2123 | commits=365 gate_waits=365 errors=0
queue_get_ack      clients=16  ops/s=     180 client mean_us=   88825 p50_us=  89480 p99_us= 100945 | gate_us=   81020 commit_us=   5555 rest_us=   2250 | commits=369 gate_waits=369 errors=0
queue_get_ack      clients=64  ops/s=     168 client mean_us=  380449 p50_us= 414372 p99_us= 435134 | gate_us=  371920 commit_us=   6395 rest_us=   2133 | commits=371 gate_waits=371 errors=0
queue_get_one_call clients=1   ops/s=     171 client mean_us=    5846 p50_us=   5857 p99_us=   8270 | gate_us=       0 commit_us=   5504 rest_us=    342 | commits=343 gate_waits=343 errors=0
queue_get_one_call clients=4   ops/s=     188 client mean_us=   21286 p50_us=   7621 p99_us=  98185 | gate_us=   15877 commit_us=   5252 rest_us=    157 | commits=378 gate_waits=378 errors=0
queue_get_one_call clients=8   ops/s=     196 client mean_us=   40804 p50_us=  40326 p99_us= 152782 | gate_us=   35531 commit_us=   5037 rest_us=    236 | commits=396 gate_waits=396 errors=0
queue_get_one_call clients=16  ops/s=     181 client mean_us=   88444 p50_us=  89252 p99_us= 325368 | gate_us=   82681 commit_us=   5549 rest_us=    214 | commits=369 gate_waits=369 errors=0
queue_get_one_call clients=64  ops/s=     184 client mean_us=  348121 p50_us= 377753 p99_us=1110838 | gate_us=  342018 commit_us=   5892 rest_us=    211 | commits=401 gate_waits=401 errors=0
=== pair 3 after 578f50dc 13:48:59Z loadavg 7.93 8.67 8.03
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     749 client mean_us=    1334 p50_us=   1143 p99_us=   3678 | gate_us=       0 commit_us=   1266 rest_us=     68 | commits=1499 gate_waits=1499 errors=0
counter_add        clients=4   ops/s=     764 client mean_us=    5236 p50_us=   1325 p99_us=  37765 | gate_us=    3892 commit_us=   1244 rest_us=    100 | commits=1530 gate_waits=1530 errors=0
counter_add        clients=8   ops/s=     699 client mean_us=   11441 p50_us=  11128 p99_us=  36086 | gate_us=    9853 commit_us=   1315 rest_us=    272 | commits=1403 gate_waits=1403 errors=0
counter_add        clients=16  ops/s=     801 client mean_us=   19962 p50_us=  19189 p99_us= 118038 | gate_us=   18628 commit_us=   1184 rest_us=    150 | commits=1612 gate_waits=1612 errors=0
counter_add        clients=64  ops/s=     818 client mean_us=   78263 p50_us=  78612 p99_us= 408479 | gate_us=   76938 commit_us=   1181 rest_us=    144 | commits=1666 gate_waits=1666 errors=0
counter_add_own_object clients=1   ops/s=     810 client mean_us=    1235 p50_us=   1143 p99_us=   2214 | gate_us=       0 commit_us=   1171 rest_us=     63 | commits=1620 gate_waits=1620 errors=0
counter_add_own_object clients=4   ops/s=    2206 client mean_us=    1813 p50_us=   1789 p99_us=   2663 | gate_us=       0 commit_us=   1636 rest_us=    176 | commits=4414 gate_waits=4414 errors=0
counter_add_own_object clients=8   ops/s=    4389 client mean_us=    1822 p50_us=   1796 p99_us=   2594 | gate_us=       0 commit_us=   1671 rest_us=    151 | commits=8782 gate_waits=8782 errors=0
counter_add_own_object clients=16  ops/s=    8670 client mean_us=    1845 p50_us=   1807 p99_us=   2803 | gate_us=       0 commit_us=   1698 rest_us=    146 | commits=17347 gate_waits=17347 errors=0
counter_add_own_object clients=64  ops/s=   33442 client mean_us=    1913 p50_us=   1845 p99_us=   3561 | gate_us=       0 commit_us=   1835 rest_us=     78 | commits=66914 gate_waits=66914 errors=0
dict_put           clients=1   ops/s=     768 client mean_us=    1301 p50_us=   1144 p99_us=   2625 | gate_us=       0 commit_us=   1209 rest_us=     92 | commits=1537 gate_waits=1537 errors=0
dict_put           clients=4   ops/s=     702 client mean_us=    5696 p50_us=   5369 p99_us=  28212 | gate_us=    4161 commit_us=   1327 rest_us=    207 | commits=1406 gate_waits=1406 errors=0
dict_put           clients=8   ops/s=     708 client mean_us=   11304 p50_us=  11509 p99_us=  37539 | gate_us=    9755 commit_us=   1296 rest_us=    254 | commits=1419 gate_waits=1419 errors=0
dict_put           clients=16  ops/s=     782 client mean_us=   20457 p50_us=  20070 p99_us=  92860 | gate_us=   19055 commit_us=   1211 rest_us=    191 | commits=1574 gate_waits=1574 errors=0
dict_put           clients=64  ops/s=     757 client mean_us=   84546 p50_us=  86024 p99_us= 436552 | gate_us=   83091 commit_us=   1283 rest_us=    171 | commits=1547 gate_waits=1547 errors=0
queue_put          clients=1   ops/s=     753 client mean_us=    1328 p50_us=   1147 p99_us=   3707 | gate_us=       0 commit_us=   1238 rest_us=     90 | commits=1506 gate_waits=1506 errors=0
queue_put          clients=4   ops/s=     699 client mean_us=    5718 p50_us=   5400 p99_us=  14927 | gate_us=    4103 commit_us=   1338 rest_us=    278 | commits=1401 gate_waits=1401 errors=0
queue_put          clients=8   ops/s=     690 client mean_us=   11584 p50_us=  11019 p99_us=  45370 | gate_us=   10013 commit_us=   1363 rest_us=    208 | commits=1385 gate_waits=1385 errors=0
queue_put          clients=16  ops/s=     718 client mean_us=   22281 p50_us=  21648 p99_us=  67922 | gate_us=   20729 commit_us=   1321 rest_us=    231 | commits=1444 gate_waits=1444 errors=0
queue_put          clients=64  ops/s=     740 client mean_us=   86579 p50_us=  86280 p99_us= 446224 | gate_us=   85108 commit_us=   1304 rest_us=    166 | commits=1513 gate_waits=1513 errors=0
queue_get_ack      clients=1   ops/s=     219 client mean_us=    4568 p50_us=   4347 p99_us=   8715 | gate_us=       0 commit_us=   3678 rest_us=    891 | commits=438 gate_waits=438 errors=0
queue_get_ack      clients=4   ops/s=     246 client mean_us=   16285 p50_us=  16168 p99_us=  30489 | gate_us=    9778 commit_us=   3962 rest_us=   2546 | commits=496 gate_waits=496 errors=0
queue_get_ack      clients=8   ops/s=     275 client mean_us=   29125 p50_us=  29147 p99_us=  53495 | gate_us=   23070 commit_us=   3550 rest_us=   2505 | commits=553 gate_waits=553 errors=0
queue_get_ack      clients=16  ops/s=     287 client mean_us=   55734 p50_us=  56522 p99_us= 112681 | gate_us=   49883 commit_us=   3394 rest_us=   2457 | commits=582 gate_waits=582 errors=0
queue_get_ack      clients=64  ops/s=     277 client mean_us=  231508 p50_us= 241766 p99_us= 498215 | gate_us=  225060 commit_us=   3727 rest_us=   2720 | commits=587 gate_waits=587 errors=0
queue_get_one_call clients=1   ops/s=     285 client mean_us=    3503 p50_us=   3511 p99_us=   4424 | gate_us=       0 commit_us=   3234 rest_us=    269 | commits=571 gate_waits=571 errors=0
queue_get_one_call clients=4   ops/s=     293 client mean_us=   13662 p50_us=  13623 p99_us=  37341 | gate_us=   10104 commit_us=   3326 rest_us=    232 | commits=588 gate_waits=588 errors=0
queue_get_one_call clients=8   ops/s=     286 client mean_us=   27949 p50_us=  27587 p99_us= 122151 | gate_us=   24292 commit_us=   3434 rest_us=    223 | commits=576 gate_waits=576 errors=0
queue_get_one_call clients=16  ops/s=     297 client mean_us=   53952 p50_us=  54034 p99_us= 158140 | gate_us=   50383 commit_us=   3326 rest_us=    243 | commits=601 gate_waits=601 errors=0
queue_get_one_call clients=64  ops/s=     330 client mean_us=  193479 p50_us= 197386 p99_us=1017378 | gate_us=  190227 commit_us=   3085 rest_us=    166 | commits=693 gate_waits=693 errors=0
```

#### Raw Output, on Top of Pull Request 2007

```text
before 1ad24835+d441a81b build=0 rustc=rustc 1.100.0 (0ef1bc386 2026-11-09)
after 1ad24835+578f50dc build=0 rustc=rustc 1.100.0 (0ef1bc386 2026-11-09)
=== pair 1 before 1ad24835+d441a81b 13:55:03Z loadavg 11.11 9.64 8.54
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     232 client mean_us=    4314 p50_us=   4275 p99_us=   8724 | gate_us=       0 commit_us=   3990 rest_us=    324 | commits=464 gate_waits=464 errors=0
counter_add        clients=4   ops/s=     673 client mean_us=    5942 p50_us=   5793 p99_us=  10432 | gate_us=       0 commit_us=   5596 rest_us=    346 | commits=1347 gate_waits=1347 errors=0
counter_add        clients=8   ops/s=    1150 client mean_us=    6955 p50_us=   7064 p99_us=  14918 | gate_us=       1 commit_us=   6665 rest_us=    289 | commits=2304 gate_waits=2304 errors=0
counter_add        clients=16  ops/s=    2350 client mean_us=    6807 p50_us=   7119 p99_us=  13744 | gate_us=      18 commit_us=   6363 rest_us=    426 | commits=4708 gate_waits=4708 errors=0
counter_add        clients=64  ops/s=    8769 client mean_us=    7298 p50_us=   7585 p99_us=  12626 | gate_us=     140 commit_us=   6434 rest_us=    723 | commits=17549 gate_waits=17549 errors=0
counter_add_own_object clients=1   ops/s=     267 client mean_us=    3745 p50_us=   3770 p99_us=   6926 | gate_us=       0 commit_us=   3558 rest_us=    187 | commits=534 gate_waits=534 errors=0
counter_add_own_object clients=4   ops/s=     694 client mean_us=    5766 p50_us=   5857 p99_us=  11149 | gate_us=       0 commit_us=   5528 rest_us=    238 | commits=1389 gate_waits=1389 errors=0
counter_add_own_object clients=8   ops/s=    1217 client mean_us=    6572 p50_us=   6632 p99_us=  11774 | gate_us=       0 commit_us=   6249 rest_us=    322 | commits=2436 gate_waits=2436 errors=0
counter_add_own_object clients=16  ops/s=    2232 client mean_us=    7169 p50_us=   7234 p99_us=  13394 | gate_us=       0 commit_us=   6891 rest_us=    277 | commits=4472 gate_waits=4472 errors=0
counter_add_own_object clients=64  ops/s=    8356 client mean_us=    7658 p50_us=   7678 p99_us=  14472 | gate_us=       0 commit_us=   7426 rest_us=    232 | commits=16742 gate_waits=16742 errors=0
dict_put           clients=1   ops/s=     280 client mean_us=    3564 p50_us=   3630 p99_us=   7454 | gate_us=       0 commit_us=   3286 rest_us=    278 | commits=562 gate_waits=562 errors=0
dict_put           clients=4   ops/s=     590 client mean_us=    6782 p50_us=   7062 p99_us=   9439 | gate_us=       1 commit_us=   6423 rest_us=    358 | commits=1181 gate_waits=1181 errors=0
dict_put           clients=8   ops/s=    1152 client mean_us=    6943 p50_us=   7220 p99_us=   9542 | gate_us=       3 commit_us=   6565 rest_us=    375 | commits=2307 gate_waits=2307 errors=0
dict_put           clients=16  ops/s=    2113 client mean_us=    7570 p50_us=   7577 p99_us=  10809 | gate_us=       5 commit_us=   7133 rest_us=    432 | commits=4239 gate_waits=4239 errors=0
dict_put           clients=64  ops/s=    7306 client mean_us=    8759 p50_us=   8534 p99_us=  13373 | gate_us=     160 commit_us=   7718 rest_us=    881 | commits=14665 gate_waits=14665 errors=0
queue_put          clients=1   ops/s=     228 client mean_us=    4388 p50_us=   4268 p99_us=   6920 | gate_us=       0 commit_us=   4040 rest_us=    347 | commits=456 gate_waits=456 errors=0
queue_put          clients=4   ops/s=     600 client mean_us=    6671 p50_us=   6306 p99_us=   9959 | gate_us=       2 commit_us=   6254 rest_us=    414 | commits=1202 gate_waits=1202 errors=0
queue_put          clients=8   ops/s=    1170 client mean_us=    6837 p50_us=   6812 p99_us=  10363 | gate_us=       8 commit_us=   6466 rest_us=    362 | commits=2344 gate_waits=2344 errors=0
queue_put          clients=16  ops/s=    2295 client mean_us=    6972 p50_us=   6838 p99_us=  10843 | gate_us=      17 commit_us=   6558 rest_us=    397 | commits=4597 gate_waits=4597 errors=0
queue_put          clients=64  ops/s=    7506 client mean_us=    8526 p50_us=   8297 p99_us=  13803 | gate_us=     144 commit_us=   7642 rest_us=    740 | commits=15051 gate_waits=15051 errors=0
queue_get_ack      clients=1   ops/s=     227 client mean_us=    4401 p50_us=   4390 p99_us=   7967 | gate_us=       0 commit_us=   3539 rest_us=    862 | commits=455 gate_waits=455 errors=0
queue_get_ack      clients=4   ops/s=     571 client mean_us=    7005 p50_us=   7024 p99_us=  12999 | gate_us=       1 commit_us=   4441 rest_us=   2563 | commits=1144 gate_waits=1144 errors=0
queue_get_ack      clients=8   ops/s=     931 client mean_us=    8596 p50_us=   8536 p99_us=  15147 | gate_us=       3 commit_us=   5338 rest_us=   3254 | commits=1865 gate_waits=1865 errors=0
queue_get_ack      clients=16  ops/s=    1579 client mean_us=   10133 p50_us=   9935 p99_us=  18042 | gate_us=      10 commit_us=   5744 rest_us=   4378 | commits=3162 gate_waits=3162 errors=0
queue_get_ack      clients=64  ops/s=    4602 client mean_us=   13907 p50_us=  13951 p99_us=  22328 | gate_us=     185 commit_us=   6614 rest_us=   7108 | commits=9261 gate_waits=9261 errors=0
queue_get_one_call clients=1   ops/s=     225 client mean_us=    4448 p50_us=   4376 p99_us=   6825 | gate_us=       0 commit_us=   4102 rest_us=    346 | commits=450 gate_waits=450 errors=0
queue_get_one_call clients=4   ops/s=     564 client mean_us=    7086 p50_us=   7347 p99_us=   9296 | gate_us=       3 commit_us=   6686 rest_us=    397 | commits=1132 gate_waits=1132 errors=0
queue_get_one_call clients=8   ops/s=    1288 client mean_us=    6212 p50_us=   5939 p99_us=   8950 | gate_us=       5 commit_us=   5783 rest_us=    424 | commits=2580 gate_waits=2580 errors=0
queue_get_one_call clients=16  ops/s=    2290 client mean_us=    6985 p50_us=   7162 p99_us=   9688 | gate_us=       8 commit_us=   6571 rest_us=    406 | commits=4590 gate_waits=4590 errors=0
queue_get_one_call clients=64  ops/s=    7981 client mean_us=    8019 p50_us=   7931 p99_us=  11020 | gate_us=     202 commit_us=   6964 rest_us=    853 | commits=15994 gate_waits=15994 errors=0
=== pair 1 after 1ad24835+578f50dc 13:58:01Z loadavg 6.88 8.30 8.21
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     691 client mean_us=    1447 p50_us=   1270 p99_us=   3358 | gate_us=       0 commit_us=   1325 rest_us=    122 | commits=1382 gate_waits=1382 errors=0
counter_add        clients=4   ops/s=    2128 client mean_us=    1879 p50_us=   1813 p99_us=   2661 | gate_us=       0 commit_us=   1622 rest_us=    257 | commits=4258 gate_waits=4258 errors=0
counter_add        clients=8   ops/s=    4393 client mean_us=    1820 p50_us=   1791 p99_us=   2593 | gate_us=       1 commit_us=   1599 rest_us=    221 | commits=8790 gate_waits=8790 errors=0
counter_add        clients=16  ops/s=    8525 client mean_us=    1876 p50_us=   1826 p99_us=   2766 | gate_us=       2 commit_us=   1644 rest_us=    230 | commits=17057 gate_waits=17057 errors=0
counter_add        clients=64  ops/s=   30559 client mean_us=    2094 p50_us=   1927 p99_us=   4533 | gate_us=     109 commit_us=   1698 rest_us=    286 | commits=61144 gate_waits=61144 errors=0
counter_add_own_object clients=1   ops/s=     816 client mean_us=    1224 p50_us=   1125 p99_us=   2593 | gate_us=       0 commit_us=   1150 rest_us=     74 | commits=1633 gate_waits=1633 errors=0
counter_add_own_object clients=4   ops/s=    2453 client mean_us=    1630 p50_us=   1716 p99_us=   3119 | gate_us=       0 commit_us=   1521 rest_us=    109 | commits=4910 gate_waits=4910 errors=0
counter_add_own_object clients=8   ops/s=    4496 client mean_us=    1779 p50_us=   1763 p99_us=   2559 | gate_us=       0 commit_us=   1648 rest_us=    131 | commits=8997 gate_waits=8997 errors=0
counter_add_own_object clients=16  ops/s=    8588 client mean_us=    1862 p50_us=   1814 p99_us=   3120 | gate_us=       0 commit_us=   1721 rest_us=    141 | commits=17185 gate_waits=17185 errors=0
counter_add_own_object clients=64  ops/s=   35738 client mean_us=    1790 p50_us=   1810 p99_us=   5829 | gate_us=       0 commit_us=   1714 rest_us=     76 | commits=71509 gate_waits=71509 errors=0
dict_put           clients=1   ops/s=     843 client mean_us=    1185 p50_us=   1135 p99_us=   2069 | gate_us=       0 commit_us=   1115 rest_us=     70 | commits=1687 gate_waits=1687 errors=0
dict_put           clients=4   ops/s=    2452 client mean_us=    1631 p50_us=   1738 p99_us=   4520 | gate_us=       1 commit_us=   1539 rest_us=     91 | commits=4905 gate_waits=4905 errors=0
dict_put           clients=8   ops/s=    4363 client mean_us=    1833 p50_us=   1809 p99_us=   2572 | gate_us=       1 commit_us=   1668 rest_us=    164 | commits=8732 gate_waits=8732 errors=0
dict_put           clients=16  ops/s=    8412 client mean_us=    1901 p50_us=   1821 p99_us=   3869 | gate_us=       6 commit_us=   1674 rest_us=    222 | commits=16829 gate_waits=16829 errors=0
dict_put           clients=64  ops/s=   27272 client mean_us=    2346 p50_us=   2059 p99_us=   9729 | gate_us=     165 commit_us=   1821 rest_us=    360 | commits=54588 gate_waits=54588 errors=0
queue_put          clients=1   ops/s=     771 client mean_us=    1296 p50_us=   1146 p99_us=   3775 | gate_us=       0 commit_us=   1225 rest_us=     70 | commits=1543 gate_waits=1543 errors=0
queue_put          clients=4   ops/s=    2022 client mean_us=    1977 p50_us=   1803 p99_us=   5035 | gate_us=       1 commit_us=   1772 rest_us=    204 | commits=4047 gate_waits=4047 errors=0
queue_put          clients=8   ops/s=    3981 client mean_us=    2009 p50_us=   1839 p99_us=   5670 | gate_us=       2 commit_us=   1782 rest_us=    225 | commits=7967 gate_waits=7967 errors=0
queue_put          clients=16  ops/s=    7771 client mean_us=    2058 p50_us=   1854 p99_us=   4592 | gate_us=       6 commit_us=   1786 rest_us=    267 | commits=15550 gate_waits=15550 errors=0
queue_put          clients=64  ops/s=   25806 client mean_us=    2479 p50_us=   2137 p99_us=   7617 | gate_us=     174 commit_us=   1889 rest_us=    416 | commits=51633 gate_waits=51633 errors=0
queue_get_ack      clients=1   ops/s=     567 client mean_us=    1763 p50_us=   1384 p99_us=   5253 | gate_us=       0 commit_us=   1315 rest_us=    448 | commits=1134 gate_waits=1134 errors=0
queue_get_ack      clients=4   ops/s=    1665 client mean_us=    2402 p50_us=   2396 p99_us=   4825 | gate_us=       2 commit_us=   1381 rest_us=   1019 | commits=3332 gate_waits=3332 errors=0
queue_get_ack      clients=8   ops/s=    2660 client mean_us=    3007 p50_us=   2875 p99_us=   5077 | gate_us=       2 commit_us=   1510 rest_us=   1496 | commits=5324 gate_waits=5324 errors=0
queue_get_ack      clients=16  ops/s=    4984 client mean_us=    3210 p50_us=   3077 p99_us=   5193 | gate_us=       5 commit_us=   1528 rest_us=   1676 | commits=9976 gate_waits=9976 errors=0
queue_get_ack      clients=64  ops/s=   16724 client mean_us=    3826 p50_us=   3706 p99_us=   6341 | gate_us=     109 commit_us=   1539 rest_us=   2179 | commits=33490 gate_waits=33490 errors=0
queue_get_one_call clients=1   ops/s=     773 client mean_us=    1294 p50_us=   1155 p99_us=   2479 | gate_us=       0 commit_us=   1197 rest_us=     97 | commits=1546 gate_waits=1546 errors=0
queue_get_one_call clients=4   ops/s=    2181 client mean_us=    1834 p50_us=   1812 p99_us=   2599 | gate_us=       0 commit_us=   1630 rest_us=    203 | commits=4363 gate_waits=4363 errors=0
queue_get_one_call clients=8   ops/s=    4087 client mean_us=    1957 p50_us=   1813 p99_us=   3956 | gate_us=       1 commit_us=   1753 rest_us=    203 | commits=8176 gate_waits=8176 errors=0
queue_get_one_call clients=16  ops/s=    8051 client mean_us=    1987 p50_us=   1835 p99_us=   4053 | gate_us=       9 commit_us=   1720 rest_us=    258 | commits=16109 gate_waits=16109 errors=0
queue_get_one_call clients=64  ops/s=   26137 client mean_us=    2448 p50_us=   2067 p99_us=   7525 | gate_us=     205 commit_us=   1844 rest_us=    399 | commits=52324 gate_waits=52324 errors=0
=== pair 2 before 1ad24835+d441a81b 13:59:51Z loadavg 7.89 8.42 8.27
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     193 client mean_us=    5171 p50_us=   4475 p99_us=  11655 | gate_us=       0 commit_us=   4970 rest_us=    200 | commits=387 gate_waits=387 errors=0
counter_add        clients=4   ops/s=     642 client mean_us=    6230 p50_us=   5879 p99_us=  10302 | gate_us=       1 commit_us=   5852 rest_us=    377 | commits=1286 gate_waits=1286 errors=0
counter_add        clients=8   ops/s=    1267 client mean_us=    6314 p50_us=   5916 p99_us=  10031 | gate_us=       3 commit_us=   6033 rest_us=    279 | commits=2540 gate_waits=2540 errors=0
counter_add        clients=16  ops/s=    2584 client mean_us=    6192 p50_us=   5831 p99_us=   9838 | gate_us=       8 commit_us=   5727 rest_us=    457 | commits=5175 gate_waits=5175 errors=0
counter_add        clients=64  ops/s=    8653 client mean_us=    7395 p50_us=   7528 p99_us=  10767 | gate_us=     139 commit_us=   6390 rest_us=    866 | commits=17325 gate_waits=17325 errors=0
counter_add_own_object clients=1   ops/s=     221 client mean_us=    4525 p50_us=   4503 p99_us=   6776 | gate_us=       0 commit_us=   4153 rest_us=    372 | commits=443 gate_waits=443 errors=0
counter_add_own_object clients=4   ops/s=     672 client mean_us=    5949 p50_us=   5908 p99_us=   7818 | gate_us=       0 commit_us=   5682 rest_us=    266 | commits=1346 gate_waits=1346 errors=0
counter_add_own_object clients=8   ops/s=    1361 client mean_us=    5876 p50_us=   5733 p99_us=   8561 | gate_us=       0 commit_us=   5621 rest_us=    256 | commits=2728 gate_waits=2728 errors=0
counter_add_own_object clients=16  ops/s=    2668 client mean_us=    5997 p50_us=   5766 p99_us=   9156 | gate_us=       0 commit_us=   5760 rest_us=    237 | commits=5343 gate_waits=5343 errors=0
counter_add_own_object clients=64  ops/s=    8720 client mean_us=    7339 p50_us=   7520 p99_us=  10641 | gate_us=       0 commit_us=   7083 rest_us=    255 | commits=17471 gate_waits=17471 errors=0
dict_put           clients=1   ops/s=     248 client mean_us=    4034 p50_us=   3931 p99_us=   6184 | gate_us=       0 commit_us=   3744 rest_us=    290 | commits=496 gate_waits=496 errors=0
dict_put           clients=4   ops/s=     658 client mean_us=    6074 p50_us=   5818 p99_us=  12205 | gate_us=       1 commit_us=   5729 rest_us=    344 | commits=1320 gate_waits=1320 errors=0
dict_put           clients=8   ops/s=    1324 client mean_us=    6042 p50_us=   5826 p99_us=   8947 | gate_us=       2 commit_us=   5682 rest_us=    358 | commits=2653 gate_waits=2653 errors=0
dict_put           clients=16  ops/s=    2452 client mean_us=    6523 p50_us=   6355 p99_us=   9476 | gate_us=      11 commit_us=   6095 rest_us=    418 | commits=4912 gate_waits=4912 errors=0
dict_put           clients=64  ops/s=    7695 client mean_us=    8317 p50_us=   8237 p99_us=  11504 | gate_us=     187 commit_us=   7270 rest_us=    860 | commits=15423 gate_waits=15423 errors=0
queue_put          clients=1   ops/s=     242 client mean_us=    4140 p50_us=   4012 p99_us=   6169 | gate_us=       0 commit_us=   3872 rest_us=    268 | commits=484 gate_waits=484 errors=0
queue_put          clients=4   ops/s=     679 client mean_us=    5891 p50_us=   5742 p99_us=   8900 | gate_us=       0 commit_us=   5573 rest_us=    318 | commits=1360 gate_waits=1360 errors=0
queue_put          clients=8   ops/s=    1240 client mean_us=    6452 p50_us=   6169 p99_us=   9187 | gate_us=       3 commit_us=   6080 rest_us=    369 | commits=2483 gate_waits=2483 errors=0
queue_put          clients=16  ops/s=    2410 client mean_us=    6638 p50_us=   6570 p99_us=   9172 | gate_us=      13 commit_us=   6220 rest_us=    404 | commits=4825 gate_waits=4825 errors=0
queue_put          clients=64  ops/s=    7290 client mean_us=    8778 p50_us=   8781 p99_us=  12026 | gate_us=     162 commit_us=   7803 rest_us=    812 | commits=14618 gate_waits=14618 errors=0
queue_get_ack      clients=1   ops/s=     187 client mean_us=    5336 p50_us=   5304 p99_us=   7778 | gate_us=       0 commit_us=   4147 rest_us=   1188 | commits=375 gate_waits=375 errors=0
queue_get_ack      clients=4   ops/s=     486 client mean_us=    8234 p50_us=   8303 p99_us=  15004 | gate_us=       1 commit_us=   5281 rest_us=   2952 | commits=972 gate_waits=972 errors=0
queue_get_ack      clients=8   ops/s=     946 client mean_us=    8453 p50_us=   8304 p99_us=  14888 | gate_us=       3 commit_us=   5254 rest_us=   3196 | commits=1895 gate_waits=1895 errors=0
queue_get_ack      clients=16  ops/s=    1703 client mean_us=    9396 p50_us=   8796 p99_us=  15010 | gate_us=      10 commit_us=   5139 rest_us=   4247 | commits=3418 gate_waits=3418 errors=0
queue_get_ack      clients=64  ops/s=    4719 client mean_us=   13561 p50_us=  13671 p99_us=  19258 | gate_us=     137 commit_us=   6301 rest_us=   7123 | commits=9471 gate_waits=9471 errors=0
queue_get_one_call clients=1   ops/s=     236 client mean_us=    4242 p50_us=   4138 p99_us=   6416 | gate_us=       0 commit_us=   4038 rest_us=    204 | commits=472 gate_waits=472 errors=0
queue_get_one_call clients=4   ops/s=     686 client mean_us=    5834 p50_us=   5650 p99_us=   8539 | gate_us=       1 commit_us=   5526 rest_us=    307 | commits=1373 gate_waits=1373 errors=0
queue_get_one_call clients=8   ops/s=    1346 client mean_us=    5942 p50_us=   5795 p99_us=   8293 | gate_us=       3 commit_us=   5563 rest_us=    375 | commits=2696 gate_waits=2696 errors=0
queue_get_one_call clients=16  ops/s=    2626 client mean_us=    6093 p50_us=   5812 p99_us=   9195 | gate_us=       9 commit_us=   5607 rest_us=    477 | commits=5266 gate_waits=5266 errors=0
queue_get_one_call clients=64  ops/s=    8515 client mean_us=    7515 p50_us=   7578 p99_us=  11632 | gate_us=     238 commit_us=   6446 rest_us=    832 | commits=17076 gate_waits=17076 errors=0
=== pair 2 after 1ad24835+578f50dc 14:02:48Z loadavg 6.78 7.81 8.07
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     703 client mean_us=    1421 p50_us=   1164 p99_us=   3757 | gate_us=       0 commit_us=   1309 rest_us=    112 | commits=1408 gate_waits=1408 errors=0
counter_add        clients=4   ops/s=    2155 client mean_us=    1856 p50_us=   1798 p99_us=   3418 | gate_us=       1 commit_us=   1608 rest_us=    247 | commits=4311 gate_waits=4311 errors=0
counter_add        clients=8   ops/s=    4143 client mean_us=    1930 p50_us=   1816 p99_us=   3861 | gate_us=       1 commit_us=   1692 rest_us=    238 | commits=8293 gate_waits=8293 errors=0
counter_add        clients=16  ops/s=    8200 client mean_us=    1950 p50_us=   1830 p99_us=   3893 | gate_us=       3 commit_us=   1705 rest_us=    243 | commits=16409 gate_waits=16409 errors=0
counter_add        clients=64  ops/s=   29512 client mean_us=    2168 p50_us=   1904 p99_us=   5195 | gate_us=      97 commit_us=   1817 rest_us=    254 | commits=59049 gate_waits=59049 errors=0
counter_add_own_object clients=1   ops/s=     658 client mean_us=    1520 p50_us=   1199 p99_us=   4466 | gate_us=       0 commit_us=   1382 rest_us=    137 | commits=1316 gate_waits=1316 errors=0
counter_add_own_object clients=4   ops/s=    2215 client mean_us=    1805 p50_us=   1781 p99_us=   2475 | gate_us=       0 commit_us=   1632 rest_us=    174 | commits=4431 gate_waits=4431 errors=0
counter_add_own_object clients=8   ops/s=    4193 client mean_us=    1907 p50_us=   1799 p99_us=   2479 | gate_us=       0 commit_us=   1753 rest_us=    154 | commits=8438 gate_waits=8438 errors=0
counter_add_own_object clients=16  ops/s=    8690 client mean_us=    1841 p50_us=   1804 p99_us=   2519 | gate_us=       0 commit_us=   1699 rest_us=    141 | commits=17391 gate_waits=17391 errors=0
counter_add_own_object clients=64  ops/s=   33428 client mean_us=    1914 p50_us=   1846 p99_us=   3520 | gate_us=       0 commit_us=   1829 rest_us=     85 | commits=66903 gate_waits=66903 errors=0
dict_put           clients=1   ops/s=     816 client mean_us=    1224 p50_us=   1135 p99_us=   2104 | gate_us=       0 commit_us=   1143 rest_us=     82 | commits=1634 gate_waits=1634 errors=0
dict_put           clients=4   ops/s=    2188 client mean_us=    1827 p50_us=   1802 p99_us=   2566 | gate_us=       0 commit_us=   1612 rest_us=    215 | commits=4379 gate_waits=4379 errors=0
dict_put           clients=8   ops/s=    4341 client mean_us=    1842 p50_us=   1809 p99_us=   2623 | gate_us=       1 commit_us=   1615 rest_us=    226 | commits=8687 gate_waits=8687 errors=0
dict_put           clients=16  ops/s=    8412 client mean_us=    1901 p50_us=   1846 p99_us=   2719 | gate_us=       4 commit_us=   1621 rest_us=    276 | commits=16830 gate_waits=16830 errors=0
dict_put           clients=64  ops/s=   27914 client mean_us=    2292 p50_us=   2085 p99_us=   5928 | gate_us=     153 commit_us=   1735 rest_us=    403 | commits=55863 gate_waits=55863 errors=0
queue_put          clients=1   ops/s=     780 client mean_us=    1282 p50_us=   1177 p99_us=   2479 | gate_us=       0 commit_us=   1197 rest_us=     85 | commits=1560 gate_waits=1560 errors=0
queue_put          clients=4   ops/s=    2185 client mean_us=    1830 p50_us=   1796 p99_us=   2704 | gate_us=       0 commit_us=   1609 rest_us=    220 | commits=4373 gate_waits=4373 errors=0
queue_put          clients=8   ops/s=    4326 client mean_us=    1848 p50_us=   1813 p99_us=   2597 | gate_us=       1 commit_us=   1606 rest_us=    241 | commits=8657 gate_waits=8657 errors=0
queue_put          clients=16  ops/s=    8172 client mean_us=    1957 p50_us=   1845 p99_us=   3887 | gate_us=       4 commit_us=   1686 rest_us=    268 | commits=16353 gate_waits=16353 errors=0
queue_put          clients=64  ops/s=   25835 client mean_us=    2477 p50_us=   2151 p99_us=   8346 | gate_us=     180 commit_us=   1876 rest_us=    421 | commits=51687 gate_waits=51687 errors=0
queue_get_ack      clients=1   ops/s=     586 client mean_us=    1705 p50_us=   1395 p99_us=   4636 | gate_us=       0 commit_us=   1315 rest_us=    390 | commits=1174 gate_waits=1174 errors=0
queue_get_ack      clients=4   ops/s=    1561 client mean_us=    2561 p50_us=   2429 p99_us=   6742 | gate_us=       2 commit_us=   1487 rest_us=   1073 | commits=3124 gate_waits=3124 errors=0
queue_get_ack      clients=8   ops/s=    2733 client mean_us=    2927 p50_us=   2742 p99_us=   6048 | gate_us=       3 commit_us=   1580 rest_us=   1345 | commits=5467 gate_waits=5467 errors=0
queue_get_ack      clients=16  ops/s=    4973 client mean_us=    3217 p50_us=   3015 p99_us=   6102 | gate_us=       5 commit_us=   1551 rest_us=   1662 | commits=9957 gate_waits=9957 errors=0
queue_get_ack      clients=64  ops/s=   16868 client mean_us=    3794 p50_us=   3681 p99_us=   6293 | gate_us=      89 commit_us=   1531 rest_us=   2173 | commits=33771 gate_waits=33771 errors=0
queue_get_one_call clients=1   ops/s=     773 client mean_us=    1292 p50_us=   1164 p99_us=   2520 | gate_us=       0 commit_us=   1203 rest_us=     89 | commits=1547 gate_waits=1547 errors=0
queue_get_one_call clients=4   ops/s=    2146 client mean_us=    1864 p50_us=   1820 p99_us=   2989 | gate_us=       1 commit_us=   1627 rest_us=    236 | commits=4293 gate_waits=4293 errors=0
queue_get_one_call clients=8   ops/s=    4299 client mean_us=    1860 p50_us=   1812 p99_us=   2683 | gate_us=       1 commit_us=   1620 rest_us=    239 | commits=8603 gate_waits=8603 errors=0
queue_get_one_call clients=16  ops/s=    8543 client mean_us=    1872 p50_us=   1825 p99_us=   2718 | gate_us=       4 commit_us=   1630 rest_us=    238 | commits=17093 gate_waits=17093 errors=0
queue_get_one_call clients=64  ops/s=   27731 client mean_us=    2307 p50_us=   1947 p99_us=   7341 | gate_us=     173 commit_us=   1842 rest_us=    292 | commits=55477 gate_waits=55477 errors=0
=== pair 3 before 1ad24835+d441a81b 14:04:38Z loadavg 6.87 7.47 7.91
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     246 client mean_us=    4068 p50_us=   4012 p99_us=   5998 | gate_us=       0 commit_us=   3849 rest_us=    220 | commits=492 gate_waits=492 errors=0
counter_add        clients=4   ops/s=     682 client mean_us=    5862 p50_us=   5721 p99_us=   8697 | gate_us=       1 commit_us=   5497 rest_us=    365 | commits=1367 gate_waits=1367 errors=0
counter_add        clients=8   ops/s=    1309 client mean_us=    6110 p50_us=   5719 p99_us=  10410 | gate_us=       1 commit_us=   5791 rest_us=    318 | commits=2622 gate_waits=2622 errors=0
counter_add        clients=16  ops/s=    2501 client mean_us=    6398 p50_us=   5941 p99_us=  10073 | gate_us=       4 commit_us=   5976 rest_us=    418 | commits=5008 gate_waits=5008 errors=0
counter_add        clients=64  ops/s=    8435 client mean_us=    7587 p50_us=   7688 p99_us=  11829 | gate_us=     114 commit_us=   6677 rest_us=    795 | commits=16900 gate_waits=16900 errors=0
counter_add_own_object clients=1   ops/s=     221 client mean_us=    4533 p50_us=   4507 p99_us=   6495 | gate_us=       0 commit_us=   4165 rest_us=    368 | commits=442 gate_waits=442 errors=0
counter_add_own_object clients=4   ops/s=     662 client mean_us=    6040 p50_us=   5720 p99_us=   9090 | gate_us=       0 commit_us=   5750 rest_us=    289 | commits=1325 gate_waits=1325 errors=0
counter_add_own_object clients=8   ops/s=    1306 client mean_us=    6122 p50_us=   5712 p99_us=   9740 | gate_us=       0 commit_us=   5899 rest_us=    223 | commits=2616 gate_waits=2616 errors=0
counter_add_own_object clients=16  ops/s=    2497 client mean_us=    6407 p50_us=   5885 p99_us=  10218 | gate_us=       0 commit_us=   6149 rest_us=    257 | commits=4998 gate_waits=4998 errors=0
counter_add_own_object clients=64  ops/s=    8650 client mean_us=    7398 p50_us=   7474 p99_us=  11287 | gate_us=       0 commit_us=   7159 rest_us=    239 | commits=17345 gate_waits=17345 errors=0
dict_put           clients=1   ops/s=     227 client mean_us=    4397 p50_us=   4199 p99_us=   7426 | gate_us=       0 commit_us=   4227 rest_us=    170 | commits=455 gate_waits=455 errors=0
dict_put           clients=4   ops/s=     673 client mean_us=    5941 p50_us=   5717 p99_us=   9186 | gate_us=       0 commit_us=   5653 rest_us=    288 | commits=1348 gate_waits=1348 errors=0
dict_put           clients=8   ops/s=    1316 client mean_us=    6078 p50_us=   5816 p99_us=   9064 | gate_us=       1 commit_us=   5689 rest_us=    388 | commits=2636 gate_waits=2636 errors=0
dict_put           clients=16  ops/s=    2273 client mean_us=    7038 p50_us=   7328 p99_us=   9196 | gate_us=       8 commit_us=   6575 rest_us=    455 | commits=4550 gate_waits=4550 errors=0
dict_put           clients=64  ops/s=    7360 client mean_us=    8695 p50_us=   8708 p99_us=  12151 | gate_us=     162 commit_us=   7717 rest_us=    816 | commits=14726 gate_waits=14726 errors=0
queue_put          clients=1   ops/s=     217 client mean_us=    4611 p50_us=   4546 p99_us=   7266 | gate_us=       0 commit_us=   4230 rest_us=    381 | commits=434 gate_waits=434 errors=0
queue_put          clients=4   ops/s=     581 client mean_us=    6882 p50_us=   7258 p99_us=  10363 | gate_us=       3 commit_us=   6494 rest_us=    385 | commits=1164 gate_waits=1164 errors=0
queue_put          clients=8   ops/s=    1144 client mean_us=    6991 p50_us=   7270 p99_us=   8842 | gate_us=       2 commit_us=   6588 rest_us=    402 | commits=2293 gate_waits=2293 errors=0
queue_put          clients=16  ops/s=    2125 client mean_us=    7527 p50_us=   7617 p99_us=  10146 | gate_us=      12 commit_us=   7044 rest_us=    472 | commits=4256 gate_waits=4256 errors=0
queue_put          clients=64  ops/s=    7276 client mean_us=    8795 p50_us=   8856 p99_us=  11707 | gate_us=     151 commit_us=   7847 rest_us=    796 | commits=14591 gate_waits=14591 errors=0
queue_get_ack      clients=1   ops/s=     183 client mean_us=    5460 p50_us=   5411 p99_us=   7994 | gate_us=       0 commit_us=   4152 rest_us=   1307 | commits=367 gate_waits=367 errors=0
queue_get_ack      clients=4   ops/s=     488 client mean_us=    8200 p50_us=   8252 p99_us=  13600 | gate_us=       1 commit_us=   5223 rest_us=   2976 | commits=977 gate_waits=977 errors=0
queue_get_ack      clients=8   ops/s=     819 client mean_us=    9766 p50_us=   9452 p99_us=  17408 | gate_us=       4 commit_us=   6148 rest_us=   3615 | commits=1641 gate_waits=1641 errors=0
queue_get_ack      clients=16  ops/s=    1062 client mean_us=   15066 p50_us=  14807 p99_us=  23983 | gate_us=       6 commit_us=   8912 rest_us=   6148 | commits=2137 gate_waits=2137 errors=0
queue_get_ack      clients=64  ops/s=    5215 client mean_us=   12271 p50_us=  12228 p99_us=  18095 | gate_us=     158 commit_us=   5659 rest_us=   6453 | commits=10450 gate_waits=10450 errors=0
queue_get_one_call clients=1   ops/s=     241 client mean_us=    4145 p50_us=   4013 p99_us=   6632 | gate_us=       0 commit_us=   3892 rest_us=    252 | commits=483 gate_waits=483 errors=0
queue_get_one_call clients=4   ops/s=     676 client mean_us=    5921 p50_us=   5655 p99_us=  10805 | gate_us=       1 commit_us=   5642 rest_us=    278 | commits=1354 gate_waits=1354 errors=0
queue_get_one_call clients=8   ops/s=    1326 client mean_us=    6033 p50_us=   5847 p99_us=   8766 | gate_us=       2 commit_us=   5676 rest_us=    354 | commits=2657 gate_waits=2657 errors=0
queue_get_one_call clients=16  ops/s=    2465 client mean_us=    6490 p50_us=   6366 p99_us=   8867 | gate_us=      18 commit_us=   6024 rest_us=    447 | commits=4934 gate_waits=4934 errors=0
queue_get_one_call clients=64  ops/s=    8488 client mean_us=    7539 p50_us=   7578 p99_us=  11268 | gate_us=     199 commit_us=   6531 rest_us=    810 | commits=17012 gate_waits=17012 errors=0
=== pair 3 after 1ad24835+578f50dc 14:07:36Z loadavg 14.73 10.40 8.91
=== rvisor-infra-data shared_object: 3-node Raft, fdatasync, loopback, ONE durable object, closed-loop clients, 2 s per row ===
per durable write on the leader: gate = wait for the object's gate, commit = Raft append to committed; rest = client mean - gate - commit
counter_add        clients=1   ops/s=     721 client mean_us=    1387 p50_us=   1165 p99_us=   3715 | gate_us=       0 commit_us=   1276 rest_us=    110 | commits=1442 gate_waits=1442 errors=0
counter_add        clients=4   ops/s=    2065 client mean_us=    1936 p50_us=   1808 p99_us=   4210 | gate_us=       0 commit_us=   1704 rest_us=    232 | commits=4131 gate_waits=4131 errors=0
counter_add        clients=8   ops/s=    4076 client mean_us=    1962 p50_us=   1815 p99_us=   4299 | gate_us=       1 commit_us=   1728 rest_us=    233 | commits=8160 gate_waits=8160 errors=0
counter_add        clients=16  ops/s=    8312 client mean_us=    1924 p50_us=   1822 p99_us=   4133 | gate_us=       2 commit_us=   1677 rest_us=    245 | commits=16632 gate_waits=16632 errors=0
counter_add        clients=64  ops/s=   29063 client mean_us=    2201 p50_us=   1907 p99_us=   6201 | gate_us=      97 commit_us=   1846 rest_us=    258 | commits=58154 gate_waits=58154 errors=0
counter_add_own_object clients=1   ops/s=     723 client mean_us=    1382 p50_us=   1129 p99_us=   4237 | gate_us=       0 commit_us=   1281 rest_us=    100 | commits=1447 gate_waits=1447 errors=0
counter_add_own_object clients=4   ops/s=    2011 client mean_us=    1988 p50_us=   1818 p99_us=   4637 | gate_us=       0 commit_us=   1759 rest_us=    229 | commits=4024 gate_waits=4024 errors=0
counter_add_own_object clients=8   ops/s=    4086 client mean_us=    1957 p50_us=   1819 p99_us=   4238 | gate_us=       0 commit_us=   1738 rest_us=    219 | commits=8177 gate_waits=8177 errors=0
counter_add_own_object clients=16  ops/s=    8101 client mean_us=    1974 p50_us=   1825 p99_us=   4263 | gate_us=       0 commit_us=   1840 rest_us=    135 | commits=16218 gate_waits=16218 errors=0
counter_add_own_object clients=64  ops/s=   31034 client mean_us=    2062 p50_us=   1858 p99_us=   5514 | gate_us=       0 commit_us=   1969 rest_us=     93 | commits=62091 gate_waits=62091 errors=0
dict_put           clients=1   ops/s=     832 client mean_us=    1201 p50_us=   1128 p99_us=   2088 | gate_us=       0 commit_us=   1123 rest_us=     78 | commits=1665 gate_waits=1665 errors=0
dict_put           clients=4   ops/s=    2181 client mean_us=    1833 p50_us=   1811 p99_us=   2622 | gate_us=       0 commit_us=   1597 rest_us=    236 | commits=4365 gate_waits=4365 errors=0
dict_put           clients=8   ops/s=    4339 client mean_us=    1843 p50_us=   1806 p99_us=   2724 | gate_us=       1 commit_us=   1619 rest_us=    223 | commits=8681 gate_waits=8681 errors=0
dict_put           clients=16  ops/s=    8424 client mean_us=    1899 p50_us=   1836 p99_us=   2821 | gate_us=       4 commit_us=   1637 rest_us=    257 | commits=16853 gate_waits=16853 errors=0
dict_put           clients=64  ops/s=   27265 client mean_us=    2347 p50_us=   2079 p99_us=   7160 | gate_us=     179 commit_us=   1762 rest_us=    406 | commits=54548 gate_waits=54548 errors=0
queue_put          clients=1   ops/s=     774 client mean_us=    1291 p50_us=   1185 p99_us=   2204 | gate_us=       0 commit_us=   1193 rest_us=     97 | commits=1549 gate_waits=1549 errors=0
queue_put          clients=4   ops/s=    2211 client mean_us=    1809 p50_us=   1780 p99_us=   2703 | gate_us=       1 commit_us=   1602 rest_us=    207 | commits=4423 gate_waits=4423 errors=0
queue_put          clients=8   ops/s=    4324 client mean_us=    1849 p50_us=   1818 p99_us=   2588 | gate_us=       1 commit_us=   1623 rest_us=    225 | commits=8653 gate_waits=8653 errors=0
queue_put          clients=16  ops/s=    8372 client mean_us=    1910 p50_us=   1851 p99_us=   2792 | gate_us=       4 commit_us=   1626 rest_us=    280 | commits=16754 gate_waits=16754 errors=0
queue_put          clients=64  ops/s=   27182 client mean_us=    2354 p50_us=   2098 p99_us=   6586 | gate_us=     202 commit_us=   1744 rest_us=    408 | commits=54394 gate_waits=54394 errors=0
queue_get_ack      clients=1   ops/s=     713 client mean_us=    1401 p50_us=   1330 p99_us=   2734 | gate_us=       0 commit_us=   1112 rest_us=    289 | commits=1427 gate_waits=1427 errors=0
queue_get_ack      clients=4   ops/s=    1519 client mean_us=    2633 p50_us=   2526 p99_us=   6021 | gate_us=       1 commit_us=   1484 rest_us=   1147 | commits=3040 gate_waits=3040 errors=0
queue_get_ack      clients=8   ops/s=    2662 client mean_us=    3005 p50_us=   2758 p99_us=   6864 | gate_us=       3 commit_us=   1594 rest_us=   1408 | commits=5328 gate_waits=5328 errors=0
queue_get_ack      clients=16  ops/s=    4708 client mean_us=    3398 p50_us=   3134 p99_us=   7877 | gate_us=       4 commit_us=   1626 rest_us=   1768 | commits=9423 gate_waits=9423 errors=0
queue_get_ack      clients=64  ops/s=   15429 client mean_us=    4147 p50_us=   3803 p99_us=   9277 | gate_us=     104 commit_us=   1659 rest_us=   2385 | commits=30887 gate_waits=30887 errors=0
queue_get_one_call clients=1   ops/s=     708 client mean_us=    1412 p50_us=   1170 p99_us=   4047 | gate_us=       0 commit_us=   1306 rest_us=    106 | commits=1416 gate_waits=1416 errors=0
queue_get_one_call clients=4   ops/s=    2182 client mean_us=    1832 p50_us=   1803 p99_us=   2530 | gate_us=       0 commit_us=   1635 rest_us=    197 | commits=4367 gate_waits=4367 errors=0
queue_get_one_call clients=8   ops/s=    4288 client mean_us=    1865 p50_us=   1815 p99_us=   2724 | gate_us=       1 commit_us=   1608 rest_us=    256 | commits=8581 gate_waits=8581 errors=0
queue_get_one_call clients=16  ops/s=    8509 client mean_us=    1880 p50_us=   1827 p99_us=   2750 | gate_us=       6 commit_us=   1605 rest_us=    269 | commits=17023 gate_waits=17023 errors=0
queue_get_one_call clients=64  ops/s=   28262 client mean_us=    2264 p50_us=   2051 p99_us=   5009 | gate_us=     199 commit_us=   1675 rest_us=    390 | commits=56552 gate_waits=56552 errors=0
```
