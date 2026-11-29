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

`bench_raft` can run as one process per machine: each process serves one replica of every shard, and the process given `RVISOR_RAFT_PEERS` also drives. The driver sets up each trial's clusters over a small length-prefixed TCP protocol (prepare: bind Raft listeners on the node's IP with port 0 and report the ports; start: spawn the replicas with the full peer list), sends the same create batches to the shard leaders over TCP, and for failover asks the leader's process to hard-kill its replica (`ReplicatedShardLog::kill`, the same call the in-process run makes; not a process or machine crash). Nodes exit when the driver's session closes, including when the driver dies. The in-process and multi-host runs share the trial code through a backend trait, so the output lines have the same shape.

### Commands

One per machine; addresses come only from the environment. `RVISOR_DATA_DIR` holds the WALs, so the `wal-fdatasync` trials `fdatasync` files there.

```sh
# machines 2 and 3
RVISOR_NODE_ID=2 RVISOR_LISTEN=<ip2>:<port> RVISOR_DATA_DIR=<dir> \
  cargo run --release -p rvisor-infra-log --example bench_raft
# machine 1: serves node 1 and drives
RVISOR_NODE_ID=1 RVISOR_LISTEN=<ip1>:<port> RVISOR_DATA_DIR=<dir> \
  RVISOR_RAFT_PEERS=1=<ip1>:<port>,2=<ip2>:<port>,3=<ip3>:<port> \
  cargo run --release -p rvisor-infra-log --example bench_raft
```

The same three commands on 127.0.0.1, with free ports picked by the launcher:

```sh
crates/rvisor-infra-log/examples/bench_raft/loopback.sh
```

Differences from the in-process run, by construction: every append crosses one more TCP hop (driver to leader process, loopback when the leader is node 1); the failover clients find the leader by polling each node's status over TCP (3 round trips per batch, so fewer batches are acked in the same window); the driver first prints a ping RTT line per node.

### Environment & Metadata

- **Commit:** `abc48fc8aadae5b7be8d69cf94eeed38968a8da3` (`abc48fc`, branch `control-raft-multihost`)
- **Toolchain:** `rustc 1.100.0 (0ef1bc386 2026-11-09)`, `cargo 1.100.0 (3acc79c0c 2026-11-05)`
- **Build profile:** `--release`
- **Machine:** x86-64, AMD Ryzen 9 9950X3D 16C/32T, 78 GiB, Ubuntu 24.04 under WSL2, Linux 6.18, `ext4` on a virtualised disk. **Loopback only:** all 3 node processes on one host, data dirs under `/tmp` on that `ext4`.
- **Host load:** shared with other agents' builds; 1-minute load average 83.6 before and 88.3 after the pair of runs (32 hardware threads).
- **Invocations:** `target/release/examples/bench_raft` (in-process, 43.5 s wall), then `crates/rvisor-infra-log/examples/bench_raft/loopback.sh` (41.1 s wall including an incremental rebuild), back to back at the same commit. Both exited 0.

### Raw Output: loopback, 3 processes

The `===` title line was dropped by the output filter used for this run; everything else is verbatim (the `bench node` lines are stderr).

```text
bench node 2 ready
bench node 3 ready
bench node 1 ready
mode=multi-host nodes=3
[node=1] RTT pings=1000 p50_us=19.1 p99_us=95.9 max_us=627.4
[node=2] RTT pings=1000 p50_us=21.7 p99_us=56.7 max_us=3755.0
[node=3] RTT pings=1000 p50_us=22.0 p99_us=73.9 max_us=5521.1
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.930 batches=203 creates=207872 creates_per_s=107711 batches_per_s=105.2 mb_per_s=20.7 p50_us=42226.5 p95_us=75835.8 p99_us=391970.8 max_us=408779.4 leader_syncs=73
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.525 batches=288 creates=294912 creates_per_s=193358 batches_per_s=188.8 mb_per_s=37.1 p50_us=38323.4 p95_us=88170.4 p99_us=122803.9 max_us=124991.8 leader_syncs=91
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.550 batches=106 creates=108544 creates_per_s=70030 batches_per_s=68.4 mb_per_s=13.4 p50_us=82195.4 p95_us=260650.5 p99_us=274798.3 max_us=279921.9 leader_syncs=34
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.658 batches=1974 creates=2021376 creates_per_s=1218910 batches_per_s=1190.3 mb_per_s=234.0 p50_us=62744.6 p95_us=252930.6 p99_us=420615.7 max_us=499034.9 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.653 batches=2003 creates=2051072 creates_per_s=1241089 batches_per_s=1212.0 mb_per_s=238.3 p50_us=73727.8 p95_us=203709.7 p99_us=274294.8 max_us=481990.6 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.597 batches=2369 creates=2425856 creates_per_s=1518603 batches_per_s=1483.0 mb_per_s=291.6 p50_us=67435.4 p95_us=163261.5 p99_us=244476.9 max_us=345085.6 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.686 batches=1793 creates=1836032 creates_per_s=1089135 batches_per_s=1063.6 mb_per_s=209.1 p50_us=99165.7 p95_us=232059.6 p99_us=285038.3 max_us=374903.3 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.837 batches=2916 creates=2985984 creates_per_s=1625030 batches_per_s=1586.9 mb_per_s=312.0 p50_us=61234.0 p95_us=157108.0 p99_us=220339.8 max_us=337512.5 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.673 batches=2509 creates=2569216 creates_per_s=1536113 batches_per_s=1500.1 mb_per_s=294.9 p50_us=69590.6 p95_us=158667.4 p99_us=206555.6 max_us=262168.8 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=129.58 max_retry_ms=134.32 acked=13184 retries=200 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=3 new_leader=2 old_term=1 new_term=2 failover_ms=215.89 max_retry_ms=225.06 acked=10560 retries=337 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=168.59 max_retry_ms=337.01 acked=5664 retries=208 duplicates=0 losses=0 quorum_match=true
bench node 2 done
bench node 3 done
```

