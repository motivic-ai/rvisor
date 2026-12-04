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

The full 3-run verbatim stdout logs (52 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`).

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

### Raw Output

The full 3-trial verbatim stdout logs (18 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`).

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

### Raw Output

The full 3-process loopback and in-process verbatim stdout logs (50 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`).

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

### Raw Output

The full multi-host driver, in-process `bench_raft`, and node-1 `bench_log` verbatim stdout logs (68 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`) and on GitHub issue #267.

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

### Raw Output

The full `replication_bench`, `bench_raft`, and per-run load-average verbatim stdout logs (432 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`) and on GitHub issue #301.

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

### Raw Output

The full 3-run `SharedShardLog` group-commit verbatim stdout logs (64 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`).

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

### Raw Output (Runs 1–3)

The full 5-round verbatim stdout logs for Runs 1–3 (296 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`) and on GitHub issue #1957.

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

#### Raw Output (`main` Before/After & PR 2007 Pair)

The full 12-run `shared_object` verbatim stdout logs (411 lines) were trimmed; they remain in git history at commit `44b64ad90` (`git show 44b64ad90:crates/rvisor-infra-log/BENCHMARKS.md`) and on GitHub issue #1957.