### Raw Output: in-process, same commit, immediately before

```text
=== rvisor-infra-log M5 C1 Production ReplicatedShardLog Benchmarks ===
--- 1-shard (3 nodes) wal-fdatasync batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.649 batches=274 creates=280576 creates_per_s=170191 batches_per_s=166.2 mb_per_s=32.7 p50_us=36416.9 p95_us=86530.0 p99_us=298479.0 max_us=307070.3 leader_syncs=78
[trial=2] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.502 batches=115 creates=117760 creates_per_s=78398 batches_per_s=76.6 mb_per_s=15.1 p50_us=38438.8 p95_us=84266.4 p99_us=93244.5 max_us=221453.9 leader_syncs=38
[trial=3] BENCH shards=1 dur=wal-fdatasync batch=1024 conc=8 secs=1.594 batches=181 creates=185344 creates_per_s=116257 batches_per_s=113.5 mb_per_s=22.3 p50_us=46519.7 p95_us=113883.6 p99_us=487462.7 max_us=487898.0 leader_syncs=52
--- 16-shard (48 nodes) mem batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.601 batches=302 creates=309248 creates_per_s=193106 batches_per_s=188.6 mb_per_s=37.1 p50_us=132059.9 p95_us=338109.8 p99_us=404786.4 max_us=415094.7 leader_syncs=0
[trial=2] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.741 batches=531 creates=543744 creates_per_s=312235 batches_per_s=304.9 mb_per_s=59.9 p50_us=114924.0 p95_us=412183.7 p99_us=530014.6 max_us=564165.2 leader_syncs=0
[trial=3] BENCH shards=16 dur=mem batch=1024 conc=8 secs=1.713 batches=773 creates=791552 creates_per_s=462059 batches_per_s=451.2 mb_per_s=88.7 p50_us=128251.1 p95_us=339669.7 p99_us=435166.3 max_us=502415.7 leader_syncs=0
--- 16-shard (48 nodes) wal-write batch=1024 conc=8 (3 trials x 1.5s) ---
[trial=1] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.751 batches=942 creates=964608 creates_per_s=550831 batches_per_s=537.9 mb_per_s=105.8 p50_us=145192.5 p95_us=416312.5 p99_us=524602.6 max_us=723296.4 leader_syncs=0
[trial=2] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.720 batches=916 creates=937984 creates_per_s=545392 batches_per_s=532.6 mb_per_s=104.7 p50_us=173909.0 p95_us=413237.4 p99_us=576471.2 max_us=688278.3 leader_syncs=0
[trial=3] BENCH shards=16 dur=wal-write batch=1024 conc=8 secs=1.705 batches=1142 creates=1169408 creates_per_s=685755 batches_per_s=669.7 mb_per_s=131.7 p50_us=152381.8 p95_us=361288.2 p99_us=453535.1 max_us=542519.6 leader_syncs=0
--- 3-node leader-kill failover wal-fdatasync (3 trials) ---
[trial=1] FAILOVER dur=wal-fdatasync killed=1 new_leader=3 old_term=2 new_term=3 failover_ms=257.57 max_retry_ms=265.17 acked=4832 retries=283 duplicates=0 losses=0 quorum_match=true
[trial=2] FAILOVER dur=wal-fdatasync killed=3 new_leader=2 old_term=1 new_term=2 failover_ms=188.20 max_retry_ms=199.00 acked=6368 retries=280 duplicates=0 losses=0 quorum_match=true
[trial=3] FAILOVER dur=wal-fdatasync killed=2 new_leader=1 old_term=1 new_term=2 failover_ms=175.32 max_retry_ms=187.86 acked=5792 retries=268 duplicates=0 losses=0 quorum_match=true
```

### What This Run Shows

- The 3-process shape works end to end by the documented command: 12 trials, every failover trial `duplicates=0 losses=0 quorum_match=true`, nodes exit on their own when the driver finishes.
- Nothing is decided from these numbers. The host was saturated by other work (load average above 80), the in-process run fell far below the earlier recorded run (1-shard `wal-fdatasync` 78k–170k vs 447k–492k creates/s), and trial-to-trial spread within each mode is wider than any gap between the modes.
- Not measured here: real network RTT, real NVMe `fdatasync`, separate machines' CPUs. That is the run requested on the rented 3-machine setup (issue 229).
